//! splice, sendfile and copy_file_range as copies through a buffer. Darwin
//! has no in-kernel pipe splicing; the data and offsets come out as Linux
//! defines them.

use super::fdtab::{self, Kind};
use super::fs;
use crate::errno::{self, EAGAIN, EINVAL};

const CHUNK: usize = 64 << 10;

/// The position an offset pointer gives; None: the file's own.
fn offset(at: u64) -> Result<Option<i64>, i64> {
    Ok(if at == 0 {
        None
    } else {
        Some(user_read!(at, i64))
    })
}

/// Copy up to `len` bytes from `fin` to `fout`, in one read when `once`. An
/// offset pointer, when given, is used and advanced instead of the file
/// position. Nothing is read before `fout` is known to be writable.
fn copy(fin: i32, off_in: u64, fout: i32, off_out: u64, len: usize, once: bool) -> i64 {
    for (fd, write) in [(fin, false), (fout, true)] {
        if let Err(error) = fs::check_access(fd, write) {
            return -(error as i64);
        }
    }
    let (mut from, mut to) = match (offset(off_in), offset(off_out)) {
        (Ok(from), Ok(to)) => (from, to),
        (Err(error), _) | (_, Err(error)) => return error,
    };
    let moved = transfer(fin, &mut from, fout, &mut to, len, once);
    if moved >= 0 {
        for (at, position) in [(off_in, from), (off_out, to)] {
            if let Some(position) = position {
                user_write!(at, i64, position);
            }
        }
    }
    moved
}

fn transfer(
    fin: i32,
    from: &mut Option<i64>,
    fout: i32,
    to: &mut Option<i64>,
    len: usize,
    once: bool,
) -> i64 {
    let mut buf = vec![0u8; CHUNK.min(len.max(1))];
    let mut done = 0usize;
    while done < len {
        let want = buf.len().min(len - done);
        let p = buf.as_mut_ptr() as u64;
        let n = match *from {
            Some(at) => fs::pread64([fin as u64, p, want as u64, at as u64, 0, 0]),
            None => fs::read_for_copy(fin, &mut buf[..want]),
        };
        if n <= 0 {
            return if done > 0 { done as i64 } else { n };
        }
        let mut w = 0i64;
        let mut stopped = None;
        while w < n {
            let (q, left) = (p + w as u64, (n - w) as u64);
            let m = match *to {
                Some(at) => fs::pwrite64([fout as u64, q, left, at as u64, 0, 0]),
                None => fs::write([fout as u64, q, left, 0, 0, 0]),
            };
            if m <= 0 {
                stopped = Some(m);
                break;
            }
            if let Some(at) = to {
                *at += m;
            }
            w += m;
        }
        done += w as usize;
        match from {
            Some(at) => *at += w,
            // The file position goes back over what was not written; a pipe
            // or a socket has none.
            None if w < n => {
                fs::lseek([fin as u64, (w - n) as u64, libc::SEEK_CUR as u64, 0, 0, 0]);
            }
            None => {}
        }
        if let Some(error) = stopped {
            return if done > 0 { done as i64 } else { error };
        }
        if once || (n as usize) < want {
            break;
        }
    }
    done as i64
}

pub(super) const SPLICE_F_NONBLOCK: u64 = 2;

/// splice(2) moves what one pass gives, as Linux does: into a pipe at most
/// the room it has (waiting only while it is full), out of a pipe or a
/// socket what one read returns. It does not go on to fill `len`: a
/// caller that splices into a pipe and only then drains it (FileUtils'
/// copy, which PackageInstaller's streamed installs use) would wait on
/// itself.
pub fn splice(a: [u64; 6]) -> i64 {
    let (fin, fout) = (a[0] as i32, a[2] as i32);
    let mut len = a[4] as usize;
    if len == 0 {
        return 0;
    }
    if let Err(error) = check_splice(fin, a[1], fout, a[3]) {
        return -(error as i64);
    }
    if let Some(room) = pipe_room(fout, a[5] & SPLICE_F_NONBLOCK != 0) {
        match room {
            Ok(room) => len = len.min(room),
            Err(e) => return e,
        }
    }
    copy(fin, a[1], fout, a[3], len, true)
}

/// `do_splice`'s checks: one end is a pipe, which has no offset; the other
/// has data to splice (`splice_read`, `splice_write`) and is not appended
/// to.
fn check_splice(fin: i32, off_in: u64, fout: i32, off_out: u64) -> Result<(), errno::Errno> {
    let mut pipes = [false; 2];
    for (at, (fd, write)) in [(fin, false), (fout, true)].into_iter().enumerate() {
        if !write && fs::is_directory(fd) {
            return Err(EINVAL);
        }
        fs::check_access(fd, write)?;
        let kind = fdtab::get(fd);
        if matches!(
            kind,
            Some(
                Kind::Event(_)
                    | Kind::Timer(_)
                    | Kind::Signal(_)
                    | Kind::Epoll(_)
                    | Kind::Inotify(_)
                    | Kind::PidFd(_)
                    | Kind::Bpf(_)
            )
        ) {
            return Err(EINVAL);
        }
        pipes[at] = super::poll::pipe(fd, kind.as_ref()).is_some();
    }
    match pipes {
        [false, false] => Err(EINVAL),
        [true, _] if off_in != 0 => Err(errno::ESPIPE),
        [_, true] if off_out != 0 => Err(errno::ESPIPE),
        [true, _] if fs::appends(fout) => Err(EINVAL),
        _ => Ok(()),
    }
}

/// The room a pipe `fd` has for a write that must not block: Darwin
/// reports a pipe's buffer as `st_blksize` and what it holds as
/// `st_size`. While it is full: EAGAIN when `nonblock`, else the wait for
/// room. None when `fd` is no pipe.
pub(super) fn pipe_room(fd: i32, nonblock: bool) -> Option<Result<usize, i64>> {
    loop {
        // SAFETY: fstat and poll of a guest fd into locals.
        unsafe {
            let mut st: libc::stat = std::mem::zeroed();
            if libc::fstat(fd, &mut st) < 0 || st.st_mode & libc::S_IFMT != libc::S_IFIFO {
                return None;
            }
            let room = (st.st_blksize as i64 - st.st_size).max(0) as usize;
            if room > 0 {
                return Some(Ok(room));
            }
            if nonblock {
                return Some(Err(-(EAGAIN as i64)));
            }
            let mut p = libc::pollfd {
                fd,
                events: libc::POLLOUT,
                revents: 0,
            };
            if crate::sys::blocking::poll(&mut p, 1, -1) < 0 {
                let error = errno::last();
                if error != errno::EINTR || crate::sys::signal::due() {
                    return Some(Err(-(error as i64)));
                }
            }
        }
    }
}

pub fn sendfile(a: [u64; 6]) -> i64 {
    copy(a[1] as i32, a[2], a[0] as i32, 0, a[3] as usize, false)
}

pub fn copy_file_range(a: [u64; 6]) -> i64 {
    if a[5] != 0 {
        return -(EINVAL as i64);
    }
    if let Err(error) = fs::check_copy_range(a[0] as i32, a[2] as i32) {
        return error;
    }
    copy(a[0] as i32, a[1], a[2] as i32, a[3], a[4] as usize, false)
}
