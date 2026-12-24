//! Epolls that watch epolls: `ep_loop_check` refuses a loop, or a chain of
//! more than five. Darwin's own check, of a level each kqueue keeps for
//! good, would let some loops through and refuses some trees with EINVAL.
//! And the poll of one (`ep_eventpoll_poll`), which Darwin answers from the
//! knotes that fired since the kqueue was last read.

use super::ctl::{polled, signal_interests, wake};
use super::interest::apply;
use super::waiting::ready;
use super::*;

const MAX_NESTS: usize = 4;

/// Whether adding `to` to `ep` would close a loop or nest too deep.
pub(super) fn too_deep(ep: &Epoll, to: &Epoll) -> bool {
    let below = depth(to, ep);
    below > MAX_NESTS || below + 1 + height(ep, &all()) > MAX_NESTS
}

/// Whether a poll of `ep`, on `epfd`, finds an interest ready in the calling
/// thread's context, its kqueue having `fired` or not. What fired is read
/// and looked at again, which leaves the interests as they were: a knote
/// whose readiness is gone sleeps, any other fires again. One shared with
/// another process is taken at its word, as reading it is a transaction,
/// which a caller may hold on another epoll.
pub(in crate::sys) fn readable(epfd: i32, ep: &Epoll, fired: bool) -> bool {
    if polled(ep).0 {
        return true;
    }
    if !fired || ep.group.get().is_some() || crate::sys::shared_files::active() {
        return fired;
    }
    // A read and a write knote for each interest, three for a pty, a wake
    // and the kernel log's.
    let room = 2 * ep.interest.lock().unwrap().len() + 3 * ep.ptys.lock().unwrap().len() + 2;
    let mut kevs: Vec<libc::kevent> = Vec::with_capacity(room);
    let zero = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: an output array with `room` free entries, of which the kernel
    // fills the first n.
    unsafe {
        let n = libc::kevent(
            epfd,
            std::ptr::null(),
            0,
            kevs.as_mut_ptr(),
            room as i32,
            &zero,
        );
        if n < 0 {
            return true;
        }
        kevs.set_len(n as usize);
    }
    let (_, rearm, left) = ready(ep, &kevs, 0, &signal_interests(ep), &[], &[], None);
    // Neither belongs to an interest: they wake the waits on `ep`.
    if ep.waiting.load(Ordering::SeqCst) > 0
        && kevs
            .iter()
            .any(|k| matches!(k.filter, libc::EVFILT_USER | libc::EVFILT_VNODE))
    {
        wake(epfd);
    }
    apply(epfd, &rearm) < 0 || left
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
