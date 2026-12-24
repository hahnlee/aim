//! AF_UNIX datagram sockets polled for writing, whose peer may be full.

use super::*;
use crate::sys::fdtab::{Kind, Pinned};

/// Those of a poll set, as their index and the host events asked.
pub(super) struct Writers(Vec<(usize, i16)>);

impl Writers {
    pub(super) fn of(host: &[libc::pollfd], pins: &[Option<Pinned>]) -> Self {
        let writers = host.iter().zip(pins).enumerate().filter(|(_, (h, pin))| {
            h.events & libc::POLLOUT != 0
                && matches!(pin.as_ref().and_then(|pin| pin.kind()), Some(Kind::Sock(s)) if s.unix_datagram())
        });
        Self(writers.map(|(i, (h, _))| (i, h.events)).collect())
    }

    /// Whether there are any: their peers' reads wake no poll.
    pub(super) fn any(&self) -> bool {
        !self.0.is_empty()
    }

    /// Ask Darwin whether one is writable only while its peer has room.
    pub(super) fn ask(&self, host: &mut [libc::pollfd], pins: &[Option<Pinned>]) {
        for &(i, events) in &self.0 {
            let full = match pins[i].as_ref().and_then(|pin| pin.kind()) {
                Some(Kind::Sock(s)) => {
                    crate::sys::net::full(s, host[i].fd).is_some_and(|(full, _)| full)
                }
                _ => false,
            };
            host[i].events = if full {
                events & !(libc::POLLOUT | libc::POLLWRBAND)
            } else {
                events
            };
        }
    }
}
