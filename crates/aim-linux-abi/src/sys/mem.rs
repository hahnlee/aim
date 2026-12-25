//! Memory syscalls: mmap, munmap, mremap, mprotect, madvise, brk.
//!
//! - Executable private file mappings of translated files (and of
//!   originals with nothing to rewrite) are mapped shared and read-only,
//!   then made executable, so every process shares the same pages (Darwin
//!   refuses PROT_EXEC in the mmap itself; ADR 0012, "Platform probes").
//!   Executable private mappings of other files are materialized as
//!   anonymous memory filled with `pread` and rewritten (see `patch`).
//! - Other private mappings of regular files map the file copy-on-write,
//!   as Linux does: pages are shared with the file until written, and a
//!   write stays private. Whether a later change to the file shows is
//!   unspecified (mmap(2)): Linux shows it in pages not written yet,
//!   Darwin's copy-on-write keeps the file as it was at mmap (as the
//!   anonymous copies did). An access to a page wholly past the end of
//!   the file faults (SIGBUS), and MADV_DONTNEED reads the file again. A
//!   mapping of a file that needs rewriting is rewritten when it becomes
//!   executable ([`mprotect`]), which copies only the pages written.
//! - Shared file mappings go straight to Darwin `mmap`.
//! - A BoringSSL FIPS module rewritten at load time gets its integrity hash
//!   recomputed in memory, as the translator does for cached files.

use std::cell::RefCell;
use std::ffi::{CStr, CString};
use std::sync::Mutex;

use crate::context::GuestContext;
use crate::errno::{self, EEXIST, EINVAL, ENOMEM};
use crate::patch;
use crate::xlate::fips;
use crate::xrt::{self, ExecSource};

use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;

use super::{arena, copies, vm_account, vma_attrs, vmmap, window};

mod advise;
mod heap;
mod map;
mod protect;
mod remap;
mod rewrite;

use advise::{
    MEMBARRIER_CMD_PRIVATE_EXPEDITED, MEMBARRIER_CMD_PRIVATE_EXPEDITED_SYNC_CORE,
    MEMBARRIER_CMD_QUERY, MEMBARRIER_CMD_REGISTER_PRIVATE_EXPEDITED,
    MEMBARRIER_CMD_REGISTER_PRIVATE_EXPEDITED_SYNC_CORE,
};
pub(super) use advise::{advise, allocate, at_fork};
pub use advise::{madvise, mincore, mlock, msync};
#[cfg(test)]
use advise::{resident, wire};
pub use heap::{account_image, brk, init_brk};
pub(super) use heap::{fork_restore, fork_save};
pub(super) use protect::untagged_addr;
pub use protect::{mprotect, munmap, run_deferred_unmaps};
#[cfg(test)]
use remap::inherit_shared;
use remap::mach_vm_read_overwrite;
pub use remap::mremap;
pub(super) use remap::{
    publish_verified_jit_page, remap_known_shared, remap_shared, remap_verified_page,
    reprotect_verified_page,
};
pub use rewrite::mmap;

pub(super) const PAGE: u64 = 16384;

const PROT_READ: u64 = 1;
const PROT_WRITE: u64 = 2;
const PROT_EXEC: u64 = 4;
const PROT_BTI: u64 = 0x10;
const PROT_MTE: u64 = 0x20;

const MAP_SHARED: u64 = 0x01;
const MAP_PRIVATE: u64 = 0x02;
const MAP_SHARED_VALIDATE: u64 = 0x03;
const MAP_TYPE: u64 = 0x0f;
const MAP_FIXED: u64 = 0x10;
const MAP_ANONYMOUS: u64 = 0x20;
const MAP_GROWSDOWN: u64 = 0x0100;
const MAP_NORESERVE: u64 = 0x4000;
const MAP_FIXED_NOREPLACE: u64 = 0x10_0000;

fn page_up(v: u64) -> u64 {
    (v + PAGE - 1) & !(PAGE - 1)
}

fn host_prot(p: u64) -> i32 {
    (p & (PROT_READ | PROT_WRITE | PROT_EXEC)) as i32
}

fn host_mmap(addr: u64, len: u64, prot: i32, flags: i32, fd: i32, off: i64) -> Result<u64, i64> {
    // SAFETY: forwarding a validated guest request to Darwin.
    let p = unsafe { libc::mmap(addr as *mut _, len as usize, prot, flags, fd, off) };
    if p == libc::MAP_FAILED {
        Err(-(errno::last() as i64))
    } else {
        if flags & libc::MAP_FIXED != 0 {
            super::memfd::unmapped(p as u64, len);
        }
        Ok(p as u64)
    }
}

fn host_mprotect(addr: u64, len: u64, prot: i32) -> i64 {
    // SAFETY: guest-requested protection change on guest memory.
    errno::check(unsafe { libc::mprotect(addr as *mut _, len as usize, prot) } as i64)
}

fn trace_stats(what: &str, addr: u64, len: u64, stats: &patch::PatchStats) {
    if crate::sys::tracing() && stats.total() > 0 {
        crate::diag!(
            "[linux-abi] {what} {:#x}..{:#x}: {} svc, {} mrs/{} msr tpidr_el0, {} scs, {} ctr_el0, {} brk fallbacks",
            addr,
            addr + len,
            stats.svc,
            stats.mrs_tp,
            stats.msr_tp,
            stats.scs,
            stats.ctr,
            stats.brk_fallback
        );
    }
}

/// Fill `[b, b+len)` from `fd` at `off`.
fn populate(b: u64, len: u64, fd: i32, off: u64) -> Result<(), i64> {
    if super::memfd::native::get(fd).is_some() {
        let n = super::memfd::rw(fd, b, len as usize, Some(off as i64), false).ok_or(-5i64)?;
        return if n < 0 { Err(n) } else { Ok(()) };
    }
    use std::os::fd::BorrowedFd;
    let borrowed = unsafe { BorrowedFd::borrow_raw(fd) };
    let description =
        super::regular_file::adopt_kernel(borrowed, 0).map_err(|error| -(error as i64))?;
    let source = super::verified_source::VerifiedSource::from_descriptor(borrowed, description)
        .map_err(|error| -(error as i64))?;
    let available = source
        .len()
        .map_err(|error| -(error as i64))?
        .saturating_sub(off)
        .min(len);
    // SAFETY: mmap_kernel owns this fresh writable range and unmaps it on
    // error. The anonymous tail beyond EOF stays zero.
    unsafe { source.fill_mapping(b as *mut u8, available as usize, off) }
        .map_err(|error| -(error as i64))
}

/// execve in place: the old image's memory goes, the whole guest range,
/// with what is recorded about it; the heap window is reserved again.
pub fn exec_reset() -> Result<(), crate::errno::Errno> {
    let _epoch = super::verity_pager::mutation();
    let _mapping = super::memfd::mapping_change();
    super::vma_attrs::exec_reset();
    if let Err(error) = super::verity_pager::clear() {
        crate::diag!("verity mapping retirement before exec failed: {error}");
    }
    if let Err(error) = super::fuse_cache::shutdown_writeback() {
        crate::diag!("FUSE writeback before exec failed: {error}");
    }
    if let Err(error) = super::fuse_cache::flush_range(arena::LO, arena::HI - arena::LO) {
        crate::diag!("FUSE mapped writeback on exec failed: {error}");
    }
    super::fuse_cache::forget(arena::LO, arena::HI - arena::LO);
    // SAFETY: nothing of the old image is used from here on.
    unsafe { mach_vm_deallocate(task(), arena::LO, arena::HI - arena::LO) };
    super::memfd::exec_reset()?;
    window::init();
    copies::forget(arena::LO, arena::HI);
    DEFERRED_UNMAPS.with(|d| d.borrow_mut().clear());
    Ok(())
}

thread_local! {
    /// munmaps of this thread's own stack, run when the thread exits.
    static DEFERRED_UNMAPS: RefCell<Vec<(u64, u64)>> = const { RefCell::new(Vec::new()) };
}

use patch::vm::{
    VM_FLAGS_FIXED, VM_FLAGS_OVERWRITE, VM_INHERIT_COPY, mach_vm_deallocate, mach_vm_protect,
    mach_vm_remap, task,
};

unsafe extern "C" {
    fn thread_get_register_pointer_values(
        thread: u32,
        sp: *mut u64,
        length: *mut usize,
        values: *mut u64,
    ) -> i32;
}

/// Serialize the process's other running threads, as Linux interrupts
/// only the cores that run them: reading a thread's registers makes the
/// kernel interrupt it, which is a full barrier and a context
/// synchronization on its core (as .NET does on macOS arm64). A thread
/// that is not running takes the scheduler's thread lock, which reading
/// its state also takes, and an exception return before it runs again;
/// the fence puts the caller's accesses before that read, as Linux's
/// smp_mb before it looks at the run queues.
fn barrier_all_threads(sync_core: bool) {
    std::sync::atomic::fence(std::sync::atomic::Ordering::SeqCst);
    super::thread::each_running_other(sync_core, |t| {
        let (mut sp, mut n, mut regs) = (0u64, 128usize, [0u64; 128]);
        // SAFETY: a live thread of this task; results into locals.
        unsafe { thread_get_register_pointer_values(t, &mut sp, &mut n, regs.as_mut_ptr()) };
    });
}

pub fn membarrier(a: [u64; 6]) -> i64 {
    let (cmd, flags) = (a[0], a[1]);
    if flags != 0 {
        return -(EINVAL as i64);
    }
    match cmd {
        MEMBARRIER_CMD_QUERY => {
            (MEMBARRIER_CMD_PRIVATE_EXPEDITED
                | MEMBARRIER_CMD_REGISTER_PRIVATE_EXPEDITED
                | MEMBARRIER_CMD_PRIVATE_EXPEDITED_SYNC_CORE
                | MEMBARRIER_CMD_REGISTER_PRIVATE_EXPEDITED_SYNC_CORE) as i64
        }
        MEMBARRIER_CMD_REGISTER_PRIVATE_EXPEDITED
        | MEMBARRIER_CMD_REGISTER_PRIVATE_EXPEDITED_SYNC_CORE => 0,
        MEMBARRIER_CMD_PRIVATE_EXPEDITED | MEMBARRIER_CMD_PRIVATE_EXPEDITED_SYNC_CORE => {
            barrier_all_threads(cmd == MEMBARRIER_CMD_PRIVATE_EXPEDITED_SYNC_CORE);
            0
        }
        _ => -(EINVAL as i64),
    }
}

/// process_vm_readv/writev: on this process here, on another through its
/// agent (`ptrace`). `pid` may name any thread of the process.
pub fn process_vm_rw(write: bool, a: [u64; 6]) -> i64 {
    let (pid, local, lcnt, remote, rcnt, flags) = (a[0] as i32, a[1], a[2], a[3], a[4], a[5]);
    if flags != 0 || lcnt > 1024 || rcnt > 1024 {
        return -(EINVAL as i64);
    }
    let mut l = match super::user_memory::iovs(local, lcnt) {
        Ok(v) => v,
        Err(e) => return e,
    };
    let mut r = match super::user_memory::iovs(remote, rcnt) {
        Ok(v) => v,
        Err(e) => return e,
    };
    l.retain(|v| v.iov_len != 0);
    r.retain(|v| v.iov_len != 0);
    // Remote page pinning strips tags even when the caller disables them.
    for v in &mut r {
        v.iov_base = untagged_addr(v.iov_base as u64) as *mut _;
    }
    let owner = super::thread::owner(pid);
    // SAFETY: trivial.
    if pid <= 0 || owner != unsafe { libc::getpid() } {
        return super::ptrace::remote_vm(write, owner, &l, &r);
    }
    let (mut li, mut lo, mut done) = (0usize, 0u64, 0u64);
    for v in &r {
        let (rbase, rlen) = (v.iov_base as u64, v.iov_len as u64);
        let mut ro = 0u64;
        while ro < rlen && li < l.len() {
            let n = (rlen - ro).min(l[li].iov_len as u64 - lo);
            let (src, dst) = if write {
                (l[li].iov_base as u64 + lo, rbase + ro)
            } else {
                (rbase + ro, l[li].iov_base as u64 + lo)
            };
            let mut got = 0u64;
            // SAFETY: a fault-safe copy within our own task.
            if unsafe { mach_vm_read_overwrite(task(), src, n, dst, &mut got) } != 0 {
                return if done > 0 {
                    done as i64
                } else {
                    -(libc::EFAULT as i64)
                };
            }
            done += n;
            ro += n;
            lo += n;
            if lo == l[li].iov_len as u64 {
                li += 1;
                lo = 0;
            }
        }
    }
    done as i64
}

#[cfg(test)]
mod tests;
