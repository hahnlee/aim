//! memfd_create and file seals.
//!
//! With a Binder host, a transferable endpoint identifies the open
//! description. Its offset and the inode state are separate shared pages.
//! Payload bytes live in daemon-owned Mach entries from the first access,
//! including ordinary writable mappings. See [`native`].
//!
//! Standalone processes and inherited legacy files use a temporary file.
//! In that case the state lives with the file, as ashmem's does, so every
//! process and fd that reaches it (dup, fork, exec, `SCM_RIGHTS`, binder,
//! a reopen) sees the same object:
//! - marker flags ([`MARK`]) that fstat reports at no cost, so a memfd is
//!   recognized wherever it arrives ([`adopt`]);
//! - its name in the `dev.aim.memfd` attribute;
//! - one attribute per seal (`dev.aim.memfd.seal.<bit>`), so processes
//!   adding seals at once never lose one.
//!
//! Opening `/proc/<pid>/fd/N` of a memfd opens its file again: a new open
//! file description, with its own access mode and offset, as on Linux.
//! Darwin cannot open an unlinked file, so the file keeps its name in
//! [`dir`] while an fd refers to it. Each open file description holds a
//! shared `flock` on the file; one no description holds is unreferenced,
//! and a sweep that can take the exclusive lock removes its name. Its
//! mappings, if any, stay valid. A guest `flock` on a memfd works on the
//! same lock, so `LOCK_UN` makes a memfd sweepable early (it then cannot be
//! reopened) and `LOCK_EX` conflicts with a reopened description (#258).
//!
//! Darwin refuses executable views of file-backed shared memory (ADR 0012,
//! "Platform probes"). ART's JIT maps one memfd twice, RW and RX. When a
//! memfd is first mapped (or mprotect'ed) executable in a process, its
//! contents move to named Mach VM objects. For writable executable
//! descriptions the Binder host retains the entries for later FD receivers
//! and serves the same offsets to processes extending them after fork.
//! Standalone runs keep local objects shared with fork children.
//! Existing views are remapped and later mappings alias the pages with
//! `mach_vm_remap`, which gives the dual views. From then on that process's
//! reads and writes through the fd use the same memory.
//!
//! Seals: SHRINK/GROW refuse ftruncate, fallocate and an `O_TRUNC` reopen;
//! WRITE/FUTURE_WRITE refuse write, hole punching and writable shared
//! mappings, and a read-only shared view mapped while they are set can
//! never become writable (Linux clears its `VM_MAYWRITE`: here its maximum
//! protection loses write, so mprotect fails with EACCES). Adding WRITE
//! while any process has a shared view that may be written (its maximum
//! protection has write, as `VM_SHARED | VM_MAYWRITE` counts in
//! `i_mmap_writable`) fails with EBUSY: a process mapping the file shared
//! through a description open for writing puts its pid on the file
//! ([`VIEW_ATTR`], a fork child its own), and the sealer looks at those
//! processes' regions (`PROC_PIDREGIONPATHINFO`), with [`StateLock`]
//! serializing the check with mmap. Executable copies advertise their backing
//! address so the scan also recognizes their anonymous aliases by VM object,
//! excluding the layer's backing allocation. EXEC refuses a chmod of the exec bits
//! (`shmem_setattr`).
//! `vm.memfd_noexec` (the `/proc/sys` value init writes) picks MFD_EXEC or
//! MFD_NOEXEC_SEAL for a memfd asked for with neither, and from scope 2
//! refuses one without MFD_NOEXEC_SEAL.

use aim_binder_host::memfd::holds_data;
use std::collections::HashMap;
use std::ffi::{CStr, CString};
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Mutex, OnceLock};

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

/// `st_flags` of a memfd file (both set). Ashmem's mark has UF_OPAQUE
/// instead of UF_HIDDEN; guest files have neither.
const MARK: u32 = libc::UF_NODUMP | libc::UF_HIDDEN;
const NAME_ATTR: &CStr = c"dev.aim.memfd";
const SEAL_ATTR: &str = "dev.aim.memfd.seal.";
/// One per process (`<prefix><host pid>`) that has had a shared view of
/// the file that may be written, so adding F_SEAL_WRITE in another process
/// looks at its views.
const VIEW_ATTR: &str = "dev.aim.memfd.view.";
/// A process sweeps at every this many memfd_create calls. Not at its
/// first: a sweep opens every file in the directory (milliseconds of host
/// kernel time with a few dozen memfds alive), and every app would pay it
/// on start (#446). The processes that make many memfds sweep for all.
const SWEEP_EVERY: u32 = 64;
/// Periodic sweeps leave recent files alone; lifecycle sweeps additionally
/// require our mark, which the creator installs only after taking its lock.
const SWEEP_MIN_AGE: i64 = 5;

/// (device, inode) of the backing file.
pub type Key = (u64, u64);

/// What this process knows of a memfd besides the file's state.
pub(super) mod native;
pub(super) fn kind_key(kind: &Kind) -> Option<Key> {
    match kind {
        Kind::Memfd(k) => Some(*k),
        Kind::Memory(o) => Some(o.key()),
        _ => None,
    }
}
struct Memfd {
    inode: Option<std::sync::Arc<native::Mapping<aim_binder_host::memfd::open::Header>>>,
    name: String,
    /// Anonymous memory holding the contents once mapped executable:
    /// (base, size).
    anon: Option<(u64, u64)>,
    /// Live shared views (start, length, file offset), before and after
    /// conversion. VM mutations update these under the mapping-change lock.
    views: Vec<(u64, u64, u64)>,
    /// The file's path once this process put its [`VIEW_ATTR`] on it (a
    /// fork child puts its own there by it).
    viewer: Option<PathBuf>,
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
            viewer: None,
            eof: Vec::new(),
            orphaned: false,
        }
    }
}

static MEMFDS: Mutex<Option<HashMap<Key, Memfd>>> = Mutex::new(None);
// Conversion temporarily replaces the file views before publishing anon.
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
pub(super) fn install<T>(
    fd: i32,
    k: Key,
    native: Option<std::sync::Arc<native::Open>>,
    publish: impl FnOnce() -> T,
) -> T {
    with(|m| {
        let f = m.entry(k).or_insert_with(|| {
            Memfd::new(native.as_ref().map_or_else(|| read_name(fd), |o| o.name()))
        });
        if let Some(o) = native {
            f.inode = Some(o.inode.clone());
        }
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
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: fstat into a local buffer.
    (unsafe { libc::fstat(fd, &mut st) } == 0).then_some(st)
}

fn key_of(st: &libc::stat) -> Key {
    (st.st_dev as u32 as u64, st.st_ino)
}

fn marked(st: &libc::stat) -> bool {
    st.st_mode & libc::S_IFMT == libc::S_IFREG && st.st_flags & (MARK | libc::UF_OPAQUE) == MARK
}

/// fstat of `fd` when it is a memfd.
fn memfd_stat(fd: i32) -> Option<libc::stat> {
    stat_fd(fd).filter(marked)
}

/// Whether the file of stat `st` is a memfd whose contents this process
/// moved to anonymous memory (mapped executable).
pub fn converted(st: &libc::stat) -> bool {
    marked(st) && with(|m| m.get(&key_of(st)).is_some_and(|f| f.anon.is_some()))
}

/// Where memfd files are named while referenced.
fn dir() -> &'static PathBuf {
    static DIR: OnceLock<PathBuf> = OnceLock::new();
    DIR.get_or_init(|| {
        let d = std::env::temp_dir().join("aim-memfd");
        let _ = std::fs::create_dir_all(&d);
        d
    })
}

/// The memfd's name from its file.
fn read_name(fd: i32) -> String {
    let mut buf = [0u8; 256];
    // SAFETY: reading our attribute into a local buffer.
    let n = unsafe {
        libc::fgetxattr(
            fd,
            NAME_ATTR.as_ptr(),
            buf.as_mut_ptr().cast(),
            buf.len(),
            0,
            0,
        )
    };
    String::from_utf8_lossy(&buf[..n.max(0) as usize]).into_owned()
}

/// Remember a memfd this process holds, with its name.
fn know(k: Key, fd: i32) {
    if with(|m| m.contains_key(&k)) {
        return;
    }
    let name = read_name(fd);
    with(|m| {
        m.entry(k).or_insert(Memfd::new(name));
    });
}

/// The memfd key of `fd`, if it is one.
pub fn key(fd: i32) -> Option<Key> {
    match fdtab::get(fd) {
        Some(Kind::Memory(o)) => Some(o.key()),
        Some(Kind::Memfd(k)) => Some(k),
        _ => memfd_stat(fd).map(|st| key_of(&st)),
    }
}

/// Recognize a memfd that arrived from elsewhere (exec, `SCM_RIGHTS`,
/// binder), so its seals apply to it.
pub fn adopt(fd: i32) {
    if let Some(st) = memfd_stat(fd) {
        let k = key_of(&st);
        know(k, fd);
        fdtab::insert(fd, Kind::Memfd(k));
    }
}

/// Take this description's reference on the file.
fn hold(fd: i32) {
    // SAFETY: plain flock on our fd; a guest's exclusive lock only
    // leaves the file sweepable.
    unsafe { libc::flock(fd, libc::LOCK_SH | libc::LOCK_NB) };
}

fn set_seals(fd: i32, seals: u32) -> i64 {
    if let Some(o) = native::get(fd) {
        o.inode.seals.fetch_or(seals, Ordering::SeqCst);
        return 0;
    }
    for bit in (0..6).map(|i| 1u32 << i).filter(|b| seals & b != 0) {
        let Ok(n) = CString::new(format!("{SEAL_ATTR}{bit:x}")) else {
            continue;
        };
        // SAFETY: writing our attribute from a static value.
        if unsafe { libc::fsetxattr(fd, n.as_ptr(), c"1".as_ptr().cast(), 1, 0, 0) } < 0 {
            return -(errno::last() as i64);
        }
    }
    0
}

fn read_seals(fd: i32) -> u32 {
    if let Some(o) = native::get(fd) {
        return o.inode.seals.load(Ordering::SeqCst);
    }
    attr_names(fd)
        .iter()
        .filter_map(|a| a.strip_prefix(SEAL_ATTR))
        .filter_map(|b| u32::from_str_radix(b, 16).ok())
        .fold(0, |s, b| s | b)
}

/// The names of the file's attributes.
fn attr_names(fd: i32) -> Vec<String> {
    let mut buf = vec![0u8; 1024];
    loop {
        // SAFETY: listing attributes into our buffer of its length.
        let n = unsafe { libc::flistxattr(fd, buf.as_mut_ptr().cast(), buf.len(), 0) };
        if n < 0 && errno::last() == 34 {
            // ERANGE: attributes added since; size it again.
            // SAFETY: sizing call.
            let size = unsafe { libc::flistxattr(fd, std::ptr::null_mut(), 0, 0) };
            buf.resize(size.max(buf.len() as isize * 2) as usize, 0);
            continue;
        }
        return buf[..n.max(0) as usize]
            .split(|&c| c == 0)
            .filter_map(|a| std::str::from_utf8(a).ok())
            .filter(|a| !a.is_empty())
            .map(str::to_string)
            .collect();
    }
}

/// Whether host process `pid` exists (one of another user is).
fn alive(pid: i32) -> bool {
    // SAFETY: signal 0 only checks.
    unsafe { libc::kill(pid, 0) == 0 || *libc::__error() == libc::EPERM }
}

/// The text an attribute of the file holds, if it has it.
fn attr_text(fd: i32, name: &CStr) -> Option<String> {
    let mut buf = [0u8; 64];
    // SAFETY: reading our attribute into a local buffer.
    let n = unsafe { libc::fgetxattr(fd, name.as_ptr(), buf.as_mut_ptr().cast(), buf.len(), 0, 0) };
    String::from_utf8(buf[..usize::try_from(n).ok()?].to_vec()).ok()
}

/// Set attribute `name` of the file at `path` (or of `fd`) to `value`.
fn set_attr(fd: Option<i32>, path: Option<&std::path::Path>, name: &str, value: &str) -> bool {
    let Ok(name) = CString::new(name) else {
        return false;
    };
    // SAFETY: setting an attribute of our file from local buffers.
    unsafe {
        match (fd, path) {
            (Some(fd), _) => {
                libc::fsetxattr(fd, name.as_ptr(), value.as_ptr().cast(), value.len(), 0, 0) == 0
            }
            (None, Some(path)) => {
                let Ok(path) = CString::new(path.as_os_str().as_encoded_bytes()) else {
                    return false;
                };
                libc::setxattr(
                    path.as_ptr(),
                    name.as_ptr(),
                    value.as_ptr().cast(),
                    value.len(),
                    0,
                    0,
                ) == 0
            }
            (None, None) => false,
        }
    }
}

/// Before a shared view of memfd `fd` that may be written: this process
/// puts its [`VIEW_ATTR`] on the file once, while holding [`StateLock`].
fn note_viewer(k: Key, fd: i32) {
    if native::get(fd).is_some() {
        return;
    }
    if !with(|m| m.get(&k).is_some_and(|f| f.viewer.is_some())) {
        let mut path = [0u8; libc::PATH_MAX as usize];
        // SAFETY: F_GETPATH into a buffer of PATH_MAX bytes.
        let path =
            (unsafe { libc::fcntl(fd, libc::F_GETPATH, path.as_mut_ptr()) } == 0).then(|| {
                let end = path.iter().position(|&b| b == 0).unwrap_or(path.len());
                PathBuf::from(std::ffi::OsStr::from_bytes(&path[..end]))
            });
        let me = std::process::id();
        if set_attr(Some(fd), None, &format!("{VIEW_ATTR}{me}"), "") {
            with(|m| {
                if let Some(f) = m.get_mut(&k) {
                    f.viewer = path.or_else(|| Some(PathBuf::new()));
                }
            });
        }
    }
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
    if memfd_stat(fd).is_some() {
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

/// Whether another process that put its [`VIEW_ATTR`] on the file of `fd`
/// has a view of `k` that may be written; the attributes of processes
/// that are gone are removed.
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
    for name in attr_names(fd) {
        let Some(pid) = name
            .strip_prefix(VIEW_ATTR)
            .and_then(|p| p.parse::<i32>().ok())
        else {
            continue;
        };
        if pid == me {
            continue;
        }
        if !alive(pid) {
            if let Ok(name) = CString::new(name) {
                // SAFETY: removing our attribute of our file.
                unsafe { libc::fremovexattr(fd, name.as_ptr(), 0) };
            }
            continue;
        }
        let anon = CString::new(name)
            .ok()
            .and_then(|name| attr_text(fd, &name))
            .and_then(|text| {
                let (base, size) = text.split_once(':')?;
                Some((
                    u64::from_str_radix(base, 16).ok()?,
                    u64::from_str_radix(size, 16).ok()?,
                ))
            });
        if viewed_writable_by(pid, k, anon) {
            return true;
        }
    }
    false
}

/// Remove the names of memfd files in `dir` no open file description
/// refers to, unless younger than `min_age` seconds.
fn sweep(dir: &std::path::Path, min_age: i64) -> u64 {
    let mut removed = 0;
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64);
    for e in entries.flatten() {
        let Ok(p) = CString::new(e.path().into_os_string().into_encoded_bytes()) else {
            continue;
        };
        // SAFETY: probing a file of our directory; the name goes only when
        // the exclusive lock shows nothing holds it.
        unsafe {
            let fd = libc::open(
                p.as_ptr(),
                libc::O_RDONLY
                    | libc::O_NONBLOCK
                    | libc::O_CLOEXEC
                    | libc::O_EXLOCK
                    | libc::O_NOFOLLOW,
            );
            if fd < 0 {
                continue;
            }
            if let Some(st) = stat_fd(fd)
                && marked(&st)
                && now - st.st_birthtime >= min_age
            {
                let mut named: libc::stat = std::mem::zeroed();
                if libc::lstat(p.as_ptr(), &mut named) == 0
                    && key_of(&named) == key_of(&st)
                    && libc::unlink(p.as_ptr()) == 0
                {
                    removed += 1;
                }
            }
            libc::close(fd);
        }
    }
    removed
}

/// Reclaim unreferenced backing names after a boot, including processes
/// that created fewer than the periodic sweep threshold.
pub fn sweep_unused() -> u64 {
    sweep(dir(), 0)
}

/// Whether the `n`th memfd_create of this process (from 0) sweeps.
fn sweep_due(n: u32) -> bool {
    n % SWEEP_EVERY == SWEEP_EVERY - 1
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
    if super::binder::connected() {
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
        return native::open(None, data, flags & MFD_CLOEXEC != 0);
    }
    create_file(name, flags)
}
fn create_file(name: &[u8], flags: u64) -> i64 {
    static CREATED: AtomicU32 = AtomicU32::new(0);
    if sweep_due(CREATED.fetch_add(1, Ordering::Relaxed)) {
        sweep(dir(), SWEEP_MIN_AGE);
    }
    let mut tmpl = dir().join("XXXXXX").into_os_string().into_encoded_bytes();
    tmpl.push(0);
    // SAFETY: mkstemp fills in the template in place.
    let fd = unsafe { libc::mkstemp(tmpl.as_mut_ptr().cast()) };
    if fd < 0 {
        return -(errno::last() as i64);
    }
    hold(fd);
    fdtab::set_flags(fd, false, flags & MFD_CLOEXEC != 0);
    let mut seals = 0;
    if flags & (MFD_ALLOW_SEALING | MFD_NOEXEC_SEAL) == 0 {
        seals |= F_SEAL_SEAL;
    }
    if flags & MFD_NOEXEC_SEAL != 0 {
        seals |= F_SEAL_EXEC;
    }
    let mode = if flags & MFD_NOEXEC_SEAL != 0 {
        0o666
    } else {
        0o777
    };
    // SAFETY: setting up our own file.
    let r = unsafe {
        if libc::fchmod(fd, mode) < 0
            || libc::fchflags(fd, MARK) < 0
            || libc::fsetxattr(
                fd,
                NAME_ATTR.as_ptr(),
                name.as_ptr().cast(),
                name.len(),
                0,
                0,
            ) < 0
        {
            -(errno::last() as i64)
        } else {
            set_seals(fd, seals)
        }
    };
    let st = stat_fd(fd);
    let (Some(st), 0) = (st, r) else {
        // SAFETY: dropping the file we made.
        unsafe {
            libc::unlink(tmpl.as_ptr().cast());
            libc::close(fd);
        }
        return if r < 0 { r } else { -(errno::last() as i64) };
    };
    let k = key_of(&st);
    with(|m| m.insert(k, Memfd::new(String::from_utf8_lossy(name).into_owned())));
    fdtab::insert(fd, Kind::Memfd(k));
    if let Err(error) = fdtab::publish_guest(fd) {
        fdtab::on_close(fd);
        unsafe {
            libc::close(fd);
        }
        return -(error as i64);
    }
    fd as i64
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

// The host truncation updates the length visible through all descriptions.
// Pages in a converted object are independent of the vnode and must also
// lose the discarded bytes, including a partial last page.
fn discard_tail(k: Key, len: u64) {
    if let Some((base, size)) = with(|m| m.get(&k).and_then(|f| f.anon))
        && len < size
    {
        // SAFETY: RECLAIM pins the writable source, including all extents.
        unsafe { std::ptr::write_bytes((base + len) as *mut u8, 0, (size - len) as usize) };
    }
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
    if len < st.st_size && distributed(fd) {
        if let Err(e) = super::binder::truncate_memfd(fd, len as u64) {
            return -(e as i64);
        }
        return eof::resized(k, fd, len as u64).map_or_else(|e| -(e as i64), |()| 0);
    }
    let result = errno::check(unsafe { libc::ftruncate(fd, len) } as i64);
    if result == 0 && len < st.st_size {
        discard_tail(k, len as u64);
    }
    if result == 0
        && len != st.st_size
        && let Err(e) = eof::resized(k, fd, len as u64)
    {
        return -(e as i64);
    }
    result
}

/// Open of `/proc/<pid>/fd/N` naming memfd `fd`: a new open file
/// description of the same file. None when `fd` is not a memfd.
pub fn reopen(fd: i32, host_flags: i32) -> Option<i64> {
    let st = memfd_stat(fd)?;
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
    let truncating = host_flags & libc::O_TRUNC != 0;
    let _seals = if truncating {
        match state_lock() {
            Ok(lock) => Some(lock),
            Err(e) => return Some(e),
        }
    } else {
        None
    };
    let _guard = truncating.then(|| RECLAIM.lock().unwrap());
    if truncating && resize_sealed(fd, 0) {
        return Some(-(EPERM as i64));
    }
    let remote = truncating && distributed(fd);
    let host_flags = if remote {
        host_flags & !libc::O_TRUNC
    } else {
        host_flags
    };
    let mut path = [0u8; libc::PATH_MAX as usize];
    // SAFETY: F_GETPATH into a local buffer, then opening that file.
    let new = unsafe {
        if libc::fcntl(fd, libc::F_GETPATH, path.as_mut_ptr()) < 0 {
            return Some(-(errno::last() as i64));
        }
        libc::open(
            path.as_ptr().cast(),
            host_flags & !(libc::O_CREAT | libc::O_EXCL),
        )
    };
    if new < 0 {
        return Some(-(errno::last() as i64));
    }
    // A sweep may have removed a name no lock protected, and a new memfd
    // may since have taken it.
    if stat_fd(new).map(|s| key_of(&s)) != Some(key_of(&st)) {
        // SAFETY: our fd.
        unsafe { libc::close(new) };
        return Some(-(libc::ENOENT as i64));
    }
    if remote {
        let writer = if host_flags & libc::O_ACCMODE == libc::O_RDWR {
            new
        } else {
            fd
        };
        if let Err(e) = super::binder::truncate_memfd(writer, 0) {
            unsafe { libc::close(new) };
            return Some(-(e as i64));
        }
    } else if truncating {
        discard_tail(key_of(&st), 0);
    }
    if truncating && let Err(e) = eof::resized(key_of(&st), new, 0) {
        unsafe { libc::close(new) };
        return Some(-(e as i64));
    }
    drop(_guard);
    drop(_seals);
    hold(new);
    know(key_of(&st), fd);
    fdtab::insert(new, Kind::Memfd(key_of(&st)));
    if let Err(error) = fdtab::publish_guest(new) {
        fdtab::on_close(new);
        unsafe {
            libc::close(new);
        }
        return Some(-(error as i64));
    }
    Some(new as i64)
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
    let Some(mut st) = memfd_stat(fd) else {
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
    let Some(st) = memfd_stat(fd) else {
        return false;
    };
    let s = read_seals(fd);
    let cur = st.st_size as u64;
    (new < cur && s & F_SEAL_SHRINK != 0) || (new > cur && s & F_SEAL_GROW != 0)
}

/// `/memfd:name (deleted)` for `/proc/self/fd` of a memfd.
pub fn fd_link(fd: i32, st: &libc::stat) -> Option<String> {
    marked(st).then(|| {
        let k = key_of(st);
        know(k, fd);
        with(|m| format!("/memfd:{} (deleted)", m[&k].name))
    })
}

/// `/memfd:name (deleted)` for a mapping of a memfd in `/proc/self/maps`.
pub fn link_name(path: &std::path::Path, dev: u64, ino: u64) -> Option<String> {
    if let Some(n) = with(|m| m.get(&(dev, ino)).map(|f| f.name.clone())) {
        return Some(format!("/memfd:{n} (deleted)"));
    }
    if !path.starts_with(dir()) {
        return None;
    }
    let p = CString::new(path.as_os_str().as_encoded_bytes()).ok()?;
    let mut buf = [0u8; 256];
    // SAFETY: reading our attribute into a local buffer.
    let n = unsafe {
        libc::getxattr(
            p.as_ptr(),
            NAME_ATTR.as_ptr(),
            buf.as_mut_ptr().cast(),
            buf.len(),
            0,
            0,
        )
    };
    (n >= 0).then(|| {
        format!(
            "/memfd:{} (deleted)",
            String::from_utf8_lossy(&buf[..n as usize])
        )
    })
}

/// The memfd whose executable-mode memory contains `addr`.
pub fn anon_name(addr: u64) -> Option<String> {
    with(|m| {
        m.values()
            .find(|f| f.anon.is_some_and(|(b, s)| (b..b + s).contains(&addr)))
            .map(|f| format!("/memfd:{} (deleted)", f.name))
    })
}

fn executable_range(size: u64) -> Result<u64, i64> {
    let base = {
        use super::arena;
        use aim_binder_host::mach;
        let _placing = arena::placing();
        let addr =
            mach::new_executable_memory(size, arena::LO).map_err(|_| -(errno::ENOMEM as i64))?;
        if !arena::contains(addr, size) {
            mach::unmap(addr, size);
            return Err(-(errno::ENOMEM as i64));
        }
        addr
    };
    Ok(base)
}

const EXTENT_ATTR: &CStr = c"dev.aim.memfd.extents";
const EXTENT: u64 = aim_binder_host::wire::MEMFD_EXTENT_SIZE;

fn distributed(fd: i32) -> bool {
    if native::get(fd).is_some() {
        return true;
    }
    unsafe { libc::fgetxattr(fd, EXTENT_ATTR.as_ptr(), std::ptr::null_mut(), 0, 0, 0) == 1 }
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
        if vmmap::info_at(old.0).is_some_and(|r| r.prot & 2 != 0)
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
    let remote = distributed(fd);
    let base = if remote {
        distributed_range(fd, size)?
    } else {
        executable_range(size)?
    };
    let prefix = if remote {
        Ok(())
    } else {
        super::mem::remap_shared(base, old.0, old.1)
    };
    let result = prefix.and_then(|()| {
        with(|m| {
            let f = m.get_mut(&k).ok_or(-(errno::ENOENT as i64))?;
            publish_viewer(f, Some(fd), Some((base, size))).map_err(|e| -(e as i64))?;
            f.anon = Some((base, size));
            Ok(())
        })
    });
    if let Err(e) = result {
        aim_binder_host::mach::unmap(base, size);
        return Err(e);
    }
    aim_binder_host::mach::unmap(old.0, old.1);
    Ok((base, size))
}

/// Move a memfd's contents into shared anonymous memory and remap every
/// existing view of it onto that memory. `fd`, when known, supplies the
/// contents; otherwise the existing views do.
fn convert(k: Key, fd: Option<i32>, min_size: u64) -> Result<(u64, u64), i64> {
    if let Some(a) = with(|m| m.get(&k).and_then(|f| f.anon)) {
        return match fd {
            Some(fd) => grow(k, fd, a, min_size),
            None => Ok(a),
        };
    }
    if let Some(fd) = fd {
        note_viewer(k, fd);
    }
    // The guest's views: those this process made that still map the file.
    // Walking the whole map for them took milliseconds in a process with
    // a few thousand mappings (#501).
    let made = with(|m| m.get(&k).map(|f| f.views.clone()).unwrap_or_default());
    let mut views: Vec<vmmap::Region> = Vec::new();
    for (start, len, off) in made {
        for r in vmmap::regions(start, start + len) {
            if r.shared
                && r.file.as_ref().is_some_and(|(_, st)| (st.dev, st.ino) == k)
                && r.offset == off + (r.start - start)
                && !views.iter().any(|v| v.start == r.start)
            {
                views.push(r);
            }
        }
    }
    let file_size = fd.and_then(stat_fd).map_or(0, |s| s.st_size as u64);
    let extent = views
        .iter()
        .map(|v| v.offset + (v.end - v.start))
        .max()
        .unwrap_or(0);
    let size = if fd.is_some_and(|fd| native::get(fd).is_some()) {
        0
    } else {
        file_size
    }
    .max(extent)
    .max(min_size)
    .div_ceil(PAGE)
        * PAGE;
    let remote = fd.filter(|&fd| {
        distributed(fd)
            || (super::binder::connected()
                && access_flags(fd) & libc::O_ACCMODE == libc::O_RDWR
                && stat_fd(fd).is_some_and(|st| st.st_mode & 0o111 != 0)
                && !write_sealed(fd))
    });
    let base = if let Some(fd) = remote {
        let base = distributed_range(fd, size)?;
        if !distributed(fd)
            && unsafe { libc::fsetxattr(fd, EXTENT_ATTR.as_ptr(), c"1".as_ptr().cast(), 1, 0, 0) }
                < 0
        {
            let e = errno::last();
            aim_binder_host::mach::unmap(base, size);
            return Err(-(e as i64));
        }
        base
    } else {
        executable_range(size)?
    };
    match fd {
        Some(_) if remote.is_some() => {}
        // ART sizes its JIT cache to capacity before mapping it twice.
        // Leave untouched pages demand-zero in the executable object.
        Some(fd) if !holds_data(fd, file_size) => {}
        Some(fd) => {
            let mut done = 0u64;
            while done < file_size {
                // SAFETY: reading into our allocation.
                let n = unsafe {
                    libc::pread(
                        fd,
                        (base + done) as *mut _,
                        (file_size - done) as usize,
                        done as i64,
                    )
                };
                if n <= 0 {
                    let error = if n == 0 { errno::EIO } else { errno::last() };
                    if error == errno::EINTR {
                        continue;
                    }
                    // No guest view has been remapped yet.
                    unsafe { libc::munmap(base as *mut _, size as usize) };
                    return Err(-(error as i64));
                }
                done += n as u64;
            }
        }
        None => {
            for v in &views {
                // SAFETY: copying a readable view into our allocation.
                if v.prot & 1 != 0 {
                    unsafe {
                        std::ptr::copy_nonoverlapping(
                            v.start as *const u8,
                            (base + v.offset) as *mut u8,
                            (v.end - v.start) as usize,
                        )
                    };
                }
            }
        }
    }
    for v in &views {
        super::mem::remap_shared(v.start, base + v.offset, v.end - v.start)?;
        // SAFETY: restoring the view's protection.
        unsafe { libc::mprotect(v.start as *mut _, (v.end - v.start) as usize, v.prot as i32) };
        // Conversion must keep VM_MAYWRITE, including a write seal's denial.
        unsafe {
            crate::patch::vm::mach_vm_protect(
                crate::patch::vm::task(),
                v.start,
                v.end - v.start,
                1,
                v.usage.max_prot as i32,
            )
        };
    }
    with(|m| {
        let f = m.get(&k).ok_or(errno::ENOENT)?;
        publish_viewer(f, fd, Some((base, size)))
    })
    .map_err(|error| -(error as i64))?;
    with(|m| {
        if let Some(f) = m.get_mut(&k) {
            f.anon = Some((base, size));
        }
    });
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

/// What [`map_shared`] did.
pub enum Shared {
    /// Mapped, or failed: the mmap's result.
    Done(i64),
    /// The caller maps the file itself, and reports a memfd's view with
    /// [`note_view`].
    File(Option<(Key, StateLock)>),
}

/// Reuse a live shared file mapping without a second vnode mmap. The
/// mapping-change lock keeps the checked source stable through remap.
fn alias_data(k: Key, off: u64, len: u64) -> Option<u64> {
    use super::arena;
    use crate::patch::vm::{VM_FLAGS_ANYWHERE, mach_vm_remap, task};
    const VM_INHERIT_SHARE: u32 = 0;
    let src = with(|m| {
        m.get(&k)?.views.iter().find_map(|&(base, size, offset)| {
            let delta = off.checked_sub(offset)?;
            (delta.checked_add(len)? <= size).then_some(base + delta)
        })
    })?;
    let region = vmmap::region_at(src)?;
    let rw = libc::PROT_READ | libc::PROT_WRITE;
    if !region.shared
        || region.start > src
        || region.end < src + len
        || region.prot != rw as u32
        || region.offset + (src - region.start) != off
        || region.file.as_ref().map(|(_, st)| (st.dev, st.ino)) != Some(k)
    {
        return None;
    }
    let _placing = arena::placing();
    let (mut target, mut current, mut maximum) = (arena::LO, 0, 0);
    // SAFETY: a fresh, non-overwriting alias of the verified shared range.
    let kr = unsafe {
        mach_vm_remap(
            task(),
            &mut target,
            len,
            0,
            VM_FLAGS_ANYWHERE,
            task(),
            src,
            0,
            &mut current,
            &mut maximum,
            VM_INHERIT_SHARE,
        )
    };
    if kr != 0 {
        return None;
    }
    if !arena::contains(target, len) || current != rw || maximum != region.usage.max_prot as i32 {
        aim_binder_host::mach::unmap(target, len);
        return None;
    }
    Some(target)
}

/// mmap(MAP_SHARED) of `fd`: the host mapping of the file itself is right
/// unless it is a memfd mapped executable or converted already.
pub fn map_shared(fd: i32, addr: u64, len: u64, prot: i32, fixed: bool, off: u64) -> Shared {
    let Some(st) = memfd_stat(fd) else {
        return Shared::File(None);
    };
    let k = key_of(&st);
    let guard = match state_lock() {
        Ok(lock) => lock,
        Err(error) => return Shared::Done(error),
    };
    know(k, fd);
    // A shared view of a description open for writing may be written
    // (`VM_MAYWRITE`), whatever its protection now.
    // SAFETY: plain fcntl.
    let access = access_flags(fd) & libc::O_ACCMODE;
    let writable = access == libc::O_RDWR;
    if access == libc::O_WRONLY || !writable && prot & libc::PROT_WRITE != 0 {
        return Shared::Done(-(errno::EACCES as i64));
    }
    if writable {
        note_viewer(k, fd);
    }
    let seals = read_seals(fd);
    if prot & libc::PROT_WRITE != 0 && seals & (F_SEAL_WRITE | F_SEAL_FUTURE_WRITE) != 0 {
        return Shared::Done(-(EPERM as i64));
    }
    let anon = with(|m| m.get(&k).and_then(|f| f.anon));
    if anon.is_none() && prot & libc::PROT_EXEC == 0 && !distributed(fd) {
        let fixed_size = F_SEAL_SHRINK | F_SEAL_GROW;
        if fixed
            || addr != super::arena::LO
            || seals & fixed_size != fixed_size
            || off
                .checked_add(len)
                .is_none_or(|end| end > st.st_size as u64)
        {
            return Shared::File(Some((k, guard)));
        }
        let writer = writable && prot == (libc::PROT_READ | libc::PROT_WRITE);
        if writer && let Some(target) = alias_data(k, off, len) {
            note_view(k, target, len, off);
            return Shared::Done(target as i64);
        }
        // A read-only entry must not take away VM_MAYWRITE.
        let reader = prot == libc::PROT_READ
            && (!writable || seals & (F_SEAL_WRITE | F_SEAL_FUTURE_WRITE) != 0);
        if (reader || writer)
            && st.st_size > 0
            && st.st_size as u64 % PAGE == 0
            && let Some(entry) = super::binder::memfd_entry(fd, st.st_size as u64, writer)
        {
            let mapped = super::sharedfile::map_entry(entry, addr, len, prot, fixed, off);
            aim_binder_host::mach::release_send(entry);
            if let Ok(base) = mapped {
                note_view(k, base, len, off);
                return Shared::Done(base as i64);
            }
        }
        return Shared::File(Some((k, guard)));
    }
    let source_guard = RECLAIM.lock().unwrap();
    let (base, size) = match convert(k, Some(fd), off + len) {
        Ok(a) => a,
        Err(e) => return Shared::Done(e),
    };
    if off + len > size {
        return Shared::Done(-(libc::ENOMEM as i64));
    }
    let target = if fixed {
        addr
    } else {
        match super::mem::allocate(len) {
            Ok(a) => a,
            Err(e) => return Shared::Done(e),
        }
    };
    if let Err(e) = super::mem::remap_shared(target, base + off, len) {
        return Shared::Done(e);
    }
    drop(source_guard);
    note_view(k, target, len, off);
    // SAFETY: the view we just created.
    if unsafe { libc::mprotect(target as *mut _, len as usize, prot) } < 0 {
        return Shared::Done(-(errno::last() as i64));
    }
    seal_view(fd, target, len, prot);
    if off + len > st.st_size as u64
        && let Err(e) = eof::refresh(k, st.st_size as u64)
    {
        return Shared::Done(-(e as i64));
    }
    Shared::Done(target as i64)
}

/// mprotect adding PROT_EXEC over `[lo, hi)`: shared views of memfds there
/// move to executable-capable memory first.
pub fn before_exec_protect(lo: u64, hi: u64) -> Result<(), i64> {
    let keys: Vec<Key> = vmmap::regions(lo, hi)
        .filter(|r| r.shared)
        .filter_map(|r| r.file.map(|(_, st)| (st.dev, st.ino)))
        .filter(|k| with(|m| m.contains_key(k)))
        .collect();
    for k in keys {
        // mprotect supplies no fd. A live description still exposes bytes
        // outside the current views, so migrate the whole object. Recheck
        // the pinned identity since a descriptor can be reused after lookup.
        let mut source = None;
        for (fd, _) in fdtab::fds_where(|kind| kind_key(kind) == Some(k)) {
            let pin = match fdtab::pin_guest(fd) {
                Ok(pin) => pin,
                Err(errno::EBADF) => continue,
                Err(e) => return Err(-(e as i64)),
            };
            if !matches!(pin.kind(), Some(Kind::Memfd(key)) if *key == k) {
                continue;
            }
            // SAFETY: pin retains this description through conversion.
            let flags = unsafe { libc::fcntl(pin.descriptor().as_raw_fd(), libc::F_GETFL) };
            if flags < 0 {
                return Err(-(errno::last() as i64));
            }
            if flags & libc::O_ACCMODE != libc::O_WRONLY {
                source = Some(pin);
                break;
            }
        }
        let _guard = state_lock()?;
        let _guard = RECLAIM.lock().unwrap();
        convert(k, source.as_ref().map(|p| p.descriptor().as_raw_fd()), 0)?;
    }
    Ok(())
}

/// read/write/pread/pwrite on a memfd in executable mode go to the shared
/// memory. None: not a converted memfd (use the file).
pub fn rw(fd: i32, buf: u64, len: usize, pos: Option<i64>, write: bool) -> Option<i64> {
    let k = key(fd)?;
    let attach = with(|m| m.get(&k).is_some_and(|f| f.anon.is_none()));
    if attach && !distributed(fd) {
        return if write && write_sealed(fd) {
            Some(-(EPERM as i64))
        } else {
            None
        };
    }
    let _seals = if attach || write || native::get(fd).is_some() {
        match state_lock() {
            Ok(lock) => Some(lock),
            Err(e) => return Some(e),
        }
    } else {
        None
    };
    if write && write_sealed(fd) {
        return Some(-(EPERM as i64));
    }
    let _guard = RECLAIM.lock().unwrap();
    let old = if attach {
        match convert(k, Some(fd), PAGE) {
            Ok(r) => r,
            Err(e) => return Some(e),
        }
    } else {
        with(|m| m.get(&k).and_then(|f| f.anon))?
    };
    let Some(st) = stat_fd(fd) else {
        return Some(-(errno::last() as i64));
    };
    let native = native::get(fd);
    if native
        .as_ref()
        .is_some_and(|o| o.access() == if write { 0 } else { 1 })
    {
        return Some(-(errno::EBADF as i64));
    }
    let at = if write
        && native.is_some()
        && unsafe { libc::fcntl(fd, libc::F_GETFL) } & libc::O_APPEND != 0
    {
        st.st_size
    } else {
        pos.unwrap_or_else(|| {
            native.as_ref().map_or_else(
                || unsafe { libc::lseek(fd, 0, libc::SEEK_CUR) },
                |o| o.pos.offset.load(Ordering::SeqCst),
            )
        })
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
    if write && vmmap::info_at(base).is_none_or(|r| r.prot & 2 == 0) {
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
            if let Some(o) = &native {
                o.inode.len.store(at + n, Ordering::SeqCst);
            } else if libc::ftruncate(fd, (at + n) as i64) < 0 {
                return Some(-(errno::last() as i64));
            }
            if let Err(e) = eof::resized(k, fd, at + n) {
                return Some(-(e as i64));
            }
        }
        if pos.is_none() {
            if let Some(o) = native {
                o.pos.offset.store((at + n) as i64, Ordering::SeqCst);
            } else {
                libc::lseek(fd, (at + n) as i64, libc::SEEK_SET);
            }
        }
    }
    Some(n as i64)
}

fn publish_viewer(
    f: &Memfd,
    fd: Option<i32>,
    range: Option<(u64, u64)>,
) -> Result<(), errno::Errno> {
    if let Some(h) = &f.inode {
        return native::viewer(h, range);
    }
    let value = range
        .map(|(base, size)| format!("{base:x}:{size:x}"))
        .unwrap_or_default();
    let path = f.viewer.as_deref();
    if fd.is_none() && path.is_none_or(|p| p.as_os_str().is_empty()) {
        return Err(errno::ENOENT);
    }
    if set_attr(
        fd,
        path,
        &format!("{VIEW_ATTR}{}", std::process::id()),
        &value,
    ) {
        return Ok(());
    }
    // After the last fd closes, the sweep can unlink the backing name.
    // Mappings survive, but no sealer can look up their viewer records.
    match errno::last() {
        errno::ENOENT if fd.is_none() && f.orphaned => Ok(()),
        error => Err(error),
    }
}

fn retire_viewer(f: &Memfd) -> Result<(), errno::Errno> {
    if let Some(h) = &f.inode {
        return native::viewer(h, None);
    }
    if set_attr(
        None,
        f.viewer.as_deref(),
        &format!("{VIEW_ATTR}{}", std::process::id()),
        "",
    ) {
        return Ok(());
    }
    match errno::last() {
        errno::ENOENT => Ok(()),
        error => Err(error),
    }
}

/// A standalone host exec destroys the local Mach source. Publish its
/// bytes to surviving vnode descriptions while the fd table is frozen.
/// Daemon-owned entries already survive exec and need no copy.
pub(super) fn prepare_exec() -> Result<(), i32> {
    let _guard = RECLAIM.lock().unwrap();
    let mut copied = std::collections::HashSet::new();
    for (fd, kind) in fdtab::fds_where(|kind| matches!(kind, Kind::Memfd(_))) {
        let Kind::Memfd(k) = kind else { continue };
        if unsafe { libc::fcntl(fd, libc::F_GETFD) } & libc::FD_CLOEXEC != 0 || !copied.insert(k) {
            continue;
        }
        let Some((base, size)) = with(|m| m.get(&k)?.anon) else {
            continue;
        };
        if distributed(fd) {
            continue;
        }
        let st = stat_fd(fd).ok_or(errno::EBADF)?;
        let n = size.min(st.st_size as u64);
        if n == 0 {
            continue;
        }
        let mut path = [0u8; libc::PATH_MAX as usize];
        if unsafe { libc::fcntl(fd, libc::F_GETPATH, path.as_mut_ptr()) } < 0 {
            return Err(errno::last());
        }
        let raw = unsafe {
            libc::open(
                path.as_ptr().cast(),
                libc::O_WRONLY | libc::O_CLOEXEC | libc::O_NOFOLLOW,
            )
        };
        if raw < 0 {
            return Err(errno::last());
        }
        use std::os::fd::{FromRawFd, OwnedFd};
        let _owner = unsafe { OwnedFd::from_raw_fd(raw) };
        if stat_fd(raw).as_ref().map(key_of) != Some(k) {
            return Err(errno::EBADF);
        }
        let mut done = 0;
        while done < n {
            // RECLAIM retains the source. A separate writer avoids O_APPEND
            // and preserves the offset of every inherited description.
            let r = unsafe {
                libc::pwrite(
                    raw,
                    (base + done) as *const _,
                    (n - done).min(1 << 20) as usize,
                    done as i64,
                )
            };
            if r < 0 {
                let e = errno::last();
                if e == errno::EINTR {
                    continue;
                }
                return Err(e);
            }
            if r == 0 {
                return Err(errno::EIO);
            }
            done += r as u64;
        }
    }
    Ok(())
}

/// A converted memfd with only mappings dies with the old image. A live
/// descriptor (including a private pin), or a shared table that can gain
/// one before exec, still requires a fresh host process.
pub fn needs_host_exec() -> bool {
    with(|m| {
        m.values().any(|f| {
            f.anon.is_some()
                && (!f.orphaned
                    || super::shared_files::active()
                    || f.inode.is_none()
                        && f.viewer
                            .as_ref()
                            .is_none_or(|path| path.as_os_str().is_empty()))
        })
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
        w.opt(f.viewer.as_ref(), |w, p| w.str(&p.to_string_lossy()));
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
                viewer: r.opt(|r| PathBuf::from(r.str())),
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
/// [`VIEW_ATTR`] on the files the parent had put its on.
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
            if f.viewer.is_none() {
                continue;
            }
            if f.views.is_empty() && f.anon.is_none() {
                f.viewer = None;
                continue;
            }
            publish_viewer(f, None, f.anon)?;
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

    fn run_entry_client(fd: i32, test: &str, child: &str) {
        let input = unsafe { std::os::fd::BorrowedFd::borrow_raw(fd) }
            .try_clone_to_owned()
            .unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", test, "--skip", child])
            .stdin(input)
            .output()
            .unwrap();
        assert!(
            output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
            "{output:?}"
        );
    }

    #[test]
    fn fixed_writer_shares_pages_and_rechecks_seals() {
        const TEST: &str = "sys::memfd::tests::fixed_writer_shares_pages_and_rechecks_seals";
        const CHILD: &str = "memfd-writer-client";
        let rw = libc::PROT_READ | libc::PROT_WRITE;
        if std::env::args().any(|a| a == CHILD) {
            let name = format!("dev.aim.test.writer.{}", unsafe { libc::getppid() });
            let client = aim_binder_host::client::Client::connect(&name).unwrap();
            let entry = client.memfd_entry(0, PAGE, true).unwrap();
            let at = super::super::sharedfile::map_entry(entry, 0, PAGE, rw, false, 0).unwrap();
            aim_binder_host::mach::release_send(entry);
            unsafe {
                assert_eq!((at as *const u8).read(), 37);
                (at as *mut u8).write(42);
            }
            aim_binder_host::mach::unmap(at, PAGE);
            return;
        }
        if fdtab::isolated_kernel_test(TEST) {
            return;
        }
        let _view = crate::vfs::test_view();
        let name = format!("dev.aim.test.writer.{}", std::process::id());
        let _server = aim_binder_host::server::Server::start(&name).unwrap();
        super::super::binder::init(&name).unwrap();
        // Exercise the legacy vnode protocol with a real host file.
        let fd = create_file(b"writer", MFD_CLOEXEC | MFD_ALLOW_SEALING) as i32;
        assert_eq!(unsafe { libc::ftruncate(fd, PAGE as i64) }, 0);
        assert_eq!(add_seals(fd, F_SEAL_GROW | F_SEAL_SHRINK), 0);
        let Shared::Done(at) = map_shared(fd, super::super::arena::LO, PAGE, rw, false, 0) else {
            panic!("missing Mach writer")
        };
        assert!(at > 0);
        let ro = reopen(fd, libc::O_RDONLY).unwrap() as i32;
        assert!(ro >= 0);
        assert!(super::super::binder::memfd_entry(ro, PAGE, true).is_none());
        close(ro);
        unsafe {
            (at as *mut u8).write(37);
        }
        run_entry_client(fd, TEST, CHILD);
        assert_eq!(unsafe { (at as *const u8).read() }, 42);
        assert_eq!(add_seals(fd, F_SEAL_WRITE), -(libc::EBUSY as i64));
        assert_eq!(add_seals(fd, F_SEAL_FUTURE_WRITE), 0);
        assert!(super::super::binder::memfd_entry(fd, PAGE, true).is_none());
        // Existing writers survive FUTURE_WRITE and remain coherent with fd I/O.
        unsafe {
            (at as *mut u8).write(55);
        }
        let mut value = 0u8;
        assert_eq!(unsafe { libc::pread(fd, (&raw mut value).cast(), 1, 0) }, 1);
        assert_eq!(value, 55);
        unmap(at as u64, PAGE);
        assert_eq!(add_seals(fd, F_SEAL_WRITE), 0);
        close(fd);
    }

    #[test]
    fn sealed_reader_has_anonymous_pages() {
        const TEST: &str = "sys::memfd::tests::sealed_reader_has_anonymous_pages";
        if fdtab::isolated_kernel_test(TEST) {
            return;
        }
        let _view = crate::vfs::test_view();
        let name = format!("dev.aim.test.sealed.{}", std::process::id());
        let _server = aim_binder_host::server::Server::start(&name).unwrap();
        super::super::binder::init(&name).unwrap();
        // Exercise the legacy vnode protocol with a real host file.
        let fd = create_file(b"sealed", MFD_CLOEXEC | MFD_ALLOW_SEALING | MFD_NOEXEC_SEAL) as i32;
        assert_eq!(unsafe { libc::ftruncate(fd, (2 * PAGE) as i64) }, 0);
        assert_eq!(
            unsafe { libc::pwrite(fd, b"abc".as_ptr().cast(), 3, PAGE as i64) },
            3
        );
        assert_eq!(add_seals(fd, F_SEAL_GROW | F_SEAL_SHRINK | F_SEAL_WRITE), 0);
        let Shared::Done(at) = map_shared(
            fd,
            super::super::arena::LO,
            PAGE,
            libc::PROT_READ,
            false,
            PAGE,
        ) else {
            panic!("missing entry")
        };
        assert!(at > 0);
        close(fd);
        let region = vmmap::region_at(at as u64).unwrap();
        assert!(region.file.is_none());
        assert_eq!(region.usage.max_prot & libc::PROT_WRITE as u32, 0);
        assert_eq!(
            unsafe { std::slice::from_raw_parts(at as *const u8, 4) },
            b"abc\0"
        );
        unmap(at as u64, PAGE);
    }

    #[test]
    fn fixed_reader_uses_shared_memory_entry() {
        const TEST: &str = "sys::memfd::tests::fixed_reader_uses_shared_memory_entry";
        const CHILD: &str = "memfd-reader-client";
        if std::env::args().any(|a| a == CHILD) {
            let name = format!("dev.aim.test.memfd.{}", unsafe { libc::getppid() });
            let client = aim_binder_host::client::Client::connect(&name).unwrap();
            let entry = client.memfd_entry(0, 2 * PAGE, false).unwrap();
            let at =
                super::super::sharedfile::map_entry(entry, 0, PAGE, libc::PROT_READ, false, PAGE)
                    .unwrap();
            aim_binder_host::mach::release_send(entry);
            assert_eq!(unsafe { (at as *const u8).read() }, 37);
            aim_binder_host::mach::unmap(at, PAGE);
            return;
        }
        if fdtab::isolated_kernel_test(TEST) {
            return;
        }
        let _view = crate::vfs::test_view();
        let name = format!("dev.aim.test.memfd.{}", std::process::id());
        let _server = aim_binder_host::server::Server::start(&name).unwrap();
        super::super::binder::init(&name).unwrap();
        // Exercise the legacy vnode protocol with a real host file.
        let fd = create_file(b"reader", MFD_CLOEXEC | MFD_ALLOW_SEALING) as i32;
        assert_eq!(unsafe { libc::ftruncate(fd, (2 * PAGE) as i64) }, 0);
        let writer = super::super::mem::mmap([0, 2 * PAGE, 3, 1, fd as u64, 0]);
        assert!(writer > 0);
        let ro = reopen(fd, libc::O_RDONLY).unwrap() as i32;
        assert!(ro >= 0);
        let map = |fd| {
            map_shared(
                fd,
                super::super::arena::LO,
                PAGE,
                libc::PROT_READ,
                false,
                PAGE,
            )
        };
        assert!(matches!(map(ro), Shared::File(_)));
        assert_eq!(add_seals(fd, F_SEAL_GROW | F_SEAL_SHRINK), 0);
        assert!(matches!(map(fd), Shared::File(_)));
        let Shared::Done(first) = map(ro) else {
            panic!("missing Mach reader")
        };
        assert!(first > 0);
        assert_eq!(add_seals(fd, F_SEAL_FUTURE_WRITE), 0);
        let Shared::Done(second) = map(fd) else {
            panic!("missing sealed reader")
        };
        assert!(second > 0);
        let wo = reopen(fd, libc::O_WRONLY).unwrap() as i32;
        assert!(wo >= 0);
        assert!(super::super::binder::memfd_entry(wo, 2 * PAGE, false).is_none());
        unsafe {
            ((writer as u64 + PAGE) as *mut u8).write(37);
        }
        // A second task presents the reopened description to the same broker.
        run_entry_client(ro, TEST, CHILD);
        close(wo);
        close(ro);
        close(fd);
        unsafe {
            ((writer as u64 + PAGE) as *mut u8).write(42);
        }
        for at in [first, second] {
            assert_eq!(unsafe { (at as *const u8).read() }, 42);
            assert_eq!(
                super::super::mem::mprotect([at as u64, PAGE, 3, 0, 0, 0]),
                -(errno::EACCES as i64)
            );
            unmap(at as u64, PAGE);
        }
        unmap(writer as u64, 2 * PAGE);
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
        assert_eq!(unsafe { libc::ftruncate(fd, (2 * PAGE) as i64) }, 0);
        assert_eq!(add_seals(fd, F_SEAL_SHRINK | F_SEAL_GROW), 0);
        let first = super::super::mem::mmap([0, 2 * PAGE, 3, 1, fd as u64, 0]);
        assert!(first > 0);
        let Shared::Done(second) = map_shared(fd, super::super::arena::LO, PAGE, 3, false, PAGE)
        else {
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
            unsafe { libc::pread(fd, (&raw mut b).cast(), 1, PAGE as i64) },
            1
        );
        assert_eq!(b, 42);
        unmap(second as u64, PAGE);
        assert_eq!(add_seals(fd, F_SEAL_WRITE), 0);
        close(fd);
    }

    #[test]
    fn fork_inherits_a_mapping_after_its_backing_name_is_swept() {
        if fdtab::isolated_kernel_test(
            "sys::memfd::tests::fork_inherits_a_mapping_after_its_backing_name_is_swept",
        ) {
            return;
        }
        let _view = crate::vfs::test_view();
        let fd = create("mapping-only", MFD_CLOEXEC);
        assert_eq!(unsafe { libc::ftruncate(fd, PAGE as i64) }, 0);
        let k = key(fd).unwrap();
        let at = super::super::mem::mmap([0, PAGE, 3, 1, fd as u64, 0]);
        assert!(at > 0);
        let path = with(|m| m[&k].viewer.clone().unwrap());
        // SAFETY: the writable mapping outlives its last descriptor.
        unsafe { (at as *mut u8).write(42) };
        std::fs::remove_file(path).unwrap();
        assert_eq!(after_fork_child(), Err(errno::ENOENT));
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
        assert_eq!(unsafe { libc::ftruncate(fd, (6 * PAGE) as i64) }, 0);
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
            assert_eq!(unsafe { libc::ftruncate(fd, (3 * PAGE) as i64) }, 0);
            assert_eq!(
                unsafe { libc::pwrite(fd, c"Q".as_ptr().cast(), 1, PAGE as i64) },
                1
            );
            let k = key(fd).unwrap();
            let at = super::super::mem::mmap([0, 2 * PAGE, prot, 1, fd as u64, PAGE]);
            assert!(at > 0);
            close(fd);
            let victim = create("remap-destination", 0);
            assert_eq!(unsafe { libc::ftruncate(victim, PAGE as i64) }, 0);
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
        assert_eq!(unsafe { libc::ftruncate(fd, (4 * PAGE) as i64) }, 0);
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
        adopt(fd);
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
            assert_eq!(unsafe { libc::ftruncate(fd, (2 * PAGE) as i64) }, 0);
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
            assert_eq!(unsafe { libc::ftruncate(fd, size as i64) }, 0);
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
            let path = with(|m| m[&k].viewer.clone().unwrap());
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
            let file = std::fs::File::open(path).unwrap();
            let attr = CString::new(format!("{VIEW_ATTR}{}", std::process::id())).unwrap();
            assert_eq!(attr_text(file.as_raw_fd(), &attr), Some(String::new()));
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
        assert_eq!(unsafe { libc::ftruncate(fd, PAGE as i64) }, 0);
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
        adopt(foreign);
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
        assert_eq!(unsafe { libc::ftruncate(fd, PAGE as i64) }, 0);
        let k = key(fd).unwrap();
        let view = super::super::mem::mmap([0, PAGE, 3, 1, fd as u64, 0]);
        assert!(view > 0);
        close(fd);
        assert!(with(|m| m.contains_key(&k)));
        before_exec_protect(view as u64, view as u64 + PAGE).unwrap();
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
        assert_eq!(unsafe { libc::ftruncate(fd, PAGE as i64) }, 0);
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
        assert_eq!(fd_link(fd, &st).unwrap(), "/memfd:t (deleted)");
        assert_eq!(st.st_mode & 0o777, 0o777);
        // SAFETY: our test fd.
        unsafe { libc::ftruncate(fd, 4096) };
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
    fn sparse_conversion_detects_dirty_pages_beyond_the_first_chunk() {
        let _view = crate::vfs::test_view();
        let fd = create("sparse", MFD_CLOEXEC);
        let len = PAGE * 514 + 1;
        assert_eq!(unsafe { libc::ftruncate(fd, len as i64) }, 0);
        assert!(!holds_data(fd, len));
        let last = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                PAGE as usize,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd,
                (len - 1) as i64,
            )
        };
        assert_ne!(last, libc::MAP_FAILED);
        unsafe { last.cast::<u8>().write_volatile(42) };
        assert!(holds_data(fd, len));
        assert_eq!(unsafe { libc::munmap(last, PAGE as usize) }, 0);
        assert!(holds_data(fd, len));
        close(fd);
    }

    #[test]
    fn executable_view_keeps_what_was_written_through_a_mapping() {
        // memfd_create reaches the guest's view.
        let _view = crate::vfs::test_view();
        let fd = create("jit", 0);
        let size = 8 << 20;
        // SAFETY: our test fd, sparse.
        unsafe { libc::ftruncate(fd, size) };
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
        let Shared::Done(view) = map_shared(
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
        assert_eq!(unsafe { libc::write(fd, b"shared".as_ptr().cast(), 6) }, 6);
        let ro = reopen(fd, libc::O_RDONLY).unwrap() as i32;
        assert!(ro >= 0 && ro != fd);
        // SAFETY: our test fds.
        unsafe {
            assert_eq!(
                libc::fcntl(ro, libc::F_GETFL) & libc::O_ACCMODE,
                libc::O_RDONLY
            );
            assert_eq!(
                libc::fcntl(fd, libc::F_GETFL) & libc::O_ACCMODE,
                libc::O_RDWR
            );
            // Its own offset.
            let mut b = [0u8; 6];
            assert_eq!(libc::read(ro, b.as_mut_ptr().cast(), 6), 6);
            assert_eq!(&b, b"shared");
            assert_eq!(libc::write(ro, b.as_ptr().cast(), 1), -1);
        }
        assert_eq!(add_seals(ro, F_SEAL_GROW), -(EPERM as i64));
        assert_eq!(add_seals(fd, F_SEAL_SHRINK | F_SEAL_FUTURE_WRITE), 0);
        assert_eq!(get_seals(ro) as u32, F_SEAL_SHRINK | F_SEAL_FUTURE_WRITE);
        assert_eq!(
            reopen(fd, libc::O_RDWR | libc::O_TRUNC),
            Some(-(EPERM as i64))
        );
        // SAFETY: a host dup the fd table does not know.
        let foreign = unsafe { libc::dup(fd) };
        assert_eq!(
            get_seals(foreign) as u32,
            F_SEAL_SHRINK | F_SEAL_FUTURE_WRITE
        );
        adopt(foreign);
        assert!(write_sealed(foreign));
        let st = stat_fd(foreign).unwrap();
        assert_eq!(
            fd_link(foreign, &st).unwrap(),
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

    /// A process's first memfds do not sweep; every 64th does.
    #[test]
    fn a_process_sweeps_after_its_first_memfds() {
        let due: Vec<u32> = (0..200).filter(|&n| sweep_due(n)).collect();
        assert_eq!(due, [63, 127, 191]);
    }

    #[test]
    fn lifecycle_sweep_collects_crashed_short_process() {
        use std::io::{BufRead, BufReader};
        use std::process::{Command, Stdio};
        let directory =
            std::env::temp_dir().join(format!("aim-memfd-crash-{}", std::process::id()));
        std::fs::create_dir(&directory).unwrap();
        struct ChildGuard(std::process::Child);
        impl Drop for ChildGuard {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
        let mut child = ChildGuard(Command::new("python3")
            .args(["-c", "import os,sys,fcntl,stat,time; p=sys.argv[1]; f=os.open(p,os.O_CREAT|os.O_EXCL|os.O_RDWR,0o600); fcntl.flock(f,fcntl.LOCK_SH); os.chflags(p,stat.UF_NODUMP|stat.UF_HIDDEN); os.write(f,b'fixture'); print('ready',flush=True); time.sleep(60)"])
            .arg(directory.join("short-process"))
            .stdout(Stdio::piped())
            .spawn().unwrap());
        let mut ready = String::new();
        BufReader::new(child.0.stdout.take().unwrap())
            .read_line(&mut ready)
            .unwrap();
        assert_eq!(ready.trim(), "ready");
        assert_eq!(sweep(&directory, 0), 0);
        assert_eq!(
            std::fs::read(directory.join("short-process")).unwrap(),
            b"fixture"
        );
        child.0.kill().unwrap();
        child.0.wait().unwrap();
        assert_eq!(sweep(&directory, 0), 1);
        assert_eq!(std::fs::read_dir(&directory).unwrap().count(), 0);
        std::fs::remove_dir(directory).unwrap();
    }

    /// A sweep removes the names only of files no description holds.
    #[test]
    fn sweep_keeps_held_files() {
        // A sweep sees every lock on its files, so no other test of this
        // process may spawn a child holding copies of their descriptions.
        if fdtab::isolated_kernel_test("sys::memfd::tests::sweep_keeps_held_files") {
            return;
        }
        let d = std::env::temp_dir().join(format!("aim-memfd-test-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let held = std::fs::File::create(d.join("held")).unwrap();
        let free = std::fs::File::create(d.join("free")).unwrap();
        drop(std::fs::File::create(d.join("unrelated")).unwrap());
        unsafe {
            libc::fchflags(held.as_raw_fd(), MARK);
            libc::fchflags(free.as_raw_fd(), MARK);
        }
        drop(free);
        use std::os::fd::AsRawFd;
        hold(held.as_raw_fd());
        // Younger than a day: an age no run of the test can reach, however
        // loaded the host.
        assert_eq!(sweep(&d, 86_400), 0);
        assert!(d.join("free").exists());
        assert_eq!(sweep(&d, 0), 1);
        assert!(d.join("held").exists());
        assert!(!d.join("free").exists());
        assert!(d.join("unrelated").exists());
        // Close-on-exec: a child another test spawns meanwhile must not keep
        // this description's lock.
        let reopened = reopen(held.as_raw_fd(), libc::O_RDONLY | libc::O_CLOEXEC).unwrap();
        assert!(reopened >= 0);
        unsafe { libc::close(reopened as i32) };
        // Unlocking the description rather than closing it: a child another
        // test forks meanwhile may hold a copy of it.
        // SAFETY: our fd.
        unsafe { libc::flock(held.as_raw_fd(), libc::LOCK_UN) };
        sweep(&d, 0);
        assert!(!d.join("held").exists());
        drop(held);
        std::fs::remove_file(d.join("unrelated")).unwrap();
        std::fs::remove_dir(&d).unwrap();
    }
}
