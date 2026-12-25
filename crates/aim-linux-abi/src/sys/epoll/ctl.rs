//! `epoll_ctl`.

use super::interest::{apply, changes, kev, pty_ctl};
use super::*;
use crate::sys::poll::devices;

pub(super) fn control(
    epfd: i32,
    op: u64,
    fd: i32,
    ev: impl FnOnce() -> Result<[u64; 2], i32>,
) -> i64 {
    let ep = match epoll_of(epfd) {
        Ok(e) => e,
        Err(e) => return e,
    };
    if crate::sys::fs::is_path_fd(fd) {
        return -(EBADF as i64);
    }
    if let Some(Kind::Pty(description)) = fdtab::get(fd) {
        return pty_ctl(&ep, epfd, fd, op, ev, &description);
    }
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: fstat into a local buffer.
    if unsafe { libc::fstat(fd, &mut st) } < 0 {
        return -(EBADF as i64);
    }
    if fd == epfd {
        return -(EINVAL as i64);
    }
    let kind = fdtab::get(fd);
    // Only map descriptors implement bpf_map_poll.
    let map = matches!(kind, Some(Kind::Bpf(_))) && crate::sys::bpf::poll(fd).is_some();
    let polled = map || matches!(kind, Some(Kind::Kmsg(_)));
    if matches!(kind.as_ref(), Some(crate::sys::fdtab::Kind::ProcMem(_)))
        || !polled && crate::sys::control::shared(kind.as_ref())
        || !polled && matches!(kind, Some(Kind::Bpf(_)))
        || matches!(kind, Some(Kind::Memory(_) | Kind::Ashmem(_)))
        || !polled && matches!(st.st_mode & libc::S_IFMT, libc::S_IFREG | libc::S_IFDIR)
        || devices::always(fd, kind.as_ref()) == Some(devices::DEFAULT)
    {
        return -(EPERM as i64);
    }
    let new = if op != EPOLL_CTL_DEL {
        let raw = user_try!(ev());
        Some(Interest {
            generation: generation(fd),
            events: raw[0] as u32,
            data: raw[1],
            disabled: false,
            seen: 0,
            reported: None,
            stalled: false,
        })
    } else {
        None
    };
    // The flag's own rules precede the interest list's EEXIST and ENOENT;
    // refusing to modify an exclusive attachment needs the attachment.
    let epoll = matches!(kind, Some(Kind::Epoll(_)));
    if exclusive_invalid(op, new.as_ref(), None, epoll) {
        return -(EINVAL as i64);
    }
    // Held until the interest is in the list, for the next check to see.
    let mut nesting = None;
    if let Some(Kind::Epoll(target)) = &kind {
        // A dup of `epfd`.
        if target.id == ep.id {
            return -(EINVAL as i64);
        }
        if op == EPOLL_CTL_ADD {
            nesting = Some(fdtab::lifecycle());
            if super::nesting::too_deep(&ep, target) {
                return -(ELOOP as i64);
            }
        }
    }
    // Only the events the fd's Linux `_poll` can report are asked of its
    // knotes (`poll::reportable`): a timerfd's or signalfd's socket is
    // writable, and a kqueue takes no EVFILT_WRITE. Any other fd is also
    // watched for EPOLLERR and EPOLLHUP, as `ep_insert` and `ep_modify`
    // add them.
    let new = new.map(|mut n| {
        match crate::sys::poll::reportable(kind.as_ref()) {
            Some(events) => {
                n.events &= events as u32 | EPOLLEXCLUSIVE | EPOLLWAKEUP | EPOLLONESHOT | EPOLLET
            }
            None => n.events |= EPOLLERR | EPOLLHUP,
        }
        if let Some(pipe) = crate::sys::poll::pipe(fd, kind.as_ref()) {
            let data = EPOLLIN | EPOLLRDNORM | EPOLLOUT | EPOLLWRNORM;
            n.events &= !data | pipe.reportable() as u32;
        }
        // EPOLLWRBAND only of a socket's `datagram_poll`, `unix_poll` and
        // `unix_dgram_poll` (`sock_writeable`, `unix_writable`), never of
        // TCP's or any other file's.
        if !matches!(&kind, Some(Kind::Sock(s)) if !s.tcp()) {
            n.events &= !EPOLLWRBAND;
        }
        n
    });
    let mut interest = ep.interest.lock().unwrap();
    let old = interest.get(&fd).copied().filter(|i| i.current(fd));
    if old.is_some() && exclusive_invalid(op, new.as_ref(), old.as_ref(), epoll) {
        return -(EINVAL as i64);
    }
    match op {
        EPOLL_CTL_ADD if old.is_some() => return -(EEXIST as i64),
        EPOLL_CTL_MOD | EPOLL_CTL_DEL if old.is_none() => return -(ENOENT as i64),
        EPOLL_CTL_ADD | EPOLL_CTL_MOD | EPOLL_CTL_DEL => {}
        _ => return -(EINVAL as i64),
    }
    if new.is_some_and(|n| n.events & EPOLLIN != 0) {
        // Linux calls binder_poll from here: the thread becomes a poller.
        crate::sys::binder::poll(fd);
    }
    // A pidfd's reap knote is on the interest's own alias of its reap
    // watch; one left by a file closed since is closed, with its knote.
    let mut reaps = ep.reaps.lock().unwrap();
    let (mut alias, stale): (Option<ReapAlias>, _) = match reaps.remove(&fd) {
        Some(alias) if alias.current(fd) => (Some(alias), None),
        stale => (None, stale),
    };
    if new.is_some() && alias.is_none() {
        alias = match ReapAlias::new(fd).transpose() {
            Ok(alias) => alias,
            Err(error) => return -(error as i64),
        };
    }
    let reap = alias.as_ref().map(ReapAlias::fd);
    let r = apply(epfd, &changes(fd, reap, old.as_ref(), new.as_ref()));
    if r < 0 {
        if let Some(alias) = alias.filter(|_| old.is_some()) {
            reaps.insert(fd, alias);
        }
        return r;
    }
    match new {
        Some(n) => {
            if interest.insert(fd, n).is_some() && old.is_none() && ep.group.get().is_some() {
                ep.remote.store(true, Ordering::Release);
            }
            if let Some(alias) = alias.take() {
                reaps.insert(fd, alias);
            }
        }
        None => {
            interest.remove(&fd);
        }
    }
    drop(reaps);
    drop(interest);
    drop(nesting);
    drop((alias, stale));
    // A wait that began without a FIFO to look at again now has one.
    if new.is_some() && ep.waiting.load(Ordering::SeqCst) > 0 && polled_files(&ep, None).unwatched {
        wake(epfd);
    }
    trace_ctl(epfd, op, fd, new.or(old));
    0
}

/// Linux epoll event bits for one kevent of an interest.
pub(super) fn bits(k: &libc::kevent, i: &Interest) -> u32 {
    if let Some(events) = crate::sys::fuse_device::readiness(k.ident as i32) {
        return match events {
            Ok(events) => (events as u32) & (i.events | EPOLLERR | EPOLLHUP),
            Err(_) => EPOLLERR,
        };
    }
    let eof = k.flags & libc::EV_EOF != 0;
    let mut b = 0;
    if k.flags & libc::EV_ERROR != 0 {
        return EPOLLERR;
    }
    // A fence writer closes after signaling. Its socket EOF belongs to
    // the transport, not the sync_file (#3119).
    if k.filter == libc::EVFILT_READ
        && (eof || k.data == 0)
        && matches!(fdtab::get(k.ident as i32), Some(Kind::SyncFile))
    {
        return i.events & EPOLLIN;
    }
    // `TCP_CLOSE`: reported from its state alone ([`kept_interests`]).
    if eof && crate::sys::net::connect_failed(k.ident as i32) {
        return 0;
    }
    // A pipe end whose other end is gone, which Darwin marks with EOF for
    // either filter: `pipe_poll` reports a read end hung up, readable only
    // with data queued, and a write end EPOLLERR, never EPOLLHUP, and
    // writable, as Darwin frees the buffer with the last reader.
    let fd = k.ident as i32;
    let pipe = crate::sys::poll::pipe(fd, fdtab::get(fd).as_ref());
    match pipe.filter(|_| eof).map(|pipe| pipe.end) {
        Some(crate::sys::poll::PipeEnd::Read) => {
            return EPOLLHUP
                | if k.filter == libc::EVFILT_READ && k.data > 0 {
                    i.events & (EPOLLIN | EPOLLRDNORM)
                } else {
                    0
                };
        }
        Some(crate::sys::poll::PipeEnd::Write) => {
            return EPOLLERR | i.events & (EPOLLOUT | EPOLLWRNORM);
        }
        Some(crate::sys::poll::PipeEnd::Both) | None => {}
    }
    // A named FIFO's, which Darwin marks with nothing.
    if let Some(pipe) = pipe {
        b |= pipe.widowed(fd) as u32;
    }
    // A socket's shutdown, which Darwin marks with EOF either way: Linux
    // reports a hangup only once both directions are shut.
    let shut = eof
        .then(|| {
            crate::sys::tcp_shutdown::shutdown(
                k.ident as i32,
                k.filter == libc::EVFILT_READ,
                k.filter == libc::EVFILT_WRITE,
            )
            .or_else(|| crate::sys::net::shut_directions(k.ident as i32))
        })
        .flatten();
    if let Some(shut) = shut {
        if k.filter == libc::EVFILT_READ {
            b |= i.events & (EPOLLIN | EPOLLRDNORM | EPOLLRDHUP);
        } else if k.filter == libc::EVFILT_WRITE {
            b |= i.events & (EPOLLOUT | EPOLLWRNORM | EPOLLWRBAND);
        }
        if shut.hangup() {
            b |= EPOLLHUP;
        }
        if k.fflags != 0 || socket_error(k.ident as i32) {
            b |= EPOLLERR;
        }
    } else if k.filter == libc::EVFILT_READ {
        b |= i.events & (EPOLLIN | EPOLLRDNORM);
        if eof {
            b |= EPOLLHUP | (i.events & EPOLLRDHUP);
            if k.fflags != 0 {
                b |= EPOLLERR;
            }
        } else if k.data == 0
            || !i.wants_read()
            || matches!(fdtab::get(k.ident as i32), Some(Kind::Sock(s)) if s.datagram())
        {
            // Darwin's filt_soread fires for a pending socket error, a
            // datagram's without EOF, as for readable data: a firing with
            // nothing to read, or a hangup-only knote's, may be the
            // error's, which `sock_poll` reports as EPOLLERR, with EPOLLIN
            // only for a queued datagram, a zero-length one included (its
            // address counts in Darwin's queued bytes, not in `data`). A
            // datagram socket's error may also arrive behind a queued one.
            match crate::sys::net::pending_error(k.ident as i32) {
                Some(crate::sys::net::Pending::Error(queued)) => {
                    b = EPOLLERR | if queued == 0 { 0 } else { b };
                }
                // An AF_UNIX datagram peer's close, which Darwin reports
                // as an error and Linux as nothing.
                Some(crate::sys::net::Pending::PeerClosed(0)) => b = 0,
                Some(crate::sys::net::Pending::PeerClosed(_)) | None => {}
            }
        }
        if b & EPOLLIN != 0 && crate::sys::wait::pidfd_reaped(k.ident as i32) {
            b |= EPOLLHUP;
        }
    } else if k.filter == libc::EVFILT_WRITE {
        b |= i.events & (EPOLLOUT | EPOLLWRNORM | EPOLLWRBAND);
        if eof {
            b |= if k.fflags != 0 { EPOLLERR } else { EPOLLHUP };
        } else if socket_error(k.ident as i32) {
            // Nothing in the firing tells an error apart: filt_sowrite
            // reports it with the free space, as for plain writability.
            b |= EPOLLERR;
        }
    }
    b
}

/// Whether `fd` is a socket with a pending error.
fn socket_error(fd: i32) -> bool {
    matches!(
        crate::sys::net::pending_error(fd),
        Some(crate::sys::net::Pending::Error(_))
    )
}

/// Whether `ep` (or an epoll it watches) watches a socket. Only the fds'
/// kinds are read: touching their kqueue registrations would re-arm
/// edge-triggered ones.
pub(in crate::sys) fn observes_sockets(
    ep: &Epoll,
    seen: &mut std::collections::HashSet<usize>,
) -> bool {
    if !seen.insert(ep as *const Epoll as usize) {
        return false;
    }
    let fds: Vec<i32> = ep
        .interest
        .lock()
        .unwrap()
        .iter()
        .filter_map(|(fd, interest)| {
            (!interest.disabled
                && interest.current(*fd)
                && (interest.wants_read() || interest.wants_write() || interest.hangup_only()))
            .then_some(*fd)
        })
        .collect();
    fds.into_iter().any(|fd| match fdtab::get(fd) {
        Some(Kind::Sock(_)) => true,
        Some(Kind::Epoll(child)) => observes_sockets(&child, seen),
        _ => false,
    })
}

/// The armed signalfd interests of `ep` that ask for EPOLLIN, with their
/// descriptions and the count an edge-triggered one was last reported at.
pub(super) fn signal_interests(ep: &Epoll) -> Vec<(i32, Arc<crate::sys::signalfd::SignalFd>, u64)> {
    let interests: Vec<(i32, u64)> = ep
        .interest
        .lock()
        .unwrap()
        .iter()
        .filter(|(fd, i)| !i.disabled && i.current(**fd) && i.events & EPOLLIN != 0)
        .map(|(fd, i)| (*fd, if i.events & EPOLLET != 0 { i.seen } else { 0 }))
        .collect();
    interests
        .into_iter()
        .filter_map(|(fd, seen)| match fdtab::get(fd) {
            Some(Kind::Signal(description)) => Some((fd, description, seen)),
            _ => None,
        })
        .collect()
}

/// The signalfds a poll of `ep` looks at in the calling thread's context,
/// its own and those of the epolls it watches (`ep_eventpoll_poll`), each
/// with the count it was last reported at along an edge-triggered interest.
pub(in crate::sys) fn watched_signals(
    ep: &Epoll,
) -> Vec<(Arc<crate::sys::signalfd::SignalFd>, u64)> {
    let mut watched: Vec<_> = signal_interests(ep)
        .into_iter()
        .map(|(_, description, seen)| (description, seen))
        .collect();
    for (fd, i) in armed(ep) {
        if i.events & (EPOLLIN | EPOLLRDNORM) != 0
            && let Some(Kind::Epoll(child)) = fdtab::get(fd)
        {
            let reported = i.reported.filter(|_| i.events & EPOLLET != 0).unwrap_or(0);
            watched.extend(
                watched_signals(&child)
                    .into_iter()
                    .map(|(description, seen)| (description, seen.max(reported))),
            );
        }
    }
    watched
}

/// The interests of `ep` that are neither disabled nor in a closed fd.
pub(super) fn armed(ep: &Epoll) -> Vec<(i32, Interest)> {
    ep.interest
        .lock()
        .unwrap()
        .iter()
        .filter(|(fd, i)| !i.disabled && i.current(**fd))
        .map(|(fd, i)| (*fd, *i))
        .collect()
}

/// What interest `i` reports of `kept`: no EPOLLERR of a kept error to
/// an edge-triggered one, which no wakeup queued.
pub(super) fn kept_bits(kept: &crate::sys::net::Kept, i: &Interest) -> u32 {
    let ignored = if i.events & EPOLLET != 0 && kept.events & EPOLLERR != 0 {
        EPOLLERR
    } else {
        0
    };
    kept.events & (i.events | EPOLLHUP | EPOLLERR) & !ignored
}

/// The armed interests of `ep` in a socket with events this layer keeps
/// ([`crate::sys::net::kept`]), which no knote fires for, that are to be
/// reported.
pub(super) fn kept_interests(ep: &Epoll) -> Vec<(i32, crate::sys::net::Kept)> {
    armed(ep)
        .into_iter()
        .filter_map(|(fd, i)| {
            let kept = match fdtab::get(fd) {
                Some(Kind::Sock(s)) => crate::sys::net::kept(&s, fd)?,
                _ => return None,
            };
            (kept_bits(&kept, &i) != 0 && !i.edge_reported(kept.generation.into()))
                .then_some((fd, kept))
        })
        .collect()
}

/// `unix_writable`.
pub(super) const WRITABLE: u32 = EPOLLOUT | EPOLLWRNORM | EPOLLWRBAND;

/// What no knote of an epoll fires for ([`polled_files`]).
#[derive(Default)]
pub(super) struct Polled {
    /// The interests to report, as (fd, events, what they are reported at).
    pub(super) ready: Vec<(i32, u32, u64)>,
    /// Whether a named FIFO's end, whose hangup wakes no wait, is watched,
    /// or a full one or a socket whose full peer's next read wakes none.
    pub(super) unwatched: bool,
    /// Whether an epoll among the interests has some to ask another process
    /// about ([`super::Peers`]).
    pub(super) peers: bool,
    /// The [`crate::sys::signalfd::notified`] count a signalfd was found
    /// readable at, 0 for none.
    notified: u64,
}

/// The armed interests of `ep` in a bpf map or the kernel log with events
/// its poll ([`crate::sys::bpf::poll`], [`crate::sys::kmsg::poll`]) reports
/// now, in `/dev/random`, in a named FIFO whose other end is gone or which was
/// full, in a pipe Darwin has yet to grow, in an AF_UNIX datagram socket
/// whose peer was full, or in an epoll with such
/// interests or a signalfd readable for the calling thread, which no knote
/// fires for, and what they are reported at: read on each wait, as
/// `ep_send_events` polls a level-triggered item again. An edge-triggered
/// one is reported once after its change, and again for each further record
/// of the log, hangup of the FIFO or signal sent; no producer of a map runs
/// to wake it. The signalfds of `ep` itself are [`signal_interests`].
/// `asked` are the epolls other processes find ready, if they were asked.
pub(super) fn polled_files(ep: &Epoll, asked: Option<&[u64]>) -> Polled {
    polled_among(ep, false, asked)
}

/// Whether a poll of an epoll finds interests ready that no knote fires
/// for, a signalfd's and a socket's kept ones among them, and whether it is
/// to be looked at again.
pub(in crate::sys) fn polled(ep: &Epoll, asked: Option<&[u64]>) -> (bool, bool) {
    let polled = polled_among(ep, true, asked);
    (!polled.ready.is_empty(), polled.unwatched)
}

/// [`polled_files`], with the [`signal_interests`] and [`kept_interests`]
/// of `ep` when it is `nested`: looked at by a poll of it, not by a wait on
/// it.
fn polled_among(ep: &Epoll, nested: bool, asked: Option<&[u64]>) -> Polled {
    let mut polled = Polled::default();
    if nested {
        for (fd, kept) in kept_interests(ep) {
            polled.ready.push((fd, kept.events, kept.generation.into()));
        }
    }
    for (fd, i) in armed(ep) {
        let (events, at) = match fdtab::get(fd) {
            Some(Kind::Bpf(_)) => match crate::sys::bpf::poll(fd) {
                Some(events) => (events, 0),
                None => continue,
            },
            Some(Kind::Kmsg(open)) => {
                let (events, next) = crate::sys::kmsg::poll(fd, &open);
                (events, next.into())
            }
            Some(Kind::Signal(description)) if nested => {
                let notified = crate::sys::signalfd::notified();
                if i.events & EPOLLET != 0 && notified <= i.seen
                    || !crate::sys::signalfd::ready(&description)
                {
                    continue;
                }
                polled.notified = notified;
                (EPOLLIN, notified)
            }
            Some(Kind::Epoll(child)) => {
                let asks = super::peers::asks(&child);
                let found = asked.is_some_and(|ready| ready.contains(&child.id));
                let child = polled_among(&child, true, asked);
                polled.peers |= asks || child.peers;
                polled.unwatched |= child.unwatched;
                polled.notified = polled.notified.max(child.notified);
                let ready = found || !child.ready.is_empty();
                // The signal it was reported for may be another thread's:
                // only a newer one is another edge. Nor is what a process
                // not asked may still find ready gone.
                if !ready
                    && (i.reported.is_some_and(|at| at != 0)
                        || asked.is_none() && (asks || child.peers))
                {
                    continue;
                }
                (
                    if ready { EPOLLIN | EPOLLRDNORM } else { 0 },
                    child.notified,
                )
            }
            kind if let Some(events) = devices::always(fd, kind.as_ref()) => (events as u32, 0),
            Some(Kind::Sock(s)) if i.wants_write() => match crate::sys::net::full(&s, fd) {
                Some((true, _)) => {
                    polled.unwatched = true;
                    stall(ep, &i, fd);
                    continue;
                }
                Some((false, refusal)) => (WRITABLE, refusal.into()),
                None if i.stalled => (WRITABLE, 0),
                None => continue,
            },
            Some(_) => continue,
            None => {
                let Some(pipe) = crate::sys::poll::pipe(fd, None) else {
                    continue;
                };
                let full = i.wants_write() && super::edges::fifo_full(pipe, fd);
                if full {
                    stall(ep, &i, fd);
                }
                let mut events = pipe.widowed(fd) as u32;
                if i.wants_write() && !full && (i.stalled || pipe.grows(fd)) {
                    events |= WRITABLE;
                }
                polled.unwatched |= full || pipe.unwatched();
                (events, 0)
            }
        };
        let events = events & (i.events | EPOLLERR | EPOLLHUP);
        if events == 0 {
            // The next hangup is another edge.
            if i.reported.is_some()
                && let Some(i) = ep.interest.lock().unwrap().get_mut(&fd)
            {
                i.reported = None;
            }
        } else if !i.edge_reported(at) && i.current(fd) {
            // An fd closed since, whose knote is gone, reports nothing.
            polled.ready.push((fd, events, at));
        }
    }
    polled
}

/// Has [`polled_files`] report `fd`, found full, once there is room, unless
/// `i` asks for an edge.
fn stall(ep: &Epoll, i: &Interest, fd: i32) {
    if i.events & (EPOLLET | EPOLLONESHOT) != EPOLLET
        && let Some(i) = ep.interest.lock().unwrap().get_mut(&fd)
    {
        i.stalled = true;
    }
}

/// Milliseconds for poll(2), rounded up, -1 for none.
pub(super) fn poll_ns(timeout: Option<libc::timespec>) -> i64 {
    timeout.map_or(-1, |t| {
        t.tv_sec
            .saturating_mul(1_000_000_000)
            .saturating_add(t.tv_nsec)
    })
}

// Wake a local wait that started before a peer registered a private fd.
// No periodic wakeups are needed while all registrations are mirrored.
pub(in crate::sys) fn missing_target(epfd: i32, op: u64) -> i64 {
    if !matches!(op, EPOLL_CTL_ADD | EPOLL_CTL_MOD) {
        return 0;
    }
    let ep = match epoll_of(epfd) {
        Ok(ep) => ep,
        Err(e) => return e,
    };
    ep.remote.store(true, Ordering::Release);
    wake(epfd)
}

/// Ends a wait on `epfd`, which looks at its interests again.
pub(super) fn wake(epfd: i32) -> i64 {
    let mut change = kev(-1, libc::EVFILT_USER, libc::EV_ADD | libc::EV_ONESHOT);
    change.fflags = libc::NOTE_TRIGGER;
    apply(epfd, &[change])
}

/// Wakes the waits on epolls that watch `sock`, whose peer is full, for
/// writing: they are to look at it again.
pub(in crate::sys) fn wake_full(sock: &Arc<crate::sys::net::Sock>) {
    for (epfd, kind) in fdtab::fds_where(|kind| matches!(kind, Kind::Epoll(_))) {
        let Kind::Epoll(ep) = kind else { continue };
        if ep.waiting.load(Ordering::SeqCst) == 0 {
            continue;
        }
        let writers: Vec<i32> = ep
            .interest
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, i)| !i.disabled && i.wants_write())
            .map(|(&fd, _)| fd)
            .collect();
        if writers
            .into_iter()
            .any(|fd| matches!(fdtab::get(fd), Some(Kind::Sock(s)) if s.same(sock)))
        {
            // EBADF: closed since.
            wake(epfd);
        }
    }
}

/// `sk_state_change` for events of `sock` that no knote fires for
/// ([`crate::sys::net::kept`]): wakes the epolls that have some to report.
pub(in crate::sys) fn wake_kept(sock: &aim_storage::socket_state::SocketState) {
    for (epfd, kind) in fdtab::fds_where(|kind| matches!(kind, Kind::Epoll(_))) {
        let Kind::Epoll(ep) = kind else { continue };
        let reports = kept_interests(&ep)
            .iter()
            .any(|(fd, _)| matches!(fdtab::get(*fd), Some(Kind::Sock(s)) if s.is(sock)));
        if reports {
            // EBADF: closed since.
            wake(epfd);
        }
    }
}

pub(super) fn needs_peer(ep: &Epoll, interests: &HashMap<i32, Interest>) -> bool {
    if ep.remote.load(Ordering::Acquire) {
        return true;
    }
    if ep.group.get().is_some() && interests.iter().any(|(&fd, i)| !i.current(fd)) {
        ep.remote.store(true, Ordering::Release);
        return true;
    }
    false
}
