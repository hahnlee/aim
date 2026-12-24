//! What only another process can find ready in a shared epoll: interests
//! whose fd this one has closed, or never had. `ep_eventpoll_poll` polls an
//! epoll's items whichever process looks, so a poll of one, and a wait on an
//! epoll that watches one, ask the others.

use super::ctl::{armed, needs_peer};
use super::*;
use crate::sys::ptrace::{EpollWake, epoll_peek};

/// The answers of the other processes, and their wakes to come.
#[derive(Default)]
pub(in crate::sys) struct Peers {
    /// The ids of the epolls another process finds ready.
    pub(in crate::sys) ready: Vec<u64>,
    pub(in crate::sys) wakes: Vec<EpollWake>,
}

impl Peers {
    /// Asks about `eps` and every epoll they watch, and to be woken for
    /// those not ready if this is to `wait`. In no transaction.
    pub(in crate::sys) fn ask<'a>(
        eps: impl IntoIterator<Item = &'a Arc<Epoll>>,
        wait: bool,
    ) -> Result<Self, errno::Errno> {
        let mut shared = Vec::new();
        for ep in eps {
            collect(ep, &mut shared);
        }
        let mut peers = Self::default();
        for ep in shared {
            let Some(group) = ep.group.get() else {
                continue;
            };
            let txn = group.begin()?;
            let (mut ready, mut wakes) = (false, Vec::new());
            txn.each(|pid| {
                if ready {
                    return Ok(());
                }
                ready = epoll_peek(pid, txn.queue_id())?;
                if !ready && wait {
                    wakes.push(EpollWake::arm(pid, txn.queue_id())?);
                }
                Ok(())
            })?;
            if ready {
                peers.ready.push(ep.id);
            } else {
                peers.wakes.append(&mut wakes);
            }
        }
        Ok(peers)
    }

    /// What a host poll waits for the wakes with.
    pub(in crate::sys) fn pollfds(&self) -> impl Iterator<Item = libc::pollfd> + '_ {
        self.wakes.iter().map(|wake| libc::pollfd {
            fd: wake.fd(),
            events: libc::POLLIN,
            revents: 0,
        })
    }
}

/// Whether `ep` is shared and has interests to ask another process about.
pub(super) fn asks(ep: &Epoll) -> bool {
    ep.group.get().is_some() && needs_peer(ep, &ep.interest.lock().unwrap())
}

fn collect(ep: &Arc<Epoll>, shared: &mut Vec<Arc<Epoll>>) {
    if asks(ep) && !shared.iter().any(|other| other.id == ep.id) {
        shared.push(ep.clone());
    }
    for child in children(ep) {
        collect(&child, shared);
    }
}

/// The epolls `ep` watches for reading.
pub(super) fn children(ep: &Epoll) -> Vec<Arc<Epoll>> {
    armed(ep)
        .into_iter()
        .filter(|(_, i)| i.events & (EPOLLIN | EPOLLRDNORM) != 0)
        .filter_map(|(fd, _)| match fdtab::get(fd) {
            Some(Kind::Epoll(child)) => Some(child),
            _ => None,
        })
        .collect()
}
