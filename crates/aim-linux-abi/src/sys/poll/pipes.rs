//! Readiness of pipes.

use super::*;

fn is_fifo(fd: i32) -> bool {
    // SAFETY: fstat into a local struct.
    unsafe {
        let mut status: libc::stat = std::mem::zeroed();
        libc::fstat(fd, &mut status) == 0 && status.st_mode & libc::S_IFMT == libc::S_IFIFO
    }
}

/// The ends of a pipe or FIFO a descriptor holds, whose Darwin readiness
/// differs from `pipe_poll`'s.
#[derive(Clone, Copy)]
pub(in crate::sys) enum PipeEnd {
    Read,
    Write,
    /// A FIFO open for both.
    Both,
}

/// Which ends of a pipe or FIFO host `fd` holds, by its access mode.
fn pipe_end(fd: i32) -> Option<PipeEnd> {
    if !is_fifo(fd) {
        return None;
    }
    // SAFETY: F_GETFL on a host descriptor.
    match unsafe { libc::fcntl(fd, libc::F_GETFL) } & libc::O_ACCMODE {
        libc::O_RDONLY => Some(PipeEnd::Read),
        libc::O_WRONLY => Some(PipeEnd::Write),
        _ => Some(PipeEnd::Both),
    }
}

/// The pipe ends of an untyped guest fd on its host descriptor `host`: a
/// typed one's host socket or kqueue (a pidfd's, which Darwin stats as a
/// FIFO, included) is never a FIFO.
pub(in crate::sys) fn pipe(host: i32, kind: Option<&crate::sys::fdtab::Kind>) -> Option<PipeEnd> {
    kind.is_none().then(|| pipe_end(host)).flatten()
}

/// The bytes queued in pipe read end `fd`.
fn pipe_queued(fd: i32) -> i32 {
    let mut queued = 0;
    // SAFETY: FIONREAD into a local int.
    unsafe { libc::ioctl(fd, libc::FIONREAD, &mut queued) };
    queued
}

/// A hung-up pipe end's Darwin poll `revents` as `pipe_poll` reports
/// them. A read end is readable only with data queued, where Darwin's is
/// also once its writers are gone. A write end whose readers are gone,
/// which Darwin reports as hung up and, when asked, readable, is POLLERR
/// and writable alone. Linux keeps the buffer, so a full one is not
/// writable; Darwin frees it with its last reader, and that reader's
/// description, which may close in any process sharing it, exit and
/// SIGKILL included, was the only record of the count: the write end's
/// `st_size`, FIONREAD and EVFILT_WRITE data are all 0 afterwards (#2815).
pub(super) fn pipe_revents(end: PipeEnd, fd: i32, revents: i16) -> i16 {
    match end {
        PipeEnd::Read if pipe_queued(fd) == 0 => revents & !(POLLIN | POLLRDNORM),
        PipeEnd::Write => POLLERR | libc::POLLOUT,
        PipeEnd::Read | PipeEnd::Both => revents,
    }
}
