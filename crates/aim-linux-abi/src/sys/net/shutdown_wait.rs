//! Host waits on sockets whose shutdown the layer records because Darwin's
//! fails ([`super::shutdown`]). Nothing ends such a wait on the host, so its
//! thread publishes it, and the shutdown interrupts it (`sk_state_change`).
use super::{Sock, SocketState};
use crate::sys::thread::{self, Thread};
use std::sync::atomic::{AtomicU64, Ordering::SeqCst};
use std::time::{Duration, Instant};

/// The recorded shutdowns so far.
static SHUTDOWNS: AtomicU64 = AtomicU64::new(0);

/// A wait published in `Thread::shutdown_wait` until it is dropped: a
/// receive's socket address, or for a poll, odd, the [`SHUTDOWNS`] before it
/// looked at its sockets. Zero is none.
pub(in crate::sys) struct Wait(&'static Thread, u64);

/// The same for every description of the socket.
fn address(s: &Sock) -> u64 {
    std::ptr::from_ref::<SocketState>(s) as u64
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

    /// Before the check of its sockets that a poll waits after.
    pub(in crate::sys) fn poll() -> Option<Self> {
        Self::publish(SHUTDOWNS.load(SeqCst) << 1 | 1)
    }

    /// Whether a shutdown, and no signal of the guest's, interrupted a poll.
    pub(in crate::sys) fn poll_interrupted(&self) -> bool {
        self.1 >> 1 != SHUTDOWNS.load(SeqCst) && !crate::sys::signal::interrupted(self.0)
    }
}

impl Drop for Wait {
    fn drop(&mut self) {
        self.0.shutdown_wait.store(0, SeqCst);
    }
}

/// Ends the polls, and with `receive` the receives on `s`, that looked at
/// its shutdown before the one just recorded.
pub(super) fn wake(s: &Sock, receive: bool) {
    let recorded = SHUTDOWNS.fetch_add(1, SeqCst) + 1;
    let socket = address(s);
    let started = Instant::now();
    loop {
        let waiting = thread::with_table(|table| {
            let mut waiting = false;
            for th in table.values() {
                let wait = th.shutdown_wait.load(SeqCst);
                if wait & 1 == 1 && wait >> 1 < recorded || receive && wait == socket {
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
