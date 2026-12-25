//! Darwin calls a guest signal must interrupt.
//!
//! A signal's carrier can arrive after a syscall's last look at the
//! attention flag and before the thread blocks in the kernel. Its handler
//! then finds host code and leaves the flag to the next exit check, and the
//! call sleeps through the signal. So the look and the `svc` are one region
//! of `trampoline.S`: a signal inside it moves the thread to the region's
//! end (`signal::act_now`), and a later one interrupts the kernel.
//!
//! The functions take and return what libc's do. A call that cannot block
//! never fails with EINTR, as on Linux. For the others EINTR can come
//! without a guest signal due, as from libc's: a caller that does not return
//! it to the guest asks `signal::due` or `signal::interrupted` before it
//! retries, which also takes the flag down.

use std::sync::atomic::AtomicU32;

use super::{park, signal, thread};
use crate::errno;

/// `linux_abi_wait` did not enter the kernel.
const NOT_ENTERED: i64 = i64::MIN;

unsafe extern "C" {
    fn linux_abi_wait(attn: *const AtomicU32, nr: u64, args: *const [u64; 6]) -> i64;
}

/// Darwin call `nr`; `may_block` is asked only when a signal came first.
unsafe fn call(nr: i32, args: [u64; 6], may_block: impl FnOnce() -> bool) -> isize {
    static DOWN: AtomicU32 = AtomicU32::new(0);
    // The threads of an ending process stay blocked until it is gone.
    let th = thread::current().filter(|th| th.accepts_signals());
    let attn = th.map_or(&DOWN, |th| th.sig.attention());
    // SAFETY: the caller's arguments for the call.
    let enter = |attn| unsafe { linux_abi_wait(attn, nr as u64, &args) };
    let mut result = enter(attn);
    let mut not_begun = false;
    if result == NOT_ENTERED {
        not_begun = may_block();
        if not_begun {
            result = -libc::EINTR as i64;
        }
        // Another signal moves the thread out again.
        while result == NOT_ENTERED {
            result = enter(&DOWN);
        }
    }
    if let Some(th) = th {
        signal::wait_not_begun(th, not_begun);
    }
    if result < 0 {
        // SAFETY: this thread's errno.
        unsafe { *libc::__error() = -result as i32 };
        return -1;
    }
    result as isize
}

/// Whether I/O on `fd` can wait: on a pipe, socket or terminal that is not
/// O_NONBLOCK.
fn waits(fd: i32) -> bool {
    // SAFETY: queries of a descriptor into a local.
    unsafe {
        let mut st: libc::stat = std::mem::zeroed();
        libc::fcntl(fd, libc::F_GETFL) & libc::O_NONBLOCK == 0
            && libc::fstat(fd, &mut st) == 0
            && match st.st_mode & libc::S_IFMT {
                libc::S_IFREG | libc::S_IFDIR | libc::S_IFBLK => false,
                libc::S_IFCHR => libc::isatty(fd) == 1,
                _ => true,
            }
    }
}

/// Whether opening `path` can wait for a FIFO's other end.
unsafe fn is_fifo(path: *const libc::c_char) -> bool {
    // SAFETY: caller's path; a query into a local.
    unsafe {
        let mut st: libc::stat = std::mem::zeroed();
        libc::stat(path, &mut st) == 0 && st.st_mode & libc::S_IFMT == libc::S_IFIFO
    }
}

/// Whether `fd` is connected already, which a second connect reports at once.
fn connected(fd: i32) -> bool {
    // SAFETY: a query into locals.
    unsafe {
        let mut address: libc::sockaddr_storage = std::mem::zeroed();
        let mut len = std::mem::size_of_val(&address) as libc::socklen_t;
        libc::getpeername(fd, (&raw mut address).cast(), &mut len) == 0
    }
}

macro_rules! calls {
    ($($name:ident($($arg:ident: $ty:ty),*) -> $ret:ty = $nr:literal, $may_block:expr;)*) => {$(
        /// # Safety
        /// As libc's.
        pub unsafe fn $name($($arg: $ty),*) -> $ret {
            let mut args = [0; 6];
            for (slot, value) in args.iter_mut().zip([$($arg as u64),*]) {
                *slot = value;
            }
            // SAFETY: caller contract.
            unsafe { call($nr, args, || $may_block) as $ret }
        }
    )*};
}

// The numbers are <sys/syscall.h>'s.
calls! {
    open(path: *const libc::c_char, flags: i32, mode: libc::c_uint) -> i32 = 5,
        flags & libc::O_NONBLOCK == 0 && is_fifo(path);
    read(fd: i32, buf: *mut libc::c_void, len: usize) -> isize = 3, waits(fd);
    write(fd: i32, buf: *const libc::c_void, len: usize) -> isize = 4, waits(fd);
    readv(fd: i32, iov: *const libc::iovec, count: i32) -> isize = 120, waits(fd);
    writev(fd: i32, iov: *const libc::iovec, count: i32) -> isize = 121, waits(fd);
    recv(fd: i32, buf: *mut libc::c_void, len: usize, flags: i32) -> isize = 29,
        flags & libc::MSG_DONTWAIT == 0 && waits(fd);
    recvmsg(fd: i32, msg: *mut libc::msghdr, flags: i32) -> isize = 27,
        flags & libc::MSG_DONTWAIT == 0 && waits(fd);
    sendmsg(fd: i32, msg: *const libc::msghdr, flags: i32) -> isize = 28,
        flags & libc::MSG_DONTWAIT == 0 && waits(fd);
    accept(fd: i32, addr: *mut libc::sockaddr, len: *mut libc::socklen_t) -> i32 = 30,
        waits(fd);
    connect(fd: i32, addr: *const libc::sockaddr, len: libc::socklen_t) -> i32 = 98,
        // An AF_UNIX one is taken or refused at once.
        // SAFETY: caller contract.
        i32::from((*addr).sa_family) != libc::AF_UNIX && waits(fd) && !connected(fd);
    poll_once(fds: *mut libc::pollfd, count: libc::nfds_t, ms: i32) -> i32 = 230, ms != 0;
    select_once(
        nfds: i32,
        read: *mut u32,
        write: *mut u32,
        except: *mut u32,
        timeout: *mut libc::timeval
    ) -> i32 = 93, true;
    kevent_once(
        kq: i32,
        changes: *const libc::kevent,
        change_count: i32,
        events: *mut libc::kevent,
        event_count: i32,
        timeout: *const libc::timespec
    ) -> i32 = 363,
        // SAFETY: caller contract.
        timeout.as_ref().is_none_or(|t| (t.tv_sec, t.tv_nsec) != (0, 0));
    wait4(pid: i32, status: *mut i32, options: i32, usage: *mut libc::rusage) -> i32 = 7,
        options & libc::WNOHANG == 0;
    waitid(kind: libc::idtype_t, id: libc::id_t, info: *mut libc::siginfo_t, options: i32) -> i32 = 173,
        options & libc::WNOHANG == 0;
    flock(fd: i32, operation: i32) -> i32 = 131, operation & libc::LOCK_NB == 0;
}

/// `n` of a wait, or what `look` finds ready when a signal ended it: Linux
/// looks at the files before it looks for a signal.
fn or_ready(n: i32, look: impl FnOnce() -> i32) -> i32 {
    if n < 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
        let ready = look();
        if ready != 0 {
            return ready;
        }
        // SAFETY: this thread's errno.
        unsafe { *libc::__error() = libc::EINTR };
    }
    n
}

/// Darwin lets a timed wait end late, by a quarter of its timeout up to 2 ms
/// for poll and kevent. The nanoseconds to ask for so that the latest end is
/// `left` from now. One that ends sooner waits again.
fn early(left: u64) -> u64 {
    match left {
        // Linux's own slack.
        ..50_000 => left,
        _ => left - (left / 5).min(2_000_000),
    }
}

/// Waits for what `fds` ask for a time poll's milliseconds are too long for.
/// Poll then tells what is ready.
unsafe fn select_briefly(fds: &[libc::pollfd], left: u64) -> i32 {
    let words = fds.iter().map(|p| p.fd.max(0) as usize / 32 + 1).max();
    let mut sets = [
        libc::POLLIN | libc::POLLRDNORM,
        libc::POLLOUT,
        libc::POLLPRI,
    ]
    .map(|events| {
        let mut set = vec![0u32; words.unwrap_or(0)];
        for p in fds.iter().filter(|p| p.fd >= 0 && p.events & events != 0) {
            set[p.fd as usize / 32] |= 1 << (p.fd % 32);
        }
        set
    });
    let [read, write, except] = sets.each_mut().map(|set| set.as_mut_ptr());
    // Select ends late by half of its timeout.
    let mut timeout = libc::timeval {
        tv_sec: 0,
        tv_usec: (left / 1500).max(1) as i32,
    };
    // SAFETY: sets of `words` words, and a local.
    unsafe { select_once(sets[0].len() as i32 * 32, read, write, except, &mut timeout) }
}

/// Polls for `timeout` nanoseconds, or without end if that is negative.
///
/// # Safety
/// As libc's.
pub unsafe fn poll(fds: *mut libc::pollfd, count: libc::nfds_t, timeout: i64) -> i32 {
    // SAFETY: caller contract.
    let once = |ms| unsafe { or_ready(poll_once(fds, count, ms), || poll_once(fds, count, 0)) };
    let Ok(timeout) = u64::try_from(timeout) else {
        return once(-1);
    };
    let deadline = park::after(timeout);
    loop {
        let left = deadline.left().min(timeout);
        let ms = (early(left) / 1_000_000).min(i32::MAX as u64) as i32;
        if left == 0 || ms > 0 {
            let n = once(ms);
            if n != 0 || left == 0 {
                return n;
            }
            continue;
        }
        // SAFETY: caller contract.
        let n = unsafe { select_briefly(std::slice::from_raw_parts(fds, count as usize), left) };
        if n < 0 && errno::last() == errno::EINTR {
            return or_ready(n, || once(0));
        }
        if n != 0 {
            // What only select finds ready, or refuses, is left to poll.
            let n = match once(0) {
                0 => once(1),
                n => n,
            };
            if n != 0 {
                return n;
            }
        }
    }
}

/// # Safety
/// As libc's.
pub unsafe fn kevent(
    kq: i32,
    events: *mut libc::kevent,
    event_count: i32,
    timeout: *const libc::timespec,
) -> i32 {
    let once = |timeout: *const libc::timespec| {
        // SAFETY: caller contract.
        unsafe { kevent_once(kq, std::ptr::null(), 0, events, event_count, timeout) }
    };
    let timespec = |ns: u64| libc::timespec {
        tv_sec: (ns / 1_000_000_000) as i64,
        tv_nsec: (ns % 1_000_000_000) as i64,
    };
    let look = || once(&timespec(0));
    // SAFETY: caller contract.
    let Some(timeout) = (unsafe { timeout.as_ref() }) else {
        return or_ready(once(std::ptr::null()), look);
    };
    let ns = (timeout.tv_sec as u64)
        .saturating_mul(1_000_000_000)
        .saturating_add(timeout.tv_nsec as u64);
    if ns == 0 {
        return look();
    }
    let deadline = park::after(ns);
    loop {
        let left = deadline.left();
        let n = or_ready(once(&timespec(early(left))), look);
        if n != 0 || left == 0 {
            return n;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    /// The median lateness of `wait` for `timeout`: the least of a few, for
    /// a busy Mac wakes every thread late for a while.
    fn lateness(timeout: Duration, wait: impl Fn(u64)) -> Duration {
        let median = || {
            let mut late: Vec<_> = (0..15)
                .map(|_| {
                    let started = Instant::now();
                    wait(timeout.as_nanos() as u64);
                    started.elapsed().checked_sub(timeout).expect("too early")
                })
                .collect();
            late.sort();
            late[7]
        };
        let mut least = median();
        for _ in 0..20 {
            if least < LIMIT {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
            least = least.min(median());
        }
        least
    }

    const LIMIT: Duration = Duration::from_micros(450);

    #[test]
    fn timeouts_are_on_time() {
        let mut pipe = [0; 2];
        // SAFETY: fresh descriptors, closed below.
        let kq = unsafe {
            assert_eq!(libc::pipe(pipe.as_mut_ptr()), 0);
            libc::kqueue()
        };
        for us in [300, 1000, 3000, 10_000, 25_000] {
            let timeout = Duration::from_micros(us);
            let poll = lateness(timeout, |ns| {
                let mut fds = libc::pollfd {
                    fd: pipe[0],
                    events: libc::POLLIN,
                    revents: 0,
                };
                // SAFETY: one local pollfd.
                assert_eq!(unsafe { poll(&mut fds, 1, ns as i64) }, 0);
            });
            let kevent = lateness(timeout, |ns| {
                let timeout = libc::timespec {
                    tv_sec: 0,
                    tv_nsec: ns as i64,
                };
                // SAFETY: room for one event.
                let n = unsafe { kevent(kq, &mut std::mem::zeroed(), 1, &timeout) };
                assert_eq!(n, 0);
            });
            assert!(poll < LIMIT && kevent < LIMIT, "{us}: {poll:?} {kevent:?}");
        }
        for fd in pipe.into_iter().chain([kq]) {
            // SAFETY: ours.
            unsafe { libc::close(fd) };
        }
    }

    #[test]
    fn a_poll_reports_what_becomes_ready_in_its_last_millisecond() {
        let mut pipe = [0; 2];
        // SAFETY: fresh descriptors, closed below.
        assert_eq!(unsafe { libc::pipe(pipe.as_mut_ptr()) }, 0);
        let mut fds = libc::pollfd {
            fd: pipe[0],
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: local descriptors and a pollfd.
        unsafe {
            assert_eq!(libc::write(pipe[1], [1u8].as_ptr().cast(), 1), 1);
            assert_eq!(poll(&mut fds, 1, 900_000), 1);
            assert_eq!(fds.revents, libc::POLLIN);
            libc::close(pipe[1]);
            libc::close(pipe[0]);
            // A closed descriptor, as poll reports it.
            assert_eq!(poll(&mut fds, 1, 900_000), 1);
            assert_eq!(fds.revents, libc::POLLNVAL);
        }
    }
}
