//! Room in the queue an AF_UNIX datagram socket sends to, which Linux's
//! `unix_dgram_poll` counts and Darwin does not: its poll finds the socket
//! writable while a datagram of its size is refused, or, for one full of
//! small datagrams, wakes nobody once the peer reads unless the peer is
//! connected back. A refused send is remembered here with what the queue
//! held, and polled until the peer has read from it.

use super::query_options::{SBI_CC, SOI_SO, socket_info_of};
use super::*;
use std::sync::atomic::AtomicU32;

/// A connected peer's queue that refused a datagram.
pub(super) struct Full {
    /// The bytes it held, None while the peer cannot be found.
    queued: Option<u32>,
    /// The process that last used the peer, and the peer's fd there.
    process: i32,
    at: Option<i32>,
    /// Read from since.
    room: bool,
    generation: u32,
}

/// What a peer's queue holds.
enum Queue {
    Holds(u32),
    /// The process that last used the peer has it no more, or not yet.
    Elsewhere,
}

/// The bytes queued at peer `address`, which process `pid` has on `at`.
fn queue(pid: i32, address: u64, at: &mut Option<i32>) -> Option<Queue> {
    let held = |fd: i32| {
        let info = socket_info_of(pid, fd)?;
        (info[SOI_SO..SOI_SO + 8] == address.to_ne_bytes())
            .then(|| u32::from_ne_bytes(info[SBI_CC..SBI_CC + 4].try_into().unwrap()))
    };
    if let Some(queued) = at.and_then(held) {
        return Some(Queue::Holds(queued));
    }
    let found = proc_table::descriptors(pid)
        .ok()?
        .into_iter()
        .filter(|fd| fd.proc_fdtype == libc::PROX_FDTYPE_SOCKET as u32)
        .find_map(|fd| Some((fd.proc_fd, held(fd.proc_fd)?)));
    *at = found.map(|(fd, _)| fd);
    Some(found.map_or(Queue::Elsewhere, |(_, queued)| Queue::Holds(queued)))
}

impl Full {
    /// The queue host socket `fd` sends to, to be recorded once a datagram
    /// is refused after this. None without a peer, or one that is not ours
    /// to ask about.
    pub(super) fn measure(fd: i32) -> Option<Self> {
        // Apart from the shutdown counts an interest is reported at too.
        static GENERATION: AtomicU32 = AtomicU32::new(1 << 31);
        let address = super::peer::address(fd);
        if address == 0 {
            return None;
        }
        let process = get_int(fd, 0, libc::LOCAL_PEERPID)?;
        let mut at = None;
        let queued = match queue(process, address, &mut at)? {
            Queue::Holds(queued) => Some(queued),
            Queue::Elsewhere => None,
        };
        Some(Self {
            queued,
            process,
            at,
            room: false,
            generation: GENERATION.fetch_add(1, Ordering::Relaxed),
        })
    }

    /// Whether the peer has read from the queue, or closed.
    fn read_from(&mut self, fd: i32) -> bool {
        let address = super::peer::address(fd);
        let Some(process) = get_int(fd, 0, libc::LOCAL_PEERPID).filter(|_| address != 0) else {
            return true;
        };
        if process != self.process {
            self.at = None;
        }
        match queue(process, address, &mut self.at) {
            Some(Queue::Holds(queued)) => {
                queued == 0 || self.queued.is_none_or(|before| queued < before)
            }
            // A receive makes its process the one that last used it.
            Some(Queue::Elsewhere) => process != self.process,
            None => true,
        }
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
