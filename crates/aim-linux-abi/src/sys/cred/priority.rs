//! Nice values.

use super::capability::is_self;
use super::limits::{PRIO_PGRP, PRIO_PROCESS, PRIO_USER};
use super::*;

/// Nice values set on this process's other threads. Linux keeps one per
/// thread (PRIO_PROCESS with a tid); Darwin has no per-thread nice value,
/// so the guest sees what it set.
pub(super) static THREAD_NICE: Mutex<Vec<(i32, i32)>> = Mutex::new(Vec::new());

/// PRIO_PROCESS names a thread; zero names the calling thread.
fn prio_who(who: u64) -> i32 {
    if who == 0 {
        crate::sys::thread::gettid() as i32
    } else {
        who as i32
    }
}

/// The processes a PRIO_PGRP or PRIO_USER call names, in the guest's pid
/// namespace (`pidns`); None leaves a process group to the host, when
/// there is no namespace. Guest uids are known only for this process and
/// the process table.
fn prio_targets(which: u64, who: u64) -> Option<Vec<i32>> {
    if which == PRIO_PGRP {
        // SAFETY: trivial.
        let pgrp = if who == 0 {
            unsafe { libc::getpgrp() }
        } else {
            who as i32
        };
        return crate::sys::pidns::group(pgrp).map(priority_threads);
    }
    // SAFETY: trivial.
    let me = unsafe { libc::getpid() };
    let uid = if who == 0 {
        read(|id| id.uid[0])
    } else {
        who as u32
    };
    let members = crate::sys::pidns::members().unwrap_or_else(|| vec![me]);
    Some(priority_threads(
        members
            .into_iter()
            .filter(|&p| identity_of(p).is_some_and(|id| id.uid[0] == uid))
            .collect(),
    ))
}

/// Linux's group/user priority calls visit every task, including workers.
fn priority_threads(processes: Vec<i32>) -> Vec<i32> {
    processes
        .into_iter()
        .flat_map(|p| {
            if is_self(p) {
                crate::sys::thread::with_table(|t| {
                    if t.is_empty() {
                        vec![p]
                    } else {
                        t.keys().copied().collect()
                    }
                })
            } else {
                crate::sys::procrec::threads(p)
                    .map_or_else(|| vec![p], |t| t.into_iter().map(|t| t.tid).collect())
            }
        })
        .collect()
}

/// The nice value of thread `p`, read at its owner.
fn process_nice(p: i32) -> Result<i32, i64> {
    let r = getpriority([PRIO_PROCESS, p as u64, 0, 0, 0, 0]);
    if r < 0 { Err(r) } else { Ok(20 - r as i32) }
}

/// getpriority (141): the kernel's `20 - nice` for this process's (or one
/// of its threads') priority, and the highest of a group's or user's
/// processes. Another process's agent reads its own per-thread state.
pub fn getpriority(a: [u64; 6]) -> i64 {
    let mut a = a;
    if a[0] == PRIO_PROCESS {
        a[1] = match crate::sys::pidns::syscall_pid(a[1] as i32) {
            Ok(pid) => pid as u64,
            Err(error) => return error,
        };
    }
    if a[0] > PRIO_USER {
        return -(EINVAL as i64);
    }
    if a[0] != PRIO_PROCESS
        && let Some(targets) = prio_targets(a[0], a[1])
    {
        return targets
            .into_iter()
            .filter_map(|p| process_nice(p).ok())
            .min()
            .map_or(-(ESRCH as i64), |nice| 20 - nice as i64);
    }
    if a[0] == PRIO_PROCESS {
        let tid = prio_who(a[1]);
        let owner = crate::sys::thread::owner(tid);
        if is_self(owner) {
            return own_priority(tid, None, &current());
        }
        if let Err(e) = crate::sys::pidns::check(owner) {
            return e;
        }
        if tid != owner {
            return crate::sys::ptrace::remote_priority(owner, tid, None);
        }
        if let Some(id) = identity_of(owner) {
            return 20 - id.priority as i64;
        }
        // A native namespace owner has no guest nice state or agent;
        // Darwin owns its scheduling, so read that task's actual value.
        a[1] = tid as u32 as u64;
    }
    // SAFETY: errno is cleared first because -1 is a valid priority.
    unsafe {
        *libc::__error() = 0;
        let p = libc::getpriority(a[0] as i32, a[1] as u32);
        if p == -1 && *libc::__error() != 0 {
            return -(crate::errno::last() as i64);
        }
        20 - p as i64
    }
}

/// The nice value of `tid`, a thread of this process.
pub fn thread_nice(tid: i32) -> i32 {
    if is_self(tid) {
        return read(|id| id.priority);
    }
    let nice = THREAD_NICE
        .lock()
        .unwrap()
        .iter()
        .find(|t| t.0 == tid)
        .map(|t| t.1);
    nice.unwrap_or_else(|| read(|id| id.priority))
}

/// The host scheduling of thread `tid` of this process after its nice value
/// changed to `nice`: set now for the calling thread, by `tid` itself at its
/// next syscall otherwise.
fn nice_changed(tid: i32, nice: i32) -> Result<(), crate::errno::Errno> {
    if let Some(th) = crate::sys::thread::current()
        && th.tid == tid
    {
        let policy = th.sched.policy.load(Ordering::SeqCst);
        crate::sys::process::apply_host_sched(nice, policy)?;
    } else if let Some(th) = crate::sys::thread::find(tid) {
        th.sched.host_stale.store(true, Ordering::SeqCst);
    }
    Ok(())
}

/// Linux `set_one_prio_perm` followed by `can_nice`: ownership is
/// checked even for an unchanged value; RLIMIT_NICE belongs to the target.
pub(super) fn renice_permission(
    caller: &Identity,
    target: &Identity,
    old: i32,
    nice: i32,
) -> Result<(), i64> {
    if !caller.capable(CAP_SYS_NICE)
        && caller.uid[1] != target.uid[0]
        && caller.uid[1] != target.uid[1]
    {
        return Err(-(EPERM as i64));
    }
    let limit = target.rlimits[RLIMIT_NICE].map_or(u64::MAX, |l| l.0);
    if nice < old && !caller.capable(CAP_SYS_NICE) && (20 - nice) as u64 > limit {
        return Err(-(EACCES as i64));
    }
    Ok(())
}

/// Read or change a thread of this process, including calls from its
/// agent. Success stores the value here and schedules the host update on
/// the target thread; Darwin refuses remote raises of task importance.
pub(in crate::sys) fn own_priority(tid: i32, new: Option<i32>, caller: &Identity) -> i64 {
    let th = crate::sys::thread::find(tid);
    if !is_self(tid) && th.is_none() {
        return -(ESRCH as i64);
    }
    let result = with(|id| {
        let mut table = THREAD_NICE.lock().unwrap();
        let old = if is_self(tid) {
            id.priority
        } else {
            table
                .iter()
                .find(|t| t.0 == tid)
                .map_or(id.priority, |t| t.1)
        };
        let Some(nice) = new else {
            return 20 - old as i64;
        };
        if let Err(e) = renice_permission(caller, id, old, nice) {
            return e;
        }
        if is_self(tid) {
            id.priority = nice;
        } else {
            table.retain(|t| t.0 != tid);
            table.push((tid, nice));
        }
        0
    });
    if result == 0
        && let Some(nice) = new
    {
        return nice_changed(tid, nice).map_or_else(|error| -(error as i64), |()| 0);
    }
    result
}

/// A clone inherits the creating thread's nice value, independently of
/// later changes to the process leader.
pub(in crate::sys) fn inherit_nice(tid: i32, nice: i32) {
    let mut table = THREAD_NICE.lock().unwrap();
    table.retain(|t| t.0 != tid);
    table.push((tid, nice));
}

/// A thread's nice state ends with its task, before its tid is reused.
pub(in crate::sys) fn forget_nice(tid: i32) {
    THREAD_NICE.lock().unwrap().retain(|t| t.0 != tid);
}

/// setpriority (140). A thread's nice value also sets its host scheduling
/// (`process::apply_host_sched`).
pub fn setpriority(a: [u64; 6]) -> i64 {
    let mut a = a;
    if a[0] == PRIO_PROCESS {
        a[1] = match crate::sys::pidns::syscall_pid(a[1] as i32) {
            Ok(pid) => pid as u64,
            Err(error) => return error,
        };
    }
    let nice = (a[2] as i32).clamp(-20, 19);
    if a[0] > PRIO_USER {
        return -(EINVAL as i64);
    }
    if a[0] != PRIO_PROCESS
        && let Some(targets) = prio_targets(a[0], a[1])
    {
        // Each process in turn; the first success clears ESRCH and any
        // failure sticks, as in the kernel's `set_one_prio`.
        let mut err = -(ESRCH as i64);
        for p in targets {
            match setpriority([PRIO_PROCESS, p as u64, nice as u64, 0, 0, 0]) {
                0 if err == -(ESRCH as i64) => err = 0,
                0 => {}
                e => err = e,
            }
        }
        return err;
    }
    if a[0] == PRIO_PROCESS {
        let tid = prio_who(a[1]);
        let owner = crate::sys::thread::owner(tid);
        if is_self(owner) {
            return own_priority(tid, Some(nice), &current());
        }
        if let Err(e) = crate::sys::pidns::check(owner) {
            return e;
        }
        return crate::sys::ptrace::remote_priority(owner, tid, Some(nice));
    }
    // SAFETY: a process group outside a guest namespace.
    crate::errno::check(unsafe { libc::setpriority(a[0] as i32, a[1] as u32, nice) } as i64)
}
