//! `epoll_wait` and its variants.

use super::ctl::{
    WRITABLE, bits, kept_bits, kept_interests, needs_peer, poll_ns, polled_files, signal_interests,
    watched_signals,
};
use super::interest::{apply, changes, fired, guest_event, kev, pty_changes};
use super::peers::children;
use super::*;
use crate::sys::blocking;

// The waiter owns the group transaction. Only the agent that has the
// target needs a descriptor for it. Passing an extra fd would postpone EOF.
pub(in crate::sys) struct Delivery {
    pub fd: i32,
    pub bits: u32,
    pub data: u64,
    pub key: Target,
    pub oneshot: bool,
    pub filters: Vec<i16>,
}

pub(in crate::sys) fn take(epfd: i32, limit: usize) -> Result<Vec<Delivery>, i32> {
    let ep = epoll_of(epfd).map_err(|e| -e as i32)?;
    let count = 2 * ep.interest.lock().unwrap().len() + 3 * ep.ptys.lock().unwrap().len();
    if count == 0 {
        return Ok(Vec::new());
    }
    let kevs = fired(epfd, count)?;
    let mut held = Held::default();
    let (found, rearm, _) = ready(
        &ep,
        &kevs,
        limit,
        &signal_interests(&ep),
        &kept_interests(&ep),
        &polled_files(&ep, None).ready,
        Some(&mut held),
    );
    let result = apply(epfd, &rearm);
    if result < 0 {
        return Err(-result as i32);
    }
    found
        .into_iter()
        .map(|(fd, bits, data)| {
            let oneshot = ep
                .interest
                .lock()
                .unwrap()
                .get(&fd)
                .is_some_and(|i| i.disabled && i.events & EPOLLONESHOT != 0);
            Ok(Delivery {
                fd,
                bits,
                data,
                key: target(fd)?,
                oneshot,
                filters: held
                    .edges
                    .iter()
                    .filter_map(|&(slot, filter)| (slot == fd).then_some(filter))
                    .collect(),
            })
        })
        .collect()
}

fn take_from_peer(txn: &Transaction, epfd: i32, limit: i32) -> Result<Vec<(i32, u32, u64)>, i32> {
    let group = txn.queue_id();
    let mut found = Vec::new();
    txn.each(|owner| {
        if !found.is_empty() {
            return Ok(());
        }
        let events = crate::sys::ptrace::epoll_take(owner, group, limit)?;
        let edges = events
            .iter()
            .flat_map(|e| e.filters.iter().map(|&f| (e.fd, f, e.key)))
            .collect::<Vec<_>>();
        // A third member or the caller may have a copy of this knote.
        if !edges.is_empty() || events.iter().any(|e| e.oneshot) {
            let local = edges
                .iter()
                .filter_map(|&(fd, f, key)| peer_target(group, fd, key).map(|slot| (slot, f)))
                .collect::<Vec<_>>();
            if !local.is_empty() {
                let result = consume_edges(epfd, &local);
                if result < 0 {
                    return Err(-result as i32);
                }
            }
            for e in events.iter().filter(|e| e.oneshot) {
                if let Some(fd) = peer_target(group, e.fd, e.key) {
                    let result = remote(epfd, 0, fd, [0, e.data]);
                    if result < 0 {
                        return Err(-result as i32);
                    }
                }
            }
            txn.each(|peer| {
                if peer == owner {
                    return Ok(());
                }
                if !edges.is_empty() {
                    crate::sys::ptrace::send_edges(peer, group, epfd, &edges)?;
                }
                for e in events.iter().filter(|e| e.oneshot) {
                    crate::sys::ptrace::send_change(
                        peer,
                        group,
                        epfd,
                        0,
                        e.fd,
                        [0, e.data],
                        e.key,
                    )?;
                }
                Ok(())
            })?;
        }
        found.extend(events.into_iter().map(|e| (e.fd, e.bits, e.data)));
        Ok(())
    })?;
    Ok(found)
}

/// A wait in progress, which `control` wakes to look at a new FIFO.
struct Waiting<'a>(&'a Epoll);

impl<'a> Waiting<'a> {
    fn begin(ep: &'a Epoll) -> Self {
        ep.waiting.fetch_add(1, Ordering::SeqCst);
        Self(ep)
    }
}

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        self.0.waiting.fetch_sub(1, Ordering::SeqCst);
    }
}

pub(super) fn wait(
    epfd: i32,
    events: u64,
    maxevents: i32,
    timeout: Option<libc::timespec>,
    mask: u64,
) -> i64 {
    let mut ep = match epoll_of(epfd) {
        Ok(e) => e,
        Err(e) => return e,
    };
    if maxevents <= 0 || maxevents > i32::MAX / 16 {
        return -(EINVAL as i64);
    }
    if observes_sockets(&ep, &mut std::collections::HashSet::new()) {
        if let Err(error) = crate::sys::close_effects::observe_socket() {
            return -(error as i64);
        }
    }
    // Every pending knote at once (an interest has a read and a write
    // knote, a pty also its notification), so an fd's filters merge into
    // one event and the fds past `maxevents` are re-armed, not lost.
    let knotes = {
        let interests = ep.interest.lock().unwrap();
        needs_peer(&ep, &interests);
        2 * interests.len() + 3 * ep.ptys.lock().unwrap().len()
    };
    let fetch = knotes.max(maxevents as usize).min(i32::MAX as usize);
    let mut kevs: Vec<libc::kevent> = Vec::with_capacity(fetch);
    let deadline = timeout.map(|t| now_ns() + t.tv_sec * 1_000_000_000 + t.tv_nsec);
    let zero = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    let remaining = || {
        deadline.map(|d| {
            let ns = (d - now_ns()).max(0);
            libc::timespec {
                tv_sec: ns / 1_000_000_000,
                tv_nsec: ns % 1_000_000_000,
            }
        })
    };
    let mut mask = user_try!(crate::sys::poll::WaitMask::install(mask));
    let masked = mask.installed();
    let mut recheck = crate::sys::poll::Recheck::new();
    let out = loop {
        let left = remaining();
        let waiting = Waiting::begin(&ep);
        // The signalfd interests as of now, as another thread may have
        // changed them, or reported or disabled one, since the last wait.
        let signals = signal_interests(&ep);
        let kept = kept_interests(&ep);
        let mut polled = polled_files(&ep, None);
        let mut asked = None;
        let mut wakes = Vec::new();
        if polled.peers {
            let sleeps = poll_ns(left) != 0;
            let peers = user_try!(Peers::ask(&children(&ep), sleeps));
            polled = polled_files(&ep, Some(&peers.ready));
            // One found ready but not reported, at an edge, has no wake.
            polled.unwatched |= !peers.ready.is_empty();
            asked = Some(peers.ready);
            wakes = peers.wakes;
        }
        let mut wait = if kept.is_empty() && polled.ready.is_empty() {
            left
        } else {
            Some(zero)
        };
        let pending = poll_ns(wait) != 0 && mask.pending();
        if pending {
            wait = Some(zero);
        }
        // Until when to wait before looking at a FIFO's end again.
        let again = (polled.unwatched && poll_ns(wait) != 0).then(|| {
            let ns = recheck.next(poll_ns(wait));
            wait = Some(libc::timespec {
                tv_sec: 0,
                tv_nsec: ns,
            });
            ns
        });
        let watched = watched_signals(&ep);
        let nested = watched.len() > signals.len();
        let polling = if watched.is_empty() {
            None
        } else {
            match crate::sys::signalfd::Polling::begin(watched) {
                Ok(polling) => polling,
                Err(error) => return -(error as i64),
            }
        };
        // SAFETY: output array with capacity `fetch`.
        let mut fetch_events = |wait: Option<&libc::timespec>| unsafe {
            blocking::kevent(
                epfd,
                kevs.as_mut_ptr(),
                fetch as i32,
                wait.map_or(std::ptr::null(), |t| t as *const _),
            )
        };
        // Authorize subscriptions under the group lock, then release it
        // before sleeping. Zero-time queries take ready events directly.
        let peers = ep.remote.load(Ordering::Acquire)
            && user_try!(ep.group.get().map(|q| q.has_peers()).transpose()).unwrap_or(false);
        let mut ns = poll_ns(wait);
        if peers
            && ns != 0
            && let Some(txn) = user_try!(transaction(&ep))
        {
            user_try!(txn.each(|pid| {
                wakes.push(crate::sys::ptrace::EpollWake::arm(pid, txn.queue_id())?);
                Ok(())
            }));
            ns = again.unwrap_or_else(|| poll_ns(remaining()));
        }
        // With signalfds the wait is on the kqueue and the wake token, then
        // the kqueue is read without waiting.
        let peer = crate::sys::thread::current().filter(|_| {
            !masked
                && polling.is_none()
                && kept.is_empty()
                && polled.ready.is_empty()
                && wait.is_none_or(|t| t.tv_sec != 0 || t.tv_nsec != 0)
                && crate::sys::fork::native::enabled()
        });
        if let Some(th) = peer {
            th.fork_wait.start_poll();
        }
        // Wait for readability without consuming edges. Competing members
        // must take the table transaction before reading their local kqueue.
        let shared = ep.group.get().is_some() || crate::sys::shared_files::active();
        let (n, woke) = if !shared && polling.is_none() && wakes.is_empty() {
            let n = if ns == 0 {
                fetch_events(wait.as_ref())
            } else {
                crate::sys::thread::host_wait(|| fetch_events(wait.as_ref()))
            };
            (n, n != 0)
        } else {
            let mut fds = [
                libc::pollfd {
                    fd: epfd,
                    events: libc::POLLIN,
                    revents: 0,
                },
                libc::pollfd {
                    fd: -1,
                    events: libc::POLLIN,
                    revents: 0,
                },
            ];
            if let Some(polling) = &polling {
                polling.sync();
                fds[1].fd = polling.fd();
            }
            let count = 1 + polling.is_some() as usize;
            let mut extended;
            let fds = if wakes.is_empty() {
                &mut fds[..count]
            } else {
                extended = fds[..count].to_vec();
                extended.extend(wakes.iter().map(|wake| libc::pollfd {
                    fd: wake.fd(),
                    events: libc::POLLIN,
                    revents: 0,
                }));
                &mut extended[..]
            };
            // SAFETY: the slice owns all poll slots for this call.
            match unsafe { blocking::poll(fds.as_mut_ptr(), fds.len() as u32, ns) } {
                woke if woke <= 0 => (woke, woke != 0),
                _ if shared => (0, true),
                _ => (fetch_events(Some(&zero)), true),
            }
        };
        let err = errno::last();
        drop(waiting);
        drop(wakes);
        if let Some(th) = peer
            && th.fork_wait.end_poll()
        {
            // Never discard a retrieved edge or one-shot event.
            if n < 0 && err == errno::EINTR {
                drop((kevs, signals, kept, polled));
                ep = th.fork_wait.hold_resources(th, ep);
                if !crate::sys::signal::interrupted(th)
                    || again.is_some() && !polled_files(&ep, asked.as_deref()).ready.is_empty()
                {
                    kevs = Vec::with_capacity(fetch);
                    continue;
                }
                return -(err as i64);
            }
            th.fork_wait.cancel_poll();
        }
        if n < 0 {
            // ep_poll looks at the files again before a signal, which also
            // ends a look at what was found ready before it.
            if err == errno::EINTR
                && !(kept.is_empty() && polled_files(&ep, asked.as_deref()).ready.is_empty())
            {
                continue;
            }
            // The wait's mask blocks what interrupted the host call.
            if err == errno::EINTR && masked && !mask.pending() {
                continue;
            }
            return mask.finish_error(-(err as i64));
        }
        // A subscription timeout needs no final RPC. A zero-time query
        // still has to inspect the peer even if no local knote fired.
        if !woke && ns > 0 && peers && again.is_none() {
            break Vec::new();
        }
        let txn = user_try!(transaction(&ep));
        // Alternate the first queue examined so a continuously readable
        // local level cannot starve a remote edge when maxevents is one.
        let remote_first = peers && ep.turn.fetch_add(1, Ordering::Relaxed) % 2 == 1;
        if remote_first && let Some(txn) = &txn {
            let found = user_try!(take_from_peer(txn, epfd, maxevents));
            if !found.is_empty() {
                break found;
            }
        }
        if shared && woke {
            kevs = user_try!(fired(epfd, fetch));
        } else {
            // SAFETY: the kernel filled n entries.
            unsafe { kevs.set_len(n as usize) };
        }
        // The signal that woke the wait may also have fired the knote of
        // the epoll that watches it: one edge.
        if nested && woke {
            polled = polled_files(&ep, asked.as_deref());
        }
        let mut held = txn.as_ref().map(Held::in_transaction);
        let (mut found, rearm, _) = ready(
            &ep,
            &kevs,
            maxevents as usize,
            &signals,
            &kept,
            &polled.ready,
            held.as_mut(),
        );
        let result = apply(epfd, &rearm);
        if result < 0 {
            return result;
        }
        if let (Some(txn), Some(Held { edges, .. })) = (txn, held) {
            if !edges.is_empty() {
                user_try!(txn.each(|peer| crate::sys::ptrace::epoll_edges(
                    peer,
                    txn.queue_id(),
                    epfd,
                    &edges
                )));
            }
            for &(fd, _, data) in &found {
                if ep
                    .interest
                    .lock()
                    .unwrap()
                    .get(&fd)
                    .is_some_and(|i| i.disabled && i.events & EPOLLONESHOT != 0)
                {
                    user_try!(txn.each(|peer| crate::sys::ptrace::epoll_change(
                        peer,
                        txn.queue_id(),
                        epfd,
                        0,
                        fd,
                        [0, data]
                    )));
                }
            }
            if peers && !remote_first && found.is_empty() {
                found = user_try!(take_from_peer(&txn, epfd, maxevents));
            }
        }
        if pending && found.is_empty() {
            return mask.finish_error(-(errno::EINTR as i64));
        }
        // An inotify fd that woke the wait with nothing to read, or an
        // unconnected socket another waiter reported or a change removed
        // since it was found: wait on.
        if !found.is_empty()
            || !woke && kept.is_empty() && polled.ready.is_empty() && again.is_none()
            || left.is_some_and(|t| t.tv_sec == 0 && t.tv_nsec == 0)
        {
            break found;
        }
    };
    for (n, (_, b, data)) in out.iter().enumerate() {
        // SAFETY: guest array of `maxevents` 16-byte struct epoll_event.
        user_write!(events + n as u64 * 16, [u64; 2], [*b as u64, *data]);
    }
    trace_wait(epfd, &kevs, &out);
    out.len() as i64
}

fn now_ns() -> i64 {
    crate::sys::clock::Base::Monotonic.now() as i64
}

/// The ready interests among `kevs` as (fd, events, data), at most
/// `limit` of them with each fd's filters in one event, as epoll's ready
/// list gives them; and the changes that disable the other filter of the
/// one-shot ones and re-arm the fds past `limit`, which stay ready for the
/// next wait as on Linux (a retrieved edge-triggered or dispatched knote
/// would otherwise not fire again), and the one-shot ones whose readiness
/// was stale, which `ep_item_poll` leaves armed. In a transaction, `held`
/// gets the edges it reports. The `signals` interests
/// are read as the waiter reads them, whether their socket fired or not,
/// the `unconnected` ones as `tcp_poll` reports them, and the `polled` ones as
/// their poll does. The last value is whether any was left past `limit`.
pub(super) fn ready(
    ep: &Epoll,
    kevs: &[libc::kevent],
    limit: usize,
    signals: &[(i32, Arc<crate::sys::signalfd::SignalFd>, u64)],
    kept: &[(i32, crate::sys::net::Kept)],
    polled: &[(i32, u32, u64)],
    mut held: Option<&mut Held>,
) -> (Vec<(i32, u32, u64)>, Vec<libc::kevent>, bool) {
    let idle = idle_epolls(ep, kevs, held.as_deref());
    let mut left = false;
    let mut out: Vec<(i32, u32, u64)> = Vec::with_capacity(kevs.len().min(limit));
    let mut rearm = Vec::new();
    let mut rearmed = Vec::new();
    // Closed after the locks.
    let mut retired = Vec::new();
    let mut interest = ep.interest.lock().unwrap();
    let mut reaps = ep.reaps.lock().unwrap();
    // `ep_send_events` moves a level-triggered event it reports to the end
    // of the ready list, behind those there was no room for.
    let next = ep.next.swap(-1, Ordering::Relaxed);
    let first = kevs
        .iter()
        .position(|k| k.ident as i32 == next)
        .unwrap_or(0);
    for raw in kevs[first..].iter().chain(&kevs[..first]) {
        let k = &guest_event(*raw);
        if !k.udata.is_null() {
            continue;
        }
        let ident = k.ident as i32;
        // A pidfd's knote, or its interest's alias of its reap watch.
        let (fd, reap) = if interest.contains_key(&ident) {
            (ident, false)
        } else {
            let owner = reaps
                .iter()
                .find(|(_, alias)| alias.fd() == ident)
                .map(|(&fd, alias)| (fd, alias.current(fd)));
            match owner {
                Some((fd, true)) => (fd, true),
                // The pidfd's fd was closed, dropping its own knote, while
                // a dup keeps the watch open: closing the alias drops this
                // one.
                Some((fd, false)) => {
                    retired.extend(reaps.remove(&fd));
                    continue;
                }
                None => continue,
            }
        };
        let Some(i) = interest.get_mut(&fd) else {
            continue;
        };
        let fired = if !reap {
            bits(k, i)
        } else if crate::sys::wait::pidfd_reaped(fd) {
            // pidfd_poll: a reaped process's pidfd is readable and hung up.
            EPOLLHUP | i.events & (EPOLLIN | EPOLLRDNORM)
        } else {
            // The pidfd was closed, which dropped its own knote.
            rearm.push(kev(ident, k.filter, libc::EV_DELETE));
            continue;
        };
        let mut b = fired;
        if b & EPOLLIN != 0 && crate::sys::inotify::readable(fd) == Some(false) {
            b &= !(EPOLLIN | EPOLLRDNORM);
        }
        if signals.iter().any(|signal| signal.0 == fd) || idle.contains(&fd) {
            b = 0;
        }
        if k.filter == libc::EVFILT_WRITE
            && b & WRITABLE != 0
            && match fdtab::get(fd) {
                Some(Kind::Sock(s)) => crate::sys::net::full(&s, fd).is_some_and(|(full, _)| full),
                Some(_) => false,
                None => {
                    crate::sys::poll::pipe(fd, None).is_some_and(|p| super::edges::fifo_full(p, fd))
                }
            }
        {
            b &= !WRITABLE;
            // Any but an edge would fire on.
            if b == 0 && i.stalled {
                rearm.push(kev(ident, k.filter, libc::EV_DISABLE));
                continue;
            }
        }
        if b == 0 {
            // A dispatched knote that fired for nothing (a hangup-only one
            // on a full buffer, an AF_UNIX datagram peer's close) waits on.
            if i.events & EPOLLONESHOT != 0 && !i.disabled {
                rearm.push(kev(ident, k.filter, libc::EV_ENABLE));
            }
            continue;
        }
        let space = out.len() < limit;
        let previous = out.iter_mut().find(|e| e.0 == fd);
        // Only report a filter when this wait actually delivers its bits.
        // Filters beyond maxevents stay armed in every member.
        if !reap
            && !i.disabled
            && i.events & (EPOLLET | EPOLLONESHOT) == EPOLLET
            && (previous.is_some() || space)
            && let Some(held) = held.as_mut()
        {
            held.edges.push((fd, k.filter));
        }
        // Both filters of a one-shot can fire in this batch. Merge them
        // before discarding stale events already delivered by a peer.
        if let Some(e) = previous {
            e.1 |= b;
            continue;
        }
        if i.disabled {
            continue;
        }
        if out.len() == limit {
            if !left {
                ep.next.store(ident, Ordering::Relaxed);
            }
            left = true;
            if !rearmed.contains(&fd) {
                rearmed.push(fd);
                rearm.extend(changes(
                    fd,
                    reaps.get(&fd).map(ReapAlias::fd),
                    None,
                    Some(i),
                ));
            }
            continue;
        }
        if i.events & EPOLLONESHOT != 0 {
            i.disabled = true;
            let other = if k.filter == libc::EVFILT_READ {
                libc::EVFILT_WRITE
            } else {
                libc::EVFILT_READ
            };
            if (other == libc::EVFILT_READ && i.wants_read())
                || (other == libc::EVFILT_WRITE && i.wants_write())
            {
                rearm.push(kev(fd, other, libc::EV_DISABLE));
            }
            if reap {
                if i.wants_read() {
                    rearm.push(kev(fd, libc::EVFILT_READ, libc::EV_DISABLE));
                }
            } else if let Some(reap) = reaps.get(&fd) {
                rearm.push(kev(reap.fd(), libc::EVFILT_READ, libc::EV_DISABLE));
            }
        } else if i.hangup_only() && i.events & EPOLLET == 0 {
            rearm.extend(changes(
                fd,
                reaps.get(&fd).map(ReapAlias::fd),
                None,
                Some(i),
            ));
        }
        out.push((fd, b, i.data));
    }
    // `signalfd_poll` in the waiter's context, which also drops a token a
    // mask another process changed made stale.
    for (fd, description, _) in signals {
        let Some(i) = interest.get_mut(fd) else {
            continue;
        };
        let notified = crate::sys::signalfd::notified();
        if i.disabled
            || i.events & EPOLLET != 0 && notified <= i.seen
            || out.len() == limit
            || !crate::sys::signalfd::ready(description)
        {
            continue;
        }
        i.seen = notified;
        if i.events & EPOLLONESHOT != 0 {
            i.disabled = true;
            rearm.push(kev(*fd, libc::EVFILT_READ, libc::EV_DISABLE));
        }
        out.push((*fd, EPOLLIN, i.data));
    }
    for (fd, kept) in kept {
        let fd = *fd;
        let Some(i) = interest.get_mut(&fd) else {
            continue;
        };
        let b = kept_bits(kept, i);
        if let Some(e) = out.iter_mut().find(|e| e.0 == fd) {
            e.1 |= b;
            continue;
        }
        // Read again under the lock: another waiter may have reported it.
        if b == 0 || i.disabled || i.edge_reported(kept.generation.into()) || out.len() == limit {
            continue;
        }
        i.reported = Some(kept.generation.into());
        if i.events & EPOLLONESHOT != 0 {
            i.disabled = true;
            rearm.extend(changes(fd, None, None, Some(&*i)));
        }
        out.push((fd, b, i.data));
    }
    for &(fd, b, at) in polled {
        let Some(i) = interest.get_mut(&fd) else {
            continue;
        };
        if i.stalled && out.len() < limit {
            i.stalled = false;
            // Added again, as Darwin looks at a knote only for an event.
            rearm.extend(changes(fd, None, None, Some(&*i)));
        }
        if let Some(e) = out.iter_mut().find(|e| e.0 == fd) {
            e.1 |= b;
            i.reported = Some(at);
            continue;
        }
        // Read again under the lock: another waiter may have reported it.
        if i.disabled || i.edge_reported(at) || out.len() == limit {
            continue;
        }
        i.reported = Some(at);
        if i.events & EPOLLONESHOT != 0 {
            i.disabled = true;
            rearm.extend(changes(fd, None, None, Some(&*i)));
        }
        out.push((fd, b, i.data));
    }
    drop(interest);
    // `ep_send_events` polls what it reports anew: an error a socket kept,
    // which wakes no edge of its own, comes with any other event.
    for (fd, b, _) in &mut out {
        if matches!(fdtab::get(*fd), Some(Kind::Sock(s)) if s.keeps_error()) {
            *b |= EPOLLERR;
        }
    }
    use std::os::fd::AsRawFd;
    let mut retired = Vec::new();
    let mut ptys = ep.ptys.lock().unwrap();
    for index in (0..ptys.len()).rev() {
        if ptys[index].watch.observation.status.retired() {
            retired.push(ptys.remove(index));
            continue;
        }
        let pty = &mut ptys[index];
        if pty.interest.disabled {
            continue;
        }
        let data = pty.watch.observation.data().as_raw_fd();
        let notification = pty
            .watch
            .observation
            .notification()
            .map(|fd| fd.as_raw_fd());
        let mut bits = 0;
        let mut hit = false;
        for event in kevs {
            if event.udata as u64 != pty.tag {
                continue;
            }
            if event.ident as i32 == data {
                hit = true;
                bits |= super::ctl::bits(event, &pty.interest);
            } else if Some(event.ident as i32) == notification {
                hit = true;
            }
        }
        if !hit {
            continue;
        }
        if pty.watch.observation.status.hangup() {
            bits |= EPOLLHUP;
            if pty.watch.side == aim_storage::pty_owner::Side::Slave {
                bits |= (EPOLLIN | EPOLLOUT) & pty.interest.events | EPOLLERR;
            }
        }
        if bits == 0 {
            continue;
        }
        if out.len() == limit {
            left = true;
            rearm.extend(pty_changes(&pty.watch, pty.tag, None, Some(&pty.interest)));
            continue;
        }
        if pty.interest.events & EPOLLONESHOT != 0 {
            pty.interest.disabled = true;
            rearm.extend(pty_changes(
                &pty.watch,
                pty.tag,
                Some(&Interest {
                    disabled: false,
                    ..pty.interest
                }),
                Some(&pty.interest),
            ));
        }
        out.push((pty.fd, bits, pty.interest.data));
    }
    drop(ptys);
    drop(retired);
    (out, rearm, left)
}

/// The epolls among `kevs` with nothing ready for the calling thread. Before
/// `ready`'s locks, as a look closes what it retires.
fn idle_epolls(ep: &Epoll, kevs: &[libc::kevent], held: Option<&Held>) -> Vec<i32> {
    kevs.iter()
        .filter(|k| k.filter == libc::EVFILT_READ && k.udata.is_null())
        .map(|k| k.ident as i32)
        .filter(|&fd| match fdtab::get(fd) {
            Some(Kind::Epoll(child)) => {
                let interest = ep.interest.lock().unwrap().get(&fd).copied();
                interest.is_some_and(|i| !super::nesting::watched_readable(fd, &child, &i, held))
            }
            _ => false,
        })
        .collect()
}

pub fn epoll_pwait(a: [u64; 6]) -> i64 {
    let timeout = (a[3] as i32 >= 0).then(|| {
        let ms = a[3] as i32 as i64;
        libc::timespec {
            tv_sec: ms / 1000,
            tv_nsec: (ms % 1000) * 1_000_000,
        }
    });
    wait(a[0] as i32, a[1], a[2] as i32, timeout, a[4])
}

pub fn epoll_pwait2(a: [u64; 6]) -> i64 {
    let timeout = if a[3] != 0 {
        // SAFETY: guest struct timespec.
        let t = user_read!(a[3], [i64; 2]);
        Some(libc::timespec {
            tv_sec: t[0],
            tv_nsec: t[1],
        })
    } else {
        None
    };
    if timeout.is_some_and(|t| t.tv_sec < 0 || !(0..1_000_000_000).contains(&t.tv_nsec)) {
        return -(EINVAL as i64);
    }
    wait(a[0] as i32, a[1], a[2] as i32, timeout, a[4])
}
