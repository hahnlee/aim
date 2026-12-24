//! Epolls that watch epolls: `ep_loop_check` refuses a loop, or a chain of
//! more than five. Darwin's own check is of a level each kqueue keeps for
//! good (`filt_kqueue`): it would let some loops through, and refuses a
//! kqueue whose level is above its watcher's, unless that watches and is
//! watched by none so far, whatever the tree ([`add_raised`]).
//! And the poll of one (`ep_eventpoll_poll`), which Darwin answers from the
//! knotes that fired since the kqueue was last read.

use super::ctl::{polled, signal_interests, wake};
use super::interest::{apply, kev};
use super::waiting::ready;
use super::*;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

const MAX_NESTS: usize = 4;

/// Whether adding `to` to `ep` would close a loop or nest too deep.
pub(super) fn too_deep(ep: &Epoll, to: &Epoll) -> bool {
    let below = depth(to, ep);
    below > MAX_NESTS || below + 1 + height(ep, &all()) > MAX_NESTS
}

/// Darwin's highest level (`MAX_NESTED_KQ`).
const MAX_LEVEL: usize = 10;

/// Apply `change`, which adds a kqueue to `kq` and was refused with EINVAL
/// for its level. Watching a kqueue of its own level raises that of `kq` by
/// one, so it is made to watch, for a moment, an empty one of each level
/// from the lowest up until the change is taken. EINVAL once the levels
/// run out, after nine reversals of one link.
pub(super) fn add_raised(kq: i32, change: &libc::kevent) -> Result<(), errno::Errno> {
    let mut step = empty_queue()?;
    for _ in 1..MAX_LEVEL {
        // One level above `step`, which this makes at least 1.
        let next = empty_queue()?;
        add(
            next.as_raw_fd(),
            &kev(step.as_raw_fd(), libc::EVFILT_READ, libc::EV_ADD),
        )?;
        let watch = |flags| add(kq, &kev(step.as_raw_fd(), libc::EVFILT_READ, flags));
        watch(libc::EV_ADD | libc::EV_DISABLE)?;
        watch(libc::EV_DELETE)?;
        match add(kq, change) {
            Err(EINVAL) => step = next,
            result => return result,
        }
    }
    Err(EINVAL)
}

fn empty_queue() -> Result<OwnedFd, errno::Errno> {
    // SAFETY: a new kqueue of our own.
    unsafe {
        let kq = libc::kqueue();
        if kq < 0 {
            return Err(errno::last());
        }
        Ok(OwnedFd::from_raw_fd(kq))
    }
}

/// One change, without [`apply`]'s retry.
fn add(kq: i32, change: &libc::kevent) -> Result<(), errno::Errno> {
    let mut receipt = *change;
    // SAFETY: one change with EV_RECEIPT and room for its receipt.
    if unsafe { libc::kevent(kq, change, 1, &mut receipt, 1, std::ptr::null()) } < 0 {
        return Err(errno::last());
    }
    match receipt.data {
        0 => Ok(()),
        error => Err(errno::from_darwin(error as i32)),
    }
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
