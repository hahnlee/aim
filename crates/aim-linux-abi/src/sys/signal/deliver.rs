//! Taking pending signals and building the guest's frame.

use super::kill::sender;
use super::route::drain_external;
use super::*;

// ---- taking and delivering --------------------------------------------------

/// Take the next signal whose handler is to run on `th`, applying ignore
/// and default actions to the ones before it. Clears the attention flag
/// first, so a sender racing with the scan sets it again.
pub(super) fn take(th: &Thread) -> Option<Taken> {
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
        crate::sys::signalfd::refresh();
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

pub(in crate::sys) fn tty_signal_ignored(sig: i32) -> Result<bool, crate::errno::Errno> {
    let th = thread::current().ok_or(crate::errno::ESRCH)?;
    Ok(th.sig.mask() & bit(sig) != 0 || ignored(sig, &action(sig)))
}

pub(in crate::sys) fn tty_signal_group(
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
            crate::sys::ptrace::remote_signal(member.host_pid, 0, &info)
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
    if crate::sys::ptrace::trap_pending(th.tid) {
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
pub(super) fn frame(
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
pub(in crate::sys) fn due() -> bool {
    thread::current().is_some_and(interrupted)
}

/// The current syscall's EINTR is Linux's plain -EINTR, not -ERESTARTSYS:
/// a handler that runs for it does not restart it, SA_RESTART or not.
pub(in crate::sys) fn not_restarted() {
    if let Some(th) = thread::current() {
        th.sig.restart_as.store(RESTART_NEVER, Relaxed);
    }
}

/// Whether the current syscall's wait has not begun: its EINTR then stands
/// for a signal just before the syscall, whose handler runs first and which
/// a call that Linux restarts never reports.
pub(in crate::sys) fn wait_not_begun(th: &Thread, not_begun: bool) {
    let restart = if not_begun { RESTART_ALWAYS } else { 0 };
    th.sig.restart_as.store(restart, Relaxed);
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
    match th.sig.restart_as.swap(0, Relaxed) {
        0 => {}
        RESTART_ALWAYS if !restartable(nr, false) => {}
        restart => flags = restart,
    }
    th.sig.restart_nr.store((nr + 1) | flags, Relaxed);
    th.sig.restart_a0.store(a[0], Relaxed);
    if r != -(EINTR as i64) {
        return false;
    }
    // A ptrace stop that interrupted the call sees it about to restart,
    // as Linux's `do_signal` shows a debugger.
    if crate::sys::ptrace::trap_pending(th.tid) {
        let mut cpu = Cpu::from_ctx(ctx);
        cpu.pc -= 4;
        cpu.x[0] = a[0];
        crate::sys::ptrace::trap_stop(th.tid, &cpu);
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
        crate::sys::dispatch(ctx);
    }
}

/// Trampoline, at syscall exit while the attention flag is set: deliver
/// one signal into the context (the trampoline calls again while the flag
/// stays set), or resume exactly after `rt_sigreturn`.
#[unsafe(no_mangle)]
pub(super) extern "C" fn linux_abi_deliver(ctx: *mut GuestContext) {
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
        crate::sys::ptrace::trap_stop(th.tid, &Cpu::from_ctx(ctx));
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
pub(super) fn deliver_to_mc(th: &Thread, m: &mut DarwinMcontext) {
    crate::sys::ptrace::trap_stop(th.tid, &Cpu::from_mc(m));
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
pub(super) unsafe fn act_now(ctx: *mut GuestContext, m: &mut DarwinMcontext) {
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
        context::Region::Wait => m.pc = context::wait_interrupted(),
        // An exit check comes later.
        context::Region::Trampoline => {}
        // SAFETY: caller contract.
        context::Region::Other if unsafe { (*ctx).in_host } != 0 => {}
        context::Region::Other => {
            // Never strand a host lock. Only stop interrupted guest code
            // here. A host syscall stops at its trampoline exit instead.
            if exiting {
                if crate::sys::arena::contains(pc, 4) {
                    thread::await_group_exit();
                }
                return;
            }
            // SAFETY: caller contract.
            if let Some(th) = thread_of(unsafe { &*ctx }) {
                // A guest loop may never cross the syscall trampoline.
                // No host activation or runtime lock is live at this PC.
                if crate::sys::arena::contains(pc, 4) {
                    th.fork_wait.checkpoint(th);
                }
                deliver_to_mc(th, m);
            }
        }
    }
}
