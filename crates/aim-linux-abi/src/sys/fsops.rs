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
mod tests;

#[cfg(test)]
mod unlink_permission_tests;
