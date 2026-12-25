//! Readiness of pipes.

use super::*;

/// `sys/fcntl.h`, not in libc.
const F_SETNOSIGPIPE: i32 = 73;
const F_GETNOSIGPIPE: i32 = 74;

/// The bytes Linux's pipe(7) writes whole or not at all, a page: a pipe is
/// writable once it has a free one. Darwin's are 512.
pub(in crate::sys) const PIPE_BUF: usize = 4096;

unsafe extern "C" {
    /// select(2) without the FD_SETSIZE limit on descriptors.
    #[link_name = "select$DARWIN_EXTSN"]
    fn select_unlimited(
        nfds: i32,
        read: *mut u32,
        write: *mut u32,
        except: *mut u32,
        timeout: *mut libc::timeval,
    ) -> i32;
}

/// The ends of a pipe or FIFO a descriptor holds, whose Darwin readiness
/// differs from `pipe_poll`'s.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(in crate::sys) enum PipeEnd {
    Read,
    Write,
    /// A FIFO open for both.
    Both,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(in crate::sys) struct Pipe {
    pub(in crate::sys) end: PipeEnd,
    /// A named FIFO, a pair of sockets to Darwin.
    pub(in crate::sys) named: bool,
    /// Which lock its writers take ([`aim_storage::pipe_lock`]).
    pub(in crate::sys) lock: u8,
}

impl Pipe {
    /// The events of the end that Darwin's readiness is asked for: never
    /// POLLPRI, POLLRDBAND or POLLWRBAND, which Darwin's is whenever
    /// readable or writable, nor POLLRDHUP, a read end never writable, and
    /// a write end not readable, each of which a named FIFO's is on Darwin
    /// (`pipe_poll`). An unnamed pipe's write end is so only once its
    /// readers are gone, which wakes its poller ([`pipe_revents`]).
    pub(in crate::sys) fn reportable(self) -> i16 {
        match self.end {
            PipeEnd::Read => POLLIN | POLLRDNORM,
            PipeEnd::Write if self.named => POLLOUT | POLLWRNORM,
            PipeEnd::Write | PipeEnd::Both => POLLIN | POLLRDNORM | POLLOUT | POLLWRNORM,
        }
    }

    /// The bytes a write end, host `fd`, has room for: any number once its
    /// readers are gone, for the write to fail.
    pub(in crate::sys) fn room(self, fd: i32) -> usize {
        if self.named {
            return if self.widowed(fd) != 0 {
                usize::MAX
            } else {
                write_room(fd)
            };
        }
        // SAFETY: fstat into a local struct.
        let held = unsafe {
            let mut status: libc::stat = std::mem::zeroed();
            libc::fstat(fd, &mut status);
            status.st_size
        };
        // Darwin's buffer grows to PIPE_SIZE as it is written.
        (crate::sys::fs::PIPE_SIZE - held).max(0) as usize
    }

    /// Whether a write end, host `fd`, has room for fewer than `len` bytes.
    pub(in crate::sys) fn lacks(self, fd: i32, len: usize) -> bool {
        self.end != PipeEnd::Read && self.room(fd) < len
    }

    /// Whether an unnamed pipe's write end, host `fd`, is writable though
    /// its EVFILT_WRITE knote, which measures the buffer Darwin has yet to
    /// grow, does not fire.
    pub(in crate::sys) fn grows(self, fd: i32) -> bool {
        // SAFETY: fstat into a local struct.
        let status = unsafe {
            let mut status: libc::stat = std::mem::zeroed();
            libc::fstat(fd, &mut status);
            status
        };
        let page = PIPE_BUF as i64;
        self.end == PipeEnd::Write
            && !self.named
            && status.st_size + page > status.st_blksize as i64
            && status.st_size + page <= crate::sys::fs::PIPE_SIZE
    }

    /// Take POLLOUT from `h`, a host poll of the end, if a write of
    /// [`PIPE_BUF`] would not fit; whether it was taken.
    pub(super) fn full(self, h: &mut libc::pollfd) -> bool {
        let full = h.revents & libc::POLLOUT != 0 && self.lacks(h.fd, PIPE_BUF);
        if full {
            h.revents &= !libc::POLLOUT;
        }
        full
    }

    /// Whether Darwin's poll and knotes miss the other end's close: a named
    /// FIFO's. One open for both is its own other end.
    pub(in crate::sys) fn unwatched(self) -> bool {
        self.named && !matches!(self.end, PipeEnd::Both)
    }

    /// What `pipe_poll` reports of an [`unwatched`](Self::unwatched) end,
    /// host `fd`, whose other end is gone: POLLHUP for a read end, POLLERR
    /// for a write end. Darwin keeps the hangup in the FIFO itself, whoever
    /// closed it, until the other end is opened again: a read end is then
    /// readable to select with nothing queued, which with data queued tells
    /// nothing, and a write of no bytes fails.
    pub(in crate::sys) fn widowed(self, fd: i32) -> i16 {
        if !self.unwatched() {
            return 0;
        }
        match self.end {
            // Queued data read by another reader meanwhile is no hangup.
            PipeEnd::Read
                if pipe_queued(fd) == 0
                    && readable(fd, Some(std::time::Duration::ZERO)) == Ok(true)
                    && pipe_queued(fd) == 0 =>
            {
                POLLHUP
            }
            // SAFETY: a write of no bytes. Its description raises no SIGPIPE
            // from here on; [`raise_sigpipe`] does for the guest's writes.
            PipeEnd::Write
                if unsafe {
                    libc::fcntl(fd, F_SETNOSIGPIPE, 1) == 0
                        && libc::write(fd, std::ptr::null(), 0) < 0
                } && errno::last() == errno::EPIPE =>
            {
                POLLERR
            }
            _ => 0,
        }
    }
}

/// The room for a write to socket or named FIFO `fd`, as a kqueue counts
/// it: 0 while Darwin finds it not writable, and any for one that takes no
/// more, for the write to fail.
pub(in crate::sys) fn write_room(fd: i32) -> usize {
    // SAFETY: calls on a guest fd and our own kqueue, with locals.
    unsafe {
        let kq = libc::kqueue();
        if kq < 0 {
            return 0;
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
        match n {
            1 if event.flags & (libc::EV_EOF | libc::EV_ERROR) == 0 => event.data as usize,
            1 => usize::MAX,
            _ => 0,
        }
    }
}

/// Wait for select(2) to find `fd` readable; false on timeout.
fn readable(fd: i32, timeout: Option<std::time::Duration>) -> Result<bool, errno::Errno> {
    let mut set = vec![0u32; fd as usize / 32 + 1];
    set[fd as usize / 32] = 1 << (fd % 32);
    let mut timeout = timeout.map(|t| libc::timeval {
        tv_sec: t.as_secs() as i64,
        tv_usec: t.subsec_micros() as i32,
    });
    // SAFETY: a set that covers fd, and a local timeout.
    match unsafe {
        select_unlimited(
            fd + 1,
            set.as_mut_ptr(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            timeout.as_mut().map_or(std::ptr::null_mut(), |t| t),
        )
    } {
        n if n < 0 => Err(errno::last()),
        n => Ok(n > 0),
    }
}

/// Whether the FIFO of `fd` has a writer: a read, to no buffer, of another
/// description of it returns 0 only without one. None if it cannot be
/// opened, as after its unlink.
fn has_writer(fd: i32) -> Option<bool> {
    use std::os::fd::FromRawFd;
    // SAFETY: fstat into a local, an open owned here, and a read whose
    // buffer is in Darwin's unmapped first page.
    unsafe {
        let mut st: libc::stat = std::mem::zeroed();
        if libc::fstat(fd, &mut st) < 0 {
            return None;
        }
        let path = std::ffi::CString::new(format!("/.vol/{}/{}", st.st_dev, st.st_ino)).unwrap();
        let flags = libc::O_RDONLY | libc::O_NONBLOCK | libc::O_CLOEXEC;
        let other = libc::open(path.as_ptr(), flags);
        if other < 0 {
            return None;
        }
        let other = std::os::fd::OwnedFd::from_raw_fd(other);
        Some(libc::read(other.as_raw_fd(), std::ptr::without_provenance_mut(1), 1) != 0)
    }
}

/// Before a read of named FIFO `fd`: its end or an error, or None to read.
/// Darwin forgets the hangup [`Pipe::widowed`] reports once a read returns
/// 0, so none that would is made: a blocking one waits here.
pub(in crate::sys) fn fifo_end(pipe: Pipe, fd: i32) -> Option<i64> {
    if !matches!(pipe.end, PipeEnd::Read) || !pipe.named {
        return None;
    }
    loop {
        if pipe.widowed(fd) != 0 {
            return Some(0);
        }
        if pipe_queued(fd) != 0 || crate::sys::fdtab::nonblocking(fd) {
            return None;
        }
        if !has_writer(fd)? {
            return Some(0);
        }
        if let Err(error) = readable(fd, None) {
            return Some(-(error as i64));
        }
    }
}

/// A write to `fd` failed with EPIPE: raise the SIGPIPE that
/// [`Pipe::widowed`] made its description leave to us.
pub(in crate::sys) fn raise_sigpipe(fd: i32) {
    // SAFETY: directing SIGPIPE at the calling thread, as Linux does.
    unsafe {
        if libc::fcntl(fd, F_GETNOSIGPIPE) == 1 {
            libc::pthread_kill(libc::pthread_self(), libc::SIGPIPE);
        }
    }
}

/// Whether Darwin's poll misses an event of one of `pins`: a hangup of a
/// named FIFO's `pipes` end, the read that makes room for one of `writers`,
/// or either of what an epoll watches.
pub(super) fn unwatched(
    writers: &room::Writers,
    pins: &[Option<crate::sys::fdtab::Pinned>],
    pipes: &[Option<Pipe>],
) -> bool {
    writers.any()
        || pipes.iter().flatten().any(|pipe| pipe.unwatched())
        || pins.iter().flatten().any(|pin| match pin.kind() {
            Some(crate::sys::fdtab::Kind::Epoll(ep)) => {
                let (ready, unwatched) = crate::sys::epoll::polled(ep, None);
                ready || unwatched
            }
            _ => false,
        })
}

/// Add to `h`, a host poll of `pin`, the events Darwin's poll misses
/// ([`unwatched`]), `asked` ([`peers`]) among them, and take an epoll's back
/// that are gone.
pub(super) fn missed_revents(
    pin: Option<&crate::sys::fdtab::Pinned>,
    pipe: Option<Pipe>,
    h: &mut libc::pollfd,
    asked: &[u64],
) {
    if let Some(pipe) = pipe {
        h.revents |= pipe.widowed(h.fd);
    }
    if let Some(crate::sys::fdtab::Kind::Epoll(ep)) = pin.and_then(|pin| pin.kind())
        && h.events & (POLLIN | POLLRDNORM) != 0
    {
        let read = POLLIN | POLLRDNORM;
        let fired = h.revents & read != 0;
        h.revents &= !read;
        if crate::sys::epoll::readable(h.fd, ep, fired, asked) {
            h.revents |= read;
        }
    }
}

/// What other processes find ready in the epolls among `pins` that `host`
/// polls for reading, whose wakes it adds to `host` if this is to `wait`.
pub(super) fn peers(
    pins: &[Option<crate::sys::fdtab::Pinned>],
    host: &mut Vec<libc::pollfd>,
    wait: bool,
) -> Result<crate::sys::epoll::Peers, errno::Errno> {
    let read = pins.iter().zip(host.iter()).filter_map(|(pin, h)| {
        match pin.as_ref().and_then(|pin| pin.kind()) {
            Some(crate::sys::fdtab::Kind::Epoll(ep)) if h.events & (POLLIN | POLLRDNORM) != 0 => {
                Some(ep)
            }
            _ => None,
        }
    });
    let peers = crate::sys::epoll::Peers::ask(read, wait)?;
    host.extend(peers.pollfds());
    Ok(peers)
}

/// Whether an [`unwatched`](Pipe::unwatched) end of `pipes`, polled as
/// `host`, has lost its other end.
pub(super) fn hung_up(host: &[libc::pollfd], pipes: &[Option<Pipe>]) -> bool {
    host.iter()
        .zip(pipes)
        .any(|(h, pipe)| pipe.is_some_and(|pipe| pipe.widowed(h.fd) != 0))
}

/// The waits of a poll with an [`unwatched`](Pipe::unwatched) end, which
/// Darwin wakes nothing but select and a blocked read or write for: they
/// look again after 1 ms, then ever less often.
pub(in crate::sys) struct Recheck(i64);

impl Recheck {
    const MAX: i64 = 64_000_000;

    pub(in crate::sys) fn new() -> Self {
        Self(1_000_000)
    }

    /// The next wait's nanoseconds, of the `left` ones (-1 for no limit).
    pub(in crate::sys) fn next(&mut self, left: i64) -> i64 {
        let wait = self.0;
        self.0 = (wait * 2).min(Self::MAX);
        if left < 0 { wait } else { wait.min(left) }
    }
}

/// The pipe ends of an untyped guest fd on its host descriptor `host`: a
/// typed one's host socket or kqueue (a pidfd's, which Darwin stats as a
/// FIFO, included) is never a FIFO.
pub(in crate::sys) fn pipe(host: i32, kind: Option<&crate::sys::fdtab::Kind>) -> Option<Pipe> {
    if kind.is_some() {
        return None;
    }
    // SAFETY: fstat into a local struct.
    let status = unsafe {
        let mut status: libc::stat = std::mem::zeroed();
        (libc::fstat(host, &mut status) == 0).then_some(status)
    }?;
    pipe_of(host, &status)
}

/// The pipe ends of an untyped guest fd whose host descriptor `host` has
/// `status`.
pub(in crate::sys) fn pipe_of(host: i32, status: &libc::stat) -> Option<Pipe> {
    if status.st_mode & libc::S_IFMT != libc::S_IFIFO {
        return None;
    }
    // By its access mode.
    // SAFETY: F_GETFL on a host descriptor.
    let end = match unsafe { libc::fcntl(host, libc::F_GETFL) } & libc::O_ACCMODE {
        libc::O_RDONLY => PipeEnd::Read,
        libc::O_WRONLY => PipeEnd::Write,
        _ => PipeEnd::Both,
    };
    Some(Pipe {
        end,
        // An unnamed pipe has no device or link.
        named: status.st_nlink != 0 || status.st_dev != 0,
        lock: aim_storage::pipe_lock::index(status.st_dev, status.st_ino),
    })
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
