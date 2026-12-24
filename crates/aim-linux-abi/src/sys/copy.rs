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
                // What a pipe or a socket gave cannot go back.
                if from.is_none() && !seekable(fin) && finish(fout, &buf[w as usize..n as usize]) {
                    w = n;
                } else {
                    stopped = Some(m);
                }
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
            // The file position goes back over what was not written.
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

fn seekable(fd: i32) -> bool {
    // SAFETY: a query on a guest fd.
    unsafe { libc::lseek(fd, 0, libc::SEEK_CUR) >= 0 }
}

/// Write `rest` to a pipe or a socket whatever its flags or a signal say;
/// false for another kind of file, or when it takes no more. The room was
/// looked up first ([`room`]), so only another writer makes this wait.
fn finish(fd: i32, mut rest: &[u8]) -> bool {
    if room(fd, false).is_none() {
        return false;
    }
    while !rest.is_empty() {
        // SAFETY: a write of our own buffer to a guest fd, and a poll of it.
        unsafe {
            let n = libc::write(fd, rest.as_ptr().cast(), rest.len());
            if n >= 0 {
                rest = &rest[n as usize..];
            } else if errno::last() == EAGAIN {
                let mut p = libc::pollfd {
                    fd,
                    events: libc::POLLOUT,
                    revents: 0,
                };
                libc::poll(&mut p, 1, -1);
            } else if errno::last() != errno::EINTR {
                return false;
            }
        }
    }
    true
}

pub(super) const SPLICE_F_NONBLOCK: u64 = 2;

/// splice(2) moves what one pass gives, as Linux does: into a pipe at most
/// the room it has (waiting only while it is full), out of a pipe or a
/// socket what one read returns, and no more than a socket it goes to has
/// room for: the rest stays in the pipe. It does not go on to fill `len`: a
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
    let nonblock = |fd| a[5] & SPLICE_F_NONBLOCK != 0 || fdtab::nonblocking(fd);
    match pipe_holds(fin, nonblock(fin)) {
        Some(Ok(0)) => return 0,
        Some(Err(e)) => return e,
        _ => {}
    }
    if let Some(room) = room(fout, nonblock(fout)) {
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
        let st = pipe_stat(fd)?;
        let room = (st.st_blksize as i64 - st.st_size).max(0) as usize;
        if room > 0 {
            return Some(Ok(room));
        }
        if let Err(e) = wait(fd, libc::POLLOUT, nonblock) {
            return Some(Err(e));
        }
    }
}

/// What a pipe `fd` holds; 0 at its end. While it is empty: EAGAIN when
/// `nonblock`, else the wait for data. None when `fd` is no pipe.
fn pipe_holds(fd: i32, nonblock: bool) -> Option<Result<usize, i64>> {
    loop {
        let holds = pipe_stat(fd)?.st_size as usize;
        if holds > 0 {
            return Some(Ok(holds));
        }
        match wait(fd, libc::POLLIN, nonblock) {
            Err(e) => return Some(Err(e)),
            // The last writer may have written before it went.
            Ok(events) if events & libc::POLLHUP != 0 => {
                return Some(Ok(pipe_stat(fd)?.st_size as usize));
            }
            Ok(_) => {}
        }
    }
}

fn pipe_stat(fd: i32) -> Option<libc::stat> {
    // SAFETY: fstat of a guest fd into a local.
    unsafe {
        let mut st: libc::stat = std::mem::zeroed();
        (libc::fstat(fd, &mut st) == 0 && st.st_mode & libc::S_IFMT == libc::S_IFIFO).then_some(st)
    }
}

/// [`pipe_room`] of a pipe or a socket.
fn room(fd: i32, nonblock: bool) -> Option<Result<usize, i64>> {
    pipe_room(fd, nonblock).or_else(|| socket_room(fd, nonblock))
}

/// As [`pipe_room`], for a socket. Its room is what a kqueue says a write
/// has; a socket that takes no more has any, for the write to fail.
fn socket_room(fd: i32, nonblock: bool) -> Option<Result<usize, i64>> {
    // SAFETY: calls on a guest fd and our own kqueue, with locals.
    unsafe {
        let mut st: libc::stat = std::mem::zeroed();
        if libc::fstat(fd, &mut st) < 0 || st.st_mode & libc::S_IFMT != libc::S_IFSOCK {
            return None;
        }
        if let Err(e) = wait(fd, libc::POLLOUT, nonblock) {
            return Some(Err(e));
        }
        let kq = libc::kqueue();
        if kq < 0 {
            return Some(Err(-(errno::last() as i64)));
        }
        let change = libc::kevent {
            ident: fd as usize,
            filter: libc::EVFILT_WRITE,
            flags: libc::EV_ADD,
            fflags: 0,
            data: 0,
            udata: std::ptr::null_mut(),
        };
        let mut event = change;
        let now = std::mem::zeroed();
        let n = libc::kevent(kq, &change, 1, &mut event, 1, &now);
        libc::close(kq);
        Some(Ok(
            if n == 1 && event.flags & (libc::EV_EOF | libc::EV_ERROR) == 0 {
                event.data.max(1) as usize
            } else {
                usize::MAX
            },
        ))
    }
}

/// Wait until `fd` has one of `events`, and return those it has; EAGAIN
/// instead when `nonblock`.
fn wait(fd: i32, events: i16, nonblock: bool) -> Result<i16, i64> {
    loop {
        let mut p = libc::pollfd {
            fd,
            events,
            revents: 0,
        };
        let timeout = if nonblock { 0 } else { -1 };
        // SAFETY: a poll of a local.
        match unsafe { crate::sys::blocking::poll(&mut p, 1, timeout) } {
            0 => return Err(-(EAGAIN as i64)),
            1.. => return Ok(p.revents),
            _ => {
                let error = errno::last();
                if error != errno::EINTR || crate::sys::signal::due() {
                    return Err(-(error as i64));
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
