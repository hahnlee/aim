//! Host waits on sockets that a recorded change is to end: a shutdown Darwin's
//! fails or does not tell a peer of ([`super::shutdown`]), or an error.
//! Nothing ends such a wait on the host, so its thread publishes it, and the
//! change interrupts it (`sk_state_change`, `sk_error_report`), in another
//! process by its signal router, which SIGINFO asks to look.
use super::query_options::SEND_SHUTDOWN;
use super::{Kind, Sock, SocketState, fdtab, received_shut};
use crate::sys::thread::{self, Thread};
use std::sync::atomic::{
    AtomicU64,
    Ordering::{Relaxed, SeqCst},
};
use std::time::{Duration, Instant};

/// The recorded changes so far.
static CHANGES: AtomicU64 = AtomicU64::new(0);

/// In a published wait: a poll's, or a send's.
const POLL: u64 = 1;
const SEND: u64 = 2;

/// A wait published in `Thread::shutdown_wait` until it is dropped: the
/// address of the state of a receive's or, with [`SEND`], a send's socket, or
/// for a poll, odd, the [`CHANGES`] before it looked at its sockets. Zero is
/// none.
pub(in crate::sys) struct Wait(&'static Thread, u64);

/// The same for every description of the socket.
fn address(s: &SocketState) -> u64 {
    std::ptr::from_ref(s) as u64
}

impl Wait {
    fn publish(value: u64) -> Option<Self> {
        let th = thread::current()?;
        th.shutdown_wait.store(value, SeqCst);
        Some(Self(th, value))
    }

    /// Before the check of `s`'s shutdown that a receive waits after.
    pub(super) fn receive(s: &Sock) -> Option<Self> {
        Self::publish(address(s))
    }

    /// Before the check of `s`'s shutdown that a send waits after.
    pub(super) fn send(s: &Sock) -> Option<Self> {
        Self::publish(address(s) | SEND)
    }

    /// Before the check of its sockets that a poll waits after.
    pub(in crate::sys) fn poll() -> Option<Self> {
        Self::publish(CHANGES.load(SeqCst) << 1 | POLL)
    }

    /// Whether a change, and no signal of the guest's, interrupted a poll.
    pub(in crate::sys) fn poll_interrupted(&self) -> bool {
        self.1 >> 1 != CHANGES.load(SeqCst) && !crate::sys::signal::interrupted(self.0)
    }

    /// Whether a shutdown for sending, and no signal of the guest's,
    /// interrupted a send on `s`.
    pub(super) fn send_interrupted(&self, s: &Sock) -> bool {
        s.shutdown.load(Relaxed) & SEND_SHUTDOWN != 0 && !crate::sys::signal::interrupted(self.0)
    }
}

impl Drop for Wait {
    fn drop(&mut self) {
        self.0.shutdown_wait.store(0, SeqCst);
    }
}

/// After a change of `state` is recorded: all that wait for it look again, in
/// the other processes that hold the socket, at host address `shared`, too.
pub(super) fn changed(state: &SocketState, shared: Option<u64>) {
    wake(state);
    let holders = shared.map(aim_storage::socket_inode::holders);
    let holders = holders.transpose().unwrap_or_else(|error| {
        crate::diag!("[shutdown] the holders of a changed socket: {error}");
        None
    });
    // SAFETY: getpid; SIGINFO, which a process without a router ignores.
    unsafe {
        let own = libc::getpid();
        for pid in holders.into_iter().flatten().filter(|&pid| pid != own) {
            libc::kill(pid, libc::SIGINFO);
        }
    }
}

/// Wakes those that wait here for what another process changed: whether
/// there was a change.
pub(in crate::sys) fn changed_elsewhere() -> bool {
    let mut changed = false;
    for (_, kind) in fdtab::fds_where(|kind| matches!(kind, Kind::Sock(_))) {
        let Kind::Sock(s) = kind else { continue };
        let word = s.shutdown.load(SeqCst);
        if s.state.seen.swap(word, SeqCst) != word {
            wake(&s);
            changed = true;
        }
    }
    changed
}

/// Ends the polls that looked at their sockets before the change of `state`
/// just recorded, and the receives and sends it ends.
fn wake(state: &SocketState) {
    crate::sys::epoll::wake_kept(state);
    let recorded = CHANGES.fetch_add(1, SeqCst) + 1;
    let receive = received_shut(state) || state.kept_error.load(Relaxed) != 0;
    let send = state.shutdown.load(Relaxed) & SEND_SHUTDOWN != 0;
    let socket = address(state);
    let started = Instant::now();
    loop {
        let waiting = thread::with_table(|table| {
            let mut waiting = false;
            for th in table.values() {
                let wait = th.shutdown_wait.load(SeqCst);
                if wait & POLL != 0 && wait >> 1 < recorded
                    || receive && wait == socket
                    || send && wait == socket | SEND
                {
                    th.raise_host_locked(crate::sys::signal::CARRIER);
                    waiting = true;
                }
            }
            waiting
        });
        if !waiting {
            return;
        }
        // The signal may have come before the host call it was to interrupt.
        // A stopped thread takes it once it runs again.
        if started.elapsed() > Duration::from_secs(1) {
            crate::diag!("[shutdown] a waiting thread did not acknowledge");
            return;
        }
        std::thread::sleep(Duration::from_micros(200));
    }
}
