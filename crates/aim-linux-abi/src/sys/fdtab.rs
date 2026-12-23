//! Guest fds whose Linux behaviour is more than the Darwin object behind
//! them.
//!
//! Every guest fd is a real host fd, so dup, fork, close-on-exec and
//! descriptor passing keep working. Some need Linux semantics on top: an
//! eventfd uses a socketpair for readiness and a shared counter, a SEQPACKET
//! socket is a framed stream socket, epoll and inotify are kqueues. Those
//! fds are listed here and have their [`SLOW`] byte set, so the lean path in
//! `trampoline.S` sends read, write, pread, pwrite and close on them to Rust.
//!
//! Sockets carry a marker (the `SO_LINGER` time, meaningless while lingering
//! is off), and memfds marker flags, so a SEQPACKET or datagram socket or a
//! memfd that arrives by `SCM_RIGHTS`, across exec or from the binder driver
//! is recognized by [`adopt`].

use parking_lot::RwLock;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, LazyLock, Mutex, OnceLock};

use super::{epoll, evdev, event, inotify, memfd, net, random, sync_file};

/// Guest fds below this have a byte in [`SLOW`]; the lean path sends larger
/// fds to Rust.
pub const SLOW_FDS: usize = 65536;

/// Read by `trampoline.S`: nonzero sends read/write/pread/pwrite/close on
/// the fd to Rust.
pub static SLOW: [AtomicU8; SLOW_FDS] = [const { AtomicU8::new(0) }; SLOW_FDS];

#[derive(Clone)]
pub enum Kind {
    Pty(Arc<super::pty_owner::Description>),
    Regular(Arc<super::regular_file::Description>),
    /// A Linux O_PATH open description; flags do not grant read/write access.
    Path(Arc<PathDescription>),
    ProxyFile,
    Event(Arc<event::EventFd>),
    Timer(Arc<event::TimerFd>),
    Signal(Arc<super::signalfd::SignalFd>),
    Sock(Arc<net::Sock>),
    Epoll(Arc<epoll::Epoll>),
    Memory(Arc<memfd::native::Open>),

    Inotify(Arc<inotify::Inotify>),
    /// A directory stream: host entries read once, or a synthesized
    /// `/proc`/`/sys` directory.
    Dir(Arc<Mutex<super::dir::DirStream>>),
    /// Synthetic file snapshot and optional transaction owner in a shared open description.
    Snapshot(Arc<super::control::Snapshot>),
    /// An empty tracefs event stream, backed by a datagram receive queue.
    TracePipe(Arc<super::tracefs::Open>),
    ProcMem(super::proc_mem::Open),
    /// A stored kernfs control.
    Control(Arc<std::path::PathBuf>),
    /// An open evdev device (`/dev/input/eventN`).
    Evdev(Arc<evdev::Evdev>),
    /// A fence (`sync_file`); its state is the host socket's.
    SyncFile,
    /// `/dev/random` or `/dev/urandom` open for writing (`random`).
    Random,
    /// An ashmem region (`ashmem`): read and mapped through shared memory,
    /// never written (the driver has no write).
    Ashmem(Arc<super::ashmem::Open>),
    /// A binder device file; the daemon holds its state.
    Binder(aim_binder_host::client::BinderFile),
    /// `/dev/kmsg` or `/proc/kmsg` (`kmsg`).
    Kmsg(Arc<super::kmsg::Open>),
    /// A control file of a cgroup filesystem (`cgroup`).
    Cgroup(Arc<super::cgroup::Open>),
    /// A pidfd (`wait`): a kqueue.
    PidFd(Arc<super::wait::PidFd>),
    /// A BPF anon inode with no read, write or seek.
    Bpf(Arc<super::bpf::Description>),
}

pub(super) struct PathProof(std::os::fd::OwnedFd);
impl PathProof {
    fn new(fd: std::os::fd::OwnedFd) -> Arc<Self> {
        use std::os::fd::{FromRawFd, IntoRawFd};
        Arc::new(Self(unsafe {
            std::os::fd::OwnedFd::from_raw_fd(hide(fd.into_raw_fd()))
        }))
    }
}
impl Drop for PathProof {
    fn drop(&mut self) {
        use std::os::fd::AsRawFd;
        unhide(self.0.as_raw_fd());
    }
}

pub struct PathDescription {
    pub flags: u64,
    pub reference: Option<aim_binder_host::path_file::PathReference>,
    proof: Mutex<Option<Arc<PathProof>>>,
}
impl PathDescription {
    pub(super) fn new(flags: u64) -> Arc<Self> {
        Arc::new(Self {
            flags: flags & !super::fs::O_CLOEXEC,
            reference: None,
            proof: Mutex::new(None),
        })
    }
    pub(super) fn open_character(
        resolved: &crate::vfs::Resolved,
        flags: u64,
    ) -> Result<i32, crate::errno::Errno> {
        Self::open_node(
            resolved.host.as_bytes(),
            resolved.guest.clone(),
            flags,
            false,
        )
    }
    pub(super) fn open_control(
        host: &std::path::Path,
        flags: u64,
    ) -> Result<i32, crate::errno::Errno> {
        use std::os::unix::ffi::OsStrExt;
        let guest = crate::vfs::guest_path_of_host(host).ok_or(crate::errno::ENOENT)?;
        Self::open_node(host.as_os_str().as_bytes(), guest, flags, true)
    }
    fn open_node(
        bytes: &[u8],
        guest: String,
        flags: u64,
        control: bool,
    ) -> Result<i32, crate::errno::Errno> {
        use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd, OwnedFd};
        let split = bytes
            .iter()
            .rposition(|&byte| byte == b'/')
            .ok_or(crate::errno::EINVAL)?;
        let parent =
            std::ffi::CString::new(&bytes[..split.max(1)]).map_err(|_| crate::errno::EINVAL)?;
        let name = std::ffi::CString::new(&bytes[split + 1..]).map_err(|_| crate::errno::EINVAL)?;
        let raw = unsafe {
            libc::open(
                parent.as_ptr(),
                libc::O_EVTONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
            )
        };
        if raw < 0 {
            return Err(crate::errno::last());
        }
        let directory = unsafe { OwnedFd::from_raw_fd(raw) };
        let reference = aim_binder_host::path_file::PathReference::capture_node(
            directory.as_raw_fd(),
            &name,
            guest,
            control,
        )
        .map_err(|error| crate::errno::from_darwin(error.raw_os_error().unwrap_or(libc::EIO)))?;
        if flags & super::fs::O_CLOEXEC == 0 && unsafe { libc::fcntl(raw, libc::F_SETFD, 0) } < 0 {
            return Err(crate::errno::last());
        }
        let fd = directory.into_raw_fd();
        insert(
            fd,
            Kind::Path(Arc::new(Self {
                flags: flags & !super::fs::O_CLOEXEC,
                reference: Some(reference),
                proof: Mutex::new(None),
            })),
        );
        Ok(fd)
    }
}

pub(crate) fn character_reference(fd: i32) -> Option<aim_binder_host::path_file::PathReference> {
    path_reference(fd).filter(|r| !r.is_control())
}

pub(crate) fn path_reference(fd: i32) -> Option<aim_binder_host::path_file::PathReference> {
    match get(fd) {
        Some(Kind::Path(path)) => path.reference.clone(),
        _ => None,
    }
}

/// Keeps a hidden proof alive through the actual descriptor transfer syscall.
pub struct ExportedFd {
    pub fd: i32,
    _proof: Option<Arc<PathProof>>,
    _pin: Pinned,
}
pub(super) fn export_fd(fd: i32) -> Result<ExportedFd, crate::errno::Errno> {
    export_pinned(pin_guest(fd)?)
}
pub(super) fn export_pinned(pin: Pinned) -> Result<ExportedFd, crate::errno::Errno> {
    use std::os::fd::AsRawFd;
    let fd = pin.descriptor().as_raw_fd();
    if let Some(Kind::Pty(description)) = pin.kind() {
        return Ok(ExportedFd {
            fd: description.carrier()?.as_raw_fd(),
            _proof: None,
            _pin: pin,
        });
    }
    if let Some(Kind::PidFd(pidfd)) = pin.kind() {
        let carrier = PathProof::new(pidfd.carrier(fd)?);
        return Ok(ExportedFd {
            fd: carrier.0.as_raw_fd(),
            _proof: Some(carrier),
            _pin: pin,
        });
    }
    let Some(Kind::Path(path)) = pin.kind() else {
        return Ok(ExportedFd {
            fd,
            _proof: None,
            _pin: pin,
        });
    };
    let mut proof = path.proof.lock().unwrap();
    if proof.is_none() {
        let carrier = super::binder::create_path(fd, path.flags as u32, path.reference.as_ref())?;
        *proof = Some(PathProof::new(carrier));
    }
    let held = proof.as_ref().unwrap().clone();
    drop(proof);
    Ok(ExportedFd {
        fd: held.0.as_raw_fd(),
        _proof: Some(held),
        _pin: pin,
    })
}
pub enum ScmExport {
    Regular(RegularExport),
    Socket(super::net::SocketExport),
    Other(ExportedFd),
}
pub fn export_scm(fd: i32) -> Result<ScmExport, crate::errno::Errno> {
    let pin = pin_guest(fd)?;
    // Regular files' and sockets' receipts travel through the binder host;
    // without one (a run without guest-init) the host passes the fd itself.
    if !super::binder::connected() {
        return export_pinned(pin).map(ScmExport::Other);
    }
    match pin.kind().cloned() {
        Some(Kind::Regular(description)) => {
            super::regular_file::export(pin, description).map(ScmExport::Regular)
        }
        // A socket with its sockfs record travels by its receipt. One that
        // came from outside the guest (a program's inherited stdio) has
        // none, and is passed as itself; its receiver recognizes it as
        // the sender did (`net::adopt`).
        Some(Kind::Sock(socket)) if socket.inode_allocation.lock().unwrap().is_some() => {
            super::net::export_socket_pinned(pin).map(ScmExport::Socket)
        }
        _ => export_pinned(pin).map(ScmExport::Other),
    }
}

pub(super) fn install_path(fd: i32) -> Result<(), crate::errno::Errno> {
    use std::os::fd::{AsRawFd, BorrowedFd};
    let old_flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    if old_flags < 0 {
        return Err(crate::errno::last());
    }
    let adopted = aim_binder_host::path_file::unwrap(unsafe { BorrowedFd::borrow_raw(fd) })
        .map_err(|error| crate::errno::from_darwin(error.raw_os_error().unwrap_or(libc::EIO)))?;
    let proof =
        PathProof::new(adopted.proof.try_clone().map_err(|error| {
            crate::errno::from_darwin(error.raw_os_error().unwrap_or(libc::EIO))
        })?);
    on_close(fd);
    if unsafe { libc::dup2(adopted.backing.as_raw_fd(), fd) } < 0 {
        return Err(crate::errno::last());
    }
    if unsafe { libc::fcntl(fd, libc::F_SETFD, old_flags) } < 0 {
        return Err(crate::errno::last());
    }
    super::fuse_client::adopt(fd)?;
    insert(
        fd,
        Kind::Path(Arc::new(PathDescription {
            flags: adopted.flags as u64,
            reference: adopted.reference,
            proof: Mutex::new(Some(proof)),
        })),
    );
    Ok(())
}

/// The imported send right remains owned by the Binder receipt. The target
/// slot stays unpublished until its complete typed description is validated.
pub fn install_fileport(
    fd: i32,
    port: aim_binder_host::mach::Port,
) -> Result<(), crate::errno::Errno> {
    use std::os::fd::{AsRawFd, FromRawFd};
    let backing = aim_storage::private_fd::PrivateFd::allocate(|| {
        let raw = aim_binder_host::mach::port_to_fd(port)
            .ok_or_else(|| std::io::Error::from_raw_os_error(libc::EIO))?;
        Ok(unsafe { std::os::fd::OwnedFd::from_raw_fd(raw) })
    })
    .map_err(|error| crate::errno::from_darwin(error.raw_os_error().unwrap_or(libc::EIO)))?;
    let guard = close_admission(fd)?;
    if is_hidden(fd) {
        return Err(crate::errno::EBADF);
    }
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    if flags < 0 {
        return Err(crate::errno::last());
    }
    let retired = get(fd);
    let retired_fuse = super::fuse_client::get(fd);
    let posix = guest_close_owner(fd)?;
    let socket = matches!(retired, Some(Kind::Sock(_)));
    let was_visible = visible(fd);
    if was_visible {
        withdraw_guest(fd)?;
    }
    let result = unsafe { libc::dup2(backing.as_raw_fd(), fd) };
    if result >= 0 {
        on_close(fd);
    } else if was_visible {
        publish_guest(fd)?;
    }
    let error = if result < 0 {
        Some(crate::errno::last())
    } else if unsafe { libc::fcntl(fd, libc::F_SETFD, flags) } < 0 {
        Some(crate::errno::last())
    } else {
        None
    };
    let binder_flush = guard.finish(result >= 0 && was_visible);
    drop(retired);
    drop(retired_fuse);
    drop(backing);
    if result >= 0 && socket {
        super::close_effects::note_socket_close();
    }
    if result >= 0 {
        finish_guest_close(posix)?;
    }
    report_replaced_flush(binder_flush);
    match error {
        Some(error) => Err(error),
        None => Ok(()),
    }
}

/// Receipt-owned reserved descriptors may still be unpublished. Hidden storage
/// descriptors never belong to a Binder receipt or a guest close operation.
pub fn close_owned_guest(fd: i32, allow_reserved: bool) -> Result<(), crate::errno::Errno> {
    close_owned(fd, allow_reserved)
}
/// Commit a validated exec close set. All slow owner acknowledgements finish
/// before the first native descriptor is closed, and typed owners stay pinned
/// through the native close loop so their retirement cannot publish early.
pub(super) fn close_exec_batch(mut targets: Vec<i32>) -> Result<(), crate::errno::Errno> {
    targets.sort_unstable();
    if targets.windows(2).any(|pair| pair[0] == pair[1]) {
        return Err(crate::errno::EINVAL);
    }
    let mut closed = Vec::with_capacity(targets.len());
    for fd in targets {
        let mut guard = close_admission(fd)?;
        // The native exec close loop runs later and can still be aborted.
        let last_socket = guard.last_socket.take();
        if is_hidden(fd) || !visible(fd) {
            return Err(crate::errno::EBADF);
        }
        let retained = get(fd);
        let file = super::fuse_client::get(fd);
        let posix = guest_close_owner(fd)?;
        let socket = matches!(retained, Some(Kind::Sock(_)));
        withdraw_guest(fd)?;
        on_close(fd);
        let binder_flush = guard.finish(true);
        let flush = file.as_ref().map(|file| {
            super::fuse_cache::flush_file(file).and_then(|_| super::fuse_client::flush(file))
        });
        finish_guest_close(posix)?;
        binder_flush?;
        flush.unwrap_or(Ok(()))?;
        closed.push((fd, socket, retained, file, last_socket));
    }
    #[cfg(test)]
    BEFORE_EXEC_NATIVE_CLOSE.with(|hook| {
        if let Some(hook) = hook.borrow_mut().take() {
            hook();
        }
    });
    // Socket retirement is only observed by later guest socket operations.
    // Admit it before native close so the close loop itself contains no lock,
    // IPC, file-system operation, or owner drop between observable closes.
    for (_, socket, ..) in &closed {
        if *socket {
            super::close_effects::note_socket_close();
        }
    }
    let mut error = None;
    for (fd, _, _, _, last_socket) in &mut closed {
        if unsafe { libc::close(*fd) } < 0 {
            *last_socket = None;
            error.get_or_insert_with(crate::errno::last);
        }
    }
    for receipt in closed.iter().filter_map(|entry| entry.4) {
        reclaim_socket(receipt);
    }
    drop(closed);
    error.map_or(Ok(()), Err)
}
#[cfg(test)]
thread_local! {pub(super) static BEFORE_EXEC_NATIVE_CLOSE:std::cell::RefCell<Option<Box<dyn FnOnce()>>>=const{std::cell::RefCell::new(None)};}
fn close_owned(fd: i32, allow_reserved: bool) -> Result<(), crate::errno::Errno> {
    let guard = close_admission(fd)?;
    if is_hidden(fd) || (!allow_reserved && !visible(fd)) {
        return Err(crate::errno::EBADF);
    }
    let retained = get(fd);
    let file = super::fuse_client::get(fd);
    let posix = guest_close_owner(fd)?;
    let socket = matches!(retained, Some(Kind::Sock(_)));
    if visible(fd) {
        withdraw_guest(fd)?;
    }
    on_close(fd);
    let result = unsafe { libc::close(fd) };
    let error = if result < 0 {
        let error = crate::errno::last();
        if allow_reserved && error == crate::errno::EBADF {
            None
        } else {
            Some(error)
        }
    } else {
        None
    };
    let binder_flush = guard.finish(result >= 0);
    let flush = if error.is_none() {
        file.as_ref().map(|file| {
            super::fuse_cache::flush_file(file).and_then(|_| super::fuse_client::flush(file))
        })
    } else {
        None
    };
    drop(retained);
    drop(file);
    if result >= 0 && socket {
        super::close_effects::note_socket_close();
    }
    match error {
        Some(error) => Err(error),
        None => {
            finish_guest_close(posix)?;
            binder_flush?;
            flush.unwrap_or(Ok(()))
        }
    }
}
pub(super) type CloseOwner = Option<(
    std::sync::Arc<super::posix_locks::Client>,
    aim_storage::inode_lease::Identity,
)>;
pub(super) fn guest_close_owner(fd: i32) -> Result<CloseOwner, crate::errno::Errno> {
    let client = match super::posix_locks::current() {
        Ok(client) => client,
        Err(37) => return Ok(None),
        Err(error) => return Err(error),
    };
    let identity = match aim_storage::inode_lease::Identity::from_fd(unsafe {
        std::os::fd::BorrowedFd::borrow_raw(fd)
    }) {
        Ok(identity) => identity,
        Err(error) if error.raw_os_error() == Some(libc::EBADF) => return Ok(None),
        Err(error) => {
            return Err(crate::errno::from_darwin(
                error.raw_os_error().unwrap_or(libc::EIO),
            ));
        }
    };
    Ok(Some((client, identity)))
}
pub(super) fn finish_guest_close(owner: CloseOwner) -> Result<(), crate::errno::Errno> {
    if let Some((client, identity)) = owner {
        client.close_inode(identity)?;
    }
    Ok(())
}

pub struct ForkPrivateFd {
    held: Option<std::os::fd::OwnedFd>,
    target: i32,
}
impl ForkPrivateFd {
    pub fn source(&self) -> std::os::fd::BorrowedFd<'_> {
        use std::os::fd::AsFd;
        self.held.as_ref().unwrap().as_fd()
    }
    pub fn target(&self) -> i32 {
        self.target
    }
}
impl Drop for ForkPrivateFd {
    fn drop(&mut self) {
        use std::os::fd::AsRawFd;
        let close = |held: std::os::fd::OwnedFd| {
            let fd = held.as_raw_fd();
            unhide(fd);
            drop(held);
            super::fd_visibility::private_closed(fd);
        };
        let held = self.held.take().unwrap();
        if RETIRED.with(|owners| owners.borrow().is_some()) {
            close(held);
        } else {
            let _guard = lifecycle();
            close(held);
        }
    }
}
thread_local! {static RESTORED_PRIVATE:std::cell::RefCell<Vec<i32>>=const{std::cell::RefCell::new(Vec::new())};}
pub(crate) fn take_restored_private_targets() -> Vec<i32> {
    RESTORED_PRIVATE.with(|targets| std::mem::take(&mut *targets.borrow_mut()))
}
pub(crate) fn remember_restored_private(fds: &[i32]) {
    RESTORED_PRIVATE.with(|targets| {
        let mut targets = targets.borrow_mut();
        for fd in fds {
            if !targets.contains(fd) {
                targets.push(*fd);
            }
        }
    });
}
pub(crate) fn close_fork_private(fd: i32) -> Result<(), crate::errno::Errno> {
    fn close(fd: i32) -> Result<(), crate::errno::Errno> {
        if visible(fd) {
            return Err(crate::errno::EBADF);
        }
        unhide(fd);
        let result = unsafe { libc::close(fd) };
        if result < 0 {
            return Err(crate::errno::last());
        }
        super::fd_visibility::private_closed(fd);
        Ok(())
    }
    if RETIRED.with(|owners| owners.borrow().is_some()) {
        return close(fd);
    }
    let _guard = lifecycle();
    close(fd)
}
pub fn hold_fork_private(
    fd: std::os::fd::BorrowedFd<'_>,
) -> Result<ForkPrivateFd, crate::errno::Errno> {
    if RETIRED.with(|owners| owners.borrow().is_some()) {
        return hold_fork_private_locked(fd);
    }
    let _guard = lifecycle();
    hold_fork_private_locked(fd)
}
fn hold_fork_private_locked(
    fd: std::os::fd::BorrowedFd<'_>,
) -> Result<ForkPrivateFd, crate::errno::Errno> {
    use std::os::fd::{AsRawFd, FromRawFd};
    let target = fd.as_raw_fd();
    let held = unsafe { libc::fcntl(target, libc::F_DUPFD_CLOEXEC, 3) };
    if held < 0 {
        return Err(crate::errno::last());
    }
    // spawn.h accepts only sources below OPEN_MAX; do not relocate these aliases
    // through the general high-slot private registrar.
    if held >= 10240 {
        unsafe {
            libc::close(held);
        }
        return Err(crate::errno::from_darwin(libc::EMFILE));
    }
    if let Err(error) = super::fd_visibility::hide(held) {
        unsafe {
            libc::close(held);
        }
        return Err(error);
    }
    keep_hidden(held);
    Ok(ForkPrivateFd {
        held: Some(unsafe { std::os::fd::OwnedFd::from_raw_fd(held) }),
        target,
    })
}
/// The same slot list drives inheritance, typed state and publication.
/// A concurrent producer can make a new slot visible after this snapshot
/// but cannot replace a captured one under lifecycle admission.
pub(super) struct ForkFiles {
    pub slots: Vec<i32>,
    pub queues: Vec<i32>,
    pub flags: Vec<(i32, bool, i32)>,
    pub owners: Vec<ForkPrivateFd>,
}

pub(super) fn fork_guest_snapshot() -> Result<ForkFiles, crate::errno::Errno> {
    let slots = super::fd_visibility::visible();
    let mut flags = Vec::with_capacity(slots.len());
    let mut owners = Vec::new();
    let mut queues = Vec::new();
    for &fd in &slots {
        let value = unsafe { libc::fcntl(fd, libc::F_GETFD) };
        if value < 0 {
            return Err(crate::errno::last());
        }
        let kqueue = matches!(
            get(fd),
            Some(Kind::Epoll(_) | Kind::Inotify(_) | Kind::PidFd(_))
        );
        let status = if kqueue {
            queues.push(fd);
            // SAFETY: plain fcntl.
            let status = unsafe { libc::fcntl(fd, libc::F_GETFL) };
            if status < 0 {
                return Err(crate::errno::last());
            }
            status & (libc::O_NONBLOCK | libc::O_ASYNC)
        } else {
            0
        };
        flags.push((fd, value & libc::FD_CLOEXEC != 0, status));
        if !kqueue {
            owners.push(hold_fork_private(unsafe {
                std::os::fd::BorrowedFd::borrow_raw(fd)
            })?);
        }
    }
    Ok(ForkFiles {
        slots,
        queues,
        flags,
        owners,
    })
}

pub type RegularExport = super::regular_file::Export;
pub fn export_regular(fd: i32) -> Result<Option<RegularExport>, crate::errno::Errno> {
    let backing = pin_guest(fd)?;
    match backing.kind().cloned() {
        Some(Kind::Regular(description)) => {
            super::regular_file::export(backing, description).map(Some)
        }
        _ => Ok(None),
    }
}
pub fn install_regular(
    fd: i32,
    metadata: &aim_binder_host::wire::RegularMetadata,
    writer: Option<aim_binder_host::regular_file::WriterPort>,
) -> Result<(), crate::errno::Errno> {
    let description = super::regular_file::import(fd, metadata, writer)?;
    insert(fd, Kind::Regular(description));
    Ok(())
}
pub(super) fn install_pty(fd: i32) -> Result<(), crate::errno::Errno> {
    install_pty_from(fd, fd)
}
fn install_pty_from(fd: i32, carrier: i32) -> Result<(), crate::errno::Errno> {
    if carrier < 0 {
        return Err(crate::errno::EBADF);
    }
    use std::os::fd::{AsRawFd, BorrowedFd};
    let description = super::pty_owner::restore(unsafe { BorrowedFd::borrow_raw(carrier) })?;
    let guard = lifecycle();
    if is_hidden(fd) {
        return Err(crate::errno::EBADF);
    }
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    if flags < 0 {
        return Err(crate::errno::last());
    }
    let retained = get(fd);
    let fuse = super::fuse_client::get(fd);
    let posix = guest_close_owner(fd)?;
    let published = visible(fd);
    if published {
        withdraw_guest(fd)?;
    }
    let result = unsafe { libc::dup2(description.descriptor().as_raw_fd(), fd) };
    let failure = if result < 0 {
        Some(crate::errno::last())
    } else if unsafe { libc::fcntl(fd, libc::F_SETFD, flags) } < 0 {
        Some(crate::errno::last())
    } else {
        None
    };
    if result >= 0 {
        on_close(fd);
        if failure.is_none() {
            insert(fd, Kind::Pty(description.clone()));
        }
    } else if published {
        publish_existing(fd)?;
    }
    drop(guard);
    drop(retained);
    drop(fuse);
    if result >= 0 {
        finish_guest_close(posix)?;
    }
    match failure {
        Some(error) => Err(error),
        None => Ok(()),
    }
}

static LIFECYCLE: Mutex<()> = Mutex::new(());
thread_local! {static RETIRED:std::cell::RefCell<Option<Vec<Kind>>>=const{std::cell::RefCell::new(None)};}
// A memfd's last descriptor closed under the lifecycle lock: reclaimed
// once it is released (`memfd::reclaim_closed` takes the VM epoch, which
// comes before this lock).
thread_local! {static RECLAIM_MEMFDS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };}
pub(crate) struct Lifecycle {
    guard: Option<std::sync::MutexGuard<'static, ()>>,
}
impl Drop for Lifecycle {
    fn drop(&mut self) {
        let retired = RETIRED.with(|owners| owners.borrow_mut().take());
        drop(self.guard.take());
        drop(retired);
        if RECLAIM_MEMFDS.take() {
            memfd::reclaim_closed();
        }
    }
}
pub(crate) fn lifecycle() -> Lifecycle {
    let guard = LIFECYCLE.lock().unwrap_or_else(|error| error.into_inner());
    RETIRED.with(|owners| {
        assert!(owners.borrow().is_none());
        *owners.borrow_mut() = Some(Vec::new());
    });
    Lifecycle { guard: Some(guard) }
}
fn retire(kind: Option<Kind>) {
    if let Some(k) = kind.as_ref().and_then(memfd::kind_key)
        && memfd::closed(k)
    {
        if RETIRED.with(|owners| owners.borrow().is_some()) {
            RECLAIM_MEMFDS.set(true);
        } else {
            memfd::reclaim_closed();
        }
    }
    let mut kind = kind;
    RETIRED.with(|owners| {
        if let Some(retired) = owners.borrow_mut().as_mut() {
            if let Some(owner) = kind.take() {
                retired.push(owner);
            }
        }
    });
    drop(kind);
}
/// Whether this thread has a memfd reclaim waiting for its lifecycle lock.
pub(super) fn reclaim_pending() -> bool {
    RECLAIM_MEMFDS.get()
}
/// Keep the retired Binder open description through its close flush, without
/// nesting private allocation or performing IPC under the lifecycle lock.
pub(crate) struct CloseAdmission {
    guard: Option<Lifecycle>,
    pin: Option<Pinned>,
    _draining: Draining,
    last_socket: Option<aim_storage::socket_inode::Receipt>,
}
impl Drop for CloseAdmission {
    fn drop(&mut self) {
        drop(self.guard.take());
        drop(self.pin.take());
    }
}
fn reclaim_socket(receipt: aim_storage::socket_inode::Receipt) {
    if let Err(error) = net::socket_inode::reclaim(receipt) {
        eprintln!("socket inode retirement failed: errno {error}");
    }
}
impl CloseAdmission {
    pub(crate) fn finish(mut self, closed: bool) -> Result<(), crate::errno::Errno> {
        drop(self.guard.take());
        if closed {
            if let Some(receipt) = self.last_socket {
                reclaim_socket(receipt);
            }
            if let Some(Kind::Binder(file)) = self.pin.as_ref().and_then(|pin| pin.kind()) {
                file.flush()?;
            }
        }
        Ok(())
    }
}
pub(crate) fn close_admission(fd: i32) -> Result<CloseAdmission, crate::errno::Errno> {
    // Before the lifecycle lock, which a borrower's I/O may take.
    let draining = drain_borrows(fd);
    loop {
        let pin = if visible(fd) && matches!(get(fd), Some(Kind::Binder(_))) {
            Some(pin_guest(fd)?)
        } else {
            None
        };
        let guard = lifecycle();
        let current = if visible(fd) { get(fd) } else { None };
        let same = match (current.as_ref(), pin.as_ref().and_then(|pin| pin.kind())) {
            (Some(Kind::Binder(current)), Some(Kind::Binder(captured))) => {
                current.port == captured.port
            }
            (Some(Kind::Binder(_)), _) | (_, Some(Kind::Binder(_))) => false,
            _ => true,
        };
        if same {
            let last_socket = match current {
                Some(Kind::Sock(socket)) => net::socket_inode::final_receipt(fd, &socket),
                _ => None,
            };
            return Ok(CloseAdmission {
                last_socket,
                guard: Some(guard),
                pin,
                _draining: draining,
            });
        }
        drop(guard);
        drop(pin);
    }
}

struct StorageAllocation {
    _guard: Lifecycle,
}
impl aim_storage::private_fd::AllocationGuard for StorageAllocation {}
struct StorageRegistrar;
impl aim_storage::private_fd::Registrar for StorageRegistrar {
    fn enter(&self) -> Box<dyn aim_storage::private_fd::AllocationGuard> {
        Box::new(StorageAllocation {
            _guard: lifecycle(),
        })
    }
    fn adopt(&self, descriptor: std::os::fd::OwnedFd) -> std::io::Result<std::os::fd::OwnedFd> {
        use std::os::fd::{FromRawFd, IntoRawFd};
        let fd = hide(descriptor.into_raw_fd());
        if let Err(error) = super::fd_visibility::hide(fd) {
            unhide(fd);
            unsafe {
                libc::close(fd);
            }
            return Err(std::io::Error::from_raw_os_error(error));
        }
        Ok(unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) })
    }
    fn closing(&self, fd: i32) {
        unhide(fd);
    }
    fn closed(&self, fd: i32) {
        super::fd_visibility::private_closed(fd);
    }
}
pub(crate) fn install_storage_registrar() -> Result<(), String> {
    static INSTALLED: OnceLock<Result<(), String>> = OnceLock::new();
    INSTALLED
        .get_or_init(|| {
            aim_storage::private_fd::install(Arc::new(StorageRegistrar))
                .map_err(|_| "storage descriptor registrar already installed".to_owned())
        })
        .clone()
}
/// A stable host open description and retained Linux owner, captured together
/// under lifecycle admission. Blocking I/O never holds the lifecycle lock.
pub struct Pinned {
    source: i32,
    descriptor: Option<aim_storage::private_fd::PrivateFd>,
    kind: Option<Kind>,
    socket_allowed: bool,
    fuse: Option<Arc<super::fuse_client::Open>>,
    borrowed: Option<Borrow>,
    regular_access: Option<i32>,
}
impl Pinned {
    pub fn descriptor(&self) -> std::os::fd::BorrowedFd<'_> {
        use std::os::fd::AsFd;
        match &self.borrowed {
            Some(borrow) => unsafe { std::os::fd::BorrowedFd::borrow_raw(borrow.0) },
            None => self.descriptor.as_ref().unwrap().as_fd(),
        }
    }
    pub fn kind(&self) -> Option<&Kind> {
        self.kind.as_ref()
    }
    /// Transfer the private pin to a regular file mapping. The pager
    /// owns the description separately and needs only the hidden carrier.
    pub(super) fn into_mapping_file(
        mut self,
    ) -> std::io::Result<aim_storage::private_fd::PrivateFd> {
        use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
        debug_assert!(matches!(self.kind, Some(Kind::Regular(_))));
        if self.fuse.is_none()
            && let Some(data) = self.descriptor.take()
        {
            let previous = TABLE.write().remove(&data.as_raw_fd());
            retire(previous);
            return Ok(data);
        }
        // A borrowed guest slot cannot outlive the syscall.
        aim_storage::private_fd::PrivateFd::allocate(|| {
            let fd =
                unsafe { libc::fcntl(self.descriptor().as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0) };
            if fd < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(unsafe { OwnedFd::from_raw_fd(fd) })
        })
    }
    pub fn socket_allowed(&self) -> bool {
        self.socket_allowed
    }
    /// [`pin_guest_write`]'s borrow of an AF_UNIX datagram socket.
    pub(super) fn borrows_socket(&self) -> bool {
        self.socket_allowed && self.borrowed.is_some()
    }
    pub fn regular_access(&self) -> Option<i32> {
        self.regular_access
    }
}
impl Drop for Pinned {
    fn drop(&mut self) {
        use std::os::fd::AsRawFd;
        if self.descriptor.is_none() {
            return;
        }
        let fd = self.descriptor().as_raw_fd();
        if let Some(file) = &self.fuse {
            super::fuse_client::remove_private_alias(fd, file);
        }
        let (previous, last_socket) = {
            let mut table = TABLE.write();
            let previous = table.remove(&fd);
            let last = match &self.kind {
                Some(Kind::Sock(socket)) => {
                    let same = |kind: &Kind| matches!(kind, Kind::Sock(other) if Arc::ptr_eq(socket, other));
                    // The source normally survives the call. A concurrent close or
                    // replacement still requires checking every remaining alias.
                    !table.get(&self.source).is_some_and(same) && !table.values().any(same)
                }
                _ => false,
            };
            (previous, last)
        };
        retire(previous);
        drop(self.descriptor.take());
        // A pin can outlive the public alias and discard its actual receive queue.
        if last_socket {
            super::close_effects::note_socket_close();
        }
    }
}

/// Overlapping Binder calls may share the hidden socket. Only callers keep
/// it alive, so the last return still closes it before fork acknowledgement.
pub(super) fn pin_binder_ioctl(fd: i32) -> Result<Arc<Pinned>, crate::errno::Errno> {
    use std::sync::Weak;
    static LAST: Mutex<Option<(u32, u32, Weak<Pinned>)>> = Mutex::new(None);
    let pid = std::process::id();
    if let Some(_borrow) = try_borrow(fd) {
        require_guest_visible(fd)?;
        if let Some(Kind::Binder(file)) = get(fd)
            && let Ok(last) = LAST.try_lock()
            && let Some((owner, port, weak)) = last.as_ref()
            && *owner == pid
            && *port == file.port
            && let Some(pin) = weak.upgrade()
        {
            return Ok(pin);
        }
    }
    let pin = Arc::new(pin_guest(fd)?);
    if let Some(Kind::Binder(file)) = pin.kind()
        && let Ok(mut last) = LAST.try_lock()
    {
        *last = Some((pid, file.port, Arc::downgrade(&pin)));
    }
    Ok(pin)
}

pub fn pin_guest(fd: i32) -> Result<Pinned, crate::errno::Errno> {
    use std::os::fd::FromRawFd;
    install_storage_registrar().map_err(|_| crate::errno::EIO)?;
    let mut kind = None;
    let mut inherited_file = false;
    let mut socket_allowed = false;
    let mut fuse = None;
    let descriptor = aim_storage::private_fd::PrivateFd::allocate(|| {
        require_guest_visible(fd).map_err(std::io::Error::from_raw_os_error)?;
        // Binder sockets and verified regular files have known types. Keep the duplicate
        // through blocking IPC, but skip host type discovery under lifecycle.
        kind = get(fd);
        if !matches!(kind, Some(Kind::Binder(_) | Kind::Regular(_))) {
            // Only a descriptor the table does not know needs its host type.
            let is_socket = if kind.is_none() {
                let mut stat: libc::stat = unsafe { std::mem::zeroed() };
                if unsafe { libc::fstat(fd, &mut stat) } < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                let ty = stat.st_mode & libc::S_IFMT;
                let is_socket = ty == libc::S_IFSOCK;
                if is_socket {
                    super::net::adopt(fd);
                    kind = get(fd);
                } else if ty == libc::S_IFDIR {
                    super::dir::adopt_directory(fd).map_err(std::io::Error::from_raw_os_error)?;
                    kind = get(fd);
                }
                is_socket
            } else {
                matches!(kind, Some(Kind::Sock(_)))
            };
            fuse = super::fuse_client::get(fd);
            // The private duplicate shares this socket's FUSE marker.
            let marker = if is_socket && fuse.is_none() {
                super::fuse::marker(fd)
            } else {
                None
            };
            inherited_file = marker == Some(super::fuse::FILE_MARKER);
            socket_allowed = is_socket
                && matches!(kind, None | Some(Kind::Sock(_)))
                && marker != Some(super::fuse::DEVICE_MARKER)
                && fuse.is_none();
        }
        // Straight into the hidden range, so that hiding moves nothing.
        // The highest base a table can have needs no table size; a smaller
        // table refuses it.
        let mut held = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, OPEN_MAX * 3 / 4) };
        if held < 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::EINVAL) {
            held = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, hidden_base()) };
        }
        if held < 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(unsafe { std::os::fd::OwnedFd::from_raw_fd(held) })
    })
    .map_err(|error| crate::errno::from_darwin(error.raw_os_error().unwrap_or(libc::EIO)))?;
    {
        use std::os::fd::AsRawFd;
        if let Some(file) = &fuse {
            super::fuse_client::install_private_alias(descriptor.as_raw_fd(), file.clone())?;
        } else if inherited_file {
            if let Some(error) = super::fuse_client::inherited_error(descriptor.as_raw_fd()) {
                return Err(error);
            }
            fuse = super::fuse_client::get(descriptor.as_raw_fd());
            if fuse.is_some() {
                socket_allowed = false;
            }
        }
        if let Some(kind) = &kind {
            insert(descriptor.as_raw_fd(), kind.clone());
        }
    }
    Ok(Pinned {
        source: fd,
        descriptor: Some(descriptor),
        kind,
        socket_allowed,
        fuse,
        borrowed: None,
        regular_access: None,
    })
}

/// Per guest fd: the borrows in flight (low 16 bits) and the closers waiting
/// for them (high bits). As Linux's fdget keeps the file for one syscall, a
/// borrow keeps the fd number from being closed or replaced under it.
static BORROWS: LazyLock<Box<[std::sync::atomic::AtomicU32]>> = LazyLock::new(|| {
    (0..hidden_base())
        .map(|_| std::sync::atomic::AtomicU32::new(0))
        .collect()
});
// Only plain host regular descriptions qualify. Owners are checked on every
// pin, before this cache; installation and exec adoption also invalidate it.
// The borrow serializes descriptor replacement; type/access mode are immutable.
// Zero is unknown; otherwise the value is O_ACCMODE + 1.
static REGULAR_ACCESS: [AtomicU8; SLOW_FDS] = [const { AtomicU8::new(0) }; SLOW_FDS];
fn clear_regular_access(fd: i32) {
    if let Some(slot) = REGULAR_ACCESS.get(fd as usize) {
        slot.store(0, Ordering::Relaxed);
    }
    super::private_offset::forget(fd);
}
const CLOSER: u32 = 1 << 16;
thread_local! {static OWN_BORROWS:std::cell::RefCell<Vec<i32>>=const{std::cell::RefCell::new(Vec::new())};}
struct Borrow(i32);
impl Drop for Borrow {
    fn drop(&mut self) {
        OWN_BORROWS.with(|own| {
            let mut own = own.borrow_mut();
            if let Some(at) = own.iter().rposition(|fd| *fd == self.0) {
                own.swap_remove(at);
            }
        });
        BORROWS[self.0 as usize].fetch_sub(1, std::sync::atomic::Ordering::Release);
    }
}
/// A private mapping can borrow an already classified read-only file
/// while this thread alone owns the fd table. Otherwise keep a duplicate:
/// a concurrent close must not wait on VM or pager work.
pub(super) fn pin_private_mapping(fd: i32) -> Result<Pinned, crate::errno::Errno> {
    if REGULAR_ACCESS
        .get(fd as usize)
        .is_some_and(|a| a.load(Ordering::Relaxed) == libc::O_RDONLY as u8 + 1)
        && !super::shared_files::active()
        && super::thread::alone()
    {
        return pin_guest_io(fd);
    }
    pin_guest(fd)
}

#[inline(always)]
fn try_borrow(fd: i32) -> Option<Borrow> {
    use std::sync::atomic::Ordering;
    let slot = BORROWS.get(fd as usize)?;
    if slot.fetch_add(1, Ordering::Acquire) >= CLOSER {
        slot.fetch_sub(1, Ordering::Release);
        return None;
    }
    OWN_BORROWS.with(|own| own.borrow_mut().push(fd));
    Some(Borrow(fd))
}

/// Capture the open description under the slot borrow. The arena keeps
/// BPF objects alive even after a concurrent close or dup3.
pub(super) fn bpf_description(
    fd: i32,
) -> Result<Arc<super::bpf::Description>, crate::errno::Errno> {
    use std::os::fd::AsRawFd;
    if let Some(_borrow) = try_borrow(fd) {
        require_guest_visible(fd)?;
        if let Some(Kind::Bpf(open)) = get(fd) {
            return Ok(open);
        }
    }
    let pin = pin_guest(fd)?;
    super::bpf::Description::from_fd(pin.descriptor().as_raw_fd()).ok_or(crate::errno::EBADF)
}

/// The ashmem region `fd` is open on, its control pages mapped under the
/// slot borrow: a request on them needs the fd no more. None: not one, or
/// being closed.
pub(super) fn ashmem(fd: i32) -> Option<std::io::Result<Arc<super::ashmem::Open>>> {
    let _borrow = try_borrow(fd)?;
    require_guest_visible(fd).ok()?;
    let Some(Kind::Ashmem(open)) = get(fd) else {
        return None;
    };
    Some(open.region(fd).map(|_| open.clone()))
}

/// Pin `fd` for one write: an AF_UNIX datagram socket's fd is borrowed too.
/// Darwin's send on one never waits, for a full receiver fails it with
/// ENOBUFS; the wait for room takes a [`pin_guest`] pin.
pub fn pin_guest_write(fd: i32) -> Result<Pinned, crate::errno::Errno> {
    if let Some(borrow) = try_borrow(fd) {
        require_guest_visible(fd)?;
        let kind = get(fd);
        if matches!(&kind, Some(Kind::Sock(socket)) if socket.unix_datagram()) {
            return Ok(Pinned {
                source: fd,
                descriptor: None,
                kind,
                socket_allowed: true,
                fuse: None,
                borrowed: Some(borrow),
                regular_access: None,
            });
        }
    }
    pin_guest_io(fd)
}

/// Pin `fd` for one non-blocking I/O call (read, write, seek, stat). A regular
/// file's fd is borrowed in place, without the duplicate and close a pin costs;
/// a closer waits for the borrow (regular file I/O always finishes). Other fds,
/// which can block indefinitely, get a duplicate.
pub fn pin_guest_io(fd: i32) -> Result<Pinned, crate::errno::Errno> {
    use std::sync::atomic::Ordering;
    let Some(borrow) = try_borrow(fd) else {
        return pin_guest(fd);
    };
    require_guest_visible(fd)?;
    let kind = get(fd);
    let cached = REGULAR_ACCESS[fd as usize].load(Ordering::Relaxed);
    // A regular file description, or a plain fd found regular since it was
    // published, is no FUSE marker socket: only others are asked (a
    // getsockopt).
    let regular = matches!(kind, Some(Kind::Regular(_))) || cached != 0 && kind.is_none();
    if !matches!(kind, None | Some(Kind::Regular(_)))
        || super::fuse_client::get(fd).is_some()
        || !regular && super::fuse_device::is_typed(fd)
    {
        clear_regular_access(fd);
        drop(borrow);
        return pin_guest(fd);
    }
    // Regular descriptions are checked at open, import and exec restore.
    // The borrow prevents replacement until this operation returns.
    let access = if kind.is_some() {
        clear_regular_access(fd);
        None
    } else if cached != 0 {
        Some(cached as i32 - 1)
    } else {
        let mut stat: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstat(fd, &mut stat) } < 0 {
            return Err(crate::errno::last());
        }
        if stat.st_mode & libc::S_IFMT != libc::S_IFREG {
            drop(borrow);
            return pin_guest(fd);
        }
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        if flags < 0 {
            return Err(crate::errno::last());
        }
        let access = flags & libc::O_ACCMODE;
        // Serialize cache publication with Linux owner installation.
        let table = TABLE.read();
        if table.contains_key(&fd) {
            drop(table);
            drop(borrow);
            return pin_guest(fd);
        }
        REGULAR_ACCESS[fd as usize].store(access as u8 + 1, Ordering::Relaxed);
        Some(access)
    };
    Ok(Pinned {
        source: fd,
        descriptor: None,
        kind,
        socket_allowed: false,
        fuse: None,
        borrowed: Some(borrow),
        regular_access: access,
    })
}
/// Held by a closer of `fd` until the fd is gone: new borrows take the
/// duplicating path, and other threads' borrows have ended.
struct Draining(Option<usize>);
impl Drop for Draining {
    fn drop(&mut self) {
        if let Some(at) = self.0 {
            BORROWS[at].fetch_sub(CLOSER, std::sync::atomic::Ordering::Release);
        }
    }
}
fn drain_borrows(fd: i32) -> Draining {
    use std::sync::atomic::Ordering;
    let Some(at) = usize::try_from(fd).ok().filter(|at| *at < BORROWS.len()) else {
        return Draining(None);
    };
    BORROWS[at].fetch_add(CLOSER, Ordering::Acquire);
    let own =
        OWN_BORROWS.with(|own| own.borrow().iter().filter(|other| **other == fd).count() as u32);
    while BORROWS[at].load(Ordering::Acquire) % CLOSER > own {
        std::thread::yield_now();
    }
    Draining(Some(at))
}

static TABLE: LazyLock<RwLock<HashMap<i32, Kind>>> = LazyLock::new(Default::default);

#[cfg(test)]
pub(crate) fn isolated_kernel_test(name: &str) -> bool {
    const MARKER: &str = "isolated-kernel-instance";
    if std::env::args().any(|arg| arg == MARKER) {
        return false;
    }
    struct Child(std::process::Child);
    impl Drop for Child {
        fn drop(&mut self) {
            if self.0.try_wait().ok().flatten().is_none() {
                let _ = self.0.kill();
            }
            let _ = self.0.wait();
        }
    }
    let mut child = Child(
        std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", name, "--nocapture", "--skip", MARKER])
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    let status = loop {
        if let Some(status) = child.0.try_wait().unwrap() {
            break status;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "kernel fixture timed out: {name}"
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
    };
    use std::io::Read;
    let mut output = String::new();
    child
        .0
        .stdout
        .take()
        .unwrap()
        .read_to_string(&mut output)
        .unwrap();
    assert!(status.success(), "{name}: {status}\n{output}");
    assert!(
        output.contains("1 passed"),
        "kernel fixture did not execute: {output}"
    );
    true
}

fn set_slow(fd: i32, on: bool) {
    super::attrs::forget_write_mode(fd);
    if let Some(b) = SLOW.get(fd as usize) {
        b.store(on as u8, Ordering::Relaxed);
    }
}

/// Check before a host operation that can create or truncate a file or
/// consume a queued connection. Publication checks the actual slot again.
pub(super) fn check_capacity() -> Result<(), crate::errno::Errno> {
    let Ok(limit) = i32::try_from(super::cred::fd_limit()) else {
        return Ok(());
    };
    // Start at the high end, normally empty even with many low fds in use.
    for fd in (0..limit).rev() {
        // SAFETY: F_GETFD only queries the slot.
        if unsafe { libc::fcntl(fd, libc::F_GETFD) } < 0 {
            return match crate::errno::last() {
                crate::errno::EBADF => Ok(()),
                error => Err(error),
            };
        }
    }
    Err(crate::errno::from_darwin(libc::EMFILE))
}

/// A producer publishes only after the complete open description is installed.
pub fn publish_guest(fd: i32) -> Result<(), crate::errno::Errno> {
    publish_slot(fd, false, true)
}
pub fn publish_typed_guest(fd: i32) -> Result<(), crate::errno::Errno> {
    publish_slot(fd, true, true)
}
/// Lowering RLIMIT_NOFILE does not revoke existing descriptors. Restore
/// and dup3 (which checks the limit before replacing a slot) use this.
pub(super) fn publish_existing(fd: i32) -> Result<(), crate::errno::Errno> {
    publish_slot(fd, false, false)
}
fn publish_slot(fd: i32, typed: bool, allocate: bool) -> Result<(), crate::errno::Errno> {
    clear_regular_access(fd);
    if is_hidden(fd) || unsafe { libc::fcntl(fd, libc::F_GETFD) } < 0 {
        return Err(crate::errno::EBADF);
    }
    if allocate && fd as u64 >= super::cred::fd_limit() && !visible(fd) {
        return Err(crate::errno::from_darwin(libc::EMFILE));
    }
    let typed = typed
        || get(fd).is_some()
        || super::fuse_device::is_device(fd)
        || super::fuse_client::get(fd).is_some()
        || super::fd_visibility::role(fd) == super::fd_visibility::Role::Typed;
    super::fd_visibility::publish(fd, typed)?;
    set_slow(fd, typed);
    Ok(())
}
pub fn visible(fd: i32) -> bool {
    super::fd_visibility::require(fd).is_ok()
}
pub fn require_guest_visible(fd: i32) -> Result<(), crate::errno::Errno> {
    super::fd_visibility::require(fd)
}
pub fn withdraw_guest(fd: i32) -> Result<(), crate::errno::Errno> {
    clear_regular_access(fd);
    set_slow(fd, true);
    super::fd_visibility::withdraw(fd).map(|_| ())
}

pub fn insert(fd: i32, kind: Kind) {
    let native = if let Kind::Memory(o) = &kind {
        Some(o.clone())
    } else {
        None
    };
    let install = || {
        let mut table = TABLE.write();
        clear_regular_access(fd);
        table.insert(fd, kind)
    };
    let previous = match native {
        Some(o) => memfd::install(&o, install),
        None => install(),
    };
    set_slow(fd, true);
    retire(previous);
}

pub fn get(fd: i32) -> Option<Kind> {
    if SLOW
        .get(fd as usize)
        .is_some_and(|b| b.load(Ordering::Relaxed) == 0)
    {
        return None;
    }
    TABLE.read().get(&fd).cloned()
}

/// The guest closed `fd` (or is about to replace it with dup2).
pub fn on_close(fd: i32) {
    epoll::on_close(fd);
    clear_regular_access(fd);
    super::fuse_client::close(fd);
    super::fasync::on_close(fd);
    if super::fuse_device::is_device(fd) {
        set_slow(fd, false);
    }
    if get(fd).is_none() {
        return;
    }
    set_slow(fd, true);
    let previous = TABLE.write().remove(&fd);
    if let Some(Kind::Event(e)) = &previous {
        e.release_alias(fd);
    }
    retire(previous);
}

/// `new` now refers to the same open file as `old`.
pub fn on_dup(old: i32, new: i32) {
    on_close(new);
    super::fuse_client::dup(old, new);
    super::fasync::on_dup(old, new);
    if super::fuse_device::is_device(old) {
        super::fuse_device::adopt(new);
    }
    if let Some(k) = get(old) {
        insert(new, k);
    }
}

/// Recognize an fd that arrived from elsewhere (exec, `SCM_RIGHTS`,
/// binder): a socket or a memfd gets its Linux state.
pub fn adopt(fd: i32) {
    // Linked, unmarked regular files on the immutable image cannot be
    // runtime scratch carriers (proc memory, controls), marked files
    // (memfd, ashmem, BPF), sockets, pipes or character devices.
    if let Ok(st) = super::attrs::host_stat(super::attrs::Host::Fd(fd))
        && st.st_mode & libc::S_IFMT == libc::S_IFREG
        && st.st_nlink != 0
        && st.st_flags == 0
        && crate::vfs::on_read_only_root(st.st_dev)
    {
        super::kmsg::adopt(fd);
        return;
    }
    if super::fuse_device::adopt(fd) {
        return;
    }
    if super::fuse_client::adopt(fd) == Ok(true) {
        return;
    }
    match super::binder::file_class(fd) {
        Ok(aim_binder_host::proxy_file::CLASS) => insert(fd, Kind::ProxyFile),
        Ok(aim_binder_host::path_file::CLASS) => {
            if let Err(error) = install_path(fd) {
                on_close(fd);
                unsafe {
                    libc::close(fd);
                }
                eprintln!("path descriptor adoption failed: errno={error}");
            }
        }
        _ => adopt_untyped(fd),
    }
}

pub(super) fn adopt_received(fd: i32) -> Result<(), i32> {
    if super::fuse_device::adopt(fd) {
        return Ok(());
    }
    if super::fuse_client::adopt(fd)? {
        return Ok(());
    }
    match super::binder::file_class(fd)? {
        0 => adopt_untyped(fd),
        aim_binder_host::proxy_file::CLASS => insert(fd, Kind::ProxyFile),
        aim_binder_host::path_file::CLASS => install_path(fd)?,
        aim_binder_host::pty_file::CLASS => install_pty(fd)?,
        _ => return Err(71),
    }
    Ok(())
}

pub(super) fn refresh_capabilities() -> Result<(), i32> {
    refresh_visible_capability_snapshot(super::fd_visibility::visible(), super::binder::file_class)
}
fn refresh_visible_capability_snapshot(
    fds: Vec<i32>,
    mut classify: impl FnMut(i32) -> Result<u32, i32>,
) -> Result<(), i32> {
    use std::os::fd::AsRawFd;
    for fd in fds {
        // Proxy files are socket endpoints. Avoid duplicating regular
        // files just to rule them out. A socket still needs a stable pin
        // and endpoint comparison before publishing its capability.
        {
            let _guard = lifecycle();
            if !visible(fd) {
                continue;
            }
            let mut stat: libc::stat = unsafe { std::mem::zeroed() };
            if unsafe { libc::fstat(fd, &mut stat) } == 0
                && stat.st_mode & libc::S_IFMT == libc::S_IFREG
            {
                continue;
            }
        }
        let mut held = match pin_guest(fd) {
            Ok(held) => held,
            Err(crate::errno::EBADF) => continue,
            Err(error) => return Err(error),
        };
        let raw = held.descriptor().as_raw_fd();
        let kind = match classify(raw)? {
            aim_binder_host::proxy_file::CLASS => Kind::ProxyFile,
            0 if super::binder::connected() && matches!(held.kind(), Some(Kind::Sock(_))) => {
                match memfd::native::resolve(raw) {
                    Ok(o) => Kind::Memory(o),
                    Err(crate::errno::EBADF) => continue,
                    Err(e) => return Err(e),
                }
            }
            _ => continue,
        };
        held.kind = Some(kind.clone());
        held.socket_allowed = false;
        let _guard = lifecycle();
        if !visible(fd) {
            continue;
        }
        if !aim_binder_host::proxy_file::same_endpoint(fd, held.descriptor().as_raw_fd())
            .map_err(|error| crate::errno::from_darwin(error.raw_os_error().unwrap_or(libc::EIO)))?
        {
            continue;
        }
        insert(fd, kind);
        publish_guest(fd)?;
    }
    Ok(())
}
#[cfg(test)]
fn refresh_capability_snapshot(
    fds: Vec<i32>,
    mut classify: impl FnMut(i32) -> Result<u32, i32>,
) -> Result<(), i32> {
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    let pin = |fd| -> Result<Option<OwnedFd>, i32> {
        let held = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 0) };
        if held >= 0 {
            return Ok(Some(unsafe { OwnedFd::from_raw_fd(held) }));
        }
        let error = std::io::Error::last_os_error()
            .raw_os_error()
            .unwrap_or(libc::EIO);
        if error == libc::EBADF {
            Ok(None)
        } else {
            Err(error)
        }
    };
    for fd in fds {
        let Some(held) = pin(fd)? else {
            continue;
        };
        if classify(held.as_raw_fd())? != aim_binder_host::proxy_file::CLASS {
            continue;
        }
        // Serialize publication with managed FD-table replacement, then pin the
        // current slot again: classification of its earlier occupant grants no
        // capability to a reused numeric descriptor.
        let mut table = TABLE.write();
        let Some(current) = pin(fd)? else {
            continue;
        };
        if !aim_binder_host::proxy_file::same_endpoint(current.as_raw_fd(), held.as_raw_fd())
            .map_err(|error| error.raw_os_error().unwrap_or(libc::EIO))?
        {
            continue;
        }
        let old = table.insert(fd, Kind::ProxyFile);
        set_slow(fd, true);
        drop(table);
        drop(old);
    }
    Ok(())
}

pub(super) fn adopt_untyped(fd: i32) {
    if super::fuse_device::adopt(fd) {
        return;
    }
    if super::fuse_client::adopt(fd) == Ok(true) {
        return;
    }
    super::proc_mem::adopt(fd);
    if super::proc_mem::is_mem(fd) {
        return;
    }
    match super::wait::adopt(fd) {
        Ok(false) => {}
        Ok(true) => return,
        Err(error) => {
            crate::diag!("received pidfd {fd}: errno {error}");
            return;
        }
    }
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(fd, &mut st) } == 0
        && st.st_mode & libc::S_IFMT == libc::S_IFSOCK
        && let Ok(o) = memfd::native::resolve(fd)
    {
        insert(fd, Kind::Memory(o));
        return;
    }
    net::adopt(fd);

    super::ashmem::adopt(fd);
    super::bpf::adopt(fd);
    random::adopt(fd);
    super::kmsg::adopt(fd);
    super::control::adopt(fd);
}

/// Give the fds inherited across exec their Linux state.
fn adopt_inherited() {
    for fd in super::fd_visibility::visible() {
        adopt(fd);
    }
}

/// execve in place: the kept fds this process holds as plain fds (a fork
/// child's evdev fds, say) get their Linux state, as in a new process.
pub fn adopt_plain() {
    for (fd, slot) in REGULAR_ACCESS.iter().enumerate() {
        slot.store(0, Ordering::Relaxed);
        super::attrs::forget_write_mode(fd as i32);
    }
    // Host services may hold unpublished slots outside the hidden range.
    // Only the guest table participates in exec, including CLOEXEC cleanup.
    for fd in super::fd_visibility::visible() {
        if get(fd).is_none() {
            adopt(fd);
        }
    }
}

/// The open fds of this process.
pub fn open_fds() -> Vec<i32> {
    // SAFETY: sizing call, then a buffer of that size.
    unsafe {
        let pid = libc::getpid();
        let n = libc::proc_pidinfo(pid, libc::PROC_PIDLISTFDS, 0, std::ptr::null_mut(), 0);
        if n <= 0 {
            return Vec::new();
        }
        let sz = std::mem::size_of::<libc::proc_fdinfo>();
        let mut v: Vec<libc::proc_fdinfo> = Vec::with_capacity(n as usize / sz + 16);
        let n = libc::proc_pidinfo(
            pid,
            libc::PROC_PIDLISTFDS,
            0,
            v.as_mut_ptr().cast(),
            (v.capacity() * sz) as i32,
        );
        if n <= 0 {
            return Vec::new();
        }
        v.set_len(n as usize / sz);
        v.iter().map(|f| f.proc_fd).collect()
    }
}

/// Link text for `/proc/self/fd/N` of an fd with no path.
pub fn anon_name(fd: i32) -> Option<String> {
    Some(
        match get(fd)? {
            Kind::Memory(o) => return Some(format!("/memfd:{} (deleted)", o.name())),
            Kind::Regular(_) | Kind::Pty(_) => return None,
            Kind::Event(_) => "anon_inode:[eventfd]",
            Kind::Timer(_) => "anon_inode:[timerfd]",
            Kind::Signal(_) => "anon_inode:[signalfd]",
            Kind::Epoll(_) => "anon_inode:[eventpoll]",
            Kind::Inotify(_) => "anon_inode:inotify",
            Kind::PidFd(_) => "anon_inode:[pidfd]",
            Kind::SyncFile => "anon_inode:sync_file",
            Kind::Bpf(_) => super::bpf::anon_name(fd)?,
            Kind::Evdev(e) => return Some(e.path()),
            Kind::Sock(_)
            | Kind::Dir(_)
            | Kind::Path(_)
            | Kind::Snapshot(_)
            | Kind::TracePipe(_)
            | Kind::ProcMem(_)
            | Kind::Control(_)
            | Kind::Random
            | Kind::Ashmem(_)
            | Kind::ProxyFile
            | Kind::Kmsg(_)
            | Kind::Cgroup(_)
            | Kind::Binder(_) => {
                return None;
            }
        }
        .to_string(),
    )
}

/// Reserve even the private kqueue aliases of paused readers. Darwin
/// discards them too, and dropping a pin must not close a reused slot.
pub fn kqueue_fds() -> Vec<i32> {
    fds_where(|k| matches!(k, Kind::Epoll(_) | Kind::Inotify(_) | Kind::PidFd(_)))
        .into_iter()
        .map(|(fd, _)| fd)
        .collect()
}

/// In a fork child, once the table is restored and before guest code
/// runs: kqueues are not inherited and the child has no threads, so epoll
/// and inotify fds are rebuilt on their numbers (held by placeholders until
/// now) and the timerfd thread restarted.
pub fn after_fork_child() -> Result<(), crate::errno::Errno> {
    super::display::init();
    super::host_descriptors::init();
    super::memfd::after_fork_child()?;
    epoll::after_fork_child()?;
    inotify::after_fork_child()?;
    super::fasync::after_fork_child()?;
    event::after_fork_child()
}

/// Install a borrowed kqueue on its reserved child slot, preserving errors
/// before the caller releases a temporary source descriptor. It is
/// close-on-exec until the fork child gives each fd number its own
/// descriptor and status flags, which the parent recorded per fd
/// ([`fork_guest_snapshot`]).
pub(super) fn restore_kqueue(fd: i32, source: i32) -> Result<(), crate::errno::Errno> {
    // SAFETY: descriptor operations do not dereference guest memory.
    unsafe {
        if source != fd && libc::dup2(source, fd) < 0 {
            return Err(crate::errno::last());
        }
        if libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) < 0 {
            return Err(crate::errno::last());
        }
    }
    Ok(())
}

pub(crate) fn regular_exec_text() -> Result<String, crate::errno::Errno> {
    let mut records = Vec::new();
    for (fd, kind) in TABLE.read().iter() {
        if !visible(*fd) {
            continue;
        }
        let flags = unsafe { libc::fcntl(*fd, libc::F_GETFD) };
        if flags < 0 {
            return Err(crate::errno::last());
        }
        use std::os::fd::AsRawFd;
        match kind {
            Kind::Regular(description) => records.push(format!(
                "{}\t{}\t{}",
                fd,
                description.flags,
                description
                    .writer
                    .as_ref()
                    .map(|writer| writer.descriptor().as_raw_fd())
                    .unwrap_or(-1)
            )),
            Kind::Path(description) => {
                let mut bytes = description.flags.to_le_bytes().to_vec();
                if let Some(reference) = &description.reference {
                    bytes.extend_from_slice(&reference.encode());
                }
                let hex = bytes
                    .iter()
                    .map(|byte| format!("{byte:02x}"))
                    .collect::<String>();
                records.push(format!("path\t{fd}\t{hex}"));
            }
            Kind::Pty(description) => records.push(format!(
                "pty\t{}\t{}",
                fd,
                description.carrier()?.as_raw_fd()
            )),
            Kind::Signal(description) => records.push(format!(
                "signal\t{fd}\t{}",
                super::signalfd::shared(description).as_raw_fd()
            )),
            _ => {}
        }
    }
    Ok(records.join("\n"))
}
pub(crate) struct ExecWriterFlags(Vec<(Kind, i32, i32)>);
impl Drop for ExecWriterFlags {
    fn drop(&mut self) {
        for (_, fd, flags) in &self.0 {
            unsafe {
                libc::fcntl(*fd, libc::F_SETFD, *flags);
            }
        }
    }
}
pub(crate) fn prepare_regular_exec() -> Result<ExecWriterFlags, crate::errno::Errno> {
    use std::os::fd::AsRawFd;
    let mut changed = ExecWriterFlags(Vec::new());
    let mut writers = std::collections::HashSet::new();
    for (guest, kind) in
        fds_where(|kind| matches!(kind, Kind::Regular(_) | Kind::Pty(_) | Kind::Signal(_)))
    {
        if !visible(guest) {
            continue;
        }
        let guest_flags = unsafe { libc::fcntl(guest, libc::F_GETFD) };
        if guest_flags < 0 {
            return Err(crate::errno::last());
        }
        let descriptor = match &kind {
            Kind::Regular(description) => description
                .writer
                .as_ref()
                .map(|writer| writer.descriptor()),
            Kind::Pty(description) => Some(description.carrier()?),
            Kind::Signal(description) => Some(super::signalfd::shared(description)),
            _ => None,
        };
        if let Some(descriptor) = descriptor {
            let fd = descriptor.as_raw_fd();
            if !writers.insert(fd) {
                continue;
            }
            let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
            if flags < 0 {
                return Err(crate::errno::last());
            }
            if unsafe { libc::fcntl(fd, libc::F_SETFD, flags & !libc::FD_CLOEXEC) } < 0 {
                return Err(crate::errno::last());
            }
            // Retain the original descriptor, not a dup: FD_CLOEXEC is local.
            changed.0.push((kind, fd, flags));
        }
    }
    Ok(changed)
}
pub(crate) fn restore_regular_exec(text: &str) -> Result<(), crate::errno::Errno> {
    let mut inherited = Vec::new();
    let mut signals = std::collections::HashMap::new();
    for line in text.lines() {
        let fields = line.split('\t').collect::<Vec<_>>();
        if fields.len() != 3 {
            return Err(crate::errno::EINVAL);
        }
        if fields[0] == "path" {
            let fd = fields[1].parse::<i32>().map_err(|_| crate::errno::EINVAL)?;
            let hex = fields[2];
            if !hex.is_ascii() || hex.len() < 16 || hex.len() % 2 != 0 {
                return Err(crate::errno::EINVAL);
            }
            let bytes = (0..hex.len())
                .step_by(2)
                .map(|at| {
                    u8::from_str_radix(&hex[at..at + 2], 16).map_err(|_| crate::errno::EINVAL)
                })
                .collect::<Result<Vec<_>, _>>()?;
            let flags = u64::from_le_bytes(bytes[..8].try_into().unwrap());
            if flags & super::fs::O_PATH == 0
                || flags & !(super::fs::O_PATH | 0o40000 | 0o100000) != 0
            {
                return Err(crate::errno::EINVAL);
            }
            let reference = (bytes.len() > 8)
                .then(|| aim_binder_host::path_file::PathReference::decode(&bytes[8..]))
                .transpose()
                .map_err(|error| {
                    crate::errno::from_darwin(error.raw_os_error().unwrap_or(libc::EIO))
                })?;
            require_guest_visible(fd)?;
            if let Some(reference) = &reference {
                reference.stat(fd).map_err(|error| {
                    crate::errno::from_darwin(error.raw_os_error().unwrap_or(libc::EIO))
                })?;
            }
            insert(
                fd,
                Kind::Path(Arc::new(PathDescription {
                    flags,
                    reference,
                    proof: Mutex::new(None),
                })),
            );
            continue;
        }
        if fields[0] == "signal" {
            let fd = fields[1].parse::<i32>().map_err(|_| crate::errno::EINVAL)?;
            let shared = fields[2].parse::<i32>().map_err(|_| crate::errno::EINVAL)?;
            require_guest_visible(fd)?;
            let description = match signals.entry(shared) {
                std::collections::hash_map::Entry::Occupied(entry) => Arc::clone(entry.get()),
                std::collections::hash_map::Entry::Vacant(entry) => {
                    Arc::clone(entry.insert(super::signalfd::load(shared)?))
                }
            };
            if !inherited.contains(&shared) {
                inherited.push(shared);
            }
            super::signalfd::install(fd, &description)?;
            insert(fd, Kind::Signal(description));
            publish_guest(fd)?;
            continue;
        }
        if fields[0] == "pty" {
            let fd = fields[1].parse::<i32>().map_err(|_| crate::errno::EINVAL)?;
            let carrier = fields[2].parse::<i32>().map_err(|_| crate::errno::EINVAL)?;
            require_guest_visible(fd)?;
            install_pty_from(fd, carrier)?;
            publish_guest(fd)?;
            if !inherited.contains(&carrier) {
                inherited.push(carrier);
            }
            continue;
        }
        let fd = fields[0].parse::<i32>().map_err(|_| crate::errno::EINVAL)?;
        let flags = fields[1].parse::<u64>().map_err(|_| crate::errno::EINVAL)?;
        let writer = fields[2].parse::<i32>().map_err(|_| crate::errno::EINVAL)?;
        require_guest_visible(fd)?;
        let description = super::regular_file::restore(fd, flags, (writer >= 0).then_some(writer))?;
        insert(fd, Kind::Regular(description));
        publish_guest(fd)?;
        if writer >= 0 && !inherited.contains(&writer) {
            inherited.push(writer);
        }
    }
    for fd in inherited {
        let _guard = lifecycle();
        unhide(fd);
        if unsafe { libc::close(fd) } < 0 {
            return Err(crate::errno::last());
        }
        super::fd_visibility::private_closed(fd);
    }
    Ok(())
}

pub fn parse_socket_receipts(
    text: &str,
) -> Result<Vec<(i32, aim_storage::socket_inode::Receipt)>, crate::errno::Errno> {
    let mut receipts = Vec::new();
    if text.is_empty() {
        return Ok(receipts);
    }
    for record in text.split(',') {
        let (fd, hex) = record.split_once(':').ok_or(crate::errno::EINVAL)?;
        let fds = parse_guest_fds(fd)?;
        if fds.len() != 1
            || receipts.iter().any(|(old, _)| *old == fds[0])
            || hex.len() != 80
            || !hex.is_ascii()
        {
            return Err(crate::errno::EINVAL);
        }
        let mut bytes = [0; 40];
        for (index, byte) in bytes.iter_mut().enumerate() {
            *byte = u8::from_str_radix(&hex[index * 2..index * 2 + 2], 16)
                .map_err(|_| crate::errno::EINVAL)?;
        }
        let receipt = aim_storage::socket_inode::Receipt::from_bytes(&bytes).map_err(|error| {
            crate::errno::from_darwin(error.raw_os_error().unwrap_or(libc::EINVAL))
        })?;
        receipts.push((fds[0], receipt));
    }
    Ok(receipts)
}
pub(crate) fn socket_exec_text() -> String {
    fds_where(|kind| matches!(kind, Kind::Sock(_)))
        .into_iter()
        .filter_map(|(fd, kind)| {
            let Kind::Sock(socket) = kind else {
                return None;
            };
            let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
            if !visible(fd) || flags < 0 {
                return None;
            }
            let receipt = (*socket.inode_allocation.lock().unwrap())?;
            Some(format!(
                "{fd}:{}",
                receipt
                    .to_bytes()
                    .iter()
                    .map(|byte| format!("{byte:02x}"))
                    .collect::<String>()
            ))
        })
        .collect::<Vec<_>>()
        .join(",")
}
pub fn parse_guest_fds(text: &str) -> Result<Vec<i32>, crate::errno::Errno> {
    let mut fds = Vec::new();
    if text.is_empty() {
        return Ok(fds);
    }
    for part in text.split(',') {
        if part.is_empty() || !part.bytes().all(|byte| byte.is_ascii_digit()) {
            return Err(crate::errno::EBADF);
        }
        let fd = part.parse::<i32>().map_err(|_| crate::errno::EBADF)?;
        if fds.contains(&fd) {
            return Err(crate::errno::EBADF);
        }
        fds.push(fd);
    }
    Ok(fds)
}
/// Take the fds a process was exec'd with as the guest's, as linux-run does
/// at start.
pub fn inherit(fds: &[i32]) -> Result<(), crate::errno::Errno> {
    bootstrap(fds.to_vec(), &[]).map_err(|error| error.errno)
}
#[derive(Debug)]
pub(crate) struct InheritedFdError {
    fd: i32,
    stage: &'static str,
    errno: crate::errno::Errno,
    flags: i32,
    mode: libc::mode_t,
    path: Option<std::path::PathBuf>,
}
impl std::fmt::Display for InheritedFdError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "fd={} stage={} errno={} flags={} mode={:#o} path={:?}",
            self.fd, self.stage, self.errno, self.flags, self.mode, self.path
        )
    }
}
pub(crate) fn bootstrap(
    inherited: Vec<i32>,
    receipts: &[(i32, aim_storage::socket_inode::Receipt)],
) -> Result<(), InheritedFdError> {
    let context = |fd, stage, errno| {
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
        let mut stat: libc::stat = unsafe { std::mem::zeroed() };
        unsafe { libc::fstat(fd, &mut stat) };
        InheritedFdError {
            fd,
            stage,
            errno,
            flags,
            mode: stat.st_mode,
            path: crate::xrt::fd_path(fd),
        }
    };
    if let Some((fd, _)) = receipts.iter().find(|(fd, _)| !inherited.contains(fd)) {
        return Err(context(*fd, "receipt inventory", crate::errno::EINVAL));
    }
    for fd in inherited {
        if unsafe { libc::fcntl(fd, libc::F_GETFD) } < 0 {
            return Err(context(fd, "validate", crate::errno::last()));
        }
        adopt(fd);
        super::dir::adopt(fd).map_err(|error| context(fd, "directory adoption", error))?;
        if let Some((_, receipt)) = receipts.iter().find(|(target, _)| *target == fd) {
            super::net::install_socket_receipt(fd, *receipt)
                .map_err(|error| context(fd, "socket receipt", error))?;
        }
        let _guard = lifecycle();
        publish_existing(fd).map_err(|error| context(fd, "publish", error))?;
    }
    Ok(())
}

/// Set up the table for this process: recognize inherited fds.
pub fn init() {
    super::display::init();
    super::host_descriptors::init();
    sync_file::init();
    adopt_inherited();
    hold_table_top();
}

/// Keep a descriptor at the top of the hidden range for the process's
/// life. A descriptor that is the process's highest costs Darwin about
/// 5 µs to open and close again, against 0.25 µs below another one:
/// Darwin trims its descriptor table to the highest descriptor and grows
/// it back on the next. A pin (`pin_guest`) is such a descriptor in every
/// ioctl, fcntl and blocking read or write, and is the highest one unless
/// something is held above it.
fn hold_table_top() {
    // SAFETY: plain getdtablesize.
    let top = unsafe { libc::getdtablesize() }.min(OPEN_MAX) - 1;
    if top < hidden_base() {
        return;
    }
    // SAFETY: a new descriptor of our own, moved to the top.
    let held = unsafe {
        let fd = libc::kqueue();
        if fd < 0 {
            crate::diag!(
                "descriptor table top: kqueue errno {}",
                crate::errno::last()
            );
            return;
        }
        let held = libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, top);
        libc::close(fd);
        held
    };
    // Taken already: the table stays at full size either way.
    if held >= 0 {
        keep_hidden(held);
    }
}

/// Every fd in the table whose kind matches `f`.
pub fn fds_where(f: impl Fn(&Kind) -> bool) -> Vec<(i32, Kind)> {
    TABLE
        .read()
        .iter()
        .filter(|(_, k)| f(k))
        .map(|(fd, k)| (*fd, k.clone()))
        .collect()
}

/// Whether the open file behind `fd` is in non-blocking mode.
pub fn nonblocking(fd: i32) -> bool {
    // SAFETY: plain fcntl.
    unsafe { libc::fcntl(fd, libc::F_GETFL) & libc::O_NONBLOCK != 0 }
}

/// F_SETFL `flags` (host bits) on `fd`. Darwin stores them and then
/// passes O_NONBLOCK to the file's FIONBIO, which a kqueue (an epoll,
/// inotify or pidfd) does not have; Linux sets these files' flags with
/// no such ioctl, so its ENOTTY is not the guest's.
pub fn set_status_flags(fd: i32, flags: i32) -> Result<(), crate::errno::Errno> {
    // SAFETY: plain fcntl.
    if unsafe { libc::fcntl(fd, libc::F_SETFL, flags) } == 0 {
        return Ok(());
    }
    let error = crate::errno::last();
    let kqueue = matches!(
        get(fd),
        Some(Kind::Epoll(_) | Kind::Inotify(_) | Kind::PidFd(_))
    );
    if error == crate::errno::ENOTTY && kqueue {
        Ok(())
    } else {
        Err(error)
    }
}

/// Initialize guest flags, including clearing a backing kqueue's defaults.
pub fn set_flags(fd: i32, nonblock: bool, cloexec: bool) {
    // SAFETY: plain fcntl on our fd.
    unsafe {
        if nonblock {
            let fl = libc::fcntl(fd, libc::F_GETFL);
            libc::fcntl(fd, libc::F_SETFL, fl | libc::O_NONBLOCK);
        }
        libc::fcntl(
            fd,
            libc::F_SETFD,
            if cloexec { libc::FD_CLOEXEC } else { 0 },
        );
    }
}

/// Block until `fd` has one of `events` (host poll bits). Returns 0, or a
/// negative Linux errno (EINTR when a signal arrived).
pub fn wait_for(fd: i32, events: i16) -> i64 {
    let mut p = libc::pollfd {
        fd,
        events,
        revents: 0,
    };
    // SAFETY: one pollfd on our stack.
    if unsafe { libc::poll(&mut p, 1, -1) } < 0 {
        return -(crate::errno::last() as i64);
    }
    0
}

static HIDDEN: Mutex<Vec<i32>> = Mutex::new(Vec::new());

/// Move a descriptor the layer keeps for itself (an eventfd's peer end)
/// high up, out of the guest's way, and leave it out of `/proc/self/fd`.
pub fn hide(fd: i32) -> i32 {
    // Pins already above every possible base need no second getdtablesize.
    if fd >= OPEN_MAX * 3 / 4 {
        keep_hidden(fd);
        return fd;
    }
    let base = hidden_base();
    // SAFETY: duplicating our own fd, then closing the original.
    let high = if fd >= base {
        -1
    } else {
        unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, base) }
    };
    let fd = if high >= 0 {
        unsafe { libc::close(fd) };
        high
    } else {
        fd
    };
    keep_hidden(fd);
    fd
}

/// <sys/syslimits.h>.
const OPEN_MAX: i32 = 10240;

/// Where the layer's own fds go: high up, but below `OPEN_MAX` (10240),
/// the highest fd `posix_spawn` can pass to a fork child
/// (`posix_spawn_file_actions_addinherit_np` refuses the rest with EBADF),
/// and within the descriptor table: F_DUPFD fails above it, as it does at
/// 3/4 of a soft RLIMIT_NOFILE beyond kern.maxfilesperproc.
pub fn hidden_base() -> i32 {
    // SAFETY: plain getdtablesize.
    let table = unsafe { libc::getdtablesize() };
    (table.min(OPEN_MAX) * 3 / 4).max(64)
}

/// Leave `fd` (the layer's, kept across exec) out of the guest's view.
pub fn keep_hidden(fd: i32) {
    HIDDEN.lock().unwrap().push(fd);
    set_slow(fd, true);
}

/// Return `fd` to the guest's view. Call it before closing `fd`: once
/// closed, the number can be hidden again by another thread, whose entry
/// this would remove.
pub fn unhide(fd: i32) {
    HIDDEN.lock().unwrap().retain(|&h| h != fd);
    if !TABLE.read().contains_key(&fd) {
        set_slow(fd, false);
    }
}

pub fn is_hidden(fd: i32) -> bool {
    HIDDEN.lock().unwrap().contains(&fd)
}

#[cfg(test)]
pub(super) fn fork_save(w: &mut super::fork_state::Writer) {
    fork_save_slots(w, &super::fd_visibility::visible())
}

/// Fork: every fd's kind, with fds that share an object (dup'ed ones)
/// sharing it again in the child, and the layer's hidden fds. The fds
/// themselves are inherited. Knobs retain their typed owners.
/// Evdev and binder fds stay plain fds because
/// an input device is opened again, and a binder file is the parent's
/// process of the driver.
pub(super) fn fork_save_slots(w: &mut super::fork_state::Writer, slots: &[i32]) {
    save_kinds(w, slots);
    // Private targets are installed from the explicit fork receipt before the
    // runtime starts. Parent-only guards and transient pins are not inherited.
    w.seq(std::iter::empty::<i32>(), |w, fd| w.i32(fd));
    w.seq(slots.iter(), |w, &fd| w.i32(fd));
    super::fasync::fork_save_slots(w, slots);
}

pub(super) fn save_kinds(w: &mut super::fork_state::Writer, slots: &[i32]) {
    let table = TABLE.read();
    let mut objects: Vec<*const ()> = Vec::new();
    let mut entries: Vec<(i32, &Kind, usize, bool)> = Vec::new();
    for fd in slots {
        let Some(k) = table.get(fd) else { continue };
        let p = match k {
            Kind::Regular(a) => Arc::as_ptr(a) as *const (),
            Kind::Pty(a) => Arc::as_ptr(a) as *const (),
            Kind::Event(a) => Arc::as_ptr(a) as *const (),
            Kind::Timer(a) => Arc::as_ptr(a) as *const (),
            Kind::Signal(a) => Arc::as_ptr(a) as *const (),
            Kind::Sock(a) => Arc::as_ptr(a) as *const (),
            Kind::Epoll(a) => Arc::as_ptr(a) as *const (),
            Kind::Inotify(a) => Arc::as_ptr(a) as *const (),
            Kind::Dir(a) => Arc::as_ptr(a) as *const (),
            Kind::Kmsg(a) => Arc::as_ptr(a) as *const (),
            Kind::Cgroup(a) => Arc::as_ptr(a) as *const (),
            Kind::PidFd(a) => Arc::as_ptr(a) as *const (),
            Kind::Snapshot(a) => Arc::as_ptr(a) as *const (),
            Kind::Control(a) => Arc::as_ptr(a) as *const (),
            Kind::TracePipe(a) => Arc::as_ptr(a) as *const (),
            Kind::Memory(o) => Arc::as_ptr(o).cast(),
            Kind::Bpf(o) => Arc::as_ptr(o).cast(),
            Kind::Ashmem(o) => Arc::as_ptr(o).cast(),
            Kind::SyncFile | Kind::Random | Kind::ProxyFile | Kind::ProcMem(_) | Kind::Path(_) => {
                std::ptr::null()
            }
            Kind::Evdev(_) | Kind::Binder(_) => continue,
        };
        let (i, new) = match objects.iter().position(|&o| !p.is_null() && o == p) {
            Some(i) => (i, false),
            None => {
                objects.push(p);
                (objects.len() - 1, true)
            }
        };
        entries.push((*fd, k, i, new));
    }
    // Objects first seen at a lower index come first in the child too.
    entries.sort_by_key(|e| (e.2, !e.3));
    w.seq(entries.into_iter(), |w, (fd, k, i, new)| {
        w.i32(fd);
        w.u64(i as u64);
        w.bool(new);
        if !new {
            return;
        }
        match k {
            Kind::Regular(description) => {
                w.u32(11);
                w.u64(description.flags);
                w.opt(description.writer.as_ref(), |w, writer| {
                    use std::os::fd::AsRawFd;
                    let target = writer.descriptor().as_raw_fd();
                    w.retain_private(target);
                    w.i32(target);
                });
            }
            Kind::Pty(description) => {
                use std::os::fd::AsRawFd;
                w.u32(12);
                match description.carrier() {
                    Ok(carrier) => {
                        let fd = carrier.as_raw_fd();
                        w.retain_private(fd);
                        w.i32(fd);
                    }
                    Err(error) => {
                        w.error(error);
                        w.i32(-1);
                    }
                }
            }
            Kind::Event(e) => {
                w.u32(0);
                event::save_event(e, w);
            }
            Kind::Timer(t) => {
                w.u32(1);
                event::save_timer(t, w);
            }
            Kind::Signal(description) => {
                use std::os::fd::AsRawFd;
                w.u32(18);
                let shared = super::signalfd::shared(description).as_raw_fd();
                w.retain_private(shared);
                w.i32(shared);
            }
            Kind::Sock(s) => {
                w.u32(2);
                net::save_sock(s, w);
            }
            Kind::Epoll(e) => {
                w.u32(3);
                epoll::save(e, w);
            }
            Kind::Inotify(i) => {
                w.u32(4);
                inotify::save(i, w);
            }
            Kind::Dir(d) => {
                w.u32(5);
                super::dir::save(&d.lock().unwrap(), w);
            }
            Kind::Memory(_) => w.u32(28),
            Kind::SyncFile => w.u32(7),
            Kind::Random => w.u32(8),
            Kind::Ashmem(open) => {
                w.u32(13);
                w.u64(open.id);
            }
            Kind::Bpf(_) => w.u32(22),
            Kind::ProxyFile => w.u32(9),
            Kind::ProcMem(_) => w.u32(16),
            Kind::Path(path) => {
                w.u32(10);
                w.u64(path.flags);
                w.opt(path.reference.as_ref(), |w, reference| {
                    w.bytes(&reference.encode())
                });
            }
            Kind::TracePipe(open) => {
                w.u32(20);
                open.save(w);
            }
            Kind::Kmsg(open) => {
                w.u32(14);
                w.bool(matches!(**open, super::kmsg::Open::Proc));
            }
            Kind::Control(owner) => {
                w.u32(17);
                w.path(owner);
            }
            Kind::Cgroup(open) => {
                w.u32(15);
                super::cgroup::save_open(w, open);
            }
            Kind::PidFd(pidfd) => {
                w.u32(21);
                pidfd.save(w);
            }
            Kind::Snapshot(open) => {
                w.u32(23);
                w.str(&open.name);
            }
            Kind::Evdev(_) | Kind::Binder(_) => unreachable!(),
        }
    });
}

pub(super) fn restore_kinds(r: &mut super::fork_state::Reader) {
    let mut objects: Vec<Kind> = Vec::new();
    let mut inherited_writers = Vec::new();
    let entries = r.seq(|r| {
        let fd = r.i32();
        let i = r.u64() as usize;
        if !r.bool() {
            return (fd, objects.get(i).cloned());
        }
        let k = match r.u32() {
            0 => match event::load_event(r) {
                Some(e) => Kind::Event(e),
                None => return (fd, None),
            },
            1 => Kind::Timer(event::load_timer(r)),
            2 => Kind::Sock(net::load_sock(r)),
            3 => Kind::Epoll(epoll::load(r)),
            4 => Kind::Inotify(inotify::load(r)),
            5 => Kind::Dir(Arc::new(Mutex::new(super::dir::load(r)))),
            7 => Kind::SyncFile,
            8 => Kind::Random,
            13 => Kind::Ashmem(super::ashmem::Open::new(r.u64())),
            22 => match super::bpf::Description::from_fd(fd) {
                Some(open) => Kind::Bpf(open),
                None => {
                    r.fail_descriptor("bpf", fd, crate::errno::EBADF);
                    return (fd, None);
                }
            },
            9 => Kind::ProxyFile,
            18 => {
                let shared = r.i32();
                if !inherited_writers.contains(&shared) {
                    inherited_writers.push(shared);
                }
                match super::signalfd::load(shared) {
                    Ok(description) => Kind::Signal(description),
                    Err(error) => {
                        r.fail_descriptor("signalfd", fd, error);
                        return (fd, None);
                    }
                }
            }
            16 => match super::proc_mem::Open::load(fd) {
                Ok(open) => Kind::ProcMem(open),
                Err(error) => {
                    r.fail_descriptor("proc-mem", fd, error);
                    return (fd, None);
                }
            },
            20 => match super::tracefs::Open::load(r) {
                Ok(open) => Kind::TracePipe(open),
                Err(error) => {
                    r.fail_descriptor("trace-pipe", fd, error);
                    return (fd, None);
                }
            },
            23 => Kind::Snapshot(super::control::Snapshot::named(&r.str())),
            21 => Kind::PidFd(super::wait::PidFd::load(r)),
            14 => Kind::Kmsg(Arc::new(super::kmsg::Open::restore(r.bool()))),
            // A group removed since keeps its open files as plain ones.
            15 => match super::cgroup::restore_open(r) {
                Some(open) => Kind::Cgroup(open),
                None => return (fd, None),
            },
            17 => Kind::Control(Arc::new(r.path())),
            10 => {
                let flags = r.u64();
                let reference =
                    r.opt(|r| aim_binder_host::path_file::PathReference::decode(&r.bytes()));
                let reference = match reference.transpose() {
                    Ok(reference) => reference,
                    Err(error) => {
                        eprintln!("path reference fork restore: {error}");
                        r.invalidate();
                        return (fd, None);
                    }
                };
                Kind::Path(Arc::new(PathDescription {
                    flags,
                    reference,
                    proof: Mutex::new(None),
                }))
            }
            11 => {
                let flags = r.u64();
                let writer = r.opt(|r| r.i32());
                if let Some(fd) = writer {
                    if !inherited_writers.contains(&fd) {
                        inherited_writers.push(fd);
                    }
                }
                match super::regular_file::restore(fd, flags, writer) {
                    Ok(description) => Kind::Regular(description),
                    Err(error) => {
                        r.fail_descriptor("regular", fd, error);
                        return (fd, None);
                    }
                }
            }
            12 => {
                let carrier = r.i32();
                if !inherited_writers.contains(&carrier) {
                    inherited_writers.push(carrier);
                }
                match super::pty_owner::restore(unsafe {
                    std::os::fd::BorrowedFd::borrow_raw(carrier)
                }) {
                    Ok(description) => Kind::Pty(description),
                    Err(error) => {
                        r.fail_descriptor("pty", fd, error);
                        return (fd, None);
                    }
                }
            }
            28 => match memfd::native::resolve(fd) {
                Ok(o) => Kind::Memory(o),
                Err(e) => {
                    r.fail_descriptor("memfd", fd, e);
                    return (fd, None);
                }
            },
            _ => {
                r.fail_descriptor("unknown", fd, crate::errno::EINVAL);
                return (fd, None);
            }
        };
        objects.push(k.clone());
        (fd, Some(k))
    });
    for (fd, k) in entries {
        if let Some(k) = k {
            if let Kind::Signal(description) = &k
                && let Err(error) = super::signalfd::install(fd, description)
            {
                r.fail_descriptor("signalfd", fd, error);
                continue;
            }
            insert(fd, k);
        }
    }
    RESTORED_PRIVATE.with(|targets| targets.borrow_mut().extend(inherited_writers));
}

pub(super) fn fork_restore(r: &mut super::fork_state::Reader) {
    restore_kinds(r);
    keep_inherited_hidden(r.seq(|r| r.i32()));
    let visible = r.seq(|r| r.i32());
    for fd in visible {
        if let Err(error) = publish_existing(fd) {
            r.fail_descriptor("publish", fd, error);
        }
    }
    super::fasync::fork_restore(r);
    for fd in super::fd_visibility::visible() {
        if super::fuse_device::adopt(fd) {
            continue;
        }
        if !is_hidden(fd) && super::fuse::marker(fd) == Some(super::fuse::FILE_MARKER) {
            if let Err(error) = super::fuse_client::adopt(fd) {
                set_slow(fd, true);
                eprintln!("inherited FUSE descriptor adoption failed: {error}");
            }
        }
    }
}

/// Fork child: hide the parent's hidden fds that came along, beside this
/// process's own. One that did not (a kqueue, such as the timer kqueue)
/// is a free number the guest may get.
fn keep_inherited_hidden(parent: Vec<i32>) {
    let mut hidden = HIDDEN.lock().unwrap();
    for fd in parent {
        // SAFETY: plain fcntl on a possibly closed fd.
        if !hidden.contains(&fd) && unsafe { libc::fcntl(fd, libc::F_GETFD) } >= 0 {
            hidden.push(fd);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_read_into_a_partly_read_only_buffer_moves_the_offset_by_what_it_copied() {
        if isolated_kernel_test(
            "sys::fdtab::tests::a_read_into_a_partly_read_only_buffer_moves_the_offset_by_what_it_copied",
        ) {
            return;
        }
        use std::os::fd::IntoRawFd;
        let (_guard, root) = crate::vfs::test_view();
        let path = root.join("partial-read");
        let bytes: Vec<u8> = (0..65536u32).map(|i| i as u8).collect();
        std::fs::write(&path, &bytes).unwrap();
        let fd = std::fs::File::open(path).unwrap().into_raw_fd();
        publish_guest(fd).unwrap();
        let page = super::super::mem::PAGE as usize;
        // SAFETY: a private mapping this test owns: its second page read-only.
        let buffer = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                2 * page,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANON,
                -1,
                0,
            )
        };
        assert_ne!(buffer, libc::MAP_FAILED);
        let second = unsafe { buffer.byte_add(page) };
        assert_eq!(unsafe { libc::mprotect(second, page, libc::PROT_READ) }, 0);
        // Darwin advances the offset by the pages a faulting copy filled and
        // reports EFAULT; Linux returns their bytes.
        let across = buffer as u64;
        let read = |at: u64, length: u64| super::super::fs::read([fd as u64, at, length, 0, 0, 0]);
        let offset =
            |to: u64, whence: u64| super::super::fs::lseek([fd as u64, to, whence, 0, 0, 0]);
        assert_eq!(read(across, page as u64 + 4096), page as i64);
        assert_eq!(offset(0, 1), page as i64);
        assert_eq!(offset(0, 0), 0);
        // Within one page a fault copies nothing; a positioned read moves
        // no offset.
        assert_eq!(read(second as u64, 4), -(crate::errno::EFAULT as i64));
        let pread = super::super::fs::pread64([fd as u64, across, page as u64 + 4096, 0, 0, 0]);
        assert_eq!(pread, page as i64);
        assert_eq!(offset(0, 1), 0);
        assert_eq!(read(buffer as u64, 8), 8);
        assert_eq!(
            unsafe { std::slice::from_raw_parts(buffer as *const u8, 8) },
            &bytes[..8]
        );
        assert_eq!(read(buffer as u64, 8), 8);
        assert_eq!(
            unsafe { std::slice::from_raw_parts(buffer as *const u8, 8) },
            &bytes[8..16]
        );
        assert_eq!(unsafe { libc::munmap(buffer, 2 * page) }, 0);
        assert_eq!(super::super::fs::close([fd as u64, 0, 0, 0, 0, 0]), 0);
    }

    #[test]
    fn exec_adopts_only_published_descriptors() {
        if isolated_kernel_test("sys::fdtab::tests::exec_adopts_only_published_descriptors") {
            return;
        }
        use std::os::fd::{AsRawFd, IntoRawFd};
        let (_guard, _) = crate::vfs::test_view();
        let host = std::fs::OpenOptions::new()
            .write(true)
            .open("/dev/urandom")
            .unwrap();
        let guest = host.try_clone().unwrap().into_raw_fd();
        publish_guest(guest).unwrap();
        assert!(!visible(host.as_raw_fd()));
        adopt_plain();
        assert!(matches!(get(guest), Some(Kind::Random)));
        assert!(get(host.as_raw_fd()).is_none());
        assert_eq!(super::super::fs::close([guest as u64, 0, 0, 0, 0, 0]), 0);
    }

    #[test]
    fn regular_cache_is_invalidated_by_exec_and_owner_installation() {
        if isolated_kernel_test(
            "sys::fdtab::tests::regular_cache_is_invalidated_by_exec_and_owner_installation",
        ) {
            return;
        }
        use std::os::fd::IntoRawFd;
        let (_guard, root) = crate::vfs::test_view();
        let path = root.join("cache-owner");
        std::fs::write(&path, b"data").unwrap();
        let fd = std::fs::File::open(path).unwrap().into_raw_fd();
        publish_guest(fd).unwrap();
        assert!(pin_guest_io(fd).unwrap().regular_access().is_some());
        assert_ne!(REGULAR_ACCESS[fd as usize].load(Ordering::Relaxed), 0);
        adopt_plain();
        assert_eq!(REGULAR_ACCESS[fd as usize].load(Ordering::Relaxed), 0);
        assert!(pin_guest_io(fd).unwrap().regular_access().is_some());
        insert(
            fd,
            Kind::Path(PathDescription::new(super::super::fs::O_PATH)),
        );
        assert_eq!(REGULAR_ACCESS[fd as usize].load(Ordering::Relaxed), 0);
        assert!(pin_guest_io(fd).unwrap().regular_access().is_none());
        let mut byte = 0u8;
        assert_eq!(
            super::super::fs::read([fd as u64, (&mut byte as *mut u8) as u64, 1, 0, 0, 0]),
            -(crate::errno::EBADF as i64)
        );
        assert_eq!(
            super::super::fs::lseek([fd as u64, 0, 0, 0, 0, 0]),
            -(crate::errno::EBADF as i64)
        );
        assert_eq!(super::super::fs::close([fd as u64, 0, 0, 0, 0, 0]), 0);
    }

    unsafe extern "C" {
        fn posix_spawn_file_actions_addinherit_np(
            actions: *mut libc::posix_spawn_file_actions_t,
            fd: libc::c_int,
        ) -> libc::c_int;
    }

    /// A hidden fd goes high even when the soft RLIMIT_NOFILE is above
    /// what the descriptor table can hold, and stays where `posix_spawn`
    /// can pass it to a fork child.
    #[test]
    fn a_hidden_fd_goes_high_and_stays_inheritable() {
        // SAFETY: raising this test process's soft limit to its hard one.
        unsafe {
            let mut lim: libc::rlimit = std::mem::zeroed();
            libc::getrlimit(libc::RLIMIT_NOFILE, &mut lim);
            lim.rlim_cur = lim.rlim_max;
            libc::setrlimit(libc::RLIMIT_NOFILE, &lim);
        }
        // SAFETY: a new kqueue of our own.
        let kq = unsafe { libc::kqueue() };
        let fd = hide(kq);
        assert!(fd >= hidden_base() && fd < 10240, "{fd}");
        // A pin arrives already duplicated high. Rehiding preserves its slot.
        unhide(fd);
        assert_eq!(hide(fd), fd);
        assert!(is_hidden(fd));
        // SAFETY: a file action list of our own, destroyed here.
        let r = unsafe {
            let mut actions: libc::posix_spawn_file_actions_t = std::ptr::null_mut();
            libc::posix_spawn_file_actions_init(&mut actions);
            let r = posix_spawn_file_actions_addinherit_np(&mut actions, fd);
            libc::posix_spawn_file_actions_destroy(&mut actions);
            r
        };
        assert_eq!(r, 0, "fd {fd} cannot be passed to a fork child");
        unhide(fd);
        // SAFETY: our fd.
        unsafe { libc::close(fd) };
    }

    /// A fork child hides the parent's hidden fds it inherited, not the
    /// numbers of those it did not, and keeps its own.
    #[test]
    fn a_fork_child_hides_only_inherited_fds() {
        // SAFETY: a new pipe of our own.
        let (own, inherited) = unsafe {
            let mut p = [0; 2];
            libc::pipe(p.as_mut_ptr());
            (p[0], p[1])
        };
        // Not open here, as a parent's kqueue is not in the child: a number
        // above any descriptor table, which no other test's fd can take.
        let gone = i32::MAX;
        keep_hidden(own);
        keep_inherited_hidden(vec![inherited, gone]);
        assert!(is_hidden(own) && is_hidden(inherited) && !is_hidden(gone));
        for fd in [own, inherited] {
            unhide(fd);
            // SAFETY: our fds.
            unsafe { libc::close(fd) };
        }
    }
    #[test]
    fn socket_pin_checks_the_owner_after_source_reuse() {
        use std::os::fd::AsRawFd;
        use std::os::unix::net::UnixStream;
        if isolated_kernel_test("sys::fdtab::tests::socket_pin_checks_the_owner_after_source_reuse")
        {
            return;
        }
        let (source, replacement) = UnixStream::pair().unwrap();
        let fd = source.as_raw_fd();
        publish_guest(fd).unwrap();
        let first = pin_guest(fd).unwrap();
        assert!(matches!(first.kind(), Some(Kind::Sock(_))));
        let second = pin_guest(fd).unwrap();
        on_close(fd);
        assert_eq!(unsafe { libc::dup2(replacement.as_raw_fd(), fd) }, fd);
        super::super::net::adopt(fd);
        assert!(matches!(get(fd), Some(Kind::Sock(_))));
        let checkpoint = super::super::close_effects::release_checkpoint;
        let before = checkpoint();
        drop(first);
        assert_eq!(checkpoint(), before);
        drop(second);
        assert_eq!(checkpoint(), before + 1);
        on_close(fd);
        withdraw_guest(fd).unwrap();
    }

    #[test]
    fn capability_refresh_skips_regular_files_but_checks_sockets() {
        if isolated_kernel_test(
            "sys::fdtab::tests::capability_refresh_skips_regular_files_but_checks_sockets",
        ) {
            return;
        }
        use std::os::fd::IntoRawFd;
        let (_guard, root) = crate::vfs::test_view();
        let file = std::fs::File::create(root.join("ordinary"))
            .unwrap()
            .into_raw_fd();
        let socket = std::os::unix::net::UnixDatagram::unbound()
            .unwrap()
            .into_raw_fd();
        publish_guest(file).unwrap();
        publish_guest(socket).unwrap();
        let mut checked = 0;
        refresh_visible_capability_snapshot(vec![file, socket], |held| {
            assert!(aim_binder_host::proxy_file::same_endpoint(held, socket).unwrap());
            checked += 1;
            Ok(0)
        })
        .unwrap();
        assert_eq!(checked, 1);
        close_owned_guest(socket, true).unwrap();
        close_owned_guest(file, true).unwrap();
    }

    #[test]
    fn capability_refresh_pins_snapshot_and_rejects_fd_number_replacement() {
        use std::os::fd::{AsRawFd, IntoRawFd};
        let path =
            std::env::temp_dir().join(format!("aim-capability-refresh-{}", std::process::id()));
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&path)
            .unwrap();
        let (owner, capability, worker) = aim_binder_host::proxy_file::open(file).unwrap();
        let slot = capability.into_raw_fd();
        let replacement = std::fs::File::open("/dev/null").unwrap();
        let (start, ready) = std::sync::mpsc::channel();
        let (done, finished) = std::sync::mpsc::channel();
        let replacing = std::thread::spawn(move || {
            ready.recv().unwrap();
            on_close(slot);
            // dup2 closes/replaces atomically: another parallel test cannot take
            // a temporarily vacant slot belonging to this test.
            assert_eq!(unsafe { libc::dup2(replacement.as_raw_fd(), slot) }, slot);
            done.send(()).unwrap();
        });
        refresh_capability_snapshot(vec![slot], |held| {
            let class = aim_binder_host::proxy_file::registered_class_result(held)
                .map_err(|e| e.raw_os_error().unwrap())
                .unwrap();
            assert_eq!(class, aim_binder_host::proxy_file::CLASS);
            start.send(()).unwrap();
            finished.recv().unwrap();
            Ok(class)
        })
        .unwrap();
        replacing.join().unwrap();
        assert!(get(slot).is_none());
        on_close(slot);
        assert_eq!(unsafe { libc::close(slot) }, 0);
        // Use an impossible descriptor as well: normal enumeration loss is
        // skipped before registry RPC, not converted into a false registry result.
        refresh_capability_snapshot(vec![i32::MAX], |_| {
            panic!("closed snapshot entry classified")
        })
        .unwrap();
        let held = std::fs::File::open("/dev/null").unwrap();
        assert_eq!(
            refresh_capability_snapshot(vec![held.as_raw_fd()], |_| Err(libc::EBADF)),
            Err(libc::EBADF)
        );
        assert_eq!(
            refresh_capability_snapshot(vec![held.as_raw_fd()], |_| Err(libc::EPROTO)),
            Err(libc::EPROTO)
        );
        owner.revoke();
        drop(worker);
        std::fs::remove_file(path).unwrap();
    }
}

#[cfg(test)]
mod publication_tests {
    use super::*;
    use std::{
        fs::File,
        io::Write,
        os::{
            fd::{AsFd, AsRawFd},
            unix::process::CommandExt,
        },
        process::{Command, Stdio},
    };
    struct Child(std::process::Child);
    impl Drop for Child {
        fn drop(&mut self) {
            if self.0.try_wait().ok().flatten().is_none() {
                let _ = self.0.kill();
            }
            let _ = self.0.wait();
        }
    }
    #[test]
    fn exec_writer_carriers_follow_guest_cloexec_and_restore_failure_flags() {
        if isolated_kernel_test(
            "sys::fdtab::publication_tests::exec_writer_carriers_follow_guest_cloexec_and_restore_failure_flags",
        ) {
            return;
        }
        let (_view, root) = crate::vfs::test_view();
        install_storage_registrar().unwrap();
        let name = std::ffi::CString::new("/data/exec-writer-flags").unwrap();
        std::fs::write(root.join("data/exec-writer-flags"), b"writer").unwrap();
        let fd = super::super::fs::openat([
            crate::vfs::LINUX_AT_FDCWD as u64,
            name.as_ptr() as u64,
            2,
            0,
            0,
            0,
        ]) as i32;
        assert!(fd >= 0);
        let Some(Kind::Regular(owner)) = get(fd) else {
            panic!("regular owner missing")
        };
        let writer = owner.writer.as_ref().unwrap().descriptor().as_raw_fd();
        let original = unsafe { libc::fcntl(writer, libc::F_GETFD) };
        assert_ne!(original & libc::FD_CLOEXEC, 0);
        assert_eq!(
            super::super::fs::fcntl([fd as u64, 2, libc::FD_CLOEXEC as u64, 0, 0, 0]),
            0
        );
        assert!(
            regular_exec_text()
                .unwrap()
                .lines()
                .any(|line| line.starts_with(&format!("{fd}\t"))),
            "CLOEXEC regular owner missing from relaunch metadata"
        );
        let guard = prepare_regular_exec().unwrap();
        assert_eq!(
            unsafe { libc::fcntl(writer, libc::F_GETFD) } & libc::FD_CLOEXEC,
            0
        );
        drop(guard);
        assert_eq!(super::super::fs::fcntl([fd as u64, 2, 0, 0, 0, 0]), 0);
        let duplicate = super::super::fs::dup([fd as u64, 0, 0, 0, 0, 0]);
        assert!(duplicate >= 0);
        let guard = prepare_regular_exec().unwrap();
        assert_eq!(
            unsafe { libc::fcntl(writer, libc::F_GETFD) } & libc::FD_CLOEXEC,
            0
        );
        drop(guard);
        assert_eq!(unsafe { libc::fcntl(writer, libc::F_GETFD) }, original);
        let socket = super::super::net::socket([1, 1 | 0o2000000, 0, 0, 0, 0]);
        assert!(socket >= 0);
        let socket = socket as i32;
        assert!(
            socket_exec_text()
                .split(',')
                .any(|record| record.starts_with(&format!("{socket}:"))),
            "CLOEXEC socket receipt missing from relaunch metadata"
        );
        assert_eq!(super::super::fs::close([socket as u64, 0, 0, 0, 0, 0]), 0);
        assert_eq!(
            super::super::fs::close([duplicate as u64, 0, 0, 0, 0, 0]),
            0
        );
        assert_eq!(super::super::fs::close([fd as u64, 0, 0, 0, 0, 0]), 0);
    }
    #[test]
    #[ignore = "real child exercised by explicit_launcher_inventory_excludes_private_slots_and_pins_reused_fd"]
    fn inherited_child() {
        let mut line = String::new();
        std::io::stdin().read_line(&mut line).unwrap();
        let extra = line.trim().parse::<i32>().unwrap();
        let private = File::open("/dev/null").unwrap();
        let private_fd = private.as_raw_fd();
        install_storage_registrar().unwrap();
        bootstrap(vec![0, 1, 2, extra], &[]).unwrap();
        assert!(visible(extra));
        assert!(!visible(private_fd));
        let mut bytes = [0; 32];
        assert_eq!(
            super::super::fs::read([private_fd as u64, bytes.as_mut_ptr() as u64, 1, 0, 0, 0]),
            -9
        );
        let duplicate = super::super::fs::dup([extra as u64, 0, 0, 0, 0, 0]);
        assert!(duplicate >= 0 && visible(duplicate as i32));
        let pin = pin_guest(extra).unwrap();
        assert!(!pin.socket_allowed());
        assert!(is_hidden(pin.descriptor().as_raw_fd()));
        assert!(!visible(pin.descriptor().as_raw_fd()));
        assert_eq!(super::super::fs::close([extra as u64, 0, 0, 0, 0, 0]), 0);
        assert!(!visible(extra));
        let replacement = File::open("/dev/zero").unwrap();
        assert_eq!(unsafe { libc::dup2(replacement.as_raw_fd(), extra) }, extra);
        assert_eq!(
            super::super::fs::read([extra as u64, bytes.as_mut_ptr() as u64, 1, 0, 0, 0]),
            -9
        );
        let n = unsafe {
            libc::read(
                pin.descriptor().as_raw_fd(),
                bytes.as_mut_ptr().cast(),
                bytes.len(),
            )
        };
        assert_eq!(&bytes[..n as usize], b"actual inherited bytes");
        assert_eq!(
            super::super::fs::close([duplicate as u64, 0, 0, 0, 0, 0]),
            0
        );
        if replacement.as_raw_fd() != extra {
            unsafe {
                libc::close(extra);
            }
        }
    }
    #[test]
    fn explicit_launcher_inventory_excludes_private_slots_and_pins_reused_fd() {
        let path = std::env::temp_dir().join(format!("aim-fd-receipt-{}", std::process::id()));
        std::fs::write(&path, b"actual inherited bytes").unwrap();
        let file = File::open(&path).unwrap();
        let fd = file.as_raw_fd();
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "--exact",
                "sys::fdtab::publication_tests::inherited_child",
                "--ignored",
                "--nocapture",
            ])
            .stdin(Stdio::piped());
        unsafe {
            command.pre_exec(move || {
                if libc::fcntl(fd, libc::F_SETFD, 0) < 0 {
                    Err(std::io::Error::last_os_error())
                } else {
                    Ok(())
                }
            });
        }
        let mut child = Child(command.spawn().unwrap());
        writeln!(child.0.stdin.take().unwrap(), "{fd}").unwrap();
        assert!(child.0.wait().unwrap().success());
        std::fs::remove_file(path).unwrap();
    }
    #[test]
    fn inherited_inventory_parser_rejects_ambiguous_descriptor_claims() {
        assert_eq!(parse_guest_fds("0,1,2,17").unwrap(), [0, 1, 2, 17]);
        for invalid in ["-1", "0,0", "0,,2", "2147483648", " 2", "2x"] {
            assert_eq!(parse_guest_fds(invalid).unwrap_err(), crate::errno::EBADF);
        }
    }

    #[test]
    fn inherited_publication_reports_the_closed_slot_and_stage() {
        if isolated_kernel_test(
            "sys::fdtab::publication_tests::inherited_publication_reports_the_closed_slot_and_stage",
        ) {
            return;
        }
        use std::os::fd::IntoRawFd;
        let fd = File::open("/dev/null").unwrap().into_raw_fd();
        assert_eq!(unsafe { libc::close(fd) }, 0);
        let error = bootstrap(vec![fd], &[]).unwrap_err();
        assert_eq!(error.fd, fd);
        assert_eq!(error.stage, "validate");
        assert_eq!(error.errno, crate::errno::EBADF);
        assert_eq!(error.flags, -1);
        assert!(
            error
                .to_string()
                .contains(&format!("fd={fd} stage=validate errno=9"))
        );
    }
}

/// Linux do_dup2 ignores the retired filp_close result after replacement.
pub(crate) fn report_replaced_flush(result: Result<(), crate::errno::Errno>) {
    if let Err(error) = result {
        eprintln!("Binder replaced descriptor flush failed: errno={error}");
    }
}
