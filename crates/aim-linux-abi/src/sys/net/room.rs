//! Room in the queue an AF_UNIX datagram socket sends to, which Linux's
//! `unix_dgram_poll` counts and Darwin does not: its poll finds the socket
//! writable while a datagram of its size is refused, or, for one full of
//! small datagrams, wakes nobody once the peer reads unless the peer is
//! connected back. A refused send is remembered here with what the queue
//! held, and polled until the peer has read from it.

use super::*;
use std::sync::atomic::AtomicU32;

/// A connected peer's queue that refused a datagram.
pub(super) struct Full {
    /// The bytes it held.
    queued: u32,
    /// Read from since.
    room: bool,
    generation: u32,
}

/// The bytes queued at the peer of host socket `fd`, None without one.
fn queued(fd: i32) -> Option<u32> {
    let address = super::peer::address(fd);
    if address == 0 {
        return None;
    }
    let queued = aim_storage::socket_inode::queued(address);
    queued.unwrap_or_else(|error| {
        crate::diag!("[linux-abi] the queue of socket {address:#x}: {error}");
        None
    })
}

impl Full {
    /// The queue host socket `fd` sends to, to be recorded once a datagram
    /// is refused after this. None without a peer.
    pub(super) fn measure(fd: i32) -> Option<Self> {
        // Apart from the shutdown counts an interest is reported at too.
        static GENERATION: AtomicU32 = AtomicU32::new(1 << 31);
        Some(Self {
            queued: queued(fd)?,
            room: false,
            generation: GENERATION.fetch_add(1, Ordering::Relaxed),
        })
    }

    /// Whether the peer has read from the queue, or closed.
    fn read_from(&self, fd: i32) -> bool {
        queued(fd).is_none_or(|queued| queued == 0 || queued < self.queued)
    }
}

/// Whether Darwin's poll finds `fd` writable, or anything else.
fn host_ready(fd: i32) -> bool {
    let mut poll = libc::pollfd {
        fd,
        events: libc::POLLOUT,
        revents: 0,
    };
    // SAFETY: one local pollfd, no wait.
    unsafe { libc::poll(&mut poll, 1, 0) != 0 }
}

/// Whether the queue that refused a datagram of `s`, host socket `fd`, is
/// still full, and a number that tells one refusal from the next. None
/// without a refusal since the last datagram sent.
pub(in crate::sys) fn full(s: &Sock, fd: i32) -> Option<(bool, u32)> {
    if !s.unix_datagram() {
        return None;
    }
    let mut full = s.full.lock().unwrap();
    if full.as_ref().is_none_or(|full| full.room) && !host_ready(fd) {
        // Full to Darwin too: looked at again after it is measured.
        let measured = Full::measure(fd);
        if !host_ready(fd) {
            *full = measured;
        }
    }
    let full = full.as_mut()?;
    full.room = full.room || full.read_from(fd);
    Some((!full.room, full.generation))
}
