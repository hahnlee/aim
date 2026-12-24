//! Where a file's owner and mode live, and the locks a change takes.

use super::*;

pub(super) fn resolve_metadata(
    dirfd: i32,
    path: &[u8],
    follow: bool,
    id: &crate::sys::cred::Identity,
) -> Result<Resolved, i64> {
    if !path.starts_with(b"/") && crate::sys::fdtab::is_hidden(dirfd) {
        return Err(-(crate::errno::EBADF as i64));
    }
    let resolved = vfs::resolve_checked(dirfd, path, follow, |directory, known| {
        attrs::search(directory, id, attrs::FS, known)
    })
    .map_err(|error| -(error as i64))?;
    check_writable(&resolved)?;
    Ok(resolved)
}

/// The entry a rename moves (`vfs::resolve_checked_entry`).
pub(super) fn resolve_entry(
    dirfd: i32,
    path: &[u8],
    id: &crate::sys::cred::Identity,
) -> Result<Resolved, i64> {
    if !path.starts_with(b"/") && crate::sys::fdtab::is_hidden(dirfd) {
        return Err(-(crate::errno::EBADF as i64));
    }
    let resolved = vfs::resolve_checked_entry(dirfd, path, |directory, known| {
        attrs::search(directory, id, attrs::FS, known)
    })
    .map_err(|error| -(error as i64))?;
    check_writable(&resolved)?;
    Ok(resolved)
}

pub(in crate::sys) struct MetadataFd(Option<OwnedFd>);

impl AsRawFd for MetadataFd {
    fn as_raw_fd(&self) -> i32 {
        self.0.as_ref().unwrap().as_raw_fd()
    }
}

impl Drop for MetadataFd {
    fn drop(&mut self) {
        if let Some(fd) = self.0.take() {
            crate::sys::fdtab::unhide(fd.as_raw_fd());
            drop(fd);
        }
    }
}

pub(super) fn private_metadata_fd(fd: i32) -> MetadataFd {
    MetadataFd(Some(unsafe {
        OwnedFd::from_raw_fd(crate::sys::fdtab::hide(fd))
    }))
}

pub(in crate::sys) fn metadata_fd_copy(fd: i32) -> Result<MetadataFd, i64> {
    let _creating = crate::sys::fork::spawn::own_fds();
    let copy = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 0) };
    if copy < 0 {
        return Err(-(errno::last() as i64));
    }
    Ok(private_metadata_fd(copy))
}

pub(in crate::sys) fn inode_mutation(
    host: Host,
    guest: &str,
    follow: bool,
    change: impl FnOnce(&libc::stat) -> i64,
) -> i64 {
    let apply = |stat: libc::stat| {
        let result = change(&stat);
        if result < 0 {
            Err((-result) as i32)
        } else {
            Ok(result)
        }
    };
    if let Host::Fd(fd) = host {
        return attrs::with_fd_stat(fd, |mut stat| {
            attrs::apply(host, || guest.to_owned(), &mut stat);
            apply(stat)
        })
        .unwrap_or_else(|error| -(error as i64));
    }
    let initial = match metadata_identity(host, follow) {
        Ok(stat) => stat,
        Err(error) => return error,
    };
    attrs::with_inode_lock(host, &initial, || {
        let stat = metadata_stat(host, guest, follow).map_err(|error| (-error) as i32)?;
        apply(stat)
    })
    .unwrap_or_else(|error| -(error as i64))
}

// The descriptor carries a directory reference, not an open terminal. Check
// the allocation identity again under the inode lock before using its name.
pub(super) fn character_mutation(
    fd: i32,
    reference: &aim_binder_host::path_file::PathReference,
    change: impl FnOnce(Host, &libc::stat) -> i64,
) -> i64 {
    let failure = |error: std::io::Error| {
        -(errno::from_darwin(error.raw_os_error().unwrap_or(libc::EIO)) as i64)
    };
    let host = match reference.host(fd) {
        Ok(host) => host,
        Err(error) => return failure(error),
    };
    inode_mutation(Host::Path(&host), &reference.guest, false, |stat| {
        if let Err(error) = reference.stat(fd) {
            return failure(error);
        }
        change(Host::Path(&host), stat)
    })
}

/// Whether `resolved` names a socket file. Darwin opens none, not even
/// with O_EVTONLY (EOPNOTSUPP), so a socket's metadata changes by its
/// path, which holds no data a swap could redirect.
pub(super) fn is_socket_file(resolved: &Resolved) -> bool {
    let mut stat: libc::stat = unsafe { std::mem::zeroed() };
    let found = unsafe { libc::lstat(resolved.host.as_ptr(), &mut stat) } == 0;
    found && stat.st_mode & libc::S_IFMT == libc::S_IFSOCK
}

pub(super) fn metadata_anchor(
    resolved: &Resolved,
    follow: bool,
    write: bool,
) -> Result<MetadataFd, i64> {
    let _creating = crate::sys::fork::spawn::own_fds();
    // O_EVTONLY does not require content-read access. O_NOFOLLOW prevents a
    // swapped final symlink from redirecting the authenticated inode change.
    let flags = libc::O_EVTONLY
        | libc::O_NONBLOCK
        | libc::O_CLOEXEC
        | if follow {
            libc::O_NOFOLLOW
        } else {
            libc::O_SYMLINK
        };
    let fd = unsafe { libc::open(resolved.host.as_ptr(), flags) };
    if fd < 0 {
        return Err(-(errno::last() as i64));
    }
    let anchor = private_metadata_fd(fd);
    if !write {
        return Ok(anchor);
    }
    let mut first: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(anchor.as_raw_fd(), &mut first) } < 0 {
        return Err(-(errno::last() as i64));
    }
    if first.st_mode & libc::S_IFMT == libc::S_IFDIR {
        return Err(-EISDIR);
    }
    if first.st_mode & libc::S_IFMT != libc::S_IFREG {
        return Err(-(EINVAL as i64));
    }
    let writable = unsafe {
        libc::open(
            resolved.host.as_ptr(),
            libc::O_WRONLY | libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK,
        )
    };
    if writable < 0 {
        return Err(-(errno::last() as i64));
    }
    let writable = private_metadata_fd(writable);
    let mut second: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(writable.as_raw_fd(), &mut second) } < 0 {
        return Err(-(errno::last() as i64));
    }
    if first.st_dev != second.st_dev || first.st_ino != second.st_ino {
        return Err(-(crate::errno::EAGAIN as i64));
    }
    Ok(writable)
}

fn metadata_identity(host: Host, follow: bool) -> Result<libc::stat, i64> {
    let mut stat: libc::stat = unsafe { std::mem::zeroed() };
    let result = unsafe {
        match host {
            Host::Path(path) | Host::Image(path) => {
                if follow {
                    libc::stat(path.as_ptr(), &mut stat)
                } else {
                    libc::lstat(path.as_ptr(), &mut stat)
                }
            }
            Host::Fd(fd) => libc::fstat(fd, &mut stat),
        }
    };
    if result < 0 {
        return Err(-(errno::last() as i64));
    }
    Ok(stat)
}

pub(super) fn metadata_stat(host: Host, guest: &str, follow: bool) -> Result<libc::stat, i64> {
    let mut stat = metadata_identity(host, follow)?;
    attrs::apply(host, || guest.to_owned(), &mut stat);
    Ok(stat)
}

pub(in crate::sys) fn fd_guest(fd: i32) -> Option<String> {
    procfs::fd_guest_path(fd).ok()
}

pub(in crate::sys) fn writable_fd_metadata(fd: i32, stat: &libc::stat) -> Result<(), i64> {
    if vfs::on_read_only_root(stat.st_dev) {
        return Err(-(crate::errno::EROFS as i64));
    }
    // Anonymous memory has an actual writable inode/seal owner. F_GETPATH's
    // diagnostic host pathname is not a guest mount identity.
    if memfd::key(fd).is_some() {
        return Ok(());
    }
    let guest = crate::xrt::original_guest_path(fd).or_else(|| {
        let mut path = [0u8; libc::PATH_MAX as usize];
        if unsafe { libc::fcntl(fd, libc::F_GETPATH, path.as_mut_ptr()) } < 0 {
            return None;
        }
        let length = path.iter().position(|byte| *byte == 0)?;
        use std::os::unix::ffi::OsStrExt;
        vfs::guest_path_of_host(std::path::Path::new(std::ffi::OsStr::from_bytes(
            &path[..length],
        )))
    });
    // A translated copy of an image file is writable on the host; its guest
    // path is the image's.
    if vfs::read_only_root() && guest.is_some_and(|path| vfs::lookup(&path).1 == vfs::Area::Image) {
        return Err(-(crate::errno::EROFS as i64));
    }
    Ok(())
}
