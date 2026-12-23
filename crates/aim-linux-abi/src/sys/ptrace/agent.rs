//! The agent: how other processes reach this one's threads, memory and
//! `/proc` state, which Darwin keeps from them.
//!
//! A process of a pid namespace listens on `<pid>.sock` in the namespace's
//! `by-pid` directory, served by a host thread, once a peer asks for it:
//! the peer rings with SIGINFO, which Linux lacks (so no guest sends it)
//! and which a GCD signal source here takes without a thread of its own
//! ([`start`], [`connect`]). Making the socket costs file system work that
//! every process start and fork would otherwise pay. A caller sends a
//! request and reads its reply, both framed ([`send`], [`recv`]) and
//! encoded as fork state is. A connection that ends ends every trace its
//! peer held here: the tracer exited (or execed, which Darwin cannot run
//! with the connection open).

use std::sync::{Condvar, Mutex};
use std::time::Duration;

use super::tracee::{self, Traced};
use crate::sys::fork_state::{Reader, Writer};
use crate::sys::{fdtab, misc, procfs, smaps, thread};

mod requests;

use requests::handle;
pub(super) use requests::signals_answered;

pub(super) const SEIZE: u32 = 1;
pub(super) const INTERRUPT: u32 = 2;
pub(super) const RESUME: u32 = 3;
pub(super) const OPTIONS: u32 = 4;
pub(super) const REGSET: u32 = 5;
pub(super) const MESSAGE: u32 = 6;
pub(super) const PEEK: u32 = 7;
pub(super) const WAIT: u32 = 8;
pub(super) const NOTIFY: u32 = 9;
pub(super) const VM: u32 = 10;
pub(super) const MAPS: u32 = 11;
pub(super) const FDS: u32 = 12;
pub(super) const FD_LINK: u32 = 13;
pub(super) const NET_SOCKET_METADATA: u32 = 16;
pub(super) const STOPPED: u32 = 14;
pub(super) const SIGNAL: u32 = 15;
pub(super) const SMAPS: u32 = 17;
pub(super) const RLIMIT: u32 = 18;
pub(super) const MEM_OPEN: u32 = 19;
pub(super) const MEM_IO: u32 = 20;
pub(super) const PRIORITY: u32 = 22;
pub(super) const CGROUP_POLICY: u32 = 23;
pub(super) const SCHED: u32 = 24;
pub(super) const CPU_TIMES: u32 = 25;
pub(super) const UNIX_SOCKET_METADATA: u32 = 26;
pub(super) const FILE_CHANGE: u32 = 27;
pub(super) const FILE_INSTALL: u32 = 28;
pub(super) const EPOLL_CHANGE: u32 = 29;
pub(super) const WATCH: u32 = 30;
pub(super) const CONSUMED: u32 = 31;
pub(super) const PIDFD: u32 = 32;
pub(super) const EPOLL_EDGES: u32 = 33;
pub(super) const EPOLL_TAKE: u32 = 34;
pub(super) const EPOLL_ARM: u32 = 35;
pub(super) const INOTIFY_ASYNC: u32 = 36;

pub(super) const TIMER_SLACK: u32 = 37;
pub(super) const MEMFD_REVALIDATE: u32 = 38;
pub(super) const PRIVATE_FILE: u32 = 39;

const NT_PRSTATUS: u32 = 1;
const NT_PRFPREG: u32 = 2;
const NT_ARM_TLS: u32 = 0x401;
/// The largest frame either side accepts.
const MAX_FRAME: usize = 256 << 20;
/// How often a blocked NOTIFY looks whether its caller left.
const NOTIFY_POLL: Duration = Duration::from_secs(1);
/// How long a caller rings a process whose socket is not there yet.
const RING_FOR: Duration = Duration::from_secs(2);

#[repr(C)]
struct DispatchSourceType {
    _opaque: [u8; 0],
}

unsafe extern "C" {
    static _dispatch_source_type_signal: DispatchSourceType;
    fn dispatch_get_global_queue(identifier: isize, flags: usize) -> *mut libc::c_void;
    fn dispatch_source_create(
        ty: *const DispatchSourceType,
        handle: usize,
        mask: usize,
        queue: *mut libc::c_void,
    ) -> *mut libc::c_void;
    fn dispatch_source_set_event_handler_f(
        source: *mut libc::c_void,
        handler: extern "C" fn(*mut libc::c_void),
    );
    fn dispatch_resume(object: *mut libc::c_void);
    fn pthread_fchdir_np(fd: i32) -> i32;
    fn mach_vm_read_overwrite(t: libc::mach_port_t, a: u64, s: u64, d: u64, o: *mut u64) -> i32;
    fn mach_vm_write(t: libc::mach_port_t, a: u64, d: usize, n: u32) -> i32;
    static mach_task_self_: libc::mach_port_t;
}

/// The layer's fds of this module: they stay with this process
/// ([`fork_save`]).
static OWN: Mutex<Vec<i32>> = Mutex::new(Vec::new());
/// Whether this process listens.
static LISTENING: Mutex<bool> = Mutex::new(false);
/// SIGNAL requests taken and not yet answered ([`signals_answered`]).
static SIGNALS: Answers = Answers::new();

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

// ---- framing ------------------------------------------------------------------

fn write_all(fd: i32, mut b: &[u8]) -> bool {
    while !b.is_empty() {
        // SAFETY: writing our buffer.
        let n = unsafe { libc::write(fd, b.as_ptr().cast(), b.len()) };
        if n > 0 {
            b = &b[n as usize..];
        } else if n == 0 || crate::errno::last() != crate::errno::EINTR {
            return false;
        }
    }
    true
}

fn read_exact(fd: i32, b: &mut [u8]) -> bool {
    let mut got = 0;
    while got < b.len() {
        // SAFETY: reading into our buffer.
        let n = unsafe { libc::read(fd, b[got..].as_mut_ptr().cast(), b.len() - got) };
        if n > 0 {
            got += n as usize;
        } else if n == 0 || crate::errno::last() != crate::errno::EINTR {
            return false;
        }
    }
    true
}

pub(super) fn send(fd: i32, body: &[u8]) -> bool {
    let mut b = (body.len() as u32).to_le_bytes().to_vec();
    b.extend_from_slice(body);
    write_all(fd, &b)
}

/// One frame; None when the connection ended.
pub(super) fn recv(fd: i32) -> Option<Vec<u8>> {
    let mut n = [0u8; 4];
    if !read_exact(fd, &mut n) {
        return None;
    }
    let n = u32::from_le_bytes(n) as usize;
    if n > MAX_FRAME {
        return None;
    }
    let mut b = vec![0u8; n];
    read_exact(fd, &mut b).then_some(b)
}

/// A reply: the result, then what `f` writes.
fn reply(result: i64, f: impl FnOnce(&mut Writer)) -> Vec<u8> {
    let mut w = Writer::default();
    w.i64(result);
    f(&mut w);
    w.into_bytes()
}

fn err(e: i32) -> Vec<u8> {
    reply(-(e as i64), |_| {})
}

// ---- sockets ------------------------------------------------------------------

fn sockaddr(name: &str) -> (libc::sockaddr_un, libc::socklen_t) {
    // SAFETY: plain data.
    let mut a: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    a.sun_family = libc::AF_UNIX as u8;
    for (d, &s) in a.sun_path.iter_mut().zip(name.as_bytes()) {
        *d = s as libc::c_char;
    }
    let len = std::mem::offset_of!(libc::sockaddr_un, sun_path) + name.len() + 1;
    a.sun_len = len as u8;
    (a, len as libc::socklen_t)
}

/// `f` on socket `s` and the address of `name` in the `by-pid` directory
/// `d`, named relative to it (a socket path is short): the calling
/// thread works there meanwhile.
fn at(
    d: &std::fs::File,
    s: i32,
    name: &str,
    f: unsafe extern "C" fn(i32, *const libc::sockaddr, libc::socklen_t) -> i32,
) -> i32 {
    let (a, len) = sockaddr(name);
    // SAFETY: a thread-local working directory, restored to the process's.
    unsafe {
        if crate::errno::retry_host(|| pthread_fchdir_np(dirfd(d))).is_err() {
            return -1;
        }
        let r = f(s, (&a as *const libc::sockaddr_un).cast(), len);
        let error = *libc::__error();
        if crate::errno::retry_host(|| pthread_fchdir_np(-1)).is_err() {
            return -1;
        }
        *libc::__error() = error;
        r
    }
}

/// The `by-pid` directory, open.
fn dir() -> Option<std::fs::File> {
    std::fs::File::open(crate::sys::cred::by_pid_dir()?).ok()
}

fn dirfd(d: &std::fs::File) -> i32 {
    std::os::fd::AsRawFd::as_raw_fd(d)
}

fn socket() -> Result<i32, i64> {
    // SAFETY: a fresh socket; SIGPIPE would reach the guest.
    unsafe {
        let s = crate::errno::retry_host(|| libc::socket(libc::AF_UNIX, libc::SOCK_STREAM, 0))
            .map_err(|e| -(e as i64))?;
        let one: i32 = 1;
        if let Err(error) = crate::errno::retry_host(|| {
            libc::setsockopt(
                s,
                libc::SOL_SOCKET,
                libc::SO_NOSIGPIPE,
                (&one as *const i32).cast(),
                4,
            )
        }) {
            libc::close(s);
            return Err(-(error as i64));
        }
        Ok(fdtab::hide(s))
    }
}

pub(super) fn close(fd: i32) {
    lock(&OWN).retain(|&f| f != fd);
    fdtab::unhide(fd);
    // SAFETY: one of this module's fds.
    unsafe { libc::close(fd) };
}

/// A connection to process `pid`'s agent, ringing it until it listens.
pub(super) fn connect(pid: i32) -> Result<i32, i64> {
    let esrch = -(crate::errno::ESRCH as i64);
    let d = dir().ok_or(esrch)?;
    let name = format!("{pid}.sock");
    let deadline = std::time::Instant::now() + RING_FOR;
    let mut pause = Duration::from_micros(200);
    loop {
        let s = socket()?;
        if at(&d, s, &name, libc::connect) == 0 {
            lock(&OWN).push(s);
            return Ok(s);
        }
        let error = unsafe { *libc::__error() };
        fdtab::unhide(s);
        // A connect interrupted before completion can still be in progress.
        // No request was sent: restart with a fresh socket, not the RPC.
        unsafe { libc::close(s) };
        if !matches!(error, libc::EINTR | libc::ENOENT | libc::ECONNREFUSED) {
            return Err(-(crate::errno::from_darwin(error) as i64));
        }
        if std::time::Instant::now() >= deadline {
            return Err(esrch);
        }
        if error == libc::EINTR {
            continue;
        }
        if !crate::sys::pidns::running(pid) || unsafe { libc::kill(pid, libc::SIGINFO) } != 0 {
            return Err(esrch);
        }
        std::thread::sleep(
            pause.min(deadline.saturating_duration_since(std::time::Instant::now())),
        );
        pause = (pause * 2).min(Duration::from_millis(20));
    }
}

/// A listening socket named `name` in the `by-pid` directory.
fn listen(d: &std::fs::File, name: &str) -> Option<i32> {
    let s = socket().ok()?;
    let c = std::ffi::CString::new(name).ok()?;
    // SAFETY: a name in our directory, and our socket.
    let ok = unsafe {
        libc::unlinkat(dirfd(d), c.as_ptr(), 0);
        at(d, s, name, libc::bind) == 0 && libc::listen(s, 64) == 0
    };
    if !ok {
        fdtab::unhide(s);
        // SAFETY: our socket.
        unsafe { libc::close(s) };
        return None;
    }
    Some(s)
}

/// Serve on listener `l` from a host thread of this process.
fn serve(l: i32) {
    lock(&OWN).push(l);
    let started = std::thread::Builder::new()
        .name("linux-abi-ptrace".into())
        .spawn(move || accept_loop(l));
    if started.is_err() {
        crate::diag!("[linux-abi] ptrace: no agent thread");
    }
}

/// Let peers ring this process for its agent, when it belongs to a pid
/// namespace.
pub fn start() {
    if crate::sys::cred::by_pid_dir().is_none() {
        return;
    }
    if crate::sys::fork::native::enabled() {
        crate::sys::signal::watch_agent();
        return;
    }
    // SAFETY: a signal source on a global queue, kept for the process's
    // life; its handler is a plain function.
    unsafe {
        let s = dispatch_source_create(
            &_dispatch_source_type_signal,
            libc::SIGINFO as usize,
            0,
            dispatch_get_global_queue(0, 0),
        );
        if s.is_null() {
            return;
        }
        dispatch_source_set_event_handler_f(s, rung);
        dispatch_resume(s);
    }
}

/// A peer rang: listen, once.
extern "C" fn rung(_: *mut libc::c_void) {
    answer_request();
}

pub(crate) fn answer_request() {
    let mut listening = lock(&LISTENING);
    if *listening {
        return;
    }
    // SAFETY: trivial.
    let pid = unsafe { libc::getpid() };
    if let Some(d) = dir()
        && let Some(l) = listen(&d, &format!("{pid}.sock"))
    {
        serve(l);
        *listening = true;
    }
}

// A listening socket and each accepted stream have exactly one reader.
// Only poll between requests and lock-free status waits can pause without
// holding locks, copying partial frames or accepting a descriptor.
static IDLE: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);

fn change_idle(delta: i32) {
    use std::sync::atomic::Ordering::SeqCst;
    while IDLE
        .fetch_update(SeqCst, SeqCst, |n| (n >= 0).then_some(n + delta))
        .is_err()
    {
        std::thread::sleep(Duration::from_micros(50));
    }
}

fn idle_poll<const N: usize>(slots: [i32; N]) -> Result<(), i32> {
    let mut fds = slots.map(|fd| libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    });
    change_idle(1);
    let result = loop {
        // SAFETY: the local array has N initialized poll slots.
        if unsafe { libc::poll(fds.as_mut_ptr(), N as u32, -1) } >= 0 {
            break Ok(());
        }
        let error = crate::errno::last();
        if error != crate::errno::EINTR {
            break Err(error);
        }
    };
    change_idle(-1);
    result
}

fn readable(fd: i32) -> bool {
    !crate::sys::fork::native::enabled() || idle_poll([fd]).is_ok()
}

pub(in crate::sys) struct IdleAgents(pub i32);

impl IdleAgents {
    pub(in crate::sys) fn hold(count: i32) -> Option<Self> {
        use std::sync::atomic::Ordering::SeqCst;
        if count < 0 {
            return None;
        }
        IDLE.compare_exchange(count, -1, SeqCst, SeqCst)
            .ok()
            .map(Self)
    }

    pub(in crate::sys) fn reset_child(mut self) -> Result<(), i32> {
        self.0 = 0;
        *lock(&LISTENING) = false;
        lock(&super::CONNS).clear();
        super::TRACER.store(false, std::sync::atomic::Ordering::Relaxed);
        tracee::reset_child();
        for fd in std::mem::take(&mut *lock(&OWN)) {
            fdtab::close_fork_private(fd)?;
        }
        Ok(())
    }
}

impl Drop for IdleAgents {
    fn drop(&mut self) {
        IDLE.store(self.0, std::sync::atomic::Ordering::SeqCst);
    }
}

fn accept_loop(l: i32) {
    while readable(l) {
        // SAFETY: accepting on our listener.
        let c = unsafe { libc::accept(l, std::ptr::null_mut(), std::ptr::null_mut()) };
        if c < 0 {
            if crate::errno::last() == crate::errno::EINTR {
                continue;
            }
            return;
        }
        let c = fdtab::hide(c);
        lock(&OWN).push(c);
        let started = std::thread::Builder::new()
            .name("linux-abi-ptrace-conn".into())
            .spawn(move || connection(c));
        if started.is_err() {
            close(c);
        }
    }
}

pub(super) fn peer_pid(fd: i32) -> i32 {
    let mut pid = 0i32;
    let mut len = 4 as libc::socklen_t;
    // SAFETY: an int option into our local.
    unsafe {
        libc::getsockopt(
            fd,
            libc::SOL_LOCAL,
            libc::LOCAL_PEERPID,
            (&mut pid as *mut i32).cast(),
            &mut len,
        )
    };
    pid
}

fn connection(fd: i32) {
    let peer = peer_pid(fd);
    while readable(fd)
        && let Some(req) = recv(fd)
    {
        let mut r = Reader::new(&req);
        let op = r.u32();
        if op == FILE_INSTALL || op == WATCH {
            use crate::sys::shared_files;
            let target = r.i32();
            let flags = r.i32();
            let kind = r.u32();
            if !r.ok() || shared_files::authorize(peer).is_err() {
                break;
            }
            let mut files = Vec::new();
            // SAFETY: this thread owns the accepted stream until close below.
            let socket = unsafe { std::os::fd::BorrowedFd::borrow_raw(fd) };
            if !matches!(
                aim_host_display::wire::recv(socket, &mut [0], &mut files),
                Ok(true)
            ) || files.is_empty()
            {
                break;
            }
            let result = if op == WATCH {
                if files.len() != 1 {
                    break;
                }
                shared_files::authorize(peer).and_then(|()| {
                    crate::sys::inotify::install_watch(target, flags, kind, files.pop().unwrap())
                })
            } else {
                shared_files::install(peer, target, flags, kind, files)
            };
            if !send(fd, &result.map_or_else(err, |()| reply(0, |_| {}))) {
                break;
            }
            continue;
        }
        if op == EPOLL_ARM {
            let group = r.u64();
            let slot = if r.ok() && group != 0 {
                crate::sys::epoll::peer_slot(peer, group, -1)
            } else {
                Err(crate::errno::EINVAL)
            };
            drop(req);
            match slot {
                Ok(epfd) => {
                    // Closing this stream wakes the waiter. Closure at the
                    // other end cancels our poll. Neither consumes a knote.
                    if send(fd, &reply(0, |_| {}))
                        && let Err(error) = idle_poll([fd, epfd])
                    {
                        crate::diag!("epoll subscription poll: errno {error}");
                    }
                }
                Err(e) => {
                    send(fd, &err(e));
                }
            }
            close(fd);
            return;
        }
        if op == NOTIFY {
            let tid = r.i32();
            drop(req);
            notify(fd, peer, tid);
            close(fd);
            return;
        }
        if op == WAIT {
            if !wait_status(fd, peer, r.i32()) {
                break;
            }
            continue;
        }
        let sent = if op != SIGNAL {
            send(fd, &handle(op, &mut r, peer))
        } else if let Some(answering) = SIGNALS.begin() {
            let sent = send(fd, &signal(&mut r));
            drop(answering);
            sent
        } else {
            // The group is exiting: the signal is dropped, as Linux drops
            // it then, and kill succeeds.
            send(fd, &reply(0, |w| w.i32(0)))
        };
        if !sent {
            break;
        }
    }
    close(fd);
    tracee::tracer_gone(peer);
}

/// A SIGNAL request: the result, then the SIGKILL or SIGSTOP (or 0) the
/// sender raises on this process ([`super::remote_signal`]).
fn signal(r: &mut Reader) -> Vec<u8> {
    let tid = r.i32();
    let mut info = crate::sys::sigframe::Siginfo::new(r.i32(), r.i32());
    for f in &mut info.fields {
        *f = r.u64();
    }
    let (result, raise) = crate::sys::signal::from_peer(tid, info);
    reply(result, |w| w.i32(raise.unwrap_or(0)))
}

/// Requests taken and not yet answered, until this process ends.
struct Answers {
    /// The requests being answered, and whether the process is ending.
    state: Mutex<(usize, bool)>,
    done: Condvar,
}
/// A request from its taking until its reply is sent.
struct Answering<'a>(&'a Answers);
impl Answers {
    const fn new() -> Self {
        Answers {
            state: Mutex::new((0, false)),
            done: Condvar::new(),
        }
    }
    /// None once the process is ending: what arrives then is not waited
    /// for, so a stream of requests cannot hold the exit back.
    fn begin(&self) -> Option<Answering<'_>> {
        let mut state = lock(&self.state);
        if state.1 {
            return None;
        }
        state.0 += 1;
        Some(Answering(self))
    }
    fn end(&self) {
        let mut state = lock(&self.state);
        state.1 = true;
        while state.0 != 0 {
            state = self.done.wait(state).unwrap_or_else(|e| e.into_inner());
        }
    }
}
impl Drop for Answering<'_> {
    fn drop(&mut self) {
        lock(&self.0.state).0 -= 1;
        self.0.done.notify_all();
    }
}

/// Deliver before consuming a status: removing the last exit report lets
/// the process exit, taking this socket with it.
fn wait_status(fd: i32, peer: i32, tid: i32) -> bool {
    let mut g = tracee::lock();
    if let Some(t) = g.of(tid, peer, false) {
        let sent = send(
            fd,
            &match t.report {
                Some(st) => reply(1, |w| w.i32(st)),
                None => reply(0, |_| {}),
            },
        );
        if sent {
            t.report = None;
        }
        return sent;
    }
    match g.ended.get(&tid) {
        Some(e) if e.tracer == peer => {
            let sent = send(fd, &reply(1, |w| w.i32(e.status)));
            if sent {
                g.ended.remove(&tid);
                tracee::CHANGED.notify_all();
            }
            sent
        }
        _ => send(fd, &err(crate::errno::ESRCH)),
    }
}

// Wait outside the tracee mutex so a tracer blocked in waitpid can
// receive a clone event without leaving an inherited condvar waiter.
static STATUS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

unsafe extern "C" {
    fn os_sync_wait_on_address_with_timeout(
        addr: *mut libc::c_void,
        value: u64,
        size: usize,
        flags: u32,
        clock: u32,
        ns: u64,
    ) -> i32;
    fn os_sync_wake_by_address_all(addr: *mut libc::c_void, size: usize, flags: u32) -> i32;
}

pub(super) fn status_changed() {
    if crate::sys::fork::native::enabled() {
        STATUS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        // SAFETY: the generation is a permanent aligned 32-bit word.
        unsafe {
            os_sync_wake_by_address_all(STATUS.as_ptr().cast(), 4, 0);
        }
    }
}

/// Wake once thread `tid` has a status for `peer`. Only WAIT consumes it:
/// an interrupted NOTIFY must leave the exit report available for retry.
fn notify(fd: i32, peer: i32, tid: i32) {
    let mut g = tracee::lock();
    loop {
        let r = match g.traced.get(&tid) {
            Some(t) if t.tracer != peer => err(crate::errno::ESRCH),
            Some(t) if t.report.is_some() => reply(0, |_| {}),
            Some(_) => {
                if crate::sys::fork::native::enabled() {
                    let seen = STATUS.load(std::sync::atomic::Ordering::SeqCst);
                    drop(g);
                    change_idle(1);
                    // SAFETY: the generation was sampled under the state lock.
                    // Recheck the predicate on every wake, including timeout.
                    const OS_CLOCK_MACH_ABSOLUTE_TIME: u32 = 32;
                    unsafe {
                        os_sync_wait_on_address_with_timeout(
                            STATUS.as_ptr().cast(),
                            seen.into(),
                            4,
                            0,
                            OS_CLOCK_MACH_ABSOLUTE_TIME,
                            NOTIFY_POLL.as_nanos() as u64,
                        );
                    }
                    change_idle(-1);
                    if caller_left(fd) {
                        return;
                    }
                    g = tracee::lock();
                    continue;
                }
                g = tracee::wait(g, NOTIFY_POLL);
                if caller_left(fd) {
                    return;
                }
                continue;
            }
            None => match g.ended.get(&tid) {
                Some(e) if e.tracer == peer => reply(0, |_| {}),
                _ => err(crate::errno::ESRCH),
            },
        };
        drop(g);
        send(fd, &r);
        return;
    }
}

fn caller_left(fd: i32) -> bool {
    let mut b = 0u8;
    // SAFETY: peeking one byte of our socket without blocking.
    let n = unsafe {
        libc::recv(
            fd,
            (&mut b as *mut u8).cast(),
            1,
            libc::MSG_PEEK | libc::MSG_DONTWAIT,
        )
    };
    n == 0 || n < 0 && crate::errno::last() != crate::errno::EAGAIN
}

fn read_mem(addr: u64, buf: &mut [u8]) -> bool {
    let mut got = 0u64;
    // SAFETY: a fault-safe copy from our own task into our buffer.
    unsafe {
        mach_vm_read_overwrite(
            mach_task_self_,
            addr,
            buf.len() as u64,
            buf.as_mut_ptr() as u64,
            &mut got,
        ) == 0
    }
}

/// process_vm_readv/writev on this process: the remote ranges in order,
/// up to the first that fails.
fn vm(r: &mut Reader) -> Vec<u8> {
    let write = r.bool();
    let ranges = r.seq(|r| (r.u64(), r.u64()));
    let data = r.bytes();
    let mut out = Vec::new();
    let mut done = 0usize;
    for (addr, len) in ranges {
        let len = len as usize;
        let ok = if write {
            let Some(src) = data.get(done..done + len) else {
                break;
            };
            // SAFETY: writing our buffer into our own task.
            unsafe { mach_vm_write(mach_task_self_, addr, src.as_ptr() as usize, len as u32) == 0 }
        } else {
            let mut b = vec![0u8; len];
            let ok = read_mem(addr, &mut b);
            if ok {
                out.extend_from_slice(&b);
            }
            ok
        };
        if !ok {
            break;
        }
        done += len;
    }
    reply(done as i64, |w| w.bytes(&out))
}

// ---- fork ---------------------------------------------------------------------

/// Fork: this process's sockets, which the child closes.
pub fn fork_save(w: &mut Writer) {
    let own = lock(&OWN).clone();
    w.seq(own.into_iter(), |w, fd| {
        w.retain_private(fd);
        w.i32(fd)
    });
}

pub fn fork_restore(r: &mut Reader) {
    for fd in r.seq(|r| r.i32()) {
        if let Err(error) = fdtab::close_fork_private(fd) {
            crate::diag!("fork ptrace private close: errno {error}");
            r.invalidate();
            return;
        }
    }
    start();
}

/// The path of process `pid`'s socket, removed with its record.
pub fn socket_path(pid: i32) -> Option<std::path::PathBuf> {
    Some(crate::sys::cred::by_pid_dir()?.join(format!("{pid}.sock")))
}

#[cfg(test)]
mod signal_tests;

#[cfg(test)]
mod tests;
