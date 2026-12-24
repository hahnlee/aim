//! waitid(2).
//!
//! Darwin's waitid is not enough: it reports a stop, and consumes it, when
//! not asked for one, and gives another process for a continued child. What
//! ends children is Darwin's wait4, which keeps to its options and gives the
//! usage. A wait that must leave the event, or that is for no exit, is
//! waitid's, with each child looked at when it reports a stop not asked for.

use super::*;
use crate::errno::EAGAIN;
use std::time::Duration;

const LINUX_SIGCHLD: i32 = 17;
const LINUX_SIGCONT: i32 = 18;

/// The Linux `siginfo_t` fields `waitid` writes; zeros for no child.
fn put_wait_siginfo(out: u64, child: Option<Child>) -> Result<(), crate::errno::Errno> {
    let (signo, code, pid, uid, status) = match child {
        Some(child) => (
            LINUX_SIGCHLD,
            child.code.0,
            crate::sys::pidns::guest_pid(child.pid).unwrap_or(0),
            child.uid,
            child.code.1,
        ),
        None => (0, 0, 0, 0, 0),
    };
    // SAFETY: guest siginfo_t (128 bytes).
    {
        let p = out as *mut u8;
        user_write!(p, [i32; 3], [signo, 0, code]);
        user_write!(out + 16, [i32; 3], [pid, uid as i32, status]);
    }
    Ok(())
}

/// The Linux `si_code` and `si_status` of a Linux status word.
fn code_of(status: i32) -> (i32, i32) {
    match status & 0x7f {
        _ if status == 0xffff => (libc::CLD_CONTINUED, LINUX_SIGCONT),
        0x7f => (libc::CLD_STOPPED, status >> 8),
        0 => (libc::CLD_EXITED, status >> 8),
        signal if status & 0x80 != 0 => (libc::CLD_DUMPED, signal),
        signal => (libc::CLD_KILLED, signal),
    }
}

/// The children of this process, zombies too.
fn children() -> Result<Vec<i32>, i64> {
    let mut pids = vec![0i32; 64];
    loop {
        let size = std::mem::size_of_val(&pids[..]) as i32;
        // SAFETY: a buffer of ours, of its size.
        let n = unsafe { libc::proc_listchildpids(libc::getpid(), pids.as_mut_ptr().cast(), size) };
        if n < 0 {
            return Err(-(errno::last() as i64));
        }
        if (n as usize) < pids.len() {
            pids.truncate(n as usize);
            return Ok(pids);
        }
        pids.resize(pids.len() * 2, 0);
    }
}

/// The event of a wait for `(kind, id)` that is left in place, as host pid
/// and Darwin `si_code` and `si_status`. `options` are Darwin's. None: none
/// yet.
fn peek(kind: libc::idtype_t, id: u32, options: i32) -> Result<Option<(i32, i32, i32)>, i64> {
    let nohang = options & libc::WNOHANG != 0;
    let look = |kind, id, options: i32| {
        // SAFETY: local siginfo.
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        let r = wait_child(options & libc::WNOHANG != 0, || {
            // SAFETY: local siginfo.
            unsafe { blocking::waitid(kind, id, &mut info, options | libc::WNOWAIT) }
        });
        if r < 0 {
            return Err(r as i64);
        }
        Ok((info.si_pid != 0).then_some(info))
    };
    let wanted = |code| code != libc::CLD_STOPPED || options & libc::WSTOPPED != 0;
    let mut pause = Duration::from_millis(1);
    loop {
        let Some(info) = look(kind, id, options)? else {
            return Ok(None);
        };
        if wanted(info.si_code) {
            if kind == libc::P_PID {
                return Ok(Some((id as i32, info.si_code, info.si_status)));
            }
            if info.si_code != libc::CLD_CONTINUED {
                return Ok(Some((info.si_pid, info.si_code, info.si_status)));
            }
        }
        if kind != libc::P_PID {
            for child in children()? {
                // SAFETY: trivial.
                if kind == libc::P_PGID && unsafe { libc::getpgid(child) } != id as i32 {
                    continue;
                }
                // One that another thread reaped since is no child.
                if let Ok(Some(info)) = look(libc::P_PID, child as u32, options | libc::WNOHANG)
                    && wanted(info.si_code)
                {
                    return Ok(Some((child, info.si_code, info.si_status)));
                }
            }
        }
        if nohang {
            return Ok(None);
        }
        // Darwin would report the stop again at once.
        // SAFETY: no pollfds.
        let n = unsafe { blocking::poll(std::ptr::null_mut(), 0, pause.as_nanos() as i64) };
        if n < 0 && crate::sys::signal::due() {
            return Err(-(errno::EINTR as i64));
        }
        pause = (pause * 2).min(Duration::from_millis(16));
    }
}

/// An event that [`wait_event`] cannot give: one to leave in place, or a
/// wait for no exit.
fn other_event(kind: libc::idtype_t, id: u32, options: u64) -> Result<Option<Child>, i64> {
    let mut hopts = 0;
    for (l, d) in [
        (WNOHANG, libc::WNOHANG),
        (WEXITED, libc::WEXITED),
        (WUNTRACED, libc::WSTOPPED),
        (WCONTINUED, libc::WCONTINUED),
    ] {
        if options & l != 0 {
            hopts |= d;
        }
    }
    loop {
        let Some((pid, code, status)) = peek(kind, id, hopts)? else {
            return Ok(None);
        };
        let child = Child {
            pid,
            code: match code {
                libc::CLD_CONTINUED => (code, LINUX_SIGCONT),
                _ => child_info(pid, code, status),
            },
            uid: uid_of(pid),
        };
        if options & WNOWAIT != 0 {
            return Ok(Some(child));
        }
        // SAFETY: local siginfo.
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        // SAFETY: as above.
        let r = unsafe { libc::waitid(libc::P_PID, pid as u32, &mut info, hopts | libc::WNOHANG) };
        if r == 0 && info.si_code == code {
            return Ok(Some(child));
        }
        // Another thread took it, or the child went on.
    }
}

/// What waitid reports of a child: its host pid, the Linux `si_code` and
/// `si_status`, and its real uid in the guest's model.
struct Child {
    pid: i32,
    code: (i32, i32),
    uid: u32,
}

pub fn waitid(a: [u64; 6]) -> i64 {
    let (idtype, id, infop, options, rusage) = (a[0], a[1], a[2], a[3], a[4]);
    if options & !(WNOHANG | WUNTRACED | WEXITED | WCONTINUED | WNOWAIT | WNOTHREAD | WALL | WCLONE)
        != 0
        || options & (WUNTRACED | WEXITED | WCONTINUED) == 0
    {
        return -(EINVAL as i64);
    }
    let mut nohang = options & WNOHANG != 0;
    // A non-blocking pidfd whose process has nothing to report yet.
    let again = idtype == P_PIDFD && !nohang;
    let (htype, hid) = match idtype {
        P_ALL => (libc::P_ALL, 0),
        P_PID if (id as i32) > 0 => (
            libc::P_PID,
            match crate::sys::pidns::syscall_pid(id as i32) {
                Ok(pid) => pid as u32,
                Err(error) => return error,
            },
        ),
        P_PGID if (id as i32) >= 0 => (
            libc::P_PGID,
            if id == 0 {
                // SAFETY: trivial.
                unsafe { libc::getpgrp() as u32 }
            } else {
                match crate::sys::pidns::syscall_pid(id as i32) {
                    Ok(group) => group as u32,
                    Err(error) => return error,
                }
            },
        ),
        P_PIDFD => match pidfd_of(id as i32) {
            Some(pidfd) => {
                // The open file's O_NONBLOCK, as F_SETFL left it.
                nohang |= fdtab::nonblocking(id as i32);
                // A readable pidfd's process has exited, and Linux has made
                // it a zombie by then. Darwin posts NOTE_EXIT a moment
                // before the zombie can be waited for: wait that moment
                // out rather than find nothing.
                if nohang && options & WEXITED != 0 && pidfd_readable(id as i32) {
                    nohang = false;
                }
                (libc::P_PID, pidfd.pid as u32)
            }
            None => return -(EBADF as i64),
        },
        _ => return -(EINVAL as i64),
    };
    let options = if nohang {
        options | WNOHANG
    } else {
        options & !WNOHANG
    };
    // SAFETY: local buffer.
    let mut ru: libc::rusage = unsafe { std::mem::zeroed() };
    let found = if options & (WEXITED | WNOWAIT) == WEXITED {
        let pid = match htype {
            libc::P_ALL => -1,
            libc::P_PGID => -(hid as i32),
            _ => hid as i32,
        };
        wait_event(pid, options, &mut ru).map(|event| {
            event.map(|e| Child {
                pid: e.pid,
                code: code_of(e.status),
                uid: e.uid,
            })
        })
    } else {
        other_event(htype, hid, options)
    };
    let child = match found {
        Ok(child) => child,
        Err(error) => return error,
    };
    if child.is_none() && again {
        return -(EAGAIN as i64);
    }
    if rusage != 0 {
        user_try!(put_rusage(&ru, rusage));
    }
    if infop != 0 {
        user_try!(put_wait_siginfo(infop, child));
    }
    0
}
