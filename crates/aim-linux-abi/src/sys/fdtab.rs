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

mod borrow;
mod closing;
mod exec_table;
mod export;
mod fork_files;
mod fork_state;

#[cfg(test)]
pub(super) use export::export_fd;

pub use borrow::{Pinned, pin_guest, pin_guest_io, pin_guest_write};
use borrow::{REGULAR_ACCESS, TABLE, clear_regular_access};
pub(super) use borrow::{ashmem, bpf_description, pin_binder_ioctl, pin_private_mapping};
#[cfg(test)]
pub(super) use closing::BEFORE_EXEC_NATIVE_CLOSE;
pub use closing::close_owned_guest;
use closing::{Lifecycle, retire};
pub(crate) use closing::{close_admission, lifecycle};
pub(super) use closing::{
    close_exec_batch, finish_guest_close, guest_close_owner, reclaim_pending,
};
pub(crate) use exec_table::{
    bootstrap, prepare_regular_exec, regular_exec_text, restore_regular_exec, socket_exec_text,
};
pub use exec_table::{inherit, init, parse_guest_fds, parse_socket_receipts};
pub use export::{
    ExportedFd, RegularExport, ScmExport, export_scm, install_fileport, install_regular,
};
pub(super) use export::{install_path, install_pty};
pub(super) use fork_files::{ForkFiles, fork_guest_snapshot};
pub use fork_files::{ForkPrivateFd, hold_fork_private};
pub(crate) use fork_files::{
    close_fork_private, remember_restored_private, take_restored_private_targets,
};
#[cfg(test)]
pub(super) use fork_state::fork_save;
#[cfg(test)]
use fork_state::keep_inherited_hidden;
pub(super) use fork_state::{fork_restore, fork_save_slots, restore_kinds, save_kinds};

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
    /// The mount point it was opened through, which names it (d_path); a
    /// description another process sent does not say.
    pub mount: Option<String>,
    pub reference: Option<aim_binder_host::path_file::PathReference>,
    proof: Mutex<Option<Arc<PathProof>>>,
}
impl PathDescription {
    pub(super) fn new(flags: u64, mount: Option<String>) -> Arc<Self> {
        Arc::new(Self {
            flags: flags & !super::fs::O_CLOEXEC,
            mount,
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
                mount: None,
                reference: Some(reference),
                proof: Mutex::new(None),
            })),
        );
        Ok(fd)
    }
}

/// The mount point an O_PATH descriptor was opened through.
pub(crate) fn path_mount(fd: i32) -> Option<String> {
    match get(fd) {
        Some(Kind::Path(path)) => path.mount.clone(),
        _ => None,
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
    // Past the limit are the layer's own hidden slots too.
    if allocate && fd as u64 >= super::cred::fd_limit() && !visible(fd) {
        return Err(crate::errno::from_darwin(libc::EMFILE));
    }
    if is_hidden(fd) || unsafe { libc::fcntl(fd, libc::F_GETFD) } < 0 {
        return Err(crate::errno::EBADF);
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
        // A memfd arrives as a socket endpoint. Avoid duplicating regular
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
        if !aim_binder_host::carrier::same_endpoint(fd, held.descriptor().as_raw_fd())
            .map_err(|error| crate::errno::from_darwin(error.raw_os_error().unwrap_or(libc::EIO)))?
        {
            continue;
        }
        insert(fd, kind);
        publish_guest(fd)?;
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
    super::net::after_fork_child();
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
    if unsafe { crate::sys::blocking::poll(&mut p, 1, -1) } < 0 {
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
mod tests;

#[cfg(test)]
mod publication_tests;

/// Linux do_dup2 ignores the retired filp_close result after replacement.
pub(crate) fn report_replaced_flush(result: Result<(), crate::errno::Errno>) {
    if let Err(error) = result {
        eprintln!("Binder replaced descriptor flush failed: errno={error}");
    }
}
