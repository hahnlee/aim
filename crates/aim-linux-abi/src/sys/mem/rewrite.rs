//! File pages rewritten for the host, and the FIPS hash over them.

use super::heap::brk_heap;
use super::map::mmap_guest;
use super::protect::region_file;
use super::*;

/// Rewrite a freshly populated private file mapping (not executable yet)
/// using the file's sites, or a scan when there is no metadata.
pub(super) fn rewrite_file_copy(
    b: u64,
    len: u64,
    fd: i32,
    off: u64,
    source: &ExecSource,
) -> Result<(), i64> {
    let stats = match source {
        ExecSource::LoadTime(Some(a)) => {
            let abs: Vec<_> = a
                .sites
                .iter()
                .filter(|&&(o, _, _)| o >= off && o + 4 <= off + len)
                .map(|&(o, kind, rt)| (b + (o - off), kind, rt))
                .collect();
            let stats = patch::rewrite_sites(&abs, b, b + len, true);
            if let Some(m) = &a.fips {
                rehash_fips(m, b, len, fd, off)?;
            }
            stats
        }
        // Already translated (or nothing to rewrite): a scan would only hit
        // words the translator identified as data.
        ExecSource::Shared => return Ok(()),
        ExecSource::LoadTime(None) => patch::rewrite_region(b, len),
    };
    // Every file that takes this path is named, sites or not: no cache
    // had it (the image cache test counts these).
    if crate::sys::tracing() {
        let path = xrt::fd_path(fd).unwrap_or_default();
        crate::diag!(
            "[linux-abi] load-time rewrite of {} at offset {off:#x}: {} sites",
            path.display(),
            stats.total()
        );
    }
    trace_stats("rewrote", b, len, &stats);
    Ok(())
}

/// After the copy at `b` (file offset `off`) holding the module text was
/// rewritten, store the module's new hash. The read-only data is never
/// rewritten, so it comes from the file. The hash is in `.rodata` (or, in
/// static builds, after the text), which linker64 has mapped by now: it maps
/// segments in program header order.
fn rehash_fips(m: &fips::Module, b: u64, len: u64, fd: i32, off: u64) -> Result<(), i64> {
    let text_len = m.text.1 - m.text.0;
    if m.text_offset < off || m.text_offset + text_len > off + len {
        return Ok(());
    }
    let text_addr = b + (m.text_offset - off);
    let rodata = match m.rodata {
        Some((lo, hi)) => {
            use std::os::fd::BorrowedFd;
            let borrowed = unsafe { BorrowedFd::borrow_raw(fd) };
            let description = crate::sys::regular_file::adopt_kernel(borrowed, 0)
                .map_err(|error| -(error as i64))?;
            let source =
                crate::sys::verified_source::VerifiedSource::from_descriptor(borrowed, description)
                    .map_err(|error| -(error as i64))?;
            let v = source
                .read_exact_vec(m.rodata_offset, (hi - lo) as usize)
                .map_err(|error| -(error as i64))?;
            Some(v)
        }
        None => None,
    };
    // SAFETY: the module text lies inside the populated copy.
    let text = unsafe { std::slice::from_raw_parts(text_addr as *const u8, text_len as usize) };
    let new = fips::digest(text, rodata.as_deref());
    let hash_addr = (text_addr - m.text.0).wrapping_add(m.hash_vaddr);
    if !store_hash(hash_addr, &m.original, &new) {
        crate::diag!("[linux-abi] FIPS module hash at {hash_addr:#x} is not mapped from this file");
    }
    Ok(())
}

/// Replace `original` with `new` at `addr` in an anonymous copy of the
/// file. False when no such copy is mapped there.
fn store_hash(addr: u64, original: &fips::Hash, new: &fips::Hash) -> bool {
    let Some((lo, hi, prot, _)) = patch::vm::region(addr) else {
        return false;
    };
    if lo > addr || hi < addr + 32 || prot & libc::PROT_READ == 0 || region_file(addr).is_some() {
        return false;
    }
    // SAFETY: readable, inside one region.
    if unsafe { std::slice::from_raw_parts(addr as *const u8, 32) } != original {
        return false;
    }
    let page = addr & !(PAGE - 1);
    let span = page_up(addr + 32) - page;
    let opened = prot & libc::PROT_WRITE == 0;
    if opened && host_mprotect(page, span, prot | libc::PROT_WRITE) < 0 {
        return false;
    }
    // SAFETY: writable now; the 32 bytes checked above.
    unsafe { std::ptr::copy_nonoverlapping(new.as_ptr(), addr as *mut u8, 32) };
    if opened {
        host_mprotect(page, span, prot);
    }
    true
}

/// mmap, counted against RLIMIT_AS and RLIMIT_DATA (`mmap_region`).
pub fn mmap(a: [u64; 6]) -> i64 {
    let len = page_up(a[1]);
    if a[3] & MAP_FIXED != 0 && arena::touches_darwin(a[0], len) {
        return -(ENOMEM as i64);
    }
    let kind = vm_account::Kind {
        shared: matches!(a[3] & MAP_TYPE, MAP_SHARED | MAP_SHARED_VALIDATE),
        writable: a[2] & PROT_WRITE != 0,
        stack: a[3] & MAP_GROWSDOWN != 0,
    };
    if len != 0 {
        let limits = crate::sys::cred::memory_limits();
        if limits.address_space != u64::MAX || (kind.data() && limits.data.0 != u64::MAX) {
            let heap = brk_heap();
            let replaced = if a[3] & MAP_FIXED != 0 {
                a[0]
            } else {
                u64::MAX
            };
            if !vm_account::with(|s| s.may_map(limits, heap, replaced, len, kind)) {
                return -(ENOMEM as i64);
            }
        }
    }
    mmap_guest(a, |lo| {
        vm_account::with(|s| s.map(lo, lo + len, kind));
        crate::sys::vma_attrs::forget(lo, lo + len);
    })
}
