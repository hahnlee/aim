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
//!   on the kqueue and its thread's wake token together. So does a poll of
//!   the epoll fd, or a wait on an epoll watching it (`ep_eventpoll_poll`).
//! - The interest list is kept here too: Darwin does not inherit kqueues
//!   across fork, so a fork child rebuilds each one on the same fd number.
//!   Closing an fd drops its knotes and invalidates its saved interests.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};

use super::fdtab::{self, Kind};
use super::shared_files::{Queue, Transaction};
use super::wait::ReapAlias;
use crate::errno::{self, EBADF, EEXIST, EINVAL, ELOOP, ENOENT, EPERM};

mod ctl;
mod edges;
mod fork_state;
mod interest;
mod nesting;
mod peers;
mod waiting;

use ctl::control;
pub(super) use ctl::{
    missing_target, observes_sockets, polled, wake_full, wake_kept, watched_signals,
};
pub(super) use edges::{
    consume_edges, load_edges, remote, restore_edges, save_edges, save_edges_for,
};
pub use fork_state::after_fork_child;
#[cfg(test)]
use fork_state::rebuild;
pub(super) use fork_state::{discard_reap_aliases, load, save};
use interest::Interest;
pub(super) use nesting::{peek, readable};
pub(super) use peers::Peers;
pub(super) use waiting::{Delivery, take};
pub use waiting::{epoll_pwait, epoll_pwait2};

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

pub struct Epoll {
    id: u64,
    group: std::sync::OnceLock<Arc<Queue>>,
    remote: AtomicBool,
    turn: AtomicU64,
    /// The first fd the last wait left out for want of room, with which the
    /// next one begins, or -1.
    next: AtomicI32,
    /// The waits in progress.
    waiting: AtomicU64,
    interest: Mutex<HashMap<i32, Interest>>,
    /// The pidfd interests' own fds of their reap watches.
    reaps: Mutex<HashMap<i32, ReapAlias>>,
    ptys: Mutex<Vec<PtyInterest>>,
}
impl Epoll {
    /// Its lines of `fdinfo` (`ep_show_fdinfo`), one for each interest.
    pub(super) fn fdinfo(&self) -> String {
        let mut watched: Vec<_> = (self.interest.lock().unwrap().iter())
            .filter(|(fd, i)| i.current(**fd))
            .map(|(fd, i)| (*fd, i.events | EPOLLERR | EPOLLHUP, i.data))
            .collect();
        let ptys = self.ptys.lock().unwrap();
        watched.extend(ptys.iter().map(|pty| {
            let i = &pty.interest;
            (pty.fd, i.events | EPOLLERR | EPOLLHUP, i.data)
        }));
        drop(ptys);
        watched.sort_unstable();
        watched
            .into_iter()
            .filter_map(|(fd, events, data)| {
                let st = super::fs::stat_fd(fd).ok()?;
                Some(format!(
                    "tfd: {fd:8} events: {events:8x} data: {data:16x}  pos:{} ino:{:x} sdev:{:x}\n",
                    super::fs::position(fd),
                    st.st_ino,
                    super::fs::kernel_dev(st.st_dev)
                ))
            })
            .collect()
    }
}
struct PtyInterest {
    tag: u64,
    fd: i32,
    identity: aim_storage::inode_lease::Identity,
    watch: Arc<super::pty_owner::Watch>,
    interest: Interest,
}
static NEXT_PTY_TAG: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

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

/// The transactions a look at an epoll is made in, by the calling thread or
/// the process it answers, and what the look consumes.
#[derive(Default)]
struct Held {
    /// Whether one is the descriptor table's.
    table: bool,
    edges: Vec<(i32, i16)>,
}

impl Held {
    fn in_transaction(txn: &Transaction) -> Self {
        Self {
            table: txn.queue_id() == 0,
            edges: Vec::new(),
        }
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
            next: AtomicI32::new(-1),
            waiting: AtomicU64::new(0),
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

#[cfg(test)]
mod tests;
