//! An interest and the kqueue changes that stand for it.

use super::*;

#[derive(Clone, Copy)]
pub(super) struct Interest {
    pub(super) generation: u64,
    pub(super) events: u32,
    pub(super) data: u64,
    /// Delivered with EPOLLONESHOT and not re-armed yet.
    pub(super) disabled: bool,
    /// An edge-triggered signalfd: the [`crate::sys::signalfd::notified`] count
    /// it was last reported at, as `ep_poll_callback` queues it again only
    /// on a newer wakeup.
    pub(super) seen: u64,
    /// The shutdowns ([`crate::sys::net::unconnected`]) an edge-triggered
    /// interest in an unconnected TCP socket was reported at since its
    /// last change: only a `shutdown` queues it again (`sk_state_change`)
    /// until the socket leaves `TCP_CLOSE`. Some(0) once an edge-triggered
    /// interest in a bpf map or the kernel log was ([`polled_files`]). In an
    /// epoll, the [`crate::sys::signalfd::notified`] count one of its
    /// signalfds was reported at.
    pub(super) reported: Option<u64>,
    /// An AF_UNIX datagram socket's, found full at its peer
    /// ([`crate::sys::net::full`]), but for an edge: its EVFILT_WRITE knote
    /// is disabled if it fires, and added again once there is room.
    pub(super) stalled: bool,
}

impl Interest {
    pub(super) fn current(&self, fd: i32) -> bool {
        self.generation == generation(fd)
    }

    /// Whether an edge-triggered interest in an unconnected socket was
    /// reported at its `shutdown`s already.
    pub(super) fn edge_reported(&self, shutdown: u64) -> bool {
        self.events & EPOLLET != 0 && self.reported == Some(shutdown)
    }
    pub(super) fn wants_read(&self) -> bool {
        self.events & (EPOLLIN | EPOLLRDNORM | EPOLLRDHUP | EPOLLPRI) != 0
    }
    pub(super) fn wants_write(&self) -> bool {
        self.events & (EPOLLOUT | EPOLLWRNORM | EPOLLWRBAND) != 0
    }
    /// Whether the interest has an EVFILT_READ knote: one that wants no
    /// filter keeps one, so that closing the fd still drops it.
    pub(super) fn read_knote(&self) -> bool {
        self.wants_read() || !self.wants_write()
    }
    /// Whether the interest is only for the EPOLLERR and EPOLLHUP that
    /// `ep_item_poll` always reports. Its EVFILT_READ knote's low-water
    /// mark is out of reach, but Darwin caps it at the buffer's size, so a
    /// full buffer fires it too: the knote is edge-triggered, ignored
    /// unless at EOF, and armed again after a hangup it reports, which
    /// stays level-triggered.
    pub(super) fn hangup_only(&self) -> bool {
        !self.wants_read() && !self.wants_write() && self.events & (EPOLLERR | EPOLLHUP) != 0
    }
}

pub(super) fn pty_ctl(
    ep: &Arc<Epoll>,
    epfd: i32,
    fd: i32,
    op: u64,
    event: impl FnOnce() -> Result<[u64; 2], i32>,
    description: &Arc<crate::sys::pty_owner::Description>,
) -> i64 {
    let watch = match description.watch() {
        Ok(watch) => Arc::new(watch),
        Err(error) => return -(error as i64),
    };
    let identity =
        match aim_storage::inode_lease::Identity::from_fd(watch.observation.status.descriptor()) {
            Ok(identity) => identity,
            Err(error) => {
                return -(errno::from_darwin(error.raw_os_error().unwrap_or(libc::EIO)) as i64);
            }
        };
    let new = if op == EPOLL_CTL_DEL {
        None
    } else {
        let raw = user_try!(event());
        Some(Interest {
            generation: generation(fd),
            events: raw[0] as u32 & !EPOLLWRBAND,
            data: raw[1],
            disabled: false,
            seen: 0,
            reported: None,
            stalled: false,
        })
    };
    let mut retired = None;
    let guard = fdtab::lifecycle();
    if !fdtab::visible(epfd)
        || !fdtab::visible(fd)
        || !matches!(fdtab::get(epfd),Some(Kind::Epoll(current))if Arc::ptr_eq(&current,ep))
        || !matches!(fdtab::get(fd),Some(Kind::Pty(current))if Arc::ptr_eq(&current,description))
    {
        return -(EBADF as i64);
    }
    let mut interests = ep.ptys.lock().unwrap();
    let index = interests
        .iter()
        .position(|interest| interest.fd == fd && interest.identity == identity);
    if exclusive_invalid(
        op,
        new.as_ref(),
        index.map(|index| &interests[index].interest),
        false,
    ) {
        return -(EINVAL as i64);
    }
    match op {
        EPOLL_CTL_ADD if index.is_some() => return -(EEXIST as i64),
        EPOLL_CTL_MOD | EPOLL_CTL_DEL if index.is_none() => return -(ENOENT as i64),
        EPOLL_CTL_ADD | EPOLL_CTL_MOD | EPOLL_CTL_DEL => {}
        _ => return -(EINVAL as i64),
    }
    // Retire the spare watch after lifecycle admission; its private FDs use the same lock.
    let active = index
        .map(|index| interests[index].watch.clone())
        .unwrap_or_else(|| watch.clone());
    let tag = match index {
        Some(index) => interests[index].tag,
        None => match NEXT_PTY_TAG.try_update(
            std::sync::atomic::Ordering::Relaxed,
            std::sync::atomic::Ordering::Relaxed,
            |tag| tag.checked_add(1),
        ) {
            Ok(tag) => tag,
            Err(_) => {
                drop(interests);
                drop(guard);
                drop(active);
                return -(errno::from_darwin(libc::EOVERFLOW) as i64);
            }
        },
    };
    let result = apply(
        epfd,
        &pty_changes(
            &active,
            tag,
            index.map(|index| &interests[index].interest),
            new.as_ref(),
        ),
    );
    if result < 0 {
        drop(interests);
        drop(guard);
        drop(active);
        return result;
    }
    match (index, new) {
        (Some(index), Some(interest)) => interests[index].interest = interest,
        (Some(index), None) => retired = Some(interests.remove(index)),
        (None, Some(interest)) => interests.push(PtyInterest {
            tag,
            fd,
            identity,
            watch: active.clone(),
            interest,
        }),
        _ => {}
    }
    drop(interests);
    drop(guard);
    drop(retired);
    trace_ctl(epfd, op, fd, new);
    0
}

pub(super) fn pty_changes(
    watch: &crate::sys::pty_owner::Watch,
    tag: u64,
    old: Option<&Interest>,
    new: Option<&Interest>,
) -> Vec<libc::kevent> {
    use std::os::fd::AsRawFd;
    let data = watch.observation.data().as_raw_fd();
    let mut changes = changes(data, None, old, new);
    if let Some(notification) = watch.observation.notification() {
        let fd = notification.as_raw_fd();
        if old.is_some() {
            changes.push(kev(fd, libc::EVFILT_READ, libc::EV_DELETE));
        }
        if let Some(interest) = new {
            let flags = libc::EV_ADD
                | if interest.disabled {
                    libc::EV_DISABLE
                } else {
                    libc::EV_ENABLE
                }
                | if interest.events & EPOLLET != 0 {
                    libc::EV_CLEAR
                } else {
                    0
                }
                | if interest.events & EPOLLONESHOT != 0 {
                    libc::EV_DISPATCH
                } else {
                    0
                };
            changes.push(kev(fd, libc::EVFILT_READ, flags));
        }
    }
    for change in &mut changes {
        change.udata = tag as *mut _;
    }
    changes
}

pub(super) fn kev(fd: i32, filter: i16, flags: u16) -> libc::kevent {
    libc::kevent {
        ident: fd as usize,
        filter,
        flags: flags | libc::EV_RECEIPT,
        fflags: 0,
        data: 0,
        udata: std::ptr::null_mut(),
    }
}

const EVENT_WRITE: usize = 1 << (usize::BITS - 1);

pub(super) fn guest_event(mut k: libc::kevent) -> libc::kevent {
    if k.filter == libc::EVFILT_WRITE && k.udata as usize & EVENT_WRITE != 0 {
        k.ident = k.udata as usize & !EVENT_WRITE;
        k.udata = std::ptr::null_mut();
    }
    k
}

/// What fired in `kq` now, at most `room` of it. A signal, which is no
/// answer, may end even a read that does not wait.
pub(super) fn fired(kq: i32, room: usize) -> Result<Vec<libc::kevent>, errno::Errno> {
    let mut kevs = Vec::with_capacity(room);
    let zero = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    loop {
        // SAFETY: an output array with `room` free entries, of which the
        // kernel fills the first n.
        let n = unsafe {
            libc::kevent(
                kq,
                std::ptr::null(),
                0,
                kevs.as_mut_ptr(),
                room as i32,
                &zero,
            )
        };
        if n >= 0 {
            // SAFETY: as above.
            unsafe { kevs.set_len(n as usize) };
            return Ok(kevs);
        }
        match errno::last() {
            errno::EINTR => {}
            error => return Err(error),
        }
    }
}

/// Apply `changes` to `kq`; the first error other than a missing knote on
/// delete, as a negative Linux errno.
pub(super) fn apply(kq: i32, changes: &[libc::kevent]) -> i64 {
    if changes.is_empty() {
        return 0;
    }
    let mut translated = std::borrow::Cow::Borrowed(changes);
    for (index, k) in changes.iter().enumerate() {
        if k.filter == libc::EVFILT_WRITE
            && k.udata.is_null()
            && let Some(Kind::Event(e)) = fdtab::get(k.ident as i32)
        {
            let change = &mut translated.to_mut()[index];
            change.ident = match e.write_alias(k.ident as i32) {
                Ok(fd) => fd as usize,
                Err(err) => return -(err as i64),
            };
            change.udata = (EVENT_WRITE | k.ident) as *mut _;
        }
    }
    let changes = translated.as_ref();
    let mut out = changes.to_vec();
    let zero = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: change and receipt arrays of equal length.
    let n = unsafe {
        libc::kevent(
            kq,
            changes.as_ptr(),
            changes.len() as i32,
            out.as_mut_ptr(),
            out.len() as i32,
            &zero,
        )
    };
    if n < 0 {
        return -(errno::last() as i64);
    }
    for (c, r) in changes.iter().zip(&out[..n as usize]) {
        if r.flags & libc::EV_ERROR != 0 && r.data != 0 {
            if c.flags & libc::EV_DELETE != 0 && r.data == libc::ENOENT as isize {
                continue;
            }
            if r.data == libc::EINVAL as isize
                && c.filter == libc::EVFILT_READ
                && c.flags & libc::EV_ADD != 0
                && matches!(
                    fdtab::get(c.ident as i32),
                    Some(Kind::Epoll(_) | Kind::Inotify(_) | Kind::PidFd(_))
                )
            {
                match super::nesting::add_raised(kq, c) {
                    Ok(()) => continue,
                    Err(error) => return -(error as i64),
                }
            }
            return -(errno::from_darwin(r.data as i32) as i64);
        }
    }
    0
}

/// The knote changes that make `kq` match `new` for `fd` (from `old`),
/// and for a pidfd's on `reap`, its interest's alias of the reap watch.
/// Darwin keeps a knote's EV_CLEAR/EV_DISPATCH from its creation, so a
/// modified interest replaces its knotes.
pub(super) fn changes(
    fd: i32,
    reap: Option<i32>,
    old: Option<&Interest>,
    new: Option<&Interest>,
) -> Vec<libc::kevent> {
    // Shared memory and `/dev/random` descriptors cannot carry knotes. polled_files checks
    // the live map on each wait and Interest::current rejects reused slots.
    let kind = fdtab::get(fd);
    if let Some(Kind::Event(e)) = &kind
        && new.is_some_and(Interest::wants_read)
    {
        e.observe(fd);
    }
    if matches!(kind, Some(Kind::Bpf(_)))
        || crate::sys::poll::devices::always(fd, kind.as_ref()).is_some()
    {
        return Vec::new();
    }
    // The kernel log's too, woken by one knote on its ring for all of the
    // epoll's interests, which stays: a wake with nothing ready waits on.
    if matches!(kind, Some(Kind::Kmsg(_))) {
        return new
            .and_then(|_| crate::sys::kmsg::change())
            .into_iter()
            .collect();
    }
    let mut v = Vec::new();
    let pipe = new.is_some_and(Interest::wants_write)
        && crate::sys::poll::pipe(fd, kind.as_ref()).is_some_and(|pipe| !pipe.named);
    for (filter, want) in [
        (
            libc::EVFILT_READ,
            Interest::read_knote as fn(&Interest) -> bool,
        ),
        (libc::EVFILT_WRITE, Interest::wants_write),
    ] {
        if old.is_some_and(want) {
            v.push(kev(fd, filter, libc::EV_DELETE));
        }
        if let Some(n) = new.filter(|n| want(n)) {
            let hangup = filter == libc::EVFILT_READ && n.hangup_only();
            let mut f = libc::EV_ADD;
            f |= if n.disabled || filter == libc::EVFILT_READ && !n.wants_read() && !hangup {
                libc::EV_DISABLE
            } else {
                libc::EV_ENABLE
            };
            if n.events & EPOLLET != 0 || hangup {
                f |= libc::EV_CLEAR;
            }
            if n.events & EPOLLONESHOT != 0 {
                f |= libc::EV_DISPATCH;
            }
            let mut k = kev(fd, filter, f);
            if hangup {
                k.fflags = libc::NOTE_LOWAT;
                k.data = isize::MAX;
            }
            if filter == libc::EVFILT_WRITE && pipe {
                k.fflags = libc::NOTE_LOWAT;
                k.data = crate::sys::poll::PIPE_BUF as isize;
            }
            v.push(k);
        }
    }
    // A pidfd's reap is its reap watch's, as the pidfd itself polls
    // readable from the exit on.
    if let Some(reap) = reap {
        if old.is_some() {
            v.push(kev(reap, libc::EVFILT_READ, libc::EV_DELETE));
        }
        if let Some(n) = new {
            let mut f = libc::EV_ADD;
            f |= if n.disabled {
                libc::EV_DISABLE
            } else {
                libc::EV_ENABLE
            };
            if n.events & EPOLLET != 0 {
                f |= libc::EV_CLEAR;
            }
            if n.events & EPOLLONESHOT != 0 {
                f |= libc::EV_DISPATCH;
            }
            v.push(kev(reap, libc::EVFILT_READ, f));
        }
    }
    v
}
