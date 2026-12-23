//! Removing names, and symbolic and hard links.

use super::create::{devpts_entry, devpts_make, devpts_remove, directory_permits, may_create};
use super::*;

pub(super) fn sticky_permits(
    parent: &libc::stat,
    target: &libc::stat,
    id: &crate::sys::cred::Identity,
) -> bool {
    parent.st_mode as u32 & libc::S_ISVTX as u32 == 0
        || id.uid[3] == parent.st_uid
        || id.uid[3] == target.st_uid
        || id.cap_eff & (1 << 3) != 0
}

/// `may_delete`'s permissions: removing `target` from `directory`.
pub(super) fn may_delete(
    directory: &libc::stat,
    target: &libc::stat,
    id: &crate::sys::cred::Identity,
) -> Result<(), i64> {
    if !directory_permits(directory, 3, id) {
        return Err(-crate::errno::EACCES as i64);
    }
    if !sticky_permits(directory, target, id) {
        return Err(-EPERM);
    }
    Ok(())
}

pub fn unlinkat(a: [u64; 6]) -> i64 {
    unlinkat_as(a, &crate::sys::cred::current())
}

pub(super) fn unlinkat_as(a: [u64; 6], id: &crate::sys::cred::Identity) -> i64 {
    if a[2] & !AT_REMOVEDIR != 0 {
        return -(EINVAL as i64);
    }
    // SAFETY: guest path pointer.
    let owned_path = match guest_cstr(a[1]) {
        Ok(bytes) => bytes,
        Err(error) => return -(error as i64),
    };
    let path = owned_path.as_slice();
    if !path.starts_with(b"/") && crate::sys::fdtab::is_hidden(a[0] as i32) {
        return -(crate::errno::EBADF as i64);
    }

    let resolved = vfs::resolve_checked(a[0] as i32, path, false, |directory, known| {
        attrs::search(directory, id, attrs::FS, known)
    })
    .map_err(|error| -i64::from(error));
    match resolved {
        Ok(r) => {
            if let Some(route) = vfs::fuse_route(&r.guest) {
                return crate::sys::fuse_client::unlink(&route, a[2] & AT_REMOVEDIR != 0)
                    .map(|_| 0)
                    .unwrap_or_else(|error| -(error as i64));
            }
            let last = path
                .split(|&byte| byte == b'/')
                .rfind(|component| !component.is_empty());
            match last {
                None => {
                    return if a[2] & AT_REMOVEDIR != 0 {
                        -crate::errno::EBUSY as i64
                    } else {
                        -EISDIR
                    };
                }
                Some(b".") => {
                    return if a[2] & AT_REMOVEDIR != 0 {
                        -EINVAL as i64
                    } else {
                        -EISDIR
                    };
                }
                Some(b"..") => {
                    return if a[2] & AT_REMOVEDIR != 0 {
                        -ENOTEMPTY
                    } else {
                        -EISDIR
                    };
                }
                _ => (),
            }
            if let Some(result) = devpts_remove(&r, a[2] & AT_REMOVEDIR != 0) {
                return result;
            }
            let parent = match parent_of(&r) {
                Ok(parent) => parent,
                Err(error) => return error,
            };
            if let Err(error) = check_writable(&parent) {
                return error;
            }
            let target = crate::sys::fs::stat_resolved(&r, false);
            if a[2] & AT_REMOVEDIR == 0 && path.last() == Some(&b'/') {
                return match target {
                    Ok(st) if st.st_mode & libc::S_IFMT == libc::S_IFDIR => -EISDIR,
                    Ok(_) => -crate::errno::ENOTDIR as i64,
                    Err(error) => error,
                };
            }
            let target = match target {
                Ok(target) => target,
                Err(error) => return error,
            };
            if attrs::recording()
                && let Err(error) = crate::sys::fs::stat_resolved(&parent, true)
                    .and_then(|directory| may_delete(&directory, &target, id))
            {
                return error;
            }
            let directory = target.st_mode & libc::S_IFMT == libc::S_IFDIR;
            if a[2] & AT_REMOVEDIR != 0 && !directory {
                return -crate::errno::ENOTDIR as i64;
            }
            if a[2] & AT_REMOVEDIR == 0 && directory {
                return -EISDIR;
            }
            if vfs::is_mountpoint(&r.guest) {
                return -crate::errno::EBUSY as i64;
            }
            let host = std::path::Path::new(std::ffi::OsStr::from_bytes(r.host.as_bytes()));
            if let Some(result) = crate::sys::cgroup::remove(&r.guest, host, directory) {
                return result;
            }
            if let Some(result) = crate::sys::tracefs::remove(&r.guest, host, directory) {
                return result;
            }
            let root = match crate::sys::fscrypt::removing(&r.host) {
                Ok(root) => root,
                Err(error) => return -(error as i64),
            };
            // SAFETY: resolved host path.
            let result =
                crate::sys::inotify::direct::delete(&r.host, a[2] & AT_REMOVEDIR != 0, || unsafe {
                    if a[2] & AT_REMOVEDIR != 0 {
                        libc::rmdir(r.host.as_ptr())
                    } else {
                        libc::unlink(r.host.as_ptr())
                    }
                });
            if result == 0 {
                if directory {
                    attrs::directory_changed(target.st_ino);
                }
                return crate::sys::fscrypt::removed(root)
                    .map(|_| 0)
                    .unwrap_or_else(|error| -(error as i64));
            }
            let error = errno::last() as i64;
            if a[2] == 0 && error == EPERM {
                // Darwin returns EPERM for directory unlink; Linux uses
                // EISDIR. Do not follow a symlink to a directory.
                let mut metadata: libc::stat = unsafe { std::mem::zeroed() };
                // SAFETY: resolved host path and local stat buffer.
                if unsafe { libc::lstat(r.host.as_ptr(), &mut metadata) } == 0
                    && metadata.st_mode & libc::S_IFMT == libc::S_IFDIR
                {
                    return -EISDIR;
                }
            }
            -error
        }
        Err(e) => e,
    }
}

pub fn symlinkat(a: [u64; 6]) -> i64 {
    symlinkat_as(a, &crate::sys::cred::current())
}

pub(super) fn symlinkat_as(a: [u64; 6], id: &crate::sys::cred::Identity) -> i64 {
    // SAFETY: guest string; the target is stored verbatim (guest-relative).
    let owned_target = match guest_cstr(a[0]) {
        Ok(bytes) => bytes,
        Err(error) => return -(error as i64),
    };
    let target = owned_target.as_slice();
    let Ok(t) = std::ffi::CString::new(target) else {
        return -(EINVAL as i64);
    };
    match resolve_new(a[1], a[2], id) {
        Ok(r) => {
            if let Some(result) = devpts_make(&r) {
                return result;
            }
            if let Some(route) = vfs::fuse_route(&r.guest) {
                return crate::sys::fuse_client::symlink(&route, target)
                    .map(|_| 0)
                    .unwrap_or_else(|error| -(error as i64));
            }
            let parent = match may_create(&r, id) {
                Ok(parent) => parent,
                Err(error) => return error,
            };
            // SAFETY: host path.
            let res = errno::check(
                crate::sys::inotify::direct::create(&r.host, false, || unsafe {
                    libc::symlink(t.as_ptr(), r.host.as_ptr())
                }) as i64,
            );
            if res == 0 {
                if let Err(error) = attrs::created_with(
                    Host::Path(&r.host),
                    || r.guest.clone(),
                    parent.as_ref().map(|(path, stat)| (path.as_c_str(), stat)),
                    |_| None,
                ) {
                    return -(error as i64);
                }
            }
            res
        }
        Err(e) => e,
    }
}

/// `fs.protected_hardlinks`: 0, the kernel's default, when unset or not a
/// number.
fn protected_hardlinks() -> bool {
    let (host, _) = vfs::lookup("/proc/sys/fs/protected_hardlinks");
    aim_storage::kernfs::read_to_string(host)
        .ok()
        .and_then(|v| v.trim().parse::<u32>().ok())
        == Some(1)
}

/// `may_linkat`: with `fs.protected_hardlinks`, only the source's owner
/// (or CAP_FOWNER) links what is not a safe source (`safe_hardlink_source`:
/// a regular file, not setuid or executable setgid, that the caller can
/// read and write).
fn may_linkat(old: &Resolved, id: &crate::sys::cred::Identity) -> Result<(), i64> {
    if !protected_hardlinks() || !attrs::recording() {
        return Ok(());
    }
    let stat = metadata_stat(Host::Path(&old.host), &old.guest, false)?;
    let mode = stat.st_mode as u32;
    let safe = mode & libc::S_IFMT as u32 == libc::S_IFREG as u32
        && mode & libc::S_ISUID as u32 == 0
        && mode & (libc::S_ISGID as u32 | 0o010) != libc::S_ISGID as u32 | 0o010
        && attrs::permits(&stat, 6, id, attrs::FS);
    let owner = stat.st_uid == id.uid[attrs::FS] || id.cap_eff & (1 << 3) != 0;
    if safe || owner { Ok(()) } else { Err(-EPERM) }
}

pub fn linkat(a: [u64; 6]) -> i64 {
    linkat_as(a, &crate::sys::cred::current())
}

pub(super) fn linkat_as(a: [u64; 6], id: &crate::sys::cred::Identity) -> i64 {
    let flags = a[4];
    if flags & !(AT_SYMLINK_FOLLOW | AT_EMPTY_PATH) != 0 {
        return -(EINVAL as i64);
    }
    let old_path = match guest_cstr(a[1]) {
        Ok(bytes) => bytes,
        Err(error) => return -(error as i64),
    };
    if flags & AT_EMPTY_PATH != 0
        && old_path.is_empty()
        && crate::sys::fdtab::is_hidden(a[0] as i32)
    {
        return -(crate::errno::EBADF as i64);
    }
    let empty = flags & AT_EMPTY_PATH != 0 && old_path.is_empty();
    let old = if empty {
        None
    } else {
        match resolve_metadata(a[0] as i32, &old_path, flags & AT_SYMLINK_FOLLOW != 0, id) {
            Ok(r) => Some(r),
            Err(e) => return e,
        }
    };
    let new = match resolve_new(a[2], a[3], id) {
        Ok(r) => r,
        Err(e) => return e,
    };
    // devpts is its own mount: a link into or out of it crosses mounts.
    let old_devpts = if empty {
        crate::sys::fdtab::character_reference(a[0] as i32).is_some()
    } else {
        old.as_ref().is_some_and(|old| devpts_entry(old).is_some())
    };
    // An existing new name is EEXIST before the mounts are compared
    // (`filename_create`).
    match (old_devpts, devpts_make(&new)) {
        (false, None) => {}
        (true, Some(result)) => return result,
        (_, Some(result)) if result == -(crate::errno::EEXIST as i64) => return result,
        _ => return -EXDEV,
    }
    let old_route = old.as_ref().and_then(|old| vfs::fuse_route(&old.guest));
    let new_route = vfs::fuse_route(&new.guest);
    match (old_route, new_route) {
        (Some(old), Some(new)) => {
            return crate::sys::fuse_client::link(&old, &new)
                .map(|_| 0)
                .unwrap_or_else(|error| -(error as i64));
        }
        (Some(_), None) | (None, Some(_)) => return -EXDEV,
        _ => {}
    }
    // An open file, by AT_EMPTY_PATH or its /proc/self/fd link (how an
    // O_TMPFILE file gets its name).
    let fd = match &old {
        None => Some(a[0] as i32),
        Some(r) if flags & AT_SYMLINK_FOLLOW != 0 => tmpfile::proc_fd(&r.guest),
        Some(_) => None,
    };
    // bpffs is its own mount: a pin neither leaves it nor a file enters
    // it. A bpf object (an anon inode) is on no mount a name is on. Both
    // after an existing new name's EEXIST.
    let crosses = match (fd, &old) {
        (Some(fd), _) => crate::sys::bpf::is_object(fd) || fd_in_bpffs(fd) != in_bpffs(&new.guest),
        (None, Some(old)) => in_bpffs(&old.guest) != in_bpffs(&new.guest),
        (None, None) => unreachable!(),
    };
    // So are /metadata and /cache. A missing old name stays ENOENT.
    let old_host = match (fd, &old) {
        (Some(fd), _) => crate::xrt::fd_path(fd),
        (None, Some(old)) if attrs::absent(&old.host) => None,
        (None, Some(old)) => Some(host_path(old).to_path_buf()),
        (None, None) => unreachable!(),
    };
    let crosses = crosses
        || match old_host.map_or(Ok(false), |old| crosses_data(&old, host_path(&new))) {
            Ok(crosses) => crosses,
            Err(error) => return -(error as i64),
        };
    if crosses {
        let mut stat: libc::stat = unsafe { std::mem::zeroed() };
        // SAFETY: host path, local buffer.
        return if unsafe { libc::lstat(new.host.as_ptr(), &mut stat) } == 0 {
            -(crate::errno::EEXIST as i64)
        } else {
            -EXDEV
        };
    }
    match (fd, old) {
        (Some(fd), _) => {
            if let Err(error) = may_create(&new, id) {
                return error;
            }
            if let Err(error) = crate::sys::fscrypt::link(Host::Fd(fd), &new.host) {
                return -(error as i64);
            }
            tmpfile::link_fd(fd, &new)
        }
        // SAFETY: host paths.
        (None, Some(old)) => {
            if let Err(error) = may_linkat(&old, id).and_then(|()| may_create(&new, id)) {
                return error;
            }
            if let Err(error) = crate::sys::fscrypt::link(Host::Path(&old.host), &new.host) {
                return -(error as i64);
            }
            errno::check(
                crate::sys::inotify::direct::create(&new.host, false, || unsafe {
                    libc::link(old.host.as_ptr(), new.host.as_ptr())
                }) as i64,
            )
        }
        (None, None) => unreachable!(),
    }
}

pub(super) const RENAME_NOREPLACE: u64 = 1;

pub(super) const RENAME_EXCHANGE: u64 = 2;

pub(super) const RENAME_WHITEOUT: u64 = 4;

pub(super) fn host_path(resolved: &Resolved) -> &std::path::Path {
    std::path::Path::new(std::ffi::OsStr::from_bytes(resolved.host.as_bytes()))
}

/// Whether `old` and `new` are on different guest filesystems of the host's
/// data volume.
pub(super) fn crosses_data(
    old: &std::path::Path,
    new: &std::path::Path,
) -> Result<bool, crate::errno::Errno> {
    Ok(crate::sys::regular_file::sibling(old)? != crate::sys::regular_file::sibling(new)?)
}

/// Whether guest path `guest` is in a bpffs mount.
pub(super) fn in_bpffs(guest: &str) -> bool {
    vfs::fstype(guest).as_deref() == Some("bpf")
}

/// Whether open file `fd` is in a bpffs mount.
fn fd_in_bpffs(fd: i32) -> bool {
    let mut buf = [0u8; libc::PATH_MAX as usize];
    // SAFETY: F_GETPATH writes at most PATH_MAX bytes.
    if unsafe { libc::fcntl(fd, libc::F_GETPATH, buf.as_mut_ptr()) } != 0 {
        return false;
    }
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    let host = std::path::Path::new(std::ffi::OsStr::from_bytes(&buf[..len]));
    vfs::guest_path_of_host(host).is_some_and(|guest| in_bpffs(&guest))
}
