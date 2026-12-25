//! `madvise`, `mincore`, `msync` and memory locks.

use super::map::mmap_guest;
use super::protect::{
    MADV_DOFORK, MADV_DONTFORK, MADV_DONTNEED, MADV_FREE, MADV_KEEPONFORK, MADV_REMOVE,
    MADV_WILLNEED, MADV_WIPEONFORK, region_file, unmap,
};
use super::*;

/// Fresh anonymous memory anywhere in the guest range.
pub(in crate::sys) fn allocate(len: u64) -> Result<u64, i64> {
    arena::map_anon(len, libc::PROT_READ | libc::PROT_WRITE)
}

/// Linux MADV_DONTNEED on private memory must read back zeros (anonymous)
/// or the file's contents (file-backed); Darwin's does not guarantee it.
/// Replace populated private, non-executable pieces with fresh memory of
/// the same protection. Shared mappings keep their contents, as on Linux.
/// Returns how much of the range is mapped.
pub(super) fn discard_private(addr: u64, len: u64) -> Result<u64, i64> {
    let mut mapped = 0;
    for (r, backed) in vmmap::outlines(addr, addr + len) {
        mapped += r.end - r.start;
        let prot = r.prot as i32 & (libc::PROT_READ | libc::PROT_WRITE | libc::PROT_EXEC);
        if r.shared || prot & libc::PROT_EXEC != 0 || prot == 0 {
            continue;
        }
        let (lo, n) = (r.start, r.end - r.start);
        let file = backed
            .then(|| vmmap::regions(lo, r.end).next())
            .flatten()
            .and_then(|r| Some((r.file?.0, r.offset)));
        let fresh = match &file {
            Some((path, offset)) => {
                let Ok(c) = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()) else {
                    continue;
                };
                // SAFETY: reopening the region's own backing file.
                let fd = unsafe { libc::open(c.as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC) };
                if fd < 0 {
                    continue;
                }
                // A fork child's copy reports offset 0 (`copies`).
                let offset = copies::offset(lo).unwrap_or(*offset);
                let m = host_mmap(
                    lo,
                    n,
                    prot,
                    libc::MAP_FIXED | libc::MAP_PRIVATE,
                    fd,
                    offset as i64,
                );
                // SAFETY: our temporary fd.
                unsafe { libc::close(fd) };
                m
            }
            // MADV_ZERO leaves resident pages allocated. Only ask Darwin
            // to zero an empty, writable private region. The kernel also
            // checks for submaps and copy-on-write objects. A failed
            // advisory request falls back to replacing the mapping.
            None if prot & libc::PROT_WRITE != 0
                && r.empty
                // SAFETY: the mapped, page-aligned portion of the guest range.
                && unsafe { libc::madvise(lo as *mut _, n as usize, libc::MADV_ZERO) } == 0 =>
            {
                Ok(lo)
            }
            None => host_mmap(
                lo,
                n,
                prot,
                libc::MAP_FIXED | libc::MAP_PRIVATE | libc::MAP_ANON,
                -1,
                0,
            ),
        };
        fresh?;
        if file.is_none() {
            refill_copy(lo, n, prot)?;
        }
    }
    Ok(mapped)
}

/// `MADV_DONTFORK`, `MADV_DOFORK`, `MADV_WIPEONFORK` and `MADV_KEEPONFORK`,
/// for [`at_fork`].
fn advise_fork(addr: u64, len: u64, advice: u64) -> i64 {
    let mut mapped = 0;
    for vma in crate::sys::procfs::vmas_in(addr, addr + len) {
        let (lo, hi) = (vma.region.start, vma.region.end);
        // Only private anonymous memory can be wiped.
        if advice == MADV_WIPEONFORK && (vma.file || vma.shmem || vma.region.shared) {
            return -(EINVAL as i64);
        }
        vma_attrs::with(|attrs| match advice {
            MADV_DONTFORK => attrs.not_copied.set(lo, hi, Some(())),
            MADV_DOFORK => attrs.not_copied.set(lo, hi, None),
            MADV_WIPEONFORK => attrs.wiped.set(lo, hi, Some(())),
            _ => attrs.wiped.set(lo, hi, None),
        });
        mapped += hi - lo;
    }
    whole(mapped, len)
}

/// `dup_mmap` in a new process, which has a copy of all of its parent's
/// memory, before anything of the guest's runs in it: `VM_DONTCOPY` ranges
/// are not there, `VM_WIPEONFORK` ones read zeros.
pub(in crate::sys) fn at_fork() -> Result<(), errno::Errno> {
    let all = (arena::LO, arena::HI);
    let (not_copied, wiped) = vma_attrs::with(|attrs| {
        (
            attrs.not_copied.within(all.0, all.1),
            attrs.wiped.within(all.0, all.1),
        )
    });
    let checked = |result: i64| {
        if result < 0 {
            Err(-result as i32)
        } else {
            Ok(())
        }
    };
    for (lo, hi, ()) in not_copied {
        checked(unmap(lo, hi - lo))?;
    }
    for (lo, hi, ()) in wiped {
        let regions: Vec<_> = vmmap::infos(lo, hi).collect();
        for r in regions {
            let flags = MAP_FIXED | MAP_PRIVATE | MAP_ANONYMOUS;
            let prot = r.prot as u64 & (PROT_READ | PROT_WRITE | PROT_EXEC);
            let fresh = [r.start, r.end - r.start, prot, flags, u64::MAX, 0];
            checked(mmap_guest(fresh, |_| {}))?;
        }
    }
    Ok(())
}

/// The answer to advice for `len` bytes of which `mapped` are: a hole does
/// not stop the advice for what follows it, but is ENOMEM.
fn whole(mapped: u64, len: u64) -> i64 {
    if mapped == len { 0 } else { -(ENOMEM as i64) }
}

/// Reload the file contents of copied pages in fresh `[lo, lo+n)`.
fn refill_copy(lo: u64, n: u64, prot: i32) -> Result<(), i64> {
    for (cur, copy) in copies::pieces(lo, lo + n) {
        let end = copy.end;
        let path = std::ffi::CString::new(copy.host.as_os_str().as_bytes())
            .map_err(|_| -(errno::EINVAL as i64))?;
        let source = crate::sys::verified_source::VerifiedSource::open(&path, false)
            .map_err(|error| -(error as i64))?;
        let bytes = source
            .read_exact_vec(copy.offset, (end - cur) as usize)
            .map_err(|error| -(error as i64))?;
        if prot & libc::PROT_WRITE == 0
            && host_mprotect(cur, end - cur, prot | libc::PROT_WRITE) < 0
        {
            return Err(-(errno::last() as i64));
        }
        unsafe {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), cur as *mut u8, bytes.len());
        }
        if prot & libc::PROT_WRITE == 0 && host_mprotect(cur, end - cur, prot) < 0 {
            return Err(-(errno::last() as i64));
        }
    }
    Ok(())
}

/// `madvise_willneed`: start reading what the range maps and return.
/// Darwin's MADV_WILLNEED waits for the disk; its F_RDADVISE does not.
fn read_ahead(addr: u64, len: u64) -> i64 {
    let end = addr + len;
    if resident(addr, end) {
        return 0;
    }
    let mut mapped = 0;
    for (r, backed) in vmmap::outlines(addr, end) {
        let n = r.end - r.start;
        mapped += n;
        // A fork child's copy reports offset 0 (`copies`).
        let offset = copies::offset(r.start).unwrap_or(r.offset);
        let advised = backed
            && region_file(r.start).is_some_and(|file| advise_file(&file, offset, n).is_ok());
        if !advised {
            // Not a file, or one without a name.
            // SAFETY: advisory access to a mapped guest range.
            unsafe { libc::madvise(r.start as *mut _, n as usize, libc::MADV_WILLNEED) };
        }
    }
    whole(mapped, len)
}

/// Whether every page of the range is in memory.
pub(super) fn resident(lo: u64, hi: u64) -> bool {
    const PAGES: usize = 256;
    let mut state = [0u8; PAGES];
    (lo..hi).step_by(PAGES * PAGE as usize).all(|at| {
        let n = (hi - at).min(PAGES as u64 * PAGE);
        let state = &mut state[..(n / PAGE) as usize];
        // SAFETY: one byte for each page of the range.
        let asked = unsafe { libc::mincore(at as *const _, n as usize, state.as_mut_ptr().cast()) };
        asked == 0 && state.iter().all(|page| page & 1 != 0)
    })
}

/// Start reading `len` bytes of the file at `host`.
fn advise_file(host: &CStr, offset: u64, len: u64) -> std::io::Result<()> {
    let file = aim_storage::private_fd::PrivateFd::allocate(|| {
        let fd = unsafe { libc::open(host.as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC) };
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: just opened.
        Ok(unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) })
    })?;
    advise(file.as_raw_fd(), offset, len)
}

/// Start reading `len` bytes of the regular file `fd`.
pub(in crate::sys) fn advise(fd: i32, offset: u64, len: u64) -> std::io::Result<()> {
    let mut done = 0;
    while done < len {
        let count = (len - done).min(1 << 30);
        let advice = libc::radvisory {
            ra_offset: (offset + done) as i64,
            ra_count: count as i32,
        };
        // SAFETY: fd is live and Darwin copies the range during fcntl.
        if unsafe { libc::fcntl(fd, libc::F_RDADVISE, &advice) } < 0 {
            return Err(std::io::Error::last_os_error());
        }
        done += count;
    }
    Ok(())
}

pub fn madvise(mut a: [u64; 6]) -> i64 {
    a[0] = untagged_addr(a[0]);
    let Some(len) = a[1].checked_add(PAGE - 1).map(|n| n & !(PAGE - 1)) else {
        return -(EINVAL as i64);
    };
    if a[0].checked_add(len).is_none() {
        return -(EINVAL as i64);
    }
    let _epoch = crate::sys::verity_pager::mutation();
    let _mapping = crate::sys::memfd::mapping_change();
    if crate::sys::verity_pager::failed_range(a[0], len) {
        return -(errno::EIO as i64);
    }
    let (addr, advice) = (a[0], a[2]);
    crate::sys::verity_pager::wait_pending(addr, len);
    if addr & (PAGE - 1) != 0 {
        return -(EINVAL as i64);
    }
    match advice {
        MADV_WILLNEED => read_ahead(addr, len),
        MADV_DONTNEED | MADV_REMOVE => {
            let ranges = crate::sys::verity_pager::covered(addr, len);
            let mut mapped = 0;
            let mut cursor = addr;
            for &(lo, hi) in ranges.iter().chain(&[(addr + len, addr + len)]) {
                if cursor < lo {
                    mapped += match discard_private(cursor, lo - cursor) {
                        Ok(mapped) => mapped,
                        Err(error) => return error,
                    };
                }
                mapped += hi - lo;
                cursor = hi;
            }
            if ranges.is_empty() {
                return whole(mapped, len);
            }
            crate::sys::verity_pager::discard_range(addr, len)
                .map(|_| whole(mapped, len))
                .unwrap_or_else(|error| {
                    -(errno::from_darwin(error.raw_os_error().unwrap_or(libc::EIO)) as i64)
                })
        }
        MADV_FREE => {
            if !arena::touches_darwin(addr, len) {
                // SAFETY: advisory only.
                unsafe { libc::madvise(addr as *mut _, len as usize, libc::MADV_FREE) };
            }
            whole(mapped(addr, len), len)
        }
        MADV_DONTFORK | MADV_DOFORK | MADV_WIPEONFORK | MADV_KEEPONFORK => {
            advise_fork(addr, len, advice)
        }
        // Hints: MADV_NORMAL..=MADV_SEQUENTIAL, MADV_MERGEABLE..=MADV_DODUMP and
        // MADV_COLD..=MADV_COLLAPSE.
        0..=2 | 12..=17 | 20..=25 => whole(mapped(addr, len), len),
        _ => -(EINVAL as i64),
    }
}

pub(super) const MREMAP_MAYMOVE: u64 = 1;

pub(super) const MREMAP_FIXED: u64 = 2;

pub(super) const MREMAP_DONTUNMAP: u64 = 4;

/// How much of the range is mapped.
fn mapped(addr: u64, len: u64) -> u64 {
    vmmap::infos(addr, addr + len)
        .map(|r| r.end - r.start)
        .sum()
}

pub fn mincore(a: [u64; 6]) -> i64 {
    let (addr, len, vec) = (
        untagged_addr(a[0]),
        page_up(a[1]),
        crate::sys::user_memory::user_addr(a[2]),
    );
    if addr & (PAGE - 1) != 0 {
        return -(EINVAL as i64);
    }
    if mapped(addr, len) != len {
        return -(ENOMEM as i64);
    }
    // SAFETY: guest vector of len/PAGE bytes.
    let r = unsafe { libc::mincore(addr as *const _, len as usize, vec as *mut libc::c_char) };
    if r < 0 {
        return -(errno::last() as i64);
    }
    for i in 0..(len / PAGE) as usize {
        // SAFETY: inside the guest vector; Linux reports only residency.
        let byte = user_read!(vec + i as u64, u8);
        user_write!(vec + i as u64, u8, byte & 1);
    }
    0
}

pub fn msync(a: [u64; 6]) -> i64 {
    const MS_ASYNC: u64 = 1;
    const MS_INVALIDATE: u64 = 2;
    const MS_SYNC: u64 = 4;
    let (addr, len, flags) = (untagged_addr(a[0]), a[1], a[2]);
    if addr & (PAGE - 1) != 0
        || flags & !(MS_ASYNC | MS_INVALIDATE | MS_SYNC) != 0
        || flags & (MS_ASYNC | MS_SYNC) == (MS_ASYNC | MS_SYNC)
    {
        return -(EINVAL as i64);
    }
    if window::touches_reserved(addr, addr + page_up(len)) {
        return -(ENOMEM as i64);
    }
    let mut h = 0;
    if flags & MS_ASYNC != 0 {
        h |= libc::MS_ASYNC;
    }
    if flags & MS_SYNC != 0 {
        h |= libc::MS_SYNC;
    }
    if flags & MS_INVALIDATE != 0 {
        h |= libc::MS_INVALIDATE;
    }
    // SAFETY: guest range.
    let result =
        errno::check(unsafe { libc::msync(addr as *mut _, page_up(len) as usize, h) } as i64);
    if result < 0 {
        return result;
    }
    let flushed = if flags & MS_SYNC != 0 {
        crate::sys::fuse_cache::flush_range(addr, page_up(len))
    } else {
        crate::sys::fuse_cache::schedule_range(addr, page_up(len))
    };
    match flushed {
        Ok(()) => 0,
        Err(error) => -(error as i64),
    }
}

pub fn mlock(nr: u64, a: [u64; 6]) -> i64 {
    let privileged = crate::sys::cred::capable(crate::sys::cred::CAP_IPC_LOCK);
    let limit = match crate::sys::cred::own_rlimit(8, None, false) {
        Ok(l) => l[0],
        Err(e) => return e,
    };
    if nr != 229 && limit == 0 && !privileged {
        return -(errno::EPERM as i64);
    }
    // Linux accepts unaligned addresses and charges every touched page.
    let start = untagged_addr(a[0]);
    let addr = start & !(PAGE - 1);
    let Some(end) = start
        .checked_add(a[1])
        .and_then(|n| n.checked_add(PAGE - 1))
        .map(|n| n & !(PAGE - 1))
    else {
        return -(EINVAL as i64);
    };
    if addr == end {
        return 0;
    }
    static LOCK: Mutex<()> = Mutex::new(());
    let _lock = LOCK.lock().unwrap();
    let mut cursor = addr;
    let mut already_locked = 0;
    let mut unwired = Vec::new();
    for r in vmmap::regions(addr, end) {
        if r.start != cursor {
            return -(ENOMEM as i64);
        }
        // Linux cannot populate it; Darwin would wire it all the same.
        if nr != 229 && r.prot == 0 {
            return -(ENOMEM as i64);
        }
        if r.usage.wired {
            already_locked += r.end - r.start;
        } else {
            unwired.push((r.start, r.end - r.start));
        }
        cursor = r.end;
    }
    if cursor != end {
        return -(ENOMEM as i64);
    }
    if nr != 229 && !privileged && limit != u64::MAX {
        let locked: u64 = vmmap::regions(0, u64::MAX)
            .filter(|r| r.usage.wired)
            .map(|r| r.end - r.start)
            .sum();
        if locked + (end - addr - already_locked) > limit / PAGE * PAGE {
            return -(ENOMEM as i64);
        }
    }
    // SAFETY: mapped page-aligned range. Darwin performs real wiring; a host
    // resource failure is returned, never replaced by a successful pin.
    if nr == 229 {
        return errno::check(
            unsafe { libc::munlock(addr as *const _, (end - addr) as usize) } as i64,
        );
    }
    // Darwin's user wiring nests; Linux mlock does not. Wire only new pages.
    for (i, &(start, len)) in unwired.iter().enumerate() {
        if let Err(error) = wire(start, len) {
            for &(start, len) in &unwired[..i] {
                unsafe {
                    libc::munlock(start as *const _, len as usize);
                }
            }
            return -(error as i64);
        }
    }
    0
}

// Darwin faults pages in synchronously while wiring. For large entries
// overlap two disjoint ranges, keeping the caller's mlock lock throughout.
pub(super) fn wire(start: u64, len: u64) -> Result<(), i32> {
    let pin = |addr: u64, size: u64| {
        // SAFETY: Darwin validates the range and reports unmapped pages.
        if unsafe { libc::mlock(addr as *const _, size as usize) } < 0 {
            Err(errno::last())
        } else {
            Ok(())
        }
    };
    if len < 16 * 1024 * 1024 {
        return pin(start, len);
    }
    let left = (len / 2) & !(PAGE - 1);
    let mid = start + left;
    std::thread::scope(|scope| {
        let Ok(worker) = std::thread::Builder::new().spawn_scoped(scope, || pin(mid, len - left))
        else {
            return pin(start, len);
        };
        let first = pin(start, left);
        let second = worker.join().expect("mlock worker");
        // Roll back only the half that this call successfully wired.
        let (addr, size, error) = match (first, second) {
            (Ok(()), Ok(())) => return Ok(()),
            (Err(e), Err(_)) => return Err(e),
            (Ok(()), Err(e)) => (start, left, e),
            (Err(e), Ok(())) => (mid, len - left, e),
        };
        // SAFETY: this half was previously unwired and pin succeeded.
        unsafe { libc::munlock(addr as *const _, size as usize) };
        Err(error)
    })
}

pub(super) const MEMBARRIER_CMD_QUERY: u64 = 0;

pub(super) const MEMBARRIER_CMD_PRIVATE_EXPEDITED: u64 = 1 << 3;

pub(super) const MEMBARRIER_CMD_REGISTER_PRIVATE_EXPEDITED: u64 = 1 << 4;

pub(super) const MEMBARRIER_CMD_PRIVATE_EXPEDITED_SYNC_CORE: u64 = 1 << 5;

pub(super) const MEMBARRIER_CMD_REGISTER_PRIVATE_EXPEDITED_SYNC_CORE: u64 = 1 << 6;
