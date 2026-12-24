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

use super::{signal, thread};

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
        waits(fd) && !connected(fd);
    poll_once(fds: *mut libc::pollfd, count: libc::nfds_t, ms: i32) -> i32 = 230, ms != 0;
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

/// # Safety
/// As libc's.
pub unsafe fn poll(fds: *mut libc::pollfd, count: libc::nfds_t, ms: i32) -> i32 {
    // SAFETY: caller contract.
    unsafe { or_ready(poll_once(fds, count, ms), || poll_once(fds, count, 0)) }
}

/// # Safety
/// As libc's.
pub unsafe fn kevent(
    kq: i32,
    changes: *const libc::kevent,
    change_count: i32,
    events: *mut libc::kevent,
    event_count: i32,
    timeout: *const libc::timespec,
) -> i32 {
    let once = |timeout| {
        // SAFETY: caller contract.
        unsafe { kevent_once(kq, changes, change_count, events, event_count, timeout) }
    };
    let zero = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    or_ready(once(timeout), || once(&zero))
}
