//! Anonymous ashmem regions. The trailing control pages never enter a
//! guest mapping. A process lock serializes size, protection and pin changes.
use crate::errno::{self, EINVAL, EPERM};
use crate::vfs;
use aim_ashmem::{Region, State};
use std::io;
use std::os::fd::IntoRawFd;
use std::sync::{Arc, OnceLock};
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

/// A region an fd is open on: its id, and its control pages once a request
/// has mapped them. They stay mapped until the last fd is closed.
pub struct Open {
    pub(super) id: u64,
    region: OnceLock<Region>,
}

impl Open {
    pub(super) fn new(id: u64) -> Arc<Self> {
        Arc::new(Self {
            id,
            region: OnceLock::new(),
        })
    }

    fn from_fd(fd: i32) -> Option<Arc<Self>> {
        let mut st = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstat(fd, &mut st) } != 0 {
            return None;
        }
        aim_ashmem::identity(fd, &st).map(Self::new)
    }

    /// The region, which `fd` is open on.
    pub(super) fn region(&self, fd: i32) -> io::Result<&Region> {
        if let Some(region) = self.region.get() {
            return Ok(region);
        }
        let region = Region::open(fd)?;
        Ok(self.region.get_or_init(|| region))
    }
}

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
    let file = match aim_ashmem::create() {
        Ok(f) => f,
        Err(e) => return Some(error(e)),
    };
    let fd = file.into_raw_fd();
    let Some(region) = Open::from_fd(fd) else {
        unsafe { libc::close(fd) };
        return Some(-(errno::EIO as i64));
    };
    Some(unsafe {
        super::fdtab::set_flags(fd, false, flags & O_CLOEXEC != 0);
        // Recorded once published: a region that never reached the guest
        // leaves no entry behind its closed fd.
        if let Err(error) = super::fdtab::publish_typed_guest(fd) {
            libc::close(fd);
            return Some(-(error as i64));
        }
        super::fdtab::insert(fd, super::fdtab::Kind::Ashmem(region));
        fd as i64
    })
}

fn error(e: io::Error) -> i64 {
    -(errno::from_darwin(e.raw_os_error().unwrap_or(libc::EIO)) as i64)
}

/// The device of the guest's `/dev`, which has the node.
fn node_dev() -> i32 {
    vfs::dev_root().map_or(0, |(_, device)| device)
}

/// fstat of an ashmem fd shows the device, as on Linux.
pub fn as_device(st: &mut libc::stat) {
    st.st_dev = node_dev();
    st.st_mode = libc::S_IFCHR | 0o666;
    st.st_rdev = RDEV;
    st.st_nlink = 1;
    st.st_size = 0;
    st.st_blocks = 0;
    st.st_uid = 0;
    st.st_gid = 0;
}

/// stat of the device node, which has no host file. None for other
/// paths.
pub fn stat(guest: &str) -> Option<libc::stat> {
    if !is_device(guest) {
        return None;
    }
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    as_device(&mut st);
    Some(st)
}

/// A region's fd that arrived (by fork, exec, binder or `SCM_RIGHTS`) as a
/// plain fd.
pub fn adopt(fd: i32) {
    if let Some(open) = Open::from_fd(fd) {
        super::fdtab::insert(fd, super::fdtab::Kind::Ashmem(open));
    }
}

pub(super) fn mapping_name(region: &Region) -> Option<String> {
    let name = region.state().ok()?.name;
    Some(if name.is_empty() {
        "/dev/ashmem (deleted)".into()
    } else {
        format!("/dev/ashmem/{} (deleted)", String::from_utf8_lossy(&name))
    })
}
fn access(region: &Region, f: impl FnOnce(&mut State) -> i64) -> i64 {
    region.access(|s, _| Ok(f(s))).unwrap_or_else(error)
}

pub(super) fn seek(open: &Open, fd: i32, offset: i64, whence: i32) -> i64 {
    open.region(fd)
        .and_then(|r| {
            r.access(|s, pos| {
                let base = match whence {
                    libc::SEEK_SET => 0,
                    libc::SEEK_CUR => *pos,
                    libc::SEEK_END => s.size,
                    _ => return Ok(-(EINVAL as i64)),
                };
                let Some(next) = base
                    .checked_add_signed(offset)
                    .filter(|v| *v <= i64::MAX as u64)
                else {
                    return Ok(-(EINVAL as i64));
                };
                *pos = next;
                Ok(next as i64)
            })
        })
        .unwrap_or_else(error)
}
pub(super) fn read(open: &Open, fd: i32, iov: &[libc::iovec], offset: Option<i64>) -> i64 {
    if offset.is_some_and(|v| v < 0) {
        return -(EINVAL as i64);
    }
    open.region(fd)
        .and_then(|r| {
            r.access(|s, pos| {
                let mut at = offset.map_or(*pos, |p| p as u64);
                let mut total = 0;
                'vectors: for v in iov {
                    let n = v.iov_len.min(s.size.saturating_sub(at) as usize);
                    if n == 0 {
                        continue;
                    }
                    let base = at & !(PAGE - 1);
                    let delta = (at - base) as usize;
                    let view = aim_storage::shm::View::map(fd, base, n + delta)?;
                    let mut copied = 0;
                    while copied < n {
                        let chunk = (n - copied).min(64 * 1024);
                        if let Err(e) = unsafe {
                            super::user_memory::copy_bytes(
                                view.ptr().add(delta + copied),
                                v.iov_base.cast::<u8>().wrapping_add(copied),
                                chunk,
                            )
                        } {
                            if total == 0 {
                                return Ok(-(e as i64));
                            }
                            break 'vectors;
                        }
                        copied += chunk;
                        at += chunk as u64;
                        total += chunk as i64;
                    }
                }
                if offset.is_none() {
                    *pos = at
                }
                Ok(total)
            })
        })
        .unwrap_or_else(error)
}
fn page_up(n: u64) -> u64 {
    n.div_ceil(PAGE) * PAGE
}

/// mmap of an ashmem fd: Linux's checks, and the region counts as mapped
/// (its name and size are fixed from then on). `st`, the fd's host stat,
/// becomes the regular file of the region's size that the mapping is of.
pub(super) fn before_mmap(
    open: &Open,
    fd: i32,
    st: &mut libc::stat,
    len: u64,
    prot: u64,
    off: u64,
) -> Result<(), i64> {
    let size = open
        .region(fd)
        .map(|region| {
            access(region, |s| {
                if s.size == 0 {
                    return -(EINVAL as i64);
                }
                if prot as u32 & PROT_MASK & !s.prot != 0 {
                    return -(EPERM as i64);
                }
                if off.checked_add(len).is_none_or(|end| end > page_up(s.size)) {
                    return -(EINVAL as i64);
                }
                s.mapped = true;
                s.size as i64
            })
        })
        .unwrap_or_else(error);
    if size < 0 {
        return Err(size);
    }
    st.st_size = size;
    st.st_mode = libc::S_IFREG | 0o600;
    st.st_ino = open.id;
    Ok(())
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

fn pin(region: &Region, req: u64, arg: u64) -> i64 {
    // SAFETY: guest struct ashmem_pin { u32 offset, len; }.
    let [off, len] = user_read!(arg, [u32; 2]).map(|v| v as u64);
    access(region, |s| {
        let size = s.size;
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
                if !s.unpinned.is_empty() {
                    change_ranges(&mut s.unpinned, a, b, false);
                }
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

pub fn is_request(req: u64) -> bool {
    (req >> 8) & 0xff == 0x77
}

/// ioctl on `fd` of the region; None when `req` is not an ashmem request.
pub fn ioctl(open: &Open, fd: i32, req: u64, arg: u64) -> Option<i64> {
    if !is_request(req) {
        return None;
    }
    let region = match open.region(fd) {
        Ok(region) => region,
        Err(e) => return Some(error(e)),
    };
    Some(match req {
        SET_NAME => {
            // SAFETY: guest buffer of up to ASHMEM_NAME_LEN bytes.
            let name = user_try!(crate::sys::user_memory::read_exact(arg, NAME_LEN));
            let len = name.iter().position(|&c| c == 0).unwrap_or(NAME_LEN - 1);
            access(region, |s| {
                if s.mapped {
                    return -(EINVAL as i64);
                }
                s.name = name[..len].to_vec();
                0
            })
        }
        GET_NAME => {
            let s = match region.state() {
                Ok(s) => s,
                Err(e) => return Some(error(e)),
            };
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
        SET_SIZE => access(region, |s| {
            if s.mapped {
                return -(EINVAL as i64);
            }
            s.size = arg;
            0
        }),
        GET_SIZE => access(region, |s| s.size as i64),
        SET_PROT_MASK => access(region, |s| {
            // Bits can only be removed.
            if arg as u32 & !s.prot != 0 || arg > PROT_MASK as u64 {
                return -(EINVAL as i64);
            }
            s.prot = arg as u32;
            0
        }),
        GET_PROT_MASK => access(region, |s| s.prot as i64),
        PIN | UNPIN | GET_PIN_STATUS => pin(region, req, arg),
        // Nothing is ever purged, so there is nothing to purge.
        PURGE_ALL_CACHES => 0,
        GET_FILE_ID => {
            // SAFETY: guest unsigned long.
            user_write!(arg, u64, open.id);
            0
        }
        _ => -(libc::ENOTTY as i64),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn open_of(fd: i32) -> Arc<Open> {
        match super::super::fdtab::get(fd) {
            Some(super::super::fdtab::Kind::Ashmem(open)) => open,
            _ => panic!("{fd} is no region"),
        }
    }

    fn check_mmap(fd: i32, len: u64, prot: u64) -> Option<i64> {
        let mut st = unsafe { std::mem::zeroed() };
        before_mmap(&open_of(fd), fd, &mut st, len, prot, 0).err()
    }

    fn ioctl(fd: i32, req: u64, arg: u64) -> Option<i64> {
        Some(super::super::fs::ioctl([fd as u64, req, arg, 0, 0, 0]))
    }

    fn fstat(fd: i32) -> libc::stat {
        super::super::fs::stat_fd_kernel(fd).unwrap()
    }

    /// A native owner's region as a guest gets it.
    fn received(file: std::fs::File) -> i32 {
        let fd = file.into_raw_fd();
        super::super::fdtab::publish_typed_guest(fd).unwrap();
        adopt(fd);
        fd
    }

    fn region() -> i32 {
        open("/dev/ashmem", O_CLOEXEC).unwrap() as i32
    }

    #[test]
    fn native_immutable_region_obeys_guest_ashmem_contract() {
        let bytes = vec![0x73; 65536];
        let file = aim_ashmem::immutable_blob(&bytes).unwrap();
        let fd = received(file);
        let st = fstat(fd);
        assert_eq!(st.st_mode & libc::S_IFMT, libc::S_IFCHR);
        assert_eq!(st.st_rdev, RDEV);
        assert_eq!(ioctl(fd, GET_SIZE, 0), Some(bytes.len() as i64));
        assert_eq!(ioctl(fd, GET_PROT_MASK, 0), Some(1));
        assert_eq!(ioctl(fd, SET_PROT_MASK, 3), Some(-(EINVAL as i64)));
        assert_eq!(check_mmap(fd, bytes.len() as u64, 3), Some(-(EPERM as i64)));
        assert_eq!(check_mmap(fd, bytes.len() as u64, 1), None);
        assert_eq!(ioctl(fd, SET_SIZE, 1), Some(-(EINVAL as i64)));
        let mut read = vec![0; bytes.len()];
        let view = aim_storage::shm::View::map(fd, 0, bytes.len()).unwrap();
        unsafe {
            view.ptr()
                .copy_to_nonoverlapping(read.as_mut_ptr(), bytes.len());
        }
        assert_eq!(read, bytes);
    }

    /// `MemoryIntArray`'s client: `ashmem_valid`, the size, a read-only
    /// mapping that sees the native owner's later writes, and `get`'s pin.
    #[test]
    fn native_read_only_region_shows_owner_writes() {
        let file = aim_ashmem::read_only_region(b"generations", 4096).unwrap();

        let fd = received(file);
        let st = fstat(fd);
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
        let owner = aim_storage::shm::View::map(fd, 0, 4096).unwrap();
        unsafe { owner.ptr().cast::<i32>().add(2).write_volatile(7) };
        // SAFETY: inside the mapping.
        assert_eq!(unsafe { base.cast::<i32>().add(2).read_volatile() }, 7);
        let all = [0u32, 0];
        for _ in 0..2 {
            assert_eq!(ioctl(fd, PIN, all.as_ptr() as u64), Some(NOT_PURGED));
        }
        // The trailer and spare capacity are outside the logical region.
        let outside = [PAGE as u32, PAGE as u32];
        assert_eq!(
            ioctl(fd, PIN, outside.as_ptr() as u64),
            Some(-(EINVAL as i64))
        );
        // SAFETY: the mapping made above.
        unsafe { libc::munmap(base, 4096) };
    }

    #[test]
    fn state_round_trips() {
        let s = State {
            size: 4096,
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
        let st = fstat(fd);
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
        // Another process's: its own mapping of the control pages.
        let other = Region::open(fd).unwrap();
        access(&other, |s| {
            change_ranges(&mut s.unpinned, 0, 0, false);
            0
        });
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

    #[test]
    fn control_pages_live_as_long_as_an_fd() {
        // Alone in a process: another test may reuse the closed fd.
        if super::super::fdtab::isolated_kernel_test(
            "sys::ashmem::tests::control_pages_live_as_long_as_an_fd",
        ) {
            return;
        }
        let fd = region();
        assert_eq!(ioctl(fd, SET_SIZE, PAGE), Some(0));
        let open = Arc::downgrade(&open_of(fd));
        let dup = super::super::fs::dup([fd as u64, 0, 0, 0, 0, 0]);
        assert!(dup >= 0, "{dup}");
        assert_eq!(super::super::fs::close([fd as u64, 0, 0, 0, 0, 0]), 0);
        assert_eq!(ioctl(dup as i32, GET_SIZE, 0), Some(PAGE as i64));
        assert!(open.upgrade().is_some());
        assert_eq!(super::super::fs::close([dup as u64, 0, 0, 0, 0, 0]), 0);
        assert!(open.upgrade().is_none());
        assert_eq!(ioctl(dup as i32, GET_SIZE, 0), Some(-(errno::EBADF as i64)));
    }
}
