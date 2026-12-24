//! Directories, nodes and devpts entries.

use super::*;

/// `may_create`: an existing `r` is EEXIST, else making it takes write and
/// search permission on its directory. Gives that directory, for
/// [`attrs::created_with`].
pub(super) fn may_create(
    r: &Resolved,
    id: &crate::sys::cred::Identity,
) -> Result<Option<(std::ffi::CString, libc::stat)>, i64> {
    if !attrs::recording() {
        return Ok(None);
    }
    let (host, directory) =
        crate::sys::fs::resolved_parent(r).map_err(|error| -i64::from(error))?;
    if !directory_permits(&directory, 3, id) {
        return Err(-(if crate::sys::fs::stat_resolved(r, false).is_ok() {
            crate::errno::EEXIST
        } else {
            crate::errno::EACCES
        } as i64));
    }
    Ok(host.map(|host| (host, directory)))
}

pub fn mkdirat(a: [u64; 6]) -> i64 {
    mkdirat_as(a, &crate::sys::cred::current())
}

pub(super) fn mkdirat_as(a: [u64; 6], id: &crate::sys::cred::Identity) -> i64 {
    match resolve_new(a[0], a[1], true, id) {
        Ok(r) => {
            if let Some(result) = devpts_make(&r) {
                return result;
            }
            if let Some(route) = vfs::fuse_route(&r.guest) {
                return crate::sys::fuse_client::mkdir(&route, a[2] as u32)
                    .map(|_| 0)
                    .unwrap_or_else(|error| -(error as i64));
            }
            let parent = match may_create(&r, id) {
                Ok(parent) => parent,
                Err(error) => return error,
            };
            if let Err(error) = crate::sys::tracefs::prepare_mkdir(&r.guest) {
                return -(error as i64);
            }
            // The owner keeps access on the host (see host_mode), and
            // macOS drops S_ISVTX; the guest's mode is recorded with its
            // owner.
            let want = a[2] as u32 & 0o7777;
            let mode = host_mode(want, libc::S_IFDIR);
            // SAFETY: host path.
            let res = errno::check(
                crate::sys::inotify::direct::create(&r.host, true, || unsafe {
                    libc::mkdir(r.host.as_ptr(), mode)
                }) as i64,
            );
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
                if let Err(error) = crate::sys::cgroup::made_group(dir, &r.guest) {
                    return -(error as i64);
                }
            }
            res
        }
        Err(e) => e,
    }
}

pub fn mknodat(a: [u64; 6]) -> i64 {
    mknodat_as(a, &crate::sys::cred::current())
}

pub(super) fn mknodat_as(a: [u64; 6], id: &crate::sys::cred::Identity) -> i64 {
    let mode = a[2] as u32;
    let r = match resolve_new(a[0], a[1], false, id) {
        Ok(r) => r,
        Err(e) => return e,
    };
    if let Some(result) = devpts_make(&r) {
        return result;
    }
    if let Some(route) = vfs::fuse_route(&r.guest) {
        return crate::sys::fuse_client::mknod(&route, mode, a[3] as u32)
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
                |made| Some(crate::sys::fs::created_mode(made, mode)),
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

pub(super) fn directory_permits(
    st: &libc::stat,
    want: u32,
    id: &crate::sys::cred::Identity,
) -> bool {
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
pub(super) fn devpts_entry(r: &Resolved) -> Option<bool> {
    let name = r.guest.strip_prefix("/dev/pts/")?;
    if name.is_empty() || name.contains('/') {
        return None;
    }
    Some(crate::sys::tty::pts_host(&r.guest).is_some() || !attrs::absent(&r.host))
}

/// `may_create` / `may_delete` on the guest's `/dev/pts` (write and
/// search).
fn devpts_dac() -> Result<(), i64> {
    if !attrs::recording() {
        return Ok(());
    }
    let dir = crate::sys::fs::stat_at(crate::vfs::LINUX_AT_FDCWD, b"/dev/pts", 0)?;
    if directory_permits(&dir, 3, &crate::sys::cred::current()) {
        Ok(())
    } else {
        Err(-(crate::errno::EACCES as i64))
    }
}

/// What devpts answers a call making `r` in it (mkdir, mknod, symlink, a
/// link's new name): EEXIST for an entry there, then the directory's DAC,
/// then EPERM, as it has no such inode operation; `None` outside it.
pub(super) fn devpts_make(r: &Resolved) -> Option<i64> {
    if devpts_entry(r)? {
        return Some(-(crate::errno::EEXIST as i64));
    }
    Some(devpts_dac().err().unwrap_or(-EPERM))
}

/// What devpts answers removing `r` (unlink, rmdir, a rename's source):
/// ENOENT for no entry, then the directory's DAC, then ENOTDIR for an
/// rmdir of its device nodes, else EPERM; `None` outside it.
pub(super) fn devpts_remove(r: &Resolved, rmdir: bool) -> Option<i64> {
    if !devpts_entry(r)? {
        return Some(-(ENOENT as i64));
    }
    Some(match devpts_dac() {
        Err(error) => error,
        Ok(()) if rmdir => -(crate::errno::ENOTDIR as i64),
        Ok(()) => -EPERM,
    })
}
