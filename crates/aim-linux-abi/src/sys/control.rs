//! Directory-backed kernel controls. The open description carries position
//! and access flags, while the directory owns the value and permissions.
use super::{
    attrs,
    fdtab::{self, Kind},
    knob::Knob,
};
use crate::{
    errno::{self, Errno},
    vfs,
};
use aim_storage::kernfs;
use std::{
    ffi::{CString, OsStr},
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
    sync::Arc,
};

pub(super) fn error(e: std::io::Error) -> Errno {
    if e.kind() == std::io::ErrorKind::NotFound {
        errno::ENOENT
    } else {
        errno::from_darwin(e.raw_os_error().unwrap_or(libc::EIO))
    }
}
pub(super) fn stat(host: &Path) -> Result<libc::stat, Errno> {
    let parent = host.parent().ok_or(errno::ENOENT)?;
    let dir = CString::new(parent.as_os_str().as_bytes()).map_err(|_| errno::EINVAL)?;
    let mut st = attrs::host_stat(attrs::Host::Path(&dir))?;
    if st.st_mode & libc::S_IFMT != libc::S_IFDIR {
        return Err(errno::ENOTDIR);
    }
    let (attr, len) = kernfs::metadata(host).map_err(error)?;
    st.st_ino = kernfs::ino(st.st_ino, host.file_name().ok_or(errno::ENOENT)?);
    st.st_mode = libc::S_IFREG | attr.mode.unwrap_or(0o644) as u16;
    st.st_uid = attr.uid.unwrap_or(0);
    st.st_gid = attr.gid.unwrap_or(0);
    st.st_nlink = 1;
    st.st_size = len as i64;
    st.st_blocks = 0;
    Ok(st)
}
pub(super) fn resolved(r: &vfs::Resolved) -> Option<&Path> {
    if r.area != vfs::Area::Kernfs && vfs::cgroup(&r.guest).is_none() {
        return None;
    }
    let host = Path::new(OsStr::from_bytes(r.host.as_bytes()));
    kernfs::attrs(host).ok().map(|_| host)
}
pub(super) fn path(fd: i32) -> Option<PathBuf> {
    match fdtab::get(fd)? {
        Kind::Cgroup(open) => Some(open.host()),
        Kind::Knob(k) => match &*k {
            Knob::Control(p) => Some(p.clone()),
            _ => None,
        },
        Kind::Kmsg(open) if matches!(*open, super::kmsg::Open::Proc) => {
            Some(vfs::lookup("/proc/kmsg").0)
        }
        Kind::Path(_) => tag(fd),
        _ => None,
    }
}

const TAG: &std::ffi::CStr = c"dev.aim.control-owner";
pub(super) fn tag(fd: i32) -> Option<PathBuf> {
    let mut b = [0u8; libc::PATH_MAX as usize];
    let n = unsafe { libc::fgetxattr(fd, TAG.as_ptr(), b.as_mut_ptr().cast(), b.len(), 0, 0) };
    (n > 0).then(|| PathBuf::from(OsStr::from_bytes(&b[..n as usize])))
}
pub(super) fn carrier(host: &Path, flags: u64) -> Result<i32, Errno> {
    let fd = vfs::unnamed_control(super::fs::open_flags_to_host(flags))?;
    let b = host.as_os_str().as_bytes();
    // The tag is private to the runtime. An inherited descriptor can
    // recover its control after exec without a host pathname.
    if unsafe { libc::fsetxattr(fd, TAG.as_ptr(), b.as_ptr().cast(), b.len(), 0, 0) } != 0 {
        let e = errno::last();
        unsafe { libc::close(fd) };
        return Err(e);
    }
    if flags & super::fs::O_PATH != 0 {
        fdtab::insert(fd, Kind::Path(fdtab::PathDescription::new(flags)));
    }
    Ok(fd)
}
pub(super) fn open(host: &Path, flags: u64) -> i64 {
    if flags & 0o40000 != 0 {
        return -(errno::ENOTDIR as i64);
    }
    let fd = match carrier(host, flags) {
        Ok(fd) => fd,
        Err(e) => return -(e as i64),
    };
    if flags & super::fs::O_PATH == 0 {
        fdtab::insert(fd, Kind::Knob(Arc::new(Knob::Control(host.to_path_buf()))));
    }
    fd as i64
}
pub(super) fn allowed(fd: i32, write: bool) -> bool {
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    flags >= 0
        && flags & libc::O_ACCMODE
            != if write {
                libc::O_RDONLY
            } else {
                libc::O_WRONLY
            }
}
pub(super) fn io(fd: i32, path: &Path, iov: &[libc::iovec], pos: Option<u64>, write: bool) -> i64 {
    if !allowed(fd, write) {
        return -(errno::EBADF as i64);
    }
    let mut bytes = match kernfs::read(path) {
        Ok(b) => b,
        Err(e) => return -(error(e) as i64),
    };
    let at = if write && unsafe { libc::fcntl(fd, libc::F_GETFL) } & libc::O_APPEND != 0 {
        bytes.len()
    } else if let Some(pos) = pos {
        pos as usize
    } else {
        let off = unsafe { libc::lseek(fd, 0, libc::SEEK_CUR) };
        if off < 0 {
            return -(errno::last() as i64);
        }
        off as usize
    };
    let n = if write {
        let input = user_try!(super::user_memory::gather(iov));
        if input.is_empty() {
            return 0;
        }
        let Some(end) = at.checked_add(input.len()).filter(|n| *n <= 65516) else {
            return -(errno::E2BIG as i64);
        };
        bytes.resize(bytes.len().max(end), 0);
        bytes[at..end].copy_from_slice(&input);
        if let Err(e) = kernfs::write(path, &bytes) {
            return -(error(e) as i64);
        }
        input.len()
    } else {
        user_try!(super::user_memory::scatter(
            iov,
            bytes.get(at..).unwrap_or_default()
        ))
    };
    if pos.is_none() && n > 0 && unsafe { libc::lseek(fd, (at + n) as i64, libc::SEEK_SET) } < 0 {
        return -(errno::last() as i64);
    }
    n as i64
}

pub(super) fn adopt(fd: i32) {
    if !vfs::initialized() || fdtab::get(fd).is_some() {
        return;
    }
    let Some(host) = tag(fd) else { return };
    let Some(guest) = vfs::guest_path_of_host(&host) else {
        return;
    };
    let (resolved, area) = vfs::lookup(&guest);
    if resolved != host || kernfs::attrs(&host).is_err() {
        return;
    }
    if let Some((controller, root)) = vfs::cgroup(&guest) {
        super::cgroup::opened(fd, &host, controller, root);
    } else if area == vfs::Area::Kernfs {
        let kind = if guest == "/proc/kmsg" {
            Kind::Kmsg(Arc::new(super::kmsg::Open::Proc))
        } else {
            Kind::Knob(Arc::new(Knob::Control(host)))
        };
        fdtab::insert(fd, kind);
    }
}
