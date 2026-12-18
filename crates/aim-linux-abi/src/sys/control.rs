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
    sync::{
        Arc,
        atomic::{AtomicI32, AtomicI64, Ordering::Relaxed},
    },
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
    let st = attrs::host_stat(attrs::Host::Path(&dir))?;
    if st.st_mode & libc::S_IFMT != libc::S_IFDIR {
        return Err(errno::ENOTDIR);
    }
    let (attr, len) = kernfs::metadata(host).map_err(error)?;
    Ok(kernfs::control_stat(
        st,
        host.file_name().ok_or(errno::ENOENT)?,
        attr,
        len,
    ))
}
pub(super) fn resolved(r: &vfs::Resolved) -> Option<&Path> {
    if r.area != vfs::Area::Kernfs && vfs::cgroup(&r.guest).is_none() {
        return None;
    }
    let host = Path::new(OsStr::from_bytes(r.host.as_bytes()));
    kernfs::attrs(host).ok().map(|_| host)
}
pub(super) fn path(fd: i32) -> Result<Option<PathBuf>, Errno> {
    let Some(kind) = fdtab::get(fd) else {
        return Ok(None);
    };
    Ok(match kind {
        Kind::Cgroup(open) => Some(open.host()),
        Kind::Knob(k) => match &*k {
            Knob::Control(p) => Some(p.clone()),
            _ => None,
        },
        Kind::Kmsg(open) if matches!(*open, super::kmsg::Open::Proc) => {
            Some(vfs::lookup("/proc/kmsg").0)
        }
        Kind::Path(path) => match &path.reference {
            Some(reference) if reference.is_control() => {
                // A stale reference must never fall through to the backing directory.
                let host = reference.host(fd).map_err(error)?;
                Some(PathBuf::from(OsStr::from_bytes(host.as_bytes())))
            }
            _ => None,
        },
        _ => None,
    })
}

// The Darwin shared-memory object is the open description. Its last
// descriptor releases it, including after fork, exec or SCM_RIGHTS.
const MAGIC: u64 = u64::from_le_bytes(*b"AIMctl01");
const SNAPSHOT: u64 = u64::from_le_bytes(*b"AIMprc02");
const PAGE: usize = 16384;
const _: () = assert!(std::mem::size_of::<Header>() <= PAGE);
#[repr(C)]
struct Header {
    magic: u64,
    size: u64,
    offset: AtomicI64,
    flags: AtomicI32,
    length: u32,
    path: [u8; libc::PATH_MAX as usize],
    task: i32,
    operation: u32,
}

struct Mapping(*mut Header, usize);
impl Mapping {
    fn map(fd: i32) -> Result<Self, Errno> {
        Self::extent(fd, PAGE)
    }
    fn extent(fd: i32, len: usize) -> Result<Self, Errno> {
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd,
                0,
            )
        };
        if ptr == libc::MAP_FAILED {
            return Err(errno::last());
        }
        Ok(Self(ptr.cast(), len))
    }
    fn header(&self) -> &Header {
        // SAFETY: the mapping owns a full page until Drop.
        unsafe { &*self.0 }
    }
}
impl Drop for Mapping {
    fn drop(&mut self) {
        unsafe {
            libc::munmap(self.0.cast(), self.1);
        }
    }
}

fn tag(fd: i32) -> Option<(u64, PathBuf)> {
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(fd, &mut st) } != 0
        || st.st_mode & libc::S_IFMT != 0
        || st.st_size < PAGE as i64
    {
        return None;
    }
    let map = Mapping::map(fd).ok()?;
    let h = map.header();
    if !matches!(h.magic, MAGIC | SNAPSHOT)
        || h.size > (st.st_size as usize - std::mem::size_of::<Header>()) as u64
    {
        return None;
    }
    Some((
        h.magic,
        PathBuf::from(OsStr::from_bytes(h.path.get(..h.length as usize)?)),
    ))
}

pub(super) fn shared(kind: Option<&Kind>) -> bool {
    match kind {
        Some(Kind::Cgroup(_) | Kind::Snapshot(_)) => true,
        Some(Kind::Knob(k)) => matches!(**k, Knob::Control(_)),
        Some(Kind::Kmsg(k)) => matches!(**k, super::kmsg::Open::Proc),
        _ => false,
    }
}

pub(super) fn carrier(host: &Path, flags: u64) -> Result<i32, Errno> {
    if flags & super::fs::O_PATH != 0 {
        return fdtab::PathDescription::open_control(host, flags);
    }
    create(host, flags, None, None)
}

pub(super) fn snapshot(guest: &str, data: &[u8], flags: u64) -> i64 {
    task_snapshot(guest, data, flags, None)
}

pub(super) fn task_snapshot(guest: &str, data: &[u8], flags: u64, owner: Option<Knob>) -> i64 {
    let fd = user_try!(create(Path::new(guest), flags, Some(data), owner));
    fdtab::insert(fd, Kind::Snapshot(guest.into()));
    fd as i64
}

fn create(host: &Path, flags: u64, data: Option<&[u8]>, owner: Option<Knob>) -> Result<i32, Errno> {
    use std::os::fd::{FromRawFd, IntoRawFd, OwnedFd};
    let size = data.map_or(0, |bytes| bytes.len());
    let len = (std::mem::size_of::<Header>() + size).next_multiple_of(PAGE);
    let bytes = host.as_os_str().as_bytes();
    if bytes.len() >= libc::PATH_MAX as usize {
        return Err(errno::from_darwin(libc::ENAMETOOLONG));
    }
    let nonce = unsafe { libc::arc4random() as u64 | ((libc::arc4random() as u64) << 32) };
    let name = CString::new(format!("/aimctl-{nonce:016x}")).unwrap();
    let fd = unsafe {
        libc::shm_open(
            name.as_ptr(),
            libc::O_RDWR | libc::O_CREAT | libc::O_EXCL,
            0o600,
        )
    };
    if fd < 0 {
        return Err(errno::last());
    }
    let owned = unsafe { OwnedFd::from_raw_fd(fd) };
    if unsafe { libc::shm_unlink(name.as_ptr()) } < 0
        || unsafe { libc::ftruncate(fd, len as i64) } < 0
    {
        return Err(errno::last());
    }
    let map = Mapping::extent(fd, len)?;
    // SAFETY: newly created zeroed memory, not yet published.
    let h = unsafe { &mut *map.0 };
    h.magic = if data.is_some() { SNAPSHOT } else { MAGIC };
    h.size = size as u64;
    (h.operation, h.task) = match owner {
        None => (0, 0),
        Some(Knob::Comm(tid)) => (1, tid),
        Some(Knob::OomScoreAdj(pid)) => (2, pid),
        _ => return Err(errno::EINVAL),
    };
    h.flags.store(super::fs::open_flags_to_host(flags), Relaxed);
    h.length = bytes.len() as u32;
    h.path[..bytes.len()].copy_from_slice(bytes);
    if let Some(bytes) = data {
        // The immutable payload follows the header in this private mapping.
        unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), map.0.add(1).cast(), size) };
    }
    let cloexec = if flags & super::fs::O_CLOEXEC != 0 {
        libc::FD_CLOEXEC
    } else {
        0
    };
    if unsafe { libc::fcntl(fd, libc::F_SETFD, cloexec) } < 0 {
        return Err(errno::last());
    }
    Ok(owned.into_raw_fd())
}

pub(super) fn flags(fd: i32, set: Option<i32>) -> Result<i32, Errno> {
    let map = Mapping::map(fd)?;
    let field = &map.header().flags;
    if let Some(value) = set {
        let mask = libc::O_APPEND | libc::O_NONBLOCK | libc::O_ASYNC;
        field.store((field.load(Relaxed) & !mask) | (value & mask), Relaxed);
    }
    Ok(field.load(Relaxed))
}

/// Positional I/O never moves the shared open description.
pub(super) fn at_offset(fd: i32, pos: Option<u64>, op: impl FnOnce(u64) -> i64) -> i64 {
    if let Some(at) = pos {
        return op(at);
    }
    let map = user_try!(Mapping::map(fd));
    let field = &map.header().offset;
    let n = op(field.load(Relaxed) as u64);
    if n > 0 {
        field.fetch_add(n, Relaxed);
    }
    n
}

pub(super) fn seek(fd: i32, path: Option<&Path>, offset: i64, whence: i32) -> i64 {
    let map = user_try!(Mapping::map(fd));
    let field = &map.header().offset;
    let base = match (whence, path) {
        (libc::SEEK_SET, _) => 0,
        (libc::SEEK_CUR, _) => {
            return field
                .try_update(Relaxed, Relaxed, |old| {
                    old.checked_add(offset).filter(|n| *n >= 0)
                })
                .map_or(-(errno::EINVAL as i64), |old| old + offset);
        }
        (libc::SEEK_END, None) if map.header().magic == SNAPSHOT => map.header().size as i64,
        (libc::SEEK_END, Some(path)) => user_try!(stat(path)).st_size,
        _ => return -(errno::EINVAL as i64),
    };
    let Some(next) = base.checked_add(offset).filter(|n| *n >= 0) else {
        return -(errno::EINVAL as i64);
    };
    field.store(next, Relaxed);
    next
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
    flags(fd, None).is_ok_and(|mode| permits(mode, write))
}
fn permits(flags: i32, write: bool) -> bool {
    flags & libc::O_ACCMODE
        != if write {
            libc::O_RDONLY
        } else {
            libc::O_WRONLY
        }
}
pub(super) fn io(fd: i32, path: &Path, iov: &[libc::iovec], pos: Option<u64>, write: bool) -> i64 {
    let map = user_try!(Mapping::map(fd));
    let h = map.header();
    if !permits(h.flags.load(Relaxed), write) {
        return -(errno::EBADF as i64);
    }
    let mut bytes = match kernfs::read(path) {
        Ok(b) => b,
        Err(e) => return -(error(e) as i64),
    };
    let append = write && h.flags.load(Relaxed) & libc::O_APPEND != 0;
    let at = if append {
        bytes.len()
    } else if let Some(pos) = pos {
        pos as usize
    } else {
        h.offset.load(Relaxed) as usize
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
    if pos.is_none() && n > 0 {
        if append {
            h.offset.store((at + n) as i64, Relaxed);
        } else {
            h.offset.fetch_add(n as i64, Relaxed);
        }
    }
    n as i64
}

pub(super) fn snapshot_stat(fd: i32) -> Result<libc::stat, Errno> {
    let mut st = attrs::host_stat(attrs::Host::Fd(fd))?;
    let map = Mapping::map(fd)?;
    let h = map.header();
    if h.magic != SNAPSHOT
        || h.size > (st.st_size as usize).saturating_sub(std::mem::size_of::<Header>()) as u64
    {
        return Err(errno::EIO);
    }
    st.st_mode = libc::S_IFREG | if h.operation == 0 { 0o444 } else { 0o644 };
    st.st_size = h.size as i64;
    st.st_nlink = 1;
    Ok(st)
}

pub(super) fn snapshot_write(fd: i32, iov: &[libc::iovec]) -> i64 {
    let map = user_try!(Mapping::map(fd));
    let h = map.header();
    if !permits(h.flags.load(Relaxed), true) {
        return -(errno::EBADF as i64);
    }
    let owner = match h.operation {
        1 => Knob::Comm(h.task),
        2 => Knob::OomScoreAdj(h.task),
        _ => return -(errno::EBADF as i64),
    };
    super::knob::write(fd, &owner, iov)
}

pub(super) fn snapshot_read(fd: i32, iov: &[libc::iovec], pos: Option<u64>) -> i64 {
    let size = user_try!(snapshot_stat(fd)).st_size as usize;
    let map = user_try!(Mapping::extent(fd, std::mem::size_of::<Header>() + size));
    if !permits(map.header().flags.load(Relaxed), false) {
        return -(errno::EBADF as i64);
    }
    // The length was checked against the pinned object's size above.
    let data = unsafe { std::slice::from_raw_parts(map.0.add(1).cast::<u8>(), size) };
    let field = &map.header().offset;
    // Reserve before copying so racing aliases never receive the same range.
    let count = iov.iter().fold(0usize, |n, v| n.saturating_add(v.iov_len));
    let at = match pos {
        Some(offset) => offset as usize,
        None => match field.try_update(Relaxed, Relaxed, |old| {
            if old as usize >= size || count == 0 {
                return None;
            }
            Some((old as usize).saturating_add(count).min(size) as i64)
        }) {
            Ok(old) => old as usize,
            Err(_) => return 0,
        },
    };
    let end = at.saturating_add(count).min(size);
    if at >= end {
        return 0;
    }
    match super::user_memory::scatter(iov, &data[at..end]) {
        Ok(n) => n as i64,
        Err(e) => {
            if pos.is_none() {
                // Only undo this reservation while it is still the latest one.
                let _ = field.compare_exchange(end as i64, at as i64, Relaxed, Relaxed);
            }
            -(e as i64)
        }
    }
}

pub(super) fn adopt(fd: i32) {
    if !vfs::initialized() || fdtab::get(fd).is_some() {
        return;
    }
    let Some((magic, host)) = tag(fd) else { return };
    if magic == SNAPSHOT {
        if let Some(name) = host.to_str().filter(|p| p.starts_with("/proc/")) {
            fdtab::insert(fd, Kind::Snapshot(name.into()));
        }
        return;
    }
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
