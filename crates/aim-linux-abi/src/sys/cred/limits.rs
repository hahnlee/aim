//! Resource limits.

use super::capability::is_self;
use super::*;

/// getrlimit (163), setrlimit (164) and prlimit64 (261): limits set by
/// init or the guest are reported as set; the others are the host's
/// (`process::prlimit`), which every guest process inherits.
pub fn prlimit(nr: u64, a: [u64; 6]) -> i64 {
    let (pid, res, new, old) = match nr {
        163 => (0, a[0], 0, a[1]),
        164 => (0, a[0], a[1], 0),
        _ => (a[0] as i32, a[1], a[2], a[3]),
    };
    if !is_self(pid) {
        return prlimit_other(pid, res, new, old);
    }
    if res as usize >= RLIM_NLIMITS {
        return crate::sys::process::prlimit(261, [0, res, new, old, 0, 0]);
    }
    // SAFETY: guest struct rlimit64.
    let new = if new != 0 {
        Some(user_read!(new, [u64; 2]))
    } else {
        None
    };
    let may_raise = read(|id| id.capable(CAP_SYS_RESOURCE));
    match own_rlimit(res as u32, new, may_raise) {
        Ok(current) => {
            if old != 0 {
                // SAFETY: guest struct rlimit64.
                user_write!(old, [u64; 2], current);
            }
            0
        }
        Err(e) => e,
    }
}

/// `do_prlimit` on this process, for itself or for another that may
/// (`ptrace`'s agent): limit `res` before `new` is set. Raising the hard
/// limit takes the caller's CAP_SYS_RESOURCE, `may_raise`.
pub fn own_rlimit(res: u32, new: Option<[u64; 2]>, may_raise: bool) -> Result<[u64; 2], i64> {
    if res as usize >= RLIM_NLIMITS {
        return Err(-(EINVAL as i64));
    }
    let current = read(|id| recorded_rlimit(id, res))?;
    let res = res as usize;
    if let Some([soft, hard]) = new {
        if soft > hard {
            return Err(-(EINVAL as i64));
        }
        if hard > current[1] && !may_raise {
            return Err(-(EPERM as i64));
        }
        with(|id| id.rlimits[res] = Some((soft, hard)));
        // Host limits would count runtime memory and descriptors, and
        // prevent importing shared slots allocated by a different caller.
        if !matches!(res, RLIMIT_DATA | RLIMIT_NOFILE | 8 | RLIMIT_AS) {
            let l = [soft, hard];
            crate::sys::process::prlimit(261, [0, res as u64, l.as_ptr() as u64, 0, 0, 0]);
        }
    }
    Ok(current)
}

/// Limit `res` as `id` records it, else the host's.
fn recorded_rlimit(id: &Identity, res: u32) -> Result<[u64; 2], i64> {
    if let Some((soft, hard)) = id.rlimits[res as usize] {
        return Ok([soft, hard]);
    }
    let mut l = [0u64; 2];
    let r = crate::sys::process::prlimit(261, [0, res as u64, 0, l.as_mut_ptr() as u64, 0, 0]);
    if r < 0 { Err(r) } else { Ok(l) }
}

/// Process `pid`'s limit `res`, for `/proc/<pid>/limits`.
pub fn rlimit_of(pid: i32, res: u32) -> Result<[u64; 2], i64> {
    if is_self(pid) {
        return own_rlimit(res, None, false);
    }
    recorded_rlimit(&target(pid), res)
}

/// prlimit64 on another process of the namespace, with
/// `check_prlimit_permission`: its limits as its table entry records them.
/// Darwin changes a process's limits only from inside it, so a new limit
/// is set by the process itself, through its agent ([`own_rlimit`]).
fn prlimit_other(pid: i32, res: u64, new: u64, old: u64) -> i64 {
    let pid = match crate::sys::pidns::syscall_pid(pid) {
        Ok(pid) => pid,
        Err(error) => return error,
    };
    if let Err(e) = crate::sys::pidns::check(pid) {
        return e;
    }
    let t = target(pid);
    if !may_prlimit(&t) {
        return -(EPERM as i64);
    }
    if res as usize >= RLIM_NLIMITS {
        return -(EINVAL as i64);
    }
    if new != 0 {
        // SAFETY: guest struct rlimit64.
        let new = user_read!(new, [u64; 2]);
        let may_raise = read(|id| id.capable(CAP_SYS_RESOURCE));
        return match crate::sys::ptrace::remote_rlimit(pid, res as u32, new, may_raise) {
            Ok(limit) => {
                if old != 0 {
                    // SAFETY: guest struct rlimit64.
                    user_write!(old, [u64; 2], limit);
                }
                0
            }
            Err(e) => e,
        };
    }
    if old != 0 {
        let limit = match recorded_rlimit(&t, res as u32) {
            Ok(limit) => limit,
            Err(e) => return e,
        };
        // SAFETY: guest struct rlimit64.
        user_write!(old, [u64; 2], limit);
    }
    0
}

pub(super) const PRIO_PROCESS: u64 = 0;

pub(super) const PRIO_PGRP: u64 = 1;

pub(super) const PRIO_USER: u64 = 2;
