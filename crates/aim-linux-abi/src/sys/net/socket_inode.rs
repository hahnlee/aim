//! Linux sock_alloc/sockfs_setattr ownership of an actual socket inode.
use super::super::attrs::Attr;
use super::*;
use crate::errno::{EIO, Errno};
use std::{
    fs::File,
    os::fd::{AsRawFd, FromRawFd, IntoRawFd},
    path::PathBuf,
};
fn io_error(error: std::io::Error) -> Errno {
    error.raw_os_error().map(errno::from_darwin).unwrap_or(EIO)
}
struct Private(Option<File>);
impl Private {
    fn new(file: File) -> Self {
        Self(Some(unsafe {
            File::from_raw_fd(fdtab::hide(file.into_raw_fd()))
        }))
    }
    fn file(&self) -> &File {
        self.0.as_ref().unwrap()
    }
}
impl Drop for Private {
    fn drop(&mut self) {
        let file = self.0.take().unwrap();
        fdtab::unhide(file.as_raw_fd());
        drop(file);
    }
}
type Locked = aim_storage::socket_inode::Table;
impl AsRawFd for Private {
    fn as_raw_fd(&self) -> i32 {
        self.file().as_raw_fd()
    }
}
pub(super) fn directory() -> PathBuf {
    vfs::runtime_dir().map(PathBuf::from).unwrap_or_else(|| {
        std::env::temp_dir().join(format!("aim-socket-inodes-{}", unsafe { libc::getuid() }))
    })
}
fn lock(receipt: aim_storage::socket_inode::Receipt) -> Result<Locked, Errno> {
    Locked::lock(&directory(), receipt).map_err(io_error)
}
/// The slot of a socket's state, which a fork's parent passed on.
pub(super) fn slot(index: usize) -> std::io::Result<Slot> {
    Slot::at(&directory(), index)
}
/// From here on `socket`'s state is the one all its holders share.
fn share(socket: &Sock, table: &mut Locked) -> Result<(), Errno> {
    if socket.state.shared.get().is_none() {
        let slot = table.state(&socket.state.own).map_err(io_error)?;
        let _ = socket.state.shared.set(slot);
    }
    Ok(())
}
pub(crate) fn final_receipt(fd: i32, socket: &Sock) -> Option<aim_storage::socket_inode::Receipt> {
    let receipt = (*socket.inode_allocation.lock().unwrap())?;
    aim_storage::socket_inode::sole_reference(fd, receipt).then_some(receipt)
}
pub(crate) fn reclaim(receipt: aim_storage::socket_inode::Receipt) -> Result<(), Errno> {
    let _fds = super::super::fork::spawn::own_fds();
    let mut table = lock(receipt)?;
    table.remove().map_err(io_error)
}
fn read(table: &mut Locked) -> Result<Option<Attr>, Errno> {
    let Some(record) = table.read().map_err(io_error)? else {
        return Ok(None);
    };
    Ok(Some(Attr {
        uid: Some(record.uid),
        gid: Some(record.gid),
        mode: Some(record.mode),
    }))
}
fn write(table: &mut Locked, attributes: Attr) -> Result<(), Errno> {
    table
        .write(aim_storage::socket_inode::Record {
            uid: attributes.uid.ok_or(EIO)?,
            gid: attributes.gid.ok_or(EIO)?,
            mode: attributes.mode.ok_or(EIO)?,
        })
        .map_err(io_error)
}

fn copied(fd: i32) -> Result<Private, Errno> {
    let copy = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 0) };
    if copy < 0 {
        Err(errno::last())
    } else {
        Ok(Private::new(unsafe { File::from_raw_fd(copy) }))
    }
}
fn capture(fd: i32) -> Result<(Private, Option<Arc<Sock>>), Errno> {
    let _guard = fdtab::lifecycle();
    let owner = match fdtab::get(fd) {
        Some(Kind::Sock(socket)) => Some(socket),
        _ => None,
    };
    Ok((copied(fd)?, owner))
}
fn allocation(
    owner: Option<Arc<Sock>>,
) -> Result<(Arc<Sock>, aim_storage::socket_inode::Receipt), Errno> {
    let socket = owner.ok_or(61)?;
    let receipt = (*socket.inode_allocation.lock().unwrap()).ok_or(61)?;
    Ok((socket, receipt))
}
/// Export only a retained known allocation; its receiver also retains the real
/// socket capability throughout receipt validation, never just its number.
pub(crate) struct Export {
    pub receipt: aim_storage::socket_inode::Receipt,
    pub backing_fd: i32,
    _backing: fdtab::Pinned,
    _owner: Arc<Sock>,
}
/// The unified descriptor exporter supplies the already captured open
/// description and state; no lookup or re-pin of a mutable guest slot occurs.
pub(crate) fn export_pinned(pin: fdtab::Pinned) -> Result<Export, Errno> {
    let owner = match pin.kind() {
        Some(Kind::Sock(socket)) => Some(socket.clone()),
        _ => None,
    };
    let (owner, receipt) = allocation(owner)?;
    let backing_fd = pin.descriptor().as_raw_fd();
    receipt.validate(backing_fd).map_err(io_error)?;
    Ok(Export {
        receipt,
        backing_fd,
        _backing: pin,
        _owner: owner,
    })
}
/// Trusted allocator/transport/bootstrap entry, never a cookie lookup fallback.
pub(crate) fn install(fd: i32, receipt: aim_storage::socket_inode::Receipt) -> Result<(), Errno> {
    let _fds = super::super::fork::spawn::own_fds();
    let (copy, owner) = capture(fd)?;
    receipt.validate(copy.as_raw_fd()).map_err(io_error)?;
    let mut table = lock(receipt)?;
    read(&mut table)?.ok_or(61)?;
    let socket = owner.ok_or(61)?;
    if let Family::Inet(options) = &socket.family {
        let groups = table.groups().map_err(io_error)?;
        *options.bpf_groups.lock().unwrap() = groups.lines().map(str::to_owned).collect();
    }
    let mut previous = socket.inode_allocation.lock().unwrap();
    if previous.is_some_and(|previous| previous != receipt) {
        return Err(EIO);
    }
    share(&socket, &mut table)?;
    *previous = Some(receipt);
    if socket.device.get().is_some() {
        watch_devices();
    }
    Ok(())
}
pub(super) fn allocated(fd: i32) -> Result<(), Errno> {
    let _fds = super::super::fork::spawn::own_fds();
    let (copy, owner) = capture(fd)?;
    let socket = owner.ok_or(61)?;
    let receipt = aim_storage::socket_inode::Receipt::mint(copy.as_raw_fd()).map_err(io_error)?;
    let identity = super::super::cred::current();
    let record = aim_storage::socket_inode::Record {
        uid: identity.uid[3],
        gid: identity.gid[3],
        mode: 0o777,
    };
    // Allocation receipt identity carries socket cgroup ownership across
    // SCM_RIGHTS/binder adoption; never reconstruct it from the receiver.
    let groups = match &socket.family {
        Family::Inet(options) => Some(options.bpf_groups.lock().unwrap().join("\n")),
        _ => None,
    };
    let mut owner = socket.inode_allocation.lock().unwrap();
    if owner.is_some() {
        return Err(EIO);
    }
    let slot = Locked::allocate(
        &directory(),
        receipt,
        record,
        groups.as_deref(),
        Some(&socket.state.own),
    )
    .map_err(io_error)?;
    let _ = socket.state.shared.set(slot);
    *owner = Some(receipt);
    Ok(())
}
/// The sockets that whoever started this process from outside passed it
/// enter the guest here, as this process's own.
pub(crate) fn allocate_inherited() -> Result<(), Errno> {
    let mut entered: Vec<aim_storage::socket_inode::Receipt> = Vec::new();
    for (fd, kind) in fdtab::fds_where(|kind| matches!(kind, Kind::Sock(_))) {
        let Kind::Sock(socket) = kind else { continue };
        if socket.inode_allocation.lock().unwrap().is_some() {
            continue;
        }
        // Two descriptors of one socket share its inode.
        if let Some(receipt) = entered.iter().find(|r| r.validate(fd).is_ok()) {
            install(fd, *receipt)?;
            continue;
        }
        allocated(fd)?;
        entered.extend(*socket.inode_allocation.lock().unwrap());
    }
    Ok(())
}
pub(crate) fn is_socket(fd: i32) -> Result<bool, Errno> {
    if super::hidden_socket(fd) || super::super::fuse_device::is_typed(fd) {
        return Ok(false);
    }
    // No call on the guest's descriptor of a known socket: Darwin's close
    // breaks the socket for all its holders when it finds one under way.
    if matches!(fdtab::get(fd), Some(Kind::Sock(_))) {
        return Ok(true);
    }
    let mut host: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(fd, &mut host) } < 0 {
        return Err(errno::last());
    }
    Ok(host.st_mode & libc::S_IFMT == libc::S_IFSOCK)
}
pub(crate) fn stat(fd: i32) -> Option<Result<libc::stat, Errno>> {
    match is_socket(fd) {
        Ok(false) => None,
        Err(error) => Some(Err(error)),
        Ok(true) => Some(with(fd, |stat, _| Ok(*stat))),
    }
}
pub(crate) fn with<T>(
    fd: i32,
    action: impl FnOnce(&libc::stat, &mut Attr) -> Result<T, Errno>,
) -> Result<T, Errno> {
    let _fds = super::super::fork::spawn::own_fds();
    let (copy, owner) = capture(fd)?;
    let (_owner, receipt) = allocation(owner)?;
    receipt.validate(copy.as_raw_fd()).map_err(io_error)?;
    let mut table = lock(receipt)?;
    let old = read(&mut table)?.ok_or(61)?;
    let mut attributes = old;
    let mut stat: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(copy.file().as_raw_fd(), &mut stat) } < 0 {
        return Err(errno::last());
    }
    stat.st_ino = receipt.identity.inode;
    stat.st_uid = attributes.uid.ok_or(EIO)?;
    stat.st_gid = attributes.gid.ok_or(EIO)?;
    stat.st_mode = libc::S_IFSOCK | attributes.mode.ok_or(EIO)? as u16;
    let result = action(&stat, &mut attributes)?;
    if attributes != old {
        write(&mut table, attributes)?;
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::fd::OwnedFd;
    fn owner(fd: i32) -> libc::stat {
        stat(fd).unwrap().unwrap()
    }
    #[test]
    fn actual_udp_resolver_probe_chown_permissions_and_shared_inode_transfers() {
        if fdtab::isolated_kernel_test(
            "sys::net::socket_inode::tests::actual_udp_resolver_probe_chown_permissions_and_shared_inode_transfers",
        ) {
            return;
        }
        let (_guard, _root) = vfs::test_view();
        let fd = super::super::socket([2, 2 | 0x80000, 17, 0, 0, 0]);
        assert!(fd >= 0, "UDP allocation {fd}");
        let socket = unsafe { OwnedFd::from_raw_fd(fd as i32) };
        let initial = owner(socket.as_raw_fd());
        let mut caller = super::super::super::cred::current();
        caller.cap_eff = 0;
        caller.cap_perm = 0;
        assert_eq!(
            super::super::super::fsops::fchown_as(
                [fd as u64, initial.st_uid as u64, u32::MAX as u64, 0, 0, 0],
                &caller
            ),
            0
        );
        caller.groups.push(7777);
        assert_eq!(
            super::super::super::fsops::fchown_as(
                [fd as u64, u32::MAX as u64, 7777, 0, 0, 0],
                &caller
            ),
            0
        );
        assert_eq!(owner(socket.as_raw_fd()).st_gid, 7777);
        assert_eq!(
            super::super::super::fsops::fchown_as(
                [fd as u64, u32::MAX as u64, 7778, 0, 0, 0],
                &caller
            ),
            -(errno::EPERM as i64)
        );
        let mut stranger = caller.clone();
        stranger.uid = [40001; 4];
        stranger.gid = [40001; 4];
        stranger.groups.clear();
        assert_eq!(
            super::super::super::fsops::fchown_as(
                [fd as u64, 40001, u32::MAX as u64, 0, 0, 0],
                &stranger
            ),
            -(errno::EPERM as i64)
        );
        let mut resolver = caller;
        resolver.cap_eff = 1;
        assert_eq!(
            super::super::super::fsops::fchown_as(
                [fd as u64, 1073, u32::MAX as u64, 0, 0, 0],
                &resolver
            ),
            0
        );
        assert_eq!(owner(socket.as_raw_fd()).st_uid, 1073);
        let mark = 100u32;
        assert_eq!(
            super::super::setsockopt([fd as u64, 1, 36, &mark as *const u32 as u64, 4, 0]),
            0
        );
        let mut address = [0u8; 16];
        address[..2].copy_from_slice(&2u16.to_le_bytes());
        address[4..8].copy_from_slice(&[127, 0, 0, 1]);
        assert_eq!(
            super::super::connect([fd as u64, address.as_ptr() as u64, 16, 0, 0, 0]),
            0
        );
        let mut source = [0u8; 16];
        let mut len = 16u32;
        assert_eq!(
            super::super::getsockname([
                fd as u64,
                source.as_mut_ptr() as u64,
                &mut len as *mut u32 as u64,
                0,
                0,
                0
            ]),
            0
        );
        assert_ne!(&source[4..8], &[0; 4]);
        let duplicate = unsafe { libc::dup(socket.as_raw_fd()) };
        assert!(duplicate >= 0);
        let duplicate = unsafe { OwnedFd::from_raw_fd(duplicate) };
        fdtab::on_dup(fd as i32, duplicate.as_raw_fd());
        fdtab::publish_guest(duplicate.as_raw_fd()).unwrap();
        assert_eq!(
            (
                owner(duplicate.as_raw_fd()).st_ino,
                owner(duplicate.as_raw_fd()).st_uid
            ),
            (initial.st_ino, 1073)
        );
        // Actual SCM_RIGHTS transfers the same kernel open socket description.
        let exported = export_pinned(fdtab::pin_guest(socket.as_raw_fd()).unwrap()).unwrap();
        let mut channel = [0; 2];
        assert_eq!(
            unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_STREAM, 0, channel.as_mut_ptr()) },
            0
        );
        let sender = unsafe { OwnedFd::from_raw_fd(channel[0]) };
        let receiver = unsafe { OwnedFd::from_raw_fd(channel[1]) };
        let mut byte = 1u8;
        let mut iov = libc::iovec {
            iov_base: (&mut byte as *mut u8).cast(),
            iov_len: 1,
        };
        let size = unsafe { libc::CMSG_SPACE(4) } as usize;
        let mut control = vec![0u8; size];
        let mut message: libc::msghdr = unsafe { std::mem::zeroed() };
        message.msg_iov = &mut iov;
        message.msg_iovlen = 1;
        message.msg_control = control.as_mut_ptr().cast();
        message.msg_controllen = size as _;
        let header = unsafe { libc::CMSG_FIRSTHDR(&message) };
        unsafe {
            (*header).cmsg_level = libc::SOL_SOCKET;
            (*header).cmsg_type = libc::SCM_RIGHTS;
            (*header).cmsg_len = libc::CMSG_LEN(4);
            (libc::CMSG_DATA(header) as *mut i32).write_unaligned(exported.backing_fd);
        }
        assert_eq!(unsafe { libc::sendmsg(sender.as_raw_fd(), &message, 0) }, 1);
        control.fill(0);
        message.msg_controllen = size as _;
        assert_eq!(
            unsafe { libc::recvmsg(receiver.as_raw_fd(), &mut message, 0) },
            1
        );
        let transferred = unsafe {
            (libc::CMSG_DATA(libc::CMSG_FIRSTHDR(&message)) as *const i32).read_unaligned()
        };
        let transferred = unsafe { OwnedFd::from_raw_fd(transferred) };
        fdtab::insert(
            transferred.as_raw_fd(),
            Kind::Sock(Sock::of(SockType::Dgram, Family::Inet(InetOpts::default()))),
        );
        install(transferred.as_raw_fd(), exported.receipt).unwrap();
        fdtab::publish_guest(transferred.as_raw_fd()).unwrap();
        let receipt = exported.receipt;
        drop(exported);
        assert_eq!(
            (
                owner(transferred.as_raw_fd()).st_ino,
                owner(transferred.as_raw_fd()).st_uid
            ),
            (initial.st_ino, 1073)
        );
        assert_eq!(
            super::super::super::fsops::fchown_as(
                [
                    transferred.as_raw_fd() as u64,
                    40001,
                    u32::MAX as u64,
                    0,
                    0,
                    0
                ],
                &stranger
            ),
            -(errno::EPERM as i64)
        );
        // The original process can disappear while duplicated/transferred
        // descriptors still retain the exact inode owner.
        assert_eq!(
            super::super::super::fs::close([socket.into_raw_fd() as u64, 0, 0, 0, 0, 0]),
            0
        );
        assert_eq!(owner(transferred.as_raw_fd()).st_uid, 1073);
        for descriptor in [duplicate, transferred] {
            assert_eq!(
                super::super::super::fs::close([descriptor.into_raw_fd() as u64, 0, 0, 0, 0, 0]),
                0
            );
        }
        let mut table = lock(receipt).unwrap();
        assert!(table.read().unwrap().is_none());
        assert_eq!(
            table.groups().unwrap_err().kind(),
            std::io::ErrorKind::NotFound
        );
    }
}

#[cfg(test)]
mod creator_tests {
    use super::*;
    use std::os::fd::OwnedFd;
    #[test]
    fn inherited_native_listener_and_unknown_adoption_private_fds_and_error_propagation() {
        let (_guard, _root) = vfs::test_view();
        let socket = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM, 0) };
        assert!(socket >= 0);
        let socket = unsafe { OwnedFd::from_raw_fd(socket) };
        assert_eq!(stat(socket.as_raw_fd()).unwrap().unwrap_err(), 61);
        let runtime = vfs::runtime_dir().unwrap();
        let receipt =
            aim_storage::socket_inode::allocated(runtime, socket.as_raw_fd(), 0, 0).unwrap();
        fdtab::insert(
            socket.as_raw_fd(),
            Kind::Sock(Sock::new(socket.as_raw_fd(), SockType::Stream)),
        );
        install(socket.as_raw_fd(), receipt).unwrap();
        fdtab::publish_guest(socket.as_raw_fd()).unwrap();
        let inherited = stat(socket.as_raw_fd()).unwrap().unwrap();
        assert_eq!(
            (
                inherited.st_uid,
                inherited.st_gid,
                inherited.st_mode & 0o777
            ),
            (0, 0, 0o777)
        );
        let mut receiver = super::super::super::cred::current();
        receiver.uid = [40001; 4];
        receiver.gid = [40001; 4];
        receiver.cap_eff = 0;
        receiver.cap_perm = 0;
        assert_eq!(
            super::super::super::fsops::fchown_as(
                [socket.as_raw_fd() as u64, 40001, u32::MAX as u64, 0, 0, 0],
                &receiver
            ),
            -(errno::EPERM as i64)
        );
        let mut table = lock(receipt).unwrap();
        assert!(!directory().join("socket-inodes/records.map").exists());
        assert!(
            write(
                &mut table,
                Attr {
                    uid: Some(40001),
                    gid: Some(40001),
                    mode: Some(0o10000)
                }
            )
            .is_err()
        );
        drop(table);
        assert_eq!(stat(socket.as_raw_fd()).unwrap().unwrap().st_uid, 0);
        assert!(aim_storage::socket_inode::identity(-1).is_err());
        fdtab::withdraw_guest(socket.as_raw_fd()).unwrap();
        fdtab::on_close(socket.as_raw_fd());
    }
}
