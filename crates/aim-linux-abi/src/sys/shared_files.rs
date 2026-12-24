//! CLONE_FILES and epoll groups use anonymous shared memory. Membership
//! and transaction ownership expire on process exit or host exec.
//! Process agents apply changes to their own guest slots before reply.
use super::{fdtab, fs, ptrace};
use crate::errno::{self, Errno};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering::SeqCst};

static FILE: AtomicI32 = AtomicI32::new(-1);
static LOCAL: AtomicBool = AtomicBool::new(false);

pub(super) fn active() -> bool {
    FILE.load(SeqCst) >= 0
}

fn pid() -> i32 {
    // SAFETY: no arguments.
    unsafe { libc::getpid() }
}

use aim_storage::kernfs::ProcessLock;
use std::{os::fd::IntoRawFd, sync::atomic::AtomicUsize};

#[repr(C)]
struct Group {
    transaction: ProcessLock,
    used: AtomicUsize,
    members: [ProcessLock; 16384],
}

fn host(e: std::io::Error) -> Errno {
    errno::from_darwin(e.raw_os_error().unwrap_or(libc::EIO))
}
fn create_group() -> Result<i32, Errno> {
    Ok(fdtab::hide(
        super::shared_object::create(size_of::<Group>())?.into_raw_fd(),
    ))
}
struct Mapping(*mut Group);
impl Mapping {
    fn new(fd: i32) -> Result<Self, Errno> {
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                size_of::<Group>(),
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd,
                0,
            )
        };
        if ptr == libc::MAP_FAILED {
            return Err(errno::last());
        }
        Ok(Self(ptr.cast()))
    }
}
impl std::ops::Deref for Mapping {
    type Target = Group;
    fn deref(&self) -> &Group {
        // Only internal zero-initialized shared descriptors are mapped.
        unsafe { &*self.0 }
    }
}
impl Drop for Mapping {
    fn drop(&mut self) {
        unsafe {
            libc::munmap(self.0.cast(), size_of::<Group>());
        }
    }
}
impl Group {
    fn members(&self) -> &[ProcessLock] {
        &self.members[..self.used.load(SeqCst)]
    }
    fn join(&self) -> Result<(), Errno> {
        for entry in self.members() {
            if entry.owner().map_err(host)? == Some(pid()) {
                return Ok(());
            }
        }
        for (index, entry) in self.members.iter().enumerate() {
            if entry.elect().map_err(host)? {
                self.used.fetch_max(index + 1, SeqCst);
                return Ok(());
            }
        }
        Err(errno::ENOSPC)
    }
    fn leave(&self) -> Result<(), Errno> {
        for entry in self.members() {
            entry.resign().map_err(host)?;
        }
        Ok(())
    }
    fn has(&self, peer: Option<i32>) -> Result<bool, Errno> {
        for entry in self.members() {
            if let Some(id) = entry.owner().map_err(host)?
                && id != pid()
                && peer.is_none_or(|p| p == id)
            {
                return Ok(true);
            }
        }
        Ok(false)
    }
    fn begin(&self, wait: bool) -> Result<(), Errno> {
        until(wait, || self.transaction.elect().map_err(host))
    }
}

/// Retries `claim` until it succeeds; EBUSY at once unless it may `wait`.
fn until(wait: bool, mut claim: impl FnMut() -> Result<bool, Errno>) -> Result<(), Errno> {
    while !claim()? {
        if !wait {
            return Err(errno::EBUSY);
        }
        std::thread::sleep(std::time::Duration::from_micros(50));
    }
    Ok(())
}

// A host mutex with other waiters cannot be copied into a fork child.
fn claim(local: &AtomicBool) -> Result<bool, Errno> {
    Ok(local.compare_exchange(false, true, SeqCst, SeqCst).is_ok())
}

fn join(fd: i32) -> Result<(), Errno> {
    if unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
        return Err(errno::last());
    }
    Mapping::new(fd)?.join()
}

pub(super) fn child(fd: Option<i32>) -> Result<(), Errno> {
    LOCAL.store(false, SeqCst);
    if let Some(fd) = fd {
        join(fd)?;
        FILE.store(fd, SeqCst);
        Ok(())
    } else {
        detach()
    }
}

fn detach() -> Result<(), Errno> {
    let fd = FILE.swap(-1, SeqCst);
    if fd >= 0 {
        let group = Mapping::new(fd)?;
        group.transaction.resign().map_err(host)?;
        group.leave()?;
        fdtab::close_fork_private(fd)?;
    }
    Ok(())
}

// An epoll inherited without CLONE_FILES shares only its open description.
// Its group is independent of both processes' descriptor tables.
pub(super) struct Queue {
    fd: i32,
    id: u64,
    local: AtomicBool,
}

impl Queue {
    pub(super) fn create(id: u64) -> Result<Arc<Self>, Errno> {
        let fd = create_group()?;
        let queue = Self::load(fd, id);
        queue.join()?;
        Ok(queue)
    }

    pub(super) fn load(fd: i32, id: u64) -> Arc<Self> {
        Arc::new(Self {
            fd,
            id,
            local: AtomicBool::new(false),
        })
    }

    pub(super) fn join(&self) -> Result<(), Errno> {
        self.local.store(false, SeqCst);
        join(self.fd)
    }

    pub(super) fn fd(&self) -> i32 {
        self.fd
    }
    pub(super) fn id(&self) -> u64 {
        self.id
    }

    pub(super) fn has_peers(&self) -> Result<bool, Errno> {
        Mapping::new(self.fd)?.has(None)
    }

    pub(super) fn authorize(&self, peer: i32) -> Result<(), Errno> {
        authorize_on(self.fd, peer)
    }

    pub(super) fn begin(self: &Arc<Self>) -> Result<Transaction, Errno> {
        self.enter(true)
    }

    /// EBUSY if another holds it and this may not `wait`.
    pub(super) fn enter(self: &Arc<Self>, wait: bool) -> Result<Transaction, Errno> {
        until(wait, || claim(&self.local))?;
        let mut txn = Transaction {
            file: -1,
            group: None,
            process: pid(),
            queue: Some(self.clone()),
        };
        let group = Mapping::new(self.fd)?;
        group.begin(wait)?;
        txn.group = Some(group);
        txn.file = self.fd;
        Ok(txn)
    }
}

impl Drop for Queue {
    fn drop(&mut self) {
        if let Err(e) = Mapping::new(self.fd).and_then(|g| g.leave()) {
            crate::diag!("epoll group leave: errno {e}");
        }
        if let Err(error) = fdtab::close_fork_private(self.fd) {
            crate::diag!("epoll group close: errno {error}");
        }
    }
}

pub(super) struct Transaction {
    queue: Option<Arc<Queue>>,
    file: i32,
    group: Option<Mapping>,
    process: i32,
}

impl Drop for Transaction {
    fn drop(&mut self) {
        // The child never owns the parent's transaction.
        if self.process == pid() {
            if self.file >= 0
                && (self.queue.is_some() || FILE.load(SeqCst) == self.file)
                && let Some(group) = &self.group
                && let Err(e) = group.transaction.resign().map_err(host)
            {
                crate::diag!("shared descriptor unlock: errno {e}");
            }
            self.queue
                .as_ref()
                .map_or(&LOCAL, |q| &q.local)
                .store(false, SeqCst);
        }
    }
}

pub(super) fn begin(create: bool) -> Result<Option<Transaction>, Errno> {
    enter(create, true)
}

/// EBUSY if another holds it and this may not `wait`.
pub(super) fn enter(create: bool, wait: bool) -> Result<Option<Transaction>, Errno> {
    if !create && !active() {
        return Ok(None);
    }
    until(wait, || claim(&LOCAL))?;
    let mut txn = Transaction {
        queue: None,
        file: -1,
        group: None,
        process: pid(),
    };
    if !active() {
        if !create {
            return Ok(None);
        }
        let fd = create_group()?;
        if let Err(error) = join(fd) {
            fdtab::close_fork_private(fd)?;
            return Err(error);
        }
        FILE.store(fd, SeqCst);
    }
    let fd = FILE.load(SeqCst);
    let group = Mapping::new(fd)?;
    group.begin(wait)?;
    txn.file = fd;
    txn.group = Some(group);
    if !create && !txn.group.as_ref().unwrap().has(None)? {
        detach()?;
        return Ok(None);
    }
    Ok(Some(txn))
}

impl Transaction {
    pub(super) fn queue_id(&self) -> u64 {
        self.queue.as_ref().map_or(0, |q| q.id)
    }

    pub(super) fn fd(&self) -> i32 {
        self.file
    }

    fn publish(&self, change: [i32; 3]) -> Result<(), Errno> {
        self.each(|peer| ptrace::file_change(peer, change))
    }

    pub(super) fn watch(
        &self,
        fd: i32,
        wd: i32,
        vnode: i32,
        mask: u32,
        previous: Option<u32>,
    ) -> Result<(), Errno> {
        let mut changed = Vec::new();
        let result = self.each(|peer| {
            ptrace::watch(peer, fd, wd, mask, vnode)?;
            changed.push(peer);
            Ok(())
        });
        if result.is_err() {
            for peer in changed {
                let undo = match previous {
                    Some(old) => ptrace::watch(peer, fd, wd, old, vnode),
                    None => ptrace::file_change(peer, [UNDO_WATCH, fd, wd]),
                };
                if let Err(e) = undo {
                    crate::diag!("CLONE_FILES watch rollback pid {peer} wd {wd}: errno {e}");
                }
            }
        }
        result
    }

    pub(super) fn each(
        &self,
        mut apply: impl FnMut(i32) -> Result<(), Errno>,
    ) -> Result<(), Errno> {
        let group = self.group.as_ref().unwrap();
        for member in group.members() {
            if let Some(peer) = member.owner().map_err(host)?
                && peer != pid()
                && let Err(error) = apply(peer)
                && member.owner().map_err(host)? == Some(peer)
            {
                return Err(error);
            }
        }
        Ok(())
    }
}

const CLOSE: i32 = 1;
const DUP: i32 = 2;
const FLAGS: i32 = 3;
const DUP_CLOEXEC: i32 = 4;
const RANGE: i32 = 5;
const RANGE_CLOEXEC: i32 = 6;
const EPOLL: i32 = 7;
const INOTIFY: i32 = 8;
const REMOVE_WATCH: i32 = 9;
const STATUS: i32 = 10;
const UNDO_WATCH: i32 = 11;
const DISCARD: i32 = 12;
const ALIAS: i32 = 13;
const ALIAS_CLOEXEC: i32 = 14;
const SIGNAL_MASK: i32 = 15;
const CHECK_REPLACE: i32 = 16;

// Separate from event::export tags.
const SIGNAL: u32 = 1 << 31;

pub(crate) fn authorize(peer: i32) -> Result<(), Errno> {
    authorize_on(FILE.load(SeqCst), peer)
}

fn authorize_on(fd: i32, peer: i32) -> Result<(), Errno> {
    if fd < 0 || peer <= 0 || peer == pid() {
        return Err(errno::EPERM);
    }
    let group = Mapping::new(fd)?;
    if group.transaction.owner().map_err(host)? != Some(peer) || !group.has(Some(peer))? {
        return Err(errno::EPERM);
    }
    Ok(())
}

// Darwin kqueues cannot travel over SCM_RIGHTS. Create one locally at
// the same guest slot, then replay control operations in both processes.
pub(super) fn queue(target: Option<i32>) -> Result<i32, Errno> {
    use std::os::fd::{FromRawFd, IntoRawFd, OwnedFd};
    if let Some(fd) = target {
        check_slot(fd)?;
    }
    // SAFETY: a successful kqueue call returns an owned descriptor.
    let raw = unsafe { libc::kqueue() };
    if raw < 0 {
        return Err(errno::last());
    }
    if let Some(fd) = target {
        return place(unsafe { OwnedFd::from_raw_fd(raw) }, fd).map(IntoRawFd::into_raw_fd);
    }
    Ok(raw)
}

fn check_slot(fd: i32) -> Result<(), Errno> {
    if fd < 0 || fdtab::visible(fd) {
        return Err(errno::EBADF);
    }
    if fdtab::is_hidden(fd) {
        return Err(errno::EBUSY);
    }
    Ok(())
}

fn place(file: std::os::fd::OwnedFd, target: i32) -> Result<std::os::fd::OwnedFd, Errno> {
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    // F_DUPFD never overwrites an internal descriptor, even one concurrently opened.
    let file = if file.as_raw_fd() == target {
        file
    } else {
        // SAFETY: the input remains owned until fcntl returns.
        let raw = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_DUPFD, target) };
        if raw < 0 {
            return Err(errno::last());
        }
        // SAFETY: F_DUPFD returned a fresh descriptor.
        let copy = unsafe { OwnedFd::from_raw_fd(raw) };
        if raw != target {
            return Err(errno::EBUSY);
        }
        copy
    };
    Ok(file)
}

pub(crate) fn install_pidfd(
    peer: i32,
    target: i32,
    nonblock: bool,
    pidfd: std::sync::Arc<super::wait::PidFd>,
) -> Result<(), Errno> {
    use std::os::fd::{FromRawFd, IntoRawFd, OwnedFd};
    let _guard = fdtab::lifecycle();
    authorize(peer)?;
    check_slot(target)?;
    let raw = pidfd.reopen()?;
    // SAFETY: reopen allocated a fresh kqueue owned by this transfer.
    let file = place(unsafe { OwnedFd::from_raw_fd(raw) }, target)?;
    fdtab::set_flags(target, nonblock, true);
    fdtab::insert(target, fdtab::Kind::PidFd(pidfd));
    if let Err(e) = fdtab::publish_typed_guest(target) {
        fdtab::on_close(target);
        return Err(e);
    }
    let _ = file.into_raw_fd();
    Ok(())
}

pub(crate) fn install(
    peer: i32,
    target: i32,
    flags: i32,
    kind: u32,
    mut files: Vec<std::os::fd::OwnedFd>,
) -> Result<(), Errno> {
    use std::os::fd::IntoRawFd;
    let _guard = fdtab::lifecycle();
    authorize(peer)?;
    if flags & !libc::FD_CLOEXEC != 0 {
        return Err(errno::EBADF);
    }
    check_slot(target)?;
    let file = files.remove(0);
    let typed = match kind {
        0 if files.is_empty() => None,
        0 => return Err(errno::EINVAL),
        SIGNAL => {
            use std::os::fd::AsRawFd;
            let [mask]: [_; 1] = files.try_into().map_err(|_| errno::EINVAL)?;
            Some(fdtab::Kind::Signal(super::signalfd::load(
                mask.as_raw_fd(),
            )?))
        }
        tag => Some(super::event::import(tag, files)?),
    };
    let file = place(file, target)?;
    if let Some(fdtab::Kind::Signal(description)) = &typed {
        super::signalfd::install(target, description)?;
    }
    // SAFETY: file owns the exact requested slot.
    if unsafe { libc::fcntl(target, libc::F_SETFD, flags) } < 0 {
        return Err(errno::last());
    }
    let adopted = if let Some(kind) = typed {
        fdtab::insert(target, kind);
        Ok(())
    } else {
        fdtab::adopt_received(target)
    };
    if let Err(e) = adopted.and_then(|()| fdtab::publish_guest(target)) {
        fdtab::on_close(target);
        return Err(e);
    }
    let _ = file.into_raw_fd();
    Ok(())
}

// Open and accept can block on a sibling. The new host descriptor stays
// unpublished until the wait has ended and the transaction can start.
pub(super) fn opened(result: i64) -> i64 {
    if result < 0 {
        return result;
    }
    let fd = result as i32;
    let txn = begin(false);
    {
        let _guard = fdtab::lifecycle();
        if let Err(error) = txn
            .as_ref()
            .map_err(|&e| e)
            .and_then(|_| fdtab::publish_guest(fd))
        {
            fdtab::on_close(fd);
            // SAFETY: the producer owns this unpublished descriptor.
            unsafe {
                libc::close(fd);
            }
            return -(error as i64);
        }
    }
    match txn {
        Ok(Some(txn)) => single(&txn, fd, None),
        _ => result,
    }
}

// The local producer retains ownership until copyout succeeds. Undo
// provisional peer installs before releasing the shared-table lock.
pub(super) struct Batch<'a> {
    txn: &'a Transaction,
    installed: Vec<(i32, i32)>,
}

impl Transaction {
    pub(super) fn batch(&self) -> Batch<'_> {
        Batch {
            txn: self,
            installed: Vec::new(),
        }
    }
}

impl Batch<'_> {
    pub(super) fn install(&mut self, fd: &mut i32) -> Result<(), Errno> {
        publish(self.txn, fd, &mut self.installed, None)
    }

    pub(super) fn commit(mut self) {
        self.installed.clear();
    }
}

impl Drop for Batch<'_> {
    fn drop(&mut self) {
        let _ = rollback(&mut self.installed, 0);
    }
}

// Both pipe and socketpair have faulted the output buffer in before
// creating the two descriptions. Return the final slot numbers only.
pub(super) fn pair(txn: Option<Transaction>, mut fds: [i32; 2], out: u64) -> i64 {
    {
        let _guard = fdtab::lifecycle();
        let result = (|| {
            for fd in fds {
                fdtab::publish_guest(fd)?;
            }
            if txn.is_none() {
                // SAFETY: a checked guest int[2] and initialized integers.
                unsafe { super::user_memory::write_value(out, &fds) }?;
            }
            Ok::<_, Errno>(())
        })();
        if let Err(error) = result {
            for fd in fds {
                if fdtab::visible(fd) {
                    fdtab::withdraw_guest(fd).expect("new pair owns its slots");
                }
                fdtab::on_close(fd);
                // SAFETY: both descriptors belong to the failed creation.
                unsafe {
                    libc::close(fd);
                }
            }
            return -(error as i64);
        }
    }
    let Some(txn) = txn else {
        return 0;
    };
    let mut batch = txn.batch();
    let result = (|| {
        for fd in &mut fds {
            batch.install(fd)?;
        }
        // SAFETY: same checked guest buffer, after any slot moves.
        unsafe { super::user_memory::write_value(out, &fds) }
    })();
    if let Err(error) = result {
        drop(batch);
        for fd in fds {
            if let Err(e) = discard(fd) {
                crate::diag!("CLONE_FILES discard fd {fd}: errno {e}");
            }
        }
        return -(error as i64);
    }
    batch.commit();
    0
}

pub(super) fn single(txn: &Transaction, mut fd: i32, source: Option<i32>) -> i64 {
    let mut installed = Vec::new();
    if let Err(error) = publish(txn, &mut fd, &mut installed, source) {
        if let Err(e) = discard(fd) {
            crate::diag!("CLONE_FILES discard fd {fd}: errno {e}");
        }
        return -(error as i64);
    }
    fd as i64
}

// These slots never reached the guest. A guest close would also release
// unrelated POSIX record locks on this inode.
fn discard(fd: i32) -> Result<(), Errno> {
    let _guard = fdtab::lifecycle();
    fdtab::require_guest_visible(fd)?;
    fdtab::withdraw_guest(fd)?;
    fdtab::on_close(fd);
    // SAFETY: the transaction owns the provisional slot.
    if unsafe { libc::close(fd) } < 0 {
        return Err(errno::last());
    }
    Ok(())
}

fn rollback(installed: &mut Vec<(i32, i32)>, start: usize) -> Result<(), Errno> {
    let mut result = Ok(());
    for (peer, slot) in installed.drain(start..).rev() {
        if let Err(error) = ptrace::file_change(peer, [DISCARD, slot, 0]) {
            crate::diag!("CLONE_FILES rollback pid {peer} fd {slot}: errno {error}");
            result = Err(error);
        }
    }
    result
}

// A concurrent open in another Darwin process can own the same low
// number even while it waits for this transaction. Move the description
// (never repeat open/accept) and try the next slot without overwriting
// a peer's descriptor or reporting a guest close to the POSIX lock owner.
fn move_slot(fd: i32) -> Result<i32, Errno> {
    use std::os::fd::{FromRawFd, IntoRawFd, OwnedFd};
    let _guard = fdtab::lifecycle();
    fdtab::require_guest_visible(fd)?;
    // SAFETY: the lifecycle guard keeps the newly allocated descriptor live.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    if flags < 0 {
        return Err(errno::last());
    }
    let cmd = if flags & libc::FD_CLOEXEC != 0 {
        libc::F_DUPFD_CLOEXEC
    } else {
        libc::F_DUPFD
    };
    let next = unsafe { libc::fcntl(fd, cmd, fd + 1) };
    if next < 0 {
        let error = errno::last();
        return Err(if error == errno::EINVAL {
            errno::from_darwin(libc::EMFILE)
        } else {
            error
        });
    }
    // SAFETY: F_DUPFD returned a fresh descriptor owned by this transaction.
    let copy = unsafe { OwnedFd::from_raw_fd(next) };
    fdtab::on_dup(fd, next);
    if let Err(e) = fdtab::publish_guest(next) {
        fdtab::on_close(next);
        return Err(e);
    }
    fdtab::withdraw_guest(fd).expect("transaction owns unpublished slot");
    fdtab::on_close(fd);
    // SAFETY: the original slot is now private, the copy owns the description.
    if unsafe { libc::close(fd) } < 0 {
        crate::diag!("CLONE_FILES retired slot {fd}: errno {}", errno::last());
    }
    Ok(copy.into_raw_fd())
}

fn publish(
    txn: &Transaction,
    slot: &mut i32,
    installed: &mut Vec<(i32, i32)>,
    source: Option<i32>,
) -> Result<(), Errno> {
    use std::os::fd::AsRawFd;
    let start = installed.len();
    // SAFETY: the transaction excludes shared closes and dup replacements.
    let flags = unsafe { libc::fcntl(*slot, libc::F_GETFD) };
    if flags < 0 {
        return Err(errno::last());
    }
    let cloexec = flags & libc::FD_CLOEXEC != 0;
    let original = *slot;
    let mut send = |install: &dyn Fn(i32, i32) -> Result<(), Errno>| {
        loop {
            let fd = *slot;
            let result = txn.each(|peer| {
                install(peer, fd)?;
                installed.push((peer, fd));
                Ok(())
            });
            if result.is_ok() {
                return Ok(());
            }
            rollback(installed, start)?;
            if result != Err(errno::EBUSY) {
                return result;
            }
            *slot = move_slot(fd)?;
        }
    };
    if let Some(from) = source {
        let op = if cloexec { ALIAS_CLOEXEC } else { ALIAS };
        return send(&|peer, fd| ptrace::file_change(peer, [op, from, fd]));
    }
    let mut options = if cloexec { 0o2000000 } else { 0 };
    match fdtab::get(original) {
        Some(fdtab::Kind::PidFd(p)) => {
            let nonblock = fdtab::nonblocking(original);
            send(&|peer, fd| ptrace::pidfd(peer, fd, nonblock, &p))
        }
        Some(fdtab::Kind::Epoll(_)) => {
            send(&|peer, fd| ptrace::file_change(peer, [EPOLL, fd, options]))
        }
        Some(fdtab::Kind::Inotify(_)) => {
            if fdtab::nonblocking(original) {
                options |= 0o4000;
            }
            send(&|peer, fd| ptrace::file_change(peer, [INOTIFY, fd, options]))
        }
        _ => {
            let held = fdtab::pin_guest(original)?;
            let mut files = vec![held.descriptor().as_raw_fd()];
            let kind = if let Some(fdtab::Kind::Signal(description)) = held.kind() {
                files.push(super::signalfd::shared(description).as_raw_fd());
                SIGNAL
            } else {
                super::event::export(held.kind(), &mut files)?
            };
            send(&|peer, fd| ptrace::file_install(peer, fd, flags, kind, &files))
        }
    }
}

fn alias(from: i32, to: i32, cloexec: bool) -> Result<(), Errno> {
    check_slot(to)?;
    let cmd = if cloexec { 1030 } else { 0 };
    let fd = fs::fcntl([from as u64, cmd, to as u64, 0, 0, 0]);
    if fd < 0 {
        // An out-of-range F_DUPFD minimum is an invalid dup3 target.
        return Err(if fd == -(errno::EINVAL as i64) {
            errno::EBADF
        } else {
            -fd as i32
        });
    }
    if fd != to as i64 {
        discard(fd as i32)?;
        return Err(errno::EBUSY);
    }
    Ok(())
}

fn check_replace(from: i32, to: i32) -> Result<(), Errno> {
    fdtab::require_guest_visible(from)?;
    fdtab::require_guest_visible(to)?;
    // A peer may have lowered its host descriptor limit since clone.
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: writable local result.
    if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) } < 0 {
        return Err(errno::last());
    }
    if to as u64 >= limit.rlim_cur {
        return Err(errno::EBADF);
    }
    Ok(())
}

fn duplicate(txn: &Transaction, from: i32, to: i32, flags: u64) -> Result<(), Errno> {
    fs::check_dup3(from, to, flags)?;
    let cloexec = flags != 0;
    if fdtab::visible(to) {
        // Do not release the old description or its POSIX locks until
        // all members have admitted the replacement.
        check_replace(from, to)?;
        txn.publish([CHECK_REPLACE, from, to])?;
        let result = fs::dup3([from as u64, to as u64, flags, 0, 0, 0]);
        if result < 0 {
            return Err(-result as i32);
        }
        let op = if cloexec { DUP_CLOEXEC } else { DUP };
        return txn.publish([op, from, to]);
    }

    // F_DUPFD cannot clobber a concurrent host allocation. A fixed slot
    // cannot move, so unwind every provisional alias on refusal.
    alias(from, to, cloexec)?;
    let op = if cloexec { ALIAS_CLOEXEC } else { ALIAS };
    let mut installed = Vec::new();
    let result = txn.each(|peer| {
        ptrace::file_change(peer, [op, from, to])?;
        installed.push((peer, to));
        Ok(())
    });
    if result.is_err() {
        let peers = rollback(&mut installed, 0);
        discard(to)?;
        peers?;
    }
    result
}

pub(super) fn receive(peer: i32, [op, from, to]: [i32; 3]) -> Result<(), Errno> {
    authorize(peer)?;
    let result = match op {
        EPOLL => super::epoll::create(to as u64, Some(from)),
        INOTIFY => super::inotify::create(to as u64, Some(from)),
        REMOVE_WATCH => super::inotify::inotify_rm_watch([from as u64, to as u64, 0, 0, 0, 0]),

        RANGE | RANGE_CLOEXEC => fs::close_range([
            from as u64,
            to as u64,
            if op == RANGE { 0 } else { 4 },
            0,
            0,
            0,
        ]),
        SIGNAL_MASK => {
            if !matches!(fdtab::get(from), Some(fdtab::Kind::Signal(_))) {
                return Err(errno::EBADF);
            }
            super::signal::wake_readers();
            0
        }
        DISCARD => return discard(from),
        CHECK_REPLACE => return check_replace(from, to),
        ALIAS | ALIAS_CLOEXEC => return alias(from, to, op == ALIAS_CLOEXEC),
        CLOSE => fs::close([from as u64, 0, 0, 0, 0, 0]),
        DUP | DUP_CLOEXEC => fs::dup3([
            from as u64,
            to as u64,
            if op == DUP_CLOEXEC { 0o2000000 } else { 0 },
            0,
            0,
            0,
        ]),
        STATUS => fs::fcntl([from as u64, 4, to as u64, 0, 0, 0]),
        UNDO_WATCH => super::inotify::undo_watch(from, to),
        FLAGS => fs::fcntl([from as u64, 2, to as u64, 0, 0, 0]),
        _ => return Err(errno::EINVAL),
    };
    if result < 0 {
        return Err(-result as i32);
    }
    Ok(())
}

pub(super) fn unshare() -> Result<(), Errno> {
    let _txn = begin(false)?;
    detach()
}

pub(super) fn update(nr: u64, a: [u64; 6], run: impl FnOnce() -> i64) -> i64 {
    let txn = match begin(false) {
        Ok(Some(txn)) => txn,
        Ok(None) => return run(),
        Err(e) => return -(e as i64),
    };
    if nr == 24 {
        let to = a[1] as i32;
        return duplicate(&txn, a[0] as i32, to, a[2])
            .map_or_else(|error| -(error as i64), |()| to as i64);
    }
    let result = run();
    if result < 0 {
        return result;
    }
    let from = a[0] as i32;
    let change = match nr {
        74 if from == -1 => return single(&txn, result as i32, None),
        74 => [SIGNAL_MASK, from, 0],
        28 => [REMOVE_WATCH, from, a[1] as i32],
        19 | 20 | 26 | 85 | 198 | 279 => return single(&txn, result as i32, None),
        436 => [
            if a[2] == 0 { RANGE } else { RANGE_CLOEXEC },
            from,
            a[1] as i32,
        ],
        57 => [CLOSE, from, 0],
        25 if a[1] == 4 => {
            // Other descriptors already share Darwin's open description.
            if !matches!(
                fdtab::get(from),
                Some(
                    fdtab::Kind::Epoll(_)
                        | fdtab::Kind::Inotify(_)
                        | fdtab::Kind::PidFd(_)
                        | fdtab::Kind::Signal(_)
                )
            ) {
                return result;
            }
            [STATUS, from, a[2] as i32]
        }
        25 if a[1] == 2 => [FLAGS, from, a[2] as i32 & 1],
        23 | 25 => return single(&txn, result as i32, Some(from)),
        _ => unreachable!(),
    };
    match txn.publish(change) {
        Ok(()) => result,
        Err(e) => -(e as i64),
    }
}
