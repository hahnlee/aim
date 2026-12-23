//! Actions, masks and waiting for signals.

use super::host::{forward, host_action};
use super::route::drain_external;
use super::*;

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

pub(super) fn valid(sig: u64) -> bool {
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
            crate::sys::signalfd::refresh();
        }
    }
    if oact != 0 {
        user_write!(oact, KSigaction, old);
    }
    0
}

pub(super) fn current() -> &'static Thread {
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
pub(in crate::sys) fn save_wait_mask(old: u64) {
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
        crate::sys::signalfd::refresh();
    }
    info
}

/// The signals pending for the process (`shared_pending`).
pub(in crate::sys) fn process_pending() -> u64 {
    process().set
}

/// The signals pending for `th`, its own and the process's, which a
/// signalfd poll in it reads (`signalfd_poll`).
pub(in crate::sys) fn pending_for(th: Option<&Thread>) -> u64 {
    th.map_or(0, |th| lock(&th.sig.pending).set) | process().set
}

/// A signal was sent to the process or one of its threads, or a signalfd's
/// mask changed here: signalfd readiness is brought up to date, and threads
/// waiting in [`read_signal`] read their mask and look again
/// (`signalfd_notify`, `do_signalfd4`).
pub(in crate::sys) fn wake_readers() {
    crate::sys::signalfd::notify();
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
pub(in crate::sys) fn read_signal(mask: impl Fn() -> u64, nonblock: bool) -> Result<Siginfo, i64> {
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
        if deadline.is_some_and(crate::sys::clock::Deadline::passed) {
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
