//! Epolls that watch epolls: `ep_loop_check` refuses a loop, or a chain of
//! more than five. Darwin's own check is of a level each kqueue keeps for
//! good (`filt_kqueue`): it would let some loops through, and refuses a
//! kqueue whose level is above its watcher's, unless that watches and is
//! watched by none so far, whatever the tree ([`add_raised`]).
//! And the poll of one (`ep_eventpoll_poll`), which Darwin answers from the
//! knotes that fired since the kqueue was last read.

use super::ctl::{armed, polled, signal_interests, wake};
use super::interest::{apply, fired, kev};
use super::waiting::ready;
use super::*;
use crate::sys::shared_files;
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
/// whose readiness is gone sleeps, any other fires again. `asked` are the
/// epolls other processes find ready.
pub(in crate::sys) fn readable(epfd: i32, ep: &Epoll, fired: bool, asked: &[u64]) -> bool {
    asked.contains(&ep.id)
        || polled(ep, Some(asked)).0
        || fired && look(epfd, ep, None).unwrap_or(true)
}

/// [`readable`] of a shared epoll, for the process in whose transaction it
/// is.
pub(in crate::sys) fn peek(epfd: i32) -> Result<bool, errno::Errno> {
    let ep = epoll_of(epfd).map_err(|e| -e as i32)?;
    Ok(polled(&ep, None).0 || read(epfd, &ep, Some(&mut Held::default()))?)
}

/// [`readable`] of an epoll that fired, looked at through the interest `i`
/// of another in `held`. The look queues an edge of `i` again if it finds
/// something, so an edge-triggered `i` only takes it to find nothing.
pub(super) fn watched_readable(epfd: i32, ep: &Epoll, i: &Interest, held: Option<&Held>) -> bool {
    if polled(ep, None).0 {
        return true;
    }
    if i.events & EPOLLET != 0 {
        // Not looked at, it stays fired, and no later event is an edge.
        return polls_ready(ep) || look(epfd, ep, held).unwrap_or(true);
    }
    look(epfd, ep, held).unwrap_or_else(|_| polls_ready(ep))
}

/// Whether an interest of `ep` polls ready, its edges reported before among
/// them, without reading the kqueue.
fn polls_ready(ep: &Epoll) -> bool {
    let mut fds = Vec::new();
    for (fd, i) in armed(ep) {
        if let Some(Kind::Epoll(child)) = fdtab::get(fd) {
            if i.events & (EPOLLIN | EPOLLRDNORM) != 0 && polls_ready(&child) {
                return true;
            }
        } else {
            // POLL* and EPOLL* are the same bits.
            fds.push((fd, i.events as i16));
        }
    }
    let ptys = ep.ptys.lock().unwrap();
    fds.extend(
        ptys.iter()
            .filter(|pty| !pty.interest.disabled)
            .map(|pty| (pty.fd, pty.interest.events as i16)),
    );
    drop(ptys);
    let mut fds: Vec<_> = fds
        .into_iter()
        .map(|(fd, events)| libc::pollfd {
            fd,
            events,
            revents: 0,
        })
        .collect();
    let now = [0i64; 2];
    crate::sys::poll::ppoll([
        fds.as_mut_ptr() as u64,
        fds.len() as u64,
        now.as_ptr() as u64,
        0,
        0,
        0,
    ]) != 0
}

/// Reads what fired in `ep` and looks at it again, in the transaction of an
/// epoll shared with another process. EBUSY if another holds that one and
/// this look is made in some already: the other may wait for those, or for
/// this process to answer.
fn look(epfd: i32, ep: &Epoll, held: Option<&Held>) -> Result<bool, errno::Errno> {
    let wait = held.is_none();
    let txn = match ep.group.get() {
        Some(group) => Some(group.enter(wait)?),
        None if held.is_some_and(|held| held.table) => None,
        None => shared_files::enter(false, wait)?,
    };
    let mut inner = txn.as_ref().map(Held::in_transaction);
    if let Some(held) = held {
        inner.get_or_insert_default().table |= held.table;
    }
    read(epfd, ep, inner.as_mut())
}

/// [`look`] in the transactions `held`.
fn read(epfd: i32, ep: &Epoll, held: Option<&mut Held>) -> Result<bool, errno::Errno> {
    // A read and a write knote for each interest, three for a pty, a wake
    // and the kernel log's.
    let room = 2 * ep.interest.lock().unwrap().len() + 3 * ep.ptys.lock().unwrap().len() + 2;
    let kevs = fired(epfd, room)?;
    let (_, rearm, left) = ready(ep, &kevs, 0, &signal_interests(ep), &[], &[], held);
    // Neither belongs to an interest: they wake the waits on `ep`.
    if ep.waiting.load(Ordering::SeqCst) > 0
        && kevs
            .iter()
            .any(|k| matches!(k.filter, libc::EVFILT_USER | libc::EVFILT_VNODE))
    {
        wake(epfd);
    }
    Ok(apply(epfd, &rearm) < 0 || left)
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
