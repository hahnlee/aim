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
/// on a read-only mount.
fn resolve_new(dirfd: u64, path: u64, id: &super::cred::Identity) -> Result<Resolved, i64> {
    // SAFETY: guest path pointer.
    let p = guest_cstr(path).map_err(|error| -(error as i64))?;
    let r = resolve_target(dirfd, &p, id)?;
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
/// `may_create`: an existing `r` is EEXIST, else making it takes write and
/// search permission on its directory. Gives that directory, for
/// [`attrs::created_with`].
fn may_create(
    r: &Resolved,
    id: &super::cred::Identity,
) -> Result<Option<(std::ffi::CString, libc::stat)>, i64> {
    if !attrs::recording() {
        return Ok(None);
    }
    let (host, directory) = super::fs::resolved_parent(r).map_err(|error| -i64::from(error))?;
    if !directory_permits(&directory, 3, id) {
        return Err(-(if super::fs::stat_resolved(r, false).is_ok() {
            crate::errno::EEXIST
        } else {
            crate::errno::EACCES
        } as i64));
    }
    Ok(host.map(|host| (host, directory)))
}

pub fn mkdirat(a: [u64; 6]) -> i64 {
    mkdirat_as(a, &super::cred::current())
}
fn mkdirat_as(a: [u64; 6], id: &super::cred::Identity) -> i64 {
    match resolve_new(a[0], a[1], id) {
        Ok(r) => {
            if let Some(result) = devpts_make(&r) {
                return result;
            }
            if let Some(route) = vfs::fuse_route(&r.guest) {
                return super::fuse_client::mkdir(&route, a[2] as u32)
                    .map(|_| 0)
                    .unwrap_or_else(|error| -(error as i64));
            }
            let parent = match may_create(&r, id) {
                Ok(parent) => parent,
                Err(error) => return error,
            };
            if let Err(error) = super::tracefs::prepare_mkdir(&r.guest) {
                return -(error as i64);
            }
            // The owner keeps access on the host (see host_mode), and
            // macOS drops S_ISVTX; the guest's mode is recorded with its
            // owner.
            let want = a[2] as u32 & 0o7777;
            let mode = host_mode(want, libc::S_IFDIR);
            // SAFETY: host path.
            let res = errno::check(super::inotify::direct::create(&r.host, true, || unsafe {
                libc::mkdir(r.host.as_ptr(), mode)
            }) as i64);
            if res == 0 {
                let host = Host::Path(&r.host);
                // The host's group and other bits (its umask applied), the
                // owner bits and S_ISVTX the guest asked for.
                if let Err(error) = attrs::created_with(
                    host,
                    || r.guest.clone(),
                    parent.as_ref().map(|(path, stat)| (path.as_c_str(), stat)),
                    |made| {
                        Some(
                            (made as u32 & (0o077 | libc::S_ISGID as u32))
                                | (want & (0o700 | libc::S_ISVTX as u32)),
                        )
                    },
                ) {
                    return -(error as i64);
                }
                let dir = std::path::Path::new(std::ffi::OsStr::from_bytes(r.host.as_bytes()));
                if let Err(error) = super::cgroup::made_group(dir, &r.guest) {
                    return -(error as i64);
                }
            }
            res
        }
        Err(e) => e,
    }
}

pub fn mknodat(a: [u64; 6]) -> i64 {
    mknodat_as(a, &super::cred::current())
}
fn mknodat_as(a: [u64; 6], id: &super::cred::Identity) -> i64 {
    let mode = a[2] as u32;
    let r = match resolve_new(a[0], a[1], id) {
        Ok(r) => r,
        Err(e) => return e,
    };
    if let Some(result) = devpts_make(&r) {
        return result;
    }
    if let Some(route) = vfs::fuse_route(&r.guest) {
        return super::fuse_client::mknod(&route, mode, a[3] as u32)
            .map(|_| 0)
            .unwrap_or_else(|error| -(error as i64));
    }
    let parent = match may_create(&r, id) {
        Ok(parent) => parent,
        Err(error) => return error,
    };
    let parent = parent.as_ref().map(|(path, stat)| (path.as_c_str(), stat));
    let make = || {
        let res = mknod_host(&r, mode);
        if res == 0 {
            attrs::created_with(
                Host::Path(&r.host),
                || r.guest.clone(),
                parent,
                |made| Some(super::fs::created_mode(made, mode)),
            )?;
        }
        Ok(res)
    };
    match parent {
        Some((path, stat)) => attrs::with_creation_lock(Host::Path(path), stat, make),
        None => make(),
    }
    .unwrap_or_else(|error| -(error as i64))
}

fn mknod_host(r: &Resolved, mode: u32) -> i64 {
    // The owner keeps access on the host (see host_mode).
    let host = host_mode(mode & 0o7777, libc::S_IFREG);
    // SAFETY: host path.
    unsafe {
        match mode & libc::S_IFMT as u32 {
            m if m == libc::S_IFIFO as u32 => {
                errno::check(libc::mkfifo(r.host.as_ptr(), host) as i64)
            }
            0 | 0o100000 => {
                let fd = libc::open(
                    r.host.as_ptr(),
                    libc::O_CREAT | libc::O_EXCL | libc::O_WRONLY,
                    host as libc::c_uint,
                );
                if fd < 0 {
                    return -(errno::last() as i64);
                }
                libc::close(fd);
                0
            }
            // Device nodes and sockets need privileges the layer does not
            // grant.
            _ => -EPERM,
        }
    }
}

fn directory_permits(st: &libc::stat, want: u32, id: &super::cred::Identity) -> bool {
    let bits = if st.st_uid == id.uid[3] {
        (st.st_mode as u32 >> 6) & 7
    } else if st.st_gid == id.gid[3] || id.groups.contains(&st.st_gid) {
        (st.st_mode as u32 >> 3) & 7
    } else {
        st.st_mode as u32 & 7
    };
    bits & want == want
        || id.cap_eff & (1 << 1) != 0
        || (want & 2 == 0 && id.cap_eff & (1 << 2) != 0)
}
/// Whether `r` names an entry of the guest's devpts, and whether it
/// exists: the guest's own pairs (#2112), or a node already in the
/// directory.
fn devpts_entry(r: &Resolved) -> Option<bool> {
    let name = r.guest.strip_prefix("/dev/pts/")?;
    if name.is_empty() || name.contains('/') {
        return None;
    }
    Some(super::tty::pts_host(&r.guest).is_some() || !attrs::absent(&r.host))
}

/// `may_create` / `may_delete` on the guest's `/dev/pts` (write and
/// search).
fn devpts_dac() -> Result<(), i64> {
    if !attrs::recording() {
        return Ok(());
    }
    let dir = super::fs::stat_at(crate::vfs::LINUX_AT_FDCWD, b"/dev/pts", 0)?;
    if directory_permits(&dir, 3, &super::cred::current()) {
        Ok(())
    } else {
        Err(-(crate::errno::EACCES as i64))
    }
}

/// What devpts answers a call making `r` in it (mkdir, mknod, symlink, a
/// link's new name): EEXIST for an entry there, then the directory's DAC,
/// then EPERM, as it has no such inode operation; `None` outside it.
fn devpts_make(r: &Resolved) -> Option<i64> {
    if devpts_entry(r)? {
        return Some(-(crate::errno::EEXIST as i64));
    }
    Some(devpts_dac().err().unwrap_or(-EPERM))
}

/// What devpts answers removing `r` (unlink, rmdir, a rename's source):
/// ENOENT for no entry, then the directory's DAC, then ENOTDIR for an
/// rmdir of its device nodes, else EPERM; `None` outside it.
fn devpts_remove(r: &Resolved, rmdir: bool) -> Option<i64> {
    if !devpts_entry(r)? {
        return Some(-(ENOENT as i64));
    }
    Some(match devpts_dac() {
        Err(error) => error,
        Ok(()) if rmdir => -(crate::errno::ENOTDIR as i64),
        Ok(()) => -EPERM,
    })
}

fn sticky_permits(parent: &libc::stat, target: &libc::stat, id: &super::cred::Identity) -> bool {
    parent.st_mode as u32 & libc::S_ISVTX as u32 == 0
        || id.uid[3] == parent.st_uid
        || id.uid[3] == target.st_uid
        || id.cap_eff & (1 << 3) != 0
}
/// `may_delete`'s permissions: removing `target` from `directory`.
fn may_delete(
    directory: &libc::stat,
    target: &libc::stat,
    id: &super::cred::Identity,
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
    unlinkat_as(a, &super::cred::current())
}
fn unlinkat_as(a: [u64; 6], id: &super::cred::Identity) -> i64 {
    if a[2] & !AT_REMOVEDIR != 0 {
        return -(EINVAL as i64);
    }
    // SAFETY: guest path pointer.
    let owned_path = match guest_cstr(a[1]) {
        Ok(bytes) => bytes,
        Err(error) => return -(error as i64),
    };
    let path = owned_path.as_slice();
    if !path.starts_with(b"/") && super::fdtab::is_hidden(a[0] as i32) {
        return -(crate::errno::EBADF as i64);
    }

    let resolved = vfs::resolve_checked(a[0] as i32, path, false, |directory, known| {
        attrs::search(directory, id, attrs::FS, known)
    })
    .map_err(|error| -i64::from(error));
    match resolved {
        Ok(r) => {
            if let Some(route) = vfs::fuse_route(&r.guest) {
                return super::fuse_client::unlink(&route, a[2] & AT_REMOVEDIR != 0)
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
            let target = super::fs::stat_resolved(&r, false);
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
                && let Err(error) = super::fs::stat_resolved(&parent, true)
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
            if let Some(result) = super::cgroup::remove(&r.guest, host, directory) {
                return result;
            }
            if let Some(result) = super::tracefs::remove(&r.guest, host, directory) {
                return result;
            }
            let root = match super::fscrypt::removing(&r.host) {
                Ok(root) => root,
                Err(error) => return -(error as i64),
            };
            // SAFETY: resolved host path.
            let result =
                super::inotify::direct::delete(&r.host, a[2] & AT_REMOVEDIR != 0, || unsafe {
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
                return super::fscrypt::removed(root)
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
    symlinkat_as(a, &super::cred::current())
}
fn symlinkat_as(a: [u64; 6], id: &super::cred::Identity) -> i64 {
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
                return super::fuse_client::symlink(&route, target)
                    .map(|_| 0)
                    .unwrap_or_else(|error| -(error as i64));
            }
            let parent = match may_create(&r, id) {
                Ok(parent) => parent,
                Err(error) => return error,
            };
            // SAFETY: host path.
            let res = errno::check(super::inotify::direct::create(&r.host, false, || unsafe {
                libc::symlink(t.as_ptr(), r.host.as_ptr())
            }) as i64);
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
fn may_linkat(old: &Resolved, id: &super::cred::Identity) -> Result<(), i64> {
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
    linkat_as(a, &super::cred::current())
}
fn linkat_as(a: [u64; 6], id: &super::cred::Identity) -> i64 {
    let flags = a[4];
    if flags & !(AT_SYMLINK_FOLLOW | AT_EMPTY_PATH) != 0 {
        return -(EINVAL as i64);
    }
    let old_path = match guest_cstr(a[1]) {
        Ok(bytes) => bytes,
        Err(error) => return -(error as i64),
    };
    if flags & AT_EMPTY_PATH != 0 && old_path.is_empty() && super::fdtab::is_hidden(a[0] as i32) {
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
        super::fdtab::character_reference(a[0] as i32).is_some()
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
            return super::fuse_client::link(&old, &new)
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
        (Some(fd), _) => super::bpf::is_object(fd) || fd_in_bpffs(fd) != in_bpffs(&new.guest),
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
            if let Err(error) = super::fscrypt::link(Host::Fd(fd), &new.host) {
                return -(error as i64);
            }
            tmpfile::link_fd(fd, &new)
        }
        // SAFETY: host paths.
        (None, Some(old)) => {
            if let Err(error) = may_linkat(&old, id).and_then(|()| may_create(&new, id)) {
                return error;
            }
            if let Err(error) = super::fscrypt::link(Host::Path(&old.host), &new.host) {
                return -(error as i64);
            }
            errno::check(super::inotify::direct::create(&new.host, false, || unsafe {
                libc::link(old.host.as_ptr(), new.host.as_ptr())
            }) as i64)
        }
        (None, None) => unreachable!(),
    }
}

const RENAME_NOREPLACE: u64 = 1;
const RENAME_EXCHANGE: u64 = 2;
const RENAME_WHITEOUT: u64 = 4;

fn host_path(resolved: &Resolved) -> &std::path::Path {
    std::path::Path::new(std::ffi::OsStr::from_bytes(resolved.host.as_bytes()))
}

/// Whether `old` and `new` are on different guest filesystems of the host's
/// data volume.
fn crosses_data(old: &std::path::Path, new: &std::path::Path) -> Result<bool, crate::errno::Errno> {
    Ok(super::regular_file::sibling(old)? != super::regular_file::sibling(new)?)
}

/// Whether guest path `guest` is in a bpffs mount.
fn in_bpffs(guest: &str) -> bool {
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

/// `vfs_rename`'s checks: `old` leaves its directory and `new` is made in,
/// or replaced or exchanged from, its own. A directory that changes parents
/// has its `..` written. Gives the inodes of what are directories.
fn may_rename(
    old: &Resolved,
    new: &Resolved,
    flags: u64,
    id: &super::cred::Identity,
) -> Result<[Option<u64>; 2], i64> {
    if !attrs::recording() {
        return Ok([None; 2]);
    }
    let source = super::fs::stat_resolved(old, false)?;
    let target = match super::fs::stat_resolved(new, false) {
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
    let from = super::fs::stat_resolved(&from, true)?;
    let to = if moved {
        super::fs::stat_resolved(&to, true)?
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
    renameat2_as(a, &super::cred::current())
}
fn renameat2_as(a: [u64; 6], id: &super::cred::Identity) -> i64 {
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
        let old = resolve_metadata(a[0] as i32, &old_path, false, id)?;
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
    // So is bpffs.
    if in_bpffs(&old.guest) != in_bpffs(&new.guest) {
        return -EXDEV;
    }
    match crosses_data(host_path(&old), host_path(&new)) {
        Ok(false) => {}
        Ok(true) => return -EXDEV,
        Err(error) => return -(error as i64),
    }
    match (vfs::fuse_route(&old.guest), vfs::fuse_route(&new.guest)) {
        (Some(old), Some(new)) => {
            return super::fuse_client::rename(&old, &new, flags as u32)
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
            super::cgroup::rename(&old.guest, host_path(&old), &new.guest, host_path(&new))
        {
            return result;
        }
    }
    if let Err(error) = super::fscrypt::rename(&old.host, &new.host, flags & RENAME_EXCHANGE != 0) {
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
        super::inotify::direct::rename(&old.host, &new.host, op)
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

fn resolve_metadata(
    dirfd: i32,
    path: &[u8],
    follow: bool,
    id: &super::cred::Identity,
) -> Result<Resolved, i64> {
    if !path.starts_with(b"/") && super::fdtab::is_hidden(dirfd) {
        return Err(-(crate::errno::EBADF as i64));
    }
    let resolved = vfs::resolve_checked(dirfd, path, follow, |directory, known| {
        attrs::search(directory, id, attrs::FS, known)
    })
    .map_err(|error| -(error as i64))?;
    check_writable(&resolved)?;
    Ok(resolved)
}
pub(super) struct MetadataFd(Option<OwnedFd>);
impl AsRawFd for MetadataFd {
    fn as_raw_fd(&self) -> i32 {
        self.0.as_ref().unwrap().as_raw_fd()
    }
}
impl Drop for MetadataFd {
    fn drop(&mut self) {
        if let Some(fd) = self.0.take() {
            super::fdtab::unhide(fd.as_raw_fd());
            drop(fd);
        }
    }
}
fn private_metadata_fd(fd: i32) -> MetadataFd {
    MetadataFd(Some(unsafe {
        OwnedFd::from_raw_fd(super::fdtab::hide(fd))
    }))
}
pub(super) fn metadata_fd_copy(fd: i32) -> Result<MetadataFd, i64> {
    let _creating = super::fork::spawn::own_fds();
    let copy = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 0) };
    if copy < 0 {
        return Err(-(errno::last() as i64));
    }
    Ok(private_metadata_fd(copy))
}
pub(super) fn inode_mutation(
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
fn character_mutation(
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
fn is_socket_file(resolved: &Resolved) -> bool {
    let mut stat: libc::stat = unsafe { std::mem::zeroed() };
    let found = unsafe { libc::lstat(resolved.host.as_ptr(), &mut stat) } == 0;
    found && stat.st_mode & libc::S_IFMT == libc::S_IFSOCK
}
fn metadata_anchor(resolved: &Resolved, follow: bool, write: bool) -> Result<MetadataFd, i64> {
    let _creating = super::fork::spawn::own_fds();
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
fn metadata_stat(host: Host, guest: &str, follow: bool) -> Result<libc::stat, i64> {
    let mut stat = metadata_identity(host, follow)?;
    attrs::apply(host, || guest.to_owned(), &mut stat);
    Ok(stat)
}
pub(super) fn fd_guest(fd: i32) -> Option<String> {
    procfs::fd_guest_path(fd).ok()
}
pub(super) fn writable_fd_metadata(fd: i32, stat: &libc::stat) -> Result<(), i64> {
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
fn change_control(
    host: &std::path::Path,
    update: impl FnOnce(&libc::stat) -> Result<Attr, i64>,
) -> i64 {
    let st = match super::control::stat(host) {
        Ok(st) => st,
        Err(e) => return -(e as i64),
    };
    let attr = match update(&st) {
        Ok(a) => a,
        Err(e) => return e,
    };
    aim_storage::kernfs::change(
        host,
        aim_storage::guest_inode::GuestInode {
            uid: attr.uid,
            gid: attr.gid,
            mode: attr.mode,
        },
    )
    .map(|_| 0)
    .unwrap_or_else(|e| -(super::control::error(e) as i64))
}
fn chmod_control(host: &std::path::Path, mode: u32, id: &super::cred::Identity) -> i64 {
    change_control(host, |st| {
        Ok(Attr {
            mode: Some(chmod_mode(st, mode & 0o7777, id)?),
            ..Default::default()
        })
    })
}
fn chmod_mode(stat: &libc::stat, mode: u32, id: &super::cred::Identity) -> Result<u32, i64> {
    // `may_setattr`: an immutable or append-only inode keeps its mode and
    // owner, even when the host mode would not change.
    if super::fileattr::fixed(stat) {
        return Err(-EPERM);
    }
    if stat.st_uid != id.uid[attrs::FS] && id.cap_eff & (1 << 3) == 0 {
        return Err(-EPERM);
    }
    let group = stat.st_gid == id.gid[attrs::FS] || id.groups.contains(&stat.st_gid);
    Ok(if !group && id.cap_eff & (1 << 4) == 0 {
        mode & !(libc::S_ISGID as u32)
    } else {
        mode
    })
}
fn chown_change(
    stat: &libc::stat,
    uid: u64,
    gid: u64,
    id: &super::cred::Identity,
) -> Result<Attr, i64> {
    let mut change = owner(uid, gid);
    if (change.uid.is_some() || change.gid.is_some()) && super::fileattr::fixed(stat) {
        return Err(-EPERM);
    }
    let capable = id.cap_eff & 1 != 0;
    let own = stat.st_uid == id.uid[attrs::FS];
    if change
        .uid
        .is_some_and(|uid| (!own || uid != stat.st_uid) && !capable)
    {
        return Err(-EPERM);
    }
    if change.gid.is_some_and(|gid| {
        (!own || (gid != stat.st_gid && gid != id.gid[attrs::FS] && !id.groups.contains(&gid)))
            && !capable
    }) {
        return Err(-EPERM);
    }
    if stat.st_mode & libc::S_IFMT != libc::S_IFDIR {
        // chown clears execution privilege even for root; mandatory-locking
        // setgid (without group execute) remains, as in Linux chown_common.
        let old = stat.st_mode as u32 & 0o7777;
        let group = stat.st_gid == id.gid[attrs::FS] || id.groups.contains(&stat.st_gid);
        let mode = old
            & !(libc::S_ISUID as u32)
            & if old & 0o010 != 0 || !group && id.cap_eff & (1 << 4) == 0 {
                !(libc::S_ISGID as u32)
            } else {
                u32::MAX
            };
        if mode != old {
            change.mode = Some(mode);
        }
    }
    Ok(change)
}
fn kill_file_capabilities(host: Host, stat: &libc::stat) -> Result<(), i64> {
    if stat.st_mode & libc::S_IFMT != libc::S_IFREG {
        return Ok(());
    }
    let name = c"dev.aim.xattr.security.capability";
    let size = unsafe {
        match host {
            Host::Path(path) => libc::getxattr(
                path.as_ptr(),
                name.as_ptr(),
                std::ptr::null_mut(),
                0,
                0,
                libc::XATTR_NOFOLLOW,
            ),
            Host::Fd(fd) => libc::fgetxattr(fd, name.as_ptr(), std::ptr::null_mut(), 0, 0, 0),
            Host::Image(_) => return Err(-(crate::errno::EROFS as i64)),
        }
    };
    if size <= 0 {
        if size == 0 {
            return Ok(());
        }
        let error = errno::last();
        return if error as i64 == ENODATA || error == crate::errno::EOPNOTSUPP {
            Ok(())
        } else {
            Err(-(error as i64))
        };
    }
    let result = unsafe {
        match host {
            Host::Path(path) => {
                libc::removexattr(path.as_ptr(), name.as_ptr(), libc::XATTR_NOFOLLOW)
            }
            Host::Fd(fd) => libc::fremovexattr(fd, name.as_ptr(), 0),
            Host::Image(_) => return Err(-(crate::errno::EROFS as i64)),
        }
    };
    if result < 0 {
        let error = errno::last();
        if error as i64 != ENODATA && error != crate::errno::EOPNOTSUPP {
            return Err(-(error as i64));
        }
    }
    Ok(())
}
fn owner(uid: u64, gid: u64) -> Attr {
    let id = |value: u64| (value as u32 != u32::MAX).then_some(value as u32);
    Attr {
        uid: id(uid),
        gid: id(gid),
        mode: None,
    }
}
pub fn fchmodat(a: [u64; 6]) -> i64 {
    fchmodat_as(a, &super::cred::current())
}
fn fchmodat_as(a: [u64; 6], id: &super::cred::Identity) -> i64 {
    let owned_path = match guest_cstr(a[1]) {
        Ok(bytes) => bytes,
        Err(error) => return -(error as i64),
    };
    let path = owned_path.as_slice();
    let resolved = match resolve_metadata(a[0] as i32, path, true, id) {
        Ok(value) => value,
        Err(error) => return error,
    };
    if let Some(host) = super::control::resolved(&resolved) {
        return chmod_control(host, a[2] as u32, id);
    }
    if let Some(fd) = procfs::current_fd_link(&resolved.guest) {
        return match fd {
            Ok(fd) => chmod_fd(fd, a[2] as u32, id, true),
            Err(error) => -(error as i64),
        };
    }
    if let Some(route) = vfs::fuse_route(&resolved.guest) {
        let mut mode = a[2] as u32 & 0o7777;
        if route.default_permissions {
            let stat = match super::fuse_client::stat(&route, None, None) {
                Ok(stat) => stat,
                Err(error) => return -(error as i64),
            };
            mode = match chmod_mode(&stat, mode, id) {
                Ok(mode) => mode,
                Err(error) => return error,
            };
        }
        return super::fuse_client::setattr(&route, None, None, Some(mode), None, None, None)
            .map(|_| 0)
            .unwrap_or_else(|error| -(error as i64));
    }
    let anchor = match metadata_anchor(&resolved, true, false) {
        Ok(fd) => Some(fd),
        Err(error) if error == -EOPNOTSUPP && is_socket_file(&resolved) => None,
        Err(error) => return error,
    };
    let host = match &anchor {
        Some(anchor) => Host::Fd(anchor.as_raw_fd()),
        None => Host::Path(&resolved.host),
    };
    inode_mutation(host, &resolved.guest, true, |stat| {
        let mode = match chmod_mode(&stat, a[2] as u32 & 0o7777, id) {
            Ok(mode) => mode,
            Err(error) => return error,
        };
        let host_mode = host_mode(mode, stat.st_mode);
        let changed = match &anchor {
            Some(anchor) => unsafe { libc::fchmod(anchor.as_raw_fd(), host_mode) },
            None => unsafe { libc::chmod(resolved.host.as_ptr(), host_mode) },
        };
        if changed < 0 {
            return -(errno::last() as i64);
        }
        attrs::record_mutation(
            host,
            stat,
            || resolved.guest.clone(),
            Attr {
                mode: Some(mode),
                ..Default::default()
            },
        )
        .map(|_| 0)
        .unwrap_or_else(|error| -(error as i64))
    })
}
pub fn fchmod(a: [u64; 6]) -> i64 {
    fchmod_as(a, &super::cred::current())
}
pub(super) fn fchmod_as(a: [u64; 6], id: &super::cred::Identity) -> i64 {
    chmod_fd(a[0] as i32, a[1] as u32, id, false)
}
fn chmod_fd(fd: i32, mode: u32, id: &super::cred::Identity, magic_link: bool) -> i64 {
    let pin = match super::fdtab::pin_guest(fd) {
        Ok(pin) => pin,
        Err(error) => return -(error as i64),
    };
    chmod_fd_private(&pin, mode, id, magic_link)
}
fn chmod_fd_private(
    pin: &super::fdtab::Pinned,
    mode: u32,
    id: &super::cred::Identity,
    magic_link: bool,
) -> i64 {
    let fd = pin.descriptor().as_raw_fd();
    if let Some(o) = memfd::native::get(fd) {
        let _g = match memfd::lock_mode(fd) {
            Ok(g) => g,
            Err(e) => return e,
        };
        let stat = o.stat();
        let mode = match chmod_mode(&stat, mode & 0o7777, id) {
            Ok(mode) => mode,
            Err(e) => return e,
        };
        if memfd::chmod_sealed(fd, stat.st_mode as u32, mode) {
            return -EPERM;
        }
        o.inode
            .mode
            .store(mode & 0o7777, std::sync::atomic::Ordering::SeqCst);
        return 0;
    }
    if !magic_link && super::fs::is_path_fd(fd) {
        return -(crate::errno::EBADF as i64);
    }
    if let Some(host) = super::control::path(fd).transpose() {
        let host = match host {
            Ok(host) => host,
            Err(e) => return -(e as i64),
        };
        return chmod_control(&host, mode, id);
    }
    // `anon_inode_setattr`: a bpf object's inode takes no attributes.
    if matches!(super::fdtab::get(fd), Some(super::fdtab::Kind::Bpf(_))) {
        return -(crate::errno::EOPNOTSUPP as i64);
    }
    if let Some(reference) = super::fdtab::character_reference(fd) {
        return character_mutation(fd, &reference, |host, stat| {
            let mode = match chmod_mode(stat, mode & 0o7777, id) {
                Ok(mode) => mode,
                Err(error) => return error,
            };
            let Host::Path(path) = host else {
                unreachable!()
            };
            if unsafe { libc::chmod(path.as_ptr(), host_mode(mode, stat.st_mode)) } < 0 {
                return -(errno::last() as i64);
            }
            attrs::record_checked(
                host,
                || reference.guest.clone(),
                Attr {
                    mode: Some(mode),
                    ..Default::default()
                },
            )
            .map(|_| 0)
            .unwrap_or_else(|error| -(error as i64))
        });
    }
    if let Some(file) = super::fuse_client::get(fd) {
        let mut mode = mode & 0o7777;
        if file.route.default_permissions {
            let stat = match super::fuse_client::stat(&file.route, Some(file.node), Some(file.fh)) {
                Ok(stat) => stat,
                Err(error) => return -(error as i64),
            };
            mode = match chmod_mode(&stat, mode, id) {
                Ok(mode) => mode,
                Err(error) => return error,
            };
        }
        return super::fuse_client::setattr(
            &file.route,
            Some(file.node),
            Some(file.fh),
            Some(mode),
            None,
            None,
            None,
        )
        .map(|_| 0)
        .unwrap_or_else(|error| -(error as i64));
    }
    let _seals = match memfd::lock_mode(fd) {
        Ok(lock) => lock,
        Err(error) => return error,
    };
    let guest = fd_guest(fd).unwrap_or_default();
    inode_mutation(Host::Fd(fd), &guest, true, |stat| {
        // Following a procfs magic link to an O_PATH symlink must not change
        // its target. Bionic maps this Linux ELOOP to ENOTSUP.
        if magic_link && stat.st_mode & libc::S_IFMT == libc::S_IFLNK {
            return -(crate::errno::ELOOP as i64);
        }
        if let Err(error) = writable_fd_metadata(fd, &stat) {
            return error;
        }
        let mode = match chmod_mode(&stat, mode & 0o7777, id) {
            Ok(mode) => mode,
            Err(error) => return error,
        };
        if memfd::chmod_sealed(fd, stat.st_mode as u32, mode) {
            return -(errno::EPERM as i64);
        }
        if unsafe { libc::fchmod(fd, host_mode(mode, stat.st_mode)) } < 0 {
            return -(errno::last() as i64);
        }
        attrs::record_mutation(
            Host::Fd(fd),
            stat,
            || guest.clone(),
            Attr {
                mode: Some(mode),
                ..Default::default()
            },
        )
        .map(|_| 0)
        .unwrap_or_else(|error| -(error as i64))
    })
}
pub fn fchownat(a: [u64; 6]) -> i64 {
    fchownat_as(a, &super::cred::current())
}
fn fchownat_as(a: [u64; 6], id: &super::cred::Identity) -> i64 {
    let (uid, gid, flags) = (a[2], a[3], a[4]);
    if flags & !(AT_EMPTY_PATH | AT_SYMLINK_NOFOLLOW) != 0 {
        return -(EINVAL as i64);
    }
    let owned_path = match guest_cstr(a[1]) {
        Ok(bytes) => bytes,
        Err(error) => return -(error as i64),
    };
    let path = owned_path.as_slice();
    if path.is_empty() && flags & AT_EMPTY_PATH != 0 {
        if a[0] as i32 == vfs::LINUX_AT_FDCWD {
            return fchownat_as(
                [
                    a[0],
                    c".".as_ptr() as u64,
                    uid,
                    gid,
                    flags & AT_SYMLINK_NOFOLLOW,
                    0,
                ],
                id,
            );
        }
        return fchown_fd_as([a[0], uid, gid, 0, 0, 0], id, true);
    }
    let follow = flags & AT_SYMLINK_NOFOLLOW == 0;
    let resolved = match resolve_metadata(a[0] as i32, path, follow, id) {
        Ok(value) => value,
        Err(error) => return error,
    };
    if let Some(host) = super::control::resolved(&resolved) {
        return change_control(host, |st| chown_change(st, uid, gid, id));
    }
    if let Some(route) = vfs::fuse_route(&resolved.guest) {
        let mut change = owner(uid, gid);
        if route.default_permissions {
            let stat = match super::fuse_client::stat(&route, None, None) {
                Ok(stat) => stat,
                Err(error) => return -(error as i64),
            };
            change = match chown_change(&stat, uid, gid, id) {
                Ok(change) => change,
                Err(error) => return error,
            };
        }
        return super::fuse_client::setattr(
            &route,
            None,
            None,
            change.mode,
            change.uid,
            change.gid,
            None,
        )
        .map(|_| 0)
        .unwrap_or_else(|error| -(error as i64));
    }
    let anchor = match metadata_anchor(&resolved, follow, false) {
        Ok(fd) => Some(fd),
        Err(error) if error == -EOPNOTSUPP && is_socket_file(&resolved) => None,
        Err(error) => return error,
    };
    let host = match &anchor {
        Some(anchor) => Host::Fd(anchor.as_raw_fd()),
        None => Host::Path(&resolved.host),
    };
    inode_mutation(host, &resolved.guest, follow, |stat| {
        let change = match chown_change(&stat, uid, gid, id) {
            Ok(change) => change,
            Err(error) => return error,
        };
        if !attrs::recording() {
            return errno::check(unsafe {
                match &anchor {
                    Some(anchor) => libc::fchown(anchor.as_raw_fd(), uid as u32, gid as u32),
                    None => libc::lchown(resolved.host.as_ptr(), uid as u32, gid as u32),
                }
            } as i64);
        }
        if let Err(error) = kill_file_capabilities(host, &stat) {
            return error;
        }
        attrs::record_mutation(host, stat, || resolved.guest.clone(), change)
            .map(|_| 0)
            .unwrap_or_else(|error| -(error as i64))
    })
}
pub fn fchown(a: [u64; 6]) -> i64 {
    fchown_as(a, &super::cred::current())
}
pub(super) fn fchown_as(a: [u64; 6], id: &super::cred::Identity) -> i64 {
    fchown_fd_as(a, id, false)
}
fn fchown_fd_as(a: [u64; 6], id: &super::cred::Identity, allow_path: bool) -> i64 {
    let pin = match super::fdtab::pin_guest(a[0] as i32) {
        Ok(pin) => pin,
        Err(error) => return -(error as i64),
    };
    let fd = pin.descriptor().as_raw_fd();
    if !allow_path && super::fs::is_path_fd(fd) {
        return -(crate::errno::EBADF as i64);
    }
    if let Some(host) = super::control::path(fd).transpose() {
        let host = match host {
            Ok(host) => host,
            Err(e) => return -(e as i64),
        };
        return change_control(&host, |st| chown_change(st, a[1], a[2], id));
    }
    if matches!(super::fdtab::get(fd), Some(super::fdtab::Kind::Bpf(_))) {
        return -(crate::errno::EOPNOTSUPP as i64);
    }
    if let Some(reference) = super::fdtab::character_reference(fd) {
        return character_mutation(fd, &reference, |host, stat| {
            let change = match chown_change(stat, a[1], a[2], id) {
                Ok(change) => change,
                Err(error) => return error,
            };
            if !attrs::recording() {
                let Host::Path(path) = host else {
                    unreachable!()
                };
                return errno::check(
                    unsafe { libc::lchown(path.as_ptr(), a[1] as u32, a[2] as u32) } as i64,
                );
            }
            attrs::record_checked(host, || reference.guest.clone(), change)
                .map(|_| 0)
                .unwrap_or_else(|error| -(error as i64))
        });
    }
    if let Some(file) = super::fuse_client::get(fd) {
        let mut change = owner(a[1], a[2]);
        if file.route.default_permissions {
            let stat = match super::fuse_client::stat(&file.route, Some(file.node), Some(file.fh)) {
                Ok(stat) => stat,
                Err(error) => return -(error as i64),
            };
            change = match chown_change(&stat, a[1], a[2], id) {
                Ok(change) => change,
                Err(error) => return error,
            };
        }
        return super::fuse_client::setattr(
            &file.route,
            Some(file.node),
            Some(file.fh),
            change.mode,
            change.uid,
            change.gid,
            None,
        )
        .map(|_| 0)
        .unwrap_or_else(|error| -(error as i64));
    }
    match super::net::is_socket_inode(fd) {
        Err(error) => return -(error as i64),
        Ok(true) => {
            return super::net::with_socket_inode(fd, |stat, attributes| {
                let change = chown_change(stat, a[1], a[2], id)
                    .map_err(|error| (-error) as crate::errno::Errno)?;
                attributes.uid = change.uid.or(attributes.uid);
                attributes.gid = change.gid.or(attributes.gid);
                attributes.mode = change.mode.or(attributes.mode);
                Ok(change.uid)
            })
            .map(|uid| {
                if let Some(uid) = uid {
                    super::net::socket_chowned(fd, uid);
                }
                0
            })
            .unwrap_or_else(|error| -(error as i64));
        }
        Ok(false) => {}
    }
    let guest = fd_guest(fd).unwrap_or_default();
    inode_mutation(Host::Fd(fd), &guest, true, |stat| {
        if let Err(error) = writable_fd_metadata(fd, &stat) {
            return error;
        }
        let change = match chown_change(&stat, a[1], a[2], id) {
            Ok(change) => change,
            Err(error) => return error,
        };
        if !attrs::recording() {
            return errno::check(unsafe { libc::fchown(fd, a[1] as u32, a[2] as u32) } as i64);
        }
        if let Err(error) = kill_file_capabilities(Host::Fd(fd), &stat) {
            return error;
        }
        attrs::record_mutation(Host::Fd(fd), stat, || guest.clone(), change)
            .map(|_| 0)
            .unwrap_or_else(|error| -(error as i64))
    })
}
pub fn truncate(a: [u64; 6]) -> i64 {
    truncate_as(a, &super::cred::current())
}
fn truncate_as(a: [u64; 6], id: &super::cred::Identity) -> i64 {
    if (a[1] as i64) < 0 {
        return -(EINVAL as i64);
    }
    let owned_path = match guest_cstr(a[0]) {
        Ok(bytes) => bytes,
        Err(error) => return -(error as i64),
    };
    let path = owned_path.as_slice();
    let resolved = match resolve_metadata(vfs::LINUX_AT_FDCWD, path, true, id) {
        Ok(value) => value,
        Err(error) => return error,
    };
    if let Some(route) = vfs::fuse_route(&resolved.guest) {
        if route.default_permissions {
            let stat = match super::fuse_client::stat(&route, None, None) {
                Ok(stat) => stat,
                Err(error) => return -(error as i64),
            };
            if !attrs::permits(&stat, 2, id, attrs::FS) {
                return -(crate::errno::EACCES as i64);
            }
        }
        return super::fuse_client::setattr(&route, None, None, None, None, None, Some(a[1]))
            .map(|_| 0)
            .unwrap_or_else(|error| -(error as i64));
    }
    let anchor = match metadata_anchor(&resolved, true, true) {
        Ok(fd) => fd,
        Err(error) => return error,
    };
    let host = Host::Fd(anchor.as_raw_fd());
    inode_mutation(host, &resolved.guest, true, |stat| {
        if stat.st_mode & libc::S_IFMT == libc::S_IFDIR {
            return -EISDIR;
        }
        if stat.st_mode & libc::S_IFMT != libc::S_IFREG {
            return -(EINVAL as i64);
        }
        if !attrs::permits(&stat, 2, id, attrs::FS) {
            return -(crate::errno::EACCES as i64);
        }
        if let Err(error) = super::fscrypt::open(&resolved) {
            return -(error as i64);
        }
        let result =
            errno::check(unsafe { libc::ftruncate(anchor.as_raw_fd(), a[1] as i64) } as i64);
        finish_truncate(result, host, &resolved.guest, stat, id)
    })
}
pub fn ftruncate(a: [u64; 6]) -> i64 {
    ftruncate_as(a, &super::cred::current())
}
fn ftruncate_as(a: [u64; 6], id: &super::cred::Identity) -> i64 {
    let pinned = match super::fdtab::pin_guest(a[0] as i32) {
        Ok(fd) => fd,
        Err(error) => return -(error as i64),
    };
    ftruncate_private(&pinned, a[1] as i64, id)
}
fn ftruncate_private(pinned: &super::fdtab::Pinned, len: i64, id: &super::cred::Identity) -> i64 {
    // `do_ftruncate`: a bpf object's anon inode is no regular file.
    if matches!(pinned.kind(), Some(super::fdtab::Kind::ProcMem(open)) if open.mode == 0)
        || matches!(pinned.kind(), Some(super::fdtab::Kind::Bpf(_)))
    {
        return -(EINVAL as i64);
    }
    let fd = pinned.descriptor().as_raw_fd();
    if super::fs::is_path_fd(fd) {
        return -(crate::errno::EBADF as i64);
    }
    if len < 0 {
        return -(EINVAL as i64);
    }
    if let Some(file) = super::fuse_client::get(fd) {
        if !matches!(file.flags & 3, 1 | 2) {
            return -(EINVAL as i64);
        }
        return super::fuse_client::set_size(&file, len as u64)
            .map(|_| 0)
            .unwrap_or_else(|error| -(error as i64));
    }
    if let Some(o) = memfd::native::get(fd) {
        return memfd::truncate(fd, len, o.key());
    }
    let guest = fd_guest(fd).unwrap_or_default();
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 {
        return -(errno::last() as i64);
    }
    if flags & libc::O_ACCMODE == libc::O_RDONLY
        || matches!(pinned.kind(),Some(super::fdtab::Kind::Regular(description))if !matches!(description.flags&3,1|2))
    {
        return -(EINVAL as i64);
    }
    inode_mutation(Host::Fd(fd), &guest, true, |stat| {
        if let Err(error) = writable_fd_metadata(fd, &stat) {
            return error;
        }
        let _admission = match mutation_admission(pinned) {
            Ok(value) => value,
            Err(error) => return -(error as i64),
        };
        let result = errno::check(unsafe { libc::ftruncate(fd, len) } as i64);
        finish_truncate(result, Host::Fd(fd), &guest, stat, id)
    })
}

fn finish_truncate(
    result: i64,
    host: Host,
    guest: &str,
    stat: &libc::stat,
    id: &super::cred::Identity,
) -> i64 {
    if result != 0 {
        return result;
    }
    if let Err(error) = kill_file_capabilities(host, stat) {
        return error;
    }
    // Without set-id bits there is no mode change to publish. In particular
    // do not invalidate every writer's cached mode for a plain size change.
    if id.cap_eff & (1 << 4) != 0 || stat.st_mode & 0o6000 == 0 {
        return 0;
    }
    let mut mode = stat.st_mode as u32 & 0o7777 & !(libc::S_ISUID as u32);
    if mode & 0o010 != 0 || stat.st_gid != id.gid[attrs::FS] && !id.groups.contains(&stat.st_gid) {
        mode &= !(libc::S_ISGID as u32);
    }
    attrs::record_mutation(
        host,
        stat,
        || guest.to_owned(),
        Attr {
            mode: Some(mode),
            ..Default::default()
        },
    )
    .map_or_else(|error| -(error as i64), |()| 0)
}

fn mutation_admission(
    pinned: &super::fdtab::Pinned,
) -> Result<Option<aim_storage::inode_lease::WriterLease>, crate::errno::Errno> {
    let Some(super::fdtab::Kind::Regular(description)) = pinned.kind() else {
        return Ok(None);
    };
    description.check_writer()?;
    description.mutation_lease(pinned.descriptor())
}

const FALLOC_FL_KEEP_SIZE: u64 = 1;
const FALLOC_FL_PUNCH_HOLE: u64 = 2;

pub fn fallocate(a: [u64; 6]) -> i64 {
    let pinned = match super::fdtab::pin_guest(a[0] as i32) {
        Ok(fd) => fd,
        Err(error) => return -(error as i64),
    };
    let (fd, mode, off, len) = (
        pinned.descriptor().as_raw_fd(),
        a[1],
        a[2] as i64,
        a[3] as i64,
    );
    if super::fs::is_path_fd(fd) {
        return -(crate::errno::EBADF as i64);
    }
    if let Some(file) = super::fuse_client::get(fd) {
        if off < 0 || len <= 0 {
            return -(EINVAL as i64);
        }
        return super::fuse_client::fallocate(&file, off as u64, len as u64, mode as u32)
            .map(|_| 0)
            .unwrap_or_else(|error| -(error as i64));
    }
    if off < 0 || len <= 0 {
        return -(EINVAL as i64);
    }
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 {
        return -(errno::last() as i64);
    }
    if flags & libc::O_ACCMODE == libc::O_RDONLY
        || matches!(pinned.kind(),Some(super::fdtab::Kind::Regular(description))if !matches!(description.flags&3,1|2))
        || matches!(pinned.kind(),Some(super::fdtab::Kind::ProcMem(open))if !matches!(open.mode,1|2))
    {
        return -(crate::errno::EBADF as i64);
    }
    if let Some(o) = memfd::native::get(fd) {
        if o.access() == 0 {
            return -(crate::errno::EBADF as i64);
        }
        let Some(end) = off.checked_add(len) else {
            return -EFBIG;
        };
        return match mode {
            0 | 1 | 3 => memfd::native::allocate(fd, &o, mode, off as u64, end as u64),
            _ => -EOPNOTSUPP,
        };
    }
    // `vfs_fallocate`: nor does it allocate.
    if matches!(pinned.kind(), Some(super::fdtab::Kind::Bpf(_))) {
        return -(crate::errno::ENODEV as i64);
    }
    let stat = match metadata_stat(Host::Fd(fd), &fd_guest(fd).unwrap_or_default(), true) {
        Ok(stat) => stat,
        Err(error) => return error,
    };
    if let Err(error) = writable_fd_metadata(fd, &stat) {
        return error;
    }
    let _admission = match mutation_admission(&pinned) {
        Ok(value) => value,
        Err(error) => return -(error as i64),
    };
    if off.checked_add(len).is_none() {
        return -EFBIG;
    }
    if super::proc_mem::is_mem(fd) {
        return -(crate::errno::EOPNOTSUPP as i64);
    }
    if mode == FALLOC_FL_PUNCH_HOLE | FALLOC_FL_KEEP_SIZE {
        if memfd::write_sealed(fd) {
            return -EPERM;
        }
        // Linux v6.12 ext4_punch_hole skips file_modified at/past EOF.
        if off < stat.st_size {
            let result = attrs::written(fd, 1);
            if result < 0 {
                return result;
            }
        }
        let ph = libc::fpunchhole_t {
            fp_flags: 0,
            reserved: 0,
            fp_offset: off,
            fp_length: len,
        };
        // SAFETY: F_PUNCHHOLE with a local struct.
        return errno::check(unsafe { libc::fcntl(fd, libc::F_PUNCHHOLE, &ph) } as i64);
    }
    if mode & !FALLOC_FL_KEEP_SIZE != 0 {
        return -EOPNOTSUPP;
    }
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: plain fstat.
    if unsafe { libc::fstat(fd, &mut st) } < 0 {
        return -(errno::last() as i64);
    }
    let end = off + len;
    if mode & FALLOC_FL_KEEP_SIZE == 0 && end > st.st_size && memfd::resize_sealed(fd, end as u64) {
        return -EPERM;
    }
    // ext4_fallocate calls file_modified even for KEEP_SIZE or an allocated range.
    let result = attrs::written(fd, 1);
    if result < 0 {
        return result;
    }
    // Linux reserves the blocks up to `end` or fails (ENOSPC, EOPNOTSUPP
    // where the filesystem cannot): reserve from the file's physical end,
    // what it has allocated, and report the reservation's failure.
    let allocated = st.st_blocks * 512;
    let mut fs = libc::fstore_t {
        fst_flags: libc::F_ALLOCATEALL,
        fst_posmode: libc::F_PEOFPOSMODE,
        fst_offset: 0,
        fst_length: (end - allocated).max(0),
        fst_bytesalloc: 0,
    };
    if fs.fst_length > 0 {
        match super::space::charge(fd, fs.fst_length as u64) {
            Ok(n) if n == fs.fst_length as u64 => {}
            Ok(_) => return -(ENOSPC as i64),
            Err(e) => return e,
        }
        // SAFETY: F_PREALLOCATE with a local fstore.
        if unsafe { libc::fcntl(fd, libc::F_PREALLOCATE, &mut fs) } < 0 {
            return -(errno::last() as i64);
        }
    }
    if mode & FALLOC_FL_KEEP_SIZE == 0 && end > st.st_size {
        // SAFETY: plain ftruncate.
        return errno::check(unsafe { libc::ftruncate(fd, end) } as i64);
    }
    0
}

/// fsync (82), fdatasync (83), syncfs (267).
pub fn fsync(a: [u64; 6]) -> i64 {
    let pinned = match super::fdtab::pin_guest(a[0] as i32) {
        Ok(fd) => fd,
        Err(error) => return -(error as i64),
    };
    fsync_private(&pinned)
}
fn fsync_private(pinned: &super::fdtab::Pinned) -> i64 {
    if super::proc_mem::is_mem(pinned.descriptor().as_raw_fd()) {
        return -(EINVAL as i64);
    }
    let fd = pinned.descriptor().as_raw_fd();
    if super::fs::is_path_fd(fd) {
        return -(crate::errno::EBADF as i64);
    }
    if super::fuse_device::is_device(fd) {
        return -(EINVAL as i64);
    }
    if let Some(file) = super::fuse_client::get(fd) {
        if let Err(error) = super::fuse_cache::flush_file(&file) {
            return -(error as i64);
        }
        return file
            .fsync(false)
            .map(|_| 0)
            .unwrap_or_else(|error| -(error as i64));
    }
    if super::proxy_file::is_proxy(fd) {
        return super::proxy_file::sync(fd);
    }
    // SAFETY: plain fsync.
    errno::check(unsafe { libc::fsync(fd) } as i64)
}

pub fn sync() -> i64 {
    // SAFETY: trivial.
    unsafe { libc::sync() };
    0
}

/// quotactl(2). Every filesystem here has its quotas turned off.
pub fn quotactl(a: [u64; 6]) -> i64 {
    let (cmd, kind) = (a[0] as u32 >> 8, a[0] as u32 & 0xff);
    if kind > 2 {
        return -(EINVAL as i64);
    }
    if a[1] == 0 {
        let sync = cmd == QUOTA_SYNC;
        return if sync { 0 } else { -(errno::ENODEV as i64) };
    }
    let special = match guest_cstr(a[1]) {
        Ok(path) => path,
        Err(error) => return -(error as i64),
    };
    match super::fs::stat_at(vfs::LINUX_AT_FDCWD, &special, 0) {
        Ok(st) if st.st_mode & libc::S_IFMT != libc::S_IFBLK => -(errno::ENOTBLK as i64),
        Ok(_) => quotas_off(cmd, kind, a[2] as u32, &super::cred::current()),
        Err(error) => error,
    }
}

const QUOTA_SYNC: u32 = 0x80_0001;
fn quotas_off(cmd: u32, kind: u32, who: u32, id: &super::cred::Identity) -> i64 {
    const ON: u32 = QUOTA_SYNC + 1;
    const OFF: u32 = QUOTA_SYNC + 2;
    const GET_FORMAT: u32 = QUOTA_SYNC + 3;
    const GET_INFO: u32 = QUOTA_SYNC + 4;
    const GET: u32 = QUOTA_SYNC + 6;
    const GET_NEXT: u32 = QUOTA_SYNC + 8;
    let open = match cmd {
        QUOTA_SYNC | GET_FORMAT | GET_INFO => true,
        GET if kind == 0 => id.uid[1] == who,
        GET if kind == 1 => id.gid[1] == who || id.groups.contains(&who),
        _ => false,
    };
    if !open && !id.capable(super::cred::CAP_SYS_ADMIN) {
        return -EPERM;
    }
    match cmd {
        QUOTA_SYNC | OFF => 0,
        ON => -(EINVAL as i64),
        GET_FORMAT..=GET_NEXT => -(errno::ESRCH as i64),
        _ => -(EINVAL as i64),
    }
}

/// sync_file_range: write-out of a range; a full fsync covers it.
pub fn sync_file_range(a: [u64; 6]) -> i64 {
    let pinned = match super::fdtab::pin_guest(a[0] as i32) {
        Ok(fd) => fd,
        Err(error) => return -(error as i64),
    };
    if matches!(pinned.kind(), Some(super::fdtab::Kind::Path(_))) {
        return -(crate::errno::EBADF as i64);
    }
    if a[3] & !7 != 0 || (a[1] as i64) < 0 || (a[2] as i64) < 0 {
        return -(EINVAL as i64);
    }
    fsync_private(&pinned)
}

const POSIX_FADV_WILLNEED: i32 = 3;
const POSIX_FADV_NOREUSE: i32 = 5;

/// The file type `fd` has for page cache advice. A FUSE file's is known
/// without asking its daemon.
fn advised_type(pinned: &super::fdtab::Pinned, fd: i32) -> Result<libc::mode_t, i64> {
    if let Some(file) = super::fuse_client::get(pinned.descriptor().as_raw_fd()) {
        return Ok(if file.directory {
            libc::S_IFDIR
        } else {
            libc::S_IFREG
        });
    }
    super::fs::stat_fd(fd).map(|stat| stat.st_mode & libc::S_IFMT)
}

/// `generic_fadvise`'s POSIX_FADV_WILLNEED, which does not report what the
/// read does. Only a file with a host file behind it has anything to read.
fn will_need(pinned: &super::fdtab::Pinned, offset: i64, len: i64) {
    let fd = pinned.descriptor().as_raw_fd();
    if !matches!(pinned.kind(), None | Some(super::fdtab::Kind::Regular(_)))
        || super::fuse_client::get(fd).is_some()
    {
        return;
    }
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: plain fstat.
    if unsafe { libc::fstat(fd, &mut st) } < 0 || st.st_mode & libc::S_IFMT != libc::S_IFREG {
        return;
    }
    // A length of 0 is up to the end of the file.
    let end = match len {
        0 => st.st_size,
        len => offset.saturating_add(len).min(st.st_size),
    };
    if (0..end).contains(&offset) {
        let _ = super::mem::advise(fd, offset as u64, (end - offset) as u64);
    }
}

pub fn fadvise64(a: [u64; 6]) -> i64 {
    let (fd, offset, len, advice) = (a[0] as i32, a[1] as i64, a[2] as i64, a[3] as i32);
    let pinned = match super::fdtab::pin_guest_io(fd) {
        Ok(pinned) => pinned,
        Err(error) => return -(error as i64),
    };
    if super::fs::is_path_fd(pinned.descriptor().as_raw_fd()) {
        return -(crate::errno::EBADF as i64);
    }
    // Darwin reports a kqueue, which epoll and a pidfd are, as a FIFO too.
    if pinned.kind().is_none() {
        match advised_type(&pinned, fd) {
            Ok(libc::S_IFIFO) => return -ESPIPE,
            Ok(_) => {}
            Err(error) => return error,
        }
    }
    if len < 0 || !(0..=POSIX_FADV_NOREUSE).contains(&advice) {
        return -(EINVAL as i64);
    }
    if advice == POSIX_FADV_WILLNEED {
        will_need(&pinned, offset, len);
    }
    0
}

pub fn readahead(a: [u64; 6]) -> i64 {
    let (fd, offset, len) = (a[0] as i32, a[1] as i64, a[2] as i64);
    let pinned = match super::fdtab::pin_guest_io(fd) {
        Ok(pinned) => pinned,
        Err(error) => return -(error as i64),
    };
    if super::fs::is_path_fd(pinned.descriptor().as_raw_fd()) {
        return -(crate::errno::EBADF as i64);
    }
    match super::fs::check_access(fd, false) {
        // A directory is open for reading, but is no regular file.
        Ok(()) | Err(crate::errno::EISDIR) => {}
        Err(error) => return -(error as i64),
    }
    match advised_type(&pinned, fd) {
        Ok(libc::S_IFREG | libc::S_IFBLK) if len >= 0 => {}
        Ok(_) => return -(EINVAL as i64),
        Err(error) => return error,
    }
    will_need(&pinned, offset, len);
    0
}

pub fn flock(a: [u64; 6]) -> i64 {
    let pinned = match super::fdtab::pin_guest(a[0] as i32) {
        Ok(fd) => fd,
        Err(error) => return -(error as i64),
    };
    if matches!(pinned.kind(), Some(super::fdtab::Kind::Path(_))) {
        return -(crate::errno::EBADF as i64);
    }
    errno::check(unsafe { libc::flock(pinned.descriptor().as_raw_fd(), a[1] as i32) } as i64)
}

const UTIME_NOW: i64 = (1 << 30) - 1;
const UTIME_OMIT: i64 = (1 << 30) - 2;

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
                    n => n,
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
mod tests {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    use super::*;
    use crate::sys::fs::{openat, stat_at};
    use crate::vfs::LINUX_AT_FDCWD;

    const AT: u64 = LINUX_AT_FDCWD as u64;

    fn c(path: &str) -> CString {
        CString::new(path).unwrap()
    }

    /// (uid, gid, mode) the guest's stat shows.
    fn owner(path: &str) -> (u32, u32, u32) {
        let st = stat_at(LINUX_AT_FDCWD, path.as_bytes(), AT_SYMLINK_NOFOLLOW).unwrap();
        (st.st_uid, st.st_gid, st.st_mode as u32 & 0o7777)
    }

    fn chown(path: &str, uid: u32, gid: u32) {
        let p = c(path);
        let flags = AT_SYMLINK_NOFOLLOW;
        let r = fchownat([AT, p.as_ptr() as u64, uid as u64, gid as u64, flags, 0]);
        assert_eq!(r, 0, "chown {path}");
    }

    fn chmod(path: &str, mode: u32) {
        let p = c(path);
        assert_eq!(fchmodat([AT, p.as_ptr() as u64, mode as u64, 0, 0, 0]), 0);
    }

    fn create(path: &str) {
        let p = c(path);
        let flags = 0o1 | 0o100 | 0o200 | 0o2000000; // O_WRONLY|O_CREAT|O_EXCL|O_CLOEXEC
        let fd = openat([AT, p.as_ptr() as u64, flags, 0o600, 0, 0]);
        assert!(fd >= 0, "create {path}: {fd}");
        // SAFETY: the fd just opened.
        assert_eq!(super::super::fs::close([fd as u64, 0, 0, 0, 0, 0]), 0);
    }

    /// A dropped metadata fd unhides its number before closing it, so a
    /// thread that hides the freed number at once keeps it hidden.
    #[test]
    fn dropping_a_metadata_fd_leaves_a_reused_number_hidden() {
        use super::super::fdtab;
        if fdtab::isolated_kernel_test(
            "sys::fsops::tests::dropping_a_metadata_fd_leaves_a_reused_number_hidden",
        ) {
            return;
        }
        let file = std::fs::File::open("/dev/null").unwrap();
        let source = file.as_raw_fd();
        let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let hiders = (0..4)
            .map(|_| {
                let done = done.clone();
                std::thread::spawn(move || {
                    let mut lost = 0;
                    while !done.load(std::sync::atomic::Ordering::Relaxed) {
                        // SAFETY: a copy of our own fd, closed here.
                        let fd = fdtab::hide(unsafe { libc::dup(source) });
                        for _ in 0..64 {
                            lost += usize::from(!fdtab::is_hidden(fd));
                        }
                        fdtab::unhide(fd);
                        unsafe { libc::close(fd) };
                    }
                    lost
                })
            })
            .collect::<Vec<_>>();
        for _ in 0..20_000 {
            // SAFETY: a copy of our own fd, which the MetadataFd owns.
            drop(private_metadata_fd(unsafe { libc::dup(source) }));
        }
        done.store(true, std::sync::atomic::Ordering::Relaxed);
        let lost = hiders
            .into_iter()
            .map(|hider| hider.join().unwrap())
            .sum::<usize>();
        assert_eq!(lost, 0);
    }

    #[test]
    fn character_path_metadata_never_opens_the_device_and_preserves_dac_and_exec() {
        if super::super::fdtab::isolated_kernel_test(
            "sys::fsops::tests::character_path_metadata_never_opens_the_device_and_preserves_dac_and_exec",
        ) {
            return;
        }
        let (_guard, _) = crate::vfs::test_view();
        let master = unsafe { libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC) };
        assert!(master >= 0);
        let master = unsafe { OwnedFd::from_raw_fd(master) };
        assert_eq!(unsafe { libc::grantpt(master.as_raw_fd()) }, 0);
        let mut name = [0u8; 128];
        assert_eq!(
            unsafe { libc::ioctl(master.as_raw_fd(), 0x4080_7453u64, name.as_mut_ptr()) },
            0
        );
        let host = std::ffi::CStr::from_bytes_until_nul(&name)
            .unwrap()
            .to_owned();
        let mut owner = super::super::cred::current();
        owner.uid = [2000; 4];
        owner.gid = [2000; 4];
        owner.cap_eff = 0;
        attrs::allocated_character(
            Host::Path(&host),
            Attr {
                uid: Some(2000),
                gid: Some(2000),
                mode: Some(0o600),
            },
        )
        .unwrap();
        let resolved = Resolved {
            host,
            guest: "/dev/pts/0".into(),
            area: vfs::Area::Writable,
            unlocked: false,
        };
        let fd = super::super::fdtab::PathDescription::open_character(
            &resolved,
            super::super::fs::O_PATH,
        )
        .unwrap();
        super::super::fdtab::publish_guest(fd).unwrap();
        let mut backing: libc::stat = unsafe { std::mem::zeroed() };
        assert_eq!(unsafe { libc::fstat(fd, &mut backing) }, 0);
        assert_eq!(backing.st_mode & libc::S_IFMT, libc::S_IFDIR);
        assert_eq!(
            super::super::fs::stat_fd_kernel(fd).unwrap().st_mode & libc::S_IFMT,
            libc::S_IFCHR
        );
        assert_eq!(chmod_fd(fd, 0o620, &owner, true), 0);
        assert_eq!(
            super::super::fs::stat_fd_kernel(fd).unwrap().st_mode & 0o7777,
            0o620
        );
        assert_eq!(
            fchown_fd_as([fd as u64, 2000, 2000, 0, 0, 0], &owner, true),
            0
        );
        let mut foreign = owner.clone();
        foreign.uid = [2001; 4];
        foreign.gid = [2001; 4];
        foreign.groups.clear();
        assert_eq!(chmod_fd(fd, 0o666, &foreign, true), -EPERM);
        assert_eq!(
            fchown_fd_as([fd as u64, 2001, 2001, 0, 0, 0], &foreign, true),
            -EPERM
        );
        assert_eq!(
            super::super::fs::fchdir([fd as u64, 0, 0, 0, 0, 0]),
            -(crate::errno::ENOTDIR as i64)
        );
        assert_eq!(
            super::super::fs::fcntl([fd as u64, 3, 0, 0, 0, 0]),
            super::super::fs::O_PATH as i64
        );
        // Exercise syscall dispatch without bionic's fchmod wrapper, which
        // retries EBADF by changing the inode through /proc/self/fd.
        let buffer = name.as_mut_ptr() as u64;
        let epfd = super::super::epoll::epoll_create1([0; 6]);
        assert!(epfd >= 0);
        let event = [1u64, 0];
        let reject_fd_ops = |fd: i32| {
            for (nr, args) in [
                (52, [fd as u64, 0o666, 0, 0, 0, 0]),
                (55, [fd as u64, 2001, 2001, 0, 0, 0]),
                (63, [fd as u64, buffer, 1, 0, 0, 0]),
                (64, [fd as u64, buffer, 1, 0, 0, 0]),
                (29, [fd as u64, 0x541b, buffer, 0, 0, 0]),
                (
                    7,
                    [fd as u64, c"user.test".as_ptr() as u64, buffer, 1, 0, 0],
                ),
                (
                    10,
                    [fd as u64, c"user.test".as_ptr() as u64, buffer, 1, 0, 0],
                ),
                (13, [fd as u64, buffer, 1, 0, 0, 0]),
                (16, [fd as u64, c"user.test".as_ptr() as u64, 0, 0, 0, 0]),
                (46, [fd as u64, 0, 0, 0, 0, 0]),
                (47, [fd as u64, 0, 0, 1, 0, 0]),
                (61, [fd as u64, buffer, 1, 0, 0, 0]),
                (62, [fd as u64, 0, 0, 0, 0, 0]),
                (82, [fd as u64, 0, 0, 0, 0, 0]),
                (83, [fd as u64, 0, 0, 0, 0, 0]),
                (84, [fd as u64, 0, 1, 0, 0, 0]),
                (267, [fd as u64, 0, 0, 0, 0, 0]),
                (32, [fd as u64, 2, 0, 0, 0, 0]),
                (88, [fd as u64, 0, 0, 0, 0, 0]),
                (21, [epfd as u64, 1, fd as u64, event.as_ptr() as u64, 0, 0]),
                (21, [fd as u64, 1, epfd as u64, event.as_ptr() as u64, 0, 0]),
            ] {
                let mut context: crate::context::GuestContext = unsafe { std::mem::zeroed() };
                context.x[..6].copy_from_slice(&args);
                context.x[8] = nr;
                super::super::dispatch(&mut context);
                assert_eq!(
                    context.x[0] as i64,
                    -(crate::errno::EBADF as i64),
                    "syscall {nr}"
                );
            }
        };
        reject_fd_ops(fd);
        let copy = super::super::fs::dup([fd as u64, 0, 0, 0, 0, 0]);
        assert!(copy >= 0);
        reject_fd_ops(copy as i32);
        assert_eq!(super::super::fs::close([copy as u64, 0, 0, 0, 0, 0]), 0);
        let text = super::super::fdtab::regular_exec_text().unwrap();
        let record = text
            .lines()
            .find(|line| line.starts_with(&format!("path\t{fd}\t")))
            .unwrap();
        super::super::fdtab::insert(
            fd,
            super::super::fdtab::Kind::Path(super::super::fdtab::PathDescription::new(
                super::super::fs::O_PATH,
            )),
        );
        super::super::fdtab::restore_regular_exec(record).unwrap();
        reject_fd_ops(fd);
        assert_eq!(
            super::super::fs::stat_fd_kernel(fd).unwrap().st_mode & 0o7777,
            0o620
        );
        assert_eq!(chmod_fd(fd, 0o600, &owner, true), 0);
        assert_eq!(super::super::fs::close([fd as u64, 0, 0, 0, 0, 0]), 0);
        assert_eq!(super::super::fs::close([epfd as u64, 0, 0, 0, 0, 0]), 0);
    }
    #[test]
    fn fd_metadata_pin_rejects_private_and_preserves_closed_inode() {
        // The test closes its descriptor and gives the number to another
        // file; in its own process no other test can take the vacant slot.
        if super::super::fdtab::isolated_kernel_test(
            "sys::fsops::tests::fd_metadata_pin_rejects_private_and_preserves_closed_inode",
        ) {
            return;
        }
        let (_guard, view) = crate::vfs::test_view();
        let first = view.join("data/pinned-original");
        let replacement = view.join("data/pinned-replacement");
        std::fs::write(&first, b"original").unwrap();
        std::fs::write(&replacement, b"replacement").unwrap();
        let source = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&first)
            .unwrap();
        let raw = source.as_raw_fd();
        assert_eq!(
            ftruncate([raw as u64, 3, 0, 0, 0, 0]),
            -(crate::errno::EBADF as i64)
        );
        super::super::fdtab::publish_guest(raw).unwrap();
        let pinned = super::super::fdtab::pin_guest(raw).unwrap();
        assert_eq!(
            fchmod([pinned.descriptor().as_raw_fd() as u64, 0o777, 0, 0, 0, 0]),
            -(crate::errno::EBADF as i64)
        );
        super::super::fdtab::withdraw_guest(raw).unwrap();
        drop(source);
        let foreign = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&replacement)
            .unwrap();
        if foreign.as_raw_fd() != raw {
            assert_eq!(unsafe { libc::dup2(foreign.as_raw_fd(), raw) }, raw);
        }
        assert_eq!(
            ftruncate_private(&pinned, 3, &super::super::cred::Identity::default()),
            0
        );
        assert_eq!(
            chmod_fd_private(
                &pinned,
                0o640,
                &super::super::cred::Identity::default(),
                false
            ),
            0
        );
        assert_eq!(std::fs::read(&first).unwrap(), b"ori");
        assert_eq!(std::fs::read(&replacement).unwrap(), b"replacement");
        assert_eq!(owner("/data/pinned-original").2, 0o640);
        if foreign.as_raw_fd() != raw {
            assert_eq!(unsafe { libc::close(raw) }, 0);
        }
        drop(foreign);
        drop(pinned);
    }

    #[test]
    fn fd_metadata_enabled_verity_rejects_truncate_and_allocation() {
        use std::os::fd::AsFd;
        let (_guard, view) = crate::vfs::test_view();
        let path = view.join("data/verity-metadata");
        let bytes = vec![0x5a; 8192];
        std::fs::write(&path, &bytes).unwrap();
        let readonly = std::fs::File::open(&path).unwrap();
        let store = std::sync::Arc::new(
            aim_storage::fsverity::Store::new(
                &view.join("verity-records"),
                &view.join("verity-leases"),
            )
            .unwrap(),
        );
        let admission = store.lock_inode(&readonly).unwrap();
        let guard = admission.begin_enable().unwrap();
        drop(admission);
        let prepared = guard
            .build(
                aim_storage::fsverity::BuildOptions::new(1, 4096, vec![], 4096, 4096).unwrap(),
                &[],
                || false,
            )
            .unwrap();
        guard.commit(prepared).unwrap();
        let writable = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        assert_eq!(
            super::super::regular_file::Description::new(writable.as_fd(), 2, store.clone())
                .err()
                .unwrap(),
            crate::errno::EPERM
        );
        drop(writable);
        let raw = readonly.as_raw_fd();
        let description =
            super::super::regular_file::Description::new(readonly.as_fd(), 0, store).unwrap();
        super::super::fdtab::insert(raw, super::super::fdtab::Kind::Regular(description));
        super::super::fdtab::publish_guest(raw).unwrap();
        assert_eq!(ftruncate([raw as u64, 1, 0, 0, 0, 0]), -(EINVAL as i64));
        assert_eq!(
            fallocate([raw as u64, 0, 0, 16384, 0, 0]),
            -(crate::errno::EBADF as i64)
        );
        assert_eq!(std::fs::read(path).unwrap(), bytes);
        super::super::fdtab::withdraw_guest(raw).unwrap();
        super::super::fdtab::on_close(raw);
        drop(readonly);
    }

    #[test]
    fn mapped_metadata_memfd_and_unmapped_fd_resize_real_shared_memory() {
        let (_guard, _view) = crate::vfs::test_view();
        assert!(attrs::recording());
        let fd = memfd::memfd_create([c"metadata-anonymous".as_ptr() as u64, 3, 0, 0, 0, 0]);
        assert!(fd >= 0);
        assert!(memfd::key(fd as i32).is_some());
        assert_eq!(ftruncate([fd as u64, 16384, 0, 0, 0, 0]), 0);
        let address = super::super::mem::mmap([0, 16384, 3, 1, fd as u64, 0]);
        assert!(address > 0, "actual shared mmap: {address}");
        unsafe { (address as *mut u8).write(0x5a) };
        let mut byte = 0u8;
        assert_eq!(
            super::super::fs::pread64([fd as u64, &raw mut byte as u64, 1, 0, 0, 0]),
            1
        );
        assert_eq!(byte, 0x5a);
        let context: crate::context::GuestContext = unsafe { std::mem::zeroed() };
        assert_eq!(
            super::super::mem::munmap(&context, [address as u64, 16384, 0, 0, 0, 0]),
            0
        );
        assert_eq!(super::super::fs::close([fd as u64, 0, 0, 0, 0, 0]), 0);
        let path =
            std::env::temp_dir().join(format!("aim-unmapped-metadata-{}", std::process::id()));
        let ordinary = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&path)
            .unwrap();
        use std::os::fd::AsRawFd;
        assert!(vfs::guest_path_of_host(&path).is_none());
        super::super::fdtab::publish_guest(ordinary.as_raw_fd()).unwrap();
        assert_eq!(ftruncate([ordinary.as_raw_fd() as u64, 37, 0, 0, 0, 0]), 0);
        assert_eq!(ordinary.metadata().unwrap().len(), 37);
        super::super::fdtab::withdraw_guest(ordinary.as_raw_fd()).unwrap();
        drop(ordinary);
        std::fs::remove_file(path).unwrap();
        let image_path = _view.join("root/system/metadata-readonly-fixture");
        std::fs::create_dir_all(image_path.parent().unwrap()).unwrap();
        let image = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&image_path)
            .unwrap();
        assert_eq!(
            vfs::lookup(&vfs::guest_path_of_host(&image_path.canonicalize().unwrap()).unwrap()).1,
            vfs::Area::Image
        );
        super::super::fdtab::publish_guest(image.as_raw_fd()).unwrap();
        assert_eq!(
            ftruncate([image.as_raw_fd() as u64, 37, 0, 0, 0, 0]),
            -(crate::errno::EROFS as i64)
        );
        assert_eq!(image.metadata().unwrap().len(), 0);
        // As on a read-only mount (#310): refused before the host file.
        use std::os::unix::fs::PermissionsExt;
        let mode = image.metadata().unwrap().permissions().mode();
        assert_eq!(
            fchmod([image.as_raw_fd() as u64, 0o600, 0, 0, 0, 0]),
            -(crate::errno::EROFS as i64)
        );
        assert_eq!(image.metadata().unwrap().permissions().mode(), mode);
        super::super::fdtab::withdraw_guest(image.as_raw_fd()).unwrap();
        drop(image);
        std::fs::remove_file(image_path).unwrap();
    }

    #[test]
    fn directory_nofollow_chown_preserves_current_owner_without_capabilities() {
        let (_guard, view) = crate::vfs::test_view();
        let host = view.join("data/nofollow-chown");
        std::fs::create_dir_all(&host).unwrap();
        let path = c("/data/nofollow-chown/.");
        let inode = CString::new(host.as_os_str().as_encoded_bytes()).unwrap();
        attrs::record_checked(
            Host::Path(&inode),
            || "/data/nofollow-chown".into(),
            Attr {
                uid: Some(1000),
                gid: Some(1000),
                mode: Some(0o775),
            },
        )
        .unwrap();
        let mut system = super::super::cred::Identity::default();
        system.uid = [1000; 4];
        system.gid = [1000; 4];
        system.cap_eff = 0;
        assert_eq!(
            fchownat_as(
                [AT, path.as_ptr() as u64, 1000, 1000, AT_SYMLINK_NOFOLLOW, 0],
                &system
            ),
            0
        );
        assert_eq!(owner("/data/nofollow-chown"), (1000, 1000, 0o775));
        std::fs::remove_dir_all(host).unwrap();
    }

    #[test]
    fn mapped_cgroup_directory_dot_metadata_preserves_real_inode() {
        // A closed descriptor's /proc/self/fd entry is asserted gone, which
        // a test opening descriptors on another thread can refill at once.
        if super::super::fdtab::isolated_kernel_test(
            "sys::fsops::tests::mapped_cgroup_directory_dot_metadata_preserves_real_inode",
        ) {
            return;
        }
        let (_guard, view) = crate::vfs::test_view();
        let host = view.join("run/cgroup-dot");
        std::fs::create_dir_all(host.join("system/uid_1000")).unwrap();
        let host = host.canonicalize().unwrap();
        vfs::add_mount(
            "/sys/fs/cgroup",
            host.clone(),
            vfs::Area::Writable,
            "none",
            "cgroup2",
        )
        .unwrap();
        let proc_host = view.join("run/proc-dot");
        std::fs::create_dir_all(&proc_host).unwrap();
        vfs::add_mount(
            "/proc",
            proc_host.canonicalize().unwrap(),
            vfs::Area::Kernfs,
            "proc",
            "proc",
        )
        .unwrap();
        let path = c("/sys/fs/cgroup/system/uid_1000/.");
        let id = super::super::cred::Identity::default();
        let resolved = resolve_metadata(vfs::LINUX_AT_FDCWD, path.as_bytes(), true, &id).unwrap();
        let anchor = metadata_anchor(&resolved, true, false).unwrap();
        assert_eq!(
            fchmodat_as([AT, path.as_ptr() as u64, 0o750, 0, 0, 0], &id),
            0
        );
        let directory =
            CString::new(host.join("system/uid_1000").as_os_str().as_encoded_bytes()).unwrap();
        let fd = unsafe { libc::open(directory.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY) };
        assert!(fd >= 0);
        super::super::fdtab::publish_guest(fd).unwrap();
        assert_eq!(
            fchmodat_as([fd as u64, c".".as_ptr() as u64, 0o755, 0, 0, 0], &id),
            0
        );
        assert_eq!(super::super::fs::close([fd as u64, 0, 0, 0, 0, 0]), 0);
        let path_fd =
            super::super::fs::openat([AT, path.as_ptr() as u64, 0o10000000 | 0o100000, 0, 0, 0]);
        assert!(path_fd >= 0);
        assert_eq!(
            fchmod_as([path_fd as u64, 0o750, 0, 0, 0, 0], &id),
            -(crate::errno::EBADF as i64)
        );
        let magic = c(&format!("/proc/self/fd/{path_fd}"));
        let proc_resolved =
            resolve_metadata(vfs::LINUX_AT_FDCWD, magic.as_bytes(), true, &id).unwrap();
        assert!(
            matches!(metadata_anchor(&proc_resolved, true, false), Err(error) if error == -(ENOENT as i64))
        );
        assert_eq!(
            fchmodat_as([AT, magic.as_ptr() as u64, 0o750, 0, 0, 0], &id),
            0
        );
        attrs::record_checked(
            Host::Fd(path_fd as i32),
            || path.to_str().unwrap().into(),
            Attr {
                uid: Some(1000),
                gid: Some(1000),
                mode: Some(0o750),
            },
        )
        .unwrap();
        let mut system = id.clone();
        system.uid = [1000; 4];
        system.gid = [1000; 4];
        system.cap_eff = 0;
        let mut foreign = system.clone();
        foreign.uid = [2000; 4];
        assert_eq!(
            fchmodat_as([AT, magic.as_ptr() as u64, 0o777, 0, 0, 0], &foreign),
            -EPERM
        );
        std::fs::rename(host.join("system/uid_1000"), host.join("system/retained")).unwrap();
        std::fs::create_dir(host.join("system/uid_1000")).unwrap();
        assert_eq!(
            fchmodat_as([AT, magic.as_ptr() as u64, 0o711, 0, 0, 0], &system),
            0
        );
        let mut stat: libc::stat = unsafe { std::mem::zeroed() };
        assert_eq!(unsafe { libc::fstat(path_fd as i32, &mut stat) }, 0);
        attrs::apply(
            Host::Fd(path_fd as i32),
            || path.to_str().unwrap().into(),
            &mut stat,
        );
        assert_eq!(stat.st_mode & 0o7777, 0o711);
        let hidden = c(&format!("/proc/self/fd/{}", anchor.as_raw_fd()));
        assert_eq!(
            fchmodat_as([AT, hidden.as_ptr() as u64, 0o777, 0, 0, 0], &id),
            -(ENOENT as i64)
        );
        assert_eq!(super::super::fs::close([path_fd as u64, 0, 0, 0, 0, 0]), 0);
        assert_eq!(
            fchmodat_as([AT, magic.as_ptr() as u64, 0o777, 0, 0, 0], &id),
            -(ENOENT as i64)
        );
        std::os::unix::fs::symlink("retained", host.join("system/link")).unwrap();
        let link = c("/sys/fs/cgroup/system/link");
        let link_fd =
            super::super::fs::openat([AT, link.as_ptr() as u64, 0o10000000 | 0o100000, 0, 0, 0]);
        assert!(link_fd >= 0);
        let magic = c(&format!("/proc/self/fd/{link_fd}"));
        assert_eq!(
            fchmodat_as([AT, magic.as_ptr() as u64, 0o777, 0, 0, 0], &id),
            -(crate::errno::ELOOP as i64)
        );
        assert_eq!(super::super::fs::close([link_fd as u64, 0, 0, 0, 0, 0]), 0);
        drop(anchor);
        assert!(vfs::remove_mount("/sys/fs/cgroup").unwrap());
        assert!(vfs::remove_mount("/proc").unwrap());
        std::fs::remove_dir_all(proc_host).unwrap();
        std::fs::remove_dir_all(host).unwrap();
    }

    #[test]
    fn metadata_anchor_preserves_inode_after_path_swap_and_hides_internal_fds() {
        let (_guard, view) = crate::vfs::test_view();
        let base = format!("/data/metadata-anchor-{}", std::process::id());
        let directory = view.join("data").join(base.trim_start_matches("/data/"));
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::write(directory.join("owned"), b"owned").unwrap();
        std::fs::write(directory.join("foreign"), b"foreign").unwrap();
        let record = |name: &str, uid| {
            let path = c(directory.join(name).to_str().unwrap());
            attrs::record_checked(
                Host::Path(&path),
                || format!("{base}/{name}"),
                Attr {
                    uid: Some(uid),
                    gid: Some(uid),
                    mode: Some(0o600),
                },
            )
            .unwrap();
        };
        record("", 0);
        let path = c(directory.to_str().unwrap());
        attrs::record_checked(
            Host::Path(&path),
            || base.clone(),
            Attr {
                mode: Some(0o777),
                ..Default::default()
            },
        )
        .unwrap();
        record("owned", 2000);
        record("foreign", 5000);
        let mut id = super::super::cred::Identity::default();
        id.uid = [2000; 4];
        id.gid = [2000; 4];
        id.cap_eff = 0;
        let resolved = resolve_metadata(
            LINUX_AT_FDCWD,
            format!("{base}/owned").as_bytes(),
            true,
            &id,
        )
        .unwrap();
        let anchor = metadata_anchor(&resolved, true, false).unwrap();
        let raw = anchor.as_raw_fd();
        assert!(super::super::fdtab::is_hidden(raw));
        std::fs::rename(directory.join("owned"), directory.join("old-inode")).unwrap();
        std::fs::rename(directory.join("foreign"), directory.join("owned")).unwrap();
        let root = super::super::cred::Identity::default();
        assert_eq!(
            fchmod_as([raw as u64, 0o777, 0, 0, 0, 0], &root),
            -(crate::errno::EBADF as i64)
        );
        assert_eq!(
            fchown_as([raw as u64, 0, 0, 0, 0, 0], &root),
            -(crate::errno::EBADF as i64)
        );
        assert_eq!(
            ftruncate_as([raw as u64, 0, 0, 0, 0, 0], &root),
            -(crate::errno::EBADF as i64)
        );
        assert_eq!(
            fsync([raw as u64, 0, 0, 0, 0, 0]),
            -(crate::errno::EBADF as i64)
        );
        assert_eq!(
            fallocate([raw as u64, 0, 0, 1, 0, 0]),
            -(crate::errno::EBADF as i64)
        );
        assert_eq!(
            fchownat_as(
                [raw as u64, c"".as_ptr() as u64, 0, 0, AT_EMPTY_PATH, 0],
                &root
            ),
            -(crate::errno::EBADF as i64)
        );
        assert_eq!(
            fchmodat_as(
                [raw as u64, c"entry".as_ptr() as u64, 0o777, 0, 0, 0],
                &root
            ),
            -(crate::errno::EBADF as i64)
        );
        let host = Host::Fd(raw);
        assert_eq!(
            inode_mutation(host, &resolved.guest, true, |stat| {
                let mode = match chmod_mode(stat, 0o640, &id) {
                    Ok(mode) => mode,
                    Err(error) => return error,
                };
                if unsafe { libc::fchmod(raw, host_mode(mode, stat.st_mode)) } < 0 {
                    return -(errno::last() as i64);
                }
                attrs::record_mutation(
                    host,
                    stat,
                    || resolved.guest.clone(),
                    Attr {
                        mode: Some(mode),
                        ..Default::default()
                    },
                )
                .map(|_| 0)
                .unwrap_or_else(|error| -(error as i64))
            }),
            0
        );
        assert_eq!(owner(&format!("{base}/old-inode")), (2000, 2000, 0o640));
        assert_eq!(owner(&format!("{base}/owned")), (5000, 5000, 0o600));
        drop(anchor);
        assert!(!super::super::fdtab::is_hidden(raw));
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn metadata_dac_checks_real_inode_owner_groups_caps_search_and_open_fd_rights() {
        use std::os::fd::AsRawFd;
        let (_guard, view) = crate::vfs::test_view();
        let base = format!("/data/metadata-dac-{}", std::process::id());
        let host = view.join("data").join(base.trim_start_matches("/data/"));
        std::fs::create_dir_all(host.join("private")).unwrap();
        std::fs::write(host.join("file"), b"0123456789").unwrap();
        std::fs::write(host.join("private/file"), b"private").unwrap();
        let record = |suffix: &str, uid, gid, mode| {
            let path = CString::new(host.join(suffix).as_os_str().as_encoded_bytes()).unwrap();
            attrs::record_checked(
                Host::Path(&path),
                || format!("{base}/{suffix}"),
                Attr {
                    uid: Some(uid),
                    gid: Some(gid),
                    mode: Some(mode),
                },
            )
            .unwrap();
        };
        record("", 0, 0, 0o777);
        record("private", 3000, 3000, 0o700);
        record("private/file", 2000, 2100, 0o666);
        record("file", 2000, 2100, 0o660);
        let mut owner_id = super::super::cred::Identity::default();
        owner_id.uid = [2000; 4];
        owner_id.gid = [2000; 4];
        owner_id.cap_eff = 0;
        let mut foreign = owner_id.clone();
        foreign.uid = [4000; 4];
        foreign.gid = [4000; 4];
        let file = c(&format!("{base}/file"));
        let private = c(&format!("{base}/private/file"));
        let chmod = |path: &CString, mode, id: &super::super::cred::Identity| {
            fchmodat_as([AT, path.as_ptr() as u64, mode, 0, 0, 0], id)
        };
        assert_eq!(chmod(&file, 0o777, &foreign), -EPERM);
        assert_eq!(owner(&format!("{base}/file")), (2000, 2100, 0o660));
        let mut fs_owner = foreign.clone();
        fs_owner.uid[attrs::FS] = 2000;
        assert_eq!(chmod(&file, 0o660, &fs_owner), 0);
        let mut root_without_caps = foreign.clone();
        root_without_caps.uid = [0; 4];
        assert_eq!(chmod(&file, 0o777, &root_without_caps), -EPERM);
        assert_eq!(
            chmod(&private, 0o777, &owner_id),
            -(crate::errno::EACCES as i64)
        );
        assert_eq!(chmod(&file, 0o6760, &owner_id), 0);
        assert_eq!(owner(&format!("{base}/file")).2, 0o4760);
        owner_id.groups = vec![2100];
        assert_eq!(chmod(&file, 0o2760, &owner_id), 0);
        assert_eq!(owner(&format!("{base}/file")).2, 0o2760);
        let mut privileged = foreign.clone();
        privileged.cap_eff = 1 << 3;
        assert_eq!(chmod(&file, 0o660, &privileged), 0);
        let chown = |uid, gid, id: &super::super::cred::Identity| {
            fchownat_as([AT, file.as_ptr() as u64, uid, gid, 0, 0], id)
        };
        assert_eq!(chown(4000, u32::MAX as u64, &owner_id), -EPERM);
        assert_eq!(chown(u32::MAX as u64, 2300, &owner_id), -EPERM);
        owner_id.groups.push(2300);
        assert_eq!(chown(u32::MAX as u64, 2300, &owner_id), 0);
        assert_eq!(owner(&format!("{base}/file")).1, 2300);
        assert_eq!(chown(2000, 2300, &foreign), -EPERM);
        privileged.cap_eff = 1;
        assert_eq!(chown(5000, 5100, &privileged), 0);
        assert_eq!(owner(&format!("{base}/file")).0, 5000);
        assert_eq!(
            truncate_as([file.as_ptr() as u64, 3, 0, 0, 0, 0], &foreign),
            -(crate::errno::EACCES as i64)
        );
        assert_eq!(std::fs::metadata(host.join("file")).unwrap().len(), 10);
        foreign.groups = vec![5100];
        assert_eq!(
            truncate_as([file.as_ptr() as u64, 3, 0, 0, 0, 0], &foreign),
            0
        );
        let rw = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(host.join("file"))
            .unwrap();
        let ro = std::fs::File::open(host.join("file")).unwrap();
        super::super::fdtab::publish_guest(rw.as_raw_fd()).unwrap();
        super::super::fdtab::publish_guest(ro.as_raw_fd()).unwrap();
        record("file", 5000, 5100, 0o000);
        foreign.groups.clear();
        assert_eq!(
            fchmod_as([rw.as_raw_fd() as u64, 0o777, 0, 0, 0, 0], &foreign),
            -EPERM
        );
        assert_eq!(
            fchown_as(
                [rw.as_raw_fd() as u64, 4000, u32::MAX as u64, 0, 0, 0],
                &foreign
            ),
            -EPERM
        );
        assert_eq!(
            truncate_as([file.as_ptr() as u64, 2, 0, 0, 0, 0], &foreign),
            -(crate::errno::EACCES as i64)
        );
        assert_eq!(
            ftruncate_as([rw.as_raw_fd() as u64, 2, 0, 0, 0, 0], &foreign),
            0
        );
        assert_eq!(std::fs::metadata(host.join("file")).unwrap().len(), 2);
        assert_eq!(
            ftruncate_as([ro.as_raw_fd() as u64, 0, 0, 0, 0, 0], &foreign),
            -(EINVAL as i64)
        );
        privileged.cap_eff = 1 << 3;
        assert_eq!(
            fchmod_as([ro.as_raw_fd() as u64, 0o640, 0, 0, 0, 0], &privileged),
            0
        );
        let path_fd = openat([AT, file.as_ptr() as u64, 0o10000000, 0, 0, 0]);
        assert!(path_fd >= 0);
        assert_eq!(
            fchown_as(
                [path_fd as u64, 5000, u32::MAX as u64, 0, 0, 0],
                &privileged
            ),
            -(crate::errno::EBADF as i64)
        );
        let mut current_owner = owner_id.clone();
        current_owner.uid = [5000; 4];
        assert_eq!(
            fchownat_as(
                [
                    path_fd as u64,
                    c"".as_ptr() as u64,
                    5000,
                    u32::MAX as u64,
                    AT_EMPTY_PATH,
                    0
                ],
                &current_owner
            ),
            0
        );
        assert_eq!(super::super::fs::close([path_fd as u64, 0, 0, 0, 0, 0]), 0);
        let cap_name = c"dev.aim.xattr.security.capability";
        let caps = [
            0x01u8, 0, 0, 0x02, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
        ];
        assert_eq!(
            unsafe {
                libc::fsetxattr(
                    rw.as_raw_fd(),
                    cap_name.as_ptr(),
                    caps.as_ptr().cast(),
                    caps.len(),
                    0,
                    0,
                )
            },
            0
        );
        assert_eq!(
            fchown_as(
                [rw.as_raw_fd() as u64, 5000, u32::MAX as u64, 0, 0, 0],
                &current_owner
            ),
            0
        );
        assert_eq!(
            unsafe {
                libc::fgetxattr(
                    rw.as_raw_fd(),
                    cap_name.as_ptr(),
                    std::ptr::null_mut(),
                    0,
                    0,
                    0,
                )
            },
            -1
        );
        assert_eq!(errno::last() as i64, ENODATA);
        record("file", 5000, 5100, 0o6750);
        assert_eq!(
            unsafe {
                libc::fsetxattr(
                    rw.as_raw_fd(),
                    cap_name.as_ptr(),
                    caps.as_ptr().cast(),
                    caps.len(),
                    0,
                    0,
                )
            },
            0
        );
        let mut keep_setid = foreign.clone();
        keep_setid.cap_eff = 1 << 4;
        assert_eq!(
            ftruncate_as([rw.as_raw_fd() as u64, 1, 0, 0, 0, 0], &keep_setid),
            0
        );
        assert_eq!(owner(&format!("{base}/file")).2, 0o6750);
        assert_eq!(
            unsafe {
                libc::fgetxattr(
                    rw.as_raw_fd(),
                    cap_name.as_ptr(),
                    std::ptr::null_mut(),
                    0,
                    0,
                    0,
                )
            },
            -1
        );
        assert_eq!(errno::last() as i64, ENODATA);
        assert_eq!(
            fchmod_as([u64::MAX, 0, 0, 0, 0, 0], &foreign),
            -(crate::errno::EBADF as i64)
        );
        assert_eq!(
            fchownat_as([AT, file.as_ptr() as u64, 0, 0, 0x8000, 0], &foreign),
            -(EINVAL as i64)
        );
        let mut root = super::super::cred::Identity::default();
        root.uid = [0; 4];
        assert_eq!(chmod(&file, 0o640, &root), 0);
        super::super::fdtab::withdraw_guest(rw.as_raw_fd()).unwrap();
        super::super::fdtab::on_close(rw.as_raw_fd());
        super::super::fdtab::withdraw_guest(ro.as_raw_fd()).unwrap();
        super::super::fdtab::on_close(ro.as_raw_fd());
        drop(rw);
        drop(ro);
        std::fs::remove_dir_all(host).unwrap();
    }

    #[test]
    fn recorded_setgid_parent_survives_atomic_replacement_and_nested_creation() {
        let (_view, _) = vfs::test_view();
        let base = format!("/data/setgid-creation-{}", std::process::id());
        let parent = c(&base);
        assert_eq!(mkdirat([AT, parent.as_ptr() as u64, 0o750, 0, 0, 0]), 0);
        let (uid, gid) = attrs::ids(attrs::FS);
        let inherited = if gid == 2000 { 2001 } else { 2000 };
        chown(&base, uid, inherited);
        chmod(&base, 0o2750);
        let target = format!("{base}/atomic.state");
        let temporary = format!("{target}.new");
        for _ in 0..3 {
            create(&temporary);
            chmod(&temporary, 0o640);
            let source = c(&temporary);
            let destination = c(&target);
            assert_eq!(
                renameat2([
                    AT,
                    source.as_ptr() as u64,
                    AT,
                    destination.as_ptr() as u64,
                    0,
                    0
                ]),
                0
            );
            assert_eq!(owner(&target), (uid, inherited, 0o640));
        }
        // Reopening an existing inode must not reassign the creator's fs gid.
        chown(&target, uid, 2010);
        let destination = c(&target);
        let fd = openat([AT, destination.as_ptr() as u64, 0o1 | 0o100, 0o600, 0, 0]);
        assert!(fd >= 0);
        assert_eq!(super::super::fs::close([fd as u64, 0, 0, 0, 0, 0]), 0);
        assert_eq!(owner(&target).1, 2010);
        let nested = format!("{base}/nested");
        let child = c(&nested);
        assert_eq!(mkdirat([AT, child.as_ptr() as u64, 0o700, 0, 0, 0]), 0);
        assert_eq!(owner(&nested), (uid, inherited, 0o2700));
        create(&format!("{nested}/file"));
        assert_eq!(owner(&format!("{nested}/file")).1, inherited);
        // A directory fd and a followed symlink select the same real parent.
        let directory = openat([AT, parent.as_ptr() as u64, 0o200000, 0, 0, 0]);
        assert!(directory >= 0);
        let name = c("relative");
        let fd = openat([
            directory as u64,
            name.as_ptr() as u64,
            0o1 | 0o100 | 0o200,
            0o600,
            0,
            0,
        ]);
        assert!(fd >= 0);
        // Closed through the layer, which forgets their descriptions: a raw
        // close would leave them for another test's descriptor of the
        // same number (#2113).
        assert_eq!(super::super::fs::close([fd as u64, 0, 0, 0, 0, 0]), 0);
        assert_eq!(
            super::super::fs::close([directory as u64, 0, 0, 0, 0, 0]),
            0
        );
        assert_eq!(owner(&format!("{base}/relative")).1, inherited);
        let alias = format!("{base}-symlink");
        let alias_name = c(&alias);
        assert_eq!(
            symlinkat([
                parent.as_ptr() as u64,
                AT,
                alias_name.as_ptr() as u64,
                0,
                0,
                0
            ]),
            0
        );
        let linked = c(&format!("{alias}/linked-dir"));
        assert_eq!(mkdirat([AT, linked.as_ptr() as u64, 0o700, 0, 0, 0]), 0);
        assert_eq!(
            owner(&format!("{base}/linked-dir")),
            (uid, inherited, 0o2700)
        );
        create(&format!("{alias}/through-link"));
        assert_eq!(owner(&format!("{base}/through-link")).1, inherited);
        // Non-setgid parent creation continues to use the creator's fs gid.
        chmod(&base, 0o750);
        create(&format!("{base}/ordinary"));
        assert_eq!(owner(&format!("{base}/ordinary")).1, gid);
        let resolved = vfs::resolve(LINUX_AT_FDCWD, base.as_bytes(), true).unwrap();
        let bind_alias = format!("{base}-bind");
        vfs::add_mount(
            &bind_alias,
            std::path::PathBuf::from(std::ffi::OsStr::from_bytes(resolved.host.as_bytes())),
            resolved.area,
            &base,
            "bind",
        )
        .unwrap();
        chmod(&base, 0o2750);
        let bound = c(&format!("{bind_alias}/bound-dir"));
        assert_eq!(mkdirat([AT, bound.as_ptr() as u64, 0o700, 0, 0, 0]), 0);
        assert_eq!(
            owner(&format!("{base}/bound-dir")),
            (uid, inherited, 0o2700)
        );
        create(&format!("{bind_alias}/through-bind"));
        assert_eq!(owner(&format!("{base}/through-bind")).1, inherited);
        assert!(vfs::remove_mount(&bind_alias).unwrap());
        let resolved_alias = vfs::resolve(LINUX_AT_FDCWD, alias.as_bytes(), false).unwrap();
        std::fs::remove_file(std::path::Path::new(std::ffi::OsStr::from_bytes(
            resolved_alias.host.as_bytes(),
        )))
        .unwrap();
        std::fs::remove_dir_all(std::path::Path::new(std::ffi::OsStr::from_bytes(
            resolved.host.as_bytes(),
        )))
        .unwrap();
    }

    #[test]
    fn owners_live_on_the_inode() {
        let (_view, dir) = vfs::test_view();
        let base = format!("/data/attrs-{}", std::process::id());
        let p = c(&base);
        assert_eq!(mkdirat([AT, p.as_ptr() as u64, 0o771, 0, 0, 0]), 0);
        chown(&base, 1000, 1000);
        chmod(&base, 0o771);
        assert_eq!(owner(&base), (1000, 1000, 0o771));

        // Created files belong to the creator (root here) until chowned.
        let (a, b) = (format!("{base}/a"), format!("{base}/b"));
        create(&a);
        assert_eq!(owner(&a).0, 0);
        chown(&a, 10123, 10123);
        chmod(&a, 0o640);
        assert_eq!(owner(&a), (10123, 10123, 0o640));
        create(&b);
        chown(&b, 2000, 2001);

        // A rename, an exchange and a hard link keep each inode's owner.
        let moved = c(&format!("{base}/moved"));
        let pa = c(&a);
        assert_eq!(
            renameat2([AT, pa.as_ptr() as u64, AT, moved.as_ptr() as u64, 0, 0]),
            0
        );
        assert_eq!(owner(&format!("{base}/moved")), (10123, 10123, 0o640));
        let pb = c(&b);
        let swap = [AT, pb.as_ptr() as u64, AT, moved.as_ptr() as u64, 2, 0];
        assert_eq!(renameat2(swap), 0);
        assert_eq!(owner(&b), (10123, 10123, 0o640));
        assert_eq!(owner(&format!("{base}/moved")).0, 2000);
        let link = c(&format!("{base}/link"));
        assert_eq!(
            linkat([AT, pb.as_ptr() as u64, AT, link.as_ptr() as u64, 0, 0]),
            0
        );
        assert_eq!(owner(&format!("{base}/link")), (10123, 10123, 0o640));

        // A file created read-only gets its owner too.
        let ro = c(&format!("{base}/ro"));
        let fd = crate::sys::fs::openat([AT, ro.as_ptr() as u64, 0o100 | 0o200, 0o444, 0, 0]);
        assert!(fd >= 0);
        // SAFETY: the fd just opened.
        assert_eq!(super::super::fs::close([fd as u64, 0, 0, 0, 0, 0]), 0);
        chown(&format!("{base}/ro"), 1013, 1013);
        assert_eq!(owner(&format!("{base}/ro")), (1013, 1013, 0o444));

        // A FIFO and a symlink carry their own owner.
        let fifo = c(&format!("{base}/fifo"));
        assert_eq!(
            mknodat([
                AT,
                fifo.as_ptr() as u64,
                libc::S_IFIFO as u64 | 0o600,
                0,
                0,
                0
            ]),
            0
        );
        chown(&format!("{base}/fifo"), 1036, 1036);
        assert_eq!(owner(&format!("{base}/fifo")).0, 1036);
        let sym = c(&format!("{base}/sym"));
        let target = c("b");
        assert_eq!(
            symlinkat([target.as_ptr() as u64, AT, sym.as_ptr() as u64, 0, 0, 0]),
            0
        );
        chown(&format!("{base}/sym"), 1001, 1001);
        assert_eq!(owner(&format!("{base}/sym")).0, 1001);
        assert_eq!(owner(&b).0, 10123);

        assert!(!dir.join("run/fs-attrs").exists());
        assert_eq!(owner(&b), (10123, 10123, 0o640));
        assert_eq!(owner(&base), (1000, 1000, 0o771));
    }

    #[test]
    fn image_paths_use_the_table() {
        let (_view, dir) = vfs::test_view();
        let name = format!("image-{}", std::process::id());
        let host = dir.join("root").join(&name);
        std::fs::create_dir_all(&host).unwrap();
        let guest = format!("/{name}");
        // The guest cannot change the read-only image.
        let p = c(&guest);
        assert_eq!(fchownat([AT, p.as_ptr() as u64, 1000, 1000, 0, 0]), -30);
        // init's chown of an image directory goes to the table.
        let h = CString::new(host.as_os_str().as_bytes()).unwrap();
        let a = Attr {
            uid: Some(1000),
            gid: Some(1001),
            mode: Some(0o751),
        };
        attrs::record(attrs::Host::Image(&h), || guest.clone(), a);
        assert!(!dir.join("run/fs-attrs").exists());
        assert_eq!(owner(&guest), (1000, 1001, 0o751));
    }

    /// The cost of a guest stat (#273): `cargo test -p aim-linux-abi --lib
    /// --release stat_cost -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn stat_cost() {
        let (_view, dir) = vfs::test_view();
        let base = format!("/data/bench-{}", std::process::id());
        let p = c(&base);
        assert_eq!(mkdirat([AT, p.as_ptr() as u64, 0o771, 0, 0, 0]), 0);
        let files: Vec<String> = (0..1000).map(|i| format!("{base}/f{i}")).collect();
        for f in &files {
            create(f);
            chown(f, 10123, 10123);
        }
        let image = dir.join("root/bench");
        std::fs::create_dir_all(&image).unwrap();
        let time = |what: &str, paths: &[String]| {
            let rounds = 20;
            let start = std::time::Instant::now();
            for _ in 0..rounds {
                for f in paths {
                    std::hint::black_box(owner(f));
                }
            }
            let ns = start.elapsed().as_nanos() / (rounds * paths.len()) as u128;
            eprintln!("{what}: {ns} ns/stat");
        };
        time("writable file (guest attribute)", &files);
        time(
            "image file (table, original attribute)",
            &["/bench".to_string()],
        );
        // What every stat paid before, after any process appended to the
        // table: rereading and parsing it whole (a boot's 51,800 lines).
        let table: String = (0..51_800)
            .map(|i| format!("/data/data/com.example.app{i}/cache\t10123\t10123\t771\n"))
            .collect();
        let start = std::time::Instant::now();
        std::hint::black_box(attrs::tests_parse(&table));
        eprintln!(
            "table reparse ({} bytes): {} us",
            table.len(),
            start.elapsed().as_micros()
        );
    }
}

#[cfg(test)]
mod unlink_permission_tests {
    use super::*;
    #[test]
    fn unlink_and_rmdir_preserve_active_mount_backing_nodes() {
        use std::ffi::CString;
        let (_guard, view) = crate::vfs::test_view();
        let base = format!("/data/remove-mount-{}", std::process::id());
        let host = view.join("data").join(base.trim_start_matches("/data/"));
        std::fs::create_dir_all(&host).unwrap();
        let backing = view.join("remove-mount-backing");
        std::fs::create_dir_all(&backing).unwrap();
        std::fs::write(backing.join("keep"), b"owned").unwrap();
        let file = view.join("remove-mount-file");
        std::fs::write(&file, b"owned").unwrap();
        let directory_guest = format!("{base}/directory");
        let file_guest = format!("{base}/file");
        crate::vfs::add_mount(
            &directory_guest,
            backing.clone(),
            crate::vfs::Area::Writable,
            "bind",
            "bind",
        )
        .unwrap();
        crate::vfs::add_mount(
            &file_guest,
            file.clone(),
            crate::vfs::Area::Writable,
            "bind",
            "bind",
        )
        .unwrap();
        let id = super::super::cred::Identity::default();
        let invoke = |path: &str, flags| {
            let path = CString::new(path).unwrap();
            unlinkat_as(
                [
                    crate::vfs::LINUX_AT_FDCWD as u64,
                    path.as_ptr() as u64,
                    flags,
                    0,
                    0,
                    0,
                ],
                &id,
            )
        };
        assert_eq!(
            invoke(&directory_guest, AT_REMOVEDIR),
            -crate::errno::EBUSY as i64
        );
        assert_eq!(invoke(&directory_guest, 0), -EISDIR);
        assert_eq!(invoke(&file_guest, 0), -crate::errno::EBUSY as i64);
        assert_eq!(
            invoke(&file_guest, AT_REMOVEDIR),
            -crate::errno::ENOTDIR as i64
        );
        assert_eq!(
            invoke("/data", AT_REMOVEDIR),
            -30,
            "readonly parent mount precedes busy target"
        );
        std::os::unix::fs::symlink(&directory_guest, host.join("link")).unwrap();
        assert_eq!(invoke(&format!("{base}/link"), 0), 0);
        assert!(backing.join("keep").is_file() && file.is_file());
        crate::vfs::add_mount(
            &file_guest,
            file.clone(),
            crate::vfs::Area::Image,
            "bind",
            "bind",
        )
        .unwrap();
        assert_eq!(invoke(&file_guest, 0), -crate::errno::EBUSY as i64);
        assert!(crate::vfs::remove_mount(&file_guest).unwrap());
        crate::vfs::add_mount(
            &directory_guest,
            file.clone(),
            crate::vfs::Area::Writable,
            "bind",
            "bind",
        )
        .unwrap();
        assert_eq!(invoke(&directory_guest, 0), -crate::errno::EBUSY as i64);
        assert!(crate::vfs::remove_mount(&directory_guest).unwrap());
        assert!(crate::vfs::is_mountpoint(&directory_guest));
        assert!(crate::vfs::remove_mount(&directory_guest).unwrap());
        assert!(!crate::vfs::is_mountpoint(&directory_guest));
        assert!(crate::vfs::remove_mount(&file_guest).unwrap());
        std::fs::remove_dir_all(backing).unwrap();
        std::fs::remove_file(file).unwrap();
        std::fs::remove_dir_all(host).unwrap();
    }
    #[test]
    fn removal_last_components_and_trailing_slashes_keep_linux_errors() {
        use std::ffi::CString;
        let (_guard, view) = crate::vfs::test_view();
        let base = format!("/data/unlink-last-{}", std::process::id());
        let host = view.join("data").join(base.trim_start_matches("/data/"));
        std::fs::create_dir_all(host.join("dir")).unwrap();
        std::fs::write(host.join("file"), b"owned").unwrap();
        std::os::unix::fs::symlink("dir", host.join("dirlink")).unwrap();
        std::os::unix::fs::symlink("file", host.join("filelink")).unwrap();
        let id = super::super::cred::Identity::default();
        let invoke = |path: &str, flags| {
            let path = CString::new(path).unwrap();
            unlinkat_as(
                [
                    crate::vfs::LINUX_AT_FDCWD as u64,
                    path.as_ptr() as u64,
                    flags,
                    0,
                    0,
                    0,
                ],
                &id,
            )
        };
        for root in ["/", "///"] {
            assert_eq!(invoke(root, 0), -EISDIR);
            assert_eq!(invoke(root, AT_REMOVEDIR), -crate::errno::EBUSY as i64);
        }
        for suffix in [".", "../"] {
            assert_eq!(invoke(&format!("{base}/{suffix}"), 0), -EISDIR);
            assert_eq!(
                invoke(&format!("{base}/{suffix}"), AT_REMOVEDIR),
                if suffix == "." {
                    -EINVAL as i64
                } else {
                    -ENOTEMPTY
                }
            );
        }
        assert_eq!(
            invoke(&format!("{base}/file/"), 0),
            -crate::errno::ENOTDIR as i64
        );
        assert_eq!(invoke(&format!("{base}/dir/"), 0), -EISDIR);
        for link in ["dirlink", "filelink"] {
            assert_eq!(
                invoke(&format!("{base}/{link}/"), 0),
                -crate::errno::ENOTDIR as i64
            );
            assert_eq!(
                invoke(&format!("{base}/{link}/"), AT_REMOVEDIR),
                -crate::errno::ENOTDIR as i64
            );
        }
        assert_eq!(
            invoke(&format!("{base}/missing/"), 0),
            -crate::errno::ENOENT as i64
        );
        assert!(
            host.join("file").is_file()
                && host.join("dir").is_dir()
                && host.join("dirlink").symlink_metadata().is_ok()
        );
        assert_eq!(invoke(&format!("{base}/dir/"), AT_REMOVEDIR), 0);
        std::fs::remove_dir_all(host).unwrap();
    }
    #[test]
    fn unlink_walk_checks_symlink_prefixes_dotdot_and_relative_fd_base() {
        const MARKER: &str = "unlink-dirfd-native-namespace";
        if !std::env::args().any(|arg| arg == MARKER) {
            let output=std::process::Command::new(std::env::current_exe().unwrap()).args(["--exact","sys::fsops::unlink_permission_tests::unlink_walk_checks_symlink_prefixes_dotdot_and_relative_fd_base","--skip",MARKER,"--nocapture"]).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped()).spawn().unwrap();
            let mut child = output;
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            loop {
                if child.try_wait().unwrap().is_some() {
                    break;
                }
                if std::time::Instant::now() >= deadline {
                    child.kill().unwrap();
                    child.wait().unwrap();
                    panic!("native fixture namespace timed out");
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            let output = child.wait_with_output().unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(
                String::from_utf8_lossy(&output.stdout)
                    .contains("UNLINK_DIRFD_NATIVE_NAMESPACE_EXECUTED")
            );
            return;
        }

        use std::{ffi::CString, os::fd::AsRawFd};
        let (_guard, view) = crate::vfs::test_view();
        let base = format!("/data/unlink-walk-{}", std::process::id());
        let host = view.join("data").join(base.trim_start_matches("/data/"));
        std::fs::create_dir_all(host.join("denied")).unwrap();
        std::fs::create_dir_all(host.join("allowed")).unwrap();
        let record = |suffix: &str, uid, mode| {
            let path = CString::new(host.join(suffix).as_os_str().as_encoded_bytes()).unwrap();
            super::super::attrs::record(
                super::super::attrs::Host::Path(&path),
                || format!("{base}/{suffix}"),
                super::super::attrs::Attr {
                    uid: Some(uid),
                    gid: Some(2000),
                    mode: Some(mode),
                },
            );
        };
        record("denied", 1000, 0o700);
        record("allowed", 3000, 0o777);
        std::os::unix::fs::symlink(format!("{base}/allowed"), host.join("denied/link")).unwrap();
        std::fs::write(host.join("allowed/victim"), b"owned").unwrap();
        let mut id = super::super::cred::Identity::default();
        id.uid = [3000; 4];
        id.gid = [3000; 4];
        id.cap_eff = 0;
        let invoke = |fd, path: &str, flags| {
            let path = CString::new(path).unwrap();
            unlinkat_as([fd as u64, path.as_ptr() as u64, flags, 0, 0, 0], &id)
        };
        assert_eq!(
            invoke(
                crate::vfs::LINUX_AT_FDCWD,
                &format!("{base}/denied/link/victim"),
                0
            ),
            -crate::errno::EACCES as i64
        );
        assert_eq!(
            invoke(
                crate::vfs::LINUX_AT_FDCWD,
                &format!("{base}/denied/../allowed/victim"),
                0
            ),
            -crate::errno::EACCES as i64
        );
        assert!(host.join("allowed/victim").is_file());
        std::fs::create_dir(host.join("denied/nested")).unwrap();
        record("denied/nested", 3000, 0o777);
        std::fs::write(host.join("denied/nested/victim"), b"owned").unwrap();
        let fd = std::fs::File::open(host.join("denied/nested")).unwrap();
        super::super::fdtab::publish_guest(fd.as_raw_fd()).unwrap();
        assert_eq!(
            invoke(fd.as_raw_fd(), "victim", 0),
            0,
            "dirfd access does not search ancestors above its base"
        );
        use std::os::fd::IntoRawFd;
        assert_eq!(
            super::super::fs::close([fd.into_raw_fd() as u64, 0, 0, 0, 0, 0]),
            0
        );
        record("allowed", 3000, 0o555);
        assert_eq!(
            invoke(
                crate::vfs::LINUX_AT_FDCWD,
                &format!("{base}/allowed/victim"),
                0
            ),
            -crate::errno::EACCES as i64
        );
        assert_eq!(
            invoke(
                crate::vfs::LINUX_AT_FDCWD,
                &format!("{base}/allowed/missing"),
                0
            ),
            -crate::errno::ENOENT as i64
        );
        std::fs::remove_dir_all(&host).unwrap();
        println!("UNLINK_DIRFD_NATIVE_NAMESPACE_EXECUTED");
    }
    #[test]
    fn unlink_sticky_checks_symlink_owner_and_rmdir() {
        use std::ffi::CString;
        let (_guard, view) = crate::vfs::test_view();
        let base = format!("/data/unlink-sticky-{}", std::process::id());
        let host = view.join("data").join(base.trim_start_matches("/data/"));
        std::fs::create_dir_all(&host).unwrap();
        let record = |suffix: &str, uid, mode| {
            let path = CString::new(host.join(suffix).as_os_str().as_encoded_bytes()).unwrap();
            super::super::attrs::record(
                super::super::attrs::Host::Path(&path),
                || {
                    if suffix.is_empty() {
                        base.clone()
                    } else {
                        format!("{base}/{suffix}")
                    }
                },
                super::super::attrs::Attr {
                    uid: Some(uid),
                    gid: Some(2000),
                    mode: Some(mode),
                },
            );
        };
        record("", 1000, 0o1777);
        std::fs::write(host.join("target"), b"owned").unwrap();
        record("target", 3000, 0o600);
        std::os::unix::fs::symlink("target", host.join("link")).unwrap();
        record("link", 2000, 0o777);
        let mut id = super::super::cred::Identity::default();
        id.uid = [3000; 4];
        id.gid = [3000; 4];
        id.cap_eff = 0;
        let link = CString::new(format!("{base}/link")).unwrap();
        let args = [
            crate::vfs::LINUX_AT_FDCWD as u64,
            link.as_ptr() as u64,
            0,
            0,
            0,
            0,
        ];
        assert_eq!(unlinkat_as(args, &id), -EPERM);
        assert!(host.join("link").symlink_metadata().is_ok());
        id.uid[3] = 2000;
        assert_eq!(unlinkat_as(args, &id), 0);
        assert!(host.join("target").is_file());
        std::fs::create_dir(host.join("dir")).unwrap();
        record("dir", 4000, 0o700);
        let dir = CString::new(format!("{base}/dir")).unwrap();
        let args = [
            crate::vfs::LINUX_AT_FDCWD as u64,
            dir.as_ptr() as u64,
            AT_REMOVEDIR,
            0,
            0,
            0,
        ];
        assert_eq!(unlinkat_as(args, &id), -EPERM);
        id.cap_eff = 1 << 3;
        assert_eq!(unlinkat_as(args, &id), 0);
        std::fs::remove_dir_all(&host).unwrap();
    }
    #[test]
    fn quotactl_answers_for_filesystems_without_quotas() {
        use super::quotas_off;
        let _guard = crate::vfs::test_view();
        let call = |cmd: u64, kind: u64, special: Option<&std::ffi::CStr>| {
            let special = special.map_or(0, |s| s.as_ptr() as u64);
            quotactl([(0x80_0000 | cmd) << 8 | kind, special, 0, 0, 0, 0])
        };
        let (sync, get) = (1, 7);
        assert_eq!(call(sync, 0, None), 0);
        assert_eq!(call(get, 0, None), -(errno::ENODEV as i64));
        assert_eq!(call(get, 3, None), -(EINVAL as i64));
        assert_eq!(call(get, 0, Some(c"/data/no-device")), -(ENOENT as i64));
        assert_eq!(call(get, 0, Some(c"/data")), -(errno::ENOTBLK as i64));

        let user = super::super::cred::Identity {
            uid: [10001; 4],
            cap_eff: 0,
            ..super::super::cred::current()
        };
        let root = super::super::cred::Identity {
            cap_eff: u64::MAX,
            ..user.clone()
        };
        let (get, set) = (0x80_0007, 0x80_0008);
        assert_eq!(quotas_off(get, 0, 10001, &user), -(errno::ESRCH as i64));
        assert_eq!(quotas_off(get, 0, 10002, &user), -EPERM);
        assert_eq!(quotas_off(get, 0, 10002, &root), -(errno::ESRCH as i64));
        assert_eq!(quotas_off(set, 0, 10001, &user), -EPERM);
        assert_eq!(quotas_off(0x80_0010, 0, 0, &root), -(EINVAL as i64));
    }

    /// An open that skips the directory's lock must see the creation begin.
    #[test]
    fn mknod_creates_under_its_directorys_creation_lock() {
        use std::ffi::CString;
        let (_guard, view) = crate::vfs::test_view();
        let name = format!("mknod-lock-{}", std::process::id());
        let host = view.join("data").join(&name);
        std::fs::create_dir_all(&host).unwrap();
        let stat = {
            let path = CString::new(host.as_os_str().as_encoded_bytes()).unwrap();
            super::super::attrs::host_stat(super::super::attrs::Host::Path(&path)).unwrap()
        };
        let cwd = crate::vfs::LINUX_AT_FDCWD as u64;
        for (name, kind) in [("file", libc::S_IFREG), ("fifo", libc::S_IFIFO)] {
            let quiet = super::super::attrs::Quiet::of(&stat).unwrap();
            let path = CString::new(format!("/data/mknod-lock-{}/{name}", std::process::id()));
            let path = path.unwrap();
            let mode = kind as u64 | 0o640;
            assert_eq!(mknodat([cwd, path.as_ptr() as u64, mode, 0, 0, 0]), 0);
            assert!(!quiet.kept(), "{name}");
            assert!(super::super::attrs::Quiet::of(&stat).is_some(), "{name}");
        }
        std::fs::remove_dir_all(&host).unwrap();
    }
    #[test]
    fn creation_and_rename_check_the_directories_they_change() {
        use std::ffi::CString;
        let (_guard, view) = crate::vfs::test_view();
        let base = format!("/data/create-dac-{}", std::process::id());
        let host = view.join("data").join(base.trim_start_matches("/data/"));
        let make = |suffix: &str, uid, mode| {
            std::fs::create_dir_all(host.join(suffix)).unwrap();
            let path = CString::new(host.join(suffix).as_os_str().as_encoded_bytes()).unwrap();
            super::super::attrs::record(
                super::super::attrs::Host::Path(&path),
                || format!("{base}/{suffix}"),
                super::super::attrs::Attr {
                    uid: Some(uid),
                    gid: Some(uid),
                    mode: Some(mode),
                },
            );
        };
        make("root", 0, 0o755);
        make("shut", 0, 0o700);
        make("shut/open", 0, 0o777);
        make("sticky", 0, 0o1777);
        make("own", 3000, 0o700);
        make("own/theirs", 0, 0o755);
        make("own/sub", 3000, 0o700);
        for file in ["root/f", "shut/open/f", "sticky/f", "own/f"] {
            std::fs::write(host.join(file), b"").unwrap();
        }
        let mut id = super::super::cred::Identity::default();
        id.uid = [3000; 4];
        id.gid = [3000; 4];
        id.cap_eff = 0;
        let c = |name: &str| CString::new(format!("{base}/{name}")).unwrap();
        let cwd = crate::vfs::LINUX_AT_FDCWD as u64;
        let mkdir = |name: &str| mkdirat_as([cwd, c(name).as_ptr() as u64, 0o700, 0, 0, 0], &id);
        let mkfifo = |name: &str| {
            let mode = libc::S_IFIFO as u64 | 0o600;
            mknodat_as([cwd, c(name).as_ptr() as u64, mode, 0, 0, 0], &id)
        };
        let symlink = |name: &str| {
            symlinkat_as(
                [
                    c("x").as_ptr() as u64,
                    cwd,
                    c(name).as_ptr() as u64,
                    0,
                    0,
                    0,
                ],
                &id,
            )
        };
        let link = |old: &str, new: &str| {
            let (old, new) = (c(old), c(new));
            linkat_as(
                [cwd, old.as_ptr() as u64, cwd, new.as_ptr() as u64, 0, 0],
                &id,
            )
        };
        let rename = |old: &str, new: &str, flags| {
            let (old, new) = (c(old), c(new));
            renameat2_as(
                [cwd, old.as_ptr() as u64, cwd, new.as_ptr() as u64, flags, 0],
                &id,
            )
        };
        let (eacces, eexist) = (
            -(crate::errno::EACCES as i64),
            -(crate::errno::EEXIST as i64),
        );
        for directory in ["root", "shut/open"] {
            let new = format!("{directory}/new");
            assert_eq!(mkdir(&new), eacces, "{directory}");
            assert_eq!(mkfifo(&new), eacces, "{directory}");
            assert_eq!(symlink(&new), eacces, "{directory}");
            assert_eq!(link("own/f", &new), eacces, "{directory}");
            assert_eq!(rename("own/f", &new, 0), eacces, "{directory}");
            assert_eq!(
                rename(&format!("{directory}/f"), "own/new", 0),
                eacces,
                "{directory}"
            );
        }
        // An existing name is EEXIST before its directory's permissions.
        assert_eq!(mkdir("root/f"), eexist);
        assert_eq!(symlink("root/f"), eexist);
        assert_eq!(link("own/f", "root/f"), eexist);
        assert_eq!(rename("own/f", "root/f", RENAME_NOREPLACE), eexist);
        assert_eq!(rename("own/f", "root/f", 0), eacces);
        // Another's entry in a sticky directory neither leaves nor is replaced.
        assert_eq!(rename("sticky/f", "sticky/g", 0), -EPERM);
        assert_eq!(rename("own/f", "sticky/f", 0), -EPERM);
        // A directory keeps its parent unless it can be written.
        assert_eq!(rename("own/theirs", "own/sub/theirs", 0), eacces);
        assert_eq!(rename("own/theirs", "own/renamed", 0), 0);
        assert_eq!(rename("own/f", "own/sub", RENAME_EXCHANGE), 0);
        assert_eq!(rename("own/f", "own/sub", RENAME_EXCHANGE), 0);
        for name in ["own/sub/.", "own/sub/.."] {
            assert_eq!(rename(name, "own/new", 0), -(crate::errno::EBUSY as i64));
        }
        assert_eq!(rename("own/missing", "root/new", 0), -(ENOENT as i64));
        assert_eq!(mkdir("own/made"), 0);
        assert_eq!(mkfifo("own/fifo"), 0);
        assert_eq!(symlink("sticky/link"), 0);
        assert_eq!(link("own/f", "own/link"), 0);
        assert_eq!(rename("own/f", "sticky/new", 0), 0);
        std::fs::remove_dir_all(&host).unwrap();
    }
    /// What a walk remembers of a directory goes with each change of it.
    #[test]
    fn walks_see_directories_replaced_moved_and_changed() {
        let (_guard, view) = crate::vfs::test_view();
        let name = format!("walks-{}", std::process::id());
        for (guest, host) in [("/data", "data"), ("/dev", "run/dev")] {
            check_walks(&format!("{guest}/{name}"), &view.join(host).join(&name));
        }
    }
    fn check_walks(base: &str, host: &std::path::Path) {
        use std::ffi::CString;
        let root = super::super::cred::Identity {
            cap_eff: !0,
            ..Default::default()
        };
        let user = super::super::cred::Identity {
            uid: [3000; 4],
            gid: [3000; 4],
            cap_eff: 0,
            ..Default::default()
        };
        let c = |name: &str| CString::new(format!("{base}/{name}")).unwrap();
        let cwd = crate::vfs::LINUX_AT_FDCWD as u64;
        let mkdir = |name: &str| {
            let path = c(name);
            assert_eq!(
                mkdirat_as([cwd, path.as_ptr() as u64, 0o755, 0, 0, 0], &root),
                0
            );
        };
        let chmod = |name: &str, mode| {
            let path = c(name);
            assert_eq!(
                fchmodat_as([cwd, path.as_ptr() as u64, mode, 0, 0, 0], &root),
                0
            );
        };
        let rename = |old: &str, new: &str, flags| {
            let (old, new) = (c(old), c(new));
            let args = [cwd, old.as_ptr() as u64, cwd, new.as_ptr() as u64, flags, 0];
            assert_eq!(renameat2_as(args, &root), 0);
        };
        // Whether the user can make a name in a/b/c, which walks a and a/b.
        let make = || {
            let path = c("a/b/c/new");
            let made = mkdirat_as([cwd, path.as_ptr() as u64, 0o700, 0, 0, 0], &user);
            if made == 0 {
                let args = [cwd, path.as_ptr() as u64, 0x200, 0, 0, 0];
                assert_eq!(unlinkat_as(args, &root), 0);
            }
            made
        };
        let eacces = -(crate::errno::EACCES as i64);
        mkdir("");
        for name in ["a", "a/b", "a/b/c", "shut", "shut/b", "shut/b/c"] {
            mkdir(name);
        }
        chmod("a/b/c", 0o777);
        chmod("shut/b/c", 0o777);
        chmod("shut", 0o700);
        assert_eq!((make(), make()), (0, 0));
        // Its mode, by the guest and by a host process.
        chmod("a", 0o700);
        assert_eq!(make(), eacces);
        chmod("a", 0o711);
        assert_eq!(make(), 0);
        let host_chmod = |mode| {
            aim_storage::guest_inode::change(
                &host.join("a/b"),
                aim_storage::guest_inode::GuestInode {
                    mode: Some(mode),
                    ..Default::default()
                },
            )
            .unwrap()
        };
        host_chmod(0o700);
        assert_eq!(make(), eacces);
        host_chmod(0o755);
        assert_eq!(make(), 0);
        // Its owner.
        chmod("a/b", 0o700);
        assert_eq!(make(), eacces);
        let path = c("a/b");
        assert_eq!(
            fchownat_as([cwd, path.as_ptr() as u64, 3000, 3000, 0, 0], &root),
            0
        );
        assert_eq!(make(), 0);
        // Another directory at its name.
        rename("a", "shut", RENAME_EXCHANGE);
        assert_eq!(make(), eacces);
        rename("shut", "a", RENAME_EXCHANGE);
        assert_eq!(make(), 0);
        rename("a", "moved", 0);
        assert_eq!(make(), -(ENOENT as i64));
        rename("shut", "a", 0);
        assert_eq!(make(), eacces);
        chmod("a", 0o755);
        assert_eq!(make(), 0);
        // Removed and made again, or a link instead.
        std::fs::remove_dir(host.join("a/b/c")).unwrap();
        let path = c("a/b");
        assert_eq!(
            unlinkat_as([cwd, path.as_ptr() as u64, 0x200, 0, 0, 0], &root),
            0
        );
        assert_eq!(make(), -(ENOENT as i64));
        let (target, link) = (c("moved/b"), c("a/b"));
        assert_eq!(
            symlinkat_as(
                [target.as_ptr() as u64, cwd, link.as_ptr() as u64, 0, 0, 0],
                &root
            ),
            0
        );
        assert_eq!(make(), 0);
        chmod("moved", 0o700);
        assert_eq!(make(), eacces);
        std::fs::remove_dir_all(host).unwrap();
    }
    /// A chmod to the mode a file has still moves its ctime.
    #[test]
    fn chmod_to_the_same_mode_moves_the_ctime() {
        use std::ffi::CString;
        let (_guard, _view) = crate::vfs::test_view();
        let path = CString::new(format!("/data/same-mode-{}", std::process::id())).unwrap();
        let cwd = crate::vfs::LINUX_AT_FDCWD as u64;
        assert_eq!(mkdirat([cwd, path.as_ptr() as u64, 0o700, 0, 0, 0]), 0);
        let stat = || super::super::fs::stat_at(cwd as i32, path.to_bytes(), 0).unwrap();
        let time = |st: &libc::stat| (st.st_ctime, st.st_ctime_nsec);
        let mut last = stat();
        for mode in [0o2771, 0o2771, 0o2771] {
            assert_eq!(fchmodat([cwd, path.as_ptr() as u64, mode, 0, 0, 0]), 0);
            let new = stat();
            assert_eq!(new.st_mode as u64 & 0o7777, mode);
            assert!(time(&new) > time(&last));
            last = new;
        }
        let args = [cwd, path.as_ptr() as u64, 0x200, 0, 0, 0];
        assert_eq!(unlinkat(args), 0);
    }
    #[test]
    fn sticky_directory_requires_owner_or_fowner_capability() {
        let mut parent: libc::stat = unsafe { std::mem::zeroed() };
        parent.st_mode = libc::S_IFDIR | 0o1777;
        parent.st_uid = 1000;
        let mut target: libc::stat = unsafe { std::mem::zeroed() };
        target.st_uid = 2000;
        let mut id = super::super::cred::Identity::default();
        id.cap_eff = 0;
        id.uid = [3000; 4];
        assert!(!sticky_permits(&parent, &target, &id));
        id.uid[3] = 1000;
        assert!(sticky_permits(&parent, &target, &id));
        id.uid[3] = 2000;
        assert!(sticky_permits(&parent, &target, &id));
        id.uid[3] = 3000;
        id.cap_eff = 1 << 1;
        assert!(!sticky_permits(&parent, &target, &id));
        id.cap_eff = 1 << 3;
        assert!(sticky_permits(&parent, &target, &id));
    }
    #[test]
    fn directory_dac_uses_fs_ids_groups_and_capabilities() {
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        st.st_mode = libc::S_IFDIR | 0o750;
        st.st_uid = 1000;
        st.st_gid = 2000;
        let mut id = super::super::cred::Identity::default();
        id.uid = [1001; 4];
        id.gid = [2001; 4];
        id.cap_eff = 0;
        assert!(!directory_permits(&st, 3, &id));
        id.groups.push(2000);
        assert!(directory_permits(&st, 1, &id));
        assert!(!directory_permits(&st, 3, &id));
        id.uid[3] = 1000;
        assert!(directory_permits(&st, 3, &id));
        id.uid[3] = 0;
        st.st_mode = libc::S_IFDIR;
        assert!(!directory_permits(&st, 3, &id));
        id.cap_eff = 1 << 2;
        assert!(directory_permits(&st, 1, &id));
        assert!(!directory_permits(&st, 3, &id));
        id.cap_eff = 1 << 1;
        assert!(directory_permits(&st, 3, &id));
    }
}
