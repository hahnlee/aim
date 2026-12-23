//! Signals from descriptors and from other processes, routed to a thread.

use super::host::{AGENT_REQUEST, STOP_ROUTER};
use super::kill::{my_pid, peer};
use super::*;

/// Whom an O_ASYNC file signals, numbered as `pidns::syscall_pid` does.
#[derive(Clone, Copy)]
pub enum IoOwner {
    Thread(i32),
    Process(i32),
    Group(i32),
}

pub(super) const SIGIO: i32 = 29;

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
        IoOwner::Group(pgrp) => crate::sys::pidns::group(pgrp)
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
        if !crate::sys::cred::may_signal_io(pid, setter.0, setter.1) {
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
pub(in crate::sys) fn take_process(sig: i32) -> Option<Siginfo> {
    process().take(sig)
}

/// Poke a thread that can take process-directed `sig`: the main thread
/// first, as Linux's `complete_signal`.
pub(super) fn route(sig: i32) {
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
    crate::sys::signalfd::refresh();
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
    pub(super) code: AtomicU64,
}

pub(super) static EXTERNAL: AtomicU64 = AtomicU64::new(0);

/// Unparked by the host handler that records an external signal: the
/// handler can take no locks, so [`route_external`] routes it.
pub(super) static EXTERNAL_ROUTER: park::Parker = park::Parker::new();

static EXTERNAL_INFO: [External; 32] = [const {
    External {
        from: AtomicU64::new(0),
        code: AtomicU64::new(0),
    }
}; 32];

/// The guest's `si_uid` of a signal host process `pid` sent: its real uid
/// in the process table (a child's is there until it is reaped), else
/// root's, as for a process outside the namespace.
pub(in crate::sys) fn sender_uid(pid: i32) -> u32 {
    crate::sys::cred::real_uid_of(pid).unwrap_or(0)
}

/// Record a host signal from outside; async-signal-safe (no locks).
pub(super) fn record_external(sig: i32, si: &libc::siginfo_t) {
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
pub(super) fn unkillable_ignores(tid: i32, sig: i32) -> bool {
    crate::sys::pidns::is_private_init(libc_getpid())
        && action(sig).handler == SIG_DFL
        && !thread::find(tid).is_some_and(|th| {
            (th.sig.mask.load(SeqCst) | th.sig.waitset.load(SeqCst)) & bit(sig) != 0
        })
}

/// [`unkillable_ignores`] for a signal from host process `pid`.
fn unkillable_drops(pid: i32, sig: i32) -> bool {
    pid != libc_getpid()
        && crate::sys::pidns::contains(pid)
        && unkillable_ignores(thread::main_tid(), sig)
}

/// The host thread that routes external signals, as a sender in the
/// process would: [`route`] reaches a thread blocked where only its waker
/// interrupts it (a binder read). It also ends the process of a fatal
/// signal ([`kill_group`]).
pub(super) fn route_external() {
    loop {
        EXTERNAL_ROUTER.park(0, None);
        if STOP_ROUTER.load(SeqCst) {
            return;
        }
        if AGENT_REQUEST.swap(false, SeqCst) {
            crate::sys::ptrace::answer_request();
        }
        drain_external();
        let fatal = GROUP_FATAL.load(SeqCst);
        if fatal != 0 {
            die(fatal);
        }
    }
}

pub(super) fn drain_external() {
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
                crate::sys::wait::sigchld_info(pid, code, status)
            } else {
                (
                    crate::sys::pidns::guest_pid(crate::sys::pidns::vnr(pid)).unwrap_or(0),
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
