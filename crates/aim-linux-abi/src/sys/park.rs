//! Blocking for guest threads: a per-thread parker that futex wakes, signals
//! and deadlines unpark, plus the sleeps built on it.
//!
//! Darwin's timed waits (`__ulock_wait2`, Mach semaphores, psynch) fire up to
//! 10% late: 2 ms on a 20 ms wait, 8 ms for semaphores. Only a kqueue
//! EVFILT_TIMER with zero leeway is precise (+30 µs; ADR 0012, "Platform
//! probes"). A deadline is therefore armed on one process-wide kqueue whose
//! host thread unparks the waiter when it fires, and the wait itself stays
//! untimed on `os_sync_wait_on_address`.
//!
//! A deadline stays on its own clock (`clock::Deadline`). kqueue timers
//! and `__ulock_wait2` count CLOCK_MONOTONIC, which stops while the host
//! sleeps; the timer of a deadline on a clock that does not (BOOTTIME,
//! REALTIME) counts `mach_continuous_time` instead
//! (NOTE_MACH_CONTINUOUS_TIME).

use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering::SeqCst};

use super::clock::{self, Base, Deadline};
use crate::errno::{EBADF, EINTR, EINVAL};

unsafe extern "C" {
    fn os_sync_wait_on_address(addr: *mut libc::c_void, value: u64, size: usize, flags: u32)
    -> i32;
    fn __ulock_wait2(
        op: u32,
        addr: *mut libc::c_void,
        value: u64,
        timeout_ns: u64,
        value2: u64,
    ) -> i32;
    fn os_sync_wake_by_address_any(addr: *mut libc::c_void, size: usize, flags: u32) -> i32;
}

/// `UL_COMPARE_AND_WAIT | ULF_NO_ERRNO`: the flavour `os_sync` uses for a
/// private 4-byte word.
const UL_WAIT: u32 = 1 | 0x0100_0000;

pub fn monotonic() -> u64 {
    Base::Monotonic.now()
}

/// A guest `struct timespec` in nanoseconds, or -EINVAL.
pub fn read_timespec(p: u64) -> Result<u64, i64> {
    // SAFETY: guest timespec { i64 tv_sec; i64 tv_nsec; }.
    let [sec, nsec] = user_read!(p, [i64; 2]);
    if sec < 0 || !(0..1_000_000_000).contains(&nsec) {
        return Err(-(EINVAL as i64));
    }
    Ok((sec as u64)
        .saturating_mul(1_000_000_000)
        .saturating_add(nsec as u64))
}

pub fn write_timespec(p: u64, ns: u64) -> Result<(), crate::errno::Errno> {
    let v = [(ns / 1_000_000_000) as i64, (ns % 1_000_000_000) as i64];
    // SAFETY: guest timespec.
    user_write!(p, [i64; 2], v);
    Ok(())
}

/// A monotonic deadline `ns` from now.
pub fn after(ns: u64) -> Deadline {
    Deadline::after(Base::Monotonic, ns)
}

/// One per guest thread. States: 0 idle, 1 unparked (a token), 2 parked.
#[derive(Default)]
pub struct Parker {
    word: AtomicU32,
}

impl Parker {
    pub const fn new() -> Self {
        Self {
            word: AtomicU32::new(0),
        }
    }

    fn addr(&self) -> *mut libc::c_void {
        self.word.as_ptr() as *mut _
    }

    /// A private memory barrier can rendezvous here while this thread
    /// touches no guest memory. Acquire the park entry and release to
    /// the exit swap (possibly through unpark), without consuming a wake.
    pub(super) fn barrier_if_parked(&self) -> bool {
        self.word.compare_exchange(2, 2, SeqCst, SeqCst).is_ok()
    }

    pub fn unpark(&self) {
        if self.word.swap(1, SeqCst) == 2 {
            // SAFETY: waking waiters on our own word.
            unsafe { os_sync_wake_by_address_any(self.addr(), 4, 0) };
        }
    }

    /// Block until unparked, `deadline` passes, or a host signal interrupts
    /// the wait. Returns early and spuriously; callers re-check their
    /// condition, pending signals and the clock after every return. `tid` is
    /// the caller's (the timer unparks it by tid).
    pub fn park(&self, tid: i32, deadline: Option<Deadline>) {
        if self.word.swap(0, SeqCst) == 1
            || self.word.compare_exchange(0, 2, SeqCst, SeqCst).is_err()
        {
            self.word.store(0, SeqCst);
            return;
        }
        let timer = deadline.and_then(|d| arm(tid, d));
        loop {
            let r = match (deadline, timer) {
                (Some(d), None) => {
                    let left = d.left();
                    if left == 0 {
                        break;
                    }
                    // SAFETY: waiting on our own word. Without a timer
                    // kqueue the deadline carries Darwin's timer leeway.
                    unsafe { __ulock_wait2(UL_WAIT, self.addr(), 2, left, 0) }
                }
                // SAFETY: waiting on our own word.
                _ => unsafe { os_sync_wait_on_address(self.addr(), 2, 4, 0) },
            };
            // Unparked, or interrupted (EINTR) or timed out.
            if self.word.load(SeqCst) != 2 || r < 0 {
                break;
            }
            if deadline.is_some_and(Deadline::passed) {
                break;
            }
        }
        if let Some(t) = timer {
            disarm(t);
        }
        // Acquire any barrier published even on timeout or signal return.
        self.word.swap(0, SeqCst);
    }
}

// ---- precise deadlines ------------------------------------------------------

/// The timer kqueue, or -1.
static TIMER_KQ: Mutex<i32> = Mutex::new(-1);
static NEXT_TIMER: AtomicU64 = AtomicU64::new(1);

fn new_timer_kq() -> Option<i32> {
    // SAFETY: plain kqueue creation.
    let kq = unsafe { libc::kqueue() };
    if kq < 0 {
        return None;
    }
    // Out of the guest's way and out of /proc/self/fd. If the guest closes
    // it anyway, arming fails with EBADF and a new one is made.
    let kq = super::fdtab::hide(kq);
    if std::thread::Builder::new()
        .name("linux-abi-timers".into())
        .spawn(move || timer_loop(kq))
        .is_err()
    {
        super::fdtab::unhide(kq);
        // SAFETY: creation failed and the queue was never published.
        unsafe { libc::close(kq) };
        return None;
    }
    Some(kq)
}

pub(super) fn worker_count() -> i32 {
    i32::from(*TIMER_KQ.lock().unwrap() >= 0)
}

// Between batches the worker owns no runtime locks. Even if kevent
// returns during fork, only the parent processes the returned events.
static WAITING: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(-1);
const HELD: i32 = -2;

pub(super) struct PausedTimer(i32);

impl PausedTimer {
    pub(super) fn hold() -> Result<Self, i32> {
        let kq = *TIMER_KQ.lock().unwrap();
        if kq >= 0 {
            let until = std::time::Instant::now() + std::time::Duration::from_millis(10);
            while WAITING.compare_exchange(kq, HELD, SeqCst, SeqCst).is_err() {
                if std::time::Instant::now() >= until {
                    return Err(crate::errno::EAGAIN);
                }
                std::thread::yield_now();
            }
        }
        Ok(Self(kq))
    }

    pub(super) fn discard(mut self) {
        if self.0 >= 0 {
            // Darwin did not inherit the kqueue or its worker. Do not
            // close the number, which is already free in this process.
            super::fdtab::unhide(self.0);
            *TIMER_KQ.lock().unwrap() = -1;
            self.0 = -1;
        }
    }
}

impl Drop for PausedTimer {
    fn drop(&mut self) {
        WAITING.store(self.0, SeqCst);
    }
}

/// The current timer kqueue; `stale` (one that failed with EBADF) is
/// replaced.
fn timer_kq(stale: i32) -> Option<i32> {
    let mut kq = TIMER_KQ.lock().unwrap_or_else(|e| e.into_inner());
    if *kq < 0 || *kq == stale {
        if *kq >= 0 {
            super::fdtab::unhide(*kq);
        }
        *kq = new_timer_kq()?;
    }
    Some(*kq)
}

fn kevent(kq: i32, ev: &libc::kevent64_s) -> i32 {
    // SAFETY: one change, no events out.
    unsafe { libc::kevent64(kq, ev, 1, std::ptr::null_mut(), 0, 0, std::ptr::null()) }
}

fn timer_event(id: u64, flags: u16, fflags: u32, data: i64, udata: u64) -> libc::kevent64_s {
    libc::kevent64_s {
        ident: id,
        filter: libc::EVFILT_TIMER,
        flags,
        fflags,
        data,
        udata,
        ext: [0, 0],
    }
}

/// `udata` of a POSIX timer's expiry, handed to `ptimer`; any other event
/// unparks the tid in its `udata`.
pub const PTIMER_EXPIRY: u64 = 1 << 63;

/// `udata` of a timerfd's expiry, handed to `event`.
pub const TIMERFD_EXPIRY: u64 = 1 << 62;

/// Changes to the shared open description can advance a deadline even
/// when the process setting it exits before the timer fires.
pub(super) fn watch_timer(fd: i32) -> Result<(), i32> {
    watch_change(fd, TIMERFD_EXPIRY, libc::EVFILT_READ, 0)
}

const CLOCK_CHANGE: u64 = 1 << 61;

/// With an address in `udata`: the word a shared futex waiter sleeps on.
const WORD_EXPIRY: u64 = 1 << 60;

pub(super) fn watch_clock(fd: i32) -> Result<(), i32> {
    watch_change(fd, CLOCK_CHANGE, libc::EVFILT_VNODE, libc::NOTE_WRITE)
}

fn watch_change(fd: i32, udata: u64, filter: i16, fflags: u32) -> Result<(), i32> {
    let kq = timer_kq(-1).ok_or(crate::errno::EIO)?;
    let change = libc::kevent64_s {
        ident: fd as u64,
        filter,
        flags: libc::EV_ADD | libc::EV_CLEAR,
        fflags,
        data: 0,
        udata,
        ext: [0, 0],
    };
    if kevent(kq, &change) < 0 {
        return Err(crate::errno::last());
    }
    Ok(())
}

/// A fresh identifier for [`arm_event`].
pub fn timer_id() -> u64 {
    NEXT_TIMER.fetch_add(1, SeqCst)
}

/// Fire timer `id` once at `deadline`, delivering `udata`. Returns the
/// kqueue it is armed on, for [`disarm`].
pub fn arm_event(id: u64, udata: u64, deadline: Deadline) -> Option<i32> {
    let rel = deadline.left().max(1);
    let clock = if deadline.base.counts_sleep() {
        libc::NOTE_MACH_CONTINUOUS_TIME
    } else {
        0
    };
    let ev = timer_event(
        id,
        libc::EV_ADD | libc::EV_ONESHOT,
        libc::NOTE_NSECONDS | libc::NOTE_LEEWAY | libc::NOTE_CRITICAL | clock,
        rel.min(i64::MAX as u64) as i64,
        udata,
    );
    let mut stale = -1;
    for _ in 0..2 {
        let kq = timer_kq(stale)?;
        if kevent(kq, &ev) == 0 {
            return Some(kq);
        }
        if crate::errno::last() != EBADF {
            return None;
        }
        stale = kq;
    }
    None
}

/// Unpark `tid` at `deadline`. None if no timer could be armed.
fn arm(tid: i32, deadline: Deadline) -> Option<(i32, u64)> {
    let id = timer_id();
    arm_event(id, tid as u32 as u64, deadline).map(|kq| (kq, id))
}

/// Wake the shared futex waiter on `word` at `deadline`.
pub(super) fn arm_word(word: &'static AtomicU32, deadline: Deadline) -> Option<(i32, u64)> {
    let id = timer_id();
    arm_event(id, WORD_EXPIRY | word.as_ptr() as u64, deadline).map(|kq| (kq, id))
}

pub fn disarm((kq, id): (i32, u64)) {
    kevent(kq, &timer_event(id, libc::EV_DELETE, 0, 0, 0));
}

fn timer_loop(kq: i32) {
    // SAFETY: this host thread takes no signals, so the kernel never picks
    // it for a process-directed one; it runs at the highest QoS so that a
    // busy host delays expiries as little as possible.
    unsafe {
        libc::pthread_set_qos_class_self_np(libc::qos_class_t::QOS_CLASS_USER_INTERACTIVE, 0);
        let mut all: libc::sigset_t = 0;
        libc::sigfillset(&mut all);
        libc::pthread_sigmask(libc::SIG_BLOCK, &all, std::ptr::null_mut());
    }
    // SAFETY: an all-zero kevent64_s is valid.
    let mut evs: [libc::kevent64_s; 16] = unsafe { std::mem::zeroed() };
    loop {
        WAITING.store(kq, SeqCst);
        // SAFETY: waiting for events into a local buffer.
        let n = unsafe {
            libc::kevent64(
                kq,
                std::ptr::null(),
                0,
                evs.as_mut_ptr(),
                evs.len() as i32,
                0,
                std::ptr::null(),
            )
        };
        let interrupted = n < 0 && crate::errno::last() == EINTR;
        while WAITING.compare_exchange(kq, -1, SeqCst, SeqCst) == Err(HELD) {
            std::thread::sleep(std::time::Duration::from_micros(50));
        }
        if interrupted {
            continue;
        }
        if n < 0 {
            // Closed by the guest: `arm` makes a new one.
            return;
        }
        for ev in &evs[..n as usize] {
            if ev.udata == CLOCK_CHANGE {
                super::event::clock_was_set();
                continue;
            }
            if ev.udata & PTIMER_EXPIRY != 0 {
                super::ptimer::expired(ev.ident);
            } else if ev.udata == TIMERFD_EXPIRY {
                super::event::timerfd_expired();
            } else if ev.udata & WORD_EXPIRY != 0 {
                super::futex::word_expired(ev.udata & !WORD_EXPIRY);
            } else {
                super::thread::unpark(ev.udata as i32);
            }
        }
    }
}

// ---- sleeps -----------------------------------------------------------------

const TIMER_ABSTIME: u64 = 1;

/// Sleep until `deadline`. Returns -EINTR (and the time left) when a guest
/// signal handler is to run; signals with no handler do not interrupt.
fn sleep_until(deadline: Deadline) -> Result<(), u64> {
    let Some(th) = super::thread::current() else {
        return Ok(());
    };
    loop {
        let left = deadline.left();
        if left == 0 {
            return Ok(());
        }
        if super::signal::interrupted(th) {
            return Err(left);
        }
        th.park_for_fork(Some(deadline));
    }
}

/// nanosleep(req, rem).
pub fn nanosleep(a: [u64; 6]) -> i64 {
    let ns = match read_timespec(a[0]) {
        Ok(n) => n,
        Err(e) => return e,
    };
    match sleep_until(after(ns)) {
        Ok(()) => 0,
        Err(left) => {
            if a[1] != 0 {
                user_try!(write_timespec(a[1], left));
            }
            -(EINTR as i64)
        }
    }
}

/// clock_nanosleep(clock, flags, req, rem).
pub fn clock_nanosleep(a: [u64; 6]) -> i64 {
    let (clock, flags, req, rem) = (a[0], a[1], a[2], a[3]);
    let cpu = match clock::cpu_timer(clock) {
        Ok(c) => c,
        Err(e) => return e,
    };
    if let Some(cpu) = cpu {
        if cpu.is_calling_thread() {
            return -(EINVAL as i64);
        }
        let ns = match read_timespec(req) {
            Ok(n) => n,
            Err(e) => return e,
        };
        return cpu_sleep(cpu, flags, ns, rem);
    }
    let base = match clock::timer_base(clock) {
        Ok(b) => b,
        Err(e) => return e,
    };
    let ns = match read_timespec(req) {
        Ok(n) => n,
        Err(e) => return e,
    };
    let abs = flags & TIMER_ABSTIME != 0;
    let deadline = if abs {
        Deadline { base, ns }
    } else {
        Deadline::after(base.timer(false), ns)
    };
    match sleep_until(deadline) {
        Ok(()) => 0,
        Err(left) => {
            if !abs && rem != 0 {
                user_try!(write_timespec(rem, left));
            }
            -(EINTR as i64)
        }
    }
}

fn cpu_sleep(cpu: clock::CpuClock, flags: u64, ns: u64, rem: u64) -> i64 {
    let absolute = flags & TIMER_ABSTIME != 0;
    let start = match cpu.now() {
        Ok(n) => n,
        Err(e) => return e,
    };
    let end = if absolute {
        ns
    } else {
        start.saturating_add(ns)
    };
    let Some(th) = super::thread::current() else {
        return -(EINVAL as i64);
    };
    loop {
        let now = match cpu.now() {
            Ok(n) => n,
            Err(_) => return -(crate::errno::ESRCH as i64),
        };
        let left = end.saturating_sub(now);
        if left == 0 {
            return 0;
        }
        if super::signal::interrupted(th) {
            if !absolute && rem != 0 {
                user_try!(write_timespec(rem, left));
            }
            return -(EINTR as i64);
        }
        th.park_for_fork(Some(clock::TimerClock::Cpu(cpu).deadline(end)));
    }
}
