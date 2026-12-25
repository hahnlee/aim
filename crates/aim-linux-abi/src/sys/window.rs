//! The heap reference window (#161, docs/art-exception-patches.md).
//!
//! macOS maps nothing below 4 GiB, so the ART exception keeps 32-bit heap
//! references as offsets from a 4 GiB-aligned base, and everything ART maps
//! "in the low 4 GiB" goes to `[BASE, BASE + SIZE)` instead. The layer keeps
//! that window for guest mappings placed there on purpose:
//!
//! - At start-up the window is reserved: an inaccessible host mapping
//!   carrying the tag [`TAG`], so no host allocation, loader mapping, thread
//!   stack or translated file can land in it.
//! - Reserved pages are unmapped as far as the guest can tell: they are left
//!   out of the VM map walk (`/proc/self/maps`, mincore), msync and mprotect
//!   fail there with ENOMEM, and a guest mmap whose hint (or
//!   MAP_FIXED_NOREPLACE address) lies on reserved pages gets exactly that
//!   address.
//! - Unmapping guest memory in the window (munmap, a shrinking or moving
//!   mremap) reserves it again.
//!
//! Without a hint, guest mappings never land in the window, as on Linux,
//! where ordinary mappings are placed far above it.

use super::mem::PAGE;
use super::{arena, vmmap};
use crate::patch::vm::{
    VM_FLAGS_FIXED, VM_FLAGS_OVERWRITE, mach_vm_deallocate, mach_vm_protect, task,
};

/// `ART_HEAP_REFERENCE_BASE` of the ART exception build.
pub const BASE: u64 = 0x100_0000_0000;
pub const SIZE: u64 = 4 << 30;
const END: u64 = BASE + SIZE;

/// The Darwin VM tag of reserved window pages (an application-specific tag,
/// VM_MEMORY_APPLICATION_SPECIFIC_1 + 3).
pub const TAG: u32 = 243;

unsafe extern "C" {
    fn mach_vm_allocate(task: libc::mach_port_t, address: *mut u64, size: u64, flags: i32) -> i32;
}

/// Reserve `[lo, hi)` (page-aligned, inside the window). With `replace`,
/// whatever is mapped there goes.
fn reserve(lo: u64, hi: u64, replace: bool) -> bool {
    let mut at = lo;
    let flags = VM_FLAGS_FIXED | if replace { VM_FLAGS_OVERWRITE } else { 0 } | (TAG << 24) as i32;
    // SAFETY: allocating (or replacing) guest address space in our own task.
    if unsafe { mach_vm_allocate(task(), &mut at, hi - lo, flags) } != 0 {
        return false;
    }
    // SAFETY: the range we just allocated.
    unsafe { mach_vm_protect(task(), lo, hi - lo, 1, libc::PROT_NONE) == 0 }
}

/// Reserve the whole window; called once per process image, before the
/// program is loaded.
pub fn init() {
    if !reserve(BASE, END, false) {
        crate::diag!("[linux-abi] cannot reserve the heap reference window {BASE:#x}..{END:#x}");
    }
}

fn clip(lo: u64, hi: u64) -> Option<(u64, u64)> {
    let (lo, hi) = (lo.max(BASE), hi.min(END));
    (lo < hi).then_some((lo, hi))
}

/// Whether `[addr, addr+len)` lies inside the window and is all reserved,
/// so a guest mapping may take it.
pub fn is_free(addr: u64, len: u64) -> bool {
    let Some(hi) = addr.checked_add(len) else {
        return false;
    };
    if addr < BASE || hi > END {
        return false;
    }
    let mut cur = addr;
    while cur < hi {
        match vmmap::info_at(cur) {
            Some(e) if e.tag == TAG && e.start <= cur => cur = e.end,
            _ => return false,
        }
    }
    true
}

/// Whether any page of `[lo, hi)` is reserved (unmapped to the guest), here
/// or by Darwin.
pub fn touches_reserved(lo: u64, hi: u64) -> bool {
    if arena::touches_darwin(lo, hi - lo) {
        return true;
    }
    let Some((lo, hi)) = clip(lo, hi) else {
        return false;
    };
    let mut cur = lo;
    while cur < hi {
        match vmmap::info_at(cur) {
            Some(e) if e.start < hi => {
                if e.tag == TAG {
                    return true;
                }
                cur = e.end;
            }
            _ => return false,
        }
    }
    false
}

/// Deallocate `[lo, hi)` of guest memory as Linux's munmap does, holes
/// included (munmap(2): no error when the range has unmapped pages).
/// Darwin's munmap and vm_deallocate raise a guard exception for a hole
/// (`kGUARD_EXC_DEALLOC_GAP`), so the range first becomes one allocation,
/// replacing what is mapped there as the unmap would remove it, and that
/// goes. Without it (an address Darwin will not allocate), munmap answers.
fn deallocate(lo: u64, hi: u64) -> i64 {
    if arena::touches_darwin(lo, hi - lo) {
        // A hole to the guest.
        return match (lo < arena::DARWIN.start)
            .then(|| deallocate(lo, arena::DARWIN.start))
            .unwrap_or(0)
        {
            0 if hi > arena::DARWIN.end => deallocate(arena::DARWIN.end, hi),
            result => result,
        };
    }
    let mut at = lo;
    // SAFETY: guest-requested unmap of guest memory: whatever is mapped in
    // the range goes either way.
    if hi > lo
        && unsafe {
            mach_vm_allocate(
                task(),
                &mut at,
                hi - lo,
                VM_FLAGS_FIXED | VM_FLAGS_OVERWRITE,
            )
        } == 0
    {
        // SAFETY: the allocation just made.
        unsafe { mach_vm_deallocate(task(), lo, hi - lo) };
        super::memfd::unmapped(lo, hi - lo);
        return 0;
    }
    // SAFETY: guest-requested unmap of guest memory.
    let result =
        crate::errno::check(unsafe { libc::munmap(lo as *mut _, (hi - lo) as usize) } as i64);
    if result == 0 {
        super::memfd::unmapped(lo, hi - lo);
    }
    result
}

/// Unmap `[addr, addr+len)` for the guest: the part inside the window is
/// reserved again, the rest is deallocated.
pub fn unmap(addr: u64, len: u64) -> i64 {
    let hi = addr.saturating_add(len);
    let Some((wlo, whi)) = clip(addr, hi) else {
        return deallocate(addr, hi);
    };
    for (lo, hi) in [(addr, wlo), (whi, hi)] {
        if lo < hi {
            deallocate(lo, hi);
        }
    }
    debug_assert!(wlo % PAGE == 0 && whi % PAGE == 0);
    if reserve(wlo, whi, true) {
        super::memfd::unmapped(wlo, whi - wlo);
        0
    } else {
        -(libc::ENOMEM as i64)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reserved_pages_are_free_to_the_guest_and_come_back_after_unmap() {
        init();
        let at = BASE + (1 << 30);
        assert!(is_free(at, 4 * PAGE));
        assert!(touches_reserved(at, at + PAGE));
        assert!(vmmap::regions(at, at + 4 * PAGE).next().is_none());
        // A guest mapping takes the pages; they are no longer free.
        // SAFETY: mapping over our own reservation.
        let p = unsafe {
            libc::mmap(
                at as *mut _,
                (2 * PAGE) as usize,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_FIXED | libc::MAP_PRIVATE | libc::MAP_ANON,
                -1,
                0,
            )
        };
        assert_eq!(p as u64, at);
        assert!(!is_free(at, 4 * PAGE));
        assert!(!is_free(at + PAGE, PAGE));
        assert!(is_free(at + 2 * PAGE, 2 * PAGE));
        assert!(!touches_reserved(at, at + 2 * PAGE));
        assert_eq!(vmmap::regions(at, at + 4 * PAGE).count(), 1);
        assert_eq!(unmap(at, 2 * PAGE), 0);
        assert!(is_free(at, 4 * PAGE));
        // Outside the window nothing is free.
        assert!(!is_free(BASE - PAGE, 2 * PAGE));
        assert!(!is_free(END - PAGE, 2 * PAGE));

        // Guest mmap: a hint on reserved pages is honoured exactly...
        const RW: u64 = 3;
        const PRIVATE_ANON: u64 = 0x22;
        const NOREPLACE: u64 = 0x10_0000;
        let mmap = |addr, flags| super::super::mem::mmap([addr, 2 * PAGE, RW, flags, u64::MAX, 0]);
        assert_eq!(mmap(at, PRIVATE_ANON), at as i64);
        // ...a taken one is not: MAP_FIXED_NOREPLACE fails, a plain hint goes
        // elsewhere, outside the window.
        assert_eq!(mmap(at, PRIVATE_ANON | NOREPLACE), -(libc::EEXIST as i64));
        let elsewhere = mmap(at, PRIVATE_ANON) as u64;
        assert!(!(BASE..END).contains(&elsewhere));
        // SAFETY: unmapping the mapping made above.
        unsafe { libc::munmap(elsewhere as *mut _, (2 * PAGE) as usize) };
        assert_eq!(
            mmap(at + 2 * PAGE, PRIVATE_ANON | NOREPLACE),
            (at + 2 * PAGE) as i64
        );
        // msync probes see mapped and unmapped pages as on Linux.
        let msync = |addr| super::super::mem::msync([addr, PAGE, 0, 0, 0, 0]);
        assert_eq!(msync(at), 0);
        assert_eq!(msync(at + 4 * PAGE), -(libc::ENOMEM as i64));
        assert_eq!(unmap(at, 4 * PAGE), 0);
        assert_eq!(msync(at), -(libc::ENOMEM as i64));
        assert!(is_free(at, 4 * PAGE));
    }

    /// munmap(2) over a range with a hole: no error, everything in it goes.
    #[test]
    fn unmapping_over_a_hole_removes_the_mapped_pages() {
        // Another test's mapping could land in the hole.
        if crate::sys::fdtab::isolated_kernel_test(
            "sys::window::tests::unmapping_over_a_hole_removes_the_mapped_pages",
        ) {
            return;
        }
        // SAFETY: a fresh anonymous mapping of our own, outside the window.
        let p = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                (3 * PAGE) as usize,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANON,
                -1,
                0,
            )
        } as u64;
        assert!(!(BASE..END).contains(&p));
        // SAFETY: the middle page of that mapping.
        assert_eq!(
            unsafe { libc::munmap((p + PAGE) as *mut _, PAGE as usize) },
            0
        );
        assert_eq!(vmmap::regions(p, p + 3 * PAGE).count(), 2);
        assert_eq!(unmap(p, 3 * PAGE), 0);
        assert!(vmmap::regions(p, p + 3 * PAGE).next().is_none());
        assert_eq!(unmap(p, 0), -(libc::EINVAL as i64));
    }
}
