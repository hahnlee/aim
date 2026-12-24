//! Descriptors passed to other processes and installed from them.

use super::*;

/// Keeps a hidden proof alive through the actual descriptor transfer syscall.
pub struct ExportedFd {
    pub fd: i32,
    _proof: Option<Arc<PathProof>>,
    pin: Pinned,
}

impl ExportedFd {
    pub(in crate::sys) fn kind(&self) -> Option<&Kind> {
        self.pin.kind()
    }
}

pub(in crate::sys) fn export_fd(fd: i32) -> Result<ExportedFd, crate::errno::Errno> {
    export_pinned(pin_guest(fd)?)
}

pub(in crate::sys) fn export_pinned(pin: Pinned) -> Result<ExportedFd, crate::errno::Errno> {
    use std::os::fd::AsRawFd;
    let fd = pin.descriptor().as_raw_fd();
    if let Some(Kind::Pty(description)) = pin.kind() {
        return Ok(ExportedFd {
            fd: description.carrier()?.as_raw_fd(),
            _proof: None,
            pin,
        });
    }
    if let Some(Kind::PidFd(pidfd)) = pin.kind() {
        let carrier = PathProof::new(pidfd.carrier(fd)?);
        return Ok(ExportedFd {
            fd: carrier.0.as_raw_fd(),
            _proof: Some(carrier),
            pin,
        });
    }
    let Some(Kind::Path(path)) = pin.kind() else {
        return Ok(ExportedFd {
            fd,
            _proof: None,
            pin,
        });
    };
    let mut proof = path.proof.lock().unwrap();
    if proof.is_none() {
        let carrier =
            crate::sys::binder::create_path(fd, path.flags as u32, path.reference.as_ref())?;
        *proof = Some(PathProof::new(carrier));
    }
    let held = proof.as_ref().unwrap().clone();
    drop(proof);
    Ok(ExportedFd {
        fd: held.0.as_raw_fd(),
        _proof: Some(held),
        pin,
    })
}

pub enum ScmExport {
    Regular(RegularExport),
    Socket(crate::sys::net::SocketExport),
    Other(ExportedFd),
}

pub fn export_scm(fd: i32) -> Result<ScmExport, crate::errno::Errno> {
    let pin = pin_guest(fd)?;
    // Regular files' and sockets' receipts travel through the binder host;
    // without one (a run without guest-init) the host passes the fd itself.
    if !crate::sys::binder::connected() {
        return export_pinned(pin).map(ScmExport::Other);
    }
    match pin.kind().cloned() {
        Some(Kind::Regular(description)) => {
            crate::sys::regular_file::export(pin, description).map(ScmExport::Regular)
        }
        // A socket with its sockfs record travels by its receipt. One that
        // came from outside the guest (a program's inherited stdio) has
        // none, and is passed as itself; its receiver recognizes it as
        // the sender did (`net::adopt`).
        Some(Kind::Sock(socket)) if socket.inode_allocation.lock().unwrap().is_some() => {
            crate::sys::net::export_socket_pinned(pin).map(ScmExport::Socket)
        }
        _ => export_pinned(pin).map(ScmExport::Other),
    }
}

pub(in crate::sys) fn install_path(fd: i32) -> Result<(), crate::errno::Errno> {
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
    crate::sys::fuse_client::adopt(fd)?;
    insert(
        fd,
        Kind::Path(Arc::new(PathDescription {
            flags: adopted.flags as u64,
            mount: None,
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
    let retired_fuse = crate::sys::fuse_client::get(fd);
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
        crate::sys::close_effects::note_socket_close();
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

pub type RegularExport = crate::sys::regular_file::Export;

pub fn export_regular(fd: i32) -> Result<Option<RegularExport>, crate::errno::Errno> {
    let backing = pin_guest(fd)?;
    match backing.kind().cloned() {
        Some(Kind::Regular(description)) => {
            crate::sys::regular_file::export(backing, description).map(Some)
        }
        _ => Ok(None),
    }
}

pub fn install_regular(
    fd: i32,
    metadata: &aim_binder_host::wire::RegularMetadata,
    writer: Option<aim_binder_host::regular_file::WriterPort>,
) -> Result<(), crate::errno::Errno> {
    let description = crate::sys::regular_file::import(fd, metadata, writer)?;
    insert(fd, Kind::Regular(description));
    Ok(())
}

pub(in crate::sys) fn install_pty(fd: i32) -> Result<(), crate::errno::Errno> {
    install_pty_from(fd, fd)
}

pub(super) fn install_pty_from(fd: i32, carrier: i32) -> Result<(), crate::errno::Errno> {
    if carrier < 0 {
        return Err(crate::errno::EBADF);
    }
    use std::os::fd::{AsRawFd, BorrowedFd};
    let description = crate::sys::pty_owner::restore(unsafe { BorrowedFd::borrow_raw(carrier) })?;
    let guard = lifecycle();
    if is_hidden(fd) {
        return Err(crate::errno::EBADF);
    }
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    if flags < 0 {
        return Err(crate::errno::last());
    }
    let retained = get(fd);
    let fuse = crate::sys::fuse_client::get(fd);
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
