//! `chmod` and its variants.

use super::metadata::{is_socket_file, metadata_anchor};
use super::*;

pub(super) fn change_control(
    host: &std::path::Path,
    update: impl FnOnce(&libc::stat) -> Result<Attr, i64>,
) -> i64 {
    let st = match crate::sys::control::stat(host) {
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
    .unwrap_or_else(|e| -(crate::sys::control::error(e) as i64))
}

fn chmod_control(host: &std::path::Path, mode: u32, id: &crate::sys::cred::Identity) -> i64 {
    change_control(host, |st| {
        Ok(Attr {
            mode: Some(chmod_mode(st, mode & 0o7777, id)?),
            ..Default::default()
        })
    })
}

pub(super) fn chmod_mode(
    stat: &libc::stat,
    mode: u32,
    id: &crate::sys::cred::Identity,
) -> Result<u32, i64> {
    // `may_setattr`: an immutable or append-only inode keeps its mode and
    // owner, even when the host mode would not change.
    if crate::sys::fileattr::fixed(stat) {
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

pub fn fchmodat(a: [u64; 6]) -> i64 {
    fchmodat_as(a, &crate::sys::cred::current())
}

pub(super) fn fchmodat_as(a: [u64; 6], id: &crate::sys::cred::Identity) -> i64 {
    let owned_path = match guest_cstr(a[1]) {
        Ok(bytes) => bytes,
        Err(error) => return -(error as i64),
    };
    let path = owned_path.as_slice();
    let resolved = match resolve_metadata(a[0] as i32, path, true, id) {
        Ok(value) => value,
        Err(error) => return error,
    };
    if let Some(host) = crate::sys::control::resolved(&resolved) {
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
            let stat = match crate::sys::fuse_client::stat(&route, None, None) {
                Ok(stat) => stat,
                Err(error) => return -(error as i64),
            };
            mode = match chmod_mode(&stat, mode, id) {
                Ok(mode) => mode,
                Err(error) => return error,
            };
        }
        return crate::sys::fuse_client::setattr(&route, None, None, Some(mode), None, None, None)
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
    fchmod_as(a, &crate::sys::cred::current())
}

pub(in crate::sys) fn fchmod_as(a: [u64; 6], id: &crate::sys::cred::Identity) -> i64 {
    chmod_fd(a[0] as i32, a[1] as u32, id, false)
}

pub(super) fn chmod_fd(
    fd: i32,
    mode: u32,
    id: &crate::sys::cred::Identity,
    magic_link: bool,
) -> i64 {
    let pin = match crate::sys::fdtab::pin_guest(fd) {
        Ok(pin) => pin,
        Err(error) => return -(error as i64),
    };
    chmod_fd_private(&pin, mode, id, magic_link)
}

pub(super) fn chmod_fd_private(
    pin: &crate::sys::fdtab::Pinned,
    mode: u32,
    id: &crate::sys::cred::Identity,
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
    if !magic_link && crate::sys::fs::is_path_fd(fd) {
        return -(crate::errno::EBADF as i64);
    }
    if let Some(host) = crate::sys::control::path(fd).transpose() {
        let host = match host {
            Ok(host) => host,
            Err(e) => return -(e as i64),
        };
        return chmod_control(&host, mode, id);
    }
    // `anon_inode_setattr`: a bpf object's inode takes no attributes.
    if matches!(
        crate::sys::fdtab::get(fd),
        Some(crate::sys::fdtab::Kind::Bpf(_))
    ) {
        return -(crate::errno::EOPNOTSUPP as i64);
    }
    if let Some(reference) = crate::sys::fdtab::character_reference(fd) {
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
    if let Some(file) = crate::sys::fuse_client::get(fd) {
        let mut mode = mode & 0o7777;
        if file.route.default_permissions {
            let stat =
                match crate::sys::fuse_client::stat(&file.route, Some(file.node), Some(file.fh)) {
                    Ok(stat) => stat,
                    Err(error) => return -(error as i64),
                };
            mode = match chmod_mode(&stat, mode, id) {
                Ok(mode) => mode,
                Err(error) => return error,
            };
        }
        return crate::sys::fuse_client::setattr(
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
