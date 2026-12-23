//! Permission checks along a path.

use super::cache::{apply_attr, effective_attr};
use super::*;

/// Linux permission check of `mode` bits (R 4, W 2, X 1) for the guest
/// identity against the guest view of a stat.
/// Linux inode_permission using filesystem identity, or access(2)'s chosen identity.
pub fn permits(st: &libc::stat, want: u32, id: &crate::sys::cred::Identity, kind: usize) -> bool {
    let mode = st.st_mode as u32;
    let uid = id.uid[kind];
    let bits = if st.st_uid == uid {
        (mode >> 6) & 7
    } else if st.st_gid == id.gid[kind] || id.groups.contains(&st.st_gid) {
        (mode >> 3) & 7
    } else {
        mode & 7
    };
    if bits & want == want {
        return true;
    }
    capability_permits(mode, want, dac_capabilities(id, kind))
}

/// A zero mode asks whether the credentials alone suffice, even on a
/// non-executable regular file. No owner or group can revoke that grant.
pub(in crate::sys) fn capability_permits(mode: u32, want: u32, capabilities: u64) -> bool {
    let directory = mode & libc::S_IFMT as u32 == libc::S_IFDIR as u32;
    if capabilities & (1 << CAP_DAC_OVERRIDE) != 0
        && (want & 1 == 0 || directory || mode & 0o111 != 0)
    {
        return true;
    }
    capabilities & (1 << CAP_DAC_READ_SEARCH) != 0 && want & 2 == 0 && (want & 1 == 0 || directory)
}

fn dac_capabilities(id: &crate::sys::cred::Identity, kind: usize) -> u64 {
    if kind == REAL {
        if id.uid[REAL] == 0 { id.cap_perm } else { 0 }
    } else {
        id.cap_eff
    }
}

/// A resolved prefix has no remaining symlinks. Do not recurse through stat_at.
pub(in crate::sys) fn path_stat(guest: &str) -> Result<libc::stat, crate::errno::Errno> {
    if vfs::cgroup(guest).is_some() {
        let host = vfs::lookup(guest).0;
        if aim_storage::kernfs::attrs(&host).is_ok() {
            return crate::sys::control::stat(&host);
        }
    }
    if let Some(route) = vfs::fuse_route(guest) {
        return crate::sys::fuse_client::stat(&route, None, None);
    }
    crate::sys::procfs::stat(guest, true).unwrap_or_else(|| host_path_stat(guest, None))
}

/// [`path_stat`], given the host stat of `guest`'s host path where the
/// caller has one (a walk's lstat of a component that is no symlink).
fn host_path_stat(
    guest: &str,
    known: Option<&libc::stat>,
) -> Result<libc::stat, crate::errno::Errno> {
    // The walk already checked this directory's inode and ctime. On a
    // cache hit only the guest mode table may still need a fresh lookup.
    if let Some(mut stat) = known.copied()
        && stat.st_mode & libc::S_IFMT == libc::S_IFDIR
        && let Some(attrs) = cached_inode(&stat)
    {
        let attr = effective_attr(&stat, attrs, || guest);
        apply_attr(attr, &mut stat);
        return Ok(stat);
    }
    let (host, area) = vfs::lookup(guest);
    use std::os::unix::ffi::OsStrExt;
    let host =
        std::ffi::CString::new(host.as_os_str().as_bytes()).map_err(|_| crate::errno::EINVAL)?;
    let mut stat: libc::stat = unsafe { std::mem::zeroed() };
    if let Some(known) = known {
        stat = *known;
    } else if unsafe { libc::stat(host.as_ptr(), &mut stat) } < 0 {
        let error = crate::errno::last();
        // The layer's own device nodes (vfs::HOST_DEVICES, the pty slaves)
        // sit in /dev and /dev/pts, a devtmpfs root's, when no mount
        // provides them.
        if error == crate::errno::ENOENT
            && area == vfs::Area::Image
            && matches!(guest, "/dev" | "/dev/pts")
        {
            stat.st_mode = libc::S_IFDIR | 0o755;
            stat.st_nlink = 2;
            return Ok(stat);
        }
        return Err(error);
    }
    let host = if area == vfs::Area::Image {
        Host::Image(&host)
    } else {
        Host::Path(&host)
    };
    apply(host, || guest.to_owned(), &mut stat);
    Ok(stat)
}

/// Search permission on directory `guest` for `id`; `known` is its host
/// stat where the caller's walk has one.
pub(in crate::sys) fn search(
    guest: &str,
    id: &crate::sys::cred::Identity,
    kind: usize,
    known: Option<&libc::stat>,
) -> Result<(), crate::errno::Errno> {
    search_with(guest, id, kind, || {
        let privileged = capability_permits(libc::S_IFDIR as u32, 1, dac_capabilities(id, kind));
        let known = if known.is_none() && guest == "/" {
            vfs::image_root_stat()
        } else {
            known
        };
        if let Some(stat) = crate::sys::procfs::search_stat(guest, known, privileged) {
            return stat;
        }
        // Either capability permits directory search regardless of owner
        // and mode. The walk already established the inode type.
        if let Some(st) = known
            && st.st_mode & libc::S_IFMT == libc::S_IFDIR
            && privileged
        {
            return Ok(*st);
        }
        host_path_stat(guest, known)
    })
}

/// [`search`] of a resolved directory, stat'ed by its host path: a locked
/// directory's guest path has no-key names, which only a walk maps.
pub(in crate::sys) fn search_resolved(
    r: &vfs::Resolved,
    id: &crate::sys::cred::Identity,
    kind: usize,
) -> Result<(), crate::errno::Errno> {
    search_with(&r.guest, id, kind, || {
        crate::sys::fs::stat_resolved(r, true).map_err(|error| (-error) as crate::errno::Errno)
    })
}

fn search_with(
    guest: &str,
    id: &crate::sys::cred::Identity,
    kind: usize,
    stat: impl FnOnce() -> Result<libc::stat, crate::errno::Errno>,
) -> Result<(), crate::errno::Errno> {
    if !recording() {
        return Ok(());
    }
    // Without default_permissions the original FUSE daemon owns access checks.
    let stat = match vfs::fuse_route(guest) {
        Some(route) if !route.default_permissions => return Ok(()),
        Some(route) => crate::sys::fuse_client::stat(&route, None, None)?,
        None => stat()?,
    };
    if stat.st_mode & libc::S_IFMT != libc::S_IFDIR {
        return Err(crate::errno::ENOTDIR);
    }
    if permits(&stat, 1, id, kind) {
        Ok(())
    } else {
        Err(crate::errno::EACCES)
    }
}
