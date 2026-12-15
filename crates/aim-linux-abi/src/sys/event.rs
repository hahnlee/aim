//! eventfd and timerfd.
//!
//! Both are the guest end of a Darwin datagram socketpair, so they poll,
//! dup, fork and close like any fd, and kqueue sees them readable exactly
//! when a read would not block.
//!
//! - **eventfd:** the counter lives in the socket as 8-byte records sent
//!   from the hidden peer end; a read or write drains and sums them and
//!   leaves the new count as one record. The count therefore survives fork
//!   and is shared by every process holding the fd. The guest end is
//!   writable while the peer end has room to receive, so filling the peer
//!   end with empty records makes it unwritable: that is done while a write
//!   of 1 would block, and only then (`eventfd_poll` drops EPOLLOUT at
//!   ULLONG_MAX - 1, whoever waits). A read or write is one step under one
//!   lock, `wqh.lock`: the description's mutex, and once a fork shares the
//!   count, also a record lock on an unlinked file the processes share,
//!   which Darwin drops with a process that dies holding it. A write that
//!   waits for a read to make room (`eventfd_write`) sleeps on a kqueue
//!   watching that file, made on its first such wait, and each read then
//!   writes to the file, waking every waiter (`wake_up_locked_poll`).
//! - **timerfd:** the timer kqueue's thread (`park`) sends a token record
//!   when a timer expires; a read computes the expirations from the
//!   timer's settings and drains the token. Fork shares the settings in a locked
//!   file watched by each process. A timer keeps its expiry on its own clock, as an hrtimer
//!   does on its clock's base: a BOOTTIME or REALTIME one counts the time
//!   the Mac sleeps, an absolute CLOCK_REALTIME one follows a step of the
//!   Mac's wall clock, and one set with TFD_TIMER_CANCEL_ON_SET is
//!   cancelled by it (`timerfd_clock_was_set`): its next read fails with
//!   ECANCELED.

use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, Weak};

use super::clock::{self, Base, Deadline};
use super::fdtab::{self, Kind};
use crate::errno::{self, EAGAIN, EBADF, EINTR, EINVAL, EPERM};

/// Linux's ECANCELED.
const ECANCELED: crate::errno::Errno = 125;

static TRACE_EVENT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
fn trace_event(fd: i32, operation: &str, value: u64, semaphore: bool) {
    if super::tracing()
        && TRACE_EVENT
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
                (n < 64).then_some(n + 1)
            })
            .is_ok()
    {
        crate::diag!(
            "eventfd receipt pid={} tid={} fd={fd} operation={operation} value={value} semaphore={semaphore}",
            unsafe { libc::getpid() },
            super::thread::host_tid()
        );
    }
}

const O_NONBLOCK: u64 = 0o4000;
const O_CLOEXEC: u64 = 0o2000000;
const EFD_SEMAPHORE: u64 = 1;

/// A socketpair: (guest end, hidden peer end).
pub(super) fn pair(flags: u64) -> Result<(i32, i32), i64> {
    let mut sv = [0i32; 2];
    // SAFETY: socketpair into a local array.
    if unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_DGRAM, 0, sv.as_mut_ptr()) } < 0 {
        return Err(-(errno::last() as i64));
    }
    fdtab::set_flags(sv[0], flags & O_NONBLOCK != 0, flags & O_CLOEXEC != 0);
    fdtab::set_flags(sv[1], true, true);
    let peer = fdtab::hide(sv[1]);
    let one: i32 = 1;
    // SAFETY: setting an int option on our socket.
    unsafe {
        libc::setsockopt(
            peer,
            libc::SOL_SOCKET,
            libc::SO_NOSIGPIPE,
            (&one as *const i32).cast(),
            4,
        )
    };
    Ok((sv[0], peer))
}

pub(super) fn send_record(peer: i32, v: u64) -> bool {
    // SAFETY: sending 8 bytes from a local.
    unsafe { libc::send(peer, (&v as *const u64).cast(), 8, libc::MSG_DONTWAIT) == 8 }
}

pub(super) fn recv_record(fd: i32) -> Option<u64> {
    let mut v = 0u64;
    // SAFETY: receiving into a local.
    let n = unsafe { libc::recv(fd, (&mut v as *mut u64).cast(), 8, libc::MSG_DONTWAIT) };
    (n == 8).then_some(v)
}

/// Receive and sum every pending record.
fn drain(fd: i32) -> u64 {
    let mut sum = 0u64;
    while let Some(v) = recv_record(fd) {
        sum = sum.saturating_add(v);
    }
    sum
}

pub struct EventFd {
    peer: AtomicI32,
    semaphore: bool,
    lock: Mutex<()>,
    /// The file whose record lock the processes sharing the count take,
    /// and that reads write to for waiting writers; -1 until a fork shares
    /// the count or a write first waits.
    shared: AtomicI32,
}

impl Drop for EventFd {
    fn drop(&mut self) {
        close_peer(&self.peer);
        close_peer(&self.shared);
    }
}

/// A read or write's hold on the count ([`EventFd::locked`]).
struct Locked<'a> {
    _local: MutexGuard<'a, ()>,
    shared: i32,
}

impl Drop for Locked<'_> {
    fn drop(&mut self) {
        if self.shared >= 0 {
            if let Err(error) = record_lock(self.shared, libc::F_UNLCK) {
                crate::diag!("eventfd shared unlock: errno {error}");
            }
        }
    }
}

/// Takes (F_WRLCK) or drops (F_UNLCK) this process's lock on all of `fd`.
fn record_lock(fd: i32, kind: i16) -> Result<(), crate::errno::Errno> {
    // SAFETY: a zeroed flock is a valid whole-file range.
    let mut range: libc::flock = unsafe { std::mem::zeroed() };
    range.l_type = kind;
    range.l_whence = libc::SEEK_SET as i16;
    loop {
        // SAFETY: fcntl with a flock on our stack.
        if unsafe { libc::fcntl(fd, libc::F_SETLKW, &range) } == 0 {
            return Ok(());
        }
        match errno::last() {
            EINTR => continue,
            error => return Err(error),
        }
    }
}

/// A new unlinked file for a shared count's record lock, hidden.
fn lock_file() -> Result<i32, crate::errno::Errno> {
    Ok(fdtab::hide(crate::vfs::unnamed_file("linux-abi-eventfd")?))
}

fn close_peer(peer: &AtomicI32) {
    let fd = peer.swap(-1, Ordering::Relaxed);
    if fd >= 0 {
        if let Err(error) = fdtab::close_fork_private(fd) {
            crate::diag!("event private peer close: errno {error}");
        }
    }
}

/// A waiting write's hidden kqueue on the count's lock file.
struct ReadWatch(i32);

impl Drop for ReadWatch {
    fn drop(&mut self) {
        if let Err(error) = fdtab::close_fork_private(self.0) {
            crate::diag!("eventfd read watch close: errno {error}");
        }
    }
}

impl EventFd {
    /// Holds the count against every other read and write of it.
    fn locked(&self) -> Result<Locked<'_>, crate::errno::Errno> {
        let local = self.lock.lock().unwrap();
        let shared = self.shared.load(Ordering::Relaxed);
        if shared >= 0 {
            record_lock(shared, libc::F_WRLCK)?;
        }
        Ok(Locked {
            _local: local,
            shared,
        })
    }

    /// A kqueue that reports the next read of the count ([`Self::read`]),
    /// watching from now, under the lock, so that no read slips past.
    fn watch_reads(&self) -> Result<ReadWatch, crate::errno::Errno> {
        let mut file = self.shared.load(Ordering::Relaxed);
        if file < 0 {
            file = lock_file()?;
            self.shared.store(file, Ordering::Relaxed);
        }
        Self::watch_writes(file)
    }

    fn watch_writes(file: i32) -> Result<ReadWatch, crate::errno::Errno> {
        // SAFETY: plain kqueue creation.
        let kq = unsafe { libc::kqueue() };
        if kq < 0 {
            return Err(errno::last());
        }
        // Out of the guest's way while the write waits, however long.
        let kq = ReadWatch(fdtab::hide(kq));
        fdtab::set_flags(kq.0, false, true);
        // SAFETY: a zeroed kevent is valid; one change, no events out.
        let mut change: libc::kevent = unsafe { std::mem::zeroed() };
        change.ident = file as usize;
        change.filter = libc::EVFILT_VNODE;
        change.flags = libc::EV_ADD | libc::EV_CLEAR;
        change.fflags = libc::NOTE_WRITE;
        let r =
            unsafe { libc::kevent(kq.0, &change, 1, std::ptr::null_mut(), 0, std::ptr::null()) };
        if r < 0 {
            return Err(errno::last());
        }
        Ok(kq)
    }

    /// Leaves `count` in the socket as one record (it was drained, so
    /// there is room), and the guest end writable unless `full`.
    fn put(&self, fd: i32, count: u64, full: bool) {
        let peer = self.peer.load(Ordering::Relaxed);
        if count > 0 {
            send_record(peer, count);
        }
        if full {
            while send_record(fd, 0) {}
        } else {
            while recv_record(peer).is_some() {}
        }
    }

    fn try_read(&self, fd: i32, buf: u64, len: usize) -> Option<i64> {
        if len < 8 {
            return Some(-(EINVAL as i64));
        }

        let _g = match self.locked() {
            Ok(g) => g,
            Err(error) => return Some(-(error as i64)),
        };
        let count = drain(fd);
        if count > 0 {
            let v = if self.semaphore { 1 } else { count };
            self.put(fd, count - v, false);
            let waiters = self.shared.load(Ordering::Relaxed);
            // SAFETY: writing one byte from a local to our file.
            if waiters >= 0 && unsafe { libc::pwrite(waiters, [0u8].as_ptr().cast(), 1, 0) } != 1 {
                crate::diag!("eventfd read wakeup: errno {}", errno::last());
            }
            // SAFETY: guest buffer of at least 8 bytes.
            user_write!(buf, u64, v);
            trace_event(fd, "read", v, self.semaphore);
            return Some(8);
        }
        None
    }

    fn write(&self, fd: i32, buf: u64, len: usize) -> i64 {
        if len < 8 {
            return -(EINVAL as i64);
        }
        // SAFETY: guest buffer of at least 8 bytes.
        let v = user_read!(buf, u64);
        if v == u64::MAX {
            return -(EINVAL as i64);
        }
        // A write of 0 never blocks: the count is at most ULLONG_MAX - 1.
        while v > 0 {
            let nonblocking = fdtab::nonblocking(fd);
            let reads = {
                let _g = match self.locked() {
                    Ok(g) => g,
                    Err(error) => return -(error as i64),
                };
                let count = drain(fd);
                if u64::MAX - count > v {
                    self.put(fd, count + v, count + v >= u64::MAX - 1);
                    break;
                }
                self.put(fd, count, count >= u64::MAX - 1);
                if nonblocking {
                    return -(EAGAIN as i64);
                }
                match self.watch_reads() {
                    Ok(kq) => kq,
                    Err(error) => return -(error as i64),
                }
            };
            // SAFETY: a zeroed kevent receives the one event.
            let mut event: libc::kevent = unsafe { std::mem::zeroed() };
            let r = unsafe {
                libc::kevent(
                    reads.0,
                    std::ptr::null(),
                    0,
                    &mut event,
                    1,
                    std::ptr::null(),
                )
            };
            if r < 0 {
                return -(errno::last() as i64);
            }
        }
        trace_event(fd, "write", v, self.semaphore);
        8
    }
}

pub fn eventfd2(a: [u64; 6]) -> i64 {
    let (init, flags) = (a[0] as u32 as u64, a[1]);
    if flags & !(EFD_SEMAPHORE | O_NONBLOCK | O_CLOEXEC) != 0 {
        return -(EINVAL as i64);
    }
    let (fd, peer) = match pair(flags) {
        Ok(p) => p,
        Err(e) => return e,
    };
    if init > 0 {
        send_record(peer, init);
    }
    fdtab::insert(
        fd,
        Kind::Event(Arc::new(EventFd {
            peer: AtomicI32::new(peer),
            semaphore: flags & EFD_SEMAPHORE != 0,
            lock: Mutex::new(()),
            shared: AtomicI32::new(-1),
        })),
    );
    if let Err(error) = fdtab::publish_guest(fd) {
        fdtab::on_close(fd);
        unsafe {
            libc::close(fd);
        }
        return -(error as i64);
    }
    trace_event(fd, "create", init, flags & EFD_SEMAPHORE != 0);
    fd as i64
}

// ---- timerfd ----------------------------------------------------------------

const CLOCK_TAI: u64 = 11;
const TFD_TIMER_ABSTIME: u64 = 1;
const TFD_TIMER_CANCEL_ON_SET: u64 = 2;

mod shared;

struct TimerState {
    /// The next expiration on `clock`; 0 when disarmed.
    next: u64,
    /// The timer's clock as the last setting runs it ([`Base::timer`]).
    clock: Base,
    interval: u64,
    /// A token record is in the socket.
    token: bool,
    /// `might_cancel`: an absolute realtime timer set with
    /// TFD_TIMER_CANCEL_ON_SET.
    cancel_on_set: bool,
    /// The wall clock was set since; the next read fails with ECANCELED.
    canceled: bool,
}

pub struct TimerFd {
    shared: AtomicI32,
    peer: AtomicI32,
    base: Base,
    state: Mutex<TimerState>,
}

impl Drop for TimerFd {
    fn drop(&mut self) {
        close_peer(&self.shared);
        close_peer(&self.peer);
    }
}

static TIMERS: Mutex<Vec<Weak<TimerFd>>> = Mutex::new(Vec::new());

/// The timer kqueue's events for the earliest expiry on a clock that stops
/// while the Mac sleeps and on one that does not.
static WAKES: OnceLock<[u64; 2]> = OnceLock::new();

/// Sends a token for each timer that expired and has none, and arms the
/// timer kqueue for the earliest expiry yet to come on each kind of clock.
/// An event that is no longer the earliest fires to no effect.
fn rearm() {
    let wakes = WAKES.get_or_init(|| [super::park::timer_id(), super::park::timer_id()]);
    let mut g = TIMERS.lock().unwrap_or_else(|e| e.into_inner());
    g.retain(|w| w.strong_count() > 0);
    let mut earliest: [Option<Deadline>; 2] = [None; 2];
    let mut follows_clock = false;
    for t in g.iter().filter_map(Weak::upgrade) {
        let mut s = match t.locked() {
            Ok(s) => s,
            Err(e) => {
                crate::diag!("timerfd rearm: errno {e}");
                continue;
            }
        };
        follows_clock |= (s.next != 0 && s.clock == Base::Realtime) || s.cancel_on_set;
        if s.next == 0 || s.token {
            continue;
        }
        let d = Deadline {
            base: s.clock,
            ns: s.next,
        };
        if d.passed() {
            s.token = send_record(t.peer.load(Ordering::Relaxed), 1);
            if s.token
                && let Err(e) = s.commit()
            {
                crate::diag!("timerfd expiry: errno {e}");
            }
            continue;
        }
        let e = &mut earliest[d.base.counts_sleep() as usize];
        if e.is_none_or(|e| d.left() < e.left()) {
            *e = Some(d);
        }
    }
    // The timer kqueue's lock is a leaf: taking it under this one is safe.
    for (id, d) in wakes.iter().zip(earliest) {
        if let Some(d) = d {
            super::park::arm_event(*id, super::park::TIMERFD_EXPIRY, d);
        }
    }
    drop(g);
    // A different process may have armed an absolute realtime timer.
    if follows_clock {
        watch_clock();
    }
}

/// The timer kqueue: a timerfd expiry fired.
pub fn timerfd_expired() {
    rearm();
}

/// `clock_was_set`: the Mac's wall clock was set. Each absolute realtime
/// timer is armed again for its expiration, and each timer that might
/// cancel is cancelled and made readable.
pub(super) fn clock_was_set() {
    let g = TIMERS.lock().unwrap_or_else(|e| e.into_inner());
    for t in g.iter().filter_map(Weak::upgrade) {
        let mut s = match t.locked() {
            Ok(s) => s,
            Err(e) => {
                crate::diag!("timerfd clock change: errno {e}");
                continue;
            }
        };
        if s.cancel_on_set && !s.canceled {
            s.canceled = true;
            if !s.token {
                s.token = send_record(t.peer.load(Ordering::Relaxed), 1);
            }
            if let Err(e) = s.commit() {
                crate::diag!("timerfd cancellation: errno {e}");
            }
        }
    }
    drop(g);
    rearm();
}

/// Whether the clock-set watcher runs in this process.
static WATCHING: Mutex<bool> = Mutex::new(false);

/// Starts following the Mac's wall clock: notifyd posts
/// `com.apple.system.clock_set` (`kNotifyClockSet`) when it is set.
fn watch_clock() {
    let mut watching = WATCHING.lock().unwrap_or_else(|e| e.into_inner());
    if *watching {
        return;
    }
    if super::fork::native::enabled()
        && let Some(dir) = super::cred::by_pid_dir()
    {
        let path = dir.join(CLOCK_CHANGE);
        if path.exists() {
            match follow_clock(&path) {
                Ok(()) => *watching = true,
                Err(e) => crate::diag!("timerfd: clock relay: {e}"),
            }
            return;
        }
    }
    let fd = match clock_notifications() {
        Ok(fd) => fd,
        Err(status) => {
            crate::diag!("timerfd: clock_set notification: status {status}");
            return;
        }
    };
    // The pipe notifyd writes each posted token to, out of the guest's way.
    let fd = fdtab::hide(fd);
    *watching = std::thread::Builder::new()
        .name("linux-abi-clock-set".into())
        .spawn(move || {
            let mut posted = [0u8; 4];
            // SAFETY: reading into a buffer of its size.
            while unsafe { libc::read(fd, posted.as_mut_ptr().cast(), posted.len()) } == 4 {
                clock_was_set();
            }
        })
        .is_ok();
}

fn clock_notifications() -> Result<i32, u32> {
    unsafe extern "C" {
        fn notify_register_file_descriptor(
            name: *const libc::c_char,
            notify_fd: *mut i32,
            flags: i32,
            out_token: *mut i32,
        ) -> u32;
    }
    let (mut fd, mut token) = (-1, 0);
    // SAFETY: a NUL-terminated name and two out-parameters on our stack.
    let status = unsafe {
        notify_register_file_descriptor(
            c"com.apple.system.clock_set".as_ptr(),
            &mut fd,
            0,
            &mut token,
        )
    };
    if status != 0 {
        return Err(status);
    }
    Ok(fd)
}

// libnotify can refuse registration in a fork child. The namespace
// watcher has its own fresh runtime. One write wakes every subscriber,
// including processes that forked before a timer was armed.
const CLOCK_CHANGE: &str = "clock-change";

pub(super) fn relay_clock(dir: &std::path::Path) -> std::io::Result<()> {
    use std::os::unix::fs::FileExt;
    let fd = clock_notifications()
        .map_err(|status| std::io::Error::other(format!("clock_set registration: {status}")))?;
    let file = std::fs::File::create_new(dir.join(CLOCK_CHANGE))?;
    std::thread::Builder::new()
        .name("clock-relay".into())
        .spawn(move || {
            let mut token = [0u8; 4];
            // SAFETY: notifyd writes one four-byte token per notification.
            while errno::retry_host(|| unsafe {
                libc::read(fd, token.as_mut_ptr().cast(), token.len()) as i32
            }) == Ok(4)
            {
                if let Err(e) = file.write_all_at(&token, 0) {
                    eprintln!("clock relay: {e}");
                    return;
                }
            }
            eprintln!("clock relay disconnected");
        })?;
    Ok(())
}

static RELAY: Mutex<Option<aim_storage::private_fd::PrivateFd>> = Mutex::new(None);

// The timer worker already pauses between batches. Subscribe on its
// kqueue so a fork child only needs to reinstall the vnode filter.
fn follow_clock(path: &std::path::Path) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;
    let file =
        aim_storage::private_fd::PrivateFd::allocate(|| std::fs::File::open(path).map(Into::into))?;
    super::park::watch_clock(file.as_raw_fd())
        .map_err(|e| std::io::Error::other(format!("clock watch errno {e}")))?;
    *RELAY.lock().unwrap() = Some(file);
    Ok(())
}

fn register(t: &Arc<TimerFd>) {
    let mut g = TIMERS.lock().unwrap();
    g.push(Arc::downgrade(t));
}

// The public end alone looks like a datagram socket. Keep the peer and
// the lock file private on both sides of a CLONE_FILES transfer.
const COUNTER: u32 = 1;
const SEMAPHORE: u32 = 2;
const TIMER: u32 = 3;

pub(super) fn export(kind: Option<&Kind>, files: &mut Vec<i32>) -> Result<u32, i32> {
    match kind {
        Some(Kind::Event(e)) => {
            files.extend([e.peer.load(Ordering::Relaxed), share_event(e)?]);
            Ok(if e.semaphore { SEMAPHORE } else { COUNTER })
        }
        Some(Kind::Timer(t)) => {
            files.extend([t.peer.load(Ordering::Relaxed), t.share()?]);
            Ok(TIMER + t.base.index())
        }
        _ => Ok(0),
    }
}

pub(super) fn import(tag: u32, files: Vec<std::os::fd::OwnedFd>) -> Result<Kind, i32> {
    use std::os::fd::{AsRawFd, IntoRawFd};
    if !(COUNTER..=TIMER + Base::Boottime.index()).contains(&tag) {
        return Err(EINVAL);
    }
    let [peer, shared]: [_; 2] = files.try_into().map_err(|_| EINVAL)?;
    for fd in [&peer, &shared] {
        // SAFETY: both rights are exclusively owned by this transfer.
        if unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
            return Err(errno::last());
        }
    }
    let peer = fdtab::hide(peer.into_raw_fd());
    let shared = fdtab::hide(shared.into_raw_fd());
    if tag < TIMER {
        return Ok(Kind::Event(Arc::new(EventFd {
            peer: AtomicI32::new(peer),
            semaphore: tag == SEMAPHORE,
            lock: Mutex::new(()),
            shared: AtomicI32::new(shared),
        })));
    }
    let t = Arc::new(TimerFd::new(peer, Base::from_index(tag - TIMER), shared));
    super::park::watch_timer(shared)?;
    register(&t);
    rearm();
    Ok(Kind::Timer(t))
}

/// Fork: an eventfd is its hidden peer (inherited), its mode and the lock
/// file the parent and child share from now on, made under the local lock
/// so that no read or write of the parent's straddles the change.
pub(super) fn save_event(e: &EventFd, w: &mut super::fork_state::Writer) {
    let peer = e.peer.load(Ordering::Relaxed);
    w.retain_private(peer);
    w.i32(peer);
    w.bool(e.semaphore);
    match share_event(e) {
        Ok(shared) => {
            w.retain_private(shared);
            w.i32(shared);
        }
        Err(error) => w.error(error),
    }
}

pub(super) fn share_event(e: &EventFd) -> Result<i32, crate::errno::Errno> {
    let _g = e.lock.lock().unwrap();
    let mut shared = e.shared.load(Ordering::Relaxed);
    if shared < 0 {
        shared = lock_file()?;
        e.shared.store(shared, Ordering::Relaxed);
    }
    Ok(shared)
}

pub(super) fn load_event(r: &mut super::fork_state::Reader) -> Arc<EventFd> {
    let peer = r.i32();
    Arc::new(EventFd {
        peer: AtomicI32::new(peer),
        semaphore: r.bool(),
        lock: Mutex::new(()),
        shared: AtomicI32::new(r.i32()),
    })
}

/// Keep both the socket peer and the shared deadline across spawn.
pub(super) fn save_timer(t: &TimerFd, w: &mut super::fork_state::Writer) {
    let peer = t.peer.load(Ordering::Relaxed);
    w.retain_private(peer);
    w.i32(peer);
    w.u32(t.base.index());
    match t.share() {
        Ok(shared) => {
            w.retain_private(shared);
            w.i32(shared);
        }
        Err(e) => w.error(e),
    }
}

pub(super) fn load_timer(r: &mut super::fork_state::Reader) -> Arc<TimerFd> {
    let peer = r.i32();
    let base = Base::from_index(r.u32());
    let t = Arc::new(TimerFd::new(peer, base, r.i32()));
    register(&t);
    t
}

fn restore_timers() -> Result<(), i32> {
    let timers = TIMERS
        .lock()
        .unwrap()
        .iter()
        .filter_map(Weak::upgrade)
        .collect::<Vec<_>>();
    for t in timers {
        let fd = t.shared.load(Ordering::Relaxed);
        if fd >= 0 {
            super::park::watch_timer(fd)?;
        }
    }
    rearm();
    Ok(())
}

pub fn after_fork_child() -> Result<(), i32> {
    *WATCHING.lock().unwrap_or_else(|e| e.into_inner()) = false;
    if let Some(file) = RELAY.lock().unwrap().as_ref() {
        use std::os::fd::AsRawFd;
        super::park::watch_clock(file.as_raw_fd())?;
        *WATCHING.lock().unwrap() = true;
    }
    restore_timers()
}

impl TimerFd {
    fn new(peer: i32, base: Base, shared: i32) -> Self {
        Self {
            shared: AtomicI32::new(shared),
            peer: AtomicI32::new(peer),
            base,
            state: Mutex::new(TimerState {
                next: 0,
                clock: base,
                interval: 0,
                token: false,
                cancel_on_set: false,
                canceled: false,
            }),
        }
    }

    /// Expirations by `now` on the timer's clock since the last read,
    /// advancing the deadline.
    fn take_expirations(s: &mut TimerState, now: u64) -> u64 {
        if s.next == 0 || now < s.next {
            return 0;
        }
        if s.interval == 0 {
            s.next = 0;
            return 1;
        }
        let n = 1 + (now - s.next) / s.interval;
        s.next += n * s.interval;
        n
    }

    fn try_read(&self, fd: i32, buf: u64, len: usize) -> Option<i64> {
        if len < 8 {
            return Some(-(EINVAL as i64));
        }

        let mut s = user_try!(self.locked());
        let now = s.clock.now();
        // `timerfd_canceled`: the cancellation is reported once,
        // and the expirations so far go with it.
        if s.canceled {
            s.canceled = false;
            Self::take_expirations(&mut s, now);
            drain(fd);
            s.token = false;
            user_try!(s.commit());
            rearm();
            return Some(-(ECANCELED as i64));
        }
        let n = Self::take_expirations(&mut s, now);
        if n > 0 {
            drain(fd);
            s.token = false;
            user_try!(s.commit());
            rearm();
            // SAFETY: guest buffer of at least 8 bytes.
            user_write!(buf, u64, n);
            return Some(8);
        }
        None
    }
}

pub fn timerfd_create(a: [u64; 6]) -> i64 {
    let (clock, flags) = (a[0], a[1]);
    let base = match clock::timer_base(clock) {
        Ok(_) if clock == CLOCK_TAI => return -(EINVAL as i64),
        Ok(b) => b,
        Err(e) if e == -(EPERM as i64) => return e,
        Err(_) => return -(EINVAL as i64),
    };
    if flags & !(O_NONBLOCK | O_CLOEXEC) != 0 {
        return -(EINVAL as i64);
    }
    let (fd, peer) = match pair(flags) {
        Ok(p) => p,
        Err(e) => return e,
    };
    let t = Arc::new(TimerFd::new(peer, base, -1));
    register(&t);
    fdtab::insert(fd, Kind::Timer(t));
    if let Err(error) = fdtab::publish_guest(fd) {
        fdtab::on_close(fd);
        unsafe {
            libc::close(fd);
        }
        return -(error as i64);
    }
    fd as i64
}

fn timer(fd: i32) -> Result<Arc<TimerFd>, i64> {
    match fdtab::get(fd) {
        Some(Kind::Timer(t)) => Ok(t),
        // SAFETY: plain fcntl to tell EBADF from EINVAL.
        _ if unsafe { libc::fcntl(fd, libc::F_GETFD) } < 0 => Err(-(EBADF as i64)),
        _ => Err(-(EINVAL as i64)),
    }
}

fn ns_of(ts: [i64; 2]) -> Option<u64> {
    (ts[0] >= 0 && (0..1_000_000_000).contains(&ts[1]))
        .then(|| ts[0] as u64 * 1_000_000_000 + ts[1] as u64)
}

fn ts_of(ns: u64) -> [i64; 2] {
    [(ns / 1_000_000_000) as i64, (ns % 1_000_000_000) as i64]
}

/// `struct itimerspec` { it_interval, it_value } of the timer now.
fn current(s: &TimerState, now: u64) -> [i64; 4] {
    let left = if s.next == 0 {
        0
    } else {
        s.next.saturating_sub(now).max(1)
    };
    let i = ts_of(s.interval);
    let v = ts_of(left);
    [i[0], i[1], v[0], v[1]]
}

pub fn timerfd_settime(a: [u64; 6]) -> i64 {
    let (fd, flags, new, old) = (a[0] as i32, a[1], a[2], a[3]);
    let t = match timer(fd) {
        Ok(t) => t,
        Err(e) => return e,
    };
    if flags & !(TFD_TIMER_ABSTIME | TFD_TIMER_CANCEL_ON_SET) != 0 {
        return -(EINVAL as i64);
    }
    // SAFETY: guest struct itimerspec.
    let v = user_read!(new, [i64; 4]);
    let (Some(interval), Some(value)) = (ns_of([v[0], v[1]]), ns_of([v[2], v[3]])) else {
        return -(EINVAL as i64);
    };
    let mut s = user_try!(t.locked());
    if old != 0 {
        let now = s.clock.now();
        // SAFETY: guest struct itimerspec.
        user_write!(old, [i64; 4], current(&s, now));
    }
    let absolute = flags & TFD_TIMER_ABSTIME != 0;
    let absolute_realtime = t.base == Base::Realtime && absolute;
    // `timerfd_setup_cancel`.
    s.cancel_on_set = absolute_realtime && flags & TFD_TIMER_CANCEL_ON_SET != 0;
    s.canceled = false;
    s.interval = interval;
    s.clock = t.base.timer(absolute);
    s.next = if value == 0 {
        0
    } else if !absolute {
        s.clock.now() + value
    } else {
        value.max(1)
    };
    drain(fd);
    s.token = false;
    user_try!(s.commit());
    rearm();
    0
}

pub fn timerfd_gettime(a: [u64; 6]) -> i64 {
    let t = match timer(a[0] as i32) {
        Ok(t) => t,
        Err(e) => return e,
    };
    let s = user_try!(t.locked());
    // SAFETY: guest struct itimerspec.
    user_write!(a[1], [i64; 4], current(&s, s.clock.now()));
    0
}

/// read(2) on an eventfd or timerfd; None when `fd` is neither.
pub fn read(fd: i32, buf: u64, len: usize) -> Option<i64> {
    read_with(fd, buf, len, || fdtab::wait_for(fd, libc::POLLIN))
}

pub(super) fn read_with(
    fd: i32,
    buf: u64,
    len: usize,
    mut wait: impl FnMut() -> i64,
) -> Option<i64> {
    loop {
        let ready = match fdtab::get(fd)? {
            Kind::Event(e) => e.try_read(fd, buf, len),
            Kind::Timer(t) => t.try_read(fd, buf, len),
            _ => return None,
        };
        if ready.is_some() {
            return ready;
        }
        if fdtab::nonblocking(fd) {
            return Some(-(EAGAIN as i64));
        }
        let r = wait();
        if r < 0 {
            return Some(r);
        }
    }
}

/// write(2) on an eventfd (a timerfd is not writable).
pub fn write(fd: i32, buf: u64, len: usize) -> Option<i64> {
    match fdtab::get(fd)? {
        Kind::Event(e) => Some(e.write(fd, buf, len)),
        Kind::Timer(_) => Some(-(EINVAL as i64)),
        _ => None,
    }
}

/// The guest is about to dup2 onto `fd`, one of our hidden peer ends: move
/// it elsewhere first.
pub fn relocate_hidden(fd: i32) {
    for (_, k) in fdtab::fds_where(|k| matches!(k, Kind::Event(_) | Kind::Timer(_))) {
        let peer = match &k {
            Kind::Event(e) => &e.peer,
            Kind::Timer(t) => &t.peer,
            _ => continue,
        };
        if peer.load(Ordering::Relaxed) == fd {
            fdtab::unhide(fd);
            peer.store(fdtab::hide(fd), Ordering::Relaxed);
            return;
        }
    }
}

#[cfg(test)]
mod publication_tests {
    use super::*;
    #[test]
    fn actual_typed_producers_publish_guest_ends_and_keep_peers_private() {
        // A closed number is asserted vacant, which only this process's own
        // descriptors can keep true: tests on other threads open them too.
        if fdtab::isolated_kernel_test(
            "sys::event::publication_tests::actual_typed_producers_publish_guest_ends_and_keep_peers_private",
        ) {
            return;
        }
        // Publication reaches the guest's view; set it up, as the other
        // publication tests do, instead of finding one another test made.
        let _view = crate::vfs::test_view();
        let event = eventfd2([0, O_CLOEXEC, 0, 0, 0, 0]);
        assert!(event >= 0, "eventfd {event}");
        let peer = match fdtab::get(event as i32) {
            Some(Kind::Event(value)) => value.peer.load(Ordering::Relaxed),
            _ => panic!("event description missing"),
        };
        assert!(fdtab::visible(event as i32));
        assert!(!fdtab::visible(peer));
        assert!(fdtab::is_hidden(peer));
        let timer = timerfd_create([1, O_CLOEXEC, 0, 0, 0, 0]);
        assert!(timer >= 0, "timerfd {timer}");
        let timer_peer = match fdtab::get(timer as i32) {
            Some(Kind::Timer(value)) => value.peer.load(Ordering::Relaxed),
            _ => panic!("timer description missing"),
        };
        assert!(fdtab::visible(timer as i32));
        assert!(!fdtab::visible(timer_peer));
        let epoll = super::super::epoll::epoll_create1([O_CLOEXEC, 0, 0, 0, 0, 0]);
        assert!(epoll >= 0, "epoll {epoll}");
        let inotify = super::super::inotify::inotify_init1([O_CLOEXEC, 0, 0, 0, 0, 0]);
        assert!(inotify >= 0, "inotify {inotify}");
        let name = std::ffi::CString::new("typed-publication").unwrap();
        let memfd = super::super::memfd::memfd_create([name.as_ptr() as u64, 1, 0, 0, 0, 0]);
        assert!(memfd >= 0, "memfd {memfd}");
        let ashmem = super::super::ashmem::open("/dev/ashmem", O_CLOEXEC).unwrap();
        assert!(ashmem >= 0, "ashmem {ashmem}");
        let pidfd = super::super::wait::open_pidfd(unsafe { libc::getpid() }, false);
        assert!(pidfd >= 0, "pidfd {pidfd}");
        let content = super::super::procfs::content_fd(b"native content", true);
        assert!(content >= 0);
        assert!(!fdtab::visible(content as i32));
        // A sibling guessing the number cannot close a pending open.
        let result =
            std::thread::spawn(move || crate::sys::fs::close([content as u64, 0, 0, 0, 0, 0]))
                .join()
                .unwrap();
        assert_eq!(result, -(crate::errno::EBADF as i64));
        assert_eq!(super::super::shared_files::opened(content), content);
        let knob = super::super::knob::open(
            b"native knob",
            true,
            super::super::knob::Knob::SelinuxContext,
        );
        assert!(knob >= 0);
        assert!(!fdtab::visible(knob as i32));
        assert_eq!(super::super::shared_files::opened(knob), knob);
        assert!(matches!(fdtab::get(knob as i32), Some(Kind::Knob(_))));
        for fd in [
            event, timer, epoll, inotify, memfd, ashmem, pidfd, content, knob,
        ] {
            assert!(fdtab::visible(fd as i32));
            assert_eq!(fdtab::SLOW[fd as usize].load(Ordering::Relaxed), 1);
            assert_eq!(super::super::fs::close([fd as u64, 0, 0, 0, 0, 0]), 0);
            assert!(!fdtab::visible(fd as i32));
        }
    }
}

#[cfg(test)]
mod clock_set_tests {
    use super::*;

    fn set(fd: i64, flags: u64, value_ns: u64) -> i64 {
        let spec = [
            0i64,
            0,
            (value_ns / 1_000_000_000) as i64,
            (value_ns % 1_000_000_000) as i64,
        ];
        timerfd_settime([fd as u64, flags, spec.as_ptr() as u64, 0, 0, 0])
    }

    fn read_once(fd: i64) -> i64 {
        let mut n = 0u64;
        super::read(fd as i32, &mut n as *mut u64 as u64, 8).unwrap()
    }

    #[test]
    fn relay_write_cancels_realtime_timer() {
        if fdtab::isolated_kernel_test(
            "sys::event::clock_set_tests::relay_write_cancels_realtime_timer",
        ) {
            return;
        }
        let _view = crate::vfs::test_view();
        let path = std::env::temp_dir().join(format!("aim-clock-test-{}", std::process::id()));
        let file = std::fs::File::create_new(&path).unwrap();
        follow_clock(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        *WATCHING.lock().unwrap() = true;
        let timer = timerfd_create([0, O_NONBLOCK | O_CLOEXEC, 0, 0, 0, 0]);
        assert!(timer >= 0);
        assert_eq!(
            set(
                timer,
                TFD_TIMER_ABSTIME | TFD_TIMER_CANCEL_ON_SET,
                Base::Realtime.now() + 3_600_000_000_000
            ),
            0
        );
        assert_eq!(read_once(timer), -(EAGAIN as i64));
        use std::os::unix::fs::FileExt;
        file.write_all_at(&[1; 4], 0).unwrap();
        let mut poll = libc::pollfd {
            fd: timer as i32,
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: the guest timer is an open pollable socket.
        assert_eq!(unsafe { libc::poll(&mut poll, 1, 2000) }, 1);
        assert_eq!(read_once(timer), -(ECANCELED as i64));
        assert_eq!(read_once(timer), -(EAGAIN as i64));
    }

    /// `timerfd_clock_was_set`: only an absolute CLOCK_REALTIME timer set
    /// with TFD_TIMER_CANCEL_ON_SET is cancelled, its next read fails with
    /// ECANCELED once, and a later settime clears it.
    #[test]
    fn a_wall_clock_step_cancels_the_timers_that_might_cancel() {
        let _view = crate::vfs::test_view();
        const REALTIME: u64 = 0;
        let hour = 3_600_000_000_000;
        let later = Base::Realtime.now() + hour;
        let cancelling = timerfd_create([REALTIME, O_NONBLOCK | O_CLOEXEC, 0, 0, 0, 0]);
        let absolute = timerfd_create([REALTIME, O_NONBLOCK | O_CLOEXEC, 0, 0, 0, 0]);
        let relative = timerfd_create([REALTIME, O_NONBLOCK | O_CLOEXEC, 0, 0, 0, 0]);
        assert_eq!(
            set(
                cancelling,
                TFD_TIMER_ABSTIME | TFD_TIMER_CANCEL_ON_SET,
                later
            ),
            0
        );
        assert_eq!(set(absolute, TFD_TIMER_ABSTIME, later), 0);
        assert_eq!(set(relative, TFD_TIMER_CANCEL_ON_SET, hour), 0);
        clock_was_set();
        assert_eq!(read_once(cancelling), -(ECANCELED as i64));
        assert_eq!(read_once(cancelling), -(EAGAIN as i64));
        assert_eq!(read_once(absolute), -(EAGAIN as i64));
        assert_eq!(read_once(relative), -(EAGAIN as i64));
        clock_was_set();
        assert_eq!(
            set(
                cancelling,
                TFD_TIMER_ABSTIME | TFD_TIMER_CANCEL_ON_SET,
                later
            ),
            0
        );
        assert_eq!(read_once(cancelling), -(EAGAIN as i64));
        for fd in [cancelling, absolute, relative] {
            assert_eq!(super::super::fs::close([fd as u64, 0, 0, 0, 0, 0]), 0);
        }
    }

    /// A timer keeps its expiry on its own clock: an absolute one on the
    /// clock it was created on, a relative REALTIME one on MONOTONIC
    /// (`__hrtimer_init`).
    #[test]
    fn a_timer_expires_on_its_own_clock() {
        let _view = crate::vfs::test_view();
        const REALTIME: u64 = 0;
        const BOOTTIME: u64 = 7;
        let hour = 3_600_000_000_000;
        let boottime = timerfd_create([BOOTTIME, O_NONBLOCK | O_CLOEXEC, 0, 0, 0, 0]);
        let realtime = timerfd_create([REALTIME, O_NONBLOCK | O_CLOEXEC, 0, 0, 0, 0]);
        let clock = |fd: i64| timer(fd as i32).unwrap().state.lock().unwrap().clock;
        let at = Base::Boottime.now() + hour;
        assert_eq!(set(boottime, TFD_TIMER_ABSTIME, at), 0);
        assert_eq!(clock(boottime), Base::Boottime);
        assert_eq!(
            timer(boottime as i32).unwrap().state.lock().unwrap().next,
            at
        );
        assert_eq!(set(realtime, 0, hour), 0);
        assert_eq!(clock(realtime), Base::Monotonic);
        assert_eq!(
            set(realtime, TFD_TIMER_ABSTIME, Base::Realtime.now() + hour),
            0
        );
        assert_eq!(clock(realtime), Base::Realtime);
        for fd in [boottime, realtime] {
            assert_eq!(super::super::fs::close([fd as u64, 0, 0, 0, 0, 0]), 0);
        }
    }

    /// An absolute BOOTTIME timer fires at its time on the boot clock,
    /// through the timer kqueue.
    #[test]
    fn an_absolute_boottime_timer_fires() {
        let _view = crate::vfs::test_view();
        const BOOTTIME: u64 = 7;
        let fd = timerfd_create([BOOTTIME, O_NONBLOCK | O_CLOEXEC, 0, 0, 0, 0]);
        let at = Base::Boottime.now() + 20_000_000;
        assert_eq!(set(fd, TFD_TIMER_ABSTIME, at), 0);
        let mut pfd = libc::pollfd {
            fd: fd as i32,
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: one pollfd on the stack.
        assert_eq!(unsafe { libc::poll(&mut pfd, 1, 2_000) }, 1);
        assert!(Base::Boottime.now() >= at);
        assert_eq!(read_once(fd), 8);
        assert_eq!(super::super::fs::close([fd as u64, 0, 0, 0, 0, 0]), 0);
    }
}

#[cfg(test)]
mod count_tests {
    use super::*;

    fn write_count(fd: i64, v: u64) -> i64 {
        super::write(fd as i32, &v as *const u64 as u64, 8).unwrap()
    }

    fn read_count(fd: i64) -> i64 {
        let mut v = 0u64;
        match super::read(fd as i32, &mut v as *mut u64 as u64, 8).unwrap() {
            8 => v as i64,
            error => error,
        }
    }

    /// Whether the guest end is writable now, as poll, select and epoll
    /// see it.
    fn writable(fd: i64) -> bool {
        let mut entry = libc::pollfd {
            fd: fd as i32,
            events: libc::POLLOUT,
            revents: 0,
        };
        // SAFETY: one pollfd on the stack.
        unsafe { libc::poll(&mut entry, 1, 0) == 1 }
    }

    /// Whether a write on `fd` has started waiting for reads.
    fn watched(fd: i64) -> bool {
        match fdtab::get(fd as i32) {
            Some(Kind::Event(e)) => e.shared.load(Ordering::Relaxed) >= 0,
            _ => false,
        }
    }

    /// Blocks until a write on `fd` waits for reads.
    fn until_watched(fd: i64) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while !watched(fd) {
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    }

    /// A write waiting for room for a value that overflows leaves the fd
    /// writable while a write of 1 would not block: `eventfd_poll` reports
    /// EPOLLOUT from the count alone. A read then lets the write in.
    #[test]
    fn a_waiting_overflowing_write_leaves_the_count_writable() {
        let _view = crate::vfs::test_view();
        let counter = eventfd2([10, 0, 0, 0, 0, 0]);
        assert!(counter >= 0);
        let writer = std::thread::spawn(move || write_count(counter, u64::MAX - 10));
        until_watched(counter);
        std::thread::sleep(std::time::Duration::from_millis(20));
        assert!(!writer.is_finished());
        assert!(writable(counter));
        let ep = super::super::epoll::epoll_create1([O_CLOEXEC, 0, 0, 0, 0, 0]);
        assert!(ep >= 0);
        let event = [libc::POLLOUT as u64, 7];
        assert_eq!(
            super::super::epoll::epoll_ctl([
                ep as u64,
                1,
                counter as u64,
                event.as_ptr() as u64,
                0,
                0
            ]),
            0
        );
        let mut output = [0u64; 2];
        assert_eq!(
            super::super::epoll::epoll_pwait([ep as u64, output.as_mut_ptr() as u64, 1, 0, 0, 0]),
            1
        );
        assert_eq!(output[0] as u32, libc::POLLOUT as u32);
        assert_eq!(read_count(counter), 10);
        assert_eq!(writer.join().unwrap(), 8);
        assert!(writable(counter));
        assert_eq!(read_count(counter), (u64::MAX - 10) as i64);
        assert_eq!(super::super::fs::close([ep as u64, 0, 0, 0, 0, 0]), 0);
        assert_eq!(super::super::fs::close([counter as u64, 0, 0, 0, 0, 0]), 0);
    }

    /// The lowest free host fd, which the guest's next open takes.
    fn lowest_free() -> i32 {
        // SAFETY: duplicating stdin to the lowest free slot, then closing it.
        unsafe {
            let fd = libc::fcntl(0, libc::F_DUPFD, 0);
            assert!(fd >= 0);
            libc::close(fd);
            fd
        }
    }

    /// A waiting write keeps its own descriptors out of the guest's way:
    /// the guest's next open still takes the lowest free number.
    #[test]
    fn a_waiting_write_takes_no_guest_fd() {
        // Other tests open and close fds concurrently.
        if fdtab::isolated_kernel_test("sys::event::count_tests::a_waiting_write_takes_no_guest_fd")
        {
            return;
        }
        let _view = crate::vfs::test_view();
        let counter = eventfd2([10, 0, 0, 0, 0, 0]);
        assert!(counter >= 0);
        let free = lowest_free();
        let writer = std::thread::spawn(move || write_count(counter, u64::MAX - 10));
        until_watched(counter);
        std::thread::sleep(std::time::Duration::from_millis(20));
        assert!(!writer.is_finished());
        assert_eq!(lowest_free(), free);
        assert_eq!(read_count(counter), 10);
        assert_eq!(writer.join().unwrap(), 8);
        assert_eq!(lowest_free(), free);
        assert_eq!(super::super::fs::close([counter as u64, 0, 0, 0, 0, 0]), 0);
    }

    extern "C" fn interrupt(_: i32) {}

    /// A blocked overflowing write that a signal interrupts fails with
    /// EINTR and leaves the count, and the fd writable, as they were.
    #[test]
    fn an_interrupted_overflowing_write_leaves_the_count_writable() {
        // A signal handler is installed for the process.
        if fdtab::isolated_kernel_test(
            "sys::event::count_tests::an_interrupted_overflowing_write_leaves_the_count_writable",
        ) {
            return;
        }
        let _view = crate::vfs::test_view();
        // SAFETY: a handler without SA_RESTART, for this process only.
        unsafe {
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = interrupt as *const () as usize;
            libc::sigemptyset(&mut action.sa_mask);
            assert_eq!(
                libc::sigaction(libc::SIGUSR2, &action, std::ptr::null_mut()),
                0
            );
        }
        let counter = eventfd2([10, 0, 0, 0, 0, 0]);
        assert!(counter >= 0);
        let (tx, rx) = std::sync::mpsc::channel();
        let writer = std::thread::spawn(move || {
            // SAFETY: this thread's own handle.
            tx.send(unsafe { libc::pthread_self() } as usize).unwrap();
            write_count(counter, u64::MAX - 10)
        });
        let thread = rx.recv().unwrap();
        until_watched(counter);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        // Until it lands in the wait rather than just before it.
        while !writer.is_finished() {
            assert!(std::time::Instant::now() < deadline);
            // SAFETY: signalling the writer thread, which is still joinable.
            assert_eq!(
                unsafe { libc::pthread_kill(thread as libc::pthread_t, libc::SIGUSR2) },
                0
            );
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        assert_eq!(writer.join().unwrap(), -(EINTR as i64));
        assert!(writable(counter));
        assert_eq!(read_count(counter), 10);
        assert_eq!(super::super::fs::close([counter as u64, 0, 0, 0, 0, 0]), 0);
    }

    /// Once a fork shares the count, a write waits for a read or write of
    /// another process sharing it to finish (`wqh.lock` is one lock).
    #[test]
    fn a_shared_count_is_one_lock_across_processes() {
        // A Darwin fork child runs below.
        if fdtab::isolated_kernel_test(
            "sys::event::count_tests::a_shared_count_is_one_lock_across_processes",
        ) {
            return;
        }
        let _view = crate::vfs::test_view();
        let counter = eventfd2([0, O_NONBLOCK, 0, 0, 0, 0]);
        assert!(counter >= 0);
        let Some(Kind::Event(e)) = fdtab::get(counter as i32) else {
            panic!("no eventfd")
        };
        save_event(&e, &mut super::super::fork_state::Writer::default());
        let shared = e.shared.load(Ordering::Relaxed);
        assert!(shared >= 0);
        let mut ready = [0i32; 2];
        // SAFETY: a pipe into a local array.
        assert_eq!(unsafe { libc::pipe(ready.as_mut_ptr()) }, 0);
        // SAFETY: the child only locks, writes, sleeps and exits.
        let child = unsafe { libc::fork() };
        if child == 0 {
            unsafe {
                if record_lock(shared, libc::F_WRLCK).is_ok() {
                    libc::write(ready[1], [1u8].as_ptr().cast(), 1);
                    libc::usleep(200_000);
                }
                libc::_exit(0);
            }
        }
        assert!(child > 0);
        let mut byte = 0u8;
        // SAFETY: reading a byte into a local.
        assert_eq!(
            unsafe { libc::read(ready[0], (&mut byte as *mut u8).cast(), 1) },
            1
        );
        let start = std::time::Instant::now();
        assert_eq!(write_count(counter, 1), 8);
        assert!(start.elapsed() >= std::time::Duration::from_millis(100));
        // SAFETY: reaping the child forked above.
        assert_eq!(
            unsafe { libc::waitpid(child, std::ptr::null_mut(), 0) },
            child
        );
        assert_eq!(read_count(counter), 1);
        // SAFETY: our pipe.
        unsafe {
            libc::close(ready[0]);
            libc::close(ready[1]);
        }
        assert_eq!(super::super::fs::close([counter as u64, 0, 0, 0, 0, 0]), 0);
    }
}
