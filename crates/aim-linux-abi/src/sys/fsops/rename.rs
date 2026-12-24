//! `renameat2` and what it may replace.

use super::create::{devpts_entry, devpts_remove, directory_permits};
use super::links::{RENAME_EXCHANGE, RENAME_NOREPLACE, RENAME_WHITEOUT, host_path, may_delete};
use super::*;

/// `vfs_rename`'s checks: `old` leaves its directory and `new` is made in,
/// or replaced or exchanged from, its own. A directory that changes parents
/// has its `..` written. Gives the inodes of what are directories.
fn may_rename(
    old: &Resolved,
    new: &Resolved,
    flags: u64,
    id: &crate::sys::cred::Identity,
) -> Result<[Option<u64>; 2], i64> {
    if !attrs::recording() {
        return Ok([None; 2]);
    }
    let source = crate::sys::fs::stat_resolved(old, false)?;
    let target = match crate::sys::fs::stat_resolved(new, false) {
        Ok(_) if flags & RENAME_NOREPLACE != 0 => return Err(-(crate::errno::EEXIST as i64)),
        Ok(target) => Some(target),
        Err(error) if error == -(ENOENT as i64) && flags & RENAME_EXCHANGE == 0 => None,
        Err(error) => return Err(error),
    };
    let is_directory = |stat: &libc::stat| stat.st_mode & libc::S_IFMT == libc::S_IFDIR;
    let directories =
        [Some(source), target].map(|stat| stat.filter(is_directory).map(|stat| stat.st_ino));
    if target.is_some_and(|target| (target.st_dev, target.st_ino) == (source.st_dev, source.st_ino))
    {
        return Ok(directories);
    }
    let (from, to) = (parent_of(old)?, parent_of(new)?);
    let moved = from.guest != to.guest;
    let from = crate::sys::fs::stat_resolved(&from, true)?;
    let to = if moved {
        crate::sys::fs::stat_resolved(&to, true)?
    } else {
        from
    };
    may_delete(&from, &source, id)?;
    match &target {
        Some(target) => may_delete(&to, target, id)?,
        None if !directory_permits(&to, 3, id) => return Err(-(crate::errno::EACCES as i64)),
        None => {}
    }
    let keeps_parent =
        |stat: &libc::stat| !moved || !is_directory(stat) || directory_permits(stat, 2, id);
    if !keeps_parent(&source)
        || flags & RENAME_EXCHANGE != 0 && !target.as_ref().is_none_or(keeps_parent)
    {
        return Err(-(crate::errno::EACCES as i64));
    }
    if vfs::is_mountpoint(&old.guest) || vfs::is_mountpoint(&new.guest) {
        return Err(-(crate::errno::EBUSY as i64));
    }
    Ok(directories)
}

pub fn renameat2(a: [u64; 6]) -> i64 {
    renameat2_as(a, &crate::sys::cred::current())
}

pub(super) fn renameat2_as(a: [u64; 6], id: &crate::sys::cred::Identity) -> i64 {
    let flags = a[4];
    if flags & RENAME_WHITEOUT != 0 {
        return -EOPNOTSUPP;
    }
    if flags & !(RENAME_NOREPLACE | RENAME_EXCHANGE) != 0
        || flags == RENAME_NOREPLACE | RENAME_EXCHANGE
    {
        return -(EINVAL as i64);
    }
    let resolved = || {
        let old_path = guest_cstr(a[1]).map_err(|error| -(error as i64))?;
        let new_path = guest_cstr(a[3]).map_err(|error| -(error as i64))?;
        let old = resolve_entry(a[0] as i32, &old_path, id)?;
        let new = resolve_target(a[2], &new_path, id)?;
        check_writable(&new)?;
        // Neither is `/`, `.` or `..`.
        for path in [&old_path, &new_path] {
            let mut names = path.split(|&byte| byte == b'/').rev();
            if matches!(
                names.find(|name| !name.is_empty()),
                None | Some(b"." | b"..")
            ) {
                return Err(-(crate::errno::EBUSY as i64));
            }
        }
        // Only a directory's name may end in `/`.
        let directory = |r: &Resolved| -> Result<bool, i64> {
            let stat = crate::sys::fs::stat_resolved(r, false)?;
            Ok(stat.st_mode & libc::S_IFMT == libc::S_IFDIR)
        };
        let exchange = flags & RENAME_EXCHANGE != 0;
        if (vfs::slashed(&old_path) || !exchange && vfs::slashed(&new_path)) && !directory(&old)?
            || exchange && vfs::slashed(&new_path) && !directory(&new)?
        {
            return Err(-(crate::errno::ENOTDIR as i64));
        }
        Ok((old, new))
    };
    let (old, new) = match resolved() {
        Ok(paths) => paths,
        Err(error) => return error,
    };
    // devpts is its own mount and has no rename.
    match (devpts_entry(&old).is_some(), devpts_entry(&new).is_some()) {
        (false, false) => {}
        (true, true) => return devpts_remove(&old, false).unwrap(),
        _ => return -EXDEV,
    }
    if !vfs::same_mount(&old.guest, &new.guest) {
        return -EXDEV;
    }
    match (vfs::fuse_route(&old.guest), vfs::fuse_route(&new.guest)) {
        (Some(old), Some(new)) => {
            return crate::sys::fuse_client::rename(&old, &new, flags as u32)
                .map(|_| 0)
                .unwrap_or_else(|error| -(error as i64));
        }
        (Some(_), None) | (None, Some(_)) => return -EXDEV,
        _ => {}
    }
    let directories = match may_rename(&old, &new, flags, id) {
        Ok(directories) => directories,
        Err(error) => return error,
    };
    if vfs::cgroup(&old.guest).is_some() || vfs::cgroup(&new.guest).is_some() {
        // kernfs_iop_rename takes no flags.
        if flags != 0 {
            return -(EINVAL as i64);
        }
        if let Some(result) =
            crate::sys::cgroup::rename(&old.guest, host_path(&old), &new.guest, host_path(&new))
        {
            return result;
        }
    }
    if let Err(error) =
        crate::sys::fscrypt::rename(&old.host, &new.host, flags & RENAME_EXCHANGE != 0)
    {
        return -(error as i64);
    }
    let hflags = if flags & RENAME_NOREPLACE != 0 {
        libc::RENAME_EXCL
    } else if flags & RENAME_EXCHANGE != 0 {
        libc::RENAME_SWAP
    } else {
        0
    };
    // SAFETY: host paths.
    let op = || unsafe { libc::renamex_np(old.host.as_ptr(), new.host.as_ptr(), hflags) };
    let r = if hflags == libc::RENAME_SWAP {
        op()
    } else {
        crate::sys::inotify::direct::rename(&old.host, &new.host, op)
    };
    if r < 0 {
        let e = errno::last();
        return if e == libc::EXDEV {
            -EXDEV
        } else {
            -(e as i64)
        };
    }
    for inode in directories.into_iter().flatten() {
        attrs::directory_changed(inode);
    }
    // Owners and modes are attributes of the inodes: they moved along.
    0
}

pub fn renameat(a: [u64; 6]) -> i64 {
    renameat2([a[0], a[1], a[2], a[3], 0, 0])
}
