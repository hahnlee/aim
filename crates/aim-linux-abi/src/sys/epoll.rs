//! epoll over kqueue (after FreeBSD's Linuxulator, `linux_event.c`,
//! BSD-2-Clause).
//!
//! - An epoll fd is a kqueue; an interest becomes EVFILT_READ and/or
//!   EVFILT_WRITE knotes with the fd as ident. Level-triggered is kqueue's
//!   default, EPOLLET maps to EV_CLEAR and EPOLLONESHOT to EV_DISPATCH (the
//!   sibling filter is disabled on delivery, as epoll disables the whole
//!   interest). EPOLLEXCLUSIVE is checked as epoll_ctl(2) checks it; each
//!   attached epoll then still receives the wakeup, which is the "one or
//!   more" the flag allows.
//! - A kqueue is itself pollable, so epoll fds nest and work in poll().
//! - A signalfd's socket shows only the process's pending signals. An
//!   epoll_wait reads each signalfd in its interest list as the waiter
//!   (`ep_item_poll` runs `signalfd_poll` in the waiter's context), waiting
//!   on the kqueue and its thread's wake token together. A poll of the
//!   epoll fd, or an epoll watching it, sees only the socket.
//! - The interest list is kept here too: Darwin does not inherit kqueues
//!   across fork, so a fork child rebuilds each one on the same fd number.
//!   Closing an fd drops its knotes and invalidates its saved interests.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};

use super::fdtab::{self, Kind};
use super::shared_files::{Queue, Transaction};
use super::wait::ReapAlias;
use crate::errno::{self, EBADF, EEXIST, EINVAL, ENOENT, EPERM};

// Each receipt cohort is bounded independently, including busy level-triggered waits.
fn trace_receipt(counter: &std::sync::atomic::AtomicUsize) -> bool {
    super::tracing()
        && counter
            .fetch_update(
                std::sync::atomic::Ordering::Relaxed,
                std::sync::atomic::Ordering::Relaxed,
                |n| (n < 64).then_some(n + 1),
            )
            .is_ok()
}
static TRACE_CTL: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
static TRACE_WAIT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
fn trace_ctl(epfd: i32, op: u64, fd: i32, interest: Option<Interest>) {
    if trace_receipt(&TRACE_CTL) {
        crate::diag!(
            "epoll receipt pid={} tid={} ctl epfd={epfd} op={op} fd={fd} interest={:?}",
            unsafe { libc::getpid() },
            super::thread::host_tid(),
            interest.map(|i| (i.events, i.data))
        );
    }
}
fn trace_wait(epfd: i32, kevs: &[libc::kevent], out: &[(i32, u32, u64)]) {
    if !trace_receipt(&TRACE_WAIT) {
        return;
    }
    crate::diag!(
        "epoll receipt pid={} tid={} wait epfd={epfd} backend={} returned={} shown_max=16",
        unsafe { libc::getpid() },
        super::thread::host_tid(),
        kevs.len(),
        out.len()
    );
    for k in kevs.iter().take(16) {
        let (ident, filter, flags, fflags, data, udata) = (
            k.ident,
            k.filter,
            k.flags,
            k.fflags,
            k.data,
            k.udata as usize,
        );
        crate::diag!(
            "epoll backend epfd={epfd} ident={} filter={} flags={:#x} fflags={:#x} data={} udata={:#x}",
            ident,
            filter,
            flags,
            fflags,
            data,
            udata
        );
    }
    for &(fd, mask, data) in out.iter().take(16) {
        crate::diag!("epoll returned epfd={epfd} fd={fd} mask={mask:#x} data={data:#x}");
    }
}

const EPOLLIN: u32 = 0x1;
const EPOLLPRI: u32 = 0x2;
const EPOLLOUT: u32 = 0x4;
const EPOLLERR: u32 = 0x8;
const EPOLLHUP: u32 = 0x10;
const EPOLLRDNORM: u32 = 0x40;
const EPOLLWRNORM: u32 = 0x100;
const EPOLLWRBAND: u32 = 0x200;
const EPOLLRDHUP: u32 = 0x2000;
const EPOLLEXCLUSIVE: u32 = 1 << 28;
const EPOLLWAKEUP: u32 = 1 << 29;
const EPOLLONESHOT: u32 = 1 << 30;
const EPOLLET: u32 = 1 << 31;

const EPOLL_CTL_ADD: u64 = 1;
const EPOLL_CTL_DEL: u64 = 2;
const EPOLL_CTL_MOD: u64 = 3;
const EPOLL_CLOEXEC: u64 = 0o2000000;
/// `EPOLLEXCLUSIVE_OK_BITS` (`fs/eventpoll.c`).
const EPOLLEXCLUSIVE_OK_BITS: u32 =
    EPOLLIN | EPOLLOUT | EPOLLERR | EPOLLHUP | EPOLLWAKEUP | EPOLLET | EPOLLEXCLUSIVE;

/// do_epoll_ctl's EINVAL for EPOLLEXCLUSIVE: only ADD takes it, not for an
/// epoll target, and with no events beyond EPOLLEXCLUSIVE_OK_BITS; and an
/// exclusive attachment is never modified.
fn exclusive_invalid(op: u64, new: Option<&Interest>, old: Option<&Interest>, epoll: bool) -> bool {
    let asked = new.is_some_and(|n| n.events & EPOLLEXCLUSIVE != 0);
    (asked
        && (op == EPOLL_CTL_MOD
            || epoll
            || new.is_some_and(|n| n.events & !EPOLLEXCLUSIVE_OK_BITS != 0)))
        || op == EPOLL_CTL_MOD && old.is_some_and(|o| o.events & EPOLLEXCLUSIVE != 0)
}

#[derive(Clone, Copy)]
struct Interest {
    generation: u64,
    events: u32,
    data: u64,
    /// Delivered with EPOLLONESHOT and not re-armed yet.
    disabled: bool,
    /// An edge-triggered signalfd: the [`super::signalfd::notified`] count
    /// it was last reported at, as `ep_poll_callback` queues it again only
    /// on a newer wakeup.
    seen: u64,
    /// The shutdowns ([`super::net::unconnected`]) an edge-triggered
    /// interest in an unconnected TCP socket was reported at since its
    /// last change: only a `shutdown` queues it again (`sk_state_change`)
    /// until the socket leaves `TCP_CLOSE`. Some(0) once an edge-triggered
    /// interest in a bpf map was reported ([`polled_maps`]).
    reported: Option<u32>,
}

impl Interest {
    fn current(&self, fd: i32) -> bool {
        self.generation == generation(fd)
    }

    /// Whether an edge-triggered interest in an unconnected socket was
    /// reported at its `shutdown`s already.
    fn edge_reported(&self, shutdown: u32) -> bool {
        self.events & EPOLLET != 0 && self.reported == Some(shutdown)
    }
    fn wants_read(&self) -> bool {
        self.events & (EPOLLIN | EPOLLRDNORM | EPOLLRDHUP | EPOLLPRI) != 0
    }
    fn wants_write(&self) -> bool {
        self.events & (EPOLLOUT | EPOLLWRNORM | EPOLLWRBAND) != 0
    }
    /// Whether the interest has an EVFILT_READ knote: one that wants no
    /// filter keeps one, so that closing the fd still drops it.
    fn read_knote(&self) -> bool {
        self.wants_read() || !self.wants_write()
    }
    /// Whether the interest is only for the EPOLLERR and EPOLLHUP that
    /// `ep_item_poll` always reports. Its EVFILT_READ knote's low-water
    /// mark is out of reach, but Darwin caps it at the buffer's size, so a
    /// full buffer fires it too: the knote is edge-triggered, ignored
    /// unless at EOF, and armed again after a hangup it reports, which
    /// stays level-triggered.
    fn hangup_only(&self) -> bool {
        !self.wants_read() && !self.wants_write() && self.events & (EPOLLERR | EPOLLHUP) != 0
    }
}
fn pty_ctl(
    ep: &Arc<Epoll>,
    epfd: i32,
    fd: i32,
    op: u64,
    event: impl FnOnce() -> Result<[u64; 2], i32>,
    description: &Arc<super::pty_owner::Description>,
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
        None => match NEXT_PTY_TAG.fetch_update(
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

pub struct Epoll {
    id: u64,
    group: std::sync::OnceLock<Arc<Queue>>,
    remote: AtomicBool,
    turn: AtomicU64,
    interest: Mutex<HashMap<i32, Interest>>,
    /// The pidfd interests' own fds of their reap watches.
    reaps: Mutex<HashMap<i32, ReapAlias>>,
    ptys: Mutex<Vec<PtyInterest>>,
}
struct PtyInterest {
    tag: u64,
    fd: i32,
    identity: aim_storage::inode_lease::Identity,
    watch: Arc<super::pty_owner::Watch>,
    interest: Interest,
}
static NEXT_PTY_TAG: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
fn pty_changes(
    watch: &super::pty_owner::Watch,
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

fn kev(fd: i32, filter: i16, flags: u16) -> libc::kevent {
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
fn guest_event(mut k: libc::kevent) -> libc::kevent {
    if k.filter == libc::EVFILT_WRITE && k.udata as usize & EVENT_WRITE != 0 {
        k.ident = k.udata as usize & !EVENT_WRITE;
        k.udata = std::ptr::null_mut();
    }
    k
}

/// Apply `changes` to `kq`; the first error other than a missing knote on
/// delete, as a negative Linux errno.
fn apply(kq: i32, changes: &[libc::kevent]) -> i64 {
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
            return -(errno::from_darwin(r.data as i32) as i64);
        }
    }
    0
}

/// The knote changes that make `kq` match `new` for `fd` (from `old`),
/// and for a pidfd's on `reap`, its interest's alias of the reap watch.
/// Darwin keeps a knote's EV_CLEAR/EV_DISPATCH from its creation, so a
/// modified interest replaces its knotes.
fn changes(
    fd: i32,
    reap: Option<i32>,
    old: Option<&Interest>,
    new: Option<&Interest>,
) -> Vec<libc::kevent> {
    // Shared memory descriptors cannot carry knotes. polled_maps checks
    // the live map on each wait and Interest::current rejects reused slots.
    let kind = fdtab::get(fd);
    if let Some(Kind::Event(e)) = &kind
        && new.is_some_and(Interest::wants_read)
    {
        e.observe(fd);
    }
    if matches!(kind, Some(Kind::Bpf(_))) {
        return Vec::new();
    }
    let mut v = Vec::new();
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

// Even a kevent change with no action flags can requeue a still-readable
// EV_CLEAR knote. Detect stale registrations without touching the queue,
// including when a duplicate ADD must just return EEXIST.
static SLOTS: [AtomicU64; fdtab::SLOW_FDS] = [const { AtomicU64::new(0) }; fdtab::SLOW_FDS];
static HIGH: LazyLock<Mutex<HashMap<i32, u64>>> = LazyLock::new(Default::default);

fn generation(fd: i32) -> u64 {
    if let Some(slot) = SLOTS.get(fd as usize) {
        return slot.load(Ordering::Relaxed);
    }
    HIGH.lock().unwrap().get(&fd).copied().unwrap_or(0)
}

pub(super) fn on_close(fd: i32) {
    if let Some(slot) = SLOTS.get(fd as usize) {
        slot.fetch_add(1, Ordering::Relaxed);
    } else {
        *HIGH.lock().unwrap().entry(fd).or_default() += 1;
    }
}

fn epoll_of(epfd: i32) -> Result<Arc<Epoll>, i64> {
    if super::fs::is_path_fd(epfd) {
        return Err(-(EBADF as i64));
    }
    match fdtab::get(epfd) {
        Some(Kind::Epoll(e)) => Ok(e),
        // SAFETY: plain fcntl to tell EBADF from EINVAL.
        _ if unsafe { libc::fcntl(epfd, libc::F_GETFD) } < 0 => Err(-(EBADF as i64)),
        _ => Err(-(EINVAL as i64)),
    }
}

// Darwin reports the same zero inode for all kqueues. Give their
// descriptions an identity carried by fork, exec and dup.
pub(super) fn queue_id() -> u64 {
    // Exec can retain queues while resetting process-local counters.
    let mut id = 0u64;
    while id == 0 {
        // SAFETY: the buffer is exactly one local u64.
        unsafe { libc::arc4random_buf(std::ptr::addr_of_mut!(id).cast(), size_of_val(&id)) };
    }
    id
}

pub(super) type Target = (i32, u64);

pub(super) fn target(fd: i32) -> Result<Target, i32> {
    if !fdtab::visible(fd) {
        return Err(EBADF);
    }
    match fdtab::get(fd) {
        Some(Kind::Epoll(ep)) => Ok((i32::MIN, ep.id)),
        Some(Kind::Inotify(ino)) => Ok((i32::MIN, ino.id)),
        Some(Kind::PidFd(pid)) => Ok((i32::MIN, pid.id)),
        _ => {
            // SAFETY: fstat fills a local record. Pipes and sockets carry
            // their inode across dup and fork.
            let mut st = unsafe { std::mem::zeroed::<libc::stat>() };
            if unsafe { libc::fstat(fd, &mut st) } < 0 {
                return Err(errno::last());
            }
            Ok((st.st_dev, st.st_ino))
        }
    }
}

// Never apply a change to a different file reusing the sender's slot.
pub(super) fn peer_target(group: u64, fd: i32, key: Target) -> Option<i32> {
    if group == 0 || target(fd) == Ok(key) {
        return Some(fd);
    }
    super::fd_visibility::visible()
        .into_iter()
        .find(|&other| target(other) == Ok(key))
}

// The group follows the open description, not the descriptor number.
pub(super) fn fork_groups(private: bool) -> Result<Vec<Transaction>, i32> {
    let mut groups = Vec::new();
    for (fd, kind) in fdtab::fds_where(|k| matches!(k, Kind::Epoll(_) | Kind::Inotify(_))) {
        if !fdtab::visible(fd) {
            continue;
        }
        let (id, cell) = match &kind {
            Kind::Epoll(ep) => (ep.id, &ep.group),
            Kind::Inotify(ino) => {
                ino.share_owner()?;
                (ino.id, &ino.group)
            }
            _ => unreachable!(),
        };
        if private && cell.get().is_none() {
            let group = Queue::create(id)?;
            cell.get_or_init(|| group);
        }
        if let Some(group) = cell.get() {
            groups.push(group.clone());
        }
    }
    groups.sort_unstable_by_key(|q| q.id());
    groups.dedup_by_key(|q| q.id());
    groups.iter().map(|q| q.begin()).collect()
}

pub(super) fn group_files(slots: &[i32]) -> Vec<i32> {
    let mut files = Vec::new();
    for &fd in slots {
        let kind = fdtab::get(fd);
        let group = match &kind {
            Some(Kind::Epoll(ep)) => ep.group.get(),
            Some(Kind::Inotify(ino)) => ino.group.get(),
            _ => None,
        };
        if let Some(group) = group
            && !files.contains(&group.fd())
        {
            files.push(group.fd());
        }
    }
    files
}

fn transaction(ep: &Epoll) -> Result<Option<Transaction>, i32> {
    match ep.group.get() {
        Some(group) => group.begin().map(Some),
        None => super::shared_files::begin(false),
    }
}

pub(super) fn peer_slot(peer: i32, id: u64, epfd: i32) -> Result<i32, i32> {
    if id == 0 {
        super::shared_files::authorize(peer)?;
        return Ok(epfd);
    }
    for (slot, kind) in fdtab::fds_where(|k| matches!(k, Kind::Epoll(_))) {
        if let Kind::Epoll(ep) = kind
            && let Some(group) = ep.group.get()
            && group.id() == id
            && fdtab::visible(slot)
        {
            group.authorize(peer)?;
            return Ok(slot);
        }
    }
    Err(EBADF)
}

pub fn epoll_create1(a: [u64; 6]) -> i64 {
    create(a[0], None)
}
pub(super) fn create(flags: u64, target: Option<i32>) -> i64 {
    if flags & !EPOLL_CLOEXEC != 0 {
        return -(EINVAL as i64);
    }
    let kq = user_try!(super::shared_files::queue(target));
    fdtab::set_flags(kq, false, flags & EPOLL_CLOEXEC != 0);
    fdtab::insert(
        kq,
        Kind::Epoll(Arc::new(Epoll {
            id: queue_id(),
            group: Default::default(),
            remote: AtomicBool::new(false),
            turn: AtomicU64::new(0),
            interest: Mutex::new(HashMap::new()),
            reaps: Mutex::new(HashMap::new()),
            ptys: Mutex::new(Vec::new()),
        })),
    );
    if let Err(error) = fdtab::publish_guest(kq) {
        fdtab::on_close(kq);
        unsafe {
            libc::close(kq);
        }
        return -(error as i64);
    }
    kq as i64
}

pub fn epoll_ctl(a: [u64; 6]) -> i64 {
    let (epfd, op, fd, ev) = (a[0] as i32, a[1], a[2] as i32, a[3]);
    let ep = match epoll_of(epfd) {
        Ok(ep) => ep,
        Err(error) => return error,
    };
    let txn = user_try!(transaction(&ep));
    let mut raw = [0; 2];
    let result = control(epfd, op, fd, || {
        // SAFETY: arm64 epoll_event has two words, data at offset 8.
        raw = unsafe { super::user_memory::read_value(ev) }?;
        Ok(raw)
    });
    if result == 0
        && let Some(txn) = txn
    {
        user_try!(txn.each(|peer| super::ptrace::epoll_change(
            peer,
            txn.queue_id(),
            epfd,
            op,
            fd,
            raw
        )));
    }
    result
}

pub(super) type ClearedEdges = Vec<(i32, Vec<(i32, i16)>)>;

// Snapshot under the spawn descriptor guard or after native peers pause.
// A private descriptor table still inherits the same epoll ready list.
pub(super) fn save_edges(w: &mut super::fork_state::Writer) -> Result<(), i32> {
    save_edges_for(w, |_| true)
}

pub(super) fn save_edges_for(
    w: &mut super::fork_state::Writer,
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

pub(super) fn load_edges(r: &mut super::fork_state::Reader) -> ClearedEdges {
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
        let n = super::poll::poll_events(&mut fds, 0, |_, fd| match fdtab::get(fd) {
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
                if p.events & bit != 0 && p.revents & (bit | libc::POLLERR | libc::POLLHUP) != 0 {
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

pub(super) fn restore_edges(cleared: &ClearedEdges) -> Result<(), i32> {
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
pub(super) fn consume_edges(epfd: i32, edges: &[(i32, i16)]) -> i64 {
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
    let mut pending = Vec::with_capacity(count);
    let zero = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: nonblocking read into space for all registered filters.
    let n = unsafe {
        libc::kevent(
            epfd,
            std::ptr::null(),
            0,
            pending.as_mut_ptr(),
            count as i32,
            &zero,
        )
    };
    if n < 0 {
        return -(errno::last() as i64);
    }
    // SAFETY: kevent initialized n entries.
    unsafe { pending.set_len(n as usize) };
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

pub(super) fn remote(epfd: i32, op: u64, fd: i32, raw: [u64; 2]) -> i64 {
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

fn control(epfd: i32, op: u64, fd: i32, ev: impl FnOnce() -> Result<[u64; 2], i32>) -> i64 {
    let ep = match epoll_of(epfd) {
        Ok(e) => e,
        Err(e) => return e,
    };
    if super::fs::is_path_fd(fd) {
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
    let map = matches!(kind, Some(Kind::Bpf(_))) && super::bpf::poll(fd).is_some();
    if matches!(kind.as_ref(), Some(super::fdtab::Kind::ProcMem(_)))
        || super::control::shared(kind.as_ref())
        || !map && matches!(kind, Some(Kind::Bpf(_)))
        || !map && matches!(st.st_mode & libc::S_IFMT, libc::S_IFREG | libc::S_IFDIR)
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
    // Only the events the fd's Linux `_poll` can report are asked of its
    // knotes (`poll::reportable`): a timerfd's or signalfd's socket is
    // writable, and a kqueue takes no EVFILT_WRITE. Any other fd is also
    // watched for EPOLLERR and EPOLLHUP, as `ep_insert` and `ep_modify`
    // add them.
    let new = new.map(|mut n| {
        match super::poll::reportable(kind.as_ref()) {
            Some(events) => {
                n.events &= events as u32 | EPOLLEXCLUSIVE | EPOLLWAKEUP | EPOLLONESHOT | EPOLLET
            }
            None => n.events |= EPOLLERR | EPOLLHUP,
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
        super::binder::poll(fd);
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
    drop((alias, stale));
    trace_ctl(epfd, op, fd, new.or(old));
    0
}

/// Linux epoll event bits for one kevent of an interest.
fn bits(k: &libc::kevent, i: &Interest) -> u32 {
    if let Some(events) = super::fuse_device::readiness(k.ident as i32) {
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
    // A pipe end whose other end is gone, which Darwin marks with EOF for
    // either filter: `pipe_poll` reports a read end hung up, readable only
    // with data queued, and a write end EPOLLERR, never EPOLLHUP, and
    // writable, as Darwin frees the buffer with the last reader.
    let pipe = eof
        .then(|| {
            let fd = k.ident as i32;
            super::poll::pipe(fd, fdtab::get(fd).as_ref())
        })
        .flatten();
    match pipe {
        Some(super::poll::PipeEnd::Read) => {
            return EPOLLHUP
                | if k.filter == libc::EVFILT_READ && k.data > 0 {
                    i.events & (EPOLLIN | EPOLLRDNORM)
                } else {
                    0
                };
        }
        Some(super::poll::PipeEnd::Write) => return EPOLLERR | i.events & (EPOLLOUT | EPOLLWRNORM),
        Some(super::poll::PipeEnd::Both) | None => {}
    }
    // A socket's shutdown, which Darwin marks with EOF either way: Linux
    // reports a hangup only once both directions are shut.
    let shut = eof
        .then(|| {
            super::tcp_shutdown::shutdown(
                k.ident as i32,
                k.filter == libc::EVFILT_READ,
                k.filter == libc::EVFILT_WRITE,
            )
            .or_else(|| super::net::shut_directions(k.ident as i32))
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
            match super::net::pending_error(k.ident as i32) {
                Some(super::net::Pending::Error(queued)) => {
                    b = EPOLLERR | if queued == 0 { 0 } else { b };
                }
                // An AF_UNIX datagram peer's close, which Darwin reports
                // as an error and Linux as nothing.
                Some(super::net::Pending::PeerClosed(0)) => b = 0,
                Some(super::net::Pending::PeerClosed(_)) | None => {}
            }
        }
        if b & EPOLLIN != 0 && super::wait::pidfd_reaped(k.ident as i32) {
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
        super::net::pending_error(fd),
        Some(super::net::Pending::Error(_))
    )
}

/// Whether `ep` (or an epoll it watches) watches a socket. Only the fds'
/// kinds are read: touching their kqueue registrations would re-arm
/// edge-triggered ones.
pub(super) fn observes_sockets(ep: &Epoll, seen: &mut std::collections::HashSet<usize>) -> bool {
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
fn signal_interests(ep: &Epoll) -> Vec<(i32, Arc<super::signalfd::SignalFd>, u64)> {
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

/// What interest `i` reports of `kept`: no EPOLLERR of a kept error to
/// an edge-triggered one, which no wakeup queued.
fn kept_bits(kept: &super::net::Kept, i: &Interest) -> u32 {
    let ignored = if i.events & EPOLLET != 0 && kept.events & EPOLLERR != 0 {
        EPOLLERR
    } else {
        0
    };
    kept.events & (i.events | EPOLLHUP | EPOLLERR) & !ignored
}

/// The armed interests of `ep` in a socket with events this layer keeps
/// ([`super::net::kept`]), which no knote fires for, that are to be
/// reported.
fn kept_interests(ep: &Epoll) -> Vec<(i32, super::net::Kept)> {
    let interests: Vec<(i32, Interest)> = ep
        .interest
        .lock()
        .unwrap()
        .iter()
        .filter(|(fd, i)| !i.disabled && i.current(**fd))
        .map(|(fd, i)| (*fd, *i))
        .collect();
    interests
        .into_iter()
        .filter_map(|(fd, i)| {
            let kept = match fdtab::get(fd) {
                Some(Kind::Sock(s)) => super::net::kept(&s, fd)?,
                _ => return None,
            };
            (kept_bits(&kept, &i) != 0 && !i.edge_reported(kept.generation)).then_some((fd, kept))
        })
        .collect()
}

/// The armed interests of `ep` in a bpf map with events its
/// poll ([`super::bpf::poll`]) reports now, which no knote fires for:
/// read on each wait, as `ep_send_events` polls a level-triggered item
/// again, and once for an edge-triggered one after its change, as no
/// producer runs to wake it again.
fn polled_maps(ep: &Epoll) -> Vec<(i32, u32)> {
    let interests: Vec<(i32, Interest)> = ep
        .interest
        .lock()
        .unwrap()
        .iter()
        .filter(|(_, i)| !i.disabled && !i.edge_reported(0))
        .map(|(fd, i)| (*fd, *i))
        .collect();
    interests
        .into_iter()
        .filter_map(|(fd, i)| {
            if !matches!(fdtab::get(fd), Some(Kind::Bpf(_))) {
                return None;
            }
            let events = super::bpf::poll(fd)? & (i.events | EPOLLERR | EPOLLHUP);
            // An fd closed since, whose knote is gone, reports nothing.
            (events != 0 && i.current(fd)).then_some((fd, events))
        })
        .collect()
}

/// Milliseconds for poll(2), rounded up, -1 for none.
fn poll_ms(timeout: Option<libc::timespec>) -> i32 {
    timeout.map_or(-1, |t| {
        t.tv_sec
            .saturating_mul(1000)
            .saturating_add((t.tv_nsec + 999_999) / 1_000_000)
            .min(i32::MAX as i64) as i32
    })
}

// Wake a local wait that started before a peer registered a private fd.
// No periodic wakeups are needed while all registrations are mirrored.
pub(super) fn missing_target(epfd: i32, op: u64) -> i64 {
    if !matches!(op, EPOLL_CTL_ADD | EPOLL_CTL_MOD) {
        return 0;
    }
    let ep = match epoll_of(epfd) {
        Ok(ep) => ep,
        Err(e) => return e,
    };
    ep.remote.store(true, Ordering::Release);
    let mut change = kev(-1, libc::EVFILT_USER, libc::EV_ADD | libc::EV_ONESHOT);
    change.fflags = libc::NOTE_TRIGGER;
    apply(epfd, &[change])
}

fn needs_peer(ep: &Epoll, interests: &HashMap<i32, Interest>) -> bool {
    if ep.remote.load(Ordering::Acquire) {
        return true;
    }
    if ep.group.get().is_some() && interests.iter().any(|(&fd, i)| !i.current(fd)) {
        ep.remote.store(true, Ordering::Release);
        return true;
    }
    false
}

// The waiter owns the group transaction. Only the agent that has the
// target needs a descriptor for it. Passing an extra fd would postpone EOF.
pub(super) struct Delivery {
    pub fd: i32,
    pub bits: u32,
    pub data: u64,
    pub key: Target,
    pub oneshot: bool,
    pub filters: Vec<i16>,
}

pub(super) fn take(epfd: i32, limit: usize) -> Result<Vec<Delivery>, i32> {
    let ep = epoll_of(epfd).map_err(|e| -e as i32)?;
    let count = 2 * ep.interest.lock().unwrap().len() + 3 * ep.ptys.lock().unwrap().len();
    if count == 0 {
        return Ok(Vec::new());
    }
    let mut kevs = Vec::with_capacity(count);
    let zero = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: kevs has room for count events, and the timeout is immediate.
    let n = unsafe {
        libc::kevent(
            epfd,
            std::ptr::null(),
            0,
            kevs.as_mut_ptr(),
            count as i32,
            &zero,
        )
    };
    if n < 0 {
        return Err(errno::last());
    }
    // SAFETY: kevent initialized the returned prefix.
    unsafe { kevs.set_len(n as usize) };
    let mut edges = Vec::new();
    let (found, rearm) = ready(
        &ep,
        &kevs,
        limit,
        &signal_interests(&ep),
        &kept_interests(&ep),
        &polled_maps(&ep),
        Some(&mut edges),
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
                filters: edges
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
        let events = super::ptrace::epoll_take(owner, group, limit)?;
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
                    super::ptrace::send_edges(peer, group, epfd, &edges)?;
                }
                for e in events.iter().filter(|e| e.oneshot) {
                    super::ptrace::send_change(peer, group, epfd, 0, e.fd, [0, e.data], e.key)?;
                }
                Ok(())
            })?;
        }
        found.extend(events.into_iter().map(|e| (e.fd, e.bits, e.data)));
        Ok(())
    })?;
    Ok(found)
}

fn wait(epfd: i32, events: u64, maxevents: i32, timeout: Option<libc::timespec>, mask: u64) -> i64 {
    let mut ep = match epoll_of(epfd) {
        Ok(e) => e,
        Err(e) => return e,
    };
    if maxevents <= 0 || maxevents > i32::MAX / 16 {
        return -(EINVAL as i64);
    }
    if observes_sockets(&ep, &mut std::collections::HashSet::new()) {
        if let Err(error) = super::close_effects::observe_socket() {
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
    let out = loop {
        let left = remaining();
        // The signalfd interests as of now, as another thread may have
        // changed them, or reported or disabled one, since the last wait.
        let signals = signal_interests(&ep);
        let kept = kept_interests(&ep);
        let maps = polled_maps(&ep);
        let wait = if kept.is_empty() && maps.is_empty() {
            left
        } else {
            Some(zero)
        };
        let polling = if signals.is_empty() {
            None
        } else {
            let watched = signals
                .iter()
                .map(|(_, description, seen)| (Arc::clone(description), *seen))
                .collect();
            match super::signalfd::Polling::begin(watched) {
                Ok(polling) => polling,
                Err(error) => return -(error as i64),
            }
        };
        // SAFETY: output array with capacity `fetch`.
        let mut fetch_events = |wait: Option<&libc::timespec>| unsafe {
            libc::kevent(
                epfd,
                std::ptr::null(),
                0,
                kevs.as_mut_ptr(),
                fetch as i32,
                wait.map_or(std::ptr::null(), |t| t as *const _),
            )
        };
        // Authorize subscriptions under the group lock, then release it
        // before sleeping. Zero-time queries take ready events directly.
        let peers = ep.remote.load(Ordering::Acquire)
            && user_try!(ep.group.get().map(|q| q.has_peers()).transpose()).unwrap_or(false);
        let mut wakes = Vec::new();
        let mut ms = poll_ms(wait);
        if peers
            && ms != 0
            && let Some(txn) = user_try!(transaction(&ep))
        {
            user_try!(txn.each(|pid| {
                wakes.push(super::ptrace::EpollWake::arm(pid, txn.queue_id())?);
                Ok(())
            }));
            ms = poll_ms(remaining());
        }
        let old_mask = user_try!(super::poll::swap_sigmask(mask));
        // With signalfds the wait is on the kqueue and the wake token, then
        // the kqueue is read without waiting.
        let peer = super::thread::current().filter(|_| {
            mask == 0
                && polling.is_none()
                && kept.is_empty()
                && maps.is_empty()
                && wait.is_none_or(|t| t.tv_sec != 0 || t.tv_nsec != 0)
                && super::fork::native::enabled()
        });
        if let Some(th) = peer {
            th.fork_wait.start_poll();
        }
        // Wait for readability without consuming edges. Competing members
        // must take the table transaction before reading their local kqueue.
        let shared = ep.group.get().is_some() || super::shared_files::active();
        let (n, woke) = if !shared && polling.is_none() {
            let n = if ms == 0 {
                fetch_events(wait.as_ref())
            } else {
                super::thread::host_wait(|| fetch_events(wait.as_ref()))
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
            match unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as u32, ms) } {
                woke if woke <= 0 => (woke, woke != 0),
                _ if shared => (0, true),
                _ => (fetch_events(Some(&zero)), true),
            }
        };
        let err = errno::last();
        super::poll::restore_sigmask(old_mask);
        drop(wakes);
        if let Some(th) = peer
            && th.fork_wait.end_poll()
        {
            // Never discard a retrieved edge or one-shot event.
            if n < 0 && err == errno::EINTR {
                drop((kevs, signals, kept, maps));
                ep = th.fork_wait.hold_resources(th, ep);
                if !super::signal::interrupted(th) {
                    kevs = Vec::with_capacity(fetch);
                    continue;
                }
                return -(err as i64);
            }
            th.fork_wait.cancel_poll();
        }
        if n < 0 {
            return -(err as i64);
        }
        // A subscription timeout needs no final RPC. A zero-time query
        // still has to inspect the peer even if no local knote fired.
        if !woke && ms > 0 && peers {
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
        let n = if shared && woke {
            let n = fetch_events(Some(&zero));
            if n < 0 {
                return -(errno::last() as i64);
            }
            n
        } else {
            n
        };
        // SAFETY: the kernel filled n entries.
        unsafe { kevs.set_len(n as usize) };
        let mut edges = Vec::new();
        let (mut found, rearm) = ready(
            &ep,
            &kevs,
            maxevents as usize,
            &signals,
            &kept,
            &maps,
            txn.as_ref().map(|_| &mut edges),
        );
        let result = apply(epfd, &rearm);
        if result < 0 {
            return result;
        }
        if let Some(txn) = txn {
            if !edges.is_empty() {
                user_try!(txn.each(|peer| super::ptrace::epoll_edges(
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
                    user_try!(txn.each(|peer| super::ptrace::epoll_change(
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
        // An inotify fd that woke the wait with nothing to read, or an
        // unconnected socket another waiter reported or a change removed
        // since it was found: wait on.
        if !found.is_empty()
            || !woke && kept.is_empty() && maps.is_empty()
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
    super::clock::Base::Monotonic.now() as i64
}

/// The ready interests among `kevs` as (fd, events, data), at most
/// `limit` of them with each fd's filters in one event, as epoll's ready
/// list gives them; and the changes that disable the other filter of the
/// one-shot ones and re-arm the fds past `limit`, which stay ready for the
/// next wait as on Linux (a retrieved edge-triggered or dispatched knote
/// would otherwise not fire again), and the one-shot ones whose readiness
/// was stale, which `ep_item_poll` leaves armed. The `signals` interests
/// are read as the waiter reads them, whether their socket fired or not,
/// the `unconnected` ones as `tcp_poll` reports them, and the `maps` as
/// their poll does.
fn ready(
    ep: &Epoll,
    kevs: &[libc::kevent],
    limit: usize,
    signals: &[(i32, Arc<super::signalfd::SignalFd>, u64)],
    kept: &[(i32, super::net::Kept)],
    maps: &[(i32, u32)],
    mut edges: Option<&mut Vec<(i32, i16)>>,
) -> (Vec<(i32, u32, u64)>, Vec<libc::kevent>) {
    let mut out: Vec<(i32, u32, u64)> = Vec::with_capacity(kevs.len().min(limit));
    let mut rearm = Vec::new();
    let mut rearmed = Vec::new();
    // Closed after the locks.
    let mut retired = Vec::new();
    let mut interest = ep.interest.lock().unwrap();
    let mut reaps = ep.reaps.lock().unwrap();
    for raw in kevs {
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
        } else if super::wait::pidfd_reaped(fd) {
            // pidfd_poll: a reaped process's pidfd is readable and hung up.
            EPOLLHUP | i.events & (EPOLLIN | EPOLLRDNORM)
        } else {
            // The pidfd was closed, which dropped its own knote.
            rearm.push(kev(ident, k.filter, libc::EV_DELETE));
            continue;
        };
        let mut b = fired;
        if b & EPOLLIN != 0 && super::inotify::readable(fd) == Some(false) {
            b &= !(EPOLLIN | EPOLLRDNORM);
        }
        if signals.iter().any(|signal| signal.0 == fd) {
            b = 0;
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
            && let Some(edges) = edges.as_mut()
        {
            edges.push((fd, k.filter));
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
        let notified = super::signalfd::notified();
        if i.disabled
            || i.events & EPOLLET != 0 && notified <= i.seen
            || out.len() == limit
            || !super::signalfd::ready(description)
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
        if b == 0 || i.disabled || i.edge_reported(kept.generation) || out.len() == limit {
            continue;
        }
        i.reported = Some(kept.generation);
        if i.events & EPOLLONESHOT != 0 {
            i.disabled = true;
            rearm.extend(changes(fd, None, None, Some(&*i)));
        }
        out.push((fd, b, i.data));
    }
    for &(fd, b) in maps {
        let Some(i) = interest.get_mut(&fd) else {
            continue;
        };
        // Read again under the lock: another waiter may have reported it.
        if i.disabled || i.edge_reported(0) || out.len() == limit {
            continue;
        }
        i.reported = Some(0);
        // Its knotes stay disabled ([`changes`]).
        if i.events & EPOLLONESHOT != 0 {
            i.disabled = true;
        }
        out.push((fd, b, i.data));
    }
    drop(interest);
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
                bits |= self::bits(event, &pty.interest);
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
    (out, rearm)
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

/// Fork: an epoll is its interest list (its kqueue is made again in the
/// child, by [`after_fork_child`]).
pub(super) fn save(ep: &Epoll, w: &mut super::fork_state::Writer) {
    w.u64(ep.id);
    w.opt(ep.group.get(), |w, group| w.i32(group.fd()));
    let interest = ep.interest.lock().unwrap();
    w.bool(needs_peer(ep, &interest));
    let live: Vec<_> = interest.iter().filter(|(fd, i)| i.current(**fd)).collect();
    w.seq(live.into_iter(), |w, (fd, i)| {
        w.i32(*fd);
        w.u32(i.events);
        w.u64(i.data);
        w.bool(i.disabled);
    });
    drop(interest);
    let ptys = ep.ptys.lock().unwrap();
    w.seq(ptys.iter(), |w, pty| {
        w.i32(pty.fd);
        w.u64(pty.tag);
        w.bytes(&pty.identity.to_bytes());
        w.u32(pty.interest.events);
        w.u64(pty.interest.data);
        w.bool(pty.interest.disabled);
        pty.watch.save(w);
    });
}

pub(super) fn load(r: &mut super::fork_state::Reader) -> Arc<Epoll> {
    let id = r.u64();
    let group = r.opt(|r| Queue::load(r.i32(), id));
    let remote = AtomicBool::new(r.bool());
    let interest = r.seq(|r| {
        let fd = r.i32();
        (
            fd,
            Interest {
                generation: generation(fd),
                events: r.u32(),
                data: r.u64(),
                disabled: r.bool(),
                seen: 0,
                reported: None,
            },
        )
    });
    let ptys = r.seq(|r| {
        let fd = r.i32();
        let tag = r.u64();
        let identity = aim_storage::inode_lease::Identity::from_bytes(&r.bytes());
        let interest = Interest {
            generation: generation(fd),
            events: r.u32(),
            data: r.u64(),
            disabled: r.bool(),
            seen: 0,
            reported: None,
        };
        let watch = super::pty_owner::Watch::restore(r);
        let valid = match (identity, watch) {
            (Ok(identity), Ok(watch)) if tag > 0 && tag < u64::MAX => {
                match aim_storage::inode_lease::Identity::from_fd(
                    watch.observation.status.descriptor(),
                ) {
                    Ok(actual) if actual == identity => {
                        NEXT_PTY_TAG.fetch_max(tag + 1, std::sync::atomic::Ordering::Relaxed);
                        Some(PtyInterest {
                            fd,
                            tag,
                            identity,
                            interest,
                            watch: Arc::new(watch),
                        })
                    }
                    _ => None,
                }
            }
            _ => None,
        };
        if valid.is_none() {
            r.invalidate();
        }
        valid
    });
    Arc::new(Epoll {
        id,
        group: group.map(Into::into).unwrap_or_default(),
        remote,
        turn: AtomicU64::new(0),
        interest: Mutex::new(interest.into_iter().collect()),
        reaps: Mutex::new(HashMap::new()),
        ptys: Mutex::new(ptys.into_iter().flatten().collect()),
    })
}

pub(super) fn discard_reap_aliases(ep: &Epoll) {
    for (_, alias) in ep.reaps.lock().unwrap().drain() {
        alias.discard();
    }
}

/// Fork child: kqueues are not inherited. Make each epoll again on its fd
/// numbers, then re-register the interests (after all kqueues exist, since
/// an epoll may watch another).
pub fn after_fork_child() -> Result<(), errno::Errno> {
    rebuild(
        fdtab::fds_where(|k| matches!(k, Kind::Epoll(_)))
            .into_iter()
            .filter_map(|(fd, k)| match k {
                Kind::Epoll(ep) => Some((fd, ep)),
                _ => None,
            })
            .collect(),
    )
}

fn rebuild(epolls: Vec<(i32, Arc<Epoll>)>) -> Result<(), errno::Errno> {
    // One kqueue per epoll, duplicated onto every fd that refers to it.
    let mut made: Vec<(i32, Arc<Epoll>)> = Vec::new();
    for (fd, ep) in epolls {
        let src = made.iter().find(|(_, e)| Arc::ptr_eq(e, &ep)).map(|m| m.0);
        // SAFETY: fd numbers the parent used for epolls, held by
        // placeholders (`fork::spawn::reserve_fds`).
        unsafe {
            let kq = match src {
                Some(s) => s,
                None => libc::kqueue(),
            };
            if kq < 0 {
                return Err(errno::last());
            }
            let result = fdtab::restore_kqueue(fd, kq);
            if kq != fd && src.is_none() {
                libc::close(kq);
            }
            result?;
        }
        if src.is_none() {
            made.push((fd, ep));
        }
    }
    for (fd, ep) in made {
        if let Some(group) = ep.group.get() {
            group.join()?;
        }
        let mut interest = ep.interest.lock().unwrap_or_else(|e| e.into_inner());
        let mut reaps = ep.reaps.lock().unwrap_or_else(|e| e.into_inner());
        let before = interest.len();
        interest.retain(|&fd, i| fdtab::visible(fd) && i.current(fd));
        if before != interest.len() && ep.group.get().is_some() {
            ep.remote.store(true, Ordering::Release);
        }
        for &t in interest.keys() {
            if let Some(alias) = ReapAlias::new(t).transpose()? {
                reaps.insert(t, alias);
            }
        }
        interest.retain(|&t, i| {
            let reap = reaps.get(&t).map(ReapAlias::fd);
            apply(fd, &changes(t, reap, None, Some(i))) == 0
        });
        reaps.retain(|t, _| interest.contains_key(t));
        drop(reaps);
        drop(interest);
        for pty in ep.ptys.lock().unwrap().iter() {
            let result = apply(
                fd,
                &pty_changes(&pty.watch, pty.tag, None, Some(&pty.interest)),
            );
            if result < 0 {
                return Err(-result as errno::Errno);
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sys::fork_state::{Reader, Writer};

    /// A fork child makes the epoll again on its fd number from the
    /// parent's state, with its interest list.
    #[test]
    fn an_epoll_is_rebuilt_from_its_saved_state() {
        fdtab::init();
        let ep = epoll_create1([0; 6]) as i32;
        let efd = super::super::event::eventfd2([0, 0o4000, 0, 0, 0, 0]) as i32;
        assert!(ep >= 0 && efd >= 0);
        let ev = [EPOLLIN as u64, 0x55];
        let add = [
            ep as u64,
            EPOLL_CTL_ADD,
            efd as u64,
            ev.as_ptr() as u64,
            0,
            0,
        ];
        assert_eq!(epoll_ctl(add), 0);
        let Some(Kind::Epoll(e)) = fdtab::get(ep) else {
            panic!("no epoll")
        };
        let mut w = Writer::default();
        save(&e, &mut w);
        let saved = w.into_bytes();
        // As in the child: the number is held by a placeholder.
        // SAFETY: replacing our own kqueue fd with /dev/null.
        unsafe {
            let null = libc::open(c"/dev/null".as_ptr(), libc::O_RDONLY);
            libc::dup2(null, ep);
            libc::close(null);
        }
        let loaded = load(&mut Reader::new(&saved));
        fdtab::insert(ep, Kind::Epoll(loaded.clone()));
        rebuild(vec![(ep, loaded)]).unwrap();
        let one = 1u64;
        super::super::event::write(efd, &one as *const u64 as u64, 8);
        let mut out = [0u64; 2];
        let n = epoll_pwait([ep as u64, out.as_mut_ptr() as u64, 1, 1000, 0, 0]);
        assert_eq!((n, out[1]), (1, 0x55));
        for fd in [ep, efd] {
            fdtab::on_close(fd);
            // SAFETY: our test fds.
            unsafe { libc::close(fd) };
        }
    }
}
