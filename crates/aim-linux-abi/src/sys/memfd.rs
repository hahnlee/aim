//! memfd_create and file seals.
//!
//! Guest-init or a lazy standalone broker owns Mach entries. An endpoint
//! identifies each description across fork, exec and descriptor transfer.
pub(super) mod standalone;
use std::collections::HashMap;
use std::sync::{Mutex, atomic::Ordering};
#[cfg(test)]
use std::{ffi::CString, os::fd::AsRawFd};

use super::cred::{self, CAP_DAC_OVERRIDE, CAP_SYS_ADMIN};
use super::fdtab::{self, Kind};
use super::vmmap;
use crate::errno::{self, EINVAL, EPERM};

const MFD_CLOEXEC: u64 = 1;
const MFD_ALLOW_SEALING: u64 = 2;
const MFD_HUGETLB: u64 = 4;
const MFD_NOEXEC_SEAL: u64 = 8;
const MFD_EXEC: u64 = 0x10;

pub const F_SEAL_SEAL: u32 = 1;
pub const F_SEAL_SHRINK: u32 = 2;
pub const F_SEAL_GROW: u32 = 4;
pub const F_SEAL_WRITE: u32 = 8;
pub const F_SEAL_FUTURE_WRITE: u32 = 0x10;
pub const F_SEAL_EXEC: u32 = 0x20;
const F_ALL_SEALS: u32 = 0x3f;

const PAGE: u64 = 16384;
pub(super) mod eof;

pub type Key = (u64, u64);

pub(super) mod native;
pub(super) fn kind_key(kind: &Kind) -> Option<Key> {
    match kind {
        Kind::Memory(o) => Some(o.key()),
        _ => None,
    }
}
struct Memfd {
    inode: Option<std::sync::Arc<native::Mapping<aim_binder_host::memfd::open::Header>>>,
    name: String,
    /// Contiguous local alias of the broker entries:
    /// (base, size).
    anon: Option<(u64, u64)>,
    /// Live shared views (start, length, file offset). VM mutations update these under the mapping-change lock.
    views: Vec<(u64, u64, u64)>,
    eof: Vec<eof::Guard>,
    orphaned: bool,
}

impl Memfd {
    fn new(name: String) -> Memfd {
        Memfd {
            inode: None,
            name,
            anon: None,
            views: Vec::new(),

            eof: Vec::new(),
            orphaned: false,
        }
    }
}

static MEMFDS: Mutex<Option<HashMap<Key, Memfd>>> = Mutex::new(None);
// Protect the contiguous source while growing or reclaiming it.
static RECLAIM: Mutex<()> = Mutex::new(());
// Hold from the host VM mutation through publication of its owned views.
// Like Linux's mmap_lock, this orders overlapping syscalls with their records.
// Callers take the VM epoch first; mprotect already holds it exclusively.
static MAPPING_CHANGE: Mutex<()> = Mutex::new(());

pub(super) fn mapping_change() -> std::sync::MutexGuard<'static, ()> {
    MAPPING_CHANGE.lock().unwrap()
}

fn with<T>(f: impl FnOnce(&mut HashMap<Key, Memfd>) -> T) -> T {
    f(MEMFDS.lock().unwrap().get_or_insert_with(HashMap::new))
}

/// Publish a descriptor atomically with cancelling its orphan status. Take
/// MEMFDS before the fd table, also used by the last-descriptor check.
pub(super) fn install<T>(o: &native::Open, publish: impl FnOnce() -> T) -> T {
    with(|m| {
        let f = m.entry(o.key()).or_insert_with(|| Memfd::new(o.name()));
        f.inode = Some(o.inode.clone());
        f.orphaned = false;
        publish()
    })
}

/// A descriptor of memfd `k` was closed; whether that was its last
/// reference, so that it is to be reclaimed ([`reclaim_closed`]).
pub(super) fn closed(k: Key) -> bool {
    with(|m| {
        let Some(f) = m.get_mut(&k) else { return false };
        f.orphaned = fdtab::fds_where(|kind| kind_key(kind) == Some(k)).is_empty();
        f.orphaned && f.views.is_empty()
    })
}

/// Reclaim the memfds whose last descriptor was closed, outside the fd
/// table's lifecycle lock: the backing is unmapped and the record dropped
/// under the VM epoch, as any other unmap, so a fork never copies a
/// half-reclaimed memfd or records one it does not copy.
pub(super) fn reclaim_closed() {
    let _epoch = super::verity_pager::mutation();
    reclaim();
}

/// Retry only objects with no descriptors, including private syscall pins.
/// Keep the converted contents while a view could receive its fd again.
/// A fork child runs it once its descriptors are restored: a memfd whose
/// last descriptor the parent closed while it forked comes with no
/// descriptor and no view.
pub(super) fn reclaim() {
    let _guard = RECLAIM.lock().unwrap();
    with(|m| {
        m.retain(|_, f| {
            if !f.orphaned || !f.views.is_empty() {
                return true;
            }
            if let Some((base, size)) = f.anon {
                // Seal checks in another process must not identify a later
                // allocation at this address as an alias of this memfd.
                if let Err(error) = retire_viewer(f) {
                    crate::diag!("memfd viewer retirement failed: errno={error}");
                    return true;
                }
                // Each other process's mappings retain their own VM reference.
                let result = unsafe { libc::munmap(base as *mut _, size as usize) };
                if result != 0 {
                    crate::diag!("memfd backing retirement failed: errno={}", errno::last());
                    return true;
                }
            }
            false
        });
    });
}

fn stat_fd(fd: i32) -> Option<libc::stat> {
    if let Some(o) = native::get(fd) {
        return Some(o.stat());
    }
    None
}
fn key_of(st: &libc::stat) -> Key {
    (st.st_dev as u32 as u64, st.st_ino)
}

pub fn key(fd: i32) -> Option<Key> {
    Some(native::get(fd)?.key())
}
fn set_seals(fd: i32, seals: u32) -> i64 {
    let Some(o) = native::get(fd) else {
        return -(EINVAL as i64);
    };
    o.inode.seals.fetch_or(seals, Ordering::SeqCst);
    0
}
fn read_seals(fd: i32) -> u32 {
    native::get(fd).map_or(0, |o| o.inode.seals.load(Ordering::SeqCst))
}
fn alive(pid: i32) -> bool {
    // SAFETY: signal 0 only checks.
    unsafe { libc::kill(pid, 0) == 0 || *libc::__error() == libc::EPERM }
}

/// The inode lock is separate from guest flock and record locks. Keep it
/// through mmap, not just its seal check, as Linux's i_mmap_writable does.
pub type StateLock = aim_storage::kernfs::MemfdLock;

fn state_lock() -> Result<StateLock, i64> {
    let root = crate::vfs::runtime_dir().ok_or(-(errno::ENODEV as i64))?;
    StateLock::acquire(root)
        .map_err(|e| -(errno::from_darwin(e.raw_os_error().unwrap_or(libc::EIO)) as i64))
}

/// chmod and F_ADD_SEALS share the inode's seal/mode critical section.
pub fn lock_mode(fd: i32) -> Result<Option<StateLock>, i64> {
    if stat_fd(fd).is_some() {
        state_lock().map(Some)
    } else {
        Ok(None)
    }
}

/// `proc_regioninfo` (`<sys/proc_info.h>`).
#[repr(C)]
struct RegionInfo {
    protection: u32,
    max_protection: u32,
    inheritance: u32,
    flags: u32,
    offset: u64,
    behavior: u32,
    user_wired_count: u32,
    user_tag: u32,
    pages_resident: u32,
    pages_shared_now_private: u32,
    pages_swapped_out: u32,
    pages_dirtied: u32,
    ref_count: u32,
    shadow_depth: u32,
    share_mode: u32,
    private_pages_resident: u32,
    shared_pages_resident: u32,
    obj_id: u32,
    depth: u32,
    address: u64,
    size: u64,
}

/// `proc_regionwithpathinfo`.
#[repr(C)]
struct RegionWithPath {
    info: RegionInfo,
    vip: libc::vnode_info_path,
}

/// `PROC_PIDREGIONPATHINFO`.
const PROC_PIDREGIONPATHINFO: i32 = 8;

/// Whether host process `pid` has a guest shared view of `k` that may be
/// written (its maximum protection has write), as [`mapped_writable`]
/// looks in this process.
fn viewed_writable_by(pid: i32, k: Key, anon: Option<(u64, u64)>) -> bool {
    let size = std::mem::size_of::<RegionWithPath>() as i32;
    // Growth preserves each existing VM object. An alias of any extent
    // counts, including an alias that starts beyond the original capacity.
    let mut objects = Vec::new();
    if let Some((base, len)) = anon {
        let mut cursor = base;
        while cursor < base.saturating_add(len) {
            let mut r: RegionWithPath = unsafe { std::mem::zeroed() };
            let n = unsafe {
                libc::proc_pidinfo(
                    pid,
                    PROC_PIDREGIONPATHINFO,
                    cursor,
                    (&raw mut r).cast(),
                    size,
                )
            };
            let end = r.info.address.saturating_add(r.info.size);
            if n != size || r.info.address > cursor || end <= cursor {
                break;
            }
            objects.push(r.info.obj_id);
            cursor = end;
        }
    }
    let mut at = super::arena::LO;
    while at < super::arena::HI {
        // SAFETY: zeroed plain data, filled by proc_pidinfo up to its size.
        let mut r: RegionWithPath = unsafe { std::mem::zeroed() };
        let n = unsafe {
            libc::proc_pidinfo(pid, PROC_PIDREGIONPATHINFO, at, (&raw mut r).cast(), size)
        };
        if n < size || r.info.address >= super::arena::HI {
            return false;
        }
        let st = &r.vip.vip_vi.vi_stat;
        if r.info.inheritance == 0
            && r.info.max_protection & libc::PROT_WRITE as u32 != 0
            && r.info.user_tag != super::window::TAG
            && ((st.vst_dev as u32 as u64, st.vst_ino) == k
                || (objects.contains(&r.info.obj_id)
                    && !anon.is_some_and(|(base, len)| {
                        r.info.address >= base && r.info.address + r.info.size <= base + len
                    })))
        {
            return true;
        }
        at = r.info.address + r.info.size.max(1);
    }
    false
}

fn viewed_writable_elsewhere(fd: i32, k: Key) -> bool {
    let me = std::process::id() as i32;
    if let Some(o) = native::get(fd) {
        return o.inode.viewers.iter().any(|v| {
            let pid = v.pid.load(Ordering::SeqCst);
            pid > 0
                && pid != me
                && alive(pid)
                && viewed_writable_by(
                    pid,
                    k,
                    Some((v.base.load(Ordering::SeqCst), v.len.load(Ordering::SeqCst))),
                )
        });
    }
    false
}
pub fn memfd_create(a: [u64; 6]) -> i64 {
    let flags = a[1];
    if flags & !(MFD_CLOEXEC | MFD_ALLOW_SEALING | MFD_NOEXEC_SEAL | MFD_EXEC) != 0
        || flags & MFD_HUGETLB != 0
        || flags & (MFD_NOEXEC_SEAL | MFD_EXEC) == (MFD_NOEXEC_SEAL | MFD_EXEC)
    {
        return -(EINVAL as i64);
    }
    let scope = match noexec_scope() {
        Ok(scope) => scope,
        Err(error) => return -(error as i64),
    };
    let flags = match noexec_flags(flags, scope) {
        Ok(flags) => flags,
        Err(error) => {
            static LIMIT: Mutex<super::kmsg::Ratelimit> = Mutex::new(super::kmsg::Ratelimit::new());
            let text = format!(
                "{}[{}]: memfd_create() requires MFD_NOEXEC_SEAL with vm.memfd_noexec={scope}",
                super::procfs::own_comm(),
                super::thread::gettid(),
            );
            // KERN_ERR, as `pr_err_ratelimited` logs it.
            super::kmsg::printk_ratelimited(
                &LIMIT,
                "check_sysctl_memfd_noexec",
                3,
                text.as_bytes(),
            );
            return -(error as i64);
        }
    };
    // SAFETY: guest string.
    let owned_name = match super::user_memory::read_cstr(a[0], 250) {
        Ok(bytes) => bytes,
        Err(36) => return -(EINVAL as i64),
        Err(error) => return -(error as i64),
    };
    let name = owned_name.as_slice();
    if name.len() > 249 {
        return -(EINVAL as i64);
    }
    let noexec = flags & MFD_NOEXEC_SEAL != 0;
    let seals = if noexec {
        F_SEAL_EXEC
    } else if flags & MFD_ALLOW_SEALING == 0 {
        F_SEAL_SEAL
    } else {
        0
    };
    let mut data = vec![noexec as u8, seals as u8];
    let id = cred::current();
    data.extend_from_slice(&id.uid[super::attrs::FS].to_le_bytes());
    data.extend_from_slice(&id.gid[super::attrs::FS].to_le_bytes());
    data.extend_from_slice(name);
    native::open(None, data, flags & MFD_CLOEXEC != 0)
}
pub const NOEXEC_SYSCTL: &str = "/proc/sys/vm/memfd_noexec";

/// `vm.memfd_noexec` starts at zero. Its recorded value is shared by all
/// processes of the runtime, including children and exec successors.
pub fn noexec_scope() -> Result<u32, errno::Errno> {
    let _guard = state_lock().map_err(|error| -error as i32)?;
    read_noexec_scope()
}

fn read_noexec_scope() -> Result<u32, errno::Errno> {
    let (host, area) = crate::vfs::lookup(NOEXEC_SYSCTL);
    if area != crate::vfs::Area::Kernfs {
        return Ok(0);
    }
    match aim_storage::kernfs::read(host) {
        Ok(bytes) => parse_noexec(&bytes),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(0),
        Err(error) => Err(errno::from_darwin(
            error.raw_os_error().unwrap_or(libc::EIO),
        )),
    }
}

fn parse_noexec(bytes: &[u8]) -> Result<u32, errno::Errno> {
    let text = std::str::from_utf8(bytes).map_err(|_| EINVAL)?;
    text.trim()
        .parse::<u32>()
        .ok()
        .filter(|&n| n <= 2)
        .ok_or(EINVAL)
}

pub fn open_noexec(flags: u64) -> i64 {
    let write = flags & 3 != 0;
    let id = cred::current();
    if write && id.uid[super::attrs::FS] != 0 && !cred::capable(CAP_DAC_OVERRIDE) {
        return -(errno::EACCES as i64);
    }
    let scope = match noexec_scope() {
        Ok(scope) => scope,
        Err(error) => return -(error as i64),
    };
    if !write {
        return super::control::snapshot(NOEXEC_SYSCTL, format!("{scope}\n").as_bytes(), flags);
    }
    super::control::transaction(
        NOEXEC_SYSCTL,
        format!("{scope}\n").as_bytes(),
        flags,
        Some(super::knob::Knob::MemfdNoexec),
    )
}

pub(super) fn write_noexec(bytes: &[u8]) -> Result<u32, errno::Errno> {
    if !cred::capable(CAP_SYS_ADMIN) {
        return Err(EPERM);
    }
    let value = parse_noexec(bytes)?;
    let _guard = state_lock().map_err(|error| -error as i32)?;
    let (host, area) = crate::vfs::lookup(NOEXEC_SYSCTL);
    if area != crate::vfs::Area::Kernfs {
        return Err(errno::EACCES);
    }
    let store = || -> std::io::Result<()> {
        std::fs::create_dir_all(host.parent().unwrap())?;
        aim_storage::kernfs::create(&host, 0o644, [])?;
        aim_storage::kernfs::write(&host, format!("{value}\n"))
    };
    store().map_err(|e| errno::from_darwin(e.raw_os_error().unwrap_or(libc::EIO)))?;
    Ok(value)
}

/// `check_sysctl_memfd_noexec`: a memfd asked for with neither MFD_EXEC
/// nor MFD_NOEXEC_SEAL gets MFD_NOEXEC_SEAL from scope 1 (NOEXEC_SEAL) up,
/// MFD_EXEC below; from scope 2 (NOEXEC_ENFORCED) one without
/// MFD_NOEXEC_SEAL is EACCES.
fn noexec_flags(mut flags: u64, scope: u32) -> Result<u64, crate::errno::Errno> {
    const NOEXEC_SEAL: u32 = 1;
    const NOEXEC_ENFORCED: u32 = 2;
    if flags & (MFD_EXEC | MFD_NOEXEC_SEAL) == 0 {
        flags |= if scope >= NOEXEC_SEAL {
            MFD_NOEXEC_SEAL
        } else {
            MFD_EXEC
        };
    }
    if flags & MFD_NOEXEC_SEAL == 0 && scope >= NOEXEC_ENFORCED {
        return Err(crate::errno::EACCES);
    }
    Ok(flags)
}

pub(super) fn truncate(fd: i32, len: i64, k: Key) -> i64 {
    let _seals = match state_lock() {
        Ok(lock) => lock,
        Err(e) => return e,
    };
    let _guard = RECLAIM.lock().unwrap();
    let Some(st) = stat_fd(fd) else {
        return -(errno::last() as i64);
    };
    if resize_sealed(fd, len as u64) {
        return -(EPERM as i64);
    }
    if let Some(o) = native::get(fd) {
        if len < 0 || o.access() == 0 {
            return -(EINVAL as i64);
        }
        if len < st.st_size
            && let Err(e) = super::binder::truncate_memfd(fd, len as u64)
        {
            return -(e as i64);
        }
        o.inode.len.store(len as u64, Ordering::SeqCst);
        return eof::resized(k, fd, len as u64).map_or_else(|e| -(e as i64), |()| 0);
    }
    -(errno::EBADF as i64)
}
/// Open of `/proc/<pid>/fd/N` naming memfd `fd`: a new open file
/// description of the same file. None when `fd` is not a memfd.
pub fn reopen(fd: i32, host_flags: i32) -> Option<i64> {
    let st = stat_fd(fd)?;
    if let Some(o) = native::get(fd) {
        let mut want = match host_flags & libc::O_ACCMODE {
            libc::O_RDONLY => 4,
            libc::O_WRONLY => 2,
            libc::O_RDWR => 6,
            _ => return Some(-(EINVAL as i64)),
        };
        if host_flags & libc::O_TRUNC != 0 {
            want |= 2;
        }
        if !super::attrs::permits(&st, want, &cred::current(), super::attrs::FS) {
            return Some(-(errno::EACCES as i64));
        }
        let new = native::open(
            Some(fd),
            vec![(host_flags & libc::O_ACCMODE) as u8],
            host_flags & libc::O_CLOEXEC != 0,
        );
        if new >= 0
            && host_flags & (libc::O_APPEND | libc::O_NONBLOCK) != 0
            && let Err(e) = fdtab::set_status_flags(
                new as i32,
                host_flags & (libc::O_APPEND | libc::O_NONBLOCK),
            )
        {
            let _ = fdtab::close_owned_guest(new as i32, false);
            return Some(-(e as i64));
        }
        if new >= 0 && host_flags & libc::O_TRUNC != 0 {
            let result = truncate(new as i32, 0, o.key());
            if result < 0 {
                let _ = fdtab::close_owned_guest(new as i32, false);
                return Some(result);
            }
        }
        return Some(new);
    }
    None
}
pub fn seals(fd: i32) -> Option<u32> {
    key(fd)?;
    Some(read_seals(fd))
}

pub fn get_seals(fd: i32) -> i64 {
    match seals(fd) {
        Some(s) => s as i64,
        None => -(EINVAL as i64),
    }
}

/// A shared mapping of `k` by the guest of this process that may be
/// written (`vma_is_shared_maywrite`).
fn access_flags(fd: i32) -> i32 {
    native::get(fd).map_or_else(|| unsafe { libc::fcntl(fd, libc::F_GETFL) }, |o| o.access())
}
fn mapped_writable(k: Key) -> bool {
    let anon = with(|m| m.get(&k).and_then(|f| f.anon));
    viewed_writable_by(std::process::id() as i32, k, anon)
}

/// A new shared view `[base, base + len)` of `fd` with protection `prot`:
/// read-only while a write seal is set, it may never be written
/// (`memfd_check_seals_mmap` clears `VM_MAYWRITE`).
pub fn seal_view(fd: i32, base: u64, len: u64, prot: i32) {
    if prot & libc::PROT_WRITE == 0
        && (access_flags(fd) & libc::O_ACCMODE == libc::O_RDONLY
            || seals(fd).is_some_and(|s| s & (F_SEAL_WRITE | F_SEAL_FUTURE_WRITE) != 0))
    {
        // SAFETY: lowering the maximum protection of our own new view.
        if let Some(view) = vmmap::info_at(base) {
            unsafe {
                crate::patch::vm::mach_vm_protect(
                    crate::patch::vm::task(),
                    base,
                    len,
                    1,
                    view.max_prot as i32 & !libc::PROT_WRITE,
                )
            };
        }
    }
}

/// Whether chmod to `mode` from `old` is refused by F_SEAL_EXEC
/// (`shmem_setattr`: the exec bits cannot change).
pub fn chmod_sealed(fd: i32, old: u32, mode: u32) -> bool {
    (old ^ mode) & 0o111 != 0 && seals(fd).is_some_and(|s| s & F_SEAL_EXEC != 0)
}

pub fn add_seals(fd: i32, add: u32) -> i64 {
    // SAFETY: plain fcntl.
    let fl = access_flags(fd);
    if fl < 0 {
        return -(errno::last() as i64);
    }
    if fl & libc::O_ACCMODE == libc::O_RDONLY {
        return -(EPERM as i64);
    }
    if add & !F_ALL_SEALS != 0 {
        return -(EINVAL as i64);
    }
    let Some(mut st) = stat_fd(fd) else {
        return -(EINVAL as i64);
    };
    let _g = match state_lock() {
        Ok(lock) => lock,
        Err(error) => return error,
    };
    st = stat_fd(fd).unwrap_or(st);
    let cur = read_seals(fd);
    if cur & F_SEAL_SEAL != 0 {
        return -(EPERM as i64);
    }
    let explicit_write = add & F_SEAL_WRITE != 0;
    let mut add = add;
    // SEAL_EXEC implies the write seals on an executable memfd (W^X).
    if add & F_SEAL_EXEC != 0 && st.st_mode & 0o111 != 0 {
        add |= F_SEAL_SHRINK | F_SEAL_GROW | F_SEAL_WRITE | F_SEAL_FUTURE_WRITE;
    }
    // Linux checks an explicitly requested WRITE before EXEC adds its
    // implied seals; existing views survive EXEC alone.
    if !explicit_write || cur & F_SEAL_WRITE != 0 {
        return set_seals(fd, add & !cur);
    }
    // `mapping_deny_writable`: views that may be written in any process
    // are EBUSY; new ones wait on StateLock through the host mmap.
    let k = key_of(&st);
    let r = if mapped_writable(k) || viewed_writable_elsewhere(fd, k) {
        -(libc::EBUSY as i64)
    } else {
        set_seals(fd, add & !cur)
    };
    r
}

/// Whether a write through `fd` is refused by a seal.
pub fn write_sealed(fd: i32) -> bool {
    seals(fd).is_some_and(|s| s & (F_SEAL_WRITE | F_SEAL_FUTURE_WRITE) != 0)
}

/// Whether resizing `fd` from its current size to `new` is refused.
pub fn resize_sealed(fd: i32, new: u64) -> bool {
    let Some(st) = stat_fd(fd) else {
        return false;
    };
    let s = read_seals(fd);
    let cur = st.st_size as u64;
    (new < cur && s & F_SEAL_SHRINK != 0) || (new > cur && s & F_SEAL_GROW != 0)
}

pub fn anon_name(addr: u64) -> Option<String> {
    with(|m| {
        m.values()
            .find(|f| f.anon.is_some_and(|(b, s)| (b..b + s).contains(&addr)))
            .map(|f| format!("/memfd:{} (deleted)", f.name))
    })
}

const EXTENT: u64 = aim_binder_host::wire::MEMFD_EXTENT_SIZE;

// Only the current protection matters here. The Mach basic region
// query avoids walking resident pages across the entire source extent.
fn source_writable(base: u64) -> bool {
    crate::patch::vm::region(base)
        .is_some_and(|(lo, hi, prot, _)| lo <= base && base < hi && prot & libc::PROT_WRITE != 0)
}

// Map the daemon's entries into one contiguous source. An extent keeps
// its identity across independent growth in different processes.
fn distributed_range(fd: i32, size: u64) -> Result<u64, i64> {
    use crate::patch::vm::{VM_FLAGS_FIXED, VM_FLAGS_OVERWRITE, mach_vm_map, task};
    let base = super::mem::allocate(size)?;
    let result = (|| {
        let mut offset = 0;
        while offset < size {
            let (entry, writable) =
                super::binder::memfd_extent(fd, offset).map_err(|e| -(e as i64))?;
            let mut at = base + offset;
            // SAFETY: replace only our reservation. The source is RW,
            // with execute available on a separately protected alias.
            let kr = unsafe {
                mach_vm_map(
                    task(),
                    &mut at,
                    (size - offset).min(EXTENT),
                    0,
                    VM_FLAGS_FIXED | VM_FLAGS_OVERWRITE,
                    entry,
                    0,
                    0,
                    if writable { 3 } else { 1 },
                    if writable { 7 } else { 5 },
                    0,
                )
            };
            aim_binder_host::mach::release_send(entry);
            if kr != 0 {
                return Err(-(errno::ENOMEM as i64));
            }
            offset += EXTENT;
        }
        Ok(base)
    })();
    if result.is_err() {
        aim_binder_host::mach::unmap(base, size);
    }
    result
}

// RECLAIM pins the current contiguous source during I/O and replacement.
// Re-aliasing its prefix (instead of copying it) preserves existing mappings,
// including aliases inherited by fork children.
fn grow(k: Key, fd: i32, old: (u64, u64), end: u64) -> Result<(u64, u64), i64> {
    let end = if end <= old.1 {
        if source_writable(old.0)
            || access_flags(fd) & libc::O_ACCMODE != libc::O_RDWR
            || write_sealed(fd)
        {
            return Ok(old);
        }
        old.1
    } else {
        end.max(old.1.saturating_mul(2).min(old.1 + (64 << 20)))
    };
    let size = end.checked_add(PAGE - 1).ok_or(-(libc::EFBIG as i64))? & !(PAGE - 1);
    let base = distributed_range(fd, size)?;
    let result = install_source(k, base, size);
    if let Err(e) = result {
        aim_binder_host::mach::unmap(base, size);
        return Err(e);
    }
    aim_binder_host::mach::unmap(old.0, old.1);
    Ok((base, size))
}

fn install_source(k: Key, base: u64, size: u64) -> Result<(), i64> {
    with(|m| {
        let f = m.get_mut(&k).ok_or(-(errno::ENOENT as i64))?;
        native::viewer(
            f.inode.as_ref().ok_or(-(errno::EBADF as i64))?,
            Some((base, size)),
        )
        .map_err(|e| -(e as i64))?;
        f.anon = Some((base, size));
        Ok(())
    })
}

fn ensure_range(k: Key, fd: i32, min_size: u64) -> Result<(u64, u64), i64> {
    if let Some(a) = with(|m| m.get(&k).and_then(|f| f.anon)) {
        return grow(k, fd, a, min_size);
    }
    let size = min_size
        .checked_add(PAGE - 1)
        .ok_or(-(libc::EFBIG as i64))?
        & !(PAGE - 1);
    let base = distributed_range(fd, size)?;
    if let Err(e) = install_source(k, base, size) {
        aim_binder_host::mach::unmap(base, size);
        return Err(e);
    }
    Ok((base, size))
}
/// Remove just the replaced pieces, retaining both sides and their offsets.
fn remove_views(m: &mut HashMap<Key, Memfd>, lo: u64, hi: u64) -> bool {
    if lo >= hi {
        return false;
    }
    let mut last = false;
    let mut changed = false;
    for f in m.values_mut() {
        changed |= !eof::cut(&mut f.eof, lo, hi).is_empty();
        if !f.views.iter().any(|&(b, n, _)| b < hi && lo < b + n) {
            continue;
        }
        for (b, n, off) in std::mem::take(&mut f.views) {
            let end = b + n;
            if end <= lo || hi <= b {
                f.views.push((b, n, off));
            } else {
                if b < lo {
                    f.views.push((b, lo - b, off));
                }
                if hi < end {
                    f.views.push((hi, end - hi, off + hi - b));
                }
            }
        }
        last |= f.orphaned && f.views.is_empty();
    }
    if changed {
        eof::publish(m);
    }
    last
}

/// A successful host unmap or replacement, including partial VM mutations.
/// Reclaim only at a last unmap; unrelated memory needs no VM query.
pub(super) fn unmapped(start: u64, len: u64) {
    if with(|m| remove_views(m, start, start + len)) {
        reclaim();
    }
}

/// This process mapped memfd `k` shared at `[start, start+len)` from `off`.
pub fn note_view(k: Key, start: u64, len: u64, off: u64) {
    let replaced = with(|m| {
        let replaced = remove_views(m, start, start + len);
        if let Some(f) = m.get_mut(&k) {
            f.views.push((start, len, off));
        }
        replaced
    });
    if replaced {
        reclaim();
    }
}

/// mremap made `[to, to+len)` another view of `[from, from+len)`.
pub fn note_alias(from: u64, to: u64, len: u64) {
    let replaced = with(|m| {
        let aliases: Vec<(Key, u64, u64, u64)> = m
            .iter()
            .flat_map(|(&k, f)| f.views.iter().map(move |&v| (k, v)))
            .filter_map(|(k, (start, vlen, off))| {
                let (lo, hi) = (start.max(from), (start + vlen).min(from + len));
                (lo < hi).then(|| (k, to + (lo - from), hi - lo, off + (lo - start)))
            })
            .collect();
        let guards: Vec<_> = m
            .iter()
            .flat_map(|(&k, f)| {
                f.eof.iter().filter_map(move |r| {
                    let lo = from.max(r.lo);
                    let hi = (from + len).min(r.hi);
                    (lo < hi).then(|| {
                        (
                            k,
                            eof::Guard {
                                lo: to + (lo - from),
                                hi: to + (hi - from),
                                prot: r.prot,
                            },
                        )
                    })
                })
            })
            .collect();
        let replaced = remove_views(m, to, to + len);
        if !guards.is_empty() {
            for (k, r) in guards {
                m.get_mut(&k).unwrap().eof.push(r);
            }
            eof::publish(m);
        }
        for (k, start, len, off) in aliases {
            m.get_mut(&k).unwrap().views.push((start, len, off));
        }
        replaced
    });
    if replaced {
        reclaim();
    }
}

pub fn map_shared(fd: i32, addr: u64, len: u64, prot: i32, fixed: bool, off: u64) -> Option<i64> {
    let Some(st) = stat_fd(fd) else {
        return None;
    };
    let k = key_of(&st);
    let _guard = match state_lock() {
        Ok(lock) => lock,
        Err(error) => return Some(error),
    };

    // A shared view of a description open for writing may be written
    // (`VM_MAYWRITE`), whatever its protection now.
    // SAFETY: plain fcntl.
    let access = access_flags(fd) & libc::O_ACCMODE;
    let writable = access == libc::O_RDWR;
    if access == libc::O_WRONLY || !writable && prot & libc::PROT_WRITE != 0 {
        return Some(-(errno::EACCES as i64));
    }

    let seals = read_seals(fd);
    if prot & libc::PROT_WRITE != 0 && seals & (F_SEAL_WRITE | F_SEAL_FUTURE_WRITE) != 0 {
        return Some(-(EPERM as i64));
    }
    let source_guard = RECLAIM.lock().unwrap();
    let (base, size) = match ensure_range(k, fd, off + len) {
        Ok(a) => a,
        Err(e) => return Some(e),
    };
    if off + len > size {
        return Some(-(libc::ENOMEM as i64));
    }
    let target = if fixed {
        addr
    } else {
        match super::mem::allocate(len) {
            Ok(a) => a,
            Err(e) => return Some(e),
        }
    };
    if let Err(e) = super::mem::remap_known_shared(target, base + off, len) {
        return Some(e);
    }
    drop(source_guard);
    note_view(k, target, len, off);
    // SAFETY: the view we just created.
    if unsafe { libc::mprotect(target as *mut _, len as usize, prot) } < 0 {
        return Some(-(errno::last() as i64));
    }
    seal_view(fd, target, len, prot);
    if off + len > st.st_size as u64
        && let Err(e) = eof::refresh(k, st.st_size as u64)
    {
        return Some(-(e as i64));
    }
    Some(target as i64)
}

pub fn rw(fd: i32, buf: u64, len: usize, pos: Option<i64>, write: bool) -> Option<i64> {
    let k = key(fd)?;
    let attach = with(|m| m.get(&k).is_some_and(|f| f.anon.is_none()));
    let _seals = match state_lock() {
        Ok(g) => g,
        Err(e) => return Some(e),
    };
    if write && write_sealed(fd) {
        return Some(-(EPERM as i64));
    }
    let _guard = RECLAIM.lock().unwrap();
    let old = if attach {
        match ensure_range(k, fd, PAGE) {
            Ok(r) => r,
            Err(e) => return Some(e),
        }
    } else {
        with(|m| m.get(&k).and_then(|f| f.anon))?
    };
    let Some(st) = stat_fd(fd) else {
        return Some(-(errno::last() as i64));
    };
    let o = native::get(fd)?;
    if o.access() == if write { 0 } else { 1 } {
        return Some(-(errno::EBADF as i64));
    }
    let at = if write && unsafe { libc::fcntl(fd, libc::F_GETFL) } & libc::O_APPEND != 0 {
        st.st_size
    } else {
        pos.unwrap_or_else(|| o.pos.offset.load(Ordering::SeqCst))
    };
    if at < 0 {
        return Some(-(errno::EINVAL as i64));
    }
    let at = at as u64;
    if len == 0 {
        return Some(0);
    }
    if !write && at >= st.st_size as u64 {
        return Some(0);
    }
    let needed = if write {
        let Some(end) = at.checked_add(len as u64).filter(|&n| n <= i64::MAX as u64) else {
            return Some(-(libc::EFBIG as i64));
        };
        if end > st.st_size as u64 && read_seals(fd) & F_SEAL_GROW != 0 {
            return Some(-(EPERM as i64));
        }
        end
    } else {
        (st.st_size as u64).min(at.saturating_add(len as u64))
    };
    let (base, size) = match grow(k, fd, old, needed) {
        Ok(range) => range,
        Err(e) => return Some(e),
    };
    let end = if write {
        size
    } else {
        (st.st_size as u64).min(size)
    };
    let n = (len as u64).min(end.saturating_sub(at));
    if n == 0 {
        return Some(0);
    }
    if write && !source_writable(base) {
        return Some(-(EPERM as i64));
    }
    // SAFETY: inside the memfd's memory and the guest buffer.
    unsafe {
        if write {
            user_try!(super::user_memory::copy_bytes(
                buf as *const u8,
                (base + at) as *mut u8,
                n as usize
            ));
        } else {
            user_try!(super::user_memory::copy_bytes(
                (base + at) as *const u8,
                buf as *mut u8,
                n as usize
            ));
        }
        if write && at + n > st.st_size as u64 {
            o.inode.len.store(at + n, Ordering::SeqCst);
            if let Err(e) = eof::resized(k, fd, at + n) {
                return Some(-(e as i64));
            }
        }
        if pos.is_none() {
            o.pos.offset.store((at + n) as i64, Ordering::SeqCst);
        }
    }
    Some(n as i64)
}

fn retire_viewer(f: &Memfd) -> Result<(), i32> {
    if let Some(h) = &f.inode {
        native::viewer(h, None)?;
    }
    Ok(())
}
pub fn needs_host_exec() -> bool {
    with(|m| {
        m.values()
            .any(|f| f.anon.is_some() && (!f.orphaned || super::shared_files::active()))
    })
}
/// The arena teardown already unmapped every view and anonymous backing.
/// Retire their identities before the loader can reuse any address.
pub(super) fn exec_reset() -> Result<(), errno::Errno> {
    with(|m| {
        for f in m.values_mut() {
            if f.anon.is_some() {
                if !f.orphaned {
                    return Err(errno::EBUSY);
                }
                retire_viewer(f)?;
            }
            f.views.clear();
            f.eof.clear();
        }
        m.retain(|_, f| !f.orphaned);
        eof::publish(m);
        Ok(())
    })
}

/// Fork: the memfds this process knows, with their executable-mode
/// memory (shared with the child, as the file is).
pub(super) fn fork_save(w: &mut super::fork_state::Writer) {
    let m = MEMFDS.lock().unwrap();
    let all: Vec<_> = m.iter().flatten().collect();
    w.seq(all.into_iter(), |w, (k, f)| {
        w.u64(k.0);
        w.u64(k.1);
        w.str(&f.name);
        w.opt(f.anon, |w, (b, s)| {
            w.u64(b);
            w.u64(s);
        });
        w.seq(f.views.iter(), |w, v| {
            w.u64(v.0);
            w.u64(v.1);
            w.u64(v.2);
        });
        w.seq(f.eof.iter(), |w, g| {
            w.u64(g.lo);
            w.u64(g.hi);
            w.i32(g.prot);
        });
    });
}

pub(super) fn fork_restore(r: &mut super::fork_state::Reader) {
    let v = r.seq(|r| {
        (
            (r.u64(), r.u64()),
            Memfd {
                inode: None,
                name: r.str(),
                anon: r.opt(|r| (r.u64(), r.u64())),
                views: r.seq(|r| (r.u64(), r.u64(), r.u64())),
                eof: r.seq(|r| eof::Guard {
                    lo: r.u64(),
                    hi: r.u64(),
                    prot: r.i32(),
                }),
                // fdtab restores next; each inherited descriptor clears this.
                orphaned: true,
            },
        )
    });
    with(|m| {
        m.extend(v);
        eof::publish(m);
    });
}

/// The child has its parent's shared views, so it puts its own
pub(super) fn after_fork_child() -> Result<(), errno::Errno> {
    eof::child();
    with(|m| {
        for f in m.values_mut() {
            if let Some(h) = &f.inode {
                if f.anon.is_some() {
                    native::viewer(h, f.anon)?;
                }
                continue;
            }
        }
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn create(name: &str, flags: u64) -> i32 {
        let name = CString::new(name).unwrap();
        memfd_create([name.as_ptr() as u64, flags, 0, 0, 0, 0]) as i32
    }

    fn close(fd: i32) {
        fdtab::on_close(fd);
        // SAFETY: our test fd.
        unsafe { libc::close(fd) };
    }

    fn unmap(start: u64, len: u64) {
        let ctx = unsafe { std::mem::zeroed() };
        assert_eq!(super::super::mem::munmap(&ctx, [start, len, 0, 0, 0, 0]), 0);
    }

    #[test]
    fn fixed_data_alias_survives_original_unmap() {
        if fdtab::isolated_kernel_test(
            "sys::memfd::tests::fixed_data_alias_survives_original_unmap",
        ) {
            return;
        }
        let _view = crate::vfs::test_view();
        let fd = create("fixed", MFD_CLOEXEC | MFD_ALLOW_SEALING);
        assert_eq!(truncate(fd, (2 * PAGE) as i64, key(fd).unwrap()), 0);
        assert_eq!(add_seals(fd, F_SEAL_SHRINK | F_SEAL_GROW), 0);
        let first = super::super::mem::mmap([0, 2 * PAGE, 3, 1, fd as u64, 0]);
        assert!(first > 0);
        let Some(second) = map_shared(fd, super::super::arena::LO, PAGE, 3, false, PAGE) else {
            panic!("expected Mach alias")
        };
        assert!(second > 0);
        unsafe {
            (second as *mut u8).write(42);
        }
        assert_eq!(unsafe { ((first as u64 + PAGE) as *const u8).read() }, 42);
        unmap(first as u64, 2 * PAGE);
        assert_eq!(add_seals(fd, F_SEAL_WRITE), -(libc::EBUSY as i64));
        let mut b = 0u8;
        assert_eq!(
            rw(fd, (&raw mut b) as u64, 1, Some(PAGE as i64), false).unwrap(),
            1
        );
        assert_eq!(b, 42);
        unmap(second as u64, PAGE);
        assert_eq!(add_seals(fd, F_SEAL_WRITE), 0);
        close(fd);
    }

    #[test]
    fn fork_inherits_a_mapping_after_last_close() {
        if fdtab::isolated_kernel_test(
            "sys::memfd::tests::fork_inherits_a_mapping_after_last_close",
        ) {
            return;
        }
        let _view = crate::vfs::test_view();
        let fd = create("mapping-only", MFD_CLOEXEC);
        assert_eq!(truncate(fd, PAGE as i64, key(fd).unwrap()), 0);
        let k = key(fd).unwrap();
        let at = super::super::mem::mmap([0, PAGE, 3, 1, fd as u64, 0]);
        assert!(at > 0);
        assert!(vmmap::info_at(at as u64).unwrap().shared);
        // SAFETY: the writable mapping outlives its last descriptor.
        unsafe { (at as *mut u8).write(42) };
        close(fd);
        after_fork_child().unwrap();
        assert_eq!(
            super::super::mem::mprotect([at as u64, PAGE, 5, 0, 0, 0]),
            0
        );
        after_fork_child().unwrap();
        assert_eq!(unsafe { (at as *const u8).read() }, 42);
        unmap(at as u64, PAGE);
        assert!(!with(|m| m.contains_key(&k)));
    }

    /// mmap(2): MAP_FIXED replaces only its pages; failed requests replace none.
    #[test]
    fn partial_replacement_keeps_offsets_and_can_convert_without_an_fd() {
        let _view = crate::vfs::test_view();
        let fd = create("pieces", 0);
        assert_eq!(truncate(fd, (6 * PAGE) as i64, key(fd).unwrap()), 0);
        let k = key(fd).unwrap();
        let at = super::super::mem::mmap([0, 4 * PAGE, 3, 1, fd as u64, PAGE]);
        assert!(at > 0);
        let at = at as u64;
        unsafe {
            (at as *mut u8).write(41);
            ((at + 3 * PAGE) as *mut u8).write(97);
        }
        close(fd);
        assert_eq!(
            super::super::mem::mmap([at, PAGE, 3, 0x100022, u64::MAX, 0]),
            -(errno::EEXIST as i64)
        );
        assert_eq!(
            super::super::mem::mmap([at + 1, PAGE, 3, 0x32, u64::MAX, 0]),
            -(EINVAL as i64)
        );
        assert_eq!(with(|m| m[&k].views.clone()), [(at, 4 * PAGE, PAGE)]);
        assert_eq!(
            super::super::mem::mmap([at + PAGE, 2 * PAGE, 3, 0x32, u64::MAX, 0]),
            (at + PAGE) as i64
        );
        assert_eq!(
            with(|m| m[&k].views.clone()),
            [(at, PAGE, PAGE), (at + 3 * PAGE, PAGE, 4 * PAGE)]
        );
        assert_eq!(super::super::mem::mprotect([at, PAGE, 5, 0, 0, 0]), 0);
        assert!(with(|m| m[&k].anon.is_some()));
        assert_eq!(unsafe { (at as *const u8).read() }, 41);
        assert_eq!(unsafe { ((at + 3 * PAGE) as *const u8).read() }, 97);
        unmap(at, PAGE);
        assert!(with(|m| m.contains_key(&k)));
        unmap(at + PAGE, 3 * PAGE);
        assert!(!with(|m| m.contains_key(&k)));
    }

    /// mremap(2): moving/shrinking and old_size=0 retain shared references,
    /// while MREMAP_FIXED drops the destination's previous reference.
    #[test]
    fn remap_transfers_file_and_converted_view_lifetimes() {
        let _view = crate::vfs::test_view();
        for prot in [3, 5] {
            let fd = create("remap-source", 0);
            assert_eq!(truncate(fd, (3 * PAGE) as i64, key(fd).unwrap()), 0);
            assert_eq!(
                rw(fd, c"Q".as_ptr() as u64, 1, Some(PAGE as i64), true).unwrap(),
                1
            );
            let k = key(fd).unwrap();
            let at = super::super::mem::mmap([0, 2 * PAGE, prot, 1, fd as u64, PAGE]);
            assert!(at > 0);
            close(fd);
            let victim = create("remap-destination", 0);
            assert_eq!(truncate(victim, PAGE as i64, key(victim).unwrap()), 0);
            let vk = key(victim).unwrap();
            let dst = super::super::mem::mmap([0, PAGE, 5, 1, victim as u64, 0]);
            assert!(dst > 0);
            close(victim);
            assert_eq!(
                super::super::mem::mremap([at as u64, 2 * PAGE, PAGE, 3, dst as u64, 0]),
                dst
            );
            assert!(!with(|m| m.contains_key(&vk)));
            assert_eq!(with(|m| m[&k].views.clone()), [(dst as u64, PAGE, PAGE)]);
            let alias = super::super::mem::mremap([dst as u64, 0, PAGE, 1, 0, 0]);
            assert!(alias > 0);
            assert_eq!(unsafe { (alias as *const u8).read() }, b'Q');
            unmap(dst as u64, PAGE);
            assert!(with(|m| m.contains_key(&k)));
            unmap(alias as u64, PAGE);
            assert!(!with(|m| m.contains_key(&k)));
        }
    }

    #[test]
    fn fork_snapshot_keeps_converted_ranges_and_partial_offsets() {
        let _view = crate::vfs::test_view();
        let fd = create("inherited-jit", 0);
        assert_eq!(truncate(fd, (4 * PAGE) as i64, key(fd).unwrap()), 0);
        let k = key(fd).unwrap();
        let at = super::super::mem::mmap([0, 3 * PAGE, 5, 1, fd as u64, PAGE]);
        assert!(at > 0);
        unmap(at as u64 + PAGE, PAGE);
        let expected = with(|m| m[&k].views.clone());
        assert_eq!(expected.len(), 2);
        let mut writer = super::super::fork_state::Writer::default();
        fork_save(&mut writer);
        let bytes = writer.into_bytes();
        let mut reader = super::super::fork_state::Reader::new(&bytes);
        fork_restore(&mut reader);
        assert!(reader.ok());
        assert_eq!(with(|m| m[&k].views.clone()), expected);
        // fdtab restore adopts each inherited descriptor after memfd restore.
        fdtab::adopt_untyped(fd);
        close(fd);
        unmap(at as u64, PAGE);
        assert!(with(|m| m.contains_key(&k)));
        unmap(at as u64 + 2 * PAGE, PAGE);
        assert!(!with(|m| m.contains_key(&k)));
    }

    #[test]
    fn concurrent_close_and_last_partial_unmaps_retire_once() {
        let _view = crate::vfs::test_view();
        for _ in 0..32 {
            let fd = create("parallel-jit", 0);
            assert_eq!(truncate(fd, (2 * PAGE) as i64, key(fd).unwrap()), 0);
            let k = key(fd).unwrap();
            let at = super::super::mem::mmap([0, 2 * PAGE, 5, 1, fd as u64, 0]);
            assert!(at > 0);
            let barrier = std::sync::Barrier::new(3);
            std::thread::scope(|scope| {
                scope.spawn(|| {
                    barrier.wait();
                    close(fd);
                });
                scope.spawn(|| {
                    barrier.wait();
                    unmap(at as u64, PAGE);
                });
                barrier.wait();
                unmap(at as u64 + PAGE, PAGE);
            });
            assert!(!with(|m| m.contains_key(&k)));
        }
    }

    /// Linux memfd_create(2): pages go with the last reference, regardless
    /// of whether descriptors or mappings are dropped first (#552).
    #[test]
    fn executable_backing_goes_with_the_last_view() {
        let _view = crate::vfs::test_view();
        let size = 64 << 20;
        for round in 0..3 {
            let fd = create("short-jit", 0);
            assert!(fd >= 0);
            assert_eq!(truncate(fd, size as i64, key(fd).unwrap()), 0);
            let k = key(fd).unwrap();
            let views: Vec<_> = [3, 5, 3]
                .into_iter()
                .map(|prot| {
                    let addr = super::super::mem::mmap([0, size, prot, 1, fd as u64, 0]);
                    assert!(addr > 0, "round {round}: {addr}");
                    addr as u64
                })
                .collect();
            let (base, _) = with(|m| m[&k].anon.unwrap());
            unsafe { (views[0] as *mut u8).write(42) };
            close(fd);
            for &addr in &views[..2] {
                unmap(addr, size);
                assert!(with(|m| m.contains_key(&k)));
            }
            assert_eq!(unsafe { (views[2] as *const u8).read() }, 42);
            unmap(views[2], size / 2);
            assert!(with(|m| m.contains_key(&k)));
            unmap(views[2] + size / 2, size / 2);
            assert!(!with(|m| m.contains_key(&k)));
            assert!(anon_name(base).is_none());
            assert!(!vmmap::region_at(base).is_some_and(|r| r.start <= base && base < r.end));
        }
    }

    #[test]
    fn returned_descriptor_and_syscall_pin_keep_converted_contents() {
        if fdtab::isolated_kernel_test(
            "sys::memfd::tests::returned_descriptor_and_syscall_pin_keep_converted_contents",
        ) {
            return;
        }
        let _view = crate::vfs::test_view();
        let fd = create("returned-jit", 0);
        assert!(fd >= 0);
        assert_eq!(truncate(fd, PAGE as i64, key(fd).unwrap()), 0);
        let k = key(fd).unwrap();
        let view = super::super::mem::mmap([0, PAGE, 3, 1, fd as u64, 0]);
        assert!(view > 0);
        let executable = super::super::mem::mmap([0, PAGE, 5, 1, fd as u64, 0]);
        assert!(executable > 0);
        unmap(executable as u64, PAGE);
        let foreign = unsafe { libc::dup(fd) };
        assert!(foreign >= 0);
        close(fd);
        assert!(!needs_host_exec());
        unsafe { (view as *mut u8).write(91) };
        fdtab::adopt_untyped(foreign);
        assert!(needs_host_exec());
        assert!(!with(|m| m[&k].orphaned));
        // A received descriptor is adopted and published by its owner. A raw
        // host dup must not depend on visibility left by another test's fd.
        assert!(unsafe { libc::fcntl(foreign, libc::F_GETFD) } >= 0);
        assert_eq!(fdtab::require_guest_visible(foreign), Err(errno::EBADF));
        fdtab::publish_guest(foreign).unwrap();
        let pin = fdtab::pin_guest(foreign).unwrap();
        close(foreign);
        assert!(needs_host_exec());
        unmap(view as u64, PAGE);
        assert!(with(|m| m.contains_key(&k)));
        let mut byte = 0u8;
        assert_eq!(
            rw(
                pin.descriptor().as_raw_fd(),
                (&raw mut byte) as u64,
                1,
                Some(0),
                false
            ),
            Some(1)
        );
        assert_eq!(byte, 91);
        drop(pin);
        assert!(!needs_host_exec());
        assert!(!with(|m| m.contains_key(&k)));
    }

    #[test]
    fn closed_file_view_can_still_become_executable_and_be_replaced() {
        let _view = crate::vfs::test_view();
        let fd = create("closed-jit", 0);
        assert!(fd >= 0);
        assert_eq!(truncate(fd, PAGE as i64, key(fd).unwrap()), 0);
        let k = key(fd).unwrap();
        let view = super::super::mem::mmap([0, PAGE, 3, 1, fd as u64, 0]);
        assert!(view > 0);
        close(fd);
        assert!(with(|m| m.contains_key(&k)));
        assert_eq!(
            super::super::mem::mprotect([view as u64, PAGE, 5, 0, 0, 0]),
            0
        );
        let replaced = super::super::mem::mmap([view as u64, PAGE, 3, 0x32, u64::MAX, 0]);
        assert_eq!(replaced, view);
        assert!(!with(|m| m.contains_key(&k)));
        unmap(view as u64, PAGE);
    }

    #[test]
    fn deferred_last_view_is_reclaimed_at_thread_exit() {
        let _view = crate::vfs::test_view();
        let fd = create("deferred-jit", 0);
        assert!(fd >= 0);
        assert_eq!(truncate(fd, PAGE as i64, key(fd).unwrap()), 0);
        let k = key(fd).unwrap();
        let view = super::super::mem::mmap([0, PAGE, 5, 1, fd as u64, 0]);
        assert!(view > 0);
        close(fd);
        let mut ctx: crate::context::GuestContext = unsafe { std::mem::zeroed() };
        ctx.sp = view as u64 + PAGE / 2;
        assert_eq!(
            super::super::mem::munmap(&ctx, [view as u64, PAGE, 0, 0, 0, 0]),
            0
        );
        assert!(with(|m| m.contains_key(&k)));
        assert_eq!(super::super::mem::run_deferred_unmaps(), 1);
        assert!(!with(|m| m.contains_key(&k)));
    }

    #[test]
    fn seal_rules() {
        // memfd_create reaches the guest's view.
        let _view = crate::vfs::test_view();
        let fd = create("t", MFD_ALLOW_SEALING);
        assert!(fd >= 0);
        let st = stat_fd(fd).unwrap();
        assert_eq!(fdtab::anon_name(fd).unwrap(), "/memfd:t (deleted)");
        assert_eq!(st.st_mode & 0o777, 0o777);
        // SAFETY: our test fd.
        truncate(fd, 4096, key(fd).unwrap());
        assert_eq!(add_seals(fd, 0x40), -(EINVAL as i64));
        assert_eq!(add_seals(fd, F_SEAL_SHRINK), 0);
        assert!(resize_sealed(fd, 0));
        assert!(!resize_sealed(fd, 8192));
        assert_eq!(add_seals(fd, F_SEAL_SEAL | F_SEAL_WRITE), 0);
        assert!(write_sealed(fd));
        assert_eq!(add_seals(fd, F_SEAL_GROW), -(EPERM as i64));
        assert_eq!(
            get_seals(fd) as u32,
            F_SEAL_SHRINK | F_SEAL_SEAL | F_SEAL_WRITE
        );
        close(fd);
        let plain = create("plain", 0);
        assert_eq!(get_seals(plain) as u32, F_SEAL_SEAL);
        close(plain);
    }

    #[test]
    fn executable_view_keeps_what_was_written_through_a_mapping() {
        // memfd_create reaches the guest's view.
        let _view = crate::vfs::test_view();
        let fd = create("jit", 0);
        let size = 8 << 20;
        // SAFETY: our test fd, sparse.
        truncate(fd, size, key(fd).unwrap());
        // The guest's writable view (PROT_READ | PROT_WRITE, MAP_SHARED).
        let rw = super::super::mem::mmap([0, size as u64, 3, 1, fd as u64, 0]);
        assert!(rw > 0);
        let rw = rw as *mut u8;
        // SAFETY: data written through the mapping at the start and past
        // a hole.
        unsafe {
            std::ptr::copy_nonoverlapping(b"head".as_ptr(), rw, 4);
            std::ptr::copy_nonoverlapping(b"tail".as_ptr(), rw.add((4 << 20) + 7), 4);
        }
        let Some(view) = map_shared(
            fd,
            0,
            size as u64,
            libc::PROT_READ | libc::PROT_EXEC,
            false,
            0,
        ) else {
            panic!("not converted");
        };
        assert!(view > 0);
        // SAFETY: the view is readable and `size` long; the writable view
        // now maps the same memory.
        unsafe {
            let v = std::slice::from_raw_parts(view as *const u8, size as usize);
            assert_eq!(&v[..4], b"head");
            assert_eq!(&v[(4 << 20) + 7..(4 << 20) + 11], b"tail");
            assert!(v[4..(4 << 20) + 7].iter().all(|&b| b == 0));
            std::ptr::copy_nonoverlapping(b"code".as_ptr(), rw.add(64), 4);
            assert_eq!(&v[64..68], b"code");
        }
        unmap(view as u64, size as u64);
        unmap(rw as u64, size as u64);
        let k = key(fd).unwrap();
        close(fd);
        assert!(!with(|m| m.contains_key(&k)));
    }

    /// F_SEAL_EXEC on an executable memfd brings the write seals; a
    /// MFD_NOEXEC_SEAL memfd is not executable and sealable.
    #[test]
    fn exec_seal() {
        // memfd_create reaches the guest's view.
        let _view = crate::vfs::test_view();
        let fd = create("x", MFD_ALLOW_SEALING);
        assert_eq!(add_seals(fd, F_SEAL_EXEC), 0);
        assert_eq!(
            get_seals(fd) as u32,
            F_SEAL_EXEC | F_SEAL_SHRINK | F_SEAL_GROW | F_SEAL_WRITE | F_SEAL_FUTURE_WRITE
        );
        close(fd);
        let fd = create("n", MFD_NOEXEC_SEAL);
        assert_eq!(stat_fd(fd).unwrap().st_mode & 0o777, 0o666);
        assert_eq!(get_seals(fd) as u32, F_SEAL_EXEC);
        assert_eq!(add_seals(fd, F_SEAL_GROW), 0);
        close(fd);
    }

    /// A reopen is a new description of the same memfd; an fd the table
    /// never saw (as one received from another process) is still one.
    #[test]
    fn reopen_and_foreign_fds() {
        // memfd_create reaches the guest's view.
        let _view = crate::vfs::test_view();
        let fd = create("chromium-ashmem", MFD_ALLOW_SEALING);
        // SAFETY: our test fd.
        assert_eq!(rw(fd, b"shared".as_ptr() as u64, 6, None, true), Some(6));
        let ro = reopen(fd, libc::O_RDONLY).unwrap() as i32;
        let mut b = [0u8; 6];
        assert_eq!(rw(ro, b.as_mut_ptr() as u64, 6, None, false), Some(6));
        assert_eq!(&b, b"shared");
        assert_eq!(
            rw(ro, b.as_ptr() as u64, 1, None, true),
            Some(-(errno::EBADF as i64))
        );
        assert_eq!(add_seals(ro, F_SEAL_GROW), -(EPERM as i64));
        assert_eq!(add_seals(fd, F_SEAL_SHRINK | F_SEAL_FUTURE_WRITE), 0);
        assert_eq!(get_seals(ro) as u32, F_SEAL_SHRINK | F_SEAL_FUTURE_WRITE);
        assert_eq!(
            reopen(fd, libc::O_RDWR | libc::O_TRUNC),
            Some(-(EPERM as i64))
        );
        // SAFETY: a host dup the fd table does not know.
        let foreign = unsafe { libc::dup(fd) };
        fdtab::adopt_untyped(foreign);
        assert!(write_sealed(foreign));
        assert_eq!(
            fdtab::anon_name(foreign).unwrap(),
            "/memfd:chromium-ashmem (deleted)"
        );
        for f in [fd, ro, foreign] {
            close(f);
        }
        // SAFETY: plain test file.
        let other = unsafe { libc::open(c"/dev/null".as_ptr(), libc::O_RDWR) };
        assert_eq!(get_seals(other), -(EINVAL as i64));
        assert!(reopen(other, libc::O_RDONLY).is_none());
        // SAFETY: our fd.
        unsafe { libc::close(other) };
    }

    /// `check_sysctl_memfd_noexec` at each `vm.memfd_noexec` scope.
    #[test]
    fn noexec_scopes() {
        let none = MFD_CLOEXEC;
        assert_eq!(noexec_flags(none, 0), Ok(none | MFD_EXEC));
        assert_eq!(
            noexec_flags(none | MFD_NOEXEC_SEAL, 0),
            Ok(none | MFD_NOEXEC_SEAL)
        );
        assert_eq!(noexec_flags(none, 1), Ok(none | MFD_NOEXEC_SEAL));
        assert_eq!(noexec_flags(none | MFD_EXEC, 1), Ok(none | MFD_EXEC));
        assert_eq!(noexec_flags(none, 2), Ok(none | MFD_NOEXEC_SEAL));
        assert_eq!(noexec_flags(none | MFD_EXEC, 2), Err(crate::errno::EACCES));
        assert_eq!(noexec_flags(MFD_NOEXEC_SEAL, 2), Ok(MFD_NOEXEC_SEAL));
    }
}
