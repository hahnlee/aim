//! `/dev/ashmem`, Android's anonymous shared memory device (#195), over an
//! unlinked host file like a memfd: read, fstat, `MAP_SHARED` mappings,
//! fork, dup and descriptor passing work natively and across processes.
//!
//! Every process holding the fd (by fork, binder or `SCM_RIGHTS`) sees the
//! region's state, because it lives with the file:
//! - the file carries marker flags ([`MARK`]) that fstat reports at no
//!   cost, so an ashmem fd is recognized wherever it arrives, and fstat
//!   shows the character device libcutils' `ashmem_valid` expects;
//! - the size is the file's size;
//! - the name, protection mask, whether it was mapped and the unpinned
//!   ranges are in an extended attribute.
//!
//! Unpinned pages are never purged: PIN reports ASHMEM_NOT_PURGED.
//!
//! As the driver's file has no write, writes through the fd fail with
//! EINVAL, and a mapping is named in `/proc/self/maps` as the shmem file
//! the driver maps is (`ashmem_mmap`).

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex, OnceLock};

use crate::errno::{self, EINVAL, EPERM};

/// `st_flags` of an ashmem file (both set; guest files never have them).
use aim_ashmem::{MARK, State, XATTR};
/// The device number fstat reports (misc major 10).
const RDEV: i32 = (10 << 24) | 58;
const PAGE: u64 = 16384;
const NAME_LEN: usize = 256;
const PROT_MASK: u32 = 7; // PROT_READ | PROT_WRITE | PROT_EXEC

const SET_NAME: u64 = 0x4100_7701;
const GET_NAME: u64 = 0x8100_7702;
const SET_SIZE: u64 = 0x4008_7703;
const GET_SIZE: u64 = 0x7704;
const SET_PROT_MASK: u64 = 0x4008_7705;
const GET_PROT_MASK: u64 = 0x7706;
const PIN: u64 = 0x4008_7707;
const UNPIN: u64 = 0x4008_7708;
const GET_PIN_STATUS: u64 = 0x7709;
const PURGE_ALL_CACHES: u64 = 0x770a;
const GET_FILE_ID: u64 = 0x8008_770b;

const NOT_PURGED: i64 = 0;
const IS_UNPINNED: i64 = 0;
const IS_PINNED: i64 = 1;

/// `/dev/ashmem`, or libcutils' `/dev/ashmem<boot_id>`.
fn is_device(guest: &str) -> bool {
    guest
        .strip_prefix("/dev/ashmem")
        .is_some_and(|id| id.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-'))
}

const O_CLOEXEC: u64 = 0o2000000;

/// `openat` of the device: a new region. None for other paths.
pub fn open(guest: &str, flags: u64) -> Option<i64> {
    if !is_device(guest) {
        return None;
    }
    let mut tmpl = std::env::temp_dir()
        .join("linux-abi-ashmem.XXXXXX")
        .into_os_string()
        .into_encoded_bytes();
    tmpl.push(0);
    // SAFETY: mkstemp fills in the template; the name is removed at once.
    Some(unsafe {
        let fd = libc::mkstemp(tmpl.as_mut_ptr().cast());
        if fd < 0 {
            return Some(-(errno::last() as i64));
        }
        libc::unlink(tmpl.as_ptr().cast());
        if libc::fchflags(fd, MARK) < 0 {
            let e = errno::last();
            libc::close(fd);
            return Some(-(e as i64));
        }
        super::fdtab::set_flags(fd, false, flags & O_CLOEXEC != 0);
        // Recorded once published: a region that never reached the guest
        // leaves no entry behind its closed fd.
        if let Err(error) = super::fdtab::publish_typed_guest(fd) {
            libc::close(fd);
            return Some(-(error as i64));
        }
        super::fdtab::insert(fd, super::fdtab::Kind::Ashmem);
        fd as i64
    })
}

/// Whether a host stat describes an ashmem file.
fn marked(st: &libc::stat) -> bool {
    st.st_mode & libc::S_IFMT == libc::S_IFREG && st.st_nlink == 0 && st.st_flags & MARK == MARK
}

fn stat_of(fd: i32) -> Option<libc::stat> {
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: fstat into a local buffer.
    (unsafe { libc::fstat(fd, &mut st) } == 0 && marked(&st)).then_some(st)
}

/// The filesystem the device node is on: that of the region files, so the
/// node and every region fd agree, as on Linux, where both are the node
/// (Chromium's ashmem check compares their `st_dev`).
fn node_dev() -> i32 {
    static DEV: OnceLock<i32> = OnceLock::new();
    *DEV.get_or_init(|| {
        let dir = std::env::temp_dir().into_os_string().into_encoded_bytes();
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        if let Ok(d) = std::ffi::CString::new(dir) {
            // SAFETY: stat into a local buffer.
            unsafe { libc::stat(d.as_ptr(), &mut st) };
        }
        st.st_dev
    })
}

/// fstat of an ashmem fd shows the device, as on Linux. False: not one.
pub fn as_device(st: &mut libc::stat) -> bool {
    if !marked(st) {
        return false;
    }
    st.st_dev = node_dev();
    st.st_mode = libc::S_IFCHR | 0o666;
    st.st_rdev = RDEV;
    st.st_nlink = 1;
    st.st_size = 0;
    st.st_blocks = 0;
    st.st_uid = 0;
    st.st_gid = 0;
    true
}

/// stat of the device node, which has no host file. None for other
/// paths.
pub fn stat(guest: &str) -> Option<libc::stat> {
    if !is_device(guest) {
        return None;
    }
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    st.st_mode = libc::S_IFREG;
    st.st_flags = MARK;
    as_device(&mut st);
    Some(st)
}

/// Link text for `/proc/self/fd/N`.
pub fn link_name(st: &libc::stat) -> Option<String> {
    marked(st).then(|| "/dev/ashmem".to_string())
}

/// A region's fd that arrived (by fork, exec, binder or `SCM_RIGHTS`) as a
/// plain fd.
pub fn adopt(fd: i32) {
    if stat_of(fd).is_some() {
        super::fdtab::insert(fd, super::fdtab::Kind::Ashmem);
    }
}

/// The names of the regions this process mapped, by (device, inode): a
/// region's name is fixed once it is mapped.
static MAPPED: LazyLock<Mutex<HashMap<(u64, u64), Vec<u8>>>> = LazyLock::new(Default::default);

/// Regions are not seen unmapping: past this many names, those of regions
/// no longer mapped are dropped.
const MAPPED_KEPT: usize = 1024;

fn record_mapped(key: (u64, u64), name: Vec<u8>) {
    let mut names = MAPPED.lock().unwrap_or_else(|e| e.into_inner());
    if names.len() >= MAPPED_KEPT && !names.contains_key(&key) {
        let live: std::collections::HashSet<(u64, u64)> = super::vmmap::regions(0, u64::MAX)
            .filter_map(|r| r.file.map(|(_, st)| (st.dev, st.ino)))
            .collect();
        names.retain(|k, _| live.contains(k));
    }
    names.insert(key, name);
}

/// `/dev/ashmem/<name> (deleted)` for a mapping of a region in
/// `/proc/self/maps`: the driver maps a shmem file named `dev/ashmem/<name>`,
/// or `dev/ashmem` for a region without a name.
pub fn map_name(dev: u64, ino: u64) -> Option<String> {
    let names = MAPPED.lock().unwrap_or_else(|e| e.into_inner());
    let name = names.get(&(dev, ino))?;
    Some(if name.is_empty() {
        "/dev/ashmem (deleted)".into()
    } else {
        format!("/dev/ashmem/{} (deleted)", String::from_utf8_lossy(name))
    })
}

pub(super) fn fork_save(w: &mut super::fork_state::Writer) {
    let names = MAPPED.lock().unwrap_or_else(|e| e.into_inner());
    w.seq(names.iter(), |w, ((d, i), name)| {
        w.u64(*d);
        w.u64(*i);
        w.bytes(name);
    });
}

pub(super) fn fork_restore(r: &mut super::fork_state::Reader) {
    let v = r.seq(|r| ((r.u64(), r.u64()), r.bytes()));
    *MAPPED.lock().unwrap_or_else(|e| e.into_inner()) = v.into_iter().collect();
}

/// This process's last copy of each region's state, by (device, inode),
/// with the file's ctime when it was read or written; the lock serializes
/// the process's read-modify-writes. Writing the attribute moves the
/// ctime, so while it is unchanged the copy is current, and the read (7 us
/// of host kernel time) is skipped (#504). Like the read-modify-write
/// itself, this is not atomic across processes.
static STATES: LazyLock<Mutex<HashMap<(u64, u64), Known>>> = LazyLock::new(Default::default);

/// A state and the ctime its file had then.
type Known = (Ctime, State);
type Ctime = (i64, i64);

fn ctime(st: &libc::stat) -> Ctime {
    (st.st_ctime, st.st_ctime_nsec)
}

fn load(fd: i32) -> State {
    let mut buf = vec![0u8; 4096];
    // SAFETY: reading our attribute into a local buffer.
    let n =
        unsafe { libc::fgetxattr(fd, XATTR.as_ptr(), buf.as_mut_ptr().cast(), buf.len(), 0, 0) };
    if n <= 0 {
        return State::default();
    }
    State::decode(&buf[..n as usize]).unwrap_or_default()
}

fn store(fd: i32, s: &State) -> i64 {
    let v = s.encode();
    // SAFETY: writing our attribute from a local buffer.
    let r = unsafe { libc::fsetxattr(fd, XATTR.as_ptr(), v.as_ptr().cast(), v.len(), 0, 0) };
    if r < 0 { -(errno::last() as i64) } else { 0 }
}

/// Change the state of region `fd`, whose fstat is `st`.
fn update(fd: i32, st: &libc::stat, f: impl FnOnce(&mut State) -> i64) -> i64 {
    let mut states = STATES.lock().unwrap_or_else(|e| e.into_inner());
    // Regions are not seen closing; dropping the copies only costs reads.
    if states.len() > 1024 {
        states.clear();
    }
    let key = (st.st_dev as u32 as u64, st.st_ino);
    let mut s = match states.get(&key) {
        Some((t, s)) if *t == ctime(st) => s.clone(),
        _ => load(fd),
    };
    let before = s.clone();
    let r = f(&mut s);
    // Unchanged (a PIN of pinned pages, say): no write, which costs a
    // security check besides the attribute (#446).
    if r < 0 || s == before {
        states.insert(key, (ctime(st), before));
        return r;
    }
    let e = store(fd, &s);
    let mut now: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: fstat into a local buffer.
    if e == 0 && unsafe { libc::fstat(fd, &mut now) } == 0 {
        states.insert(key, (ctime(&now), s));
    } else {
        states.remove(&key);
    }
    if e < 0 { e } else { r }
}

fn page_up(n: u64) -> u64 {
    n.div_ceil(PAGE) * PAGE
}

/// mmap of an ashmem fd: Linux's checks, and the region counts as mapped
/// (its name and size are fixed from then on). None: not ashmem or fine.
pub fn before_mmap(fd: i32, st: &libc::stat, len: u64, prot: u64) -> Option<i64> {
    if !marked(st) {
        return None;
    }
    let mut name = Vec::new();
    let r = update(fd, st, |s| {
        if st.st_size == 0 {
            return -(EINVAL as i64);
        }
        if prot as u32 & PROT_MASK & !s.prot != 0 {
            return -(EPERM as i64);
        }
        if page_up(len) > page_up(st.st_size as u64) {
            return -(EINVAL as i64);
        }
        s.mapped = true;
        name = s.name.clone();
        0
    });
    if r < 0 {
        return Some(r);
    }
    record_mapped((st.st_dev as u32 as u64, st.st_ino), name);
    None
}

/// Add `[a, b]` to disjoint sorted ranges, or remove it.
fn change_ranges(v: &mut Vec<(u64, u64)>, a: u64, b: u64, add: bool) {
    let mut out = Vec::with_capacity(v.len() + 1);
    let (mut lo, mut hi) = (a, b);
    for &(x, y) in v.iter() {
        if y + 1 < a || x > b + 1 {
            out.push((x, y));
        } else if add {
            lo = lo.min(x);
            hi = hi.max(y);
        } else {
            if x < a {
                out.push((x, a - 1));
            }
            if y > b {
                out.push((b + 1, y));
            }
        }
    }
    if add {
        out.push((lo, hi));
    }
    out.sort_unstable();
    *v = out;
}

fn pin(fd: i32, st: &libc::stat, req: u64, arg: u64) -> i64 {
    let size = st.st_size as u64;
    // SAFETY: guest struct ashmem_pin { u32 offset, len; }.
    let [off, len] = user_read!(arg, [u32; 2]).map(|v| v as u64);
    update(fd, st, |s| {
        if !s.mapped {
            return -(EINVAL as i64);
        }
        let len = if len == 0 {
            page_up(size).saturating_sub(off)
        } else {
            len
        };
        if (off | len) & (PAGE - 1) != 0 || len == 0 || off + len > page_up(size) {
            return -(EINVAL as i64);
        }
        let (a, b) = (off / PAGE, (off + len) / PAGE - 1);
        match req {
            PIN => {
                change_ranges(&mut s.unpinned, a, b, false);
                NOT_PURGED
            }
            UNPIN => {
                change_ranges(&mut s.unpinned, a, b, true);
                0
            }
            _ if s.unpinned.iter().any(|&(x, y)| x <= b && a <= y) => IS_UNPINNED,
            _ => IS_PINNED,
        }
    })
}

/// ioctl on an ashmem fd; None when `fd` is not one or `req` is not an
/// ashmem request.
pub fn ioctl(fd: i32, req: u64, arg: u64) -> Option<i64> {
    if (req >> 8) & 0xff != 0x77 {
        return None;
    }
    let st = stat_of(fd)?;
    Some(match req {
        SET_NAME => {
            // SAFETY: guest buffer of up to ASHMEM_NAME_LEN bytes.
            let name = user_try!(crate::sys::user_memory::read_exact(arg, NAME_LEN));
            let len = name.iter().position(|&c| c == 0).unwrap_or(NAME_LEN - 1);
            update(fd, &st, |s| {
                if s.mapped {
                    return -(EINVAL as i64);
                }
                s.name = name[..len].to_vec();
                0
            })
        }
        GET_NAME => {
            let s = load(fd);
            let name: &[u8] = if s.name.is_empty() {
                b"dev/ashmem"
            } else {
                &s.name
            };
            // SAFETY: guest buffer of ASHMEM_NAME_LEN bytes.
            unsafe {
                user_try!({
                    crate::sys::user_memory::copy_bytes(
                        name.as_ptr() as *const u8,
                        arg as *mut u8,
                        name.len(),
                    )
                });
                user_write!(arg.wrapping_add(name.len() as u64), u8, 0);
            }
            0
        }
        SET_SIZE => update(fd, &st, |s| {
            if s.mapped {
                return -(EINVAL as i64);
            }
            // SAFETY: resizing our own file.
            errno::check(unsafe { libc::ftruncate(fd, arg as i64) } as i64)
        }),
        GET_SIZE => st.st_size,
        SET_PROT_MASK => update(fd, &st, |s| {
            // Bits can only be removed.
            if arg as u32 & !s.prot != 0 || arg > PROT_MASK as u64 {
                return -(EINVAL as i64);
            }
            s.prot = arg as u32;
            0
        }),
        GET_PROT_MASK => load(fd).prot as i64,
        PIN | UNPIN | GET_PIN_STATUS => pin(fd, &st, req, arg),
        // Nothing is ever purged, so there is nothing to purge.
        PURGE_ALL_CACHES => 0,
        GET_FILE_ID => {
            // SAFETY: guest unsigned long.
            user_write!(arg, u64, st.st_ino);
            0
        }
        _ => -(libc::ENOTTY as i64),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check_mmap(fd: i32, len: u64, prot: u64) -> Option<i64> {
        before_mmap(fd, &stat_of(fd).unwrap(), len, prot)
    }

    fn region() -> i32 {
        open("/dev/ashmem", O_CLOEXEC).unwrap() as i32
    }

    #[test]
    fn native_immutable_region_obeys_guest_ashmem_contract() {
        use std::os::fd::AsRawFd;
        use std::os::unix::fs::FileExt;
        let bytes = vec![0x73; 65536];
        let file = aim_ashmem::immutable_blob(&bytes).unwrap();
        let fd = file.as_raw_fd();
        let mut st = stat_of(fd).unwrap();
        assert!(as_device(&mut st));
        assert_eq!(st.st_mode & libc::S_IFMT, libc::S_IFCHR);
        assert_eq!(st.st_rdev, RDEV);
        assert_eq!(ioctl(fd, GET_SIZE, 0), Some(bytes.len() as i64));
        assert_eq!(ioctl(fd, GET_PROT_MASK, 0), Some(1));
        assert_eq!(ioctl(fd, SET_PROT_MASK, 3), Some(-(EINVAL as i64)));
        assert_eq!(check_mmap(fd, bytes.len() as u64, 3), Some(-(EPERM as i64)));
        assert_eq!(check_mmap(fd, bytes.len() as u64, 1), None);
        assert_eq!(ioctl(fd, SET_SIZE, 1), Some(-(EINVAL as i64)));
        let mut read = vec![0; bytes.len()];
        file.read_exact_at(&mut read, 0).unwrap();
        assert_eq!(read, bytes);
    }

    /// `MemoryIntArray`'s client: `ashmem_valid`, the size, a read-only
    /// mapping that sees the native owner's later writes, and `get`'s pin.
    #[test]
    fn native_read_only_region_shows_owner_writes() {
        use std::os::fd::AsRawFd;
        use std::os::unix::fs::FileExt;
        let file = aim_ashmem::read_only_region(b"generations").unwrap();
        file.set_len(4096).unwrap();
        let fd = file.as_raw_fd();
        let mut st = stat_of(fd).unwrap();
        assert!(as_device(&mut st));
        assert_eq!(ioctl(fd, GET_SIZE, 0), Some(4096));
        assert_eq!(check_mmap(fd, 4096, 3), Some(-(EPERM as i64)));
        assert_eq!(check_mmap(fd, 4096, 1), None);
        // SAFETY: a read-only shared mapping of the region, unmapped below.
        let base = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                4096,
                libc::PROT_READ,
                libc::MAP_SHARED,
                fd,
                0,
            )
        };
        assert_ne!(base, libc::MAP_FAILED);
        file.write_all_at(&7i32.to_le_bytes(), 8).unwrap();
        // SAFETY: inside the mapping.
        assert_eq!(unsafe { base.cast::<i32>().add(2).read_volatile() }, 7);
        assert_eq!(ioctl(fd, PIN, [0u32, 0].as_ptr() as u64), Some(NOT_PURGED));
        // SAFETY: the mapping made above.
        unsafe { libc::munmap(base, 4096) };
    }

    #[test]
    fn state_round_trips() {
        let s = State {
            prot: 5,
            mapped: true,
            unpinned: vec![(0, 1), (4, 4)],
            name: b"with\nnewline".to_vec(),
        };
        assert_eq!(State::decode(&s.encode()), Some(s));
    }

    #[test]
    fn ranges_merge_and_split() {
        let mut v = Vec::new();
        change_ranges(&mut v, 2, 3, true);
        change_ranges(&mut v, 5, 6, true);
        change_ranges(&mut v, 4, 4, true);
        assert_eq!(v, [(2, 6)]);
        change_ranges(&mut v, 4, 4, false);
        assert_eq!(v, [(2, 3), (5, 6)]);
    }

    #[test]
    fn region_ioctls() {
        assert!(open("/dev/ashmem0123-abcd", 0).is_some());
        assert!(open("/dev/ashmemx", 0).is_none());
        let fd = region();
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        // SAFETY: fstat into a local buffer.
        assert_eq!(unsafe { libc::fstat(fd, &mut st) }, 0);
        assert!(as_device(&mut st));
        assert_eq!(st.st_mode, libc::S_IFCHR | 0o666);
        let node = stat("/dev/ashmem").unwrap();
        assert_eq!(
            (node.st_mode, node.st_rdev, node.st_dev),
            (st.st_mode, st.st_rdev, st.st_dev)
        );
        assert!(stat("/dev/ashmemx").is_none());
        let name = *b"sensor queue\0";
        let mut buf = [0u8; NAME_LEN];
        assert_eq!(ioctl(fd, GET_NAME, buf.as_mut_ptr() as u64), Some(0));
        assert_eq!(&buf[..11], b"dev/ashmem\0");
        assert_eq!(ioctl(fd, SET_NAME, name.as_ptr() as u64), Some(0));
        assert_eq!(ioctl(fd, SET_SIZE, 3 * PAGE), Some(0));
        assert_eq!(ioctl(fd, GET_SIZE, 0), Some(3 * PAGE as i64));
        assert_eq!(ioctl(fd, SET_PROT_MASK, 3), Some(0));
        assert_eq!(ioctl(fd, SET_PROT_MASK, 7), Some(-(EINVAL as i64)));
        assert_eq!(ioctl(fd, GET_PROT_MASK, 0), Some(3));
        // Pinning needs a mapping; a mapping must fit and respect the mask.
        let pin_arg = [PAGE as u32, PAGE as u32];
        assert_eq!(
            ioctl(fd, UNPIN, pin_arg.as_ptr() as u64),
            Some(-(EINVAL as i64))
        );
        assert_eq!(check_mmap(fd, 4 * PAGE, 3), Some(-(EINVAL as i64)));
        assert_eq!(check_mmap(fd, PAGE, 7), Some(-(EPERM as i64)));
        assert_eq!(check_mmap(fd, 3 * PAGE, 3), None);
        assert_eq!(ioctl(fd, SET_SIZE, PAGE), Some(-(EINVAL as i64)));
        assert_eq!(ioctl(fd, UNPIN, pin_arg.as_ptr() as u64), Some(0));
        assert_eq!(
            ioctl(fd, GET_PIN_STATUS, pin_arg.as_ptr() as u64),
            Some(IS_UNPINNED)
        );
        assert_eq!(ioctl(fd, PIN, pin_arg.as_ptr() as u64), Some(NOT_PURGED));
        assert_eq!(
            ioctl(fd, GET_PIN_STATUS, [0u32, 0].as_ptr() as u64),
            Some(IS_PINNED)
        );
        assert_eq!(ioctl(fd, GET_NAME, buf.as_mut_ptr() as u64), Some(0));
        assert_eq!(&buf[..13], &name);
        // The guest's close, which drops the region's entry.
        assert_eq!(super::super::fs::close([fd as u64, 0, 0, 0, 0, 0]), 0);
    }

    #[test]
    fn another_holders_change_is_seen() {
        let fd = region();
        assert_eq!(ioctl(fd, SET_SIZE, 2 * PAGE), Some(0));
        assert_eq!(check_mmap(fd, 2 * PAGE, 3), None);
        let all = [0u32, 0];
        assert_eq!(ioctl(fd, UNPIN, all.as_ptr() as u64), Some(0));
        // Another process pins the first page: it writes the attribute.
        let mut s = load(fd);
        change_ranges(&mut s.unpinned, 0, 0, false);
        assert_eq!(store(fd, &s), 0);
        let first = [0u32, PAGE as u32];
        assert_eq!(
            ioctl(fd, GET_PIN_STATUS, first.as_ptr() as u64),
            Some(IS_PINNED)
        );
        assert_eq!(
            ioctl(fd, GET_PIN_STATUS, all.as_ptr() as u64),
            Some(IS_UNPINNED)
        );
        // The guest's close, which drops the region's entry.
        assert_eq!(super::super::fs::close([fd as u64, 0, 0, 0, 0, 0]), 0);
    }
}
