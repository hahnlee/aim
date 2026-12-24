//! `bpf(2)`: shared maps and cgroup socket program execution (ADR 0012).
//!
//! Android's network stack keeps its state in eBPF maps that the loader
//! (NetBpfLoad) creates and pins under `/sys/fs/bpf`, and that netd,
//! system_server (BpfNetMaps, TrafficStats) and the DnsResolver open and
//! read. Attached cgroup create/bind programs run in the socket owner;
//! traffic counters are filled there too. Other hooks remain #2268.
//!
//! Maps and programs live in boot-owned shared memory. A pin is an empty inode in the bpffs
//! area of the path map that names it in a host attribute the guest cannot
//! set (`bpf_object::pin`), and `BPF_OBJ_GET` opens the object it names, so
//! any process that holds the fd (by fork, SCM_RIGHTS or binder) reaches the
//! same object. As bpffs, the area makes no other files (`fs::openat`). A map
//! file is its data (at offset 0, so a ring buffer's mmap sees the kernel
//! layout) followed by a header (`aim_storage::bpf_object`, which host
//! services read too); processes map it shared and serialize updates with
//! a spin lock in the header.
//!
//! Supported map types: arrays and hashes, with their per-CPU and LRU
//! variants (an LRU hash fails with E2BIG when full), maps of programs,
//! maps and devices (holding what userspace stored), LPM tries as
//! exact-match hashes, and ring buffers for mmap (no producer ever writes
//! them).

use std::collections::HashMap;
use std::ffi::CString;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, AtomicU64};
use std::sync::{Arc, Mutex, OnceLock};

use super::fdtab;
use crate::errno::{self, E2BIG, EBADF, EEXIST, EFAULT, EINVAL, ENOENT, EPERM};
use crate::vfs::{self, LINUX_AT_FDCWD};
use aim_storage::bpf_object::*;
use aim_storage::private_fd::PrivateFile;
use std::os::fd::AsRawFd;

mod fdinfo;
mod sock_create;
pub(super) use fdinfo::fdinfo;
pub(crate) use sock_create::{bind as socket_bind, create as socket_create};

const MAP_CREATE: u64 = 0;
const MAP_LOOKUP_ELEM: u64 = 1;
const MAP_UPDATE_ELEM: u64 = 2;
const MAP_DELETE_ELEM: u64 = 3;
const MAP_GET_NEXT_KEY: u64 = 4;
const PROG_LOAD: u64 = 5;
const OBJ_PIN: u64 = 6;
const OBJ_GET: u64 = 7;
const PROG_ATTACH: u64 = 8;
const PROG_DETACH: u64 = 9;
const OBJ_GET_INFO_BY_FD: u64 = 15;
const BTF_LOAD: u64 = 18;
const MAP_FREEZE: u64 = 22;
const LINK_CREATE: u64 = 28;

// Object ids are scoped to the boot. Retain the arena while Map pointers live.
static MAPPED: Mutex<Option<HashMap<u64, (Map, Object)>>> = Mutex::new(None);
/// The runtime directory, a standalone run's process table (which goes with
/// its init), or for a unit test, which has neither, one of its own.
pub(super) fn objects_dir() -> PathBuf {
    let owner = vfs::runtime_dir().or_else(|| super::cred::by_pid_dir().map(PathBuf::as_path));
    owner.map(Path::to_owned).unwrap_or_else(|| {
        let dir = std::env::temp_dir().join(format!("linux-abi-bpf-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        dir
    })
}
fn create_object(header: Header, data_len: usize, initial: Option<&[u8]>, access: i32) -> i64 {
    let result = Object::create(&objects_dir(), header, data_len, initial).and_then(|obj| {
        let id = obj.id();
        PrivateFile::allocate(|| description(id, access)).map(|file| (file, id))
    });
    match result {
        Ok((file, id)) => publish_object(file.as_raw_fd(), id, access),
        Err(e) => -(io_errno(e) as i64),
    }
}
fn io_errno(error: std::io::Error) -> errno::Errno {
    errno::from_darwin(error.raw_os_error().unwrap_or(libc::EIO))
}

// Darwin retains the anonymous description name across SCM_RIGHTS and exec.
// Its access mode belongs to the description, independent of the shared map.
fn description(id: u32, access: i32) -> std::io::Result<std::fs::File> {
    aim_storage::shm::create(&format!("bp{access}{id:08x}"), 1)
}
fn token(fd: i32) -> Option<(u32, i32)> {
    let mut st = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(fd, &mut st) } != 0 {
        return None;
    }
    if st.st_mode & libc::S_IFMT == libc::S_IFREG && st.st_size == 0 {
        let id = pin_id(fd)?;
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        return (flags >= 0 && flags & libc::O_EVTONLY == 0)
            .then_some((id, flags & libc::O_ACCMODE));
    }
    if st.st_mode & libc::S_IFMT != 0 {
        return None;
    }
    let name = aim_storage::shm::name(fd)?;
    let key = name.strip_prefix("/bp")?.split_once('-')?.0;
    if key.len() != 9 || !key.is_ascii() {
        return None;
    }
    let access = key[..1].parse().ok()?;
    if !matches!(access, libc::O_RDONLY | libc::O_WRONLY | libc::O_RDWR) {
        return None;
    }
    Some((u32::from_str_radix(&key[1..], 16).ok()?, access))
}
pub(super) fn backing(fd: i32) -> Option<Object> {
    Object::get(&objects_dir(), token(fd)?.0).ok()
}
/// The name the object's fd has in `/proc/self/fd`.
pub(super) fn anon_name(fd: i32) -> Option<&'static str> {
    match read_header(fd)?.0.kind {
        KIND_MAP => Some("anon_inode:bpf-map"),
        KIND_PROG => Some("anon_inode:bpf-prog"),
        KIND_BTF => Some("anon_inode:btf"),
        _ => None,
    }
}
pub(super) fn access_of(fd: i32) -> i32 {
    token(fd).map_or(-1, |x| x.1)
}
/// `bpf_get_file_flag`: the access `BPF_F_RDONLY` or `BPF_F_WRONLY` asks.
fn file_access(flags: u32) -> Result<i32, i64> {
    match flags & (F_RDONLY | F_WRONLY) {
        F_RDONLY => Ok(libc::O_RDONLY),
        F_WRONLY => Ok(libc::O_WRONLY),
        0 => Ok(libc::O_RDWR),
        _ => Err(-(EINVAL as i64)),
    }
}
/// Duplicate a fully initialized private description into a new guest
/// slot, an object's (`fdtab::Kind::Bpf`) before the guest can reach it.
fn publish_object(private: i32, id: u32, access: i32) -> i64 {
    publish_object_with(private, id, access, fdtab::publish_typed_guest)
}
fn publish_object_with(
    private: i32,
    id: u32,
    access: i32,
    publish: impl FnOnce(i32) -> Result<(), errno::Errno>,
) -> i64 {
    let _guard = fdtab::lifecycle();
    let fd = unsafe { libc::fcntl(private, libc::F_DUPFD_CLOEXEC, 0) };
    if fd < 0 {
        return -(errno::last() as i64);
    }
    fdtab::insert(fd, fdtab::Kind::Bpf(Description::new(id, access)));
    match publish(fd) {
        Ok(()) => fd as i64,
        Err(error) => {
            fdtab::on_close(fd);
            unsafe {
                libc::close(fd);
            }
            -(error as i64)
        }
    }
}

/// An object's fd that arrived (by exec, binder or `SCM_RIGHTS`) as a
/// plain fd.
pub(super) fn adopt(fd: i32) {
    if let Some(open) = Description::from_fd(fd) {
        fdtab::insert(fd, fdtab::Kind::Bpf(open));
    }
}

/// `BPF_F_MMAPABLE`.
const F_MMAPABLE: u32 = 1 << 10;
/// The kernel's ENOTSUPP, which `bpf_map_mmap` returns for maps without
/// an mmap.
const ENOTSUPP: i64 = 524;

/// `bpf_map_mmap`: the pieces of object file `fd` that a guest mmap of
/// `len` bytes (whole pages) at offset `offset` maps, in order, as (file
/// offset, length). Only an mmapable array's values and a ring buffer's
/// position pages and data are mapped, never the header after them; a ring
/// buffer's data follows itself again, as the kernel maps it twice so that
/// a record that wraps reads whole.
pub(super) fn mmap_pieces(
    fd: i32,
    offset: u64,
    len: u64,
    write: bool,
    shared: bool,
) -> Result<Vec<(u64, u64)>, i64> {
    // `do_mmap`: the file's access, then whether it maps at all.
    let access = access_of(fd);
    if access == libc::O_WRONLY || shared && write && access == libc::O_RDONLY {
        return Err(-(errno::EACCES as i64));
    }
    let (h, st) = read_header(fd).ok_or(-(EBADF as i64))?;
    if h.kind != KIND_MAP {
        return Err(-(errno::ENODEV as i64));
    }
    let map = mapped(fd)?;
    let p = map.params();
    if !matches!(p.ty, ARRAY | RINGBUF) {
        return Err(-ENOTSUPP);
    }
    if !shared {
        return Err(-(EINVAL as i64));
    }
    if write && map.frozen() {
        return Err(-(EPERM as i64));
    }
    if write && p.flags & F_RDONLY_PROG != 0 {
        return Err(-(errno::EACCES as i64));
    }
    let data = (st.st_size as u64).saturating_sub(HEADER as u64);
    let end = offset.checked_add(len).ok_or(-(EINVAL as i64))?;
    if p.ty == ARRAY {
        // `array_map_mmap`.
        if p.flags & F_MMAPABLE == 0 || end > data {
            return Err(-(EINVAL as i64));
        }
        return Ok(vec![(offset, len)]);
    }
    // `ringbuf_map_mmap_kern`: only the consumer page is writable.
    if write && (offset != 0 || len != PAGE as u64) {
        return Err(-(EPERM as i64));
    }
    let size = p.max_entries as u64;
    if end > data + size {
        return Err(-(EINVAL as i64));
    }
    let again = offset.max(data);
    let mut pieces = Vec::new();
    if offset < data {
        pieces.push((offset, end.min(data) - offset));
    }
    if end > data {
        pieces.push((again - size, end - again));
    }
    Ok(pieces)
}

/// `bpf_map_poll`: the epoll events of object `fd` now. A ring buffer is
/// readable while its producer is ahead of its consumer
/// (`ringbuf_map_poll_kern`); a map without a `map_poll` reports EPOLLERR.
/// None for a program or BTF, whose file has no poll (`file_can_poll`).
pub(super) fn poll(fd: i32) -> Option<u32> {
    const EPOLLIN: u32 = 0x1;
    const EPOLLERR: u32 = 0x8;
    const EPOLLRDNORM: u32 = 0x40;
    let (h, _) = read_header(fd)?;
    if h.kind != KIND_MAP {
        return None;
    }
    Some(match mapped(fd).ok()?.ring_available() {
        Some(0) => 0,
        Some(_) => EPOLLIN | EPOLLRDNORM,
        None => EPOLLERR,
    })
}

/// The header of object file `fd`, if it is one.
fn read_header(fd: i32) -> Option<(Header, libc::stat)> {
    let obj = backing(fd)?;
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    st.st_size = obj.size() as i64;
    st.st_ino = obj.id() as u64;
    Some((obj.header()?, st))
}
/// An open BPF file fixes the object and its access mode. The first
/// element operation resolves the map; MAPPED pins its storage for life.
pub struct Description {
    id: u32,
    pub(super) access: i32,
    map: OnceLock<Kernel>,
}

impl Description {
    fn new(id: u32, access: i32) -> Arc<Self> {
        Arc::new(Self {
            id,
            access,
            map: OnceLock::new(),
        })
    }

    pub(super) fn from_fd(fd: i32) -> Option<Arc<Self>> {
        let (id, access) = token(fd)?;
        Some(Self::new(id, access))
    }

    fn map(&self) -> Result<Map, i64> {
        if let Some(kernel) = self.map.get() {
            return Ok(kernel.0);
        }
        let obj = Object::get(&objects_dir(), self.id).map_err(|e| -(io_errno(e) as i64))?;
        let map = mapped_object(obj)?;
        Ok(self.map.get_or_init(|| Kernel(map)).0)
    }
}

/// Release the fd before guest memory access or waiting for the map lock.
fn with_map<R>(fd: i32, f: impl FnOnce(&Map, i32) -> Result<R, i64>) -> Result<R, i64> {
    let open = fdtab::bpf_description(fd).map_err(|e| -(e as i64))?;
    f(&open.map()?, open.access)
}

/// The map behind `fd`, mapped into this process once.
fn mapped(fd: i32) -> Result<Map, i64> {
    mapped_object(backing(fd).ok_or(-(EBADF as i64))?)
}
fn mapped_object(obj: Object) -> Result<Map, i64> {
    let mut g = MAPPED.lock().unwrap();
    let maps = g.get_or_insert_with(HashMap::new);
    if let Some((map, _)) = maps.get(&obj.address()) {
        return Ok(*map);
    }
    let map = unsafe { Map::from_raw(obj.address(), obj.size()) }.ok_or(-(EINVAL as i64))?;
    maps.insert(obj.address(), (map, obj));
    Ok(map)
}
/// A map as the kernel's programs reach it: what `bpf_map_lookup_elem`
/// and `bpf_map_update_elem` do from a program, for the effects the layer
/// provides in their place (`net::traffic`). Programs write frozen maps,
/// and see one CPU's value of a per-CPU map (the first's, here).
#[derive(Clone, Copy)]
pub(super) struct Kernel(Map);

// SAFETY: MAPPED pins each extent. Kernel accesses values only under the shared map lock.
unsafe impl Sync for Kernel {}
impl Kernel {
    /// The map pinned at guest `path`, if there is one.
    pub(super) fn pinned(path: &[u8]) -> Option<Kernel> {
        let r = vfs::resolve(LINUX_AT_FDCWD, path, true).ok()?;
        let host = std::path::Path::new(std::ffi::OsStr::from_bytes(r.host.as_bytes()));
        let path = object(host, &objects_dir()).ok()?;
        mapped_object(Object::by_key(&path).ok()?).ok().map(Kernel)
    }

    /// The map behind `fd`, if it is one.
    #[cfg(test)]
    pub(super) fn of(fd: i32) -> Option<Kernel> {
        mapped(fd).ok().map(Kernel)
    }

    /// The value of `key`.
    pub(super) fn lookup(&self, key: &[u8]) -> Option<Vec<u8>> {
        let m = &self.0;
        if key.len() != m.params().key_size as usize {
            return None;
        }
        let _g = m.lock();
        let v = m.find(key)?;
        // SAFETY: the value in the mapping.
        Some(unsafe { std::slice::from_raw_parts(v, m.params().value_size as usize) }.to_vec())
    }

    /// Run `f` on the value of `key`, created zeroed (BPF_NOEXIST) when the
    /// map has no such key and room for it. False: no such element.
    pub(super) fn update(&self, key: &[u8], f: impl FnOnce(&mut [u8])) -> bool {
        let m = &self.0;
        if key.len() != m.params().key_size as usize {
            return false;
        }
        let _g = m.lock();
        let v = if hashed(m.params().ty) {
            match m.probe(key) {
                Ok(i) => m.value_of(i),
                Err(_) => match m.claim(key, BPF_NOEXIST) {
                    Ok(i) => {
                        let v = m.value_of(i);
                        // SAFETY: the new slot's value.
                        unsafe { std::ptr::write_bytes(v, 0, m.value_len()) };
                        v
                    }
                    Err(_) => return false,
                },
            }
        } else {
            match m.find(key) {
                Some(v) => v,
                None => return false,
            }
        };
        // SAFETY: the value in the mapping, under the map's lock.
        f(unsafe { std::slice::from_raw_parts_mut(v, m.params().value_size as usize) });
        true
    }
}

/// Copy `len` guest bytes at `p`.
fn guest_bytes(p: u64, len: usize) -> Result<Vec<u8>, i64> {
    if p == 0 && len != 0 {
        return Err(-(EFAULT as i64));
    }
    // SAFETY: guest buffer of `len` bytes.
    Ok(user_try!(crate::sys::user_memory::read_exact(p, len)))
}

/// BPF_F_RDONLY_PROG: the kernel sets it on device maps.
const F_RDONLY_PROG: u32 = 1 << 7;

fn map_create(attr: &[u32]) -> i64 {
    let (ty, key_size, value_size, max_entries, mut flags) =
        (attr[0], attr[1], attr[2], attr[3], attr[4]);
    if matches!(ty, DEVMAP | DEVMAP_HASH) {
        flags |= F_RDONLY_PROG;
    }
    // Of the maps here, only `array_map_alloc_check` allows it.
    if flags & F_MMAPABLE != 0 && ty != ARRAY {
        return -(EINVAL as i64);
    }
    let mut name = [0u8; 16];
    for (i, w) in attr[7..11].iter().enumerate() {
        name[i * 4..i * 4 + 4].copy_from_slice(&w.to_ne_bytes());
    }
    // The elements, in whole pages.
    let Some(data_len) = elements_len(ty, key_size, value_size, max_entries)
        .and_then(|len| len.checked_next_multiple_of(PAGE))
    else {
        return -(EINVAL as i64);
    };
    let header = Header {
        magic: MAGIC,
        kind: KIND_MAP,
        ty,
        key_size,
        value_size,
        max_entries,
        flags,
        id: 0,
        lock: AtomicU64::new(0),
        count: AtomicU32::new(0),
        frozen: AtomicU32::new(0),
        name,
        data_len: 0,
        _pad: [0; 40],
        untouched: AtomicU64::new(u64::MAX),
    };
    // `map_create`: the fd's access is what the map's flags ask.
    match file_access(flags) {
        Ok(access) => create_object(header, data_len, None, access),
        Err(error) => error,
    }
}

fn elem(cmd: u64, a: &[u64]) -> i64 {
    let fd = a[0] as u32 as i32;
    let (key_p, value_p, flags) = (a[1], a[2], a[3]);
    let r = with_map(fd, |m, access| {
        let h = m.params();
        // `map_get_sys_perms`: a lookup needs a readable fd, a change a
        // writable one, and a frozen map writes through none.
        let permitted = match cmd {
            MAP_LOOKUP_ELEM | MAP_GET_NEXT_KEY => access != libc::O_WRONLY,
            _ => access != libc::O_RDONLY && !m.frozen(),
        };
        if !permitted {
            return Err(-(EPERM as i64));
        }
        let key = if h.ty == RINGBUF {
            return Err(-(EINVAL as i64));
        } else {
            guest_bytes(key_p, h.key_size as usize)
        };
        let vlen = m.value_len();
        match cmd {
            MAP_LOOKUP_ELEM => {
                let key = key?;
                let _g = m.lock();
                let v = m.find(&key).ok_or(-(ENOENT as i64))?;
                // SAFETY: the value in the mapping, the guest's buffer.
                user_try!(unsafe {
                    crate::sys::user_memory::copy_bytes(v as *const u8, value_p as *mut u8, vlen)
                });
                Ok(0)
            }
            MAP_UPDATE_ELEM => {
                let key = key?;
                let value = guest_bytes(value_p, vlen)?;
                let _g = m.lock();
                if !hashed(h.ty) {
                    if flags == BPF_NOEXIST {
                        return Err(-(EEXIST as i64));
                    }
                    let v = m.find(&key).ok_or(-(E2BIG as i64))?;
                    // SAFETY: the element in the mapping.
                    unsafe { std::ptr::copy_nonoverlapping(value.as_ptr(), v, vlen) };
                    return Ok(0);
                }
                let slot = m.claim(&key, flags).map_err(|e| match e {
                    NoSlot::Exists => -(EEXIST as i64),
                    NoSlot::Missing => -(ENOENT as i64),
                    NoSlot::Full => -(E2BIG as i64),
                })?;
                // SAFETY: the slot's value.
                unsafe { std::ptr::copy_nonoverlapping(value.as_ptr(), m.value_of(slot), vlen) };
                Ok(0)
            }
            MAP_DELETE_ELEM => {
                let key = key?;
                if !hashed(h.ty) {
                    return Err(-(EINVAL as i64));
                }
                let _g = m.lock();
                let i = m.probe(&key).map_err(|_| -(ENOENT as i64))?;
                m.remove(i);
                Ok(0)
            }
            MAP_GET_NEXT_KEY => {
                // A null or missing key starts from the first element.
                let key = if key_p == 0 { None } else { Some(key?) };
                let next: Vec<u8> = if !hashed(h.ty) {
                    let i = key
                        .and_then(|k| k.try_into().ok().map(u32::from_ne_bytes))
                        .map_or(0, |i| if i >= h.max_entries { 0 } else { i + 1 });
                    if i >= h.max_entries {
                        return Err(-(ENOENT as i64));
                    }
                    i.to_ne_bytes().to_vec()
                } else {
                    m.next_hash_key(key.as_deref()).ok_or(-(ENOENT as i64))?
                };
                // SAFETY: the guest's next-key buffer.
                {
                    user_try!(unsafe {
                        crate::sys::user_memory::copy_bytes(
                            next.as_ptr() as *const u8,
                            value_p as *mut u8,
                            next.len(),
                        )
                    })
                };
                Ok(0)
            }
            _ => Err(-(EINVAL as i64)),
        }
    });
    r.unwrap_or_else(|e| e)
}

/// Type information for maps and programs: kept (as the object's data) so
/// its size can be reported; nothing verifies against it.
fn btf_load(btf: u64, size: u32) -> i64 {
    if btf == 0 || size == 0 {
        return -(EINVAL as i64);
    }
    // SAFETY: the guest's BTF blob.
    let data = match super::user_memory::read_exact(btf, size as usize) {
        Ok(data) => data,
        Err(error) => return -(error as i64),
    };
    let header = Header {
        magic: MAGIC,
        kind: KIND_BTF,
        ty: 0,
        key_size: 0,
        value_size: size,
        max_entries: 0,
        flags: 0,
        id: 0,
        lock: AtomicU64::new(0),
        count: AtomicU32::new(0),
        frozen: AtomicU32::new(0),
        name: [0; 16],
        data_len: 0,
        _pad: [0; 40],
        untouched: AtomicU64::new(0),
    };
    create_object(header, size as usize, Some(&data), libc::O_RDWR)
}

fn prog_load(a: &[u32]) -> i64 {
    // prog_type, insn_cnt, insns (u64), license (u64), log_level, log_size,
    // log_buf (u64), kern_version, prog_flags, prog_name[16].
    let mut name = [0u8; 16];
    for (i, w) in a[12..16].iter().enumerate() {
        name[i * 4..i * 4 + 4].copy_from_slice(&w.to_ne_bytes());
    }
    let data = if matches!(a[0], 9 | 18) {
        match sock_create::prepare(a) {
            Ok(data) => data,
            Err(error) => return error,
        }
    } else {
        Vec::new()
    };
    let mut pad = [0; 40];
    pad[..4].copy_from_slice(&a[17].to_ne_bytes());
    let header = Header {
        magic: MAGIC,
        kind: KIND_PROG,
        ty: a[0],
        key_size: 0,
        value_size: 0,
        max_entries: a[1],
        flags: a[11],
        id: 0,
        lock: AtomicU64::new(0),
        count: AtomicU32::new(0),
        frozen: AtomicU32::new(0),
        name,
        data_len: 0,
        _pad: pad,
        untouched: AtomicU64::new(0),
    };
    create_object(header, data.len(), Some(&data), libc::O_RDWR)
}

/// The host path of the object behind `fd`.
fn object_path(fd: i32) -> Option<CString> {
    use std::os::unix::fs::MetadataExt;
    let mut stat: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(fd, &mut stat) } != 0 {
        return None;
    }
    let mut buf = [0u8; libc::PATH_MAX as usize];
    // SAFETY: F_GETPATH writes at most PATH_MAX bytes.
    if unsafe { libc::fcntl(fd, libc::F_GETPATH, buf.as_mut_ptr()) } == 0 {
        let n = buf.iter().position(|&c| c == 0)?;
        let path = std::ffi::OsStr::from_bytes(&buf[..n]);
        if let Ok(metadata) = std::fs::metadata(path)
            && metadata.ino() == stat.st_ino
            && metadata.dev() == stat.st_dev as u32 as u64
        {
            return CString::new(&buf[..n]).ok();
        }
    }
    None
}
pub(crate) fn is_object(fd: i32) -> bool {
    token(fd).is_some()
}
fn object_name(fd: i32) -> Option<std::ffi::OsString> {
    Some(backing(fd)?.key().into())
}

/// `BPF_F_RDONLY`, `BPF_F_WRONLY`, `BPF_F_PATH_FD`.
const F_RDONLY: u32 = 1 << 3;
const F_WRONLY: u32 = 1 << 4;
const F_PATH_FD: u32 = 1 << 14;

/// The directory `path` is relative to (`attr.path_fd` with
/// `BPF_F_PATH_FD`, else the working directory), as `bpf_obj_pin` and
/// `bpf_obj_get` take it.
fn path_dirfd(file_flags: u32, path_fd: u32) -> Result<i32, i64> {
    if file_flags & F_PATH_FD == 0 {
        return if path_fd != 0 {
            Err(-(EINVAL as i64))
        } else {
            Ok(LINUX_AT_FDCWD)
        };
    }
    Ok(path_fd as i32)
}

/// `bpf_obj_pin_user`: a new pin at guest `path`, which the caller must be
/// able to create in its directory (`vfs_mkobj`'s `may_create`).
fn obj_pin(path: u64, fd: i32, file_flags: u32, path_fd: u32) -> i64 {
    if file_flags & !F_PATH_FD != 0 {
        return -(EINVAL as i64);
    }
    let dirfd = match path_dirfd(file_flags, path_fd) {
        Ok(dirfd) => dirfd,
        Err(error) => return error,
    };
    if read_header(fd).is_none() {
        return -(EBADF as i64);
    }
    // SAFETY: guest string.
    let owned_guest = match super::guest_cstr(path) {
        Ok(bytes) => bytes,
        Err(error) => return -(error as i64),
    };
    let id = super::cred::current();
    let r = match vfs::resolve_checked_new(dirfd, owned_guest.as_slice(), false, |dir, known| {
        super::attrs::search(dir, &id, super::attrs::FS, known)
    }) {
        Ok(r) => r,
        Err(e) => return -(e as i64),
    };
    // `bpf_obj_do_pin`: only into bpffs.
    if vfs::fstype(&r.guest).as_deref() != Some("bpf") {
        return -(EPERM as i64);
    }
    let parent = if super::attrs::recording() {
        let parent = r
            .guest
            .rsplit_once('/')
            .map_or("/", |(p, _)| if p.is_empty() { "/" } else { p });
        match super::attrs::path_stat(parent) {
            Ok(st) if super::attrs::permits(&st, 3, &id, super::attrs::FS) => Some(st),
            Ok(_) => return -(errno::EACCES as i64),
            Err(error) => return -(error as i64),
        }
    } else {
        None
    };
    let Some(name) = object_name(fd) else {
        return -(EBADF as i64);
    };
    let host = std::path::Path::new(std::ffi::OsStr::from_bytes(r.host.as_bytes()));
    if let Err(error) = pin(host, &objects_dir().join(name)) {
        return -(io_errno(error) as i64);
    }
    // The new inode is the pinner's (its fsuid and fsgid, or a setgid
    // directory's group), mode 0600 less its umask. Unrecorded, a file
    // reads as root's, mode 0600.
    let owned = (|| {
        let mode = 0o600 & !super::pstate::current_umask();
        if mode != 0o600 && unsafe { libc::chmod(r.host.as_ptr(), mode as libc::mode_t) } != 0 {
            return Err(errno::last());
        }
        let Some(parent) = parent else { return Ok(()) };
        let gid = if parent.st_mode & libc::S_ISGID != 0 {
            parent.st_gid
        } else {
            id.gid[super::attrs::FS]
        };
        if id.uid[super::attrs::FS] != 0 || gid != 0 {
            super::attrs::created(
                super::attrs::Host::Path(&r.host),
                || r.guest.clone(),
                Some(mode),
            )?;
        }
        Ok(())
    })();
    match owned {
        Ok(()) => 0,
        Err(error) => {
            let _ = std::fs::remove_file(host);
            -(error as i64)
        }
    }
}

/// `bpf_obj_get_user`: the object pinned at guest `path`, which the caller
/// must be able to access as `file_flags` ask (`path_permission`), in the
/// access they ask.
fn obj_get(path: u64, file_flags: u32, path_fd: u32) -> i64 {
    if file_flags & !(F_RDONLY | F_WRONLY | F_PATH_FD) != 0 {
        return -(EINVAL as i64);
    }
    let access = match file_access(file_flags) {
        Ok(access) => access,
        Err(error) => return error,
    };
    let dirfd = match path_dirfd(file_flags, path_fd) {
        Ok(dirfd) => dirfd,
        Err(error) => return error,
    };
    let want = match access {
        libc::O_RDONLY => 4,
        libc::O_WRONLY => 2,
        _ => 6,
    };
    // SAFETY: guest string.
    let owned_guest = match super::guest_cstr(path) {
        Ok(bytes) => bytes,
        Err(error) => return -(error as i64),
    };
    let id = super::cred::current();
    let r = match vfs::resolve_checked(dirfd, owned_guest.as_slice(), true, |dir, known| {
        super::attrs::search(dir, &id, super::attrs::FS, known)
    }) {
        Ok(r) => r,
        Err(e) => return -(e as i64),
    };
    if super::attrs::recording() {
        match super::attrs::path_stat(&r.guest) {
            Ok(st) if super::attrs::permits(&st, want, &id, super::attrs::FS) => {}
            Ok(_) => return -(errno::EACCES as i64),
            Err(error) => return -(error as i64),
        }
    }
    // `bpf_inode_type`: a pin is a bpffs inode.
    if vfs::fstype(&r.guest).as_deref() != Some("bpf") {
        return -(errno::EACCES as i64);
    }
    let host = std::path::Path::new(std::ffi::OsStr::from_bytes(r.host.as_bytes()));
    // Android uses OFD byte-range locks on reopened map descriptors.
    // Keep the existing bpffs pin open for that kernel-managed lifetime.
    // Map contents and headers never reside in the pin.
    use std::os::unix::fs::OpenOptionsExt;
    let file = match PrivateFile::allocate(|| {
        std::fs::File::options()
            .read(access != libc::O_WRONLY)
            .write(access != libc::O_RDONLY)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(host)
    }) {
        Ok(f) => f,
        Err(e) => return -(io_errno(e) as i64),
    };
    let fd = file.as_raw_fd();
    match read_header(fd) {
        Some((h, _)) if h.kind == KIND_MAP || access == libc::O_RDWR => {
            publish_object(fd, h.id, access)
        }
        Some((h, _)) => match PrivateFile::allocate(|| description(h.id, libc::O_RDWR)) {
            Ok(f) => publish_object(f.as_raw_fd(), h.id, libc::O_RDWR),
            Err(e) => -(io_errno(e) as i64),
        },
        None => -(errno::EACCES as i64),
    }
}

fn info_by_fd(fd: i32, len_p: u64, info: u64) -> i64 {
    let Some((h, _)) = read_header(fd) else {
        return -(EBADF as i64);
    };
    let mut out = [0u8; 96];
    let put = |out: &mut [u8], at: usize, v: u32| out[at..at + 4].copy_from_slice(&v.to_ne_bytes());
    let used = if h.kind == KIND_BTF {
        // struct bpf_btf_info: btf (u64), btf_size, id, name (u64),
        // name_len, kernel_btf.
        put(&mut out, 8, h.value_size);
        put(&mut out, 12, h.id);
        32
    } else if h.kind == KIND_MAP {
        // struct bpf_map_info: type, id, key_size, value_size, max_entries,
        // map_flags, name[16], ...
        put(&mut out, 0, h.ty);
        put(&mut out, 4, h.id);
        put(&mut out, 8, h.key_size);
        put(&mut out, 12, h.value_size);
        put(&mut out, 16, h.max_entries);
        put(&mut out, 20, h.flags);
        out[24..40].copy_from_slice(&h.name);
        80
    } else {
        // struct bpf_prog_info: type, id, tag[8], jited_prog_len,
        // xlated_prog_len, ..., name[16] at 64. Programs count as JITed
        // (loaders check), with the sizes their instructions would have.
        put(&mut out, 0, h.ty);
        put(&mut out, 4, h.id);
        put(&mut out, 16, h.max_entries * 4);
        put(&mut out, 20, h.max_entries * 8);
        out[64..80].copy_from_slice(&h.name);
        96
    };
    let bytes = match super::user_memory::read_exact(len_p, 4) {
        Ok(bytes) => bytes,
        Err(error) => return -(error as i64),
    };
    let n = (u32::from_ne_bytes(bytes.try_into().unwrap()) as usize).min(used);
    if let Err(error) = super::user_memory::write_exact(info, &out[..n]) {
        return -(error as i64);
    }
    if let Err(error) = super::user_memory::write_exact(len_p, &(n as u32).to_ne_bytes()) {
        return -(error as i64);
    }
    0
}

pub fn bpf(a: [u64; 6]) -> i64 {
    let (cmd, attr, size) = (a[0], a[1], a[2] as usize);
    if attr == 0 {
        return -(EFAULT as i64);
    }
    // bpf_attr is at most a few hundred bytes; read what the guest gave.
    let words = size.min(256) / 4;
    let bytes = match super::user_memory::read_exact(attr, words * 4) {
        Ok(bytes) => bytes,
        Err(error) => return -(error as i64),
    };
    // SAFETY: the guest's bpf_attr of `size` bytes.
    let u32s: Vec<u32> = (0..words.max(24))
        .map(|i| {
            if i < words {
                u32::from_ne_bytes(bytes[i * 4..i * 4 + 4].try_into().unwrap())
            } else {
                0
            }
        })
        .collect();
    let u64_at = |w: usize| u32s[w] as u64 | (u32s[w + 1] as u64) << 32;
    let fd_word = match cmd {
        OBJ_GET_INFO_BY_FD | MAP_FREEZE => Some(0),
        OBJ_PIN => Some(2),
        _ => None,
    };
    let pinned = if let Some(word) = fd_word {
        match fdtab::pin_guest(u32s[word] as i32) {
            Ok(pin) => Some(pin),
            Err(error) => return -(error as i64),
        }
    } else {
        None
    };
    let object_fd = pinned.as_ref().map(|pin| pin.descriptor().as_raw_fd());
    match cmd {
        MAP_CREATE => map_create(&u32s),
        MAP_LOOKUP_ELEM | MAP_UPDATE_ELEM | MAP_DELETE_ELEM | MAP_GET_NEXT_KEY => {
            // map_fd, pad, key, value/next_key, flags
            elem(cmd, &[u32s[0] as u64, u64_at(2), u64_at(4), u64_at(6)])
        }
        PROG_LOAD => prog_load(&u32s),
        // btf, btf_log_buf, btf_size
        BTF_LOAD => btf_load(u64_at(0), u32s[4]),
        // pathname, bpf_fd, file_flags, path_fd
        OBJ_PIN => obj_pin(u64_at(0), object_fd.unwrap(), u32s[3], u32s[4]),
        OBJ_GET => obj_get(u64_at(0), u32s[3], u32s[4]),
        PROG_ATTACH | PROG_DETACH if matches!(u32s[2], sock_create::ATTACH | 8 | 9) => {
            sock_create::attach(&u32s, cmd == PROG_DETACH)
                .map_or_else(|error| -(error as i64), |()| 0)
        }
        // Other hook families remain #2268.
        PROG_ATTACH | PROG_DETACH => 0,
        LINK_CREATE => -(EINVAL as i64),
        OBJ_GET_INFO_BY_FD => {
            // bpf_fd, info_len, info
            let len_p = attr + 4;
            info_by_fd(object_fd.unwrap(), len_p, u64_at(2))
        }
        MAP_FREEZE => {
            let fd = object_fd.unwrap();
            match read_header(fd) {
                // `map_freeze` needs a writable fd, which a frozen map
                // has not (`map_get_sys_perms`).
                Some((h, _))
                    if h.kind == KIND_MAP
                        && (access_of(fd) == libc::O_RDONLY
                            || h.frozen.load(std::sync::atomic::Ordering::Acquire) != 0) =>
                {
                    -(EPERM as i64)
                }
                Some((h, _)) if h.kind == KIND_MAP => {
                    let Some(obj) = backing(fd) else {
                        return -(EBADF as i64);
                    };
                    if obj.freeze() { 0 } else { -(EPERM as i64) }
                }
                _ => -(EBADF as i64),
            }
        }
        _ => -(EINVAL as i64),
    }
}

#[cfg(test)]
mod tests;
