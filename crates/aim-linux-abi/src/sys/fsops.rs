//! Namespace and metadata changes: mkdir, unlink, link, rename, chmod,
//! chown, truncate, fallocate, sync, utimens, flock. The image under a path
//! map is read-only (EROFS); ownership the host cannot represent is
//! recorded on the host inode (`attrs`).

use super::attrs::{self, Attr, Host};
use super::fs::{AT_EMPTY_PATH, AT_SYMLINK_NOFOLLOW, check_writable};
use super::memfd;
use super::tmpfile;
use crate::errno::{self, EINVAL, ENOENT, ENOSPC};
use crate::sys::{guest_cstr, procfs};
use crate::vfs::{self, Resolved};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};

mod create;
mod links;
mod metadata;
mod mode;
mod ownership;
mod rename;
mod space;

#[cfg(test)]
pub(super) use mode::fchmod_as;
#[cfg(test)]
pub(super) use ownership::fchown_as;

pub use create::{mkdirat, mknodat};
#[cfg(test)]
use create::{mkdirat_as, mknodat_as};
pub use links::{linkat, symlinkat, unlinkat};
#[cfg(test)]
use links::{linkat_as, sticky_permits, symlinkat_as, unlinkat_as};
#[cfg(test)]
use metadata::private_metadata_fd;
use metadata::{character_mutation, metadata_stat, resolve_entry, resolve_metadata};
pub(super) use metadata::{fd_guest, inode_mutation, metadata_fd_copy, writable_fd_metadata};
#[cfg(test)]
use mode::{chmod_fd, chmod_fd_private, chmod_mode, fchmodat_as};
pub use mode::{fchmod, fchmodat};
pub use ownership::{fchown, fchownat};
#[cfg(test)]
use ownership::{fchown_fd_as, fchownat_as};
#[cfg(test)]
use rename::renameat2_as;
pub use rename::{renameat, renameat2};
use space::{UTIME_NOW, UTIME_OMIT};
pub use space::{
    fadvise64, fallocate, flock, fsync, ftruncate, quotactl, readahead, sync, sync_file_range,
    truncate,
};
#[cfg(test)]
use space::{ftruncate_as, ftruncate_private, quotas_off, truncate_as};

const AT_REMOVEDIR: u64 = 0x200;
const AT_SYMLINK_FOLLOW: u64 = 0x400;
const EPERM: i64 = 1;
const EXDEV: i64 = 18;
const EISDIR: i64 = 21;
const ENOTEMPTY: i64 = 39;
const EOPNOTSUPP: i64 = 95;
const ENODATA: i64 = 61;
const EFBIG: i64 = 27;
const ESPIPE: i64 = 29;

/// A name to be created (`filename_create`): an existing one is EEXIST even
/// on a read-only mount, and only a `directory`'s may end in `/`.
fn resolve_new(
    dirfd: u64,
    path: u64,
    directory: bool,
    id: &super::cred::Identity,
) -> Result<Resolved, i64> {
    // SAFETY: guest path pointer.
    let p = guest_cstr(path).map_err(|error| -(error as i64))?;
    let r = resolve_target(dirfd, &p, id)?;
    if !directory && vfs::slashed(&p) && super::fs::stat_resolved(&r, false).is_err() {
        return Err(-(ENOENT as i64));
    }
    match check_writable(&r) {
        Err(_) if super::fs::stat_resolved(&r, false).is_ok() => {
            Err(-(crate::errno::EEXIST as i64))
        }
        writable => writable.map(|()| r),
    }
}
/// A name to be created or replaced (`vfs::resolve_checked_new`).
fn resolve_target(dirfd: u64, p: &[u8], id: &super::cred::Identity) -> Result<Resolved, i64> {
    if !p.starts_with(b"/") && super::fdtab::is_hidden(dirfd as i32) {
        return Err(-(crate::errno::EBADF as i64));
    }
    vfs::resolve_checked_new(dirfd as i32, p, false, |directory, known| {
        attrs::search(directory, id, attrs::FS, known)
    })
    .map_err(|e| -(e as i64))
}

/// The directory `r` is in. The walk already followed its symlinks: reuse
/// that path only when the guest parent maps to the actual host parent.
/// Mount roots and translated fscrypt names can require a separate walk.
fn walked_parent(r: &Resolved) -> Option<Resolved> {
    let (name, _) = r.guest.rsplit_once('/')?;
    let name = if name.is_empty() { "/" } else { name };
    let (mapped, area) = vfs::lookup(name);
    let child = std::path::Path::new(std::ffi::OsStr::from_bytes(r.host.as_bytes()));
    if child.parent()? != mapped {
        return None;
    }
    Some(Resolved {
        host: std::ffi::CString::new(mapped.into_os_string().into_vec()).ok()?,
        guest: name.to_owned(),
        area,
        unlocked: false,
    })
}
/// The directory `r` is in, by a walk where the one to `r` does not give it.
fn parent_of(r: &Resolved) -> Result<Resolved, i64> {
    if let Some(parent) = walked_parent(r) {
        return Ok(parent);
    }
    let parent = std::path::Path::new(&r.guest).parent().unwrap();
    vfs::resolve(
        vfs::LINUX_AT_FDCWD,
        parent.as_os_str().as_encoded_bytes(),
        true,
    )
    .map_err(|error| -i64::from(error))
}

/// The host mode for a guest chmod. Under a path map the guest's mode is
/// the recorded one (`attrs`), and the host user keeps owner access: guest
/// root, which Linux lets past the mode bits, runs as that user.
fn host_mode(mode: u32, st_mode: u16) -> u16 {
    if !attrs::recording() {
        return mode as u16;
    }
    let owner = if st_mode & libc::S_IFMT == libc::S_IFDIR {
        0o700
    } else {
        0o600
    };
    (mode | owner) as u16
}

/// `vfs_utimes` for the inode of `stat`: its owner sets any time, a writer
/// only both to now.
fn may_set_times(
    stat: &libc::stat,
    times: &[libc::timespec; 2],
    id: &super::cred::Identity,
) -> Result<(), i64> {
    if id.uid[attrs::FS] == stat.st_uid || id.cap_eff & (1 << 3) != 0 {
        Ok(())
    } else if !times.iter().all(|time| time.tv_nsec == libc::UTIME_NOW) {
        Err(-EPERM)
    } else if attrs::permits(stat, 2, id, attrs::FS) {
        Ok(())
    } else {
        Err(-(crate::errno::EACCES as i64))
    }
}

pub fn utimensat(a: [u64; 6]) -> i64 {
    let (dirfd, path, times, flags) = (a[0] as i32, a[1], a[2], a[3]);
    let mut ts = [libc::timespec {
        tv_sec: 0,
        tv_nsec: libc::UTIME_NOW,
    }; 2];
    if times != 0 {
        // SAFETY: guest timespec[2].
        let t = user_read!(times, [i64; 4]);
        for i in 0..2 {
            ts[i] = libc::timespec {
                tv_sec: t[i * 2],
                tv_nsec: match t[i * 2 + 1] {
                    UTIME_NOW => libc::UTIME_NOW,
                    UTIME_OMIT => libc::UTIME_OMIT,
                    n @ 0..=999_999_999 => n,
                    _ => return -(EINVAL as i64),
                },
            };
        }
    }
    // Not even the path is checked.
    if ts.iter().all(|time| time.tv_nsec == libc::UTIME_OMIT) {
        return 0;
    }
    let copied_path = if path == 0 {
        None
    } else {
        match guest_cstr(path) {
            Ok(bytes) => Some(bytes),
            Err(error) => return -(error as i64),
        }
    };
    if copied_path
        .as_ref()
        .is_none_or(|bytes| bytes.is_empty() || !bytes.starts_with(b"/"))
        && super::fdtab::is_hidden(dirfd)
    {
        return -(crate::errno::EBADF as i64);
    }
    // SAFETY: guest path pointer (NULL: the fd itself).
    if path == 0
        || (copied_path.as_ref().is_some_and(|bytes| bytes.is_empty())
            && flags & AT_EMPTY_PATH != 0)
    {
        if path == 0 && super::fs::is_path_fd(dirfd) {
            return -(crate::errno::EBADF as i64);
        }
        let pin = match super::fdtab::pin_guest(dirfd) {
            Ok(pin) => pin,
            Err(error) => return -(error as i64),
        };
        let dirfd = pin.descriptor().as_raw_fd();
        // A virtual control has no independently settable host timestamps.
        // Never pass the parent directory to futimens.
        if super::fdtab::path_reference(dirfd).is_some_and(|r| r.is_control()) {
            return -(crate::errno::EOPNOTSUPP as i64);
        }
        if let Some(reference) = super::fdtab::character_reference(dirfd) {
            return character_mutation(dirfd, &reference, |host, stat| {
                if let Err(error) = may_set_times(stat, &ts, &super::cred::current()) {
                    return error;
                }
                let Host::Path(path) = host else {
                    unreachable!()
                };
                errno::check(unsafe {
                    libc::utimensat(
                        libc::AT_FDCWD,
                        path.as_ptr(),
                        ts.as_ptr(),
                        libc::AT_SYMLINK_NOFOLLOW,
                    )
                } as i64)
            });
        }
        if let Some(file) = super::fuse_client::get(dirfd) {
            return super::fuse_client::times(&file.route, Some(file.node), Some(file.fh), &ts)
                .map(|_| 0)
                .unwrap_or_else(|error| -(error as i64));
        }
        if attrs::recording()
            && let Err(error) =
                metadata_stat(Host::Fd(dirfd), &fd_guest(dirfd).unwrap_or_default(), true)
                    .and_then(|stat| may_set_times(&stat, &ts, &super::cred::current()))
        {
            return error;
        }
        // SAFETY: futimens with local timespecs.
        return errno::check(unsafe { libc::futimens(dirfd, ts.as_ptr()) } as i64);
    }
    let id = super::cred::current();
    let r = match resolve_metadata(
        dirfd,
        copied_path.as_ref().unwrap(),
        flags & AT_SYMLINK_NOFOLLOW == 0,
        &id,
    ) {
        Ok(r) => r,
        Err(e) => return e,
    };
    if let Some(route) = vfs::fuse_route(&r.guest) {
        return super::fuse_client::times(&route, None, None, &ts)
            .map(|_| 0)
            .unwrap_or_else(|error| -(error as i64));
    }
    if attrs::recording()
        && let Err(error) = super::fs::stat_resolved(&r, flags & AT_SYMLINK_NOFOLLOW == 0)
            .and_then(|stat| may_set_times(&stat, &ts, &id))
    {
        return error;
    }
    let hflags = if flags & AT_SYMLINK_NOFOLLOW != 0 {
        libc::AT_SYMLINK_NOFOLLOW
    } else {
        0
    };
    // SAFETY: host path and local timespecs.
    let res = unsafe { libc::utimensat(libc::AT_FDCWD, r.host.as_ptr(), ts.as_ptr(), hflags) };
    if res < 0 && errno::last() == ENOENT {
        return -(ENOENT as i64);
    }
    errno::check(res as i64)
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod unlink_permission_tests;
