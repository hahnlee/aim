//! Walking this process's VM map, for `/proc/self/maps` and `smaps`,
//! madvise and memfd views.

use crate::cache::FileStat;
use crate::patch::vm;
use aim_storage::kernfs::KernelMappings;
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;

const PROC_PIDREGIONINFO: i32 = 7;
const PROC_PIDREGIONPATHINFO: i32 = 8;
const VM_INHERIT_SHARE: u32 = 0;

/// `struct proc_regioninfo` (sys/proc_info.h).
#[repr(C)]
struct ProcRegionInfo {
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

#[repr(C)]
struct ProcRegionWithPathInfo {
    info: ProcRegionInfo,
    vip: libc::vnode_info_path,
}

pub struct Region {
    pub start: u64,
    pub end: u64,
    /// Darwin VM_PROT bits (read 1, write 2, execute 4).
    pub prot: u32,
    /// Mapped shared (inherited as shared by fork children).
    pub shared: bool,
    /// File offset of `start`, for file-backed regions.
    pub offset: u64,
    /// The backing file, if any: host path and identity from the same VM query.
    pub file: Option<(PathBuf, FileStat)>,
    /// Whether the file has no name any more.
    pub deleted: bool,
    /// Darwin's page counts of the whole entry, which clipping keeps.
    pub usage: Usage,
}

/// What Darwin counts of a VM map entry's pages (`proc_regioninfo`: the
/// extended walk of `vm_map_region_walk` over the entry's pages and the
/// top walk of its objects), in pages of the map.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Usage {
    /// Maximum Darwin VM_PROT bits.
    pub max_prot: u32,
    /// `mlock`ed (wired by the user).
    pub wired: bool,
    pub resident: u64,
    /// Resident and modified.
    pub dirtied: u64,
    /// In the compressor.
    pub swapped_out: u64,
    /// Found in a shadow object no other entry references any more.
    pub shared_now_private: u64,
    /// Resident in the top object, when only this entry references it.
    pub private_resident: u64,
    /// `SM_*`.
    pub share_mode: u32,
    /// References to the entry's objects.
    pub ref_count: u32,
}

impl Usage {
    /// The part of an entry's counts `part` of its `whole` pages hold, in
    /// proportion: Darwin does not count by address within an entry.
    pub fn share(&self, part: u64, whole: u64) -> Usage {
        let of = |n: u64| (n * part).checked_div(whole).unwrap_or(0);
        Usage {
            resident: of(self.resident),
            dirtied: of(self.dirtied),
            swapped_out: of(self.swapped_out),
            shared_now_private: of(self.shared_now_private),
            private_resident: of(self.private_resident),
            ..*self
        }
    }

    /// The counts of two adjacent entries reported as one, with the
    /// first's sharing.
    pub fn merge(&mut self, n: &Usage) {
        self.resident += n.resident;
        self.dirtied += n.dirtied;
        self.swapped_out += n.swapped_out;
        self.shared_now_private += n.shared_now_private;
        self.private_resident += n.private_resident;
        self.wired |= n.wired;
    }
}

/// Darwin mapping metadata for protection checks and fork snapshots.
pub struct Info {
    pub start: u64,
    pub end: u64,
    /// Darwin VM_PROT bits, current and maximum.
    pub prot: u32,
    pub max_prot: u32,
    /// Inherited as shared by fork children (MAP_SHARED and the like).
    pub shared: bool,
    /// No memory behind it yet (`SM_EMPTY`): never touched.
    pub empty: bool,
    pub tag: u32,
    /// Offset of `start` in the memory behind it: a file's, for its mapping.
    pub offset: u64,
}

pub const SM_COW: u32 = 1;
pub const SM_PRIVATE: u32 = 2;
pub const SM_EMPTY: u32 = 3;
pub const SM_LARGE_PAGE: u32 = 8;

/// The entry containing `addr`, or the next one above it (no path lookup).
pub fn info_at(addr: u64) -> Option<Info> {
    let mut r: ProcRegionInfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<ProcRegionInfo>() as i32;
    // SAFETY: proc_pidinfo writes at most `size` bytes into r.
    let n = unsafe {
        libc::proc_pidinfo(
            libc::getpid(),
            PROC_PIDREGIONINFO,
            addr,
            (&mut r as *mut ProcRegionInfo).cast(),
            size,
        )
    };
    (n >= size).then(|| Info {
        start: r.address,
        end: r.address + r.size,
        prot: r.protection,
        max_prot: r.max_protection,
        shared: r.inheritance == VM_INHERIT_SHARE,
        empty: r.share_mode == SM_EMPTY && r.pages_resident == 0 && r.pages_swapped_out == 0,
        tag: r.user_tag,
        offset: r.offset,
    })
}

/// `struct vm_region_submap_short_info_64` (mach/vm_region.h).
#[repr(C, packed(4))]
struct SubmapShortInfo {
    protection: u32,
    max_protection: u32,
    inheritance: u32,
    offset: u64,
    user_tag: u32,
    ref_count: u32,
    shadow_depth: u16,
    external_pager: u8,
    share_mode: u8,
    is_submap: i32,
    behavior: i32,
    object_id: u32,
    user_wired_count: u16,
    flags: u16,
}

/// `info_at`, and whether the entry's memory ends in a pager's object (a
/// file or shared memory), without counting the entry's pages. The counting
/// queries take time in proportion to the resident pages of the whole
/// entry, tens of microseconds in a populated heap.
fn outline_at(addr: u64) -> Option<(Info, bool)> {
    let (mut start, mut size) = (addr, 0u64);
    // Deeper than any submap nests, so the entry is never a submap.
    let mut depth = u32::MAX;
    let mut r: SubmapShortInfo = unsafe { std::mem::zeroed() };
    let mut count = (std::mem::size_of::<SubmapShortInfo>() / 4) as u32;
    // SAFETY: the kernel writes at most `count` ints into r.
    let kr = unsafe {
        vm::mach_vm_region_recurse(
            vm::task(),
            &mut start,
            &mut size,
            &mut depth,
            (&mut r as *mut SubmapShortInfo).cast(),
            &mut count,
        )
    };
    (kr == 0).then(|| {
        let info = Info {
            start,
            end: start + size,
            prot: r.protection,
            max_prot: r.max_protection,
            shared: r.inheritance == VM_INHERIT_SHARE,
            empty: u32::from(r.share_mode) == SM_EMPTY,
            tag: r.user_tag,
            offset: r.offset,
        };
        (info, r.external_pager != 0)
    })
}

fn entry_info(addr: u64) -> Option<ProcRegionWithPathInfo> {
    let mut r: ProcRegionWithPathInfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<ProcRegionWithPathInfo>() as i32;
    // SAFETY: proc_pidinfo writes at most `size` bytes into r.
    let n = unsafe {
        libc::proc_pidinfo(
            libc::getpid(),
            PROC_PIDREGIONPATHINFO,
            addr,
            (&mut r as *mut ProcRegionWithPathInfo).cast(),
            size,
        )
    };
    (n >= size).then_some(r)
}

/// Whether the entry at `start` is not mapped as far as the guest can tell:
/// reserved pages of the heap reference window, or Darwin's own reservations.
fn hidden(tag: u32, start: u64) -> bool {
    tag == super::window::TAG || super::arena::DARWIN.contains(&start)
}

/// The region containing `addr`, or the next one above it that is not
/// [`hidden`].
pub fn region_at(addr: u64) -> Option<Region> {
    let mut at = addr;
    let r = loop {
        let r = entry_info(at)?;
        if !hidden(r.info.user_tag, r.info.address) {
            break r;
        }
        at = r.info.address + r.info.size;
    };
    // SAFETY: vip_path is 32x32 c_chars, NUL-terminated by the kernel.
    let raw: &[u8; 1024] = unsafe { &*(r.vip.vip_path.as_ptr() as *const [u8; 1024]) };
    let len = raw.iter().position(|&c| c == 0).unwrap_or(0);
    let file = (len > 0).then(|| {
        let st = &r.vip.vip_vi.vi_stat;
        (
            PathBuf::from(OsStr::from_bytes(&raw[..len])),
            FileStat {
                dev: st.vst_dev as u32 as u64,
                ino: st.vst_ino,
                size: st.vst_size as u64,
                mtime_s: st.vst_mtime,
                mtime_ns: st.vst_mtimensec,
            },
        )
    });
    Some(Region {
        start: r.info.address,
        end: r.info.address + r.info.size,
        prot: r.info.protection,
        shared: r.info.inheritance == VM_INHERIT_SHARE,
        offset: r.info.offset,
        file,
        deleted: len > 0 && r.vip.vip_vi.vi_stat.vst_nlink == 0,
        usage: Usage {
            max_prot: r.info.max_protection,
            wired: r.info.user_wired_count > 0,
            resident: r.info.pages_resident.into(),
            dirtied: r.info.pages_dirtied.into(),
            swapped_out: r.info.pages_swapped_out.into(),
            shared_now_private: r.info.pages_shared_now_private.into(),
            private_resident: r.info.private_pages_resident.into(),
            share_mode: r.info.share_mode,
            ref_count: r.info.ref_count,
        },
    })
}

/// Like `regions`, without asking Darwin for vnode paths and metadata.
pub fn infos(lo: u64, hi: u64) -> impl Iterator<Item = Info> {
    clipped(lo, hi, |at| Some((info_at(at)?, ()))).map(|(i, ())| i)
}

/// `infos` through [`outline_at`].
pub fn outlines(lo: u64, hi: u64) -> impl Iterator<Item = (Info, bool)> {
    clipped(lo, hi, outline_at)
}

fn clipped<T>(
    lo: u64,
    hi: u64,
    entry_at: impl Fn(u64) -> Option<(Info, T)>,
) -> impl Iterator<Item = (Info, T)> {
    let mut cur = lo;
    std::iter::from_fn(move || {
        while cur < hi {
            let (mut i, more) = entry_at(cur)?;
            if i.start >= hi || i.end <= cur {
                break;
            }
            i.offset += cur.saturating_sub(i.start);
            i.start = i.start.max(cur);
            i.end = i.end.min(hi);
            cur = i.end;
            if !hidden(i.tag, i.start) {
                return Some((i, more));
            }
        }
        None
    })
}

/// `regions` without the runtime's `kernel` tables. Darwin takes
/// milliseconds to count the pages of one, whose reservation spans GiBs,
/// so the walk steps over them instead of asking.
pub fn guest_regions(lo: u64, hi: u64, kernel: &KernelMappings) -> impl Iterator<Item = Region> {
    let mut cur = lo;
    std::iter::from_fn(move || {
        while let Some((start, end)) = kernel.above(cur) {
            // The page counts come with the next mapping above `cur` too.
            if cur < start && vm::region(cur).is_some_and(|r| r.0 < start) {
                break;
            }
            cur = end;
        }
        let r = regions(cur, hi).next()?;
        cur = r.end;
        Some(r)
    })
}

/// Regions overlapping `[lo, hi)`, clipped to it.
pub fn regions(lo: u64, hi: u64) -> impl Iterator<Item = Region> {
    let mut cur = lo;
    std::iter::from_fn(move || {
        if cur >= hi {
            return None;
        }
        let mut r = region_at(cur)?;
        if r.start >= hi {
            return None;
        }
        if r.start < cur {
            if r.file.is_some() {
                r.offset += cur - r.start;
            }
            r.start = cur;
        }
        r.end = r.end.min(hi);
        cur = r.end;
        Some(r)
    })
}

#[test]
fn mapped_file_identity_matches_the_translation_key() {
    use std::os::fd::AsRawFd;

    let file = std::fs::File::open(std::env::current_exe().unwrap()).unwrap();
    let fd = file.as_raw_fd();
    let (expected, _) = FileStat::of_fd(fd).unwrap();
    let len = super::mem::PAGE as usize;
    // SAFETY: map one page of the open executable without write access.
    let p = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            len,
            libc::PROT_READ,
            libc::MAP_PRIVATE,
            fd,
            0,
        )
    };
    assert_ne!(p, libc::MAP_FAILED);
    let region = region_at(p as u64).unwrap();
    let (lo, hi) = (p as u64 + 1, p as u64 + len as u64 - 1);
    let mut entries = infos(lo, hi);
    let info = entries.next().unwrap();
    assert!(entries.next().is_none());
    assert_eq!((info.start, info.end), (lo, hi));
    assert_eq!(info.prot, region.prot);
    assert_eq!(info.max_prot, region.usage.max_prot);
    assert_eq!(info.shared, region.shared);
    // SAFETY: release only the mapping made above.
    assert_eq!(unsafe { libc::munmap(p, len) }, 0);
    assert_eq!(region.file.unwrap().1, expected);
}

#[test]
fn outlines_agree_with_the_counting_queries() {
    use std::os::fd::AsRawFd;

    let file = std::fs::File::open(std::env::current_exe().unwrap()).unwrap();
    let len = super::mem::PAGE as usize;
    let map = |prot, flags, fd| {
        // SAFETY: a fresh mapping where Darwin likes.
        let p = unsafe { libc::mmap(std::ptr::null_mut(), len, prot, flags, fd, 0) };
        assert_ne!(p, libc::MAP_FAILED);
        p
    };
    let rw = libc::PROT_READ | libc::PROT_WRITE;
    let anon = libc::MAP_ANON | libc::MAP_PRIVATE;
    let fd = file.as_raw_fd();
    // (mapping, write to it, file-backed)
    for (p, write, backed) in [
        (map(rw, anon, -1), false, false),
        (map(rw, anon, -1), true, false),
        (map(rw, libc::MAP_PRIVATE, fd), false, true),
        (map(rw, libc::MAP_PRIVATE, fd), true, true),
        (map(libc::PROT_READ, libc::MAP_SHARED, fd), false, true),
    ] {
        if write {
            // SAFETY: the writable mapping made above.
            unsafe { p.cast::<u8>().write_volatile(1) };
        }
        let (lo, hi) = (p as u64, p as u64 + len as u64);
        let mut entries = outlines(lo, hi);
        let (outline, file) = entries.next().unwrap();
        assert!(entries.next().is_none());
        let info = info_at(lo).unwrap();
        assert_eq!((outline.start, outline.end), (lo, hi));
        assert_eq!(
            (outline.prot, outline.max_prot, outline.shared, outline.tag),
            (info.prot, info.max_prot, info.shared, info.tag)
        );
        assert_eq!(outline.empty, info.empty);
        assert_eq!(file, backed);
        assert_eq!(file, region_at(lo).unwrap().file.is_some());
        // SAFETY: release only the mapping made above.
        assert_eq!(unsafe { libc::munmap(p, len) }, 0);
    }
}
