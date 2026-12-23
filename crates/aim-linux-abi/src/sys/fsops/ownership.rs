//! `chown` and its variants.

use super::metadata::{is_socket_file, metadata_anchor};
use super::mode::change_control;
use super::*;

fn chown_change(
    stat: &libc::stat,
    uid: u64,
    gid: u64,
    id: &crate::sys::cred::Identity,
) -> Result<Attr, i64> {
    let mut change = owner(uid, gid);
    if (change.uid.is_some() || change.gid.is_some()) && crate::sys::fileattr::fixed(stat) {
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

pub(super) fn kill_file_capabilities(host: Host, stat: &libc::stat) -> Result<(), i64> {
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

pub(super) fn owner(uid: u64, gid: u64) -> Attr {
    let id = |value: u64| (value as u32 != u32::MAX).then_some(value as u32);
    Attr {
        uid: id(uid),
        gid: id(gid),
        mode: None,
    }
}

pub fn fchownat(a: [u64; 6]) -> i64 {
    fchownat_as(a, &crate::sys::cred::current())
}

pub(super) fn fchownat_as(a: [u64; 6], id: &crate::sys::cred::Identity) -> i64 {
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
    if let Some(host) = crate::sys::control::resolved(&resolved) {
        return change_control(host, |st| chown_change(st, uid, gid, id));
    }
    if let Some(route) = vfs::fuse_route(&resolved.guest) {
        let mut change = owner(uid, gid);
        if route.default_permissions {
            let stat = match crate::sys::fuse_client::stat(&route, None, None) {
                Ok(stat) => stat,
                Err(error) => return -(error as i64),
            };
            change = match chown_change(&stat, uid, gid, id) {
                Ok(change) => change,
                Err(error) => return error,
            };
        }
        return crate::sys::fuse_client::setattr(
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
    fchown_as(a, &crate::sys::cred::current())
}

pub(in crate::sys) fn fchown_as(a: [u64; 6], id: &crate::sys::cred::Identity) -> i64 {
    fchown_fd_as(a, id, false)
}

pub(super) fn fchown_fd_as(a: [u64; 6], id: &crate::sys::cred::Identity, allow_path: bool) -> i64 {
    let pin = match crate::sys::fdtab::pin_guest(a[0] as i32) {
        Ok(pin) => pin,
        Err(error) => return -(error as i64),
    };
    let fd = pin.descriptor().as_raw_fd();
    if !allow_path && crate::sys::fs::is_path_fd(fd) {
        return -(crate::errno::EBADF as i64);
    }
    if let Some(host) = crate::sys::control::path(fd).transpose() {
        let host = match host {
            Ok(host) => host,
            Err(e) => return -(e as i64),
        };
        return change_control(&host, |st| chown_change(st, a[1], a[2], id));
    }
    if matches!(
        crate::sys::fdtab::get(fd),
        Some(crate::sys::fdtab::Kind::Bpf(_))
    ) {
        return -(crate::errno::EOPNOTSUPP as i64);
    }
    if let Some(reference) = crate::sys::fdtab::character_reference(fd) {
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
    if let Some(file) = crate::sys::fuse_client::get(fd) {
        let mut change = owner(a[1], a[2]);
        if file.route.default_permissions {
            let stat =
                match crate::sys::fuse_client::stat(&file.route, Some(file.node), Some(file.fh)) {
                    Ok(stat) => stat,
                    Err(error) => return -(error as i64),
                };
            change = match chown_change(&stat, a[1], a[2], id) {
                Ok(change) => change,
                Err(error) => return error,
            };
        }
        return crate::sys::fuse_client::setattr(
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
    match crate::sys::net::is_socket_inode(fd) {
        Err(error) => return -(error as i64),
        Ok(true) => {
            return crate::sys::net::with_socket_inode(fd, |stat, attributes| {
                let change = chown_change(stat, a[1], a[2], id)
                    .map_err(|error| (-error) as crate::errno::Errno)?;
                attributes.uid = change.uid.or(attributes.uid);
                attributes.gid = change.gid.or(attributes.gid);
                attributes.mode = change.mode.or(attributes.mode);
                Ok(change.uid)
            })
            .map(|uid| {
                if let Some(uid) = uid {
                    crate::sys::net::socket_chowned(fd, uid);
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
