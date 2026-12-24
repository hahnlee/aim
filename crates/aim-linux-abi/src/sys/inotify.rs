//! inotify over kqueue EVFILT_VNODE.
//!
//! An inotify fd is a kqueue with one vnode knote per watch. Directory
//! watches consume named mutations across AIM processes when the vnode generation matches.
//! Other changes use a snapshot diff. A
//! write into a file changes nothing of its directory's vnode on Darwin,
//! so a directory watch that asks for IN_MODIFY or IN_CLOSE_WRITE also has
//! a knote on each regular file in it, which reports them for that entry.
//! A file watch reports IN_MODIFY/IN_CLOSE_WRITE on writes. Self events
//! (IN_ATTRIB, IN_DELETE_SELF, IN_MOVE_SELF, IN_IGNORED) come from the
//! knote. AIM renames carry paired move cookies.
//!
//! Events are decoded into a queue when read or polled; while the queue
//! is not empty, a user event keeps the kqueue readable. A vnode note may
//! decode to nothing, so a readable kqueue is only a candidate: poll,
//! select and epoll ask [`readable`], as Linux asks inotify_poll.
//!
//! With O_ASYNC, each queued event signals the F_SETOWN owner. Events are
//! then decoded as they arrive: a private kqueue holds a second knote on
//! each watched vnode, and the O_ASYNC watcher thread (`fasync`) waits
//! on all of them (the inotify's own kqueue cannot be waited on for that: a
//! nested kqueue that is already readable does not report another note).

pub(super) mod direct;
use std::collections::{HashMap, VecDeque};
use std::ffi::CString;
use std::sync::{Arc, Mutex, Weak};

use super::fasync::{self, Arrival, close_private, drain, private_kqueue};
use super::fdtab::{self, Kind};
use super::fown::Fown;
use crate::errno::{self, EAGAIN, EBADF, EINVAL};
use crate::sys::guest_cstr;
use crate::vfs;

mod queue;

use queue::collect;
pub(super) use queue::{collect_for_exec, consume, read_with};
pub use queue::{pending_bytes, read, readable};

const IN_MODIFY: u32 = 0x2;
const IN_ATTRIB: u32 = 0x4;
const IN_CLOSE_WRITE: u32 = 0x8;
const IN_CREATE: u32 = 0x100;
const IN_DELETE: u32 = 0x200;
const IN_DELETE_SELF: u32 = 0x400;
const IN_MOVE_SELF: u32 = 0x800;
const IN_Q_OVERFLOW: u32 = 0x4000;
const IN_IGNORED: u32 = 0x8000;
const IN_ISDIR: u32 = 0x4000_0000;
const IN_EXCL_UNLINK: u32 = 0x0400_0000;
const IN_ONESHOT: u32 = 0x8000_0000;
const IN_ONLYDIR: u32 = 0x0100_0000;
const IN_DONT_FOLLOW: u32 = 0x0200_0000;
const IN_MASK_ADD: u32 = 0x2000_0000;
const IN_ALL_EVENTS: u32 = 0xfff;
/// A knote's udata bit for a directory entry's knote: the watch's wd in
/// bits 32-61, the entry's fd below.
const ENTRY: usize = 1 << 62;

/// /proc/sys/fs/inotify/max_queued_events at Linux's default.
pub(super) const MAX_QUEUED_EVENTS: usize = 16384;

const O_NONBLOCK: u64 = 0o4000;
const O_CLOEXEC: u64 = 0o2000000;

const VNODE_NOTES: u32 = libc::NOTE_WRITE
    | libc::NOTE_EXTEND
    | libc::NOTE_ATTRIB
    | libc::NOTE_DELETE
    | libc::NOTE_RENAME
    | libc::NOTE_REVOKE;

/// (inode, size, mtime ns, is a directory) of a directory entry.
type Snapshot = HashMap<Vec<u8>, (u64, i64, i64, bool)>;

struct Watch {
    /// O_EVTONLY fd on the watched vnode.
    fd: i32,
    dev_ino: (u64, u64),
    mask: u32,
    host: CString,
    dir: Option<Snapshot>,
    /// O_EVTONLY fds on the directory's regular files, by name, while
    /// the mask asks for writes into them.
    entries: HashMap<Vec<u8>, i32>,
}

impl Drop for Watch {
    fn drop(&mut self) {
        if self.dir.is_some() {
            direct::unregister(self.fd);
        }
        for fd in std::iter::once(self.fd).chain(self.entries.values().copied()) {
            if let Err(error) = fdtab::close_fork_private(fd) {
                crate::diag!("inotify private watch close: errno {error}");
            }
        }
    }
}

/// The registration of O_ASYNC, set through guest fd `fd` (the signals'
/// `si_fd`); the flag itself is the owner's record, which a fork child
/// shares.
struct Fasync {
    fd: i32,
    /// None in a fork child until [`after_fork_child`].
    armed: Option<Armed>,
}

/// An O_ASYNC inotify's registration with the watcher thread.
struct Armed {
    /// A private reference to the inotify's kqueue.
    kq: i32,
    /// The private kqueue holding a second knote on each watched vnode.
    mirror: i32,
    /// The mirror's registration with the watcher thread (`fasync`).
    id: u64,
}

#[derive(Default)]
struct State {
    watches: HashMap<i32, Watch>,
    next_wd: i32,
    queue: VecDeque<Vec<u8>>,
    /// Whether an IN_Q_OVERFLOW waits in the queue.
    overflowed: bool,
    owner: Fown,
    fasync: Option<Fasync>,
    /// Events queued under O_ASYNC whose signal [`Inotify::unlock`] sends.
    raised: u32,
}

fn mask_of(e: &[u8]) -> u32 {
    u32::from_le_bytes([e[4], e[5], e[6], e[7]])
}

impl State {
    /// fsnotify_add_event: past max_queued_events an event is dropped and
    /// one IN_Q_OVERFLOW (wd -1) is queued unless one already waits; an
    /// event equal to the last queued one (inotify_merge: wd, mask, cookie
    /// and name), unless that is an IN_IGNORED, is folded into it. Each
    /// event queued signals the owner under O_ASYNC (`kill_fasync`).
    fn push(&mut self, e: Vec<u8>) {
        if self.queue.len() >= MAX_QUEUED_EVENTS {
            if !self.overflowed {
                self.overflowed = true;
                self.queue.push_back(event(-1, IN_Q_OVERFLOW, b""));
                self.raise();
            }
            return;
        }
        if self
            .queue
            .back()
            .is_some_and(|last| *last == e && mask_of(last) & IN_IGNORED == 0)
        {
            return;
        }
        self.queue.push_back(e);
        self.raise();
    }

    fn raise(&mut self) {
        if self.fasync.is_some() {
            self.raised += 1;
        }
    }

    /// Take the oldest event.
    fn pop(&mut self) {
        if self
            .queue
            .pop_front()
            .is_some_and(|e| mask_of(&e) == IN_Q_OVERFLOW)
        {
            self.overflowed = false;
        }
    }

    /// The private kqueue of the watched vnodes' second knotes.
    fn mirror(&self) -> Option<i32> {
        Some(self.fasync.as_ref()?.armed.as_ref()?.mirror)
    }
}

pub struct Inotify {
    pub(super) id: u64,
    pub(super) group: std::sync::OnceLock<Arc<super::shared_files::Queue>>,
    state: Mutex<State>,
}

impl Inotify {
    /// Its lines of `fdinfo` (`inotify_show_fdinfo`), without file handles.
    pub(super) fn fdinfo(&self) -> String {
        let state = self.state.lock().unwrap();
        let mut watches: Vec<_> = state.watches.iter().collect();
        watches.sort_unstable_by_key(|(wd, _)| **wd);
        watches
            .into_iter()
            .map(|(wd, watch)| {
                let (dev, ino) = watch.dev_ino;
                format!(
                    "inotify wd:{wd:x} ino:{ino:x} sdev:{:x} mask:{:x} ignored_mask:0\n",
                    super::fs::kernel_dev(dev as i32),
                    watch.mask & (IN_ALL_EVENTS | IN_EXCL_UNLINK | IN_ONESHOT)
                )
            })
            .collect()
    }
}

fn snapshot(host: &CString) -> Snapshot {
    let mut s = Snapshot::new();
    use std::os::unix::ffi::OsStrExt;
    let path = std::path::Path::new(std::ffi::OsStr::from_bytes(host.as_bytes()));
    if let Ok(rd) = std::fs::read_dir(path) {
        use std::os::unix::fs::MetadataExt;
        for e in rd.flatten() {
            if let Ok(m) = e.metadata() {
                s.insert(
                    e.file_name().as_encoded_bytes().to_vec(),
                    (
                        m.ino(),
                        m.size() as i64,
                        m.mtime() * 1_000_000_000 + m.mtime_nsec(),
                        m.is_dir(),
                    ),
                );
            }
        }
    }
    s
}

fn event(wd: i32, mask: u32, name: &[u8]) -> Vec<u8> {
    let len = if name.is_empty() {
        0
    } else {
        (name.len() + 1).div_ceil(16) * 16
    };
    let mut e = Vec::with_capacity(16 + len);
    e.extend_from_slice(&wd.to_le_bytes());
    e.extend_from_slice(&mask.to_le_bytes());
    e.extend_from_slice(&0u32.to_le_bytes());
    e.extend_from_slice(&(len as u32).to_le_bytes());
    e.extend_from_slice(name);
    e.resize(16 + len, 0);
    e
}

fn register(kq: i32, wd: i32, fd: i32, mirror: Option<i32>) -> bool {
    register_note(kq, fd, wd as usize, mirror)
}

/// A knote on vnode `fd`, and its second one on `mirror` under O_ASYNC.
fn register_note(kq: i32, fd: i32, udata: usize, mirror: Option<i32>) -> bool {
    vnode_note(kq, fd, udata) && mirror.is_none_or(|mirror| vnode_note(mirror, fd, 0))
}

fn vnode_note(kq: i32, fd: i32, udata: usize) -> bool {
    let k = libc::kevent {
        ident: fd as usize,
        filter: libc::EVFILT_VNODE,
        flags: libc::EV_ADD | libc::EV_CLEAR,
        fflags: VNODE_NOTES,
        data: 0,
        udata: udata as *mut _,
    };
    // SAFETY: one change, no events.
    unsafe { libc::kevent(kq, &k, 1, std::ptr::null_mut(), 0, std::ptr::null()) == 0 }
}

fn entry_udata(wd: i32, fd: i32) -> usize {
    ENTRY | (wd as usize) << 32 | fd as usize
}

/// Make watch `wd`'s entry knotes match its snapshot and mask: one on each
/// regular file while the mask asks for IN_MODIFY or IN_CLOSE_WRITE, none
/// otherwise. A replaced file (another inode) gets a new one.
fn sync_entries(kq: i32, wd: i32, w: &mut Watch, mirror: Option<i32>) {
    let wanted = w.mask & (IN_MODIFY | IN_CLOSE_WRITE) != 0;
    let files: HashMap<&Vec<u8>, u64> = match &w.dir {
        Some(d) if wanted => d
            .iter()
            .filter(|(_, e)| !e.3)
            .map(|(n, e)| (n, e.0))
            .collect(),
        _ => HashMap::new(),
    };
    w.entries.retain(|name, fd| {
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        // SAFETY: our entry fd, local buffer.
        let ino = (unsafe { libc::fstat(*fd, &mut st) } == 0).then_some(st.st_ino);
        let keep = ino.is_some() && files.get(name).copied() == ino;
        if !keep {
            if let Err(error) = fdtab::close_fork_private(*fd) {
                crate::diag!("inotify private entry close: errno {error}");
            }
        }
        keep
    });
    let missing: Vec<_> = files
        .keys()
        .filter(|n| !w.entries.contains_key(**n))
        .map(|n| (**n).clone())
        .collect();
    for name in missing {
        watch_entry(kq, wd, w, mirror, &name);
    }
}
fn watch_entry(kq: i32, wd: i32, w: &mut Watch, mirror: Option<i32>, name: &[u8]) {
    let mut path = w.host.as_bytes().to_vec();
    path.push(b'/');
    path.extend_from_slice(name);
    let Ok(path) = CString::new(path) else {
        return;
    };
    // SAFETY: an event-only open of the entry.
    let efd = unsafe {
        libc::open(
            path.as_ptr(),
            libc::O_EVTONLY | libc::O_CLOEXEC | libc::O_NOFOLLOW,
        )
    };
    if efd < 0 {
        return;
    }
    if register_note(kq, efd, entry_udata(wd, efd), mirror) {
        w.entries.insert(name.to_vec(), efd);
    } else {
        // SAFETY: our entry fd.
        unsafe { libc::close(efd) };
    }
}
/// Keep the kqueue readable while decoded events wait in the queue.
fn signal_pending(kq: i32, on: bool) -> bool {
    let k = libc::kevent {
        ident: 0,
        filter: libc::EVFILT_USER,
        flags: if on {
            libc::EV_ADD | libc::EV_ENABLE
        } else {
            libc::EV_DELETE
        },
        fflags: if on { libc::NOTE_TRIGGER } else { 0 },
        data: 0,
        udata: std::ptr::null_mut(),
    };
    // SAFETY: one change, no events.
    unsafe { libc::kevent(kq, &k, 1, std::ptr::null_mut(), 0, std::ptr::null()) == 0 }
}

pub fn inotify_init1(a: [u64; 6]) -> i64 {
    create(a[0], None)
}
pub(super) fn create(flags: u64, target: Option<i32>) -> i64 {
    if flags & !(O_NONBLOCK | O_CLOEXEC) != 0 {
        return -(EINVAL as i64);
    }
    let kq = user_try!(super::shared_files::queue(target));
    fdtab::set_flags(kq, flags & O_NONBLOCK != 0, flags & O_CLOEXEC != 0);
    fdtab::insert(
        kq,
        Kind::Inotify(Arc::new(Inotify {
            id: super::epoll::queue_id(),
            group: Default::default(),
            state: Mutex::new(State {
                next_wd: 1,
                ..Default::default()
            }),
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

fn inotify_of(fd: i32) -> Result<Arc<Inotify>, i64> {
    match fdtab::get(fd) {
        Some(Kind::Inotify(i)) => Ok(i),
        // SAFETY: plain fcntl to tell EBADF from EINVAL.
        _ if unsafe { libc::fcntl(fd, libc::F_GETFD) } < 0 => Err(-(EBADF as i64)),
        _ => Err(-(EINVAL as i64)),
    }
}

pub fn inotify_add_watch(a: [u64; 6]) -> i64 {
    let (fd, mask) = (a[0] as i32, a[2] as u32);
    let txn = user_try!(super::shared_files::begin(false));
    let ino = match inotify_of(fd) {
        Ok(i) => i,
        Err(e) => return e,
    };
    if mask & IN_ALL_EVENTS == 0 {
        return -(EINVAL as i64);
    }
    // SAFETY: guest path.
    let owned_path = match guest_cstr(a[1]) {
        Ok(bytes) => bytes,
        Err(error) => return -(error as i64),
    };
    let path = owned_path.as_slice();
    let r = match vfs::resolve(vfs::LINUX_AT_FDCWD, path, mask & IN_DONT_FOLLOW == 0) {
        Ok(r) => r,
        Err(e) => return -(e as i64),
    };
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: host path, local buffer.
    if unsafe { libc::lstat(r.host.as_ptr(), &mut st) } < 0 {
        return -(errno::last() as i64);
    }
    let is_dir = st.st_mode & libc::S_IFMT == libc::S_IFDIR;
    if mask & IN_ONLYDIR != 0 && !is_dir {
        return -20; // ENOTDIR
    }
    let dev_ino = (st.st_dev as u32 as u64, st.st_ino);
    let mut s = ino.state.lock().unwrap();
    let mirror = s.mirror();
    if let Some((wd, w)) = s.watches.iter_mut().find(|(_, w)| w.dev_ino == dev_ino) {
        let previous = w.mask;
        let next = if mask & IN_MASK_ADD != 0 {
            w.mask | mask
        } else {
            mask
        };
        if let Some(txn) = txn {
            user_try!(txn.watch(fd, *wd, w.fd, next, Some(previous)));
        }
        w.mask = next;
        sync_entries(fd, *wd, w, mirror);
        return *wd as i64;
    }
    // SAFETY: an event-only open of the watched path.
    let wfd = unsafe { libc::open(r.host.as_ptr(), libc::O_EVTONLY | libc::O_CLOEXEC) };
    if wfd < 0 {
        return -(errno::last() as i64);
    }
    let wd = s.next_wd;
    if !register(fd, wd, wfd, mirror) {
        // SAFETY: our watch fd.
        unsafe { libc::close(wfd) };
        return -(errno::last() as i64);
    }
    s.next_wd += 1;
    let dir = is_dir.then(|| {
        direct::register(wfd, &r.host, false);
        snapshot(&r.host)
    });
    let mut w = Watch {
        fd: wfd,
        dev_ino,
        mask,
        host: r.host,
        dir,
        entries: HashMap::new(),
    };
    sync_entries(fd, wd, &mut w, mirror);
    if let Some(txn) = txn
        && let Err(error) = txn.watch(fd, wd, wfd, mask, None)
    {
        s.next_wd = wd;
        return -(error as i64);
    }
    s.watches.insert(wd, w);
    wd as i64
}

// The sender resolved the path in its own mount namespace. Transfer
// its vnode, never a pathname to resolve in the receiver's namespace.
pub(super) fn install_watch(
    fd: i32,
    wd: i32,
    mask: u32,
    file: std::os::fd::OwnedFd,
) -> Result<(), i32> {
    use std::os::fd::{AsRawFd, IntoRawFd};
    if wd <= 0 || mask & IN_ALL_EVENTS == 0 || !fdtab::visible(fd) {
        return Err(EINVAL);
    }
    let ino = inotify_of(fd).map_err(|error| -error as i32)?;
    let raw = file.as_raw_fd();
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: the transferred descriptor is owned and st is writable.
    if unsafe { libc::fstat(raw, &mut st) } < 0
        || unsafe { libc::fcntl(raw, libc::F_SETFD, libc::FD_CLOEXEC) } < 0
    {
        return Err(errno::last());
    }
    let dev_ino = (st.st_dev as u32 as u64, st.st_ino);
    let mut s = ino.state.lock().unwrap();
    let mirror = s.mirror();
    if let Some(w) = s.watches.get_mut(&wd) {
        if w.dev_ino != dev_ino {
            return Err(errno::EIO);
        }
        w.mask = mask;
        sync_entries(fd, wd, w, mirror);
        return Ok(());
    }
    let host = crate::xrt::fd_path(raw).ok_or(errno::ENOENT)?;
    let host = CString::new(host.as_os_str().as_encoded_bytes()).map_err(|_| EINVAL)?;
    if !register(fd, wd, raw, mirror) {
        return Err(errno::last());
    }
    let dir = (st.st_mode & libc::S_IFMT == libc::S_IFDIR).then(|| {
        direct::register(raw, &host, false);
        snapshot(&host)
    });
    let mut w = Watch {
        fd: file.into_raw_fd(),
        dev_ino,
        mask,
        host,
        dir,
        entries: HashMap::new(),
    };
    sync_entries(fd, wd, &mut w, mirror);
    s.next_wd = s.next_wd.max(wd.saturating_add(1));
    s.watches.insert(wd, w);
    Ok(())
}

// A failed add never produced a Linux watch, so it must not emit IN_IGNORED.
pub(super) fn undo_watch(fd: i32, wd: i32) -> i64 {
    let ino = match inotify_of(fd) {
        Ok(i) => i,
        Err(e) => return e,
    };
    let mut s = ino.state.lock().unwrap();
    if s.next_wd != wd.saturating_add(1) || s.watches.remove(&wd).is_none() {
        return -(EINVAL as i64);
    }
    s.next_wd = wd;
    0
}

fn remove(fd: i32, s: &mut State, wd: i32) -> bool {
    let Some(w) = s.watches.remove(&wd) else {
        return false;
    };
    drop(w);
    s.push(event(wd, IN_IGNORED, b""));
    signal_pending(fd, true);
    true
}

pub fn inotify_rm_watch(a: [u64; 6]) -> i64 {
    let (fd, wd) = (a[0] as i32, a[1] as i32);
    let ino = match inotify_of(fd) {
        Ok(i) => i,
        Err(e) => return e,
    };
    let mut s = ino.state.lock().unwrap();
    let removed = remove(fd, &mut s, wd);
    ino.unlock(s);
    if removed { 0 } else { -(EINVAL as i64) }
}

impl Inotify {
    pub(super) fn discard_watcher(&self) {
        let mut s = self.state.lock().unwrap();
        if let Some(armed) = s.fasync.as_mut().and_then(|f| f.armed.take()) {
            fdtab::unhide(armed.kq);
            fdtab::unhide(armed.mirror);
        }
    }

    pub(super) fn share_owner(&self) -> Result<(), errno::Errno> {
        self.state.lock().unwrap().owner.share()
    }

    /// Release the state, then signal the owner for each event queued
    /// under O_ASYNC: sending can reach another process's agent, which the
    /// inotify must not wait on locked.
    fn unlock(&self, mut s: std::sync::MutexGuard<'_, State>) {
        let raised = std::mem::take(&mut s.raised);
        let fd = s
            .fasync
            .as_ref()
            .filter(|_| raised > 0 && s.owner.is_async() && s.owner.won())
            .map(|f| f.fd);
        let owner = s.owner.owner();
        drop(s);
        if let Some(fd) = fd {
            for _ in 0..raised {
                owner.notify(fd, super::signal::POLL_IN);
            }
        }
    }

    /// fcntl's owner commands (F_SETOWN, F_SETSIG, ...); None for others.
    pub fn owner_fcntl(&self, cmd: u64, arg: u64) -> Option<i64> {
        self.state.lock().unwrap().owner.fcntl(cmd, arg)
    }

    /// Whether O_ASYNC is set.
    pub fn is_async(&self) -> bool {
        self.state.lock().unwrap().owner.is_async()
    }
}

impl Arrival for Inotify {
    /// The watcher thread saw a watched vnode change: decode what the
    /// inotify's kqueue holds, which queues (and signals) its events.
    fn arrived(&self) {
        let mut s = self.state.lock().unwrap();
        let Some((kq, mirror)) = s
            .fasync
            .as_ref()
            .and_then(|f| f.armed.as_ref())
            .map(|a| (a.kq, a.mirror))
        else {
            return;
        };
        // Drained first: a note after this is in both kqueues.
        drain(mirror);
        let r = collect(kq, &mut s, false);
        if r < 0 {
            crate::diag!("inotify O_ASYNC collect: errno {}", -r);
        }
        signal_pending(kq, !s.queue.is_empty());
        self.unlock(s);
    }
}

impl Drop for Inotify {
    fn drop(&mut self) {
        let s = self.state.get_mut().unwrap_or_else(|e| e.into_inner());
        if let Some(armed) = s.fasync.take().and_then(|f| f.armed) {
            disarm(armed);
        }
    }
}

/// Register inotify `ino` (kqueue `fd`, state `s`) with the watcher
/// thread, started on first use.
fn arm(ino: &Arc<Inotify>, fd: i32, s: &State) -> Result<Armed, errno::Errno> {
    let kq = private_kqueue(Some(fd))?;
    let mirror = match private_kqueue(None) {
        Ok(mirror) => mirror,
        Err(error) => {
            close_private(kq);
            return Err(error);
        }
    };
    let registered = (|| {
        for w in s.watches.values() {
            for fd in std::iter::once(w.fd).chain(w.entries.values().copied()) {
                if !vnode_note(mirror, fd, 0) {
                    return Err(errno::last());
                }
            }
        }
        let target: Weak<Inotify> = Arc::downgrade(ino);
        fasync::register(mirror, target)
    })();
    match registered {
        Ok(id) => Ok(Armed { kq, mirror, id }),
        Err(error) => {
            close_private(mirror);
            close_private(kq);
            Err(error)
        }
    }
}

/// Leave the watcher thread; closing the mirror drops its knotes.
fn disarm(armed: Armed) {
    fasync::unregister(armed.id);
    close_private(armed.mirror);
    close_private(armed.kq);
}

/// F_SETFL's O_ASYNC change (Linux `inotify_fasync`) on inotify `ino`
/// through guest fd `guest`, whose kqueue is `fd`.
pub fn set_async(ino: &Arc<Inotify>, fd: i32, guest: i32, on: bool) -> Result<(), errno::Errno> {
    let txn = ino.group.get().map(|g| g.begin()).transpose()?;
    let old = ino.state.lock().unwrap().fasync.as_ref().map(|f| f.fd);
    if old.is_some() != on {
        let change = |enabled, number| {
            if let Some(txn) = &txn {
                txn.each(|peer| super::ptrace::inotify_async(peer, ino.id, number, enabled))?;
            }
            set_watcher(ino, fd, number, enabled)
        };
        if let Err(error) =
            change(on, guest).and_then(|()| ino.state.lock().unwrap().owner.set_async(on))
        {
            if let Err(rollback) = change(!on, old.unwrap_or(guest)) {
                crate::diag!("inotify O_ASYNC rollback: errno {rollback}");
            }
            return Err(error);
        }
    }
    Ok(())
}

// Arm before acknowledging F_SETFL, even if this holder never reads the
// status flags. si_fd denotes the setter's number, not our surviving alias.
pub(super) fn peer_async(peer: i32, id: u64, guest: i32, on: bool) -> Result<(), errno::Errno> {
    use std::os::fd::AsRawFd;
    for (fd, kind) in fdtab::fds_where(|k| matches!(k, Kind::Inotify(ino) if ino.id == id)) {
        let Kind::Inotify(ino) = kind else {
            unreachable!()
        };
        let Some(group) = ino.group.get() else {
            continue;
        };
        group.authorize(peer)?;
        if !fdtab::visible(fd) {
            continue;
        }
        let pin = fdtab::pin_guest(fd)?;
        if matches!(pin.kind(), Some(Kind::Inotify(current)) if Arc::ptr_eq(current, &ino)) {
            return set_watcher(&ino, pin.descriptor().as_raw_fd(), guest, on);
        }
    }
    Err(errno::EBADF)
}

fn set_watcher(ino: &Arc<Inotify>, fd: i32, guest: i32, on: bool) -> Result<(), errno::Errno> {
    let mut s = ino.state.lock().unwrap();
    match (on, s.fasync.is_some()) {
        (true, false) => {
            let armed = arm(ino, fd, &s)?;
            s.fasync = Some(Fasync {
                fd: guest,
                armed: Some(armed),
            });
        }
        (false, true) => {
            if let Some(armed) = s.fasync.take().and_then(|f| f.armed) {
                disarm(armed);
            }
            s.owner.abstain();
        }
        _ => {}
    }
    Ok(())
}

/// Fork: an inotify is its watches (each on an inherited vnode fd), its
/// queued events and its O_ASYNC state (Linux children share the file;
/// here each process has a copy, sharing the owner's record, and one copy
/// signals the owner).
pub(super) fn save(ino: &Inotify, w: &mut super::fork_state::Writer) {
    use std::os::unix::ffi::OsStrExt;
    w.u64(ino.id);
    w.opt(ino.group.get(), |w, group| w.i32(group.fd()));
    let s = ino.state.lock().unwrap();
    w.seq(s.watches.iter(), |w, (wd, x)| {
        w.i32(*wd);
        w.retain_private(x.fd);
        w.i32(x.fd);
        w.u64(x.dev_ino.0);
        w.u64(x.dev_ino.1);
        w.u32(x.mask);
        w.bytes(std::ffi::OsStr::from_bytes(x.host.as_bytes()).as_bytes());
        w.opt(x.dir.as_ref(), |w, d| {
            w.seq(d.iter(), |w, (name, e)| {
                w.bytes(name);
                w.u64(e.0);
                w.i64(e.1);
                w.i64(e.2);
                w.bool(e.3);
            })
        });
        w.seq(x.entries.iter(), |w, (name, efd)| {
            w.bytes(name);
            w.retain_private(*efd);
            w.i32(*efd);
        });
    });
    w.i32(s.next_wd);
    w.seq(s.queue.iter(), |w, e| w.bytes(e));
    s.owner.save(w);
    w.opt(s.fasync.as_ref(), |w, f| w.i32(f.fd));
}

pub(super) fn load(r: &mut super::fork_state::Reader) -> Arc<Inotify> {
    let id = r.u64();
    let group = r.opt(|r| super::shared_files::Queue::load(r.i32(), id));
    let watches = r.seq(|r| {
        let wd = r.i32();
        let fd = r.i32();
        let watch = Watch {
            fd,
            dev_ino: (r.u64(), r.u64()),
            mask: r.u32(),
            host: CString::new(r.bytes()).unwrap_or_default(),
            dir: r.opt(|r| {
                r.seq(|r| (r.bytes(), (r.u64(), r.i64(), r.i64(), r.bool())))
                    .into_iter()
                    .collect()
            }),
            entries: r.seq(|r| (r.bytes(), r.i32())).into_iter().collect(),
        };
        if watch.dir.is_some() {
            direct::register(fd, &watch.host, true);
        }
        (wd, watch)
    });
    let next_wd = r.i32();
    let queue: VecDeque<Vec<u8>> = r.seq(|r| r.bytes()).into();
    let state = State {
        watches: watches.into_iter().collect(),
        next_wd,
        overflowed: queue.iter().any(|e| mask_of(e) == IN_Q_OVERFLOW),
        queue,
        owner: Fown::load(r),
        fasync: r.opt(|r| Fasync {
            fd: r.i32(),
            armed: None,
        }),
        raised: 0,
    };
    Arc::new(Inotify {
        id,
        group: group.map(Into::into).unwrap_or_default(),
        state: Mutex::new(state),
    })
}

/// Fork child: rebuild each inotify kqueue on its fd number.
pub fn after_fork_child() -> Result<(), errno::Errno> {
    let mut made: Vec<(i32, Arc<Inotify>)> = Vec::new();
    for (fd, k) in fdtab::fds_where(|k| matches!(k, Kind::Inotify(_))) {
        let Kind::Inotify(ino) = k else { continue };
        if let Some((source, _)) = made.iter().find(|(_, other)| Arc::ptr_eq(other, &ino)) {
            fdtab::restore_kqueue(fd, *source)?;
            continue;
        }
        // SAFETY: the parent's fd number, freed by Darwin in the child.
        unsafe {
            let kq = libc::kqueue();
            if kq < 0 {
                return Err(errno::last());
            }
            let result = fdtab::restore_kqueue(fd, kq);
            if kq != fd {
                libc::close(kq);
            }
            result?;
        }
        if let Some(group) = ino.group.get() {
            group.join()?;
        }
        let mut s = ino.state.lock().unwrap_or_else(|e| e.into_inner());
        for (wd, w) in &s.watches {
            if !register(fd, *wd, w.fd, None) {
                return Err(errno::last());
            }
            for efd in w.entries.values() {
                if !register_note(fd, *efd, entry_udata(*wd, *efd), None) {
                    return Err(errno::last());
                }
            }
        }
        if !s.queue.is_empty() && !signal_pending(fd, true) {
            return Err(errno::last());
        }
        if s.fasync.as_ref().is_some_and(|f| f.armed.is_none()) {
            let armed = arm(&ino, fd, &s)?;
            if let Some(f) = s.fasync.as_mut() {
                f.armed = Some(armed);
            }
        }
        drop(s);
        made.push((fd, ino));
    }
    Ok(())
}

#[cfg(test)]
mod tests;
