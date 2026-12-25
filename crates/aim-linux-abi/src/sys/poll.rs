//! ppoll and pselect6 over Darwin poll. Every guest fd (eventfd, timerfd,
//! epoll and inotify included) is a host fd whose poll readiness has Linux
//! meaning for the events its Linux `_poll` can report ([`reportable`]),
//! so only those are asked and the event bits and timeouts translated; a
//! signalfd is also readable for the polling thread's own signals, which
//! its wake token reports. A socket or pipe polled for no event, which
//! Darwin's poll watches for nothing, is watched by [`Hangups`] for the
//! hangup and error Linux poll always reports.

use crate::errno::{self, EBADF, EINVAL};
use crate::sys::blocking;
use crate::sys::epoll::Peers;
use std::os::fd::AsRawFd;

pub(super) mod devices;
mod hangups;
mod mask;
mod pipes;
mod room;

use hangups::Hangups;
pub(super) use mask::WaitMask;
pub(super) use pipes::{
    PIPE_BUF, Pipe, PipeEnd, Recheck, fifo_end, pipe, pipe_of, raise_sigpipe, write_room,
};
use pipes::{hung_up, missed_revents, peers, pipe_revents, unwatched};

const POLLIN: i16 = 0x1;
const POLLPRI: i16 = 0x2;
const POLLOUT: i16 = 0x4;
const POLLERR: i16 = 0x8;
const POLLHUP: i16 = 0x10;
const POLLNVAL: i16 = 0x20;
const POLLRDNORM: i16 = 0x40;
const POLLRDBAND: i16 = 0x80;
const POLLWRNORM: i16 = 0x100;
const POLLWRBAND: i16 = 0x200;
const POLLRDHUP: i16 = 0x2000;

/// Bits with the same value on both kernels.
const SAME: i16 =
    POLLIN | POLLPRI | POLLOUT | POLLERR | POLLHUP | POLLNVAL | POLLRDNORM | POLLRDBAND;

fn to_host(e: i16) -> i16 {
    let mut h = e & SAME;
    if e & POLLWRNORM != 0 {
        h |= libc::POLLWRNORM;
    }
    if e & POLLWRBAND != 0 {
        h |= libc::POLLWRBAND;
    }
    if e & POLLRDHUP != 0 {
        h |= POLLIN;
    }
    h
}

fn from_host(h: i16, asked: i16) -> i16 {
    let mut e = h & SAME & (asked | POLLERR | POLLHUP | POLLNVAL);
    if h & libc::POLLOUT != 0 && asked & POLLWRNORM != 0 {
        e |= POLLWRNORM;
    }
    if h & libc::POLLWRBAND != 0 && asked & POLLWRBAND != 0 {
        e |= POLLWRBAND;
    }
    if h & POLLHUP != 0 && asked & POLLRDHUP != 0 {
        e |= POLLRDHUP;
    }
    e
}

/// The events guest fd `fd`'s Linux `_poll` can report, when its host
/// readiness has others: a signalfd or timerfd is only ever readable
/// (`signalfd_poll`, `timerfd_poll`), not writable as its socket is; an
/// eventfd is POLLIN and POLLOUT without their socket's POLLRDNORM and
/// POLLWRNORM (`eventfd_poll`); an epoll, inotify or pidfd is a kqueue,
/// which Darwin poll reports POLLNVAL for when asked a write event, and
/// Linux reports only readable (`ep_eventpoll_poll`, `inotify_poll`,
/// `pidfd_poll`, which adds POLLHUP once the process is reaped: the
/// pidfd's reap watch, [`super::wait::ReapWatch`]); the kernel log is never
/// writable (`devkmsg_poll`, `kmsg_poll`).
pub(super) fn reportable(kind: Option<&super::fdtab::Kind>) -> Option<i16> {
    use super::fdtab::Kind;
    match kind {
        Some(Kind::Signal(_) | Kind::Timer(_) | Kind::SyncFile) => Some(POLLIN),
        Some(Kind::Event(_)) => Some(POLLIN | POLLOUT),
        Some(Kind::Epoll(_) | Kind::Inotify(_) | Kind::PidFd(_)) => Some(POLLIN | POLLRDNORM),
        Some(Kind::Kmsg(_)) => Some(POLLIN | POLLRDNORM | POLLPRI),
        _ => None,
    }
}

/// The events of `asked` that guest fd `fd` can report, a signalfd's as
/// of a mask read now: those polled for, and the only ones its host
/// readiness is translated back to. Those of a pipe or FIFO, `pipe`, are
/// [`Pipe::reportable`].
fn asked_events(kind: Option<&super::fdtab::Kind>, pipe: Option<Pipe>, asked: i16) -> i16 {
    if let Some(super::fdtab::Kind::Signal(description)) = kind {
        super::signalfd::ready(description);
    }
    if let Some(pipe) = pipe {
        return asked & pipe.reportable();
    }
    reportable(kind).map_or(asked, |events| asked & events)
}

/// Register the calling thread as a poller of the signalfds among `pins`
/// polled for POLLIN, the only event they report, and of those the epolls
/// among them watch, whose readiness counts its own pending signals, and
/// add its wake token to `host`.
fn watch_signals(
    pins: &[Option<super::fdtab::Pinned>],
    host: &mut Vec<libc::pollfd>,
) -> Result<Option<super::signalfd::Polling>, crate::errno::Errno> {
    let watched: Vec<_> = pins
        .iter()
        .zip(host.iter())
        .flat_map(|(pin, h)| match pin.as_ref().and_then(|pin| pin.kind()) {
            Some(super::fdtab::Kind::Signal(description)) if h.events & POLLIN != 0 => {
                vec![(description.clone(), 0)]
            }
            Some(super::fdtab::Kind::Epoll(ep)) if h.events & (POLLIN | POLLRDNORM) != 0 => {
                super::epoll::watched_signals(ep)
            }
            _ => Vec::new(),
        })
        .collect();
    if watched.is_empty() {
        return Ok(None);
    }
    let polling = super::signalfd::Polling::begin(watched)?;
    if let Some(polling) = &polling {
        host.push(libc::pollfd {
            fd: polling.fd(),
            events: libc::POLLIN,
            revents: 0,
        });
    }
    Ok(polling)
}

/// A watch of the kernel log if any of `pins` is a description of it, whose
/// readiness [`host_poll`] asks for on each pass, added to `host`.
fn watch_log(
    pins: &[Option<super::fdtab::Pinned>],
    host: &mut Vec<libc::pollfd>,
) -> Result<Option<super::kmsg::Watch>, crate::errno::Errno> {
    let log = |pin: &super::fdtab::Pinned| matches!(pin.kind(), Some(super::fdtab::Kind::Kmsg(_)));
    if !pins.iter().flatten().any(log) {
        return Ok(None);
    }
    let watch = super::kmsg::Watch::open()?;
    host.push(libc::pollfd {
        fd: watch.fd(),
        events: libc::POLLIN,
        revents: 0,
    });
    Ok(Some(watch))
}

/// A signalfd's host revents as the polling thread reads it now: its socket
/// shows only the process's pending signals.
fn signal_revents(pin: Option<&super::fdtab::Pinned>, host: &mut libc::pollfd) {
    if let Some(super::fdtab::Kind::Signal(description)) = pin.and_then(|pin| pin.kind()) {
        host.revents = if super::signalfd::ready(description) {
            POLLIN
        } else {
            0
        };
    }
}

/// Whether a guest's poll `events` ask Darwin's poll to watch nothing:
/// Linux poll reports POLLERR and POLLHUP whatever was asked, but Darwin's
/// registers a knote only for a read or write event, or POLLHUP.
fn eventless(events: i16) -> bool {
    to_host(events) & !(POLLERR | POLLHUP | POLLNVAL) == 0
}

/// What the socket `pin` holds, on host `fd`, polls from state this layer
/// keeps ([`super::net::kept`]).
fn kept(pin: Option<&super::fdtab::Pinned>, fd: i32) -> Option<super::net::Kept> {
    match pin.and_then(|pin| pin.kind()) {
        Some(super::fdtab::Kind::Sock(s)) => super::net::kept(s, fd),
        _ => None,
    }
}

/// The `revents` of guest fd `fd`, pinned as `pin`, for `asked`, from its
/// host descriptor's Darwin poll `h`: a socket's as `tcp_poll`,
/// `unix_poll`, `datagram_poll` and `sock_poll` report it.
fn guest_revents(fd: i32, pin: Option<&super::fdtab::Pinned>, h: &libc::pollfd, asked: i16) -> i16 {
    // sync_file_poll reports only POLLIN. The transport's writer closes
    // after sending the status record, which can add Darwin POLLHUP (#3119).
    if let Some(pin) = pin.filter(|p| matches!(p.kind(), Some(super::fdtab::Kind::SyncFile))) {
        if h.revents & POLLNVAL != 0 {
            return POLLNVAL;
        }
        let ready = h.revents & POLLIN != 0
            || (h.revents & (POLLHUP | POLLERR) != 0
                && aim_sync_file::state(pin.descriptor()) != aim_sync_file::State::Active);
        return if ready { asked & POLLIN } else { 0 };
    }
    let kept = kept(pin, h.fd);
    let reported = |kept: &super::net::Kept| kept.events as i16 & (asked | POLLHUP | POLLERR);
    // `TCP_CLOSE`: none of the host's readiness.
    if let Some(kept) = kept.as_ref().filter(|kept| kept.unconnected) {
        return reported(kept);
    }
    let mut revents = match (h.revents & POLLHUP != 0)
        .then(|| {
            super::tcp_shutdown::polled_hangup(h.fd).or_else(|| super::net::shut_directions(h.fd))
        })
        .flatten()
    {
        // A socket's shutdown, which Darwin reports as HUP alone, with
        // POLLPRI and POLLRDBAND, as tcp_poll, unix_poll and datagram_poll
        // report it: by direction, never those two, and writable with
        // POLLWRBAND but for TCP (unix_writable, sock_writeable).
        Some(tcp) => {
            let mut revents = h.revents & !(POLLHUP | POLLPRI | POLLRDBAND);
            if tcp.receive {
                revents |= POLLIN | POLLRDNORM;
            }
            if tcp.send || super::tcp_shutdown::writable(h.fd) {
                revents |= libc::POLLOUT | libc::POLLWRBAND;
            }
            if tcp.hangup() {
                revents |= POLLHUP;
            }
            from_host(revents, asked) | if tcp.receive { asked & POLLRDHUP } else { 0 }
        }
        None => from_host(h.revents, asked),
    };
    if h.revents & libc::POLLIN != 0 && super::wait::pidfd_reaped(fd) {
        revents |= POLLHUP;
    }
    // POLLERR for a pending socket error, which Darwin reports as
    // readable, writable or not at all; readable only with data queued or
    // at EOF. Darwin's queued count includes each datagram's address, so a
    // zero-length one counts. An AF_UNIX datagram peer's close, which
    // Darwin reports as an error, readable with nothing queued, is no
    // event.
    if pin.is_some() && (h.revents != 0 || h.events & (POLLIN | libc::POLLOUT) == 0) {
        match super::net::pending_error(h.fd) {
            Some(super::net::Pending::Error(queued)) => {
                revents |= POLLERR;
                if queued == 0 && h.revents & POLLHUP == 0 {
                    revents &= !(POLLIN | POLLRDNORM);
                }
            }
            Some(super::net::Pending::PeerClosed(0)) => revents &= !(POLLIN | POLLRDNORM),
            Some(super::net::Pending::PeerClosed(_)) | None => {}
        }
    }
    // `tcp_poll` reports a writable socket as POLLOUT | POLLWRNORM, where
    // Darwin adds POLLWRBAND.
    if matches!(pin.and_then(|pin| pin.kind()), Some(super::fdtab::Kind::Sock(s)) if s.tcp()) {
        revents &= !POLLWRBAND;
    }
    revents | kept.as_ref().map_or(0, reported)
}

/// An inotify's host revents as inotify_poll reads them: its kqueue is
/// also readable for host notes that decode to no event.
fn inotify_revents(host: &mut libc::pollfd) {
    if host.revents & libc::POLLIN != 0 && super::inotify::readable(host.fd) == Some(false) {
        host.revents &= !(libc::POLLIN | libc::POLLRDNORM);
    }
}

/// Nanoseconds for a guest timespec, -1 for none.
fn timeout_ns(ts: u64) -> Result<i64, i64> {
    if ts == 0 {
        return Ok(-1);
    }
    // SAFETY: guest struct timespec.
    let t = user_read!(ts, [i64; 2]);
    if t[0] < 0 || !(0..1_000_000_000).contains(&t[1]) {
        return Err(-(EINVAL as i64));
    }
    Ok(t[0].saturating_mul(1_000_000_000).saturating_add(t[1]))
}

fn now_ns() -> i64 {
    super::clock::Base::Monotonic.now() as i64
}

/// Write back the time left of a guest timespec after waiting since `t0`.
fn update_timeout(ts: u64, t0: i64) -> Result<(), crate::errno::Errno> {
    if ts == 0 {
        return Ok(());
    }
    // SAFETY: guest struct timespec.
    {
        let t = user_read!(ts, [i64; 2]);
        let left = (t[0] * 1_000_000_000 + t[1] - (now_ns() - t0)).max(0);
        user_write!(ts, [i64; 2], [left / 1_000_000_000, left % 1_000_000_000]);
    }
    Ok(())
}

pub(super) fn poll_events(
    fds: &mut [libc::pollfd],
    ns: i64,
    writer: impl Fn(usize, i32) -> Option<i32>,
) -> i32 {
    let mut split = Vec::new();
    let mut host = Vec::new();
    for (i, p) in fds.iter().enumerate() {
        let writes = p.events & (POLLOUT | POLLWRNORM);
        if writes != 0
            && let Some(fd) = writer(i, p.fd)
        {
            if host.is_empty() {
                host.extend_from_slice(fds);
            }
            host[i].events &= !writes;
            split.push(i);
            host.push(libc::pollfd {
                fd,
                events: writes,
                revents: 0,
            });
        }
    }
    if split.is_empty() {
        return unsafe { blocking::poll(fds.as_mut_ptr(), fds.len() as u32, ns) };
    }
    let n = unsafe { blocking::poll(host.as_mut_ptr(), host.len() as u32, ns) };
    if n <= 0 {
        for p in fds {
            p.revents = 0;
        }
        return n;
    }
    for (p, h) in fds.iter_mut().zip(&host) {
        p.revents = h.revents;
    }
    for (i, w) in split.into_iter().zip(&host[fds.len()..]) {
        fds[i].revents |= w.revents;
    }
    fds.iter().filter(|p| p.revents != 0).count() as i32
}

fn host_poll(
    fds: &mut [libc::pollfd],
    ns: i64,
    mask: &WaitMask,
    pins: &[Option<super::fdtab::Pinned>],
) -> i64 {
    // Darwin cannot poll a POSIX shared memory descriptor. These controls
    // have ordinary file readiness, including for a zero-event wait.
    let mut controls = Vec::new();
    for (i, (p, pin)) in fds.iter_mut().zip(pins).enumerate() {
        if p.events & POLLIN != 0
            && let Some(super::fdtab::Kind::Event(e)) = pin.as_ref().and_then(|p| p.kind())
        {
            e.observe(p.fd);
        }

        if matches!(
            pin.as_ref().and_then(|p| p.kind()),
            Some(super::fdtab::Kind::Bpf(_))
        ) {
            let events = super::bpf::poll(p.fd)
                .map_or(POLLIN | POLLOUT | POLLRDNORM | POLLWRNORM, |v| v as i16);
            controls.push((i, p.fd, events & (p.events | POLLERR | POLLHUP)));
            p.fd = -1;
            continue;
        }
        if let Some(super::fdtab::Kind::Kmsg(open)) = pin.as_ref().and_then(|p| p.kind()) {
            let events = super::kmsg::poll(p.fd, open).0 as i16;
            controls.push((i, p.fd, events & (p.events | POLLERR)));
            p.fd = -1;
            continue;
        }
        if let Some(events) = pin
            .as_ref()
            .and_then(|pin| devices::always(p.fd, pin.kind()))
        {
            controls.push((i, p.fd, to_host(events) & p.events));
            p.fd = -1;
            continue;
        }
        if matches!(
            pin.as_ref().and_then(|p| p.kind()),
            Some(
                super::fdtab::Kind::Ashmem(_)
                    | super::fdtab::Kind::Memory(_)
                    | super::fdtab::Kind::ProcMem(_)
            )
        ) || super::control::shared(pin.as_ref().and_then(|p| p.kind()))
        {
            controls.push((
                i,
                p.fd,
                p.events & (POLLIN | POLLOUT | POLLRDNORM | POLLWRNORM),
            ));
            p.fd = -1;
        }
    }
    let ready = controls
        .iter()
        .filter(|(_, _, events)| *events != 0)
        .count() as i64;
    let ns = if ready > 0 { 0 } else { ns };
    let pending = ns != 0 && mask.pending();
    // SAFETY: a pollfd array we own.
    let fuse_ready = fds.iter().any(|descriptor| {
        super::fuse_device::readiness(descriptor.fd).is_some_and(|events| {
            events.is_ok_and(|events| events & (descriptor.events | POLLERR | POLLHUP) != 0)
        })
    });
    let n = poll_events(
        fds,
        if fuse_ready || pending { 0 } else { ns },
        |i, _| match pins.get(i).and_then(Option::as_ref).and_then(|p| p.kind()) {
            Some(super::fdtab::Kind::Event(e)) => Some(e.writer()),
            _ => None,
        },
    );
    let err = errno::last();
    for (i, fd, events) in controls {
        fds[i].fd = fd;
        fds[i].revents = events;
    }
    if n == 0 && pending && !fuse_ready {
        return -(crate::errno::EINTR as i64);
    }
    if n < 0 {
        -(err as i64)
    } else {
        n as i64 + ready
    }
}
#[cfg(test)]
thread_local! {pub(super) static BEFORE_WAIT:std::cell::RefCell<Option<Box<dyn FnOnce()>>>=const{std::cell::RefCell::new(None)};}

fn start_peer_wait(
    ns: i64,
    pins: &[Option<super::fdtab::Pinned>],
    pipes: &[Option<Pipe>],
) -> Option<&'static super::thread::Thread> {
    use super::fdtab::Kind;
    if ns == 0 || !super::fork::native::enabled() {
        return None;
    }
    let th = super::thread::current()?;
    for (pin, pipe) in pins.iter().zip(pipes) {
        if let Some(pin) = pin
            && pipe.is_none()
            && !matches!(
                pin.kind(),
                Some(
                    Kind::Timer(_)
                        | Kind::PidFd(_)
                        | Kind::Event(_)
                        | Kind::Sock(_)
                        | Kind::Epoll(_)
                        | Kind::Inotify(_)
                )
            )
        {
            return None;
        }
    }
    th.fork_wait.start_poll();
    Some(th)
}

pub fn ppoll(a: [u64; 6]) -> i64 {
    let (fds, nfds, ts, mask) = (a[0], a[1], a[2], a[3]);
    if nfds > 1 << 20 {
        return -(EINVAL as i64);
    }
    let ns = match timeout_ns(ts) {
        Ok(ns) => ns,
        Err(e) => return e,
    };
    // struct pollfd { int fd; short events; short revents; } on both.
    // SAFETY: guest pollfd array of nfds entries.
    let mut guest = Vec::with_capacity(nfds as usize);
    for index in 0..nfds {
        guest.push(user_read!(fds + index * 8, libc::pollfd));
    }
    let mut pins = Vec::with_capacity(guest.len());
    let mut ptys = Vec::with_capacity(guest.len());
    let mut reaps = Vec::with_capacity(guest.len());
    let mut pipes = Vec::with_capacity(guest.len());
    let mut hangups = None;
    let mut invalid = false;
    let mut host = Vec::with_capacity(guest.len());
    for entry in guest.iter_mut() {
        let mut pin = if entry.fd < 0 {
            None
        } else {
            match super::fdtab::pin_guest(entry.fd) {
                Ok(pin) if !matches!(pin.kind(), Some(super::fdtab::Kind::Path(_))) => Some(pin),
                Ok(_) => {
                    invalid = true;
                    None
                }
                Err(EBADF) => {
                    invalid = true;
                    None
                }
                Err(error) => return -(error as i64),
            }
        };
        let pty = match pin.as_ref().and_then(|pin| pin.kind()) {
            Some(super::fdtab::Kind::Pty(description)) => match description.watch() {
                Ok(watch) => Some(watch),
                Err(error) => return -(error as i64),
            },
            _ => None,
        };
        let fd = pty.as_ref().map_or_else(
            || pin.as_ref().map_or(-1, |pin| pin.descriptor().as_raw_fd()),
            |watch| watch.observation.data().as_raw_fd(),
        );
        let kind = pin.as_ref().and_then(|pin| pin.kind());
        let pipe = pin.as_ref().and_then(|pin| pin.pipe());
        entry.events = asked_events(kind, pipe, entry.events);
        let socket = matches!(
            pin.as_ref().and_then(|pin| pin.kind()),
            Some(super::fdtab::Kind::Sock(_))
        );
        if pty.is_some() {
            pin = None;
        }
        if entry.events & POLLIN != 0 && fd >= 0 {
            super::binder::poll(fd);
        }
        // A pidfd polled for no event reports only its reap, which its
        // reap watch polls readable for: the pidfd is from the exit on.
        let reap = (entry.events & (POLLIN | POLLRDNORM) == 0)
            .then(|| super::wait::reap_watch(entry.fd))
            .flatten();
        host.push(match &reap {
            Some((_, watch)) => libc::pollfd {
                fd: *watch,
                events: libc::POLLIN,
                revents: 0,
            },
            // A socket's or pipe's, its knote in `hangups` instead.
            None if eventless(entry.events) && (socket || pipe.is_some()) => {
                if let Err(error) = Hangups::watch(&mut hangups, fd, host.len()) {
                    return -(error as i64);
                }
                libc::pollfd {
                    fd,
                    events: 0,
                    revents: 0,
                }
            }
            None => libc::pollfd {
                fd,
                events: to_host(entry.events),
                revents: 0,
            },
        });
        reaps.push(reap);
        pipes.push(pipe);
        pins.push(pin);
        ptys.push(pty);
    }
    for watch in ptys.iter().flatten() {
        let Some(notification) = watch.observation.notification() else {
            return -(crate::errno::EIO as i64);
        };
        host.push(libc::pollfd {
            fd: notification.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        });
    }
    host.extend(hangups.as_ref().map(Hangups::pollfd));
    let polling = match watch_signals(&pins, &mut host) {
        Ok(polling) => polling,
        Err(error) => return -(error as i64),
    };
    let log = match watch_log(&pins, &mut host) {
        Ok(log) => log,
        Err(error) => return -(error as i64),
    };
    if pins.iter().flatten().any(super::close_effects::observes) {
        if let Err(error) = super::close_effects::observe_socket() {
            return -(error as i64);
        }
    }
    let mut mask = user_try!(WaitMask::install(mask));
    let sockets = pins
        .iter()
        .flatten()
        .any(|pin| matches!(pin.kind(), Some(super::fdtab::Kind::Sock(_))));
    let writers = room::Writers::of(&host, &pins);
    let mut recheck = unwatched(&writers, &pins, &pipes).then(Recheck::new);
    let t0 = now_ns();
    #[cfg(test)]
    BEFORE_WAIT.with(|hook| {
        let action = hook.borrow_mut().take();
        if let Some(action) = action {
            action();
        }
    });
    loop {
        let left = if ns < 0 {
            -1
        } else {
            (ns - (now_ns() - t0)).max(0)
        };
        if let Some(polling) = &polling {
            polling.sync();
        }
        if let Some(log) = &log {
            log.clear();
        }
        writers.ask(&mut host, &pins);
        let polled = host.len();
        let Peers {
            ready: asked,
            wakes,
        } = user_try!(peers(&pins, &mut host, left != 0));
        if !asked.is_empty() {
            recheck.get_or_insert_with(Recheck::new);
        }
        let wait = sockets
            .then(super::net::shutdown_wait::Wait::poll)
            .flatten();
        // Darwin poll waits for a socket's pending error only through a
        // read or write event (filt_soread, filt_sowrite), which
        // `sock_poll` reports whatever was asked, and never reports an
        // unconnected TCP socket or an error a recvmmsg kept. Checked on
        // each pass, as another thread may take the error, or connect,
        // before it is reported.
        let errored = host.iter().zip(&pins).zip(&guest).any(|((h, pin), g)| {
            (pin.is_some()
                && h.events & (POLLIN | libc::POLLOUT) == 0
                && matches!(
                    super::net::pending_error(h.fd),
                    Some(super::net::Pending::Error(_))
                ))
                || kept(pin.as_ref(), h.fd)
                    .is_some_and(|kept| kept.events as i16 & (g.events | POLLHUP | POLLERR) != 0)
        });
        let timeout = match &mut recheck {
            _ if invalid || errored => 0,
            Some(recheck) => recheck.next(left),
            None => left,
        };
        let peer = if polling.is_none()
            && hangups.is_none()
            && ptys.iter().all(Option::is_none)
            && reaps.iter().all(Option::is_none)
        {
            start_peer_wait(timeout, &pins, &pipes)
        } else {
            None
        };
        let n = host_poll(&mut host, timeout, &mask, &pins);
        host.truncate(polled);
        drop(wakes);
        let shut = n == -(crate::errno::EINTR as i64)
            && wait.as_ref().is_some_and(|wait| wait.poll_interrupted());
        drop(wait);
        if let Some(th) = peer
            && th.fork_wait.end_poll()
        {
            (guest, host, pins, pipes, ptys, reaps) = th
                .fork_wait
                .hold_resources(th, (guest, host, pins, pipes, ptys, reaps));
            if n == -(crate::errno::EINTR as i64) && !super::signal::interrupted(th) {
                for h in &mut host {
                    h.revents = 0;
                }
                continue;
            }
        }
        if shut {
            for h in &mut host {
                h.revents = 0;
            }
            continue;
        }
        // do_poll and do_select look at the files again before a signal.
        if n < 0
            && !(n == -(crate::errno::EINTR as i64)
                && (invalid || errored || hung_up(&host, &pipes)))
        {
            return mask.finish_error(n);
        }
        if let Some(hangups) = &hangups {
            user_try!(hangups.fired(&mut host));
        }
        user_try!(Hangups::rooms(&mut hangups, &mut host, &pipes, left != 0));
        let mut ready = 0;
        for ((((g, h), pin), pty), pipe) in guest
            .iter_mut()
            .zip(&mut host)
            .zip(&pins)
            .zip(&ptys)
            .zip(&pipes)
        {
            if g.fd >= 0 && pin.is_none() && pty.is_none() {
                g.revents = POLLNVAL;
                ready += 1;
                continue;
            }
            signal_revents(pin.as_ref(), h);
            if let Some(watch) = pty {
                h.revents = watch.events(h.revents);
            }
            inotify_revents(h);
            if let Some(events) = super::fuse_device::readiness(h.fd) {
                h.revents = match events {
                    Ok(events) => events,
                    Err(_) => POLLERR,
                };
            }
            if let Some(end) = pipe.filter(|_| h.revents & POLLHUP != 0) {
                h.revents = pipe_revents(end.end, h.fd, h.revents);
            }
            missed_revents(pin.as_ref(), *pipe, h, &asked);
            g.revents = guest_revents(g.fd, pin.as_ref(), h, g.events);
            if g.revents != 0 {
                ready += 1;
            }
        }
        if ready > 0 || n == 0 && !errored && recheck.is_none() || left == 0 {
            user_try!(update_timeout(ts, t0));
            for (index, entry) in guest.iter().enumerate() {
                user_write!(fds + index as u64 * 8 + 6, i16, entry.revents);
            }
            return ready;
        }
        for h in &mut host {
            h.revents = 0;
        }
    }
}

pub fn pselect6(a: [u64; 6]) -> i64 {
    let (nfds, sets, ts, sig) = (a[0] as usize, [a[1], a[2], a[3]], a[4], a[5]);
    if nfds > 1 << 20 {
        return -(EINVAL as i64);
    }
    let ns = match timeout_ns(ts) {
        Ok(ns) => ns,
        Err(e) => return e,
    };
    let mut input_sets = Vec::new();
    for set in sets {
        let bytes = if set == 0 {
            vec![0; nfds.div_ceil(64) * 8]
        } else {
            user_try!(super::user_memory::read_exact(set, nfds.div_ceil(64) * 8))
        };
        input_sets.push(bytes);
    }
    let wanted = [POLLIN, POLLOUT, POLLPRI];
    let mut host = Vec::new();
    let mut pins = Vec::new();
    let mut ptys = Vec::new();
    let mut guest_fds = Vec::new();
    let mut pipes = Vec::new();
    for fd in 0..nfds {
        let mut ev = 0;
        for (s, w) in input_sets.iter().zip(wanted) {
            if s[fd / 8] & (1 << (fd % 8)) != 0 {
                ev |= w;
            }
        }
        if ev != 0 {
            let pin = match super::fdtab::pin_guest(fd as i32) {
                Ok(pin) => pin,
                Err(error) => return -(error as i64),
            };
            if matches!(pin.kind(), Some(super::fdtab::Kind::Path(_))) {
                return -(EBADF as i64);
            }
            let pty = match pin.kind() {
                Some(super::fdtab::Kind::Pty(description)) => match description.watch() {
                    Ok(watch) => Some(watch),
                    Err(error) => return -(error as i64),
                },
                _ => None,
            };
            let host_fd = pty.as_ref().map_or_else(
                || pin.descriptor().as_raw_fd(),
                |watch| watch.observation.data().as_raw_fd(),
            );
            if ev & POLLIN != 0 {
                super::binder::poll(host_fd);
            }
            let pipe = pin.pipe();
            ev = to_host(asked_events(pin.kind(), pipe, ev));
            host.push(libc::pollfd {
                fd: host_fd,
                events: ev,
                revents: 0,
            });
            guest_fds.push((fd, ev));
            pipes.push(pipe);
            pins.push(if pty.is_none() { Some(pin) } else { None });
            ptys.push(pty);
        }
    }
    for watch in ptys.iter().flatten() {
        let Some(notification) = watch.observation.notification() else {
            return -(crate::errno::EIO as i64);
        };
        host.push(libc::pollfd {
            fd: notification.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        });
    }
    // The 6th argument is { const sigset_t *ss; size_t ss_len; }.
    let mask = if sig == 0 {
        0
    } else {
        // SAFETY: guest struct.
        user_read!(sig, u64)
    };
    let polling = match watch_signals(&pins, &mut host) {
        Ok(polling) => polling,
        Err(error) => return -(error as i64),
    };
    let log = match watch_log(&pins, &mut host) {
        Ok(log) => log,
        Err(error) => return -(error as i64),
    };
    if pins.iter().flatten().any(super::close_effects::observes) {
        if let Err(error) = super::close_effects::observe_socket() {
            return -(error as i64);
        }
    }
    let mut mask = user_try!(WaitMask::install(mask));
    let sockets = pins
        .iter()
        .flatten()
        .any(|pin| matches!(pin.kind(), Some(super::fdtab::Kind::Sock(_))));
    let writers = room::Writers::of(&host, &pins);
    let mut recheck = unwatched(&writers, &pins, &pipes).then(Recheck::new);
    let mut hangups: Option<Hangups> = None;
    let t0 = now_ns();
    loop {
        let left = if ns < 0 {
            -1
        } else {
            (ns - (now_ns() - t0)).max(0)
        };
        if let Some(polling) = &polling {
            polling.sync();
        }
        if let Some(log) = &log {
            log.clear();
        }
        writers.ask(&mut host, &pins);
        let polled = host.len();
        let Peers {
            ready: asked,
            wakes,
        } = user_try!(peers(&pins, &mut host, left != 0));
        if !asked.is_empty() {
            recheck.get_or_insert_with(Recheck::new);
        }
        let wait = sockets
            .then(super::net::shutdown_wait::Wait::poll)
            .flatten();
        // Darwin never reports what a socket polls from state this layer
        // keeps, nor an error a recvmmsg kept, for the sets asked:
        // POLLIN_SET (IN, HUP, ERR) and POLLOUT_SET (OUT, ERR), not
        // POLLEX_SET.
        let unconnected = host.iter().zip(&pins).any(|(h, pin)| {
            let read = h.events & libc::POLLIN != 0;
            let write = h.events & libc::POLLOUT != 0;
            kept(pin.as_ref(), h.fd).is_some_and(|kept| {
                let events = kept.events as i16;
                read && events & (POLLIN | POLLHUP | POLLERR) != 0
                    || write && events & (POLLOUT | POLLERR) != 0
            })
        });
        let timeout = match &mut recheck {
            _ if unconnected => 0,
            Some(recheck) => recheck.next(left),
            None => left,
        };
        let peer = if polling.is_none() && ptys.iter().all(Option::is_none) {
            start_peer_wait(timeout, &pins, &pipes)
        } else {
            None
        };
        let n = host_poll(&mut host, timeout, &mask, &pins);
        host.truncate(polled);
        drop(wakes);
        let shut = n == -(crate::errno::EINTR as i64)
            && wait.as_ref().is_some_and(|wait| wait.poll_interrupted());
        drop(wait);
        if let Some(th) = peer
            && th.fork_wait.end_poll()
        {
            (input_sets, host, pins, pipes, ptys, guest_fds) = th
                .fork_wait
                .hold_resources(th, (input_sets, host, pins, pipes, ptys, guest_fds));
            if n == -(crate::errno::EINTR as i64) && !super::signal::interrupted(th) {
                for h in &mut host {
                    h.revents = 0;
                }
                continue;
            }
        }
        if shut {
            for h in &mut host {
                h.revents = 0;
            }
            continue;
        }
        // do_poll and do_select look at the files again before a signal.
        if n < 0 && !(n == -(crate::errno::EINTR as i64) && (unconnected || hung_up(&host, &pipes)))
        {
            return mask.finish_error(n);
        }
        if let Some(hangups) = &hangups {
            user_try!(hangups.fired(&mut host));
        }
        user_try!(Hangups::rooms(&mut hangups, &mut host, &pipes, left != 0));
        for descriptor in &mut host {
            if let Some(events) = super::fuse_device::readiness(descriptor.fd) {
                descriptor.revents = match events {
                    Ok(events) => events,
                    Err(_) => POLLERR,
                };
            }
        }
        for (((descriptor, watch), pin), pipe) in host.iter_mut().zip(&ptys).zip(&pins).zip(&pipes)
        {
            if let Some(watch) = watch {
                descriptor.revents = watch.events(descriptor.revents);
            }
            signal_revents(pin.as_ref(), descriptor);
            if let Some(end) = pipe.filter(|_| descriptor.revents & POLLHUP != 0) {
                descriptor.revents = pipe_revents(end.end, descriptor.fd, descriptor.revents);
            }
            missed_revents(pin.as_ref(), *pipe, descriptor, &asked);
            inotify_revents(descriptor);
        }
        if host.iter().any(|p| p.revents & POLLNVAL != 0) {
            return -(EBADF as i64);
        }
        let mut output_sets = vec![vec![0u8; nfds.div_ceil(64) * 8]; 3];
        let mut count = 0;
        for ((p, &(fd, asked)), pin) in host.iter().zip(&guest_fds).zip(&pins) {
            // POLLIN_SET, POLLOUT_SET and POLLEX_SET of what poll reports.
            let revents = guest_revents(fd as i32, pin.as_ref(), p, asked);
            let hits = [
                revents & (POLLIN | POLLHUP | POLLERR) != 0,
                revents & (POLLOUT | POLLERR) != 0,
                revents & POLLPRI != 0,
            ];
            for (index, hit) in hits.into_iter().enumerate() {
                if input_sets[index][fd / 8] & (1 << (fd % 8)) != 0 && hit {
                    // SAFETY: guest fd_set word covering fd.
                    output_sets[index][fd / 8] |= 1 << (fd % 8);
                    count += 1;
                }
            }
        }
        // A wake token, a pty notification or an inotify note with nothing
        // ready: wait on.
        if count > 0 || n == 0 && !unconnected && recheck.is_none() || left == 0 {
            user_try!(update_timeout(ts, t0));
            for (set, bytes) in sets.iter().zip(&output_sets) {
                if *set != 0 {
                    user_try!(super::user_memory::write_exact(*set, bytes));
                }
            }
            return count;
        }
        for descriptor in &mut host {
            descriptor.revents = 0;
        }
    }
}

#[cfg(test)]
mod pin_tests;

#[cfg(test)]
mod reportable_tests;
