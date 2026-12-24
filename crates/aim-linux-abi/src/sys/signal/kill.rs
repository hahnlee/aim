//! `kill` and the calls that queue a signal.

use super::*;

pub(super) fn sender(sig: i32, code: i32) -> Siginfo {
    // SAFETY: trivial.
    let pid = unsafe { libc::getpid() };
    Siginfo::from_sender(
        sig,
        code,
        crate::sys::pidns::guest_pid(pid).unwrap_or(0),
        crate::sys::cred::getuid(174) as u32,
    )
}

pub(super) fn my_pid() -> i64 {
    crate::sys::process::getpid()
}

/// Send Linux `sig` (host signal `h`, 0: none) to process `p` of the
/// namespace, with `check_kill_permission`'s rule: the credentials of
/// `cred::may_signal`, or SIGCONT within the caller's session.
///
/// It goes to the target's agent (`ptrace`), which queues it with the
/// sender's siginfo as Linux does. Darwin has no real-time signals, reports
/// a SIGSEGV, SIGBUS, SIGILL, SIGFPE, SIGTRAP or SIGSYS that `kill` sends as
/// a fault of whatever the target thread last did, and keeps one sender for
/// a whole process: of two pending signals (a child's, and the SIGCHLD of
/// its exit) one loses its own. Only what stops, resumes or ends a process,
/// which Darwin has to do, goes through Darwin.
pub(in crate::sys) fn signal_process(p: i32, sig: i32, h: i32) -> i64 {
    if p == libc_getpid() {
        return send_self(sig);
    }
    // SAFETY: trivial.
    let same_session = || unsafe { libc::getsid(p) == libc::getsid(0) };
    if !(crate::sys::cred::may_signal(p) || sig == SIGCONT && same_session()) {
        return -(EPERM as i64);
    }
    // The namespace's init ignores a signal it has no handler for
    // (`sig_task_ignored` with SIGNAL_UNKILLABLE): dropped, and the send
    // succeeds. A private namespace's init drops the others itself
    // (`drain_external`); SIGKILL and SIGSTOP, which it cannot catch, are
    // dropped here.
    match crate::sys::pidns::init_signal_allowed(p, sig) {
        Ok(true) => {}
        Ok(false) => return 0,
        Err(error) => return error,
    }
    if matches!(sig, SIGKILL | SIGSTOP) && crate::sys::pidns::is_private_init(p) {
        return 0;
    }
    if sig == SIGSTOP {
        return crate::sys::ptrace::raise(p, sig);
    }
    let control = matches!(sig, 0 | SIGKILL | SIGCONT..=SIGTTOU);
    // The native namespace init, and a process without a pid table, has no
    // agent; a program between two images has none for a moment.
    let agent = crate::sys::cred::by_pid_dir().is_some()
        && crate::sys::pidns::is_native_init(p) == Ok(false);
    if !control && (agent || h == 0) {
        let result = crate::sys::ptrace::remote_signal(p, 0, &sender(sig, sigframe::SI_USER));
        if result != -(ESRCH as i64) || h == 0 || SYNCHRONOUS & bit(sig) != 0 {
            return result;
        }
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

pub(super) fn libc_getpid() -> i32 {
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
    a[0] = match crate::sys::pidns::syscall_pid(a[0] as i32) {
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
        -1 => crate::sys::pidns::members().map(|m| (m, true)),
        ..=0 => {
            // SAFETY: trivial.
            let pgrp = if pid == 0 {
                unsafe { libc::getpgrp() }
            } else {
                -pid as i32
            };
            crate::sys::pidns::group(pgrp).map(|m| (m, false))
        }
        _ => {
            if let Err(e) = crate::sys::pidns::check(pid as i32) {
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
            let init = match crate::sys::pidns::is_namespace_init(p) {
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

pub(super) fn target(tgid: Option<i64>, tid: i64, sig: i32) -> Result<std::sync::Arc<Thread>, i64> {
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
    a[0] = match crate::sys::pidns::syscall_pid(a[0] as i32) {
        Ok(pid) => pid as u64,
        Err(error) => return error,
    };
    if nr == 131 {
        a[1] = match crate::sys::pidns::syscall_pid(a[1] as i32) {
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
pub(super) fn peer(pid: i32, tid: i32, info: Siginfo) -> i64 {
    if let Err(e) = crate::sys::pidns::check(pid) {
        return e;
    }
    if !crate::sys::cred::may_signal(pid) {
        return -(EPERM as i64);
    }
    match crate::sys::pidns::init_signal_allowed(pid, info.signo) {
        Ok(true) => {}
        // Dropped, as `signal_process` drops it.
        Ok(false) => return 0,
        Err(error) => return error,
    }
    if info.signo == 0 {
        return 0;
    }
    match crate::sys::pidns::is_native_init(pid) {
        // Darwin has no sigqueue transport. Native init does not run the
        // guest ptrace signal agent; losing si_code/value is not delivery.
        Ok(true) => return -(crate::errno::EOPNOTSUPP as i64),
        Ok(false) => {}
        Err(error) => return error,
    }
    crate::sys::ptrace::remote_signal(pid, tid, &info)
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
    a[0] = match crate::sys::pidns::syscall_pid(a[0] as i32) {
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
        a[index] = match crate::sys::pidns::syscall_pid(a[index] as i32) {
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
