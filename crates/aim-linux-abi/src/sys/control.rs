//! Directory-backed kernel controls. The open description carries position
//! and access flags, while the directory owns the value and permissions.
use super::{
    attrs,
    fdtab::{self, Kind},
    knob::{Knob, Reply},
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
        Arc, OnceLock,
        atomic::{
            AtomicI32, AtomicI64, AtomicU64,
            Ordering::{Acquire, Relaxed, Release},
        },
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
        Kind::Control(path) => Some((*path).clone()),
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
const PROC_MEM: u64 = u64::from_le_bytes(*b"AIMmem01");
const MAGIC: u64 = u64::from_le_bytes(*b"AIMctl01");
const SNAPSHOT: u64 = u64::from_le_bytes(*b"AIMprc03");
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
    owner_len: u32,
    reply: AtomicU64,
    reply_kind: AtomicI32,
    position_owner: AtomicI32,
}

impl Header {
    // Each reply is a scalar or the fixed SELinux access decision. Publish
    // the scalar atomically so an interrupted writer cannot strand readers.
    fn reply(&self) -> Option<Vec<u8>> {
        match self.reply_kind.load(Acquire) {
            1 => Some(format!("{}\n", self.reply.load(Relaxed)).into_bytes()),
            2 => Some(format!("{}\n", self.reply.load(Relaxed) as i64).into_bytes()),
            3 => Some(super::selinuxfs::access_reply()),
            _ => None,
        }
    }

    // Page-sized snapshots keep their contents on a separate mappable page.
    fn payload_start(&self) -> usize {
        if self.size == PAGE as u64 && self.owner_len == 0 {
            PAGE
        } else {
            std::mem::size_of::<Header>()
        }
    }
    fn len(&self) -> i64 {
        self.reply().map_or(self.size as i64, |v| v.len() as i64)
    }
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
    fn snapshot(fd: i32) -> Result<Self, Errno> {
        let stat = attrs::host_stat(attrs::Host::Fd(fd))?;
        if stat.st_size < PAGE as i64 {
            return Err(errno::EIO);
        }
        let map = Self::extent(fd, stat.st_size as usize)?;
        let h = map.header();
        if h.magic != SNAPSHOT
            || h.size.saturating_add(u64::from(h.owner_len)) > map.payload().len() as u64
        {
            return Err(errno::EIO);
        }
        Ok(map)
    }

    fn payload(&self) -> &[u8] {
        // SAFETY: only the header is mutable. The extent includes its padding.
        unsafe {
            let start = self.header().payload_start();
            std::slice::from_raw_parts(self.0.cast::<u8>().add(start), self.1 - start)
        }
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

// SAFETY: the mapping belongs to no thread. Processes sharing the open
// description change its header only through atomics.
unsafe impl Send for Mapping {}
unsafe impl Sync for Mapping {}

/// An open synthetic file. It keeps the mapping of its shared object, which
/// a small read would otherwise map and unmap whole.
pub struct Snapshot {
    pub(super) name: Box<str>,
    map: OnceLock<Mapping>,
}
impl Snapshot {
    /// One received or restored by descriptor: mapped at its first use.
    pub(super) fn named(name: &str) -> Arc<Self> {
        Arc::new(Self {
            name: name.into(),
            map: OnceLock::new(),
        })
    }

    /// The mapping of `fd`, a descriptor of this file.
    fn mapping(&self, fd: i32) -> Result<&Mapping, Errno> {
        if let Some(map) = self.map.get() {
            return Ok(map);
        }
        let map = Mapping::snapshot(fd)?;
        Ok(self.map.get_or_init(|| map))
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
        Some(Kind::Cgroup(_) | Kind::Snapshot(_) | Kind::Control(_)) => true,
        Some(Kind::Kmsg(k)) => matches!(**k, super::kmsg::Open::Proc),
        _ => false,
    }
}

pub(super) fn carrier(host: &Path, flags: u64) -> Result<i32, Errno> {
    if flags & super::fs::O_PATH != 0 {
        return fdtab::PathDescription::open_control(host, flags);
    }
    create(host, flags, None, None, MAGIC).map(|(fd, _)| fd)
}

pub(super) fn snapshot(guest: &str, data: &[u8], flags: u64) -> i64 {
    transaction(guest, data, flags, None)
}

pub(super) fn transaction(guest: &str, data: &[u8], flags: u64, owner: Option<Knob>) -> i64 {
    let (fd, map) = user_try!(create(Path::new(guest), flags, Some(data), owner, SNAPSHOT));
    let open = Snapshot {
        name: guest.into(),
        map: map.into(),
    };
    fdtab::insert(fd, Kind::Snapshot(Arc::new(open)));
    fd as i64
}

fn create(
    host: &Path,
    flags: u64,
    data: Option<&[u8]>,
    owner: Option<Knob>,
    magic: u64,
) -> Result<(i32, Mapping), Errno> {
    use std::os::fd::{AsRawFd, IntoRawFd};
    let size = data.map_or(0, |bytes| bytes.len());
    let mut writer = super::fork_state::Writer::default();
    if let Some(k) = owner {
        super::knob::save(&k, &mut writer);
    }
    let owner = writer.into_bytes();
    let len = (std::mem::size_of::<Header>() + owner.len() + size).next_multiple_of(PAGE);
    let bytes = host.as_os_str().as_bytes();
    if bytes.len() >= libc::PATH_MAX as usize {
        return Err(errno::from_darwin(libc::ENAMETOOLONG));
    }
    let owned = super::shared_object::create(len)?;
    let fd = owned.as_raw_fd();
    let map = Mapping::extent(fd, len)?;
    // SAFETY: newly created zeroed memory, not yet published.
    let h = unsafe { &mut *map.0 };
    h.magic = magic;
    h.size = size as u64;
    h.owner_len = owner.len().try_into().map_err(|_| errno::E2BIG)?;
    h.flags.store(super::fs::open_flags_to_host(flags), Relaxed);
    h.length = bytes.len() as u32;
    h.path[..bytes.len()].copy_from_slice(bytes);
    if let Some(bytes) = data {
        // The immutable payload follows the header in this private mapping.
        unsafe {
            let dest = map.0.cast::<u8>().add(h.payload_start());
            std::ptr::copy_nonoverlapping(owner.as_ptr(), dest, owner.len());
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), dest.add(owner.len()), size);
        }
    }
    let cloexec = if flags & super::fs::O_CLOEXEC != 0 {
        libc::FD_CLOEXEC
    } else {
        0
    };
    if unsafe { libc::fcntl(fd, libc::F_SETFD, cloexec) } < 0 {
        return Err(errno::last());
    }
    Ok((owned.into_raw_fd(), map))
}

pub(super) fn proc_mem(flags: u64, identity: &[u8; 36]) -> Result<i32, Errno> {
    create(Path::new(""), flags, Some(identity), None, PROC_MEM).map(|(fd, _)| fd)
}

pub(super) fn proc_identity(fd: i32) -> Result<[u8; 36], Errno> {
    let st = attrs::host_stat(attrs::Host::Fd(fd))?;
    if st.st_mode & libc::S_IFMT != 0 || st.st_size != PAGE as i64 {
        return Err(errno::EINVAL);
    }
    let map = Mapping::map(fd)?;
    if map.header().magic != PROC_MEM || map.header().size != 36 {
        return Err(errno::EINVAL);
    }
    Ok(map.payload()[..36].try_into().unwrap())
}

/// Serialize seek and the entire remote transfer across open-description aliases.
pub(super) struct PositionLock(Mapping);
impl PositionLock {
    pub(super) fn new(fd: i32) -> Result<Self, Errno> {
        let map = Mapping::map(fd)?;
        if map.header().magic != PROC_MEM {
            return Err(errno::EIO);
        }
        let owner = &map.header().position_owner;
        let pid = unsafe { libc::getpid() };
        while let Err(other) = owner.compare_exchange(0, pid, Acquire, Relaxed) {
            if other != pid && unsafe { libc::kill(other, 0) } < 0 && errno::last() == errno::ESRCH
            {
                let _ = owner.compare_exchange(other, 0, Release, Relaxed);
            }
            std::thread::yield_now();
        }
        Ok(Self(map))
    }
    pub(super) fn get(&self) -> u64 {
        self.0.header().offset.load(Relaxed) as u64
    }
    pub(super) fn set(&self, pos: u64) {
        self.0.header().offset.store(pos as i64, Relaxed);
    }
}
impl Drop for PositionLock {
    fn drop(&mut self) {
        self.0.header().position_owner.store(0, Release);
    }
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
        (libc::SEEK_END, None) if map.header().magic == SNAPSHOT => map.header().len(),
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
        fdtab::insert(fd, Kind::Control(Arc::new(host.to_path_buf())));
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
    st.st_mode = libc::S_IFREG | if h.owner_len == 0 { 0o444 } else { 0o644 };
    st.st_size = h.len();
    st.st_nlink = 1;
    Ok(st)
}

pub(super) fn snapshot_write(open: &Snapshot, fd: i32, iov: &[libc::iovec]) -> i64 {
    let map = user_try!(open.mapping(fd));
    let h = map.header();
    if !permits(h.flags.load(Relaxed), true) || h.owner_len == 0 {
        return -(errno::EBADF as i64);
    }
    let bytes = &map.payload()[..h.owner_len as usize];
    let mut reader = super::fork_state::Reader::new(bytes);
    let Some(owner) = super::knob::load(&mut reader).filter(|_| reader.ok()) else {
        return -(errno::EIO as i64);
    };
    let req = user_try!(super::user_memory::gather(iov));
    if let Some(reply) = user_try!(owner.request(&req)) {
        let (kind, value) = match reply {
            Reply::Unsigned(v) => (1, v),
            Reply::Signed(v) => (2, v as u64),
            Reply::Access => (3, 0),
        };
        h.reply.store(value, Relaxed);
        h.reply_kind.store(kind, Release);
        h.offset.store(0, Release);
    }
    req.len() as i64
}

pub(super) fn snapshot_read(
    open: &Snapshot,
    fd: i32,
    iov: &[libc::iovec],
    pos: Option<u64>,
) -> i64 {
    let map = user_try!(open.mapping(fd));
    let h = map.header();
    if !permits(h.flags.load(Relaxed), false) {
        return -(errno::EBADF as i64);
    }
    let reply = h.reply();
    let data = reply
        .as_deref()
        .unwrap_or_else(|| &map.payload()[h.owner_len as usize..][..h.size as usize]);
    let size = data.len();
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
        if let Some(name) = host
            .to_str()
            .filter(|p| p.starts_with("/proc/") || p.starts_with("/sys/"))
        {
            fdtab::insert(fd, Kind::Snapshot(Snapshot::named(name)));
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
            Kind::Control(Arc::new(host))
        };
        fdtab::insert(fd, kind);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn small_reads_share_one_mapping_and_the_position() {
        let (_guard, _root) = crate::vfs::test_view();
        let data: Vec<u8> = (0..3 * PAGE + 100).map(|i| i as u8).collect();
        let fd = super::super::shared_files::opened(snapshot("/proc/self/smaps", &data, 0)) as i32;
        assert!(fd >= 0, "{fd}");
        let Some(Kind::Snapshot(open)) = fdtab::get(fd) else {
            panic!("not a snapshot");
        };
        let mapped = open.mapping(fd).unwrap().0;
        // A process that received the descriptor maps it itself.
        let received = Snapshot::named(&open.name);
        let mut out = Vec::new();
        loop {
            let mut part = [0u8; 1000];
            let iov = [libc::iovec {
                iov_base: part.as_mut_ptr().cast(),
                iov_len: part.len(),
            }];
            let from = if out.len() % 2000 == 0 {
                &open
            } else {
                &received
            };
            let n = snapshot_read(from, fd, &iov, None);
            assert!(n >= 0, "{n}");
            if n == 0 {
                break;
            }
            out.extend_from_slice(&part[..n as usize]);
        }
        assert!(out == data);
        assert_eq!(open.mapping(fd).unwrap().0, mapped);
        assert_ne!(received.mapping(fd).unwrap().0, mapped);
        assert_eq!(super::super::fs::close([fd as u64, 0, 0, 0, 0, 0]), 0);
    }
}
