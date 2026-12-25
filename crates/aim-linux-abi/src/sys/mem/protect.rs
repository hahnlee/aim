//! `munmap` and `mprotect`.

use super::heap::brk_heap;
use super::*;

// arm64 untagged_addr preserves upper-range addresses. Only apply it
// to VM operations accepting tags, never to mmap placement hints.
pub(in crate::sys) fn untagged_addr(addr: u64) -> u64 {
    if addr & (1 << 55) == 0 {
        addr & ((1 << 56) - 1)
    } else {
        addr
    }
}

/// The syscall stub keeps x16, x17 and x30 in the 32 bytes below the guest
/// sp until the syscall returns. bionic's `_exit_with_stack_teardown` unmaps
/// the calling thread's own stack and then calls `exit`, so an munmap that
/// covers that frame is deferred to thread exit (ADR 0012, "Platform probes").
pub fn munmap(ctx: &GuestContext, a: [u64; 6]) -> i64 {
    let _epoch = crate::sys::verity_pager::mutation();
    let _mapping = crate::sys::memfd::mapping_change();
    let (addr, len) = (untagged_addr(a[0]), page_up(a[1]));
    crate::sys::verity_pager::wait_pending(addr, len);
    if addr & (PAGE - 1) != 0 {
        return -(EINVAL as i64);
    }
    let frame_lo = ctx.sp.saturating_sub(32);
    if len > 0 && frame_lo < addr.saturating_add(len) && ctx.sp > addr {
        DEFERRED_UNMAPS.with(|d| d.borrow_mut().push((addr, len)));
        vm_account::with(|s| s.unmap(addr, addr + len));
        crate::sys::vma_attrs::forget(addr, addr + len);
        crate::diag::forget_modules(addr, addr + len);
        return 0;
    }
    unmap(addr, len)
}

pub(super) fn unmap(addr: u64, len: u64) -> i64 {
    if let Err(error) = crate::sys::verity_pager::forget(addr, len) {
        return -(errno::from_darwin(error.raw_os_error().unwrap_or(libc::EIO)) as i64);
    }
    copies::forget(addr, addr + len);
    if let Err(error) = crate::sys::fuse_cache::flush_range(addr, len) {
        return -(error as i64);
    }
    let result = window::unmap(addr, len);
    if result == 0 {
        vm_account::with(|s| s.unmap(addr, addr + len));
        crate::sys::vma_attrs::forget(addr, addr + len);
        crate::diag::forget_modules(addr, addr + len);
        crate::sys::fuse_cache::forget(addr, len);
        if let Err(error) = crate::sys::verity_pager::reconcile_memberships() {
            return -(errno::from_darwin(error.raw_os_error().unwrap_or(libc::EIO)) as i64);
        }
    }
    result
}

/// Run the munmaps deferred by [`munmap`]; called on the host stack when the
/// thread exits.
pub fn run_deferred_unmaps() -> usize {
    let _epoch = crate::sys::verity_pager::mutation();
    let _mapping = crate::sys::memfd::mapping_change();
    DEFERRED_UNMAPS.with(|d| {
        let v = std::mem::take(&mut *d.borrow_mut());
        for &(addr, len) in &v {
            if let Err(error) = crate::sys::verity_pager::forget(addr, len) {
                crate::diag!("verity deferred mapping retirement failed: {error}");
                continue;
            }
            if let Err(error) = crate::sys::fuse_cache::flush_range(addr, len) {
                crate::diag!("FUSE deferred unmap writeback failed: {error}");
            }
            crate::sys::fuse_cache::forget(addr, len);
            // SAFETY: the guest asked for this unmap; its thread is exiting.
            if unsafe { libc::munmap(addr as *mut _, len as usize) } == 0 {
                crate::sys::memfd::unmapped(addr, len);
            }
        }
        if let Err(error) = crate::sys::verity_pager::reconcile_memberships() {
            crate::diag!("verity deferred membership retirement failed: {error}");
        }
        v.len()
    })
}

pub(super) fn maps_file(st: &libc::stat) -> bool {
    st.st_mode & libc::S_IFMT == libc::S_IFREG
}

/// Whether the region at `addr` maps a file whose pages are never
/// rewritten: shared (writing would change the file), or a translated
/// file or one with nothing to rewrite.
fn unrewritten_file(addr: u64) -> bool {
    vmmap::region_at(addr).is_some_and(|r| {
        r.file
            .as_ref()
            .is_some_and(|(host, _)| r.shared || xrt::is_shared_source(host))
    })
}

/// Host path of the file behind the region at `addr`, if any.
pub(super) fn region_file(addr: u64) -> Option<CString> {
    let mut buf = [0u8; libc::PATH_MAX as usize];
    // SAFETY: proc_regionfilename writes at most buf.len() bytes.
    let n = unsafe {
        libc::proc_regionfilename(
            libc::getpid(),
            addr,
            buf.as_mut_ptr().cast(),
            buf.len() as u32,
        )
    };
    (n > 0).then(|| CStr::from_bytes_until_nul(&buf).ok().map(CStr::to_owned))?
}

/// mprotect with PROT_EXEC: code becoming executable is rewritten first.
///
/// - Pieces that are already executable are not touched: they were rewritten
///   when they became executable, and other threads may be running them.
/// - Shared file mappings and mappings of translated files need nothing.
/// - Other pieces are not executable, so nothing runs them: they are made
///   readable if needed, scanned and rewritten (a private file mapping
///   gets its own copy of each page written), then protected.
pub fn mprotect(mut a: [u64; 6]) -> i64 {
    a[0] = untagged_addr(a[0]);
    let _epoch = crate::sys::verity_pager::exclusive_mutation();
    let (addr, len) = (a[0], page_up(a[1]));
    if crate::sys::verity_pager::failed_range(addr, len) {
        return -(errno::EIO as i64);
    }
    // `mprotect_fixup`: a private mapping turning into data must fit
    // RLIMIT_DATA.
    let writable = a[2] & PROT_WRITE != 0;
    if writable
        && addr & (PAGE - 1) == 0
        && let limits = crate::sys::cred::memory_limits()
        && limits.data.0 != u64::MAX
    {
        let heap = brk_heap();
        if !vm_account::with(|s| s.may_protect(limits, heap, addr, addr + len)) {
            return -(ENOMEM as i64);
        }
    }
    let result = mprotect_owned(a);
    if result == 0 {
        if let Err(e) =
            crate::sys::memfd::eof::changed_protection(addr, addr + len, host_prot(a[2]))
        {
            return -(e as i64);
        }
        vm_account::with(|s| s.protect(addr, addr + len, writable));
    }
    result
}

fn mprotect_owned(a: [u64; 6]) -> i64 {
    let (addr, len, prot) = (a[0], page_up(a[1]), a[2] & !(PROT_BTI | PROT_MTE));
    crate::sys::verity_pager::wait_pending(addr, len);
    if addr & (PAGE - 1) != 0 {
        return -(EINVAL as i64);
    }
    if window::touches_reserved(addr, addr + len) {
        return -(ENOMEM as i64);
    }
    // Check VM_MAYWRITE before executable/JIT replacement can raise the
    // host maximum protection of a read-only shared mapping.
    if prot & PROT_WRITE != 0
        && !patch::vm::permits_write(addr, addr + len)
        && vmmap::infos(addr, addr + len)
            .any(|r| r.shared && r.max_prot & libc::PROT_WRITE as u32 == 0)
    {
        return -(errno::EACCES as i64);
    }
    let ranges = crate::sys::verity_pager::covered(addr, len);
    if !ranges.is_empty() {
        if let Err(error) =
            crate::sys::verity_pager::validate_protection(addr, len, host_prot(prot))
        {
            return -(errno::from_darwin(error.raw_os_error().unwrap_or(libc::EIO)) as i64);
        }
        let previous: Vec<_> = vmmap::infos(addr, addr + len)
            .map(|region| (region.start, region.end, region.prot))
            .collect();
        let mut cursor = addr;
        for &(lo, hi) in &ranges {
            if cursor < lo {
                let result = mprotect_owned([cursor, lo - cursor, prot, 0, 0, 0]);
                if result < 0 {
                    return result;
                }
            }
            cursor = hi;
        }
        if cursor < addr + len {
            let result = mprotect_owned([cursor, addr + len - cursor, prot, 0, 0, 0]);
            if result < 0 {
                return result;
            }
        }
        if let Err(error) = crate::sys::verity_pager::protect_range(addr, len, host_prot(prot)) {
            for (lo, hi, old) in previous {
                if !crate::sys::verity_pager::overlaps(lo, hi - lo) {
                    host_mprotect(lo, hi - lo, old as i32);
                }
            }
            return -(errno::from_darwin(error.raw_os_error().unwrap_or(libc::EIO)) as i64);
        }
        return 0;
    }
    let rwx = prot & (PROT_WRITE | PROT_EXEC) == PROT_WRITE | PROT_EXEC;
    if prot & PROT_EXEC != 0 {
        let end = addr + len;
        let mut cur = addr;
        while cur < end {
            let Some((lo, hi, cur_prot, _)) = patch::vm::region(cur) else {
                break;
            };
            if lo >= end {
                break;
            }
            let (lo, hi) = (lo.max(cur), hi.min(end));
            // A memfd's views are ART's dual-mapped JIT cache: never scanned.
            if cur_prot & libc::PROT_EXEC == 0
                && !(rwx && vmmap::info_at(lo).is_some_and(|i| i.empty))
                && !unrewritten_file(lo)
                && crate::sys::memfd::anon_name(lo).is_none()
            {
                if cur_prot & libc::PROT_READ == 0 {
                    host_mprotect(lo, hi - lo, cur_prot | libc::PROT_READ);
                }
                trace_stats("rewrote", lo, hi - lo, &patch::rewrite_region(lo, hi - lo));
            }
            cur = hi;
        }
    }
    if rwx {
        return crate::sys::jit::protect_rwx(addr, len);
    }
    let r = host_mprotect(addr, len, host_prot(prot));
    if r == 0 {
        crate::sys::verity_pager::note_protection(addr, len, host_prot(prot));
    }
    if r == -(errno::EACCES as i64) {
        // JIT pages keep their protection.
        return crate::sys::jit::protect_around(addr, len, host_prot(prot));
    }
    r
}

pub(super) const MADV_DONTNEED: u64 = 4;

pub(super) const MADV_WILLNEED: u64 = 3;

pub(super) const MADV_FREE: u64 = 8;

pub(super) const MADV_REMOVE: u64 = 9;

pub(super) const MADV_DONTFORK: u64 = 10;

pub(super) const MADV_DOFORK: u64 = 11;

pub(super) const MADV_WIPEONFORK: u64 = 18;

pub(super) const MADV_KEEPONFORK: u64 = 19;
