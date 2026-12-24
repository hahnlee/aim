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
//! syscall ([`crate::sys::blocking`]) returns EINTR and is restarted when no
//! handler runs (or when the handler has SA_RESTART), as Linux restarts it.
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

mod deliver;
mod host;
mod kill;
mod mask;
mod route;

#[cfg(test)]
use deliver::linux_abi_deliver;
pub use deliver::{after_syscall, fatal_pending, interrupted, interruptible};
pub(super) use deliver::{
    due, not_restarted, tty_signal_group, tty_signal_ignored, wait_not_begun,
};
pub use host::install_host_handlers;
#[cfg(test)]
use host::{HostErrno, guest_fault};
pub(crate) use host::{initialize_verity_fault_slot, watch_agent};
pub(super) use host::{restart_router, stop_router};
use kill::libc_getpid;
#[cfg(test)]
pub(super) use kill::signal_process;
pub use kill::{from_peer, kill, rt_sigqueueinfo, rt_tgsigqueueinfo, tgkill};
use mask::{current, valid};
pub(super) use mask::{pending_for, process_pending, read_signal, save_wait_mask, wake_readers};
pub use mask::{rt_sigaction, rt_sigpending, rt_sigprocmask, rt_sigsuspend, rt_sigtimedwait};
pub(super) use route::sender_uid;
#[cfg(test)]
pub(super) use route::take_process;
use route::{EXTERNAL_ROUTER, route, unkillable_ignores};
pub use route::{IoOwner, POLL_HUP, POLL_IN, POLL_OUT, reroute_process_pending, send_io};

const NSIG: i32 = 64;
const SIGKILL: i32 = 9;
const SIGSTOP: i32 = 19;
const SIGCONT: i32 = 18;
const SIGTTOU: i32 = 22;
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
    /// How the syscall's EINTR restarts when SA_RESTART does not decide:
    /// `RESTART_NEVER`, `RESTART_ALWAYS` or 0.
    restart_as: AtomicU64,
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
            restart_as: AtomicU64::new(0),
            waker: Mutex::new(None),
        }
    }

    /// The attention flag, up while a signal may be due.
    pub(crate) fn attention(&self) -> &AtomicU32 {
        &self.attn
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
    if sig == SIGSTOP {
        crate::sys::ptrace::stop_self();
    } else {
        // SAFETY: killing our own process.
        unsafe { libc::kill(libc::getpid(), to_host(sig)) };
    }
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
mod host_errno_tests;

#[cfg(test)]
mod exit_tests;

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
