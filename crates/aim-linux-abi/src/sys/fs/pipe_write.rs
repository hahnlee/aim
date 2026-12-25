//! Writes to pipes and FIFOs: up to [`PIPE_BUF`] bytes whole or not at all,
//! as pipe(7) has them, where Darwin writes what fits beyond 512. The room
//! is looked at and written to under the pipe's lock
//! ([`aim_storage::pipe_lock`]), so no other guest writer takes it in
//! between; what has none yet waits for it without the lock.

use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

use super::vectored::skip;
use super::*;
use crate::sys::blocking;
use crate::sys::poll::{PIPE_BUF, Pipe, Recheck, raise_sigpipe};
use aim_storage::private_fd::PrivateFd;

fn total(iov: &[libc::iovec]) -> usize {
    iov.iter()
        .fold(0, |n: usize, v| n.saturating_add(v.iov_len))
}

/// `pipe_write` of the end `pipe`, host `fd`.
pub(in crate::sys) fn write(pipe: Pipe, fd: i32, iov: &[libc::iovec]) -> i64 {
    put(pipe, fd, iov, true)
}

/// As [`write`], but whatever the flags of `fd` or a signal say; false when
/// it takes no more.
pub(in crate::sys) fn finish(pipe: Pipe, fd: i32, bytes: &[u8]) -> bool {
    let iov = [libc::iovec {
        iov_base: bytes.as_ptr() as *mut _,
        iov_len: bytes.len(),
    }];
    put(pipe, fd, &iov, false) == bytes.len() as i64
}

fn put(pipe: Pipe, fd: i32, iov: &[libc::iovec], stops: bool) -> i64 {
    let len = total(iov);
    let mut done = 0;
    let mut room = None;
    while done < len {
        let result = match fit(pipe, fd, &skip(iov, done)) {
            0 if stops && fdtab::nonblocking(fd) => -(errno::EAGAIN as i64),
            0 => {
                let room = match &mut room {
                    Some(room) => room,
                    None => match Room::watch(pipe, fd, PIPE_BUF.min(len - done)) {
                        Ok(watch) => room.insert(watch),
                        Err(error) => return -(error as i64),
                    },
                };
                room.wait()
            }
            n => n,
        };
        match result {
            n if n >= 0 => done += n as usize,
            n if n == -(errno::EINTR as i64) && !(stops && crate::sys::signal::due()) => {}
            n => {
                if n == -(errno::EPIPE as i64) {
                    raise_sigpipe(fd);
                }
                return if done > 0 { done as i64 } else { n };
            }
        }
    }
    done as i64
}

/// Write of `iov` what there is room for now: up to [`PIPE_BUF`] bytes only
/// whole.
fn fit(pipe: Pipe, fd: i32, iov: &[libc::iovec]) -> i64 {
    let _lock = match aim_storage::pipe_lock::lock(pipe.lock) {
        Ok(lock) => lock,
        Err(error) => {
            return -(errno::from_darwin(error.raw_os_error().unwrap_or(libc::EIO)) as i64);
        }
    };
    let (len, room) = (total(iov), pipe.room(fd));
    if room == 0 || room < len && len <= PIPE_BUF {
        return 0;
    }
    let iov = super::vectored::cut(iov, room as u64);
    // SAFETY: the caller validated the guest's buffers. There is room, so
    // nothing waits.
    errno::check(unsafe { libc::writev(fd, iov.as_ptr(), iov.len() as i32) } as i64)
}

/// The wait for a pipe's room: an edge-triggered knote, which fires for the
/// room there is and then for each read that leaves enough.
struct Room {
    kq: PrivateFd,
    /// Darwin tells a named FIFO's knote nothing of its readers' close.
    recheck: Option<Recheck>,
}

impl Room {
    fn watch(pipe: Pipe, fd: i32, len: usize) -> Result<Self, errno::Errno> {
        let kq = PrivateFd::allocate(|| {
            // SAFETY: a new kqueue, owned from here.
            let kq = unsafe { libc::kqueue() };
            if kq < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(unsafe { OwnedFd::from_raw_fd(kq) })
        })
        .map_err(|error| errno::from_darwin(error.raw_os_error().unwrap_or(libc::EIO)))?;
        let change = libc::kevent {
            ident: fd as usize,
            filter: libc::EVFILT_WRITE,
            flags: libc::EV_ADD | libc::EV_CLEAR,
            fflags: libc::NOTE_LOWAT,
            data: len as isize,
            udata: std::ptr::null_mut(),
        };
        // SAFETY: one change of a local.
        let added = unsafe {
            libc::kevent(
                kq.as_raw_fd(),
                &change,
                1,
                std::ptr::null_mut(),
                0,
                std::ptr::null(),
            )
        };
        if added < 0 {
            return Err(errno::last());
        }
        Ok(Self {
            kq,
            recheck: pipe.unwatched().then(Recheck::new),
        })
    }

    /// 0 once the room is to be looked at again, or an error.
    fn wait(&mut self) -> i64 {
        let timeout = self.recheck.as_mut().map(|recheck| libc::timespec {
            tv_sec: 0,
            tv_nsec: recheck.next(-1),
        });
        // SAFETY: an event and a timeout, both local.
        let n = unsafe {
            blocking::kevent(
                self.kq.as_raw_fd(),
                &mut std::mem::zeroed(),
                1,
                timeout
                    .as_ref()
                    .map_or(std::ptr::null(), std::ptr::from_ref),
            )
        };
        errno::check(n as i64).min(0)
    }
}
