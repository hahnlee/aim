//! Edge-triggered receipts, consumed once among the processes that share a
//! queue.

use super::interest::{apply, changes, fired, guest_event, kev};
use super::*;

pub(in crate::sys) type ClearedEdges = Vec<(i32, Vec<(i32, i16)>)>;

// Snapshot under the spawn descriptor guard or after native peers pause.
// A private descriptor table still inherits the same epoll ready list.
pub(in crate::sys) fn save_edges(w: &mut crate::sys::fork_state::Writer) -> Result<(), i32> {
    save_edges_for(w, |_| true)
}

pub(in crate::sys) fn save_edges_for(
    w: &mut crate::sys::fork_state::Writer,
    include: impl Fn(i32) -> bool,
) -> Result<(), i32> {
    let cleared = cleared_edges(include)?;
    w.seq(cleared.iter(), |w, (epfd, edges)| {
        w.i32(*epfd);
        w.seq(edges.iter(), |w, &(slot, filter)| {
            w.i32(slot);
            w.i32(filter as i32);
        });
    });
    Ok(())
}

pub(in crate::sys) fn load_edges(r: &mut crate::sys::fork_state::Reader) -> ClearedEdges {
    r.seq(|r| (r.i32(), r.seq(|r| (r.i32(), r.i32() as i16))))
}

// Re-registering an EV_CLEAR filter in the child queues an event for
// every ready descriptor. A level that is ready but absent from the
// parent's pending list has already been consumed. Suppress only those
// initial notifications, keeping newly ready filters armed.
fn cleared_edges(include: impl Fn(i32) -> bool) -> Result<ClearedEdges, i32> {
    let mut cleared = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for (epfd, kind) in fdtab::fds_where(|k| matches!(k, Kind::Epoll(_))) {
        let Kind::Epoll(ep) = kind else {
            unreachable!()
        };
        if !include(epfd) || !fdtab::visible(epfd) || !seen.insert(Arc::as_ptr(&ep)) {
            continue;
        }
        let interests = ep.interest.lock().unwrap();
        let mut fds = Vec::new();
        for (&fd, i) in interests.iter() {
            if i.events & EPOLLET == 0
                || i.disabled
                || !i.current(fd)
                || !fdtab::visible(fd)
                || matches!(fdtab::get(fd), Some(Kind::Signal(_) | Kind::Bpf(_)))
            {
                continue;
            }
            let mut events = 0;
            if i.read_knote() {
                events |= libc::POLLIN;
            }
            if i.wants_write() {
                events |= libc::POLLOUT;
            }
            fds.push(libc::pollfd {
                fd,
                events,
                revents: 0,
            });
        }
        if fds.is_empty() {
            continue;
        }
        // SAFETY: a zero-time query of the current interest list.
        let n = crate::sys::poll::poll_events(&mut fds, 0, |_, fd| match fdtab::get(fd) {
            Some(Kind::Event(e)) => Some(e.writer()),
            _ => None,
        });
        if n < 0 {
            return Err(errno::last());
        }
        if n == 0 {
            continue;
        }
        let mut edges = std::collections::HashSet::new();
        for p in fds {
            for (bit, filter) in [
                (libc::POLLIN, libc::EVFILT_READ),
                (libc::POLLOUT, libc::EVFILT_WRITE),
            ] {
                if p.events & bit != 0
                    && p.revents & (bit | libc::POLLERR | libc::POLLHUP) != 0
                    && !(filter == libc::EVFILT_WRITE && full(p.fd))
                {
                    edges.insert((p.fd, filter));
                }
            }
        }
        if edges.is_empty() {
            continue;
        }
        let count = 2 * interests.len() + 3 * ep.ptys.lock().unwrap().len();
        let result = sweep(epfd, count, |key| {
            edges.remove(&key);
            false
        });
        if result < 0 {
            return Err(-result as i32);
        }
        if !edges.is_empty() {
            cleared.push((epfd, edges.into_iter().collect()));
        }
    }
    Ok(cleared)
}

/// Whether named FIFO `pipe`, host `fd`, has no room for a page, which its
/// EVFILT_WRITE knote fires without.
pub(super) fn fifo_full(pipe: crate::sys::poll::Pipe, fd: i32) -> bool {
    pipe.named && pipe.lacks(fd, crate::sys::poll::PIPE_BUF)
}

/// Whether `fd` is a pipe whose EVFILT_WRITE knote has yet to fire, though
/// Darwin's poll finds it writable.
fn full(fd: i32) -> bool {
    use crate::sys::poll::{PIPE_BUF, pipe};
    pipe(fd, fdtab::get(fd).as_ref()).is_some_and(|pipe| pipe.lacks(fd, PIPE_BUF))
}

pub(in crate::sys) fn restore_edges(cleared: &ClearedEdges) -> Result<(), i32> {
    for (epfd, edges) in cleared {
        let result = consume_edges(*epfd, edges);
        if result < 0 {
            return Err(-result as i32);
        }
    }
    Ok(())
}

// The shared table transaction excludes other consumers. EV_CLEAR is
// local to a kqueue, so drain the matching knotes here too. Only rearm
// filters actually retrieved: touching a dormant edge could replay it.
pub(in crate::sys) fn consume_edges(epfd: i32, edges: &[(i32, i16)]) -> i64 {
    if !fdtab::visible(epfd) {
        return -(EBADF as i64);
    }
    let ep = match epoll_of(epfd) {
        Ok(ep) => ep,
        Err(e) => return e,
    };
    let interests = ep.interest.lock().unwrap();
    if edges.iter().any(|(fd, filter)| {
        !matches!(*filter, libc::EVFILT_READ | libc::EVFILT_WRITE)
            || !interests
                .get(fd)
                .is_some_and(|i| i.current(*fd) && i.events & EPOLLET != 0 && !i.disabled)
    }) {
        return -(EINVAL as i64);
    }
    let count = 2 * interests.len() + 3 * ep.ptys.lock().unwrap().len();
    let consumed: std::collections::HashSet<_> = edges.iter().copied().collect();
    sweep(epfd, count, |key| consumed.contains(&key))
}

fn sweep(epfd: i32, count: usize, mut consume: impl FnMut((i32, i16)) -> bool) -> i64 {
    let pending = match fired(epfd, count) {
        Ok(pending) => pending,
        Err(error) => return -(error as i64),
    };
    let mut rearm = Vec::new();
    for k in pending {
        let k = guest_event(k);
        let key = (k.ident as i32, k.filter);
        if k.udata.is_null() && consume(key) {
            continue;
        }
        if k.flags & (libc::EV_CLEAR | libc::EV_DISPATCH) != 0 {
            let mut change = kev(key.0, key.1, libc::EV_ENABLE);
            change.udata = k.udata;
            rearm.push(change);
        }
    }
    apply(epfd, &rearm)
}

pub(in crate::sys) fn remote(epfd: i32, op: u64, fd: i32, raw: [u64; 2]) -> i64 {
    if !fdtab::visible(epfd) || !fdtab::visible(fd) {
        return -(EBADF as i64);
    }
    if op == 0 {
        let ep = match epoll_of(epfd) {
            Ok(ep) => ep,
            Err(e) => return e,
        };
        let mut entries = ep.interest.lock().unwrap();
        let Some(i) = entries.get_mut(&fd).filter(|i| i.current(fd)) else {
            return -(ENOENT as i64);
        };
        if i.events & EPOLLONESHOT == 0 || i.data != raw[1] {
            return -(EINVAL as i64);
        }
        if i.disabled {
            return 0;
        }
        let reap = ep.reaps.lock().unwrap();
        let disabled = Interest {
            disabled: true,
            ..*i
        };
        let r = apply(
            epfd,
            &changes(
                fd,
                reap.get(&fd).map(ReapAlias::fd),
                Some(i),
                Some(&disabled),
            ),
        );
        if r == 0 {
            *i = disabled;
        }
        return r;
    }
    control(epfd, op, fd, || Ok(raw))
}
