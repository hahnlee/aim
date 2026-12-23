//! One sparse POSIX shared memory table per runtime. A directory's identity,
//! not its spelling, selects the controls. The initial publisher owns the name.
use crate::{inode_lease::Identity, private_fd::PrivateFd};
use std::{
    ffi::{CString, OsStr},
    io,
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd},
        unix::ffi::OsStrExt,
    },
    path::Path,
    sync::{
        Arc, Mutex, Once,
        atomic::{
            AtomicU32, AtomicU64,
            Ordering::{Acquire, Relaxed, Release},
            fence,
        },
    },
};

// Only touched pages occupy memory. Ordinary controls fit inline, so
// they never fault in the sparse large-value buffers. A writer fills the
// inactive copy before publishing its length and index in one atomic step.
// Zero denotes an empty slot and one a deleted slot.
const SLOTS: usize = 16384;
const MAX: usize = 65536;
const SMALL: usize = 128;
#[repr(C)]
struct Entry {
    active: AtomicU32,
    directory: [u8; 36],
    name: [u8; 256],
    small: [[u8; SMALL]; 2],
}
#[repr(C)]
struct Table {
    writer: super::ProcessLock,
    memfd: super::ProcessLock,
    inode_epoch: AtomicU64,
    inode_locks: [super::inode_lock::Bucket; 256],
    lease_locks: [super::inode_lock::Bucket; 256],
    creations: [Creations; CREATION_SLOTS],
    directories: Directories,
    files: [AtomicU32; FILE_SLOTS],
    remembered: [Remembered; REMEMBERED_SLOTS],
    record_locks: super::record_lock::RecordLocks,
    journal: Journal,
    entries: [Entry; SLOTS],
    large: [[[u8; MAX]; 2]; SLOTS],
    records: [Arena; 10],
    keyring: crate::fscrypt::Keyring,
    mount_ids: AtomicU64,
    migrations: AtomicU64,
    propagation: AtomicU64,
    pages_len: AtomicU64,
    pages: Pages,
}

const PAGE_BYTES: usize = 2 << 30;
#[repr(C, align(16384))]
struct Pages(std::cell::UnsafeCell<[u8; PAGE_BYTES]>);

// Only the published prefix of each arena is touched.
pub(crate) const CAPACITY: usize = 64 * 1024 * 1024;
#[repr(C)]
struct Arena {
    lock: super::ProcessLock,
    waiting: AtomicU32,
    len: AtomicU64,
    data: Payload,
}
#[repr(C, align(16384))]
struct Payload(std::cell::UnsafeCell<[u8; CAPACITY]>);
pub(crate) enum Kind {
    Sockets,
    Credentials,
    ProcIndex,
    Mounts,
    NamespaceIndex,
    Journal,
    Groups,
    Bpf,
    Hooks,
    FsAttrs,
}
pub(crate) struct Records {
    region: Arc<Region>,
    index: usize,
    pid: u32,
}
impl Records {
    pub(crate) fn open(dir: &Path, kind: Kind, create: bool) -> io::Result<Self> {
        let st = stat(dir)?;
        if st.st_mode & libc::S_IFMT != libc::S_IFDIR {
            return Err(io::ErrorKind::NotADirectory.into());
        }
        Self::new(Identity::from_stat(&st), kind, create)
    }
    pub(crate) fn new(id: Identity, kind: Kind, create: bool) -> io::Result<Self> {
        Self::acquire(mapping(id.to_bytes(), create)?, kind)
    }
    pub(crate) fn sibling(&self, kind: Kind) -> io::Result<Self> {
        Self::acquire(self.region.clone(), kind)
    }
    fn acquire(region: Arc<Region>, kind: Kind) -> io::Result<Self> {
        let mut result = Self {
            region,
            index: kind as usize,
            pid: 0,
        };
        let arena = result.arena();
        arena.lock.acquire_record(&arena.waiting)?;
        result.pid = std::process::id();
        Ok(result)
    }
    pub(crate) fn pin(&self) -> InodeState {
        InodeState(self.region.clone())
    }
    pub(crate) fn pages(&self) -> (*mut u8, &AtomicU64) {
        assert_eq!(self.index, Kind::ProcIndex as usize);
        let table = self.region.0 as *const Table;
        unsafe { ((*table).pages.0.get().cast(), &(*table).pages_len) }
    }
    pub(crate) fn pages_capacity(&self) -> u64 {
        PAGE_BYTES as u64
    }
    fn arena(&self) -> &Arena {
        // The Arc pins the mapping. Payload access requires the process lock.
        unsafe { &(*((self.region.0) as *const Table)).records[self.index] }
    }
    pub(crate) fn len(&self) -> usize {
        self.arena().len.load(Acquire) as usize
    }
    pub(crate) fn grow(&self, len: usize) -> io::Result<()> {
        if len > CAPACITY {
            return Err(io::Error::from_raw_os_error(libc::ENOSPC));
        }
        self.arena().len.store(len as u64, Release);
        Ok(())
    }
    pub(crate) fn data(&self) -> *mut u8 {
        self.arena().data.0.get().cast()
    }
}
impl Drop for Records {
    fn drop(&mut self) {
        if self.pid == std::process::id() {
            let arena = self.arena();
            arena.lock.release_record(&arena.waiting);
        }
    }
}

struct Region(usize);
impl Drop for Region {
    fn drop(&mut self) {
        // SAFETY: no directory or registry entry still holds this mapping.
        unsafe {
            libc::munmap(self.0 as *mut _, LEN);
        }
    }
}

const LEN: usize = size_of::<Table>().next_multiple_of(crate::shared_table::PAGE);

struct Mapping {
    key: [u8; 36],
    region: Arc<Region>,
    owner: i32,
    name: CString,
}
static MAPS: Mutex<Vec<Mapping>> = Mutex::new(Vec::new());
/// Pin the runtime's kernel tables during a guest VM walk. Aliases mapped
/// elsewhere (including guest stack pages) remain guest-visible.
pub fn kernel_mappings() -> KernelMappings {
    let mut regions: Vec<_> = MAPS
        .lock()
        .unwrap()
        .iter()
        .map(|m| m.region.clone())
        .collect();
    regions.sort_unstable_by_key(|r| r.0);
    KernelMappings(regions)
}

/// The pinned tables' mappings, in address order.
pub struct KernelMappings(Vec<Arc<Region>>);
impl KernelMappings {
    /// The first one ending above `address`.
    pub fn above(&self, address: u64) -> Option<(u64, u64)> {
        self.0
            .iter()
            .map(|r| (r.0 as u64, (r.0 + LEN) as u64))
            .find(|&(_, end)| end > address)
    }
    pub fn contain(&self, start: u64, end: u64) -> bool {
        self.above(start)
            .is_some_and(|(lo, hi)| lo <= start && end <= hi)
    }
}

extern "C" fn cleanup() {
    let Ok(maps) = MAPS.try_lock() else { return };
    for map in maps.iter() {
        if map.owner == unsafe { libc::getpid() } {
            unsafe {
                libc::shm_unlink(map.name.as_ptr());
            }
        }
    }
}

fn name(key: &[u8; 36]) -> CString {
    use sha2::{Digest, Sha256};
    let hash = Sha256::digest(key);
    CString::new(format!(
        "/aimkf-{:016x}",
        u64::from_ne_bytes(hash[..8].try_into().unwrap())
    ))
    .unwrap()
}

pub(super) fn stat(path: &Path) -> io::Result<libc::stat> {
    let path = CString::new(path.as_os_str().as_bytes())?;
    let mut st = unsafe { std::mem::zeroed() };
    if unsafe { libc::lstat(path.as_ptr(), &mut st) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(st)
}

pub(super) fn retire(root: &Path) -> io::Result<()> {
    let key = Identity::from_stat(&stat(root)?).to_bytes();
    if unsafe { libc::shm_unlink(name(&key).as_ptr()) } != 0 {
        let e = io::Error::last_os_error();
        if e.kind() != io::ErrorKind::NotFound {
            return Err(e);
        }
    }
    MAPS.lock().unwrap().retain(|m| m.key != key);
    Ok(())
}

fn mapping(key: [u8; 36], create: bool) -> io::Result<Arc<Region>> {
    if let Some(m) = MAPS.lock().unwrap().iter().find(|m| m.key == key) {
        return Ok(m.region.clone());
    }
    let name = name(&key);
    let mut owner = 0;
    let fd = PrivateFd::allocate(|| {
        let mut raw = -1;
        if create {
            raw = unsafe {
                libc::shm_open(
                    name.as_ptr(),
                    libc::O_CREAT | libc::O_EXCL | libc::O_RDWR,
                    0o600,
                )
            };
            if raw >= 0 {
                owner = unsafe { libc::getpid() };
            } else if io::Error::last_os_error().kind() != io::ErrorKind::AlreadyExists {
                return Err(io::Error::last_os_error());
            }
        }
        if raw < 0 {
            raw = unsafe { libc::shm_open(name.as_ptr(), libc::O_RDWR, 0) };
        }
        if raw < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(unsafe { OwnedFd::from_raw_fd(raw) })
    })?;
    let len = LEN;
    if owner != 0 && unsafe { libc::ftruncate(fd.as_raw_fd(), len as i64) } != 0 {
        let e = io::Error::last_os_error();
        unsafe {
            libc::shm_unlink(name.as_ptr());
        }
        return Err(e);
    }
    if owner == 0 {
        let mut st = unsafe { std::mem::zeroed() };
        for _ in 0..100 {
            if unsafe { libc::fstat(fd.as_raw_fd(), &mut st) } != 0 {
                return Err(io::Error::last_os_error());
            }
            if st.st_size != 0 {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        if st.st_size != len as i64 {
            return Err(io::ErrorKind::InvalidData.into());
        }
    }
    let ptr = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            len,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_SHARED,
            fd.as_raw_fd(),
            0,
        )
    };
    if ptr == libc::MAP_FAILED {
        let e = io::Error::last_os_error();
        if owner != 0 {
            unsafe {
                libc::shm_unlink(name.as_ptr());
            }
        }
        return Err(e);
    }
    let mut maps = MAPS.lock().unwrap();
    static REGISTER: Once = Once::new();
    REGISTER.call_once(|| unsafe {
        libc::atexit(cleanup);
    });
    if let Some(m) = maps.iter_mut().find(|m| m.key == key) {
        if owner != 0 {
            m.owner = owner;
        }
        unsafe {
            libc::munmap(ptr, len);
        }
        return Ok(m.region.clone());
    }
    let region = Arc::new(Region(ptr as usize));
    maps.push(Mapping {
        key,
        region: region.clone(),
        owner,
        name,
    });
    Ok(region)
}

pub(crate) struct Directory {
    region: Arc<Region>,
    key: [u8; 36],
}
impl Directory {
    pub(super) fn open(path: &Path, st: &libc::stat, create: bool) -> io::Result<Self> {
        if st.st_mode & libc::S_IFMT != libc::S_IFDIR {
            return Err(io::ErrorKind::NotADirectory.into());
        }
        let key = Identity::from_stat(st).to_bytes();
        let root = path
            .ancestors()
            .filter(|p| {
                matches!(
                    p.file_name().map(OsStr::as_bytes),
                    Some(b"kernfs" | b"cgroup" | b"cgroup-v1")
                )
            })
            .last()
            .and_then(Path::parent);
        let namespace = match root {
            Some(root) => Identity::from_stat(&stat(root)?).to_bytes(),
            None => key,
        };
        Ok(Self {
            region: mapping(namespace, create)?,
            key,
        })
    }

    fn lock(&self) -> io::Result<Guard<'_>> {
        let writer = unsafe { &(*(self.region.0 as *const Table)).writer };
        Ok(Guard {
            dir: self,
            _lock: writer.lock()?,
        })
    }

    // Cluster a directory's controls so enumeration stops at the same
    // empty slot as lookup. Tombstones preserve the probe chain.
    fn indices(&self) -> impl Iterator<Item = usize> + use<> {
        let ino = u64::from_le_bytes(self.key[8..16].try_into().unwrap());
        let start = ino.wrapping_mul(0x9e3779b97f4a7c15) as usize;
        (0..SLOTS).map(move |n| start.wrapping_add(n) % SLOTS)
    }

    pub(super) fn access<R>(
        &self,
        name: &OsStr,
        op: impl FnOnce(Option<&[u8]>) -> io::Result<(R, Option<Vec<u8>>)>,
    ) -> io::Result<R> {
        self.access_locked(&mut self.lock()?, name, op)
    }

    fn access_locked<R>(
        &self,
        guard: &mut Guard<'_>,
        name: &OsStr,
        op: impl FnOnce(Option<&[u8]>) -> io::Result<(R, Option<Vec<u8>>)>,
    ) -> io::Result<R> {
        let bytes = name.as_bytes();
        if bytes.len() > 255 || bytes.contains(&0) {
            return Err(io::ErrorKind::InvalidInput.into());
        }

        let mut free = None;
        for index in self.indices() {
            let (entry, large) = guard.slot(index);
            let active = entry.active.load(Acquire);
            if active == 0 {
                free.get_or_insert(index);
                break;
            }
            if active == 1 {
                free.get_or_insert(index);
                continue;
            }
            if entry.directory != self.key
                || !entry.name.starts_with(bytes)
                || entry.name[bytes.len()] != 0
            {
                continue;
            }
            let len = (active >> 1) as usize;
            if !(20..=MAX).contains(&len) {
                return Err(io::ErrorKind::InvalidData.into());
            }
            let copy = (active & 1) as usize;
            let old = if len <= SMALL {
                &entry.small[copy][..len]
            } else {
                &large[copy][..len]
            };
            let (result, update) = op(Some(old))?;
            if let Some(value) = update {
                entry.publish(large, 1 - copy, &value)?;
            }
            return Ok(result);
        }
        let (result, update) = op(None)?;
        if let Some(value) = update {
            let (entry, large) =
                guard.slot(free.ok_or_else(|| io::Error::from_raw_os_error(libc::ENOSPC))?);
            entry.directory = self.key;
            entry.name[..bytes.len()].copy_from_slice(bytes);
            entry.name[bytes.len()] = 0;
            entry.publish(large, 0, &value)?;
        }
        Ok(result)
    }

    // A slash cannot appear in a control name. Publish the new bank only
    // after every chunk is ready, including when a writer dies mid-update.
    // `op` gets the current bytes and returns those to replace them with.
    pub(crate) fn membership<R>(
        &self,
        op: impl FnOnce(Vec<u8>) -> io::Result<(R, Option<Vec<u8>>)>,
    ) -> io::Result<R> {
        const CHUNK: usize = MAX - 20;
        let mut guard = self.lock()?;
        let header = OsStr::new("/members");
        let (bank, len) = self.access_locked(&mut guard, header, |old| {
            let Some(old) = old else {
                return Ok(((0u8, 0usize), None));
            };
            let len = u32::from_le_bytes(old[1..5].try_into().unwrap()) as usize;
            if old[0] > 1 || len > CHUNK * SLOTS {
                return Err(io::ErrorKind::InvalidData.into());
            }
            Ok(((old[0], len), None))
        })?;
        let chunk = |bank: u8, i: usize| format!("/members/{bank}/{i}");
        let mut out = Vec::new();
        for i in 0..len.div_ceil(CHUNK) {
            self.access_locked(&mut guard, OsStr::new(&chunk(bank, i)), |old| {
                let bytes = old.ok_or(io::ErrorKind::InvalidData)?;
                if bytes.len() != 20 + CHUNK.min(len - out.len()) {
                    return Err(io::ErrorKind::InvalidData.into());
                }
                out.extend_from_slice(&bytes[20..]);
                Ok(((), None))
            })?;
        }
        let (result, update) = op(out)?;
        if let Some(data) = update {
            if data.len() > CHUNK * SLOTS {
                return Err(io::ErrorKind::FileTooLarge.into());
            }
            let next = 1 - bank;
            for (i, part) in data.chunks(CHUNK).enumerate() {
                let mut bytes = vec![0; 20];
                bytes.extend_from_slice(part);
                self.access_locked(&mut guard, OsStr::new(&chunk(next, i)), |_| {
                    Ok(((), Some(bytes)))
                })?;
            }
            let mut bytes = vec![0; 20];
            bytes[0] = next;
            bytes[1..5].copy_from_slice(&(data.len() as u32).to_le_bytes());
            self.access_locked(&mut guard, header, |_| Ok(((), Some(bytes))))?;
        }
        Ok(result)
    }

    /// Counts the hierarchies' task moves: odd during one.
    pub(crate) fn migrations(&self) -> &AtomicU64 {
        unsafe { &(*(self.region.0 as *const Table)).migrations }
    }

    pub(super) fn names(&self, remove: bool) -> io::Result<Vec<Vec<u8>>> {
        let mut guard = self.lock()?;
        let mut out = Vec::new();
        for i in self.indices() {
            let (e, _) = guard.slot(i);
            let active = e.active.load(Acquire);
            if active == 0 {
                break;
            }
            if active > 1 && e.directory == self.key {
                if remove {
                    e.active.store(1, Release);
                } else if e.name[0] != b'/' {
                    out.push(e.name.split(|v| *v == 0).next().unwrap().to_vec());
                }
            }
        }
        Ok(out)
    }
}
impl Entry {
    fn publish(&mut self, large: &mut [[u8; MAX]; 2], copy: usize, data: &[u8]) -> io::Result<()> {
        if data.len() > MAX {
            return Err(io::Error::from_raw_os_error(libc::E2BIG));
        }
        let buf: &mut [u8] = if data.len() <= SMALL {
            &mut self.small[copy]
        } else {
            &mut large[copy]
        };
        buf[..data.len()].copy_from_slice(data);
        self.active
            .store(((data.len() as u32) << 1) | copy as u32, Release);
        Ok(())
    }
}
struct Guard<'a> {
    dir: &'a Directory,
    _lock: super::InodeLock<'a>,
}
impl Guard<'_> {
    fn slot(&mut self, index: usize) -> (&mut Entry, &mut [[u8; MAX]; 2]) {
        // SAFETY: the retained mapping covers Table, and the guard
        // serializes all readers and writers, including across processes.
        let table = self.dir.region.0 as *mut Table;
        unsafe { (&mut (*table).entries[index], &mut (*table).large[index]) }
    }
}

// Namespace events use a separate lock so an APFS mutation never holds
// up access to controls. The ring is advisory; overflow requires a rescan.
const RECORDS: usize = 16384;
#[repr(C)]
struct Record {
    directory: u64,
    mask: u32,
    cookie: u32,
    len: u16,
    name: [u8; 255],
}
#[repr(C)]
struct Journal {
    owner: super::ProcessLock,
    watching: AtomicU32,
    filters: [AtomicU32; 256],
    sequence: std::sync::atomic::AtomicU64,
    records: [Record; RECORDS],
}

pub struct Notifications(Arc<Region>);
impl Notifications {
    pub fn open(root: &Path) -> io::Result<Self> {
        Ok(Self(mapping(
            Identity::from_stat(&stat(root)?).to_bytes(),
            true,
        )?))
    }
    fn ptr(&self) -> *mut Journal {
        unsafe { &raw mut (*(self.0.0 as *mut Table)).journal }
    }
    pub fn active(&self) -> bool {
        unsafe { (*self.ptr()).watching.load(Acquire) != 0 }
    }
    fn filter(&self, key: u64) -> (&AtomicU32, u32) {
        (
            unsafe { &(*self.ptr()).filters[(key as usize >> 5) % 256] },
            1 << (key & 31),
        )
    }
    pub fn watch(&self, key: u64) -> u64 {
        let (word, bit) = self.filter(key);
        word.fetch_or(bit, Release);
        unsafe {
            (*self.ptr()).watching.store(1, Release);
            (*self.ptr()).sequence.load(Acquire)
        }
    }
    pub fn watched(&self, key: u64) -> bool {
        let (word, bit) = self.filter(key);
        word.load(Acquire) & bit != 0
    }
    pub fn lock(&self) -> NotificationGuard<'_> {
        let owner = unsafe { &(*self.ptr()).owner };
        NotificationGuard {
            log: self,
            _lock: owner.lock().expect("notification journal owner"),
        }
    }
}
pub struct NotificationGuard<'a> {
    log: &'a Notifications,
    _lock: super::InodeLock<'a>,
}
impl NotificationGuard<'_> {
    pub fn sequence(&self) -> u64 {
        unsafe { (*self.log.ptr()).sequence.load(Acquire) }
    }
    pub fn push(&mut self, directory: u64, name: &[u8], mask: u32, cookie: u32) {
        if name.len() > 255 {
            return;
        }
        let n = self.sequence();
        // SAFETY: a single writer publishes only fully initialized records.
        unsafe {
            let j = self.log.ptr();
            let r = &mut (*j).records[n as usize % RECORDS];
            r.directory = directory;
            r.name[..name.len()].copy_from_slice(name);
            r.len = name.len() as u16;
            r.mask = mask;
            r.cookie = cookie;
            (*j).sequence.store(n.wrapping_add(1), Release);
        }
    }
    pub fn drain(
        &self,
        directory: u64,
        cursor: &mut u64,
        mut visit: impl FnMut(&[u8], u32, u32),
    ) -> bool {
        let end = self.sequence();
        let start = std::mem::replace(cursor, end);
        if end.wrapping_sub(start) > RECORDS as u64 {
            return false;
        }
        for n in start..end {
            let r = unsafe { &(*self.log.ptr()).records[n as usize % RECORDS] };
            if r.directory == directory {
                let Some(name) = r.name.get(..r.len as usize) else {
                    return false;
                };
                visit(name, r.mask, r.cookie);
            }
        }
        true
    }
}

pub struct MemfdLock(Arc<Region>);
impl MemfdLock {
    pub fn acquire(root: &Path) -> io::Result<Self> {
        let region = mapping(Identity::from_stat(&stat(root)?).to_bytes(), true)?;
        std::mem::forget(Self::word(&region).lock()?);
        Ok(Self(region))
    }
    fn word(region: &Region) -> &super::ProcessLock {
        unsafe { &(*(region.0 as *const Table)).memfd }
    }
}
impl Drop for MemfdLock {
    fn drop(&mut self) {
        Self::word(&self.0).release();
    }
}

const CREATION_SLOTS: usize = 4096;
const DIRECTORY_SLOTS: usize = 4096;

/// Changes of a directory a lookup may remember: its guest owner and mode,
/// its encryption policy, a rename and its removal. Entries made in it are
/// none.
#[repr(C)]
struct Directories {
    changes: AtomicU64,
    generations: [AtomicU32; DIRECTORY_SLOTS],
}

/// Changes of a regular file a process may remember: its guest owner and
/// mode, and fs-verity.
const FILE_SLOTS: usize = 1 << 16;

const REMEMBERED_SLOTS: usize = 16384;

/// What a process last read of an inode, for the others to use. `sequence`
/// is odd while a writer fills the slot. One that dies there loses the slot
/// for the runtime's lifetime, which costs lookups.
#[repr(C)]
struct Remembered {
    sequence: AtomicU64,
    inode: AtomicU64,
    device: AtomicU64,
    value: [AtomicU64; 5],
}

/// [`InodeState::directory_changed`] for a host process, which holds no
/// table of its own accord.
pub fn directory_changed(inode: u64) {
    for map in MAPS.lock().unwrap().iter() {
        InodeState(map.region.clone()).directory_changed(inode);
    }
}

/// [`InodeState::file_changed`] for a host process, as [`directory_changed`].
pub fn file_changed(inode: u64) {
    for map in MAPS.lock().unwrap().iter() {
        InodeState(map.region.clone()).file_changed(inode);
    }
}

/// Shared by guest-init and the syscall layer for the runtime's lifetime.
#[derive(Clone)]
pub struct InodeState(Arc<Region>);

/// Owned because an enable build can outlive its admission guard.
pub struct LeaseLock {
    state: InodeState,
    key: u64,
    index: usize,
    pid: u32,
}
impl Drop for LeaseLock {
    fn drop(&mut self) {
        if self.pid == std::process::id() {
            self.state.lease_bucket(self.key).release(self.index);
        }
    }
}

#[repr(C)]
pub struct Creations {
    pub begun: AtomicU32,
    pub ended: AtomicU32,
}

impl InodeState {
    /// Append one fallback ownership record. Only the unpublished suffix
    /// is writable, even after recovery from a dead writer.
    pub fn append_attrs(&self, key: &str, attrs: crate::guest_inode::GuestInode) -> io::Result<()> {
        let mut buf = [0; 35];
        let fields = attrs.journal_fields(&mut buf);
        let records = Records::acquire(self.0.clone(), Kind::FsAttrs)?;
        let start = records.len();
        let end = start
            .checked_add(key.len())
            .and_then(|n| n.checked_add(fields.len()))
            .filter(|&n| n <= CAPACITY)
            .ok_or_else(|| io::Error::from_raw_os_error(libc::ENOSPC))?;
        // SAFETY: the arena lock excludes other writers and the range is
        // in bounds and disjoint from all previously published records.
        unsafe {
            let dst = records.data().add(start);
            std::ptr::copy_nonoverlapping(key.as_ptr(), dst, key.len());
            std::ptr::copy_nonoverlapping(fields.as_ptr(), dst.add(key.len()), fields.len());
        };
        records.grow(end)?;
        self.epoch().fetch_add(1, Release);
        Ok(())
    }

    /// The published prefix is immutable for the runtime's lifetime.
    pub fn attrs(&self) -> &[u8] {
        // SAFETY: the state pins this mapping. Acquire pairs with grow's
        // release store and later writers touch only the remaining space.
        let arena = unsafe { &(*(self.0.0 as *const Table)).records[Kind::FsAttrs as usize] };
        let len = (arena.len.load(Acquire) as usize).min(CAPACITY);
        unsafe { std::slice::from_raw_parts(arena.data.0.get().cast(), len) }
    }

    pub(crate) fn process_index(&self) -> io::Result<Records> {
        Records::acquire(self.0.clone(), Kind::ProcIndex)
    }
    pub(crate) fn existing(root: &Path) -> io::Result<Self> {
        Ok(Self(mapping(
            Identity::from_stat(&stat(root)?).to_bytes(),
            false,
        )?))
    }
    pub(crate) fn keyring(&self) -> &crate::fscrypt::Keyring {
        unsafe { &(*(self.0.0 as *const Table)).keyring }
    }
    pub(crate) fn mount_ids(&self) -> &AtomicU64 {
        unsafe { &(*(self.0.0 as *const Table)).mount_ids }
    }
    pub(crate) fn propagation(&self) -> &AtomicU64 {
        unsafe { &(*(self.0.0 as *const Table)).propagation }
    }

    pub fn open(root: &Path) -> io::Result<Self> {
        Ok(Self(mapping(
            Identity::from_stat(&stat(root)?).to_bytes(),
            true,
        )?))
    }

    pub fn lock(&self, device: i32, inode: u64) -> io::Result<super::InodeLock<'_>> {
        let hash = (inode ^ device as u32 as u64).wrapping_mul(0x9e3779b97f4a7c15);
        // SAFETY: the guard borrows the mapping. Only atomic fields are accessed.
        let bucket = unsafe { &(*(self.0.0 as *const Table)).inode_locks[(hash >> 56) as usize] };
        bucket.lock(device, inode)
    }

    fn record_locks(&self) -> &super::record_lock::RecordLocks {
        // SAFETY: as for lease_bucket.
        unsafe { &(*(self.0.0 as *const Table)).record_locks }
    }

    pub fn record_locks_of(&self, device: i32, inode: u64) -> super::record_lock::InodeLocks<'_> {
        self.record_locks().inode(device, inode)
    }

    /// Whether `owner` holds a record lock on any inode.
    pub fn holds_record_lock(&self, owner: crate::posix_control::Owner) -> bool {
        self.record_locks().any(owner)
    }

    // The low 62 bits are the inode digest. Reserve the top two for
    // independent offset, admission and enable locks on the same inode.
    fn lease_bucket(&self, key: u64) -> &super::inode_lock::Bucket {
        let index = ((key ^ (key >> 62)) & 255) as usize;
        // SAFETY: the mapping outlives this reference and buckets are atomic.
        unsafe { &(*(self.0.0 as *const Table)).lease_locks[index] }
    }

    pub(crate) fn lock_offset(&self, device: i32, slot: u64) -> io::Result<super::InodeLock<'_>> {
        self.lease_bucket(slot).lock(device, slot)
    }

    pub(crate) fn admission(&self, device: i32, slot: u64) -> io::Result<LeaseLock> {
        self.claim(device, slot | (1 << 62), true)
    }

    pub(crate) fn try_enable(&self, device: i32, slot: u64) -> io::Result<LeaseLock> {
        self.claim(device, slot | (2 << 62), false)
    }

    fn claim(&self, device: i32, key: u64, wait: bool) -> io::Result<LeaseLock> {
        let index = self.lease_bucket(key).claim(device, key, wait)?;
        Ok(LeaseLock {
            state: self.clone(),
            key,
            index,
            pid: std::process::id(),
        })
    }

    pub fn epoch(&self) -> &AtomicU64 {
        // SAFETY: the region owns the mapping and the field is atomic.
        unsafe { &(*(self.0.0 as *const Table)).inode_epoch }
    }

    fn directories(&self) -> &Directories {
        // SAFETY: as for epoch, every field is atomic.
        unsafe { &(*(self.0.0 as *const Table)).directories }
    }

    fn generation(&self, inode: u64) -> &AtomicU32 {
        // Collisions only cost a lookup.
        &self.directories().generations[inode as usize % DIRECTORY_SLOTS]
    }

    /// How many directories changed: unmoved across a stat, the inode's
    /// [`directory_generation`](Self::directory_generation) belongs to it.
    pub fn directory_changes(&self) -> u64 {
        self.directories().changes.load(Acquire)
    }

    pub fn directory_generation(&self, inode: u64) -> u32 {
        self.generation(inode).load(Acquire)
    }

    /// Directory `inode` was changed: after the change, before its caller
    /// learns of it.
    pub fn directory_changed(&self, inode: u64) {
        // In this order: who reads the new generation sees the count move.
        self.directories().changes.fetch_add(1, Release);
        self.generation(inode).fetch_add(1, Release);
    }

    fn file(&self, inode: u64) -> &AtomicU32 {
        // SAFETY: as for epoch. Collisions only cost a lookup.
        unsafe { &(*(self.0.0 as *const Table)).files[inode as usize % FILE_SLOTS] }
    }

    pub fn file_generation(&self, inode: u64) -> u32 {
        self.file(inode).load(Acquire)
    }

    /// Regular file `inode` was changed: after the change, before its caller
    /// learns of it.
    pub fn file_changed(&self, inode: u64) {
        self.file(inode).fetch_add(1, Release);
    }

    fn remembered_slot(&self, device: i32, inode: u64) -> &Remembered {
        let hash = (inode ^ (device as u32 as u64) << 32).wrapping_mul(0x9e3779b97f4a7c15);
        // SAFETY: as for epoch, every field is atomic.
        unsafe { &(*(self.0.0 as *const Table)).remembered[(hash >> 50) as usize] }
    }

    /// What a process of this runtime last [`remember`](Self::remember)ed of
    /// the inode, if another inode has not taken its slot. The value says
    /// itself whether it still holds.
    pub fn remembered(&self, device: i32, inode: u64) -> Option<[u64; 5]> {
        let slot = self.remembered_slot(device, inode);
        let sequence = slot.sequence.load(Acquire);
        if sequence & 1 != 0
            || slot.inode.load(Relaxed) != inode
            || slot.device.load(Relaxed) != device as u32 as u64
        {
            return None;
        }
        let value = std::array::from_fn(|i| slot.value[i].load(Relaxed));
        fence(Acquire);
        (slot.sequence.load(Relaxed) == sequence).then_some(value)
    }

    /// Keeps `value` for the inode, unless another process fills the slot.
    pub fn remember(&self, device: i32, inode: u64, value: [u64; 5]) {
        let slot = self.remembered_slot(device, inode);
        let sequence = slot.sequence.load(Relaxed);
        if sequence & 1 != 0
            || slot
                .sequence
                .compare_exchange(sequence, sequence + 1, Acquire, Relaxed)
                .is_err()
        {
            return;
        }
        fence(Release);
        slot.inode.store(inode, Relaxed);
        slot.device.store(device as u32 as u64, Relaxed);
        for (to, from) in slot.value.iter().zip(value) {
            to.store(from, Relaxed);
        }
        slot.sequence.store(sequence + 2, Release);
    }

    pub fn creations(&self, device: i32, inode: u64) -> &Creations {
        // Collisions only cause an opener to take the directory lock.
        let slot =
            (inode ^ (device as u32 as u64).wrapping_mul(0x9e3779b9)) as usize % CREATION_SLOTS;
        // SAFETY: as for epoch, both counters are atomic.
        unsafe { &(*(self.0.0 as *const Table)).creations[slot] }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_remembered_value_is_whole_and_its_inodes() {
        let root = std::env::temp_dir().join(format!("aim-remembered-{}", std::process::id()));
        std::fs::create_dir(&root).unwrap();
        let state = InodeState::open(&root).unwrap();
        assert_eq!(state.remembered(1, 7), None);
        std::thread::scope(|scope| {
            for writer in 0..4u64 {
                let state = &state;
                scope.spawn(move || {
                    for i in 0..50_000 {
                        state.remember(1, 7, [writer << 32 | i; 5]);
                        let value = state.remembered(1, 7).unwrap_or_default();
                        assert_eq!(value, [value[0]; 5]);
                    }
                });
            }
        });
        state.remember(1, 7, [5; 5]);
        assert_eq!(state.remembered(1, 7), Some([5; 5]));
        assert_eq!(state.remembered(2, 7), None);
        // A writer that died in the slot.
        let slot = state.remembered_slot(1, 7);
        slot.sequence.fetch_add(1, Release);
        assert_eq!(state.remembered(1, 7), None);
        state.remember(1, 7, [6; 5]);
        assert_eq!(state.remembered(1, 7), None);
        crate::kernfs::retire(&root).unwrap();
        std::fs::remove_dir_all(root).unwrap();
    }
}
