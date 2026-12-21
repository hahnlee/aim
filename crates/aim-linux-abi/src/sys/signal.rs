//! Linux signals on Darwin.
//!
//! Guest dispositions, masks, pending sets and alternate stacks live in the
//! layer; the host signal mask never follows the guest's. Linux frames
//! (`sigframe`) are built only where the guest register state is complete:
//! - in guest code, from a host signal handler: synchronous faults, and the
//!   carrier signal that pokes a thread for an asynchronous signal;
//! - at syscall exit, from the saved `GuestContext`: the trampoline calls
//!   [`linux_abi_deliver`] while the thread's attention flag is set.
//!
//! Anywhere else (the trampoline, host code) a poke only leaves the
//! attention flag set, and the next exit check delivers. Blocking syscalls
//! of the layer re-check it through the thread's parker; a blocking Darwin
//! syscall returns EINTR and is restarted when no handler runs (or when the
//! handler has SA_RESTART), as Linux restarts it.
//!
//! - Asynchronous guest signals are queued per thread or per process. The
//!   target's flag is set, its parker unparked and the carrier (Darwin
//!   SIGEMT, which Linux lacks) raised on its host thread. This also gives
//!   Linux's real-time signals 32..64, which Darwin does not have.
//! - Host signals from outside (another process, a terminal) are forwarded
//!   as process-directed guest signals.
//! - `rt_sigreturn` loads the frame into the context and resumes through a
//!   `udf` trap whose SIGILL handler sets every register: on arm64 there is
//!   no other exact way back to an arbitrary pc (ADR 0012, "Platform probes").

use std::sync::Mutex;
use std::sync::atomic::{
    AtomicBool, AtomicI32, AtomicU32, AtomicU64, Ordering::Relaxed, Ordering::SeqCst,
};

use super::sigframe::{
    self, AltStack, Cpu, DarwinMcontext, Entry, KSigaction, MINSIGSTKSZ, SIG_DFL, SIG_IGN,
    SS_AUTODISARM, SS_DISABLE, SS_ONSTACK, Siginfo,
};
use super::thread::{self, Thread};
use super::{park, ptimer, window};
use crate::context::{self, GuestContext};
use crate::errno::{EAGAIN, EINTR, EINVAL, ENOMEM, EPERM, ESRCH};

const NSIG: i32 = 64;
const SIGKILL: i32 = 9;
const SIGSTOP: i32 = 19;
const SIGCONT: i32 = 18;
pub(super) const UNBLOCKABLE: u64 = bit(SIGKILL) | bit(SIGSTOP);
/// Delivered before other pending signals, as Linux's `dequeue_synchronous_signal`.
const SYNCHRONOUS: u64 = bit(4) | bit(5) | bit(7) | bit(8) | bit(11) | bit(31);
/// Linux's `SIG_KERNEL_COREDUMP_MASK`: their default action dumps core
/// from the thread that takes them.
const COREDUMP: u64 = SYNCHRONOUS | bit(3) | bit(6) | bit(24) | bit(25);

const SA_NOCLDSTOP: u64 = 1;
const SA_NOCLDWAIT: u64 = 2;
const SA_RESTART: u64 = 0x1000_0000;
const SA_NODEFER: u64 = 0x4000_0000;
const SA_RESETHAND: u64 = 0x8000_0000;

/// The host signal that pokes a guest thread.
pub(super) const CARRIER: i32 = libc::SIGEMT;
/// Host signals the kernel raises on the thread whose syscall caused them.
const THREAD_DIRECTED: u64 = bit(13) | bit(25); // SIGPIPE, SIGXFSZ
/// Queued signals per queue; beyond it sigqueue fails with EAGAIN.
const MAX_QUEUED: usize = 4096;

const fn bit(sig: i32) -> u64 {
    1 << (sig - 1)
}

fn lowest(set: u64) -> i32 {
    set.trailing_zeros() as i32 + 1
}

/// Linux -> Darwin signal numbers (0 when Darwin has no equivalent).
pub fn to_host(sig: i32) -> i32 {
    aim_storage::process_namespace::signal_to_host(sig)
}

/// Darwin -> Linux signal numbers (0 for SIGEMT and SIGINFO).
pub fn from_host(h: i32) -> i32 {
    aim_storage::process_namespace::signal_from_host(h)
}

enum Default {
    Ignore,
    Stop,
    Die,
}

fn default_action(sig: i32) -> Default {
    match sig {
        17 | 18 | 23 | 28 => Default::Ignore,
        19..=22 => Default::Stop,
        _ => Default::Die,
    }
}

/// Linux's `complete_signal`: a signal whose default action kills, sent to
/// a thread that does not block it (`real_blocked`; one waiting for it in
/// sigtimedwait does), ends the whole group at once, whatever its threads
/// are blocked in. A core-dumping signal and one to a traced task
/// (`addressed`: the thread, or the leader for the process) are left to the
/// thread that takes it.
fn kills_group(th: &Thread, sig: i32, addressed: i32) -> bool {
    COREDUMP & bit(sig) == 0
        && th.sig.mask() & bit(sig) == 0
        && action(sig).handler == SIG_DFL
        && matches!(default_action(sig), Default::Die)
        && super::ptrace::tracer_of(addressed) == 0
}

/// The fatal signal a sender decided the group dies of; the router dies of
/// it, so the sender (a peer's agent, a timer holding its lock) returns.
static GROUP_FATAL: AtomicI32 = AtomicI32::new(0);

fn kill_group(sig: i32) {
    let _ = GROUP_FATAL.compare_exchange(0, sig, SeqCst, SeqCst);
    EXTERNAL_ROUTER.unpark();
}

fn ignored(sig: i32, act: &KSigaction) -> bool {
    act.handler == SIG_IGN
        || act.handler == SIG_DFL && matches!(default_action(sig), Default::Ignore)
}

/// The guest's default action for a fatal signal: the process dies of the
/// Darwin equivalent (so its parent sees the signal), or exits 128+sig
/// with the signal in its record, from which its parent's wait reports it
/// (`wait::status_of`). Only a process of a pid namespace has a record
/// (`procrec`); without one its parent sees the exit.
pub fn die(sig: i32) -> ! {
    thread::begin_group_exit();
    crate::diag::report_death(sig);
    super::ptrace::process_ending(sig);
    super::fork::spawn::wait_handovers();
    // As `exit_group`: a parent outside the namespace drops no entry.
    // SAFETY: trivial.
    if !super::pidns::contains(unsafe { libc::getppid() }) {
        super::cred::forget(libc_getpid());
    }
    super::pidns::leave();
    let h = to_host(sig);
    // SAFETY: restoring the default action and raising it on this thread.
    unsafe {
        if h != 0 {
            libc::signal(h, libc::SIG_DFL);
            let mut set: libc::sigset_t = 0;
            libc::sigaddset(&mut set, h);
            libc::pthread_sigmask(libc::SIG_UNBLOCK, &set, std::ptr::null_mut());
            libc::pthread_kill(libc::pthread_self(), h);
        }
        super::procrec::set_fatal(sig);
        libc::_exit(128 + sig)
    }
}

static ACTIONS: Mutex<[KSigaction; NSIG as usize]> = Mutex::new(
    [KSigaction {
        handler: 0,
        flags: 0,
        restorer: 0,
        mask: 0,
    }; NSIG as usize],
);

fn action(sig: i32) -> KSigaction {
    ACTIONS.lock().unwrap_or_else(|e| e.into_inner())[sig as usize - 1]
}

/// Pending signals: standard signals coalesce, real-time ones queue.
struct Pending {
    set: u64,
    queue: Vec<Siginfo>,
}

impl Pending {
    const fn new() -> Self {
        Pending {
            set: 0,
            queue: Vec::new(),
        }
    }

    /// Ok(false) when a standard signal was already pending.
    fn push(&mut self, info: Siginfo) -> Result<bool, i64> {
        let b = bit(info.signo);
        if info.signo < 32 && self.set & b != 0 {
            return Ok(false);
        }
        if self.queue.len() >= MAX_QUEUED {
            return Err(-(EAGAIN as i64));
        }
        self.queue.push(info);
        self.set |= b;
        Ok(true)
    }

    fn take(&mut self, sig: i32) -> Option<Siginfo> {
        let i = self.queue.iter().position(|q| q.signo == sig)?;
        let mut info = self.queue.remove(i);
        if !self.queue.iter().any(|q| q.signo == sig) {
            self.set &= !bit(sig);
        }
        if info.code == ptimer::SI_TIMER {
            ptimer::dequeued(&mut info);
        }
        Some(info)
    }

    fn flush(&mut self, sig: i32) {
        self.queue.retain_mut(|q| {
            if q.signo == sig && q.code == ptimer::SI_TIMER {
                ptimer::dequeued(q);
            }
            q.signo != sig
        });
        self.set &= !bit(sig);
    }
}

static PROCESS: Mutex<Pending> = Mutex::new(Pending::new());

fn process() -> std::sync::MutexGuard<'static, Pending> {
    PROCESS.lock().unwrap_or_else(|e| e.into_inner())
}

/// A signal taken off a queue whose handler is to run.
struct Taken {
    info: Siginfo,
    act: KSigaction,
}

/// Per-thread signal state. `attn` is read by the trampoline; the rest is
/// written by the owner only, except `pending` (by senders).
pub struct ThreadSignals {
    pub attn: AtomicU32,
    mask: AtomicU64,
    /// Host signals raised by this thread's own syscalls, recorded without
    /// locks by the handler and queued by [`take`].
    own: AtomicU64,
    /// Signals `rt_sigtimedwait` is waiting for: routable here although
    /// blocked, as Linux's `real_blocked`.
    waitset: AtomicU64,
    /// Set while the thread waits in a signalfd read, which every signal
    /// sent to the process wakes (`signalfd_notify`).
    reading: AtomicBool,
    /// The wake token of the thread's signalfd polls, made by the first.
    pub(super) signalfd_wake: std::sync::OnceLock<super::signalfd::Token>,
    pending: Mutex<Pending>,
    alt: Mutex<AltStack>,
    /// `rt_sigsuspend`'s mask to restore after the handler.
    saved_mask: Mutex<Option<u64>>,
    /// A signal taken by a blocking syscall that returns EINTR for it.
    stash: Mutex<Option<Taken>>,
    /// The syscall that just returned (nr + 1, bit 63: timed wait) and its
    /// first argument, for SA_RESTART.
    restart_nr: AtomicU64,
    restart_a0: AtomicU64,
    /// After `rt_sigreturn`: the context must be resumed exactly.
    exact: AtomicBool,
    /// The syscall's EINTR is Linux's plain EINTR, never restarted: a
    /// wait with a timeout (`sock_intr_errno`).
    no_restart: AtomicBool,
    /// Set while the thread blocks in [`interruptible`].
    waker: Mutex<Option<Waker>>,
}

/// A borrowed `dyn Fn` with its lifetime erased; [`interruptible`] clears it
/// before the closure goes away.
struct Waker(*const (dyn Fn() + Sync));

// SAFETY: the closure is Sync and outlives its registration.
unsafe impl Send for Waker {}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl ThreadSignals {
    pub fn new(mask: u64) -> Self {
        ThreadSignals {
            attn: AtomicU32::new(0),
            mask: AtomicU64::new(mask),
            own: AtomicU64::new(0),
            waitset: AtomicU64::new(0),
            reading: AtomicBool::new(false),
            signalfd_wake: std::sync::OnceLock::new(),
            pending: Mutex::new(Pending::new()),
            alt: Mutex::new(AltStack::DISABLED),
            saved_mask: Mutex::new(None),
            stash: Mutex::new(None),
            restart_nr: AtomicU64::new(0),
            restart_a0: AtomicU64::new(0),
            exact: AtomicBool::new(false),
            no_restart: AtomicBool::new(false),
            waker: Mutex::new(None),
        }
    }

    pub fn mask(&self) -> u64 {
        self.mask.load(Relaxed)
    }

    fn eligible(&self, sig: i32) -> bool {
        self.mask.load(SeqCst) & bit(sig) == 0 || self.waitset.load(SeqCst) & bit(sig) != 0
    }
}

fn thread_of(ctx: &GuestContext) -> Option<&'static Thread> {
    if ctx.thread.is_null() {
        thread::current()
    } else {
        // SAFETY: a live context points at its live thread.
        Some(unsafe { &*ctx.thread })
    }
}

// ---- sending --------------------------------------------------------------

/// Set `th`'s attention flag and interrupt whatever it is doing. The table
/// lock must be held (the host thread cannot finish exiting meanwhile).
fn wake_locked(th: &Thread, interrupt_host: bool) {
    if !th.accepts_signals() {
        return;
    }
    th.sig.attn.store(1, SeqCst);
    th.park.unpark();
    wake_io(th);
    if interrupt_host && !thread::is_current(th) {
        th.raise_host_locked(CARRIER);
    }
}

/// Interrupt the registered I/O wait without queuing a guest signal.
pub(super) fn wake_io(th: &Thread) {
    if let Some(w) = lock(&th.sig.waker).as_ref() {
        // SAFETY: registered by `interruptible`, which clears it (under this
        // lock) before the closure ends.
        unsafe { (*w.0)() };
    }
}

fn poke_locked(th: &Thread) {
    wake_locked(th, true);
}

fn poke_signal_locked(th: &Thread, sig: i32) {
    // sigwaitinfo(2) accepts a waited signal without a handler. Its parker
    // is enough to wake it; a carrier can arrive after the wait returned.
    let interrupt_host = (th.sig.mask() | th.sig.waitset.load(SeqCst)) & bit(sig) == 0;
    wake_locked(th, interrupt_host);
}

/// Interrupt this process's thread `tid` for a ptrace stop (`ptrace`).
pub fn poke(tid: i32) {
    thread::with_table(|t| {
        if let Some(th) = t.get(&tid) {
            poke_locked(th)
        }
    });
}

fn host_self(sig: i32) -> i64 {
    // SAFETY: stopping or killing our own process.
    unsafe { libc::kill(libc::getpid(), to_host(sig)) };
    0
}

fn send_thread(th: &Thread, info: Siginfo) -> i64 {
    if !th.accepts_signals() {
        return 0;
    }
    let sig = info.signo;
    if sig == SIGKILL || sig == SIGSTOP {
        return host_self(sig);
    }
    if let Err(e) = lock(&th.sig.pending).push(info) {
        return e;
    }
    wake_readers();
    // A thread that already left the table takes nothing.
    let present = thread::with_table(|t| {
        let present = t.contains_key(&th.tid);
        if present && th.sig.eligible(sig) {
            poke_signal_locked(th, sig)
        }
        present
    });
    if present && kills_group(th, sig, th.tid) {
        kill_group(sig);
    }
    0
}

fn send_process(info: Siginfo) -> i64 {
    if thread::group_exiting() {
        return 0;
    }
    let sig = info.signo;
    if sig == SIGKILL || sig == SIGSTOP {
        return host_self(sig);
    }
    // The queue's lock is released before signalfd readiness reads it.
    let queued = process().push(info);
    match queued {
        Err(e) => e,
        Ok(false) => 0,
        Ok(true) => {
            wake_readers();
            route(sig);
            0
        }
    }
}

/// Queue a POSIX timer's signal for the process, or for this process's
/// thread `tid`. False when it was not queued (a standard signal already
/// pending, a full queue, the thread gone, or dropped by a private
/// namespace's init as a signal it sends itself with `kill`): the timer
/// counts an overrun instead of waiting for it.
pub fn send_timer(info: Siginfo, tid: Option<i32>) -> bool {
    if thread::group_exiting() {
        return false;
    }
    let sig = info.signo;
    if unkillable_ignores(tid.unwrap_or_else(thread::main_tid), sig) {
        return false;
    }
    let Some(tid) = tid else {
        let queued = process().push(info) == Ok(true);
        if queued {
            wake_readers();
            route(sig);
        }
        return queued;
    };
    let Some(th) = thread::find(tid) else {
        return false;
    };
    if !th.accepts_signals() {
        return false;
    }
    if lock(&th.sig.pending).push(info) != Ok(true) {
        return false;
    }
    wake_readers();
    let present = thread::with_table(|t| {
        let present = t.contains_key(&th.tid);
        if present && th.sig.eligible(sig) {
            poke_signal_locked(&th, sig)
        }
        present
    });
    if present && kills_group(&th, sig, th.tid) {
        kill_group(sig);
    }
    true
}

/// Whom an O_ASYNC file signals, numbered as `pidns::syscall_pid` does.
#[derive(Clone, Copy)]
pub enum IoOwner {
    Thread(i32),
    Process(i32),
    Group(i32),
}

const SIGIO: i32 = 29;
const SI_KERNEL: i32 = 0x80;
pub const POLL_IN: i32 = 1;
pub const POLL_OUT: i32 = 2;
pub const POLL_HUP: i32 = 6;

/// `band_table[reason - POLL_IN]`: the poll bits of a POLL_* reason.
fn io_band(reason: i32) -> u64 {
    match reason {
        // EPOLLIN | EPOLLRDNORM.
        POLL_IN => 0x41,
        // EPOLLOUT | EPOLLWRNORM | EPOLLWRBAND.
        POLL_OUT => 0x304,
        // EPOLLHUP | EPOLLERR.
        _ => 0x18,
    }
}

/// `send_sigio`: tell `owner` of file `fd` about `reason` (POLL_IN,
/// POLL_OUT or POLL_HUP), with `signum` (F_SETSIG) and a siginfo carrying
/// the reason, its band and `fd`, or with a plain SIGIO when `signum` is 0
/// or could not be queued, to each target that `sigio_perm` lets the
/// owner's setter (real and effective uids `setter`) signal. Linux reports
/// no failure to anyone: an owner that is gone or may not be signalled
/// takes nothing.
pub fn send_io(owner: IoOwner, signum: i32, fd: i32, reason: i32, setter: (u32, u32)) {
    let targets = match owner {
        IoOwner::Thread(tid) if thread::find(tid).is_some() => vec![(my_pid() as i32, tid)],
        IoOwner::Thread(tid) => vec![(thread::owner(tid), tid)],
        IoOwner::Process(pid) => vec![(pid, 0)],
        IoOwner::Group(pgrp) => super::pidns::group(pgrp)
            .unwrap_or_else(|| {
                // SAFETY: trivial.
                (unsafe { libc::getpgrp() } == pgrp)
                    .then(|| my_pid() as i32)
                    .into_iter()
                    .collect()
            })
            .into_iter()
            .map(|pid| (pid, 0))
            .collect(),
    };
    for (pid, tid) in targets {
        if !super::cred::may_signal_io(pid, setter.0, setter.1) {
            continue;
        }
        if signum != 0 {
            let mut info = Siginfo::new(signum, reason);
            info.fields[0] = io_band(reason);
            info.fields[1] = fd as u32 as u64;
            if send_io_to(pid, tid, info) == 0 {
                continue;
            }
        }
        send_io_to(pid, tid, Siginfo::new(SIGIO, SI_KERNEL));
    }
}

fn send_io_to(pid: i32, tid: i32, info: Siginfo) -> i64 {
    if pid != my_pid() as i32 {
        return peer(pid, tid, info);
    }
    if unkillable_ignores(if tid == 0 { thread::main_tid() } else { tid }, info.signo) {
        return 0;
    }
    if tid == 0 {
        return send_process(info);
    }
    match thread::find(tid) {
        Some(th) => send_thread(&th, info),
        None => -(ESRCH as i64),
    }
}

/// Take process-directed `sig` off its queue.
#[cfg(test)]
pub(super) fn take_process(sig: i32) -> Option<Siginfo> {
    process().take(sig)
}

/// Poke a thread that can take process-directed `sig`: the main thread
/// first, as Linux's `complete_signal`.
fn route(sig: i32) {
    let target = thread::with_table(|t| {
        let main = thread::main_tid();
        let target = t
            .get(&main)
            .filter(|th| th.accepts_signals() && th.sig.eligible(sig))
            .or_else(|| {
                t.values()
                    .find(|th| th.accepts_signals() && th.sig.eligible(sig))
            });
        if let Some(th) = target {
            poke_signal_locked(th, sig);
        }
        target.cloned()
    });
    if target.is_some_and(|th| kills_group(&th, sig, thread::main_tid())) {
        kill_group(sig);
    }
}

/// Called by an exiting thread, out of the table: pending process signals
/// it was poked for go to another thread, and its own pending ones are
/// gone with it (`flush_sigqueue`), for signalfd readiness too.
pub fn reroute_process_pending() {
    super::signalfd::refresh();
    let set = process().set;
    for sig in 1..=NSIG {
        if set & bit(sig) != 0 {
            route(sig);
        }
    }
}

// ---- signals from outside the process -----------------------------------------

struct External {
    /// The sender's host pid.
    from: AtomicU64,
    /// si_code | status << 32
    code: AtomicU64,
}

static EXTERNAL: AtomicU64 = AtomicU64::new(0);
/// Unparked by the host handler that records an external signal: the
/// handler can take no locks, so [`route_external`] routes it.
static EXTERNAL_ROUTER: park::Parker = park::Parker::new();
static EXTERNAL_INFO: [External; 32] = [const {
    External {
        from: AtomicU64::new(0),
        code: AtomicU64::new(0),
    }
}; 32];

/// The guest's `si_uid` of a signal host process `pid` sent: its real uid
/// in the process table (a child's is there until it is reaped), else
/// root's, as for a process outside the namespace.
pub(super) fn sender_uid(pid: i32) -> u32 {
    super::cred::real_uid_of(pid).unwrap_or(0)
}

/// Record a host signal from outside; async-signal-safe (no locks).
fn record_external(sig: i32, si: &libc::siginfo_t) {
    let code = match si.si_code {
        0x10002 => -1,               // SI_QUEUE
        0x10003 => -2,               // SI_TIMER
        c @ 1..=6 if sig == 17 => c, // CLD_*
        // An O_ASYNC file's (`pgsigio`), which Darwin sends as a kill from
        // the process that made it ready: a guest's kill of SIGIO goes
        // through Darwin only where no agent can carry it
        // ([`signal_process`]), so a host SIGIO is taken for the kernel's,
        // with no sender (`send_sigio`'s SI_KERNEL).
        _ if sig == SIGIO => SI_KERNEL,
        _ => sigframe::SI_USER,
    };
    let e = &EXTERNAL_INFO[sig as usize - 1];
    let from = if code == SI_KERNEL { 0 } else { si.si_pid };
    e.from.store(from as u32 as u64, Relaxed);
    e.code.store(
        code as u32 as u64 | (si.si_status as u32 as u64) << 32,
        Relaxed,
    );
    EXTERNAL.fetch_or(bit(sig), SeqCst);
}

/// Whether this process, a private namespace's init, ignores signal `sig`
/// for thread `tid` (the leader for the process) from inside the
/// namespace: `sig_task_ignored` with SIGNAL_UNKILLABLE, a signal it has no
/// handler for, unless that thread blocks it or waits for it
/// (`sig_ignored`: a blocked signal's handler may change).
fn unkillable_ignores(tid: i32, sig: i32) -> bool {
    super::pidns::is_private_init(libc_getpid())
        && action(sig).handler == SIG_DFL
        && !thread::find(tid).is_some_and(|th| {
            (th.sig.mask.load(SeqCst) | th.sig.waitset.load(SeqCst)) & bit(sig) != 0
        })
}

/// [`unkillable_ignores`] for a signal from host process `pid`.
fn unkillable_drops(pid: i32, sig: i32) -> bool {
    pid != libc_getpid()
        && super::pidns::contains(pid)
        && unkillable_ignores(thread::main_tid(), sig)
}

/// The host thread that routes external signals, as a sender in the
/// process would: [`route`] reaches a thread blocked where only its waker
/// interrupts it (a binder read). It also ends the process of a fatal
/// signal ([`kill_group`]).
fn route_external() {
    loop {
        EXTERNAL_ROUTER.park(0, None);
        if STOP_ROUTER.load(SeqCst) {
            return;
        }
        if AGENT_REQUEST.swap(false, SeqCst) {
            super::ptrace::answer_request();
        }
        drain_external();
        let fatal = GROUP_FATAL.load(SeqCst);
        if fatal != 0 {
            die(fatal);
        }
    }
}

fn drain_external() {
    let bits = EXTERNAL.swap(0, SeqCst);
    for sig in 1..32 {
        if bits & bit(sig) != 0 {
            let e = &EXTERNAL_INFO[sig as usize - 1];
            let (from, code) = (e.from.load(Relaxed), e.code.load(Relaxed));
            let pid = from as u32 as i32;
            if unkillable_drops(pid, sig) {
                continue;
            }
            let (code, status) = (code as u32 as i32, (code >> 32) as i32);
            let (from, uid, code, status) = if sig == 17 && (1..=6).contains(&code) {
                super::wait::sigchld_info(pid, code, status)
            } else {
                (
                    super::pidns::guest_pid(super::pidns::vnr(pid)).unwrap_or(0),
                    sender_uid(pid),
                    code,
                    status,
                )
            };
            let mut info = Siginfo::from_sender(sig, code, from, uid);
            info.fields[1] = status as u32 as u64; // _sigchld.status
            send_process(info);
        }
    }
}

// ---- taking and delivering --------------------------------------------------

/// Take the next signal whose handler is to run on `th`, applying ignore
/// and default actions to the ones before it. Clears the attention flag
/// first, so a sender racing with the scan sets it again.
fn take(th: &Thread) -> Option<Taken> {
    th.sig.attn.store(0, SeqCst);
    if !th.accepts_signals() {
        if thread::exiting_peer() {
            th.sig.attn.store(1, SeqCst);
        }
        return None;
    }
    drain_external();
    let own = th.sig.own.swap(0, SeqCst);
    for sig in 1..32 {
        if own & bit(sig) != 0 {
            let _ = lock(&th.sig.pending).push(sender(sig, sigframe::SI_USER));
        }
    }
    if own != 0 {
        wake_readers();
    }
    loop {
        let (info, more) = {
            let mut tp = lock(&th.sig.pending);
            let mut pp = process();
            let allow = !(th.sig.mask.load(SeqCst) | th.sig.waitset.load(SeqCst));
            let (t, p) = (tp.set & allow, pp.set & allow);
            if t | p == 0 {
                return None;
            }
            let sig = lowest(if t & SYNCHRONOUS != 0 {
                t & SYNCHRONOUS
            } else {
                t | p
            });
            let info = if t & bit(sig) != 0 {
                tp.take(sig)
            } else {
                pp.take(sig)
            };
            (info?, (tp.set | pp.set) & allow != 0)
        };
        super::signalfd::refresh();
        let sig = info.signo;
        let act = action(sig);
        if act.handler == SIG_IGN {
            continue;
        }
        if act.handler == SIG_DFL {
            match default_action(sig) {
                Default::Ignore => continue,
                Default::Stop => {
                    host_self(SIGSTOP);
                    continue;
                }
                Default::Die => die(sig),
            }
        }
        if more {
            th.sig.attn.store(1, SeqCst);
        }
        return Some(Taken { info, act });
    }
}

/// For the layer's own blocking calls: whether a guest handler is to run,
/// so the call must return EINTR. Signals without a handler are consumed
/// here and do not interrupt, as on Linux.
/// Linux fatal_signal_pending tests SIGKILL without consuming other signals.
/// Native SIGKILL terminates immediately; queued kernel state uses this mask.
pub fn fatal_pending(th: &Thread) -> bool {
    let mask = bit(SIGKILL);
    th.sig.own.load(SeqCst) & mask != 0
        || lock(&th.sig.pending).set & mask != 0
        || process().set & mask != 0
}

pub(super) fn tty_signal_ignored(sig: i32) -> Result<bool, crate::errno::Errno> {
    let th = thread::current().ok_or(crate::errno::ESRCH)?;
    Ok(th.sig.mask() & bit(sig) != 0 || ignored(sig, &action(sig)))
}
pub(super) fn tty_signal_group(
    members: &[aim_storage::process_namespace::ProcessIdentity],
    pgrp: i32,
    sid: i32,
    sig: i32,
) -> Result<(), crate::errno::Errno> {
    let info = Siginfo::new(sig, 128); // Linux SI_KERNEL.
    let mut sent = false;
    for member in members {
        if !member.is_live()
            || unsafe { libc::getpgid(member.host_pid) } != pgrp
            || unsafe { libc::getsid(member.host_pid) } != sid
        {
            continue;
        }
        let result = if member.host_pid == libc_getpid() {
            send_process(info)
        } else {
            super::ptrace::remote_signal(member.host_pid, 0, &info)
        };
        if result < 0 {
            return Err((-result) as crate::errno::Errno);
        }
        sent = true;
    }
    if sent {
        Ok(())
    } else {
        Err(crate::errno::ESRCH)
    }
}

pub fn interrupted(th: &Thread) -> bool {
    // A stashed signal keeps the flag set until it is delivered.
    if th.sig.attn.load(SeqCst) == 0 {
        return false;
    }
    // The call returns for the stop, and restarts after it.
    if super::ptrace::trap_pending(th.tid) {
        return true;
    }
    let mut stash = lock(&th.sig.stash);
    if stash.is_some() {
        return true;
    }
    match take(th) {
        Some(t) => {
            *stash = Some(t);
            th.sig.attn.store(1, SeqCst);
            true
        }
        None => false,
    }
}

/// For the layer's blocking calls that cannot wait on the thread's parker
/// (binder's read, parked in the daemon): run `f`, and while it runs, any
/// thread that queues a signal for this one calls `wake`, which must make
/// `f` return soon (with EINTR). None, without running `f`, when a guest
/// handler is already due: the syscall then returns EINTR. The exit path
/// restarts an interrupted call when no handler runs, or after an
/// SA_RESTART one.
pub fn interruptible<R>(wake: &(dyn Fn() + Sync), f: impl FnOnce() -> R) -> Option<R> {
    let Some(th) = thread::current() else {
        return Some(f());
    };
    // SAFETY: only the lifetime is erased; the registration is removed
    // below, before `wake` can go away.
    let w: *const (dyn Fn() + Sync) = unsafe { std::mem::transmute(wake) };
    *lock(&th.sig.waker) = Some(Waker(w));
    let r = if interrupted(th) { None } else { Some(f()) };
    *lock(&th.sig.waker) = None;
    r
}

/// Build the frame for `t` and apply Linux's mask and SA_RESETHAND rules.
fn frame(
    th: &Thread,
    mut cpu: Cpu,
    t: &Taken,
    uc_mask: u64,
    esr: u64,
    fault: u64,
) -> Option<Entry> {
    if !th.accepts_signals() {
        return None;
    }
    let sig = t.info.signo;
    // Match ptrace: guest x18 is the virtual shadow stack cursor.
    cpu.x[18] = context::guest_scs();
    let d = sigframe::Delivery {
        info: &t.info,
        act: &t.act,
        uc_mask,
        esr,
        fault_address: fault,
        default_restorer: crate::vdso::rt_sigreturn(),
    };
    // SAFETY: the guest stack (or alternate stack) the frame goes on is the
    // guest's own; a bad one faults like Linux's forced SIGSEGV.
    let e = unsafe { sigframe::setup(&cpu, &d, &mut lock(&th.sig.alt)) }
        .unwrap_or_else(|_| die(sigframe::SIGSEGV));
    let mut add = t.act.mask;
    if t.act.flags & SA_NODEFER == 0 {
        add |= bit(sig);
    }
    th.sig.mask.fetch_or(add & !UNBLOCKABLE, SeqCst);
    if t.act.flags & SA_RESETHAND != 0 {
        ACTIONS.lock().unwrap_or_else(|e| e.into_inner())[sig as usize - 1].handler = SIG_DFL;
    }
    Some(e)
}

/// Syscalls Linux never restarts after a handler, even with SA_RESTART.
fn restartable(nr: u64, timed: bool) -> bool {
    !(matches!(nr, 22 | 72 | 73 | 101 | 115 | 133 | 137 | 441) || nr == 98 && timed)
}

/// `restart_nr` flags: a futex wait with a timeout (never restarted), and
/// FUTEX_LOCK_PI(2), which Linux always restarts (-ERESTARTNOINTR).
const RESTART_TIMED: u64 = 1 << 63;
const RESTART_ALWAYS: u64 = 1 << 62;
/// A call whose EINTR is plain: never restarted ([`not_restarted`]).
const RESTART_NEVER: u64 = 1 << 61;

/// Whether a guest signal is due on the calling thread: what ends a wait
/// with EINTR on Linux (`signal_pending`), where a host signal alone
/// interrupts the host call.
pub(super) fn due() -> bool {
    thread::current().is_some_and(interrupted)
}

/// The current syscall's EINTR is Linux's plain -EINTR, not -ERESTARTSYS:
/// a handler that runs for it does not restart it, SA_RESTART or not.
pub(super) fn not_restarted() {
    if let Some(th) = thread::current() {
        th.sig.no_restart.store(true, Relaxed);
    }
}

/// Called after every syscall the dispatcher ran (`a` are its arguments).
/// Returns true when the syscall was interrupted by a host signal but no
/// guest handler is to run: it is then restarted in place.
pub fn after_syscall(ctx: &GuestContext, nr: u64, a: &[u64; 6], r: i64) -> bool {
    let Some(th) = thread_of(ctx) else {
        return false;
    };
    // rt_sigreturn returns the restored x0; a host call's result is not a
    // Linux errno. Neither is ever restarted.
    if nr == 139 || nr == aim_hostcall::SYSCALL_NR {
        th.sig.restart_nr.store(0, Relaxed);
        return false;
    }
    let mut flags = 0;
    if nr == 98 {
        match a[1] & 0x7f {
            0 | 9 if a[3] != 0 => flags = RESTART_TIMED,
            6 | 13 => flags = RESTART_ALWAYS,
            _ => {}
        }
    }
    if th.sig.no_restart.swap(false, Relaxed) {
        flags = RESTART_NEVER;
    }
    th.sig.restart_nr.store((nr + 1) | flags, Relaxed);
    th.sig.restart_a0.store(a[0], Relaxed);
    if r != -(EINTR as i64) {
        return false;
    }
    // A ptrace stop that interrupted the call sees it about to restart,
    // as Linux's `do_signal` shows a debugger.
    if super::ptrace::trap_pending(th.tid) {
        let mut cpu = Cpu::from_ctx(ctx);
        cpu.pc -= 4;
        cpu.x[0] = a[0];
        super::ptrace::trap_stop(th.tid, &cpu);
    }
    let mut stash = lock(&th.sig.stash);
    if stash.is_some() {
        return false;
    }
    match take(th) {
        None => true,
        Some(t) => {
            *stash = Some(t);
            th.sig.attn.store(1, SeqCst);
            false
        }
    }
}

/// Trampoline: a lean-path syscall returned with the attention flag set.
/// Its result is in x0 and its first argument in `orig_x0`.
#[unsafe(no_mangle)]
extern "C" fn linux_abi_lean_signal(ctx: *mut GuestContext) {
    // SAFETY: the trampoline passes this thread's live context.
    let ctx = unsafe { &mut *ctx };
    let nr = ctx.x[8];
    let a = [
        ctx.orig_x0,
        ctx.x[1],
        ctx.x[2],
        ctx.x[3],
        ctx.x[4],
        ctx.x[5],
    ];
    if after_syscall(ctx, nr, &a, ctx.x[0] as i64) {
        ctx.x[0] = ctx.orig_x0;
        super::dispatch(ctx);
    }
}

/// Trampoline, at syscall exit while the attention flag is set: deliver
/// one signal into the context (the trampoline calls again while the flag
/// stays set), or resume exactly after `rt_sigreturn`.
#[unsafe(no_mangle)]
extern "C" fn linux_abi_deliver(ctx: *mut GuestContext) {
    let run = || {
        // SAFETY: the trampoline passes this thread's live context.
        let ctx = unsafe { &mut *ctx };
        let Some(th) = thread_of(ctx) else {
            return;
        };
        if !th.accepts_signals() {
            if thread::exiting_peer() {
                thread::await_group_exit();
            }
            th.sig.attn.store(0, SeqCst);
            return;
        }
        th.fork_wait.checkpoint(th);
        super::ptrace::trap_stop(th.tid, &Cpu::from_ctx(ctx));
        let taken = lock(&th.sig.stash).take().or_else(|| take(th));
        if thread::exiting_peer() {
            thread::await_group_exit();
        }
        let restart = th.sig.restart_nr.swap(0, Relaxed);
        let Some(t) = taken else {
            if let Some(m) = lock(&th.sig.saved_mask).take() {
                th.sig.mask.store(m, SeqCst);
            }
            if th.sig.exact.swap(false, SeqCst) {
                context::resume_trap();
            }
            return;
        };
        let mut cpu = Cpu::from_ctx(ctx);
        let nr = (restart & !(RESTART_TIMED | RESTART_ALWAYS | RESTART_NEVER)).wrapping_sub(1);
        if restart != 0
            && restart & RESTART_NEVER == 0
            && ctx.x[0] as i64 == -(EINTR as i64)
            && (restart & RESTART_ALWAYS != 0
                || t.act.flags & SA_RESTART != 0 && restartable(nr, restart & RESTART_TIMED != 0))
        {
            cpu.pc -= 4;
            cpu.x[0] = th.sig.restart_a0.load(Relaxed);
        }
        th.sig.exact.store(false, SeqCst);
        let uc_mask = lock(&th.sig.saved_mask)
            .take()
            .unwrap_or_else(|| th.sig.mask());
        if let Some(entry) = frame(th, cpu, &t, uc_mask, 0, 0) {
            entry.to_ctx(ctx);
        }
    };
    if std::panic::catch_unwind(std::panic::AssertUnwindSafe(run)).is_err() {
        crate::diag!("[linux-abi] panic in signal delivery; aborting");
        std::process::abort();
    }
}

/// Deliver everything deliverable on a thread interrupted in guest code.
fn deliver_to_mc(th: &Thread, m: &mut DarwinMcontext) {
    super::ptrace::trap_stop(th.tid, &Cpu::from_mc(m));
    while let Some(t) = take(th) {
        let cpu = Cpu::from_mc(m);
        let Some(entry) = frame(th, cpu, &t, th.sig.mask(), 0, 0) else {
            break;
        };
        entry.to_mc(m);
    }
}

/// A poke (or a forwarded host signal) arrived at pc `m.pc`.
///
/// # Safety
/// `ctx` is this thread's live context and `m` its interrupted state.
unsafe fn act_now(ctx: *mut GuestContext, m: &mut DarwinMcontext) {
    let exiting = thread::exiting_peer();
    if !exiting && !unsafe { thread_of(&*ctx) }.is_some_and(Thread::accepts_signals) {
        return;
    }
    let pc = m.pc;
    match context::region(pc) {
        // Re-run the lean exit check, which will see the flag.
        context::Region::LeanTail => m.pc = context::lean_check(),
        // Re-run the full exit check from the host stack.
        context::Region::FullTail => {
            m.pc = context::full_recheck();
            m.x[19] = ctx as u64;
            // SAFETY: caller contract.
            m.sp = unsafe { (*ctx).host_sp };
        }
        // An exit check comes later.
        context::Region::Trampoline => {}
        // SAFETY: caller contract.
        context::Region::Other if unsafe { (*ctx).in_host } != 0 => {}
        context::Region::Other => {
            // Never strand a host lock. Only stop interrupted guest code
            // here. A host syscall stops at its trampoline exit instead.
            if exiting {
                if super::arena::contains(pc, 4) {
                    thread::await_group_exit();
                }
                return;
            }
            // SAFETY: caller contract.
            if let Some(th) = thread_of(unsafe { &*ctx }) {
                // A guest loop may never cross the syscall trampoline.
                // No host activation or runtime lock is live at this PC.
                if super::arena::contains(pc, 4) {
                    th.fork_wait.checkpoint(th);
                }
                deliver_to_mc(th, m);
            }
        }
    }
}

struct VerityFaultSlot {
    busy: AtomicBool,
    intent: std::cell::UnsafeCell<Option<super::verity_pager::FaultIntent>>,
    esr: std::cell::Cell<u64>,
}
thread_local! {
    static VERITY_FAULT: VerityFaultSlot = const { VerityFaultSlot {
        busy: AtomicBool::new(false), intent: std::cell::UnsafeCell::new(None),
        esr: std::cell::Cell::new(0),
    } };
}
/// Every main, clone, and spawned fork thread binds before running guest code.
pub(crate) fn initialize_verity_fault_slot() {
    VERITY_FAULT.with(|_| {});
    super::user_memory::initialize_fault_slot();
}

fn defer_verity_fault(ctx: *mut GuestContext, si_addr: u64, m: &mut DarwinMcontext) -> bool {
    let Some(ctx) = (unsafe { ctx.as_mut() }) else {
        return false;
    };
    if ctx.in_host != 0 || context::region(m.pc) != context::Region::Other {
        return false;
    }
    let ec = m.esr >> 26;
    let address = if matches!(ec, 0x20 | 0x21 | 0x24 | 0x25) {
        m.far
    } else {
        si_addr
    };
    let access = if matches!(ec, 0x20 | 0x21) || address == m.pc {
        super::verity_pager::Access::Execute
    } else if matches!(ec, 0x24 | 0x25) && m.esr & (1 << 6) != 0 {
        super::verity_pager::Access::Write
    } else {
        super::verity_pager::Access::Read
    };
    let Some(intent) = super::verity_pager::fault_intent(address, access) else {
        return false;
    };
    let accepted = VERITY_FAULT.with(|slot| {
        if slot.busy.swap(true, SeqCst) {
            return false;
        }
        unsafe {
            *slot.intent.get() = Some(intent);
        }
        slot.esr.set(m.esr as u64);
        true
    });
    if !accepted {
        return false;
    }
    Cpu::from_mc(m).to_ctx(ctx);
    ctx.in_host = 1;
    m.pc = finish_verity_fault as usize as u64;
    m.sp = ctx.host_sp;
    m.fp = 0;
    m.lr = 0;
    true
}

extern "C" fn finish_verity_fault() -> ! {
    let (intent, esr) = VERITY_FAULT.with(|slot| {
        (
            unsafe { (*slot.intent.get()).take().expect("retained verity fault") },
            slot.esr.get(),
        )
    });
    let address = intent.address();
    let result = match intent.jit_request() {
        Ok(Some(request)) => {
            drop(intent);
            super::verity_pager::resolve_jit(request)
        }
        Ok(None) => {
            let result = super::verity_pager::resolve(&intent);
            drop(intent);
            result
        }
        Err(_) => {
            drop(intent);
            super::verity_pager::FaultResult::Bus { address }
        }
    };
    VERITY_FAULT.with(|slot| slot.busy.store(false, SeqCst));
    let ctx = unsafe { &mut *context::current_ctx() };
    let info = match result {
        super::verity_pager::FaultResult::Verified | super::verity_pager::FaultResult::Retry => {
            context::resume_trap()
        }
        super::verity_pager::FaultResult::Bus { address } => {
            Siginfo::fault(sigframe::SIGBUS, 2, address)
        }
        super::verity_pager::FaultResult::Permission => {
            Siginfo::fault(sigframe::SIGSEGV, 2, address)
        }
        super::verity_pager::FaultResult::Unowned => Siginfo::fault(sigframe::SIGSEGV, 1, address),
    };
    let Some(th) = thread_of(ctx) else {
        die(info.signo);
    };
    let act = action(info.signo);
    let mask = th.sig.mask();
    if act.handler == SIG_DFL || act.handler == SIG_IGN || mask & bit(info.signo) != 0 {
        die(info.signo);
    }
    let cpu = Cpu::from_ctx(ctx);
    let Some(entry) = frame(th, cpu, &Taken { info, act }, mask, esr, address) else {
        die(info.signo);
    };
    entry.to_ctx(ctx);
    context::resume_trap()
}

// ---- host signal handler --------------------------------------------------------

struct HostErrno(i32);
impl HostErrno {
    fn save() -> Self {
        Self(unsafe { *libc::__error() })
    }
}
impl Drop for HostErrno {
    fn drop(&mut self) {
        unsafe {
            *libc::__error() = self.0;
        }
    }
}

/// The host handler for every signal the layer takes. `patch` handles its
/// `brk` sites first. A fault nothing takes is reported by `diag`, then
/// kills the process with the signal, as Linux's default action.
extern "C" fn host_handler(sig: i32, info: *mut libc::siginfo_t, uc: *mut libc::c_void) {
    // A signal can arrive between a host syscall and its errno read.
    let _errno = HostErrno::save();
    if sig == libc::SIGINFO {
        AGENT_REQUEST.store(true, SeqCst);
        EXTERNAL_ROUTER.unpark();
        return;
    }
    // SAFETY: SA_SIGINFO handler arguments from the kernel.
    unsafe {
        if sig == libc::SIGTRAP && crate::patch::handle_brk(uc as *mut libc::ucontext_t) {
            return;
        }
        if let Some(fatal) = host_signal(sig, &*info, uc) {
            crate::diag::report(sig, info, uc);
            die(fatal);
        }
    }
}

/// Returns the Linux signal to die of for a fault nothing takes.
///
/// # Safety
/// Handler arguments from the kernel.
unsafe fn host_signal(hsig: i32, si: &libc::siginfo_t, uc: *mut libc::c_void) -> Option<i32> {
    // SAFETY: caller contract.
    let m = unsafe { sigframe::mcontext(uc) };
    let ctx = context::current_ctx();
    if hsig == CARRIER {
        if !ctx.is_null() {
            // SAFETY: this thread's context and interrupted state.
            unsafe { act_now(ctx, m) };
        }
        return None;
    }
    let fault = matches!(
        hsig,
        libc::SIGSEGV | libc::SIGBUS | libc::SIGILL | libc::SIGTRAP | libc::SIGFPE
    ) && si.si_code > 0
        && si.si_code < 0x10000;
    if fault {
        // A resident MAP_JIT page may fault only to switch its per-thread
        // write/execute view; PROT_NONE demand reservations are not JIT pages.
        if matches!(hsig, libc::SIGSEGV | libc::SIGBUS) && super::jit::fault(ctx, m) {
            return None;
        }
        // A copy can also fault while this handler builds a guest frame;
        // its pager continuation must preserve the interrupted host stack.
        if matches!(hsig, libc::SIGSEGV | libc::SIGBUS)
            && super::user_memory::recover_fault(m, si.si_addr as u64)
        {
            return None;
        }
        if matches!(hsig, libc::SIGSEGV | libc::SIGBUS)
            && defer_verity_fault(ctx, si.si_addr as u64, m)
        {
            return None;
        }
        let host_fault = Some(from_host(hsig));
        if ctx.is_null() {
            return host_fault;
        }
        // SAFETY: this thread's context.
        let ctx = unsafe { &mut *ctx };
        if hsig == libc::SIGILL && m.pc == context::resume_trap_pc() {
            resume_exact(ctx, m);
            return None;
        }
        if context::region(m.pc) != context::Region::Other || ctx.in_host != 0 {
            return host_fault;
        }
        return guest_fault(ctx, hsig, si.si_code, si.si_addr as u64, m);
    }
    let sig = from_host(hsig);
    if sig == 0 {
        return None;
    }
    if thread::group_exiting() {
        return None;
    }
    // SAFETY: this thread's context, if any.
    let th = unsafe { ctx.as_ref() }.and_then(thread_of);
    match th {
        // What a thread's own syscall raised (a write to a broken pipe, a
        // file too large) is directed at that thread, as on Linux.
        Some(th) if THREAD_DIRECTED & bit(sig) != 0 => {
            th.sig.own.fetch_or(bit(sig), SeqCst);
        }
        _ => {
            record_external(sig, si);
            EXTERNAL_ROUTER.unpark();
        }
    }
    // Interrupted in guest code, this thread takes it at once.
    if let Some(th) = th {
        th.sig.attn.store(1, SeqCst);
        // The thread may be about to park (after its last check).
        th.park.unpark();
        // SAFETY: this thread's context and interrupted state.
        unsafe { act_now(ctx, m) };
    }
    None
}

/// A synchronous fault in guest code. Some(signal) when the guest has no
/// handler that can run (Linux then kills the process with the signal).
fn guest_fault(
    ctx: &GuestContext,
    hsig: i32,
    code: i32,
    si_addr: u64,
    m: &mut DarwinMcontext,
) -> Option<i32> {
    let f = sigframe::translate_fault(hsig, code, si_addr, m);
    let sig = f.info.signo;
    // macOS maps nothing below 4 GiB, so an access there beyond the null
    // pages (which implicit null checks use) is a stray pointer, such as a
    // heap reference that was not decoded: name the code that made it.
    // So is an access to the first page of ART's heap window
    // (`window::BASE`), which the guest sees as its null page: a null heap
    // reference decoded as if it were not.
    let window_null =
        sig == sigframe::SIGSEGV && (window::BASE..window::BASE + 0x1000).contains(&m.far);
    if (0x10000..1 << 32).contains(&f.fault_address) || window_null {
        crate::diag!(
            "[linux-abi] signal {sig}: access to {:#x} at pc {:#x} ({}), lr {:#x} ({})",
            if window_null { m.far } else { f.fault_address },
            m.pc,
            crate::diag::describe(m.pc),
            m.lr,
            crate::diag::describe(m.lr)
        );
    }
    let th = thread_of(ctx)?;
    if th.retiring() {
        return Some(sig);
    }
    let act = if thread::group_exiting() {
        // Teardown must not wait for an interrupted disposition writer.
        let Ok(actions) = ACTIONS.try_lock() else {
            return Some(sig);
        };
        actions[sig as usize - 1]
    } else {
        action(sig)
    };
    let mask = th.sig.mask();
    if act.handler == SIG_DFL || act.handler == SIG_IGN || mask & bit(sig) != 0 {
        return Some(sig);
    }
    // A synchronous exception can beat the exit carrier to a running
    // guest. Stop at this boundary without entering its installed handler.
    if thread::group_exiting() {
        if thread::exiting_peer() && super::arena::contains(m.pc, 4) {
            crate::diag!(
                "[linux-abi] group exit interrupted guest fault pid={} tid={} sig={sig} pc={:#x} addr={:#x} handler={:#x}",
                libc_getpid(),
                th.tid,
                m.pc,
                f.fault_address,
                act.handler
            );
            thread::await_group_exit();
        }
        return Some(sig);
    }
    crate::diag::note_fault(crate::diag::Fault {
        sig,
        pc: m.pc,
        lr: m.lr,
        fp: m.fp,
        sp: m.sp,
        addr: f.fault_address,
        esr: f.esr as u32,
    });
    let cpu = Cpu::from_mc(m);
    let mut info = f.info;
    if matches!(sig, sigframe::SIGSEGV | sigframe::SIGBUS)
        && act.flags & sigframe::SA_EXPOSE_TAGBITS == 0
    {
        info.fields[0] = f.fault_address;
    }
    let t = Taken { info, act };
    let Some(entry) = frame(th, cpu, &t, mask, f.esr, f.fault_address) else {
        return Some(sig);
    };
    entry.to_mc(m);
    None
}

/// The `rt_sigreturn` trap: load the complete context into the host state.
fn resume_exact(ctx: &mut GuestContext, m: &mut DarwinMcontext) {
    Cpu::from_ctx(ctx).to_mc(m);
    ctx.in_host = 0;
    if let Some(th) = thread_of(ctx)
        && th.sig.attn.load(SeqCst) != 0
    {
        deliver_to_mc(th, m);
    }
}

fn host_action(hsig: i32, handler: libc::sighandler_t, flags: i32) {
    // SAFETY: installing a process-wide host disposition.
    unsafe {
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = handler;
        sa.sa_flags = flags;
        libc::sigfillset(&mut sa.sa_mask);
        // Building a guest signal frame uses fault-contained user copies too.
        // Let their synchronous faults reach the exception table recursively.
        libc::sigdelset(&mut sa.sa_mask, libc::SIGSEGV);
        libc::sigdelset(&mut sa.sa_mask, libc::SIGBUS);
        if matches!(hsig, libc::SIGSEGV | libc::SIGBUS) {
            sa.sa_flags |= libc::SA_NODEFER;
        }
        libc::sigaction(hsig, &sa, std::ptr::null_mut());
    }
}

fn forward(hsig: i32, extra: i32) {
    host_action(
        hsig,
        host_handler as usize,
        libc::SA_SIGINFO | libc::SA_ONSTACK | extra,
    );
}

// Dispatch sources do not survive fork. Route SIGINFO to the same
// listener from the signal router, outside the signal handler.
pub(crate) fn watch_agent() {
    forward(libc::SIGINFO, 0);
}

static AGENT_REQUEST: AtomicBool = AtomicBool::new(false);
static STOP_ROUTER: AtomicBool = AtomicBool::new(false);
static ROUTER: Mutex<Option<std::thread::JoinHandle<()>>> = Mutex::new(None);

fn start_router() {
    let handle = std::thread::Builder::new()
        .name("linux-abi-signals".into())
        .spawn(route_external)
        .expect("the external signal router thread");
    {
        *ROUTER.lock().unwrap() = Some(handle);
    }
}

pub(super) fn stop_router() {
    STOP_ROUTER.store(true, SeqCst);
    EXTERNAL_ROUTER.unpark();
    ROUTER.lock().unwrap().take().unwrap().join().unwrap();
}

pub(super) fn restart_router(child: bool) {
    if child {
        *process() = Pending::new();
        EXTERNAL.store(0, SeqCst);
        GROUP_FATAL.store(0, SeqCst);
        AGENT_REQUEST.store(false, SeqCst);
    }
    STOP_ROUTER.store(false, SeqCst);
    start_router();
    EXTERNAL_ROUTER.unpark();
}

/// Install the host handlers: faults, the carrier, and a forwarder for
/// every signal whose Linux default is not "ignore" (a forwarded signal the
/// guest blocks must stay pending instead of taking the host default), and
/// start the thread that routes forwarded ones.
/// Handlers run on each thread's host alternate stack and never restart
/// host syscalls, so a blocked thread notices the guest signal. Default-ignored
/// signals still need forwarding: a guest blocked SIGCHLD is synchronously
/// consumed by sigtimedwait/signalfd before its default disposition applies.
pub fn install_host_handlers() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        start_router();
        forward(CARRIER, 0);
        for sig in 1..32 {
            let h = to_host(sig);
            if h != 0 && sig != SIGKILL && sig != SIGSTOP {
                forward(h, 0);
            }
        }
    });
}

/// Mirror a guest disposition on the host where the kernel acts on it:
/// SIG_IGN (so SIGPIPE turns into EPIPE and SIGCHLD reaps), and the
/// SIGCHLD flags.
fn mirror_on_host(sig: i32, act: &KSigaction) {
    let h = to_host(sig);
    if h == 0 || SYNCHRONOUS & bit(sig) != 0 || sig == SIGKILL || sig == SIGSTOP {
        return;
    }
    if act.handler == SIG_IGN {
        host_action(h, libc::SIG_IGN, 0);
    } else {
        let mut extra = 0;
        if sig == 17 {
            if act.flags & SA_NOCLDSTOP != 0 {
                extra |= libc::SA_NOCLDSTOP;
            }
            if act.flags & SA_NOCLDWAIT != 0 {
                extra |= libc::SA_NOCLDWAIT;
            }
        }
        forward(h, extra);
    }
}

// ---- syscalls ---------------------------------------------------------------------

fn valid(sig: u64) -> bool {
    (1..=NSIG as u64).contains(&sig)
}

pub fn rt_sigaction(a: [u64; 6]) -> i64 {
    let (sig, act, oact, size) = (a[0], a[1], a[2], a[3]);
    if size != 8 || !valid(sig) {
        return -(EINVAL as i64);
    }
    let sig = sig as i32;
    if act != 0 && (sig == SIGKILL || sig == SIGSTOP) {
        return -(EINVAL as i64);
    }
    let requested = if act != 0 {
        let mut new = user_read!(act, KSigaction);
        new.mask &= !UNBLOCKABLE;
        Some(new)
    } else {
        None
    };
    let (old, new) = {
        let mut t = ACTIONS.lock().unwrap_or_else(|e| e.into_inner());
        let slot = &mut t[sig as usize - 1];
        let old = *slot;
        if let Some(new) = requested {
            *slot = new;
        }
        (old, *slot)
    };
    if act != 0 {
        mirror_on_host(sig, &new);
        // POSIX: ignoring a signal discards it where it is pending.
        if ignored(sig, &new) {
            process().flush(sig);
            let all: Vec<_> = thread::with_table(|t| t.values().cloned().collect());
            for th in all {
                lock(&th.sig.pending).flush(sig);
            }
            super::signalfd::refresh();
        }
    }
    if oact != 0 {
        user_write!(oact, KSigaction, old);
    }
    0
}

fn current() -> &'static Thread {
    thread::current().expect("signal syscall on a thread without a guest context")
}

pub fn rt_sigprocmask(a: [u64; 6]) -> i64 {
    let (how, set, oset, size) = (a[0], a[1], a[2], a[3]);
    if size != 8 {
        return -(EINVAL as i64);
    }
    let th = current();
    let old = th.sig.mask();
    if set != 0 {
        // SAFETY: guest sigset.
        let s = user_read!(set, u64);
        let new = match how {
            0 => old | s,
            1 => old & !s,
            2 => s,
            _ => return -(EINVAL as i64),
        } & !UNBLOCKABLE;
        th.sig.mask.store(new, SeqCst);
        if old & !new != 0 {
            // Something was unblocked: the exit check looks for it.
            th.sig.attn.store(1, SeqCst);
        }
    }
    if oset != 0 {
        // SAFETY: guest sigset.
        user_write!(oset, u64, old);
    }
    0
}

pub fn rt_sigpending(a: [u64; 6]) -> i64 {
    if a[1] != 8 {
        return -(EINVAL as i64);
    }
    let th = current();
    drain_external();
    let pending = (lock(&th.sig.pending).set | process().set) & th.sig.mask();
    // SAFETY: guest sigset.
    user_write!(a[0], u64, pending);
    0
}

// A handler entered from a temporarily masked wait runs with the wait
// mask, but sigreturn restores the mask from before the syscall.
pub(super) fn save_wait_mask(old: u64) {
    lock(&current().sig.saved_mask).get_or_insert(old);
}

pub fn rt_sigsuspend(a: [u64; 6]) -> i64 {
    if a[1] != 8 {
        return -(EINVAL as i64);
    }
    let th = current();
    // SAFETY: guest sigset.
    let new = user_read!(a[0], u64) & !UNBLOCKABLE;
    save_wait_mask(th.sig.mask());
    th.sig.mask.store(new, SeqCst);
    th.sig.attn.store(1, SeqCst);
    while !interrupted(th) {
        th.park_for_fork(None);
    }
    -(EINTR as i64)
}

/// Take a pending signal in `set`: the thread's queue first, then the
/// process's, as `dequeue_signal`.
fn dequeue(th: &Thread, set: u64) -> Option<Siginfo> {
    drain_external();
    let info = {
        let mut tp = lock(&th.sig.pending);
        let mut pp = process();
        let (t, p) = (tp.set & set, pp.set & set);
        if t != 0 {
            tp.take(lowest(t))
        } else if p != 0 {
            pp.take(lowest(p))
        } else {
            None
        }
    };
    if info.is_some() {
        super::signalfd::refresh();
    }
    info
}

/// The signals pending for the process (`shared_pending`).
pub(super) fn process_pending() -> u64 {
    process().set
}

/// The signals pending for `th`, its own and the process's, which a
/// signalfd poll in it reads (`signalfd_poll`).
pub(super) fn pending_for(th: Option<&Thread>) -> u64 {
    th.map_or(0, |th| lock(&th.sig.pending).set) | process().set
}

/// A signal was sent to the process or one of its threads, or a signalfd's
/// mask changed here: signalfd readiness is brought up to date, and threads
/// waiting in [`read_signal`] read their mask and look again
/// (`signalfd_notify`, `do_signalfd4`).
pub(super) fn wake_readers() {
    super::signalfd::notify();
    thread::with_table(|t| {
        for th in t.values().filter(|th| th.sig.reading.load(SeqCst)) {
            th.park.unpark();
        }
    });
}

/// A signalfd read: take a pending signal in `mask`, waiting for one
/// unless `nonblock`. The wait does not make the mask routable here, as
/// another process may change it meanwhile: any signal sent to the process
/// wakes it to read the mask again (`signalfd_dequeue`).
pub(super) fn read_signal(mask: impl Fn() -> u64, nonblock: bool) -> Result<Siginfo, i64> {
    let th = current();
    th.sig.reading.store(true, SeqCst);
    let result = loop {
        let set = mask();
        if let Some(info) = dequeue(th, set) {
            break Ok(info);
        }
        if nonblock {
            break Err(-(EAGAIN as i64));
        }
        if interrupted(th) {
            break Err(-(EINTR as i64));
        }
        th.park.park(th.tid, None);
    };
    th.sig.reading.store(false, SeqCst);
    result
}

pub fn rt_sigtimedwait(a: [u64; 6]) -> i64 {
    let (set, info, ts, size) = (a[0], a[1], a[2], a[3]);
    if size != 8 {
        return -(EINVAL as i64);
    }
    let deadline = if ts == 0 {
        None
    } else {
        match park::read_timespec(ts) {
            Ok(ns) => Some(park::after(ns)),
            Err(e) => return e,
        }
    };
    let th = current();
    // SAFETY: guest sigset.
    let set = user_read!(set, u64) & !UNBLOCKABLE;
    th.sig.waitset.store(set, SeqCst);
    let r = loop {
        if let Some(i) = dequeue(th, set) {
            if info != 0 {
                // SAFETY: guest siginfo buffer.
                if let Err(error) = unsafe { i.write(info) } {
                    break -(error as i64);
                }
            }
            break i.signo as i64;
        }
        if deadline.is_some_and(super::clock::Deadline::passed) {
            break -(EAGAIN as i64);
        }
        if interrupted(th) {
            break -(EINTR as i64);
        }
        th.park_for_fork(deadline);
    };
    th.sig.waitset.store(0, SeqCst);
    r
}

fn sender(sig: i32, code: i32) -> Siginfo {
    // SAFETY: trivial.
    let pid = unsafe { libc::getpid() };
    Siginfo::from_sender(
        sig,
        code,
        super::pidns::guest_pid(pid).unwrap_or(0),
        super::cred::getuid(174) as u32,
    )
}

fn my_pid() -> i64 {
    super::process::getpid()
}

/// Send Linux `sig` (host signal `h`, 0: none) to process `p` of the
/// namespace, with `check_kill_permission`'s rule: the credentials of
/// `cred::may_signal`, or SIGCONT within the caller's session.
///
/// Darwin has no real-time signals, and reports a SIGSEGV, SIGBUS, SIGILL,
/// SIGFPE, SIGTRAP or SIGSYS that `kill` sends as a fault of whatever the
/// target thread last did. Those go to the target's agent (`ptrace`),
/// which queues them as Linux does; the rest go through Darwin.
pub(super) fn signal_process(p: i32, sig: i32, h: i32) -> i64 {
    if p == libc_getpid() {
        return send_self(sig);
    }
    // SAFETY: trivial.
    let same_session = || unsafe { libc::getsid(p) == libc::getsid(0) };
    if !(super::cred::may_signal(p) || sig == SIGCONT && same_session()) {
        return -(EPERM as i64);
    }
    // The namespace's init ignores a signal it has no handler for
    // (`sig_task_ignored` with SIGNAL_UNKILLABLE): dropped, and the send
    // succeeds. A private namespace's init drops the others itself
    // (`drain_external`); SIGKILL and SIGSTOP, which it cannot catch, are
    // dropped here.
    match super::pidns::init_signal_allowed(p, sig) {
        Ok(true) => {}
        Ok(false) => return 0,
        Err(error) => return error,
    }
    if matches!(sig, SIGKILL | SIGSTOP) && super::pidns::is_private_init(p) {
        return 0;
    }
    // A SIGIO too, where the agent runs, so that a host SIGIO is the
    // kernel's (`record_external`). Without one (no pid table here, or the
    // native namespace init) Darwin's kill delivers it, read as the
    // kernel's.
    let agent =
        || super::cred::by_pid_dir().is_some() && super::pidns::is_namespace_init(p) == Ok(false);
    if sig != 0 && (h == 0 || SYNCHRONOUS & bit(sig) != 0 || sig == SIGIO && agent()) {
        return super::ptrace::remote_signal(p, 0, &sender(sig, sigframe::SI_USER));
    }
    // SAFETY: plain kill of a process of the namespace.
    crate::errno::check(unsafe { libc::kill(p, h) } as i64)
}

/// kill of this process: a private namespace's init ignores what it has
/// no handler for, from itself too (`sig_task_ignored`).
fn send_self(sig: i32) -> i64 {
    if sig == 0 || unkillable_ignores(thread::main_tid(), sig) {
        return 0;
    }
    send_process(sender(sig, sigframe::SI_USER))
}

fn libc_getpid() -> i32 {
    // SAFETY: trivial.
    unsafe { libc::getpid() }
}

/// A signal another process of the namespace sent through the agent
/// (`ptrace`): to thread `tid` of this process, or to the process (0).
/// The result, and the SIGKILL or SIGSTOP the sender raises through
/// Darwin before it returns: Darwin ends or stops the whole process, its
/// agent with it, at once, so the agent cannot reply after raising it,
/// and Linux makes it pending before the sender's tgkill returns (a later
/// SIGCONT from the sender undoes the stop).
pub fn from_peer(tid: i32, info: Siginfo) -> (i64, Option<i32>) {
    if !valid(info.signo as u64) {
        return (-(EINVAL as i64), None);
    }
    // Only the namespace's own processes reach the agent: a private
    // namespace's init drops what it has no handler for, as `kill` does.
    if unkillable_ignores(if tid == 0 { thread::main_tid() } else { tid }, info.signo) {
        return (0, None);
    }
    let th = match tid {
        0 => None,
        _ => match thread::find(tid) {
            Some(th) => Some(th),
            None => return (-(ESRCH as i64), None),
        },
    };
    if matches!(info.signo, SIGKILL | SIGSTOP) {
        let taken = th.map_or(!thread::group_exiting(), |th| th.accepts_signals());
        return (0, taken.then_some(info.signo));
    }
    (
        th.map_or_else(|| send_process(info), |th| send_thread(&th, info)),
        None,
    )
}

/// kill(pid, sig). Other processes are signalled through Darwin, which has
/// no real-time signals.
pub fn kill(a: [u64; 6]) -> i64 {
    if !(0..=NSIG).contains(&(a[1] as i32)) {
        return -(EINVAL as i64);
    }
    let mut a = a;
    a[0] = match super::pidns::syscall_pid(a[0] as i32) {
        Ok(pid) => pid as u64,
        Err(error) => return error,
    };
    let (pid, sig) = (a[0] as i32 as i64, a[1] as i32);
    if !(0..=NSIG).contains(&sig) {
        return -(EINVAL as i64);
    }
    if pid == my_pid() {
        return send_self(sig);
    }
    let h = to_host(sig);
    let targets = match pid {
        -1 => super::pidns::members().map(|m| (m, true)),
        ..=0 => {
            // SAFETY: trivial.
            let pgrp = if pid == 0 {
                unsafe { libc::getpgrp() }
            } else {
                -pid as i32
            };
            super::pidns::group(pgrp).map(|m| (m, false))
        }
        _ => {
            if let Err(e) = super::pidns::check(pid as i32) {
                return e;
            }
            return signal_process(pid as i32, sig, h);
        }
    };
    let Some((targets, all)) = targets else {
        if sig != 0 && h == 0 {
            return -(EINVAL as i64);
        }
        // SAFETY: plain kill of a process or group.
        return crate::errno::check(unsafe { libc::kill(pid as i32, h) } as i64);
    };
    // Each member in turn, with the kernel's result: a group succeeds if
    // one member was signalled (`__kill_pgrp_info`); `kill(-1)` skips the
    // caller, ignores EPERM and fails only for want of a target.
    let me = my_pid() as i32;
    let mut eligible = Vec::new();
    for p in targets {
        if all {
            let init = match super::pidns::is_namespace_init(p) {
                Ok(init) => init,
                Err(error) => return error,
            };
            if p == me || init {
                continue;
            }
        }
        eligible.push(p);
    }
    let targets = eligible;
    let mut sent = false;
    let mut err = if all && !targets.is_empty() {
        0
    } else {
        -(ESRCH as i64)
    };
    for p in targets {
        match signal_process(p, sig, h) {
            0 => sent = !all,
            e if all && e == -(EPERM as i64) => {}
            e => err = e,
        }
    }
    if sent { 0 } else { err }
}

fn target(tgid: Option<i64>, tid: i64, sig: i32) -> Result<std::sync::Arc<Thread>, i64> {
    if tid <= 0 || tgid.is_some_and(|g| g <= 0) || !(0..=NSIG).contains(&sig) {
        return Err(-(EINVAL as i64));
    }
    if tgid.is_some_and(|g| g != my_pid()) {
        return Err(-(ESRCH as i64));
    }
    thread::find(tid as i32).ok_or(-(ESRCH as i64))
}

/// tkill(tid, sig) and tgkill(tgid, tid, sig).
pub fn tgkill(nr: u64, a: [u64; 6]) -> i64 {
    let sig = if nr == 131 { a[2] } else { a[1] } as i32;
    if !(0..=NSIG).contains(&sig) || a[0] as i32 <= 0 || nr == 131 && a[1] as i32 <= 0 {
        return -(EINVAL as i64);
    }
    let mut a = a;
    a[0] = match super::pidns::syscall_pid(a[0] as i32) {
        Ok(pid) => pid as u64,
        Err(error) => return error,
    };
    if nr == 131 {
        a[1] = match super::pidns::syscall_pid(a[1] as i32) {
            Ok(pid) => pid as u64,
            Err(error) => return error,
        };
    }
    let (tgid, tid, sig) = if nr == 131 {
        (Some(a[0] as i32 as i64), a[1] as i32 as i64, a[2] as i32)
    } else {
        (None, a[0] as i32 as i64, a[1] as i32)
    };
    // Another process's thread (its tid names the process, see `thread`):
    // through that process's agent.
    let owner = thread::owner(tid as i32) as i64;
    if tid > 0 && owner != my_pid() && tgid.is_none_or(|g| g == owner) {
        if !(0..=NSIG).contains(&sig) {
            return -(EINVAL as i64);
        }
        return peer(owner as i32, tid as i32, sender(sig, sigframe::SI_TKILL));
    }
    match target(tgid, tid, sig) {
        Err(e) => e,
        Ok(_) if sig == 0 => 0,
        Ok(th) if unkillable_ignores(th.tid, sig) => 0,
        Ok(th) => send_thread(&th, sender(sig, sigframe::SI_TKILL)),
    }
}

/// The guest's siginfo for rt_(tg)sigqueueinfo. Linux lets a process claim
/// any si_code towards itself only.
fn queued_info(sig: i32, p: u64) -> Result<Siginfo, i32> {
    // SAFETY: guest siginfo.
    let mut info = unsafe { Siginfo::read(p) }?;
    info.signo = sig;
    Ok(info)
}

/// Send `info` to thread `tid` (0: the whole process) of another process
/// `pid` through its agent, with `check_kill_permission`'s rules. Signal 0
/// only checks.
fn peer(pid: i32, tid: i32, info: Siginfo) -> i64 {
    if let Err(e) = super::pidns::check(pid) {
        return e;
    }
    if !super::cred::may_signal(pid) {
        return -(EPERM as i64);
    }
    match super::pidns::init_signal_allowed(pid, info.signo) {
        Ok(true) => {}
        // Dropped, as `signal_process` drops it.
        Ok(false) => return 0,
        Err(error) => return error,
    }
    if info.signo == 0 {
        return 0;
    }
    match super::pidns::is_namespace_init(pid) {
        // Darwin has no sigqueue transport. Native init does not run the
        // guest ptrace signal agent; losing si_code/value is not delivery.
        Ok(true) => return -(crate::errno::EOPNOTSUPP as i64),
        Ok(false) => {}
        Err(error) => return error,
    }
    super::ptrace::remote_signal(pid, tid, &info)
}

/// Another process's queued signal: Linux refuses a sender's claim of a
/// kernel or tkill code there (`do_rt_sigqueueinfo`).
fn queued_to_peer(pid: i32, tid: i32, info: Siginfo) -> i64 {
    if info.code >= 0 || info.code == sigframe::SI_TKILL {
        return -(EPERM as i64);
    }
    peer(pid, tid, info)
}

/// rt_sigqueueinfo(tgid, sig, info).
pub fn rt_sigqueueinfo(a: [u64; 6]) -> i64 {
    if !valid(a[1] as i32 as u64) || a[0] as i32 <= 0 {
        return -(EINVAL as i64);
    }
    let mut a = a;
    a[0] = match super::pidns::syscall_pid(a[0] as i32) {
        Ok(pid) => pid as u64,
        Err(error) => return error,
    };
    let (tgid, sig) = (a[0] as i32 as i64, a[1] as i32);
    if !valid(sig as u64) {
        return -(EINVAL as i64);
    }
    if tgid <= 0 {
        return -(EINVAL as i64);
    }
    if tgid != my_pid() {
        return queued_to_peer(tgid as i32, 0, user_try!(queued_info(sig, a[2])));
    }
    let info = user_try!(queued_info(sig, a[2]));
    // A private namespace's init ignores what it queues itself without a
    // handler, as `kill` does (`sig_task_ignored`).
    if unkillable_ignores(thread::main_tid(), sig) {
        return 0;
    }
    send_process(info)
}

/// rt_tgsigqueueinfo(tgid, tid, sig, info).
pub fn rt_tgsigqueueinfo(a: [u64; 6]) -> i64 {
    if !valid(a[2] as i32 as u64) || a[0] as i32 <= 0 || a[1] as i32 <= 0 {
        return -(EINVAL as i64);
    }
    let mut a = a;
    for index in [0, 1] {
        a[index] = match super::pidns::syscall_pid(a[index] as i32) {
            Ok(pid) => pid as u64,
            Err(error) => return error,
        };
    }
    let sig = a[2] as i32;
    if !valid(sig as u64) {
        return -(EINVAL as i64);
    }
    let (tgid, tid) = (a[0] as i32, a[1] as i32);
    if tgid > 0 && tid > 0 && tgid as i64 != my_pid() && thread::owner(tid) == tgid {
        return queued_to_peer(tgid, tid, user_try!(queued_info(sig, a[3])));
    }
    let th = match target(Some(tgid as i64), tid as i64, sig) {
        Ok(t) => t,
        Err(e) => return e,
    };
    let info = user_try!(queued_info(sig, a[3]));
    if unkillable_ignores(th.tid, sig) {
        return 0;
    }
    send_thread(&th, info)
}

/// Linux `stack_t`: { void *ss_sp; int ss_flags; size_t ss_size; }.
pub fn sigaltstack(ctx: &GuestContext, a: [u64; 6]) -> i64 {
    let (ss, old) = (a[0], a[1]);
    let th = current();
    let mut alt = lock(&th.sig.alt);
    let on = alt.contains(ctx.sp);
    let cur = *alt;
    if ss != 0 {
        // SAFETY: guest stack_t.
        let (sp, flags, size) = {
            (
                user_read!(ss, u64),
                user_read!(ss + 8, i32),
                user_read!(ss + 16, u64),
            )
        };
        if on {
            return -(EPERM as i64);
        }
        let mode = flags & !SS_AUTODISARM;
        if mode != 0 && mode != SS_DISABLE && mode != SS_ONSTACK {
            return -(EINVAL as i64);
        }
        *alt = if mode == SS_DISABLE {
            AltStack::DISABLED
        } else if size < MINSIGSTKSZ {
            return -(ENOMEM as i64);
        } else {
            AltStack {
                sp,
                size,
                flags: flags & SS_AUTODISARM,
            }
        };
    }
    if old != 0 {
        let flags = if !cur.enabled() {
            SS_DISABLE
        } else if on {
            SS_ONSTACK
        } else {
            0
        } | cur.flags & SS_AUTODISARM;
        // SAFETY: guest stack_t.
        {
            user_write!(old, u64, cur.sp);
            user_write!(old + 8, i32, flags);
            user_write!(old + 16, u64, cur.size);
        }
    }
    0
}

/// rt_sigreturn: restore the frame at the guest sp. On a live context the
/// exit check then resumes exactly (or delivers what became unblocked).
pub fn rt_sigreturn(ctx: &mut GuestContext) -> i64 {
    let th = current();
    // SAFETY: the frame the guest handler returned from.
    let Some((mut cpu, mask, saved)) = (unsafe { sigframe::restore(ctx.sp) }) else {
        crate::diag!("[linux-abi] rt_sigreturn: bad frame at {:#x}", ctx.sp);
        die(sigframe::SIGSEGV);
    };
    let scs = std::mem::take(&mut cpu.x[18]);
    if scs != context::guest_scs() && !thread::restore_scs(th, scs) {
        die(sigframe::SIGSEGV);
    }
    th.sig.mask.store(mask & !UNBLOCKABLE, SeqCst);
    {
        // Linux restore_altstack: only when not running on the alternate
        // stack, and errors other than EFAULT are ignored.
        let mut alt = lock(&th.sig.alt);
        if !alt.contains(ctx.sp) {
            if saved.flags & SS_DISABLE != 0 {
                *alt = AltStack::DISABLED;
            } else if saved.size >= MINSIGSTKSZ {
                *alt = AltStack {
                    flags: saved.flags & SS_AUTODISARM,
                    ..saved
                };
            }
        }
    }
    cpu.to_ctx(ctx);
    // The restored mask may unblock something; on a live context the exit
    // check also performs the exact resume.
    th.sig.exact.store(context::is_live(ctx), SeqCst);
    th.sig.attn.store(1, SeqCst);
    ctx.x[0] as i64
}

/// After a syscall dispatched from the `brk` fallback's SIGTRAP handler,
/// which has no exit check: a pending signal is delivered by the carrier
/// once the handler returns to guest code.
pub fn repoke_self() {
    if thread::current().is_some_and(|th| th.sig.attn.load(SeqCst) != 0) {
        // SAFETY: raising a signal on the calling thread.
        unsafe { libc::pthread_kill(libc::pthread_self(), CARRIER) };
    }
}

/// execve in place (`flush_signal_handlers`): caught signals go back to
/// their default action, ignored ones stay ignored, every action loses its
/// flags, mask and restorer, and the alternate stack is gone. The mask and
/// pending signals stay.
pub(super) fn exec_reset() {
    for sig in (1..=NSIG).filter(|&s| s != SIGKILL && s != SIGSTOP) {
        let act = KSigaction {
            handler: if action(sig).handler == SIG_IGN {
                SIG_IGN
            } else {
                SIG_DFL
            },
            flags: 0,
            restorer: 0,
            mask: 0,
        };
        rt_sigaction([sig as u64, &act as *const KSigaction as u64, 0, 8, 0, 0]);
    }
    *lock(&current().sig.alt) = AltStack::DISABLED;
}

// ---- fork -------------------------------------------------------------------------

/// Fork: the dispositions, and the forking thread's mask and alternate
/// stack. Pending signals are not inherited.
pub(super) fn fork_save(w: &mut super::fork_state::Writer) {
    let actions = *ACTIONS.lock().unwrap_or_else(|e| e.into_inner());
    w.seq(actions.iter(), |w, a| {
        for v in [a.handler, a.flags, a.restorer, a.mask] {
            w.u64(v);
        }
    });
    fork_save_thread(w);
}

// Native fork inherits ACTIONS and the corresponding Darwin dispositions.
// Only the guest thread record is rebuilt in the child.
pub(super) fn fork_save_thread(w: &mut super::fork_state::Writer) {
    let th = current();
    w.u64(th.sig.mask());
    let alt = *lock(&th.sig.alt);
    w.u64(alt.sp);
    w.u64(alt.size);
    w.i32(alt.flags);
}

/// Restore on the child's main thread, which the context of the fork
/// runs on.
pub(super) fn fork_restore(r: &mut super::fork_state::Reader) {
    let actions = r.seq(|r| KSigaction {
        handler: r.u64(),
        flags: r.u64(),
        restorer: r.u64(),
        mask: r.u64(),
    });
    for (i, act) in actions.iter().enumerate() {
        let sig = i as u64 + 1;
        if valid(sig) && sig != SIGKILL as u64 && sig != SIGSTOP as u64 {
            rt_sigaction([sig, act as *const KSigaction as u64, 0, 8, 0, 0]);
        }
    }
    fork_restore_thread(r);
}

pub(super) fn fork_restore_thread(r: &mut super::fork_state::Reader) {
    let mask = r.u64();
    rt_sigprocmask([2, &mask as *const u64 as u64, 0, 8, 0, 0]);
    let alt = AltStack {
        sp: r.u64(),
        size: r.u64(),
        flags: r.i32(),
    };
    *lock(&current().sig.alt) = alt;
}

#[cfg(test)]
mod host_errno_tests {
    use super::HostErrno;
    use std::sync::atomic::{AtomicU32, Ordering};

    static SIGNALS: AtomicU32 = AtomicU32::new(0);

    #[test]
    fn signal_handler_preserves_interrupted_host_errno() {
        const CHILD: &str = "__isolated_host_errno_fork";
        if !std::env::args().any(|argument| argument == CHILD) {
            use std::os::unix::process::CommandExt;
            struct ChildGroup(std::process::Child);
            impl Drop for ChildGroup {
                fn drop(&mut self) {
                    if self.0.try_wait().ok().flatten().is_none() {
                        unsafe {
                            libc::killpg(self.0.id() as i32, libc::SIGKILL);
                        }
                        let _ = self.0.wait();
                    }
                }
            }
            let child = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "sys::signal::host_errno_tests::signal_handler_preserves_interrupted_host_errno", "--skip", CHILD, "--nocapture"])
                .process_group(0).spawn().unwrap();
            let mut child = ChildGroup(child);
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            loop {
                if let Some(status) = child.0.try_wait().unwrap() {
                    assert!(status.success(), "isolated raw-fork fixture: {status}");
                    break;
                }
                if std::time::Instant::now() >= deadline {
                    unsafe {
                        libc::killpg(child.0.id() as i32, libc::SIGKILL);
                    }
                    child.0.wait().unwrap();
                    panic!("isolated raw-fork fixture exceeded ten seconds");
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            return;
        }
        extern "C" fn handler(_: i32) {
            let _errno = HostErrno::save();
            unsafe {
                libc::close(-1);
            }
            SIGNALS.fetch_add(1, Ordering::Relaxed);
        }
        // Signal dispositions stay isolated from the parallel test harness.
        let child = unsafe { libc::fork() };
        assert!(child >= 0);
        if child == 0 {
            unsafe {
                let mut action: libc::sigaction = std::mem::zeroed();
                action.sa_sigaction = handler as *const () as usize;
                libc::sigemptyset(&mut action.sa_mask);
                if libc::sigaction(libc::SIGUSR1, &action, std::ptr::null_mut()) != 0 {
                    libc::_exit(2);
                }
                let result = libc::open(c"/dev/null/not-a-directory".as_ptr(), libc::O_RDONLY);
                let error = *libc::__error();
                if result != -1 || error != libc::ENOTDIR {
                    libc::_exit(3);
                }
                if libc::kill(libc::getpid(), libc::SIGUSR1) != 0 || *libc::__error() != error {
                    libc::_exit(4);
                }
                let fd = libc::open(c"/dev/null".as_ptr(), libc::O_RDONLY);
                if fd < 0 {
                    libc::_exit(5);
                }
                *libc::__error() = libc::EINTR;
                if libc::kill(libc::getpid(), libc::SIGUSR1) != 0 || *libc::__error() != libc::EINTR
                {
                    libc::_exit(6);
                }
                libc::close(fd);
                if SIGNALS.load(Ordering::Relaxed) != 2 {
                    libc::_exit(7);
                }
                libc::_exit(0);
            }
        }
        let mut status = 0;
        assert_eq!(unsafe { libc::waitpid(child, &mut status, 0) }, child);
        assert!(libc::WIFEXITED(status));
        assert_eq!(libc::WEXITSTATUS(status), 0);
    }
}

#[cfg(test)]
mod exit_tests {
    use super::*;

    #[test]
    fn retired_guest_state_never_receives_a_handler() {
        const TEST: &str = "sys::signal::exit_tests::retired_guest_state_never_receives_a_handler";
        let modes = ["__thread_exit", "__group_exit", "__group_fault"];
        let mode = std::env::args().find(|a| modes.contains(&a.as_str()));
        let Some(mode) = mode else {
            for mode in modes {
                let mut child = std::process::Command::new(std::env::current_exe().unwrap())
                    .args(["--exact", TEST, "--skip", mode, "--nocapture"])
                    .spawn()
                    .unwrap();
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
                loop {
                    if let Some(status) = child.try_wait().unwrap() {
                        assert!(status.success(), "{mode}: {status}");
                        break;
                    }
                    if std::time::Instant::now() >= deadline {
                        child.kill().unwrap();
                        child.wait().unwrap();
                        panic!("{mode}: delivery onto retired state hung");
                    }
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
            }
            return;
        };

        let ctx = context::init_thread();
        install_host_handlers();
        let th = thread::current().unwrap();
        // A pending handler was already taken by an interrupted syscall.
        ACTIONS.lock().unwrap()[9].handler = 0x1234;
        ACTIONS.lock().unwrap()[10].handler = 0x1234;
        assert_eq!(send_thread(th, Siginfo::new(10, sigframe::SI_TKILL)), 0);
        assert!(interrupted(th));
        if mode == "__thread_exit" {
            th.begin_exit();
        } else {
            // This subprocess owns both contexts. A peer in a host call
            // must finish that call but must never resume its guest.
            let (tx, rx) = std::sync::mpsc::channel();
            let (resume, wait) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let peer = context::init_thread();
                tx.send(0).unwrap();
                wait.recv().unwrap();
                let peer_thread = thread::current().unwrap();
                assert!(thread::exiting_peer());
                assert_eq!(peer_thread.sig.attn.load(SeqCst), 1);
                assert!(take(peer_thread).is_none());
                if mode == "__group_fault" {
                    // SAFETY: the peer owns this context and synthetic fault.
                    unsafe {
                        let mut mc: DarwinMcontext = std::mem::zeroed();
                        mc.pc = super::super::arena::LO;
                        mc.esr = 0x9200_0006;
                        peer_thread.sig.mask.store(bit(11), SeqCst);
                        assert_eq!(guest_fault(&*peer, libc::SIGSEGV, 1, 0, &mut mc), Some(11));
                        peer_thread.sig.mask.store(0, SeqCst);
                        tx.send(peer_thread.sig.attn.load(SeqCst)).unwrap();
                        let _ = guest_fault(&*peer, libc::SIGSEGV, 1, 0, &mut mc);
                    }
                } else {
                    tx.send(peer_thread.sig.attn.load(SeqCst)).unwrap();
                    linux_abi_deliver(peer);
                }
                tx.send(2).unwrap();
            });
            assert_eq!(rx.recv().unwrap(), 0);
            thread::begin_group_exit();
            resume.send(()).unwrap();
            assert_eq!(rx.recv().unwrap(), 1);
            assert_eq!(
                rx.recv_timeout(std::time::Duration::from_millis(30)),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout)
            );
        }
        // The guest stack is gone. Both syscall-exit and real host-carrier
        // delivery must leave it untouched, including the stashed handler.
        unsafe {
            (*ctx).sp = 1;
            (*ctx).pc = 0x5678;
            (*ctx).in_host = 0;
            linux_abi_deliver(ctx);
            assert_eq!(libc::pthread_kill(libc::pthread_self(), CARRIER), 0);
            assert_eq!(((*ctx).sp, (*ctx).pc), (1, 0x5678));
            let mut mc: DarwinMcontext = std::mem::zeroed();
            mc.pc = 0x5678;
            mc.sp = 1;
            mc.esr = 0x9200_0006;
            // A genuine fault still takes the fatal path, never a guest
            // handler or an ignored/retried SIGSEGV.
            assert_eq!(guest_fault(&*ctx, libc::SIGSEGV, 1, 0, &mut mc), Some(11));
        }
    }
}

#[cfg(test)]
mod namespace_argument_tests {
    #[test]
    fn invalid_signals_are_rejected_before_unregistered_init_resolution() {
        let invalid = 65;
        let expected = -(crate::errno::EINVAL as i64);
        assert_eq!(super::kill([1, invalid, 0, 0, 0, 0]), expected);
        assert_eq!(super::tgkill(131, [1, 1, invalid, 0, 0, 0]), expected);
        assert_eq!(super::tgkill(130, [1, invalid, 0, 0, 0, 0]), expected);
        assert_eq!(super::rt_sigqueueinfo([1, invalid, 0, 0, 0, 0]), expected);
        assert_eq!(super::rt_tgsigqueueinfo([1, 1, invalid, 0, 0, 0]), expected);
    }
}
