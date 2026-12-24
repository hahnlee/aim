//! Epolls that watch epolls: `ep_loop_check` refuses a loop, or a chain of
//! more than five. Darwin's own check, of a level each kqueue keeps for
//! good, would let some loops through and refuses some trees with EINVAL.

use super::*;

const MAX_NESTS: usize = 4;

/// Whether adding `to` to `ep` would close a loop or nest too deep.
pub(super) fn too_deep(ep: &Epoll, to: &Epoll) -> bool {
    let below = depth(to, ep);
    below > MAX_NESTS || below + 1 + height(ep, &all()) > MAX_NESTS
}

/// The epolls `ep` watches.
fn watched(ep: &Epoll) -> Vec<Arc<Epoll>> {
    let fds: Vec<i32> = ep
        .interest
        .lock()
        .unwrap()
        .iter()
        .filter(|(fd, i)| i.current(**fd))
        .map(|(fd, _)| *fd)
        .collect();
    fds.into_iter()
        .filter_map(|fd| match fdtab::get(fd) {
            Some(Kind::Epoll(child)) => Some(child),
            _ => None,
        })
        .collect()
}

/// How many epolls deep `ep` watches, past [`MAX_NESTS`] if `into` is one.
fn depth(ep: &Epoll, into: &Epoll) -> usize {
    watched(ep)
        .iter()
        .map(|child| {
            if child.id == into.id {
                MAX_NESTS + 1
            } else {
                1 + depth(child, into)
            }
        })
        .max()
        .unwrap_or(0)
}

/// Every epoll with the ids of those it watches.
fn all() -> Vec<(Arc<Epoll>, Vec<u64>)> {
    fdtab::fds_where(|kind| matches!(kind, Kind::Epoll(_)))
        .into_iter()
        .filter_map(|(_, kind)| match kind {
            Kind::Epoll(ep) => {
                let ids = watched(&ep).iter().map(|child| child.id).collect();
                Some((ep, ids))
            }
            _ => None,
        })
        .collect()
}

/// How many epolls up `ep` is watched, among `all`.
fn height(ep: &Epoll, all: &[(Arc<Epoll>, Vec<u64>)]) -> usize {
    all.iter()
        .filter(|(_, watched)| watched.contains(&ep.id))
        .map(|(parent, _)| 1 + height(parent, all))
        .max()
        .unwrap_or(0)
}
