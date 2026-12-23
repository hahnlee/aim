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

use super::{arena, copies, vm_account, vmmap, window};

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

/// Rewrite a freshly populated private file mapping (not executable yet)
/// using the file's sites, or a scan when there is no metadata.
fn rewrite_file_copy(b: u64, len: u64, fd: i32, off: u64, source: &ExecSource) -> Result<(), i64> {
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
            let description =
                super::regular_file::adopt_kernel(borrowed, 0).map_err(|error| -(error as i64))?;
            let source =
                super::verified_source::VerifiedSource::from_descriptor(borrowed, description)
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
    let kind = vm_account::Kind {
        shared: matches!(a[3] & MAP_TYPE, MAP_SHARED | MAP_SHARED_VALIDATE),
        writable: a[2] & PROT_WRITE != 0,
        stack: a[3] & MAP_GROWSDOWN != 0,
    };
    if len != 0 {
        let limits = super::cred::memory_limits();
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
        super::vma_names::forget(lo, lo + len);
    })
}
/// The mapping itself; `mapped` records a new one at its address, under the
/// VM epoch with it.
fn mmap_guest(mut a: [u64; 6], mapped: impl FnOnce(u64)) -> i64 {
    if a[3] & MAP_ANONYMOUS != 0 {
        let _epoch = super::verity_pager::mutation();
        let _mapping = super::memfd::mapping_change();
        let result = mmap_owned(a);
        if result >= 0
            && let Err(error) = super::verity_pager::reconcile_memberships()
        {
            return -(errno::from_darwin(error.raw_os_error().unwrap_or(libc::EIO)) as i64);
        }
        if result >= 0 {
            mapped(result as u64);
        }
        return result;
    }
    use std::os::fd::AsRawFd;
    let guest_fd = a[4] as i32;
    let pin = if a[3] & MAP_TYPE == MAP_PRIVATE {
        super::fdtab::pin_private_mapping(guest_fd)
    } else {
        super::fdtab::pin_guest(guest_fd)
    };
    let held = match pin {
        Ok(held) => held,
        Err(error) => return -(error as i64),
    };
    if matches!(held.kind(), Some(super::fdtab::Kind::Path(_))) {
        return -(crate::errno::EBADF as i64);
    }
    let status = matches!(held.kind(),Some(super::fdtab::Kind::Snapshot(open)) if &*open.name == super::selinuxfs::STATUS);
    if !status && super::control::shared(held.kind())
        || matches!(held.kind(), Some(super::fdtab::Kind::ProcMem(_)))
    {
        return -(crate::errno::ENODEV as i64);
    }
    let object = match held.kind() {
        _ if status => {
            if a[5] != 0
                || a[1] == 0
                || a[1] > PAGE
                || !matches!(a[3] & MAP_TYPE, MAP_SHARED | MAP_SHARED_VALIDATE)
            {
                return -(EINVAL as i64);
            }
            if a[2] & !PROT_READ != 0 {
                return -(errno::EACCES as i64);
            }
            Some(vec![(PAGE, PAGE)])
        }
        Some(super::fdtab::Kind::Bpf(_)) if a[1] == 0 || a[5] & (PAGE - 1) != 0 => {
            return -(EINVAL as i64);
        }
        Some(super::fdtab::Kind::Bpf(_)) => match super::bpf::mmap_pieces(
            held.descriptor().as_raw_fd(),
            a[5],
            page_up(a[1]),
            a[2] & PROT_WRITE != 0,
            matches!(a[3] & MAP_TYPE, MAP_SHARED | MAP_SHARED_VALIDATE),
        ) {
            Ok(pieces) => Some(pieces),
            Err(error) => return error,
        },
        _ => None,
    };
    let regular = match held.kind() {
        Some(super::fdtab::Kind::Regular(description)) => Some(description.clone()),
        _ => None,
    };
    let identity = regular.as_ref().map(|description| description.identity);
    let client = identity.and_then(|_| crate::verity_client());
    // Begin before the VM epoch: an enable transaction may need its exclusive
    // epoch while admission waits. Proof lookup below happens after this ACK.
    let admission = match (&client, identity) {
        (Some(client), Some(identity)) => match client.admission(identity.to_bytes()) {
            Ok(admission) => Some(admission),
            Err(error) => {
                crate::diag!(
                    "[mmap-owner] stage=verity-admission guest_fd={guest_fd} native_fd={} error={error}",
                    held.descriptor().as_raw_fd()
                );
                return -(errno::from_darwin(error.raw_os_error().unwrap_or(libc::EIO)) as i64);
            }
        },
        _ => None,
    };
    let _epoch = super::verity_pager::mutation();
    if a[3] & MAP_FIXED != 0 {
        super::verity_pager::wait_pending(a[0], page_up(a[1]));
    }
    let _mapping = super::memfd::mapping_change();
    a[4] = held.descriptor().as_raw_fd() as u64;
    let result = match (object, regular) {
        (Some(pieces), _) => mmap_object(a, &pieces, status),
        (None, Some(description)) => mmap_regular(a, held, description),
        (None, None) => mmap_owned(a),
    };
    if let Some(admission) = admission {
        let finish = if result >= 0 {
            super::verity_pager::publish_membership(identity.unwrap(), admission)
        } else {
            admission.abort()
        };
        if let Err(error) = finish {
            if result >= 0 {
                let _ = super::verity_pager::forget(result as u64, page_up(a[1]));
                window::unmap(result as u64, page_up(a[1]));
            }
            return -(errno::from_darwin(error.raw_os_error().unwrap_or(libc::EIO)) as i64);
        }
    }
    if result >= 0
        && let Err(error) = super::verity_pager::reconcile_memberships()
    {
        return -(errno::from_darwin(error.raw_os_error().unwrap_or(libc::EIO)) as i64);
    }
    if result >= 0 {
        mapped(result as u64);
    }
    result
}
/// mmap of a bpf object (`a[4]`, its host fd): its `pieces`, one after the
/// other, over a reservation of the whole range. As `bpf_map_mmap` clears
/// VM_MAYWRITE, a mapping made without write never gains it.
fn mmap_object(a: [u64; 6], pieces: &[(u64, u64)], status: bool) -> i64 {
    let len = page_up(a[1]);
    if !status {
        let Some(obj) = super::bpf::backing(a[4] as i32) else {
            return -(errno::EBADF as i64);
        };
        let base = mmap_owned([
            a[0],
            len,
            0,
            (a[3] & !MAP_TYPE) | MAP_PRIVATE | MAP_ANONYMOUS,
            u64::MAX,
            0,
        ]);
        if base < 0 {
            return base;
        }
        let mut at = base as u64;
        for &(off, n) in pieces {
            if off + n > (obj.size() - aim_storage::bpf_object::HEADER) as u64
                || remap_shared(at, obj.address() + off, n).is_err()
                || unsafe {
                    mach_vm_protect(
                        task(),
                        at,
                        n,
                        1,
                        (a[2] as i32 & libc::PROT_WRITE) | libc::PROT_READ,
                    )
                } != 0
                || unsafe { mach_vm_protect(task(), at, n, 0, a[2] as i32) } != 0
            {
                window::unmap(base as u64, len);
                return -(ENOMEM as i64);
            }
            at += n;
        }
        copies::note_file(
            base as u64,
            len,
            Default::default(),
            "anon_inode:bpf-map".into(),
            a[5],
            (0, obj.id() as u64),
        );
        return base;
    }
    let base = mmap_owned([a[0], a[1], a[2], a[3], a[4], PAGE]);
    if base >= 0 && unsafe { mach_vm_protect(task(), base as u64, len, 1, libc::PROT_READ) } != 0 {
        window::unmap(base as u64, len);
        return -(ENOMEM as i64);
    }
    base
}
fn mmap_regular(
    a: [u64; 6],
    held: super::fdtab::Pinned,
    description: std::sync::Arc<super::regular_file::Description>,
) -> i64 {
    if !matches!(description.flags & 3, 0 | 2) {
        return -(errno::EACCES as i64);
    }
    let proof = match description.store.lookup(description.identity) {
        Ok(proof) => proof,
        Err(_) => return -(errno::EIO as i64),
    };
    let shared = matches!(a[3] & MAP_TYPE, MAP_SHARED | MAP_SHARED_VALIDATE);
    if proof.is_some() && shared && a[2] & PROT_WRITE != 0 {
        return -(errno::EACCES as i64);
    }
    let cache = match super::verity_pager::MappingCache::runtime() {
        Ok(cache) => cache,
        Err(error) => {
            crate::diag!(
                "[mmap-owner] stage=mapping-cache native_fd={} error={error}",
                a[4]
            );
            return -(errno::from_darwin(error.raw_os_error().unwrap_or(libc::EIO)) as i64);
        }
    };
    let data = match held.into_mapping_file() {
        Ok(data) => data,
        Err(error) => {
            return -(errno::from_darwin(error.raw_os_error().unwrap_or(libc::EIO)) as i64);
        }
    };
    let verified = proof.is_some();
    let source = std::sync::Arc::new(super::verity_pager::Source {
        data,
        proof: proof.map(std::sync::Arc::new),
        description: Some(description),
        cache,
        extent: None,
        derivative: None,
    });
    // A verified mapping starts inaccessible until its first fault.
    let result = if verified {
        mmap_owned([
            a[0],
            a[1],
            0,
            (a[3] & !MAP_TYPE) | MAP_PRIVATE | MAP_ANONYMOUS,
            u64::MAX,
            0,
        ])
    } else {
        use std::os::fd::AsRawFd;
        let mut args = a;
        args[4] = source.data.as_raw_fd() as u64;
        mmap_owned(args)
    };
    if result < 0 {
        return result;
    }
    let base = result as u64;
    let length = page_up(a[1]);
    let tracked = if verified {
        super::verity_pager::register(base, length, a[5], host_prot(a[2]), shared, source)
            .map(super::verity_pager::retain)
    } else {
        super::verity_pager::track_existing(base, length, a[5], host_prot(a[2]), shared, source)
    };
    if let Err(error) = tracked {
        window::unmap(base, length);
        return -(errno::from_darwin(error.raw_os_error().unwrap_or(libc::EIO)) as i64);
    }
    result
}

/// Kernel callers retain their authenticated private descriptor separately.
/// This entry never treats a hidden kernel carrier as a guest descriptor.
fn mmap_owned(a: [u64; 6]) -> i64 {
    if a[3] & MAP_FIXED != 0 && super::verity_pager::overlaps(a[0], page_up(a[1])) {
        return super::verity_pager::replace_range(a[0], page_up(a[1]), || mmap_kernel(a));
    }
    mmap_kernel(a)
}
fn mmap_kernel(a: [u64; 6]) -> i64 {
    let (addr, len, prot, flags, fd, off) = (
        a[0],
        a[1],
        a[2] & !(PROT_BTI | PROT_MTE),
        a[3],
        a[4] as i32,
        a[5],
    );
    if flags & MAP_ANONYMOUS == 0 && super::proxy_file::is_proxy(fd) {
        return -(crate::errno::ENODEV as i64);
    }
    if len == 0 || off & (PAGE - 1) != 0 {
        return -(EINVAL as i64);
    }
    if flags & MAP_ANONYMOUS == 0
        && let Some(file) = super::fuse_client::get(fd)
    {
        let shared = matches!(flags & MAP_TYPE, MAP_SHARED | MAP_SHARED_VALIDATE);
        let cache = match super::fuse_cache::prepare(file, fd, shared, prot & PROT_WRITE != 0) {
            Ok(cache) => cache,
            Err(error) => return -(error as i64),
        };
        let result = mmap_owned([addr, len, prot, flags, cache.fd() as u64, off]);
        if result >= 0 {
            if let Err(error) =
                super::fuse_cache::note(cache, result as u64, page_up(len), off, shared)
            {
                window::unmap(result as u64, page_up(len));
                return -(error as i64);
            }
        }
        return result;
    }
    if flags & MAP_ANONYMOUS == 0
        && fd >= 0
        && let Some(r) = super::binder::mmap(addr, len, prot, flags, fd)
    {
        if r >= 0 {
            super::memfd::unmapped(r as u64, page_up(len));
            if flags & MAP_FIXED != 0 {
                crate::diag::forget_modules(r as u64, r as u64 + page_up(len));
            }
        }
        return r;
    }
    let ashmem = match super::fdtab::get(fd) {
        Some(super::fdtab::Kind::Ashmem(open)) if flags & MAP_ANONYMOUS == 0 => Some(open),
        _ => None,
    };
    // The pinned backing file is the same for both device checks and
    // the private mapping decision. Query it once per mmap.
    let file = if flags & MAP_ANONYMOUS == 0 && fd >= 0 {
        let mut st = match super::attrs::host_stat(super::attrs::Host::Fd(fd)) {
            Ok(st) => st,
            Err(error) => return -(error as i64),
        };
        if let Some(open) = &ashmem {
            if let Err(e) = super::ashmem::before_mmap(open, fd, &mut st, len, prot, off) {
                return e;
            }
        } else {
            super::dma_heap::describe(fd, &mut st);
            if let Some(e) = super::dma_heap::before_mmap(&st, len, off) {
                return e;
            }
        }
        Some(st)
    } else {
        None
    };
    let len = page_up(len);
    let mut addr = addr;
    let mut fixed = flags & MAP_FIXED != 0;
    let noreplace = flags & MAP_FIXED_NOREPLACE != 0;
    if (fixed || noreplace) && addr & (PAGE - 1) != 0 {
        return -(EINVAL as i64);
    }
    // A hint in the heap reference window takes the reserved pages there
    // exactly; a hint that cannot be honoured there is dropped, as Linux
    // places the mapping elsewhere.
    if !fixed && (window::BASE..window::BASE + window::SIZE).contains(&addr) {
        if addr & (PAGE - 1) == 0 && window::is_free(addr, len) {
            fixed = true;
        } else if noreplace {
            return -(EEXIST as i64);
        } else {
            addr = 0;
        }
    }
    // Anywhere means anywhere in the guest range; MAP_FIXED_NOREPLACE
    // wants exactly its address.
    let placed = !fixed && !noreplace;
    if placed {
        addr = arena::hint(addr, len);
    }
    let placing = placed.then(arena::placing);
    let kind = flags & MAP_TYPE;
    let anon = flags & MAP_ANONYMOUS != 0;
    if fixed && let Err(error) = super::fuse_cache::flush_range(addr, len) {
        return -(error as i64);
    }
    let mut hflags = if fixed { libc::MAP_FIXED } else { 0 };
    if flags & MAP_NORESERVE != 0 {
        hflags |= libc::MAP_NORESERVE;
    }
    if addr == arena::LO && placed && anon && prot == 0 && len >= patch::RESERVATION {
        addr = patch::reserve_beside_island(addr, len);
    }
    let exec = prot & PROT_EXEC != 0;
    let writable = prot & PROT_WRITE != 0;
    // Fresh RWX memory: `jit` makes it so below.
    let fresh_jit = anon && exec && writable;
    // (base, what remains to do before returning)
    enum Finish {
        Nothing,
        Protect,
    }
    let mut noted = false;
    let shared = kind == MAP_SHARED || kind == MAP_SHARED_VALIDATE;
    let (base, finish) = if shared
        && !anon
        && !noreplace
        && let Some(r) = super::sharedfile::map(fd, addr, len, prot as i32, fixed, off)
    {
        match r {
            Ok(b) => {
                super::memfd::unmapped(b, len);
                (b, Finish::Nothing)
            }
            Err(e) => return e,
        }
    } else if shared {
        if !anon
            && let Some(r) = super::memfd::map_shared(fd, addr, len, host_prot(prot), fixed, off)
        {
            if r >= 0 && fixed {
                crate::diag::forget_modules(r as u64, r as u64 + len);
            }
            return r;
        }
        let f = hflags | libc::MAP_SHARED | if anon { libc::MAP_ANON } else { 0 };
        match host_mmap(
            addr,
            len,
            host_prot(prot),
            f,
            if anon { -1 } else { fd },
            off as i64,
        ) {
            Ok(b) => (b, Finish::Nothing),
            Err(e) => return e,
        }
    } else if kind == MAP_PRIVATE {
        let source = if !anon && exec && !writable {
            Some(xrt::exec_source(fd, off))
        } else {
            None
        };
        if let Some(ExecSource::Shared) = source {
            // Translated (or nothing to rewrite): the file itself, shared.
            let b = match host_mmap(
                addr,
                len,
                libc::PROT_READ,
                hflags | libc::MAP_SHARED,
                fd,
                off as i64,
            ) {
                Ok(b) => b,
                Err(e) => return e,
            };
            (b, Finish::Protect)
        } else if !exec && file.as_ref().is_some_and(maps_file) {
            // The file itself, copy-on-write.
            noted = true;
            match host_mmap(
                addr,
                len,
                host_prot(prot),
                hflags | libc::MAP_PRIVATE,
                fd,
                off as i64,
            ) {
                Ok(b) => (b, Finish::Nothing),
                Err(e) => return e,
            }
        } else {
            let fill = !anon;
            let initial = if fresh_jit {
                libc::PROT_NONE
            } else if fill || exec {
                libc::PROT_READ | libc::PROT_WRITE
            } else {
                host_prot(prot)
            };
            let b = match host_mmap(
                addr,
                len,
                initial,
                hflags | libc::MAP_PRIVATE | libc::MAP_ANON,
                -1,
                0,
            ) {
                Ok(b) => b,
                Err(e) => return e,
            };
            if fill {
                noted = true;
                if let Err(e) = populate(b, len, fd, off) {
                    // SAFETY: unmapping what we just mapped.
                    unsafe { libc::munmap(b as *mut _, len as usize) };
                    return e;
                }
                if exec {
                    let source = source.unwrap_or_else(|| xrt::exec_source(fd, off));
                    if let Err(error) = rewrite_file_copy(b, len, fd, off, &source) {
                        window::unmap(b, len);
                        return error;
                    }
                }
            } else if exec && !fresh_jit {
                // Fresh anonymous code: nothing written yet, but scan anyway so
                // the path is the same as mprotect's.
                trace_stats("rewrote", b, len, &patch::rewrite_region(b, len));
            }
            (
                b,
                if fill || exec {
                    Finish::Protect
                } else {
                    Finish::Nothing
                },
            )
        }
    } else {
        return -(EINVAL as i64);
    };
    if noreplace && base != addr {
        // SAFETY: unmapping the mapping we just created at the wrong place.
        unsafe { libc::munmap(base as *mut _, len as usize) };
        return -(EEXIST as i64);
    }
    if placed && !arena::contains(base, len) {
        // SAFETY: unmapping the mapping Darwin placed outside the range.
        unsafe { libc::munmap(base as *mut _, len as usize) };
        return -(ENOMEM as i64);
    }
    drop(placing);
    match finish {
        Finish::Nothing => {}
        Finish::Protect => {
            let r = if writable && exec {
                super::jit::protect_rwx(base, len)
            } else {
                host_mprotect(base, len, host_prot(prot))
            };
            if r < 0 {
                if fresh_jit {
                    // SAFETY: unmapping the mapping we just created.
                    unsafe { libc::munmap(base as *mut _, len as usize) };
                }
                return r;
            }
        }
    }
    if kind == MAP_PRIVATE
        && exec
        && let Some(st) = &file
    {
        crate::diag::register_fd_module(base, len, fd, off, st);
    } else if fixed {
        crate::diag::forget_modules(base, base + len);
    }
    super::fuse_cache::forget(base, len);
    if let Some(st) = &file
        && let Some(name) = match &ashmem {
            Some(open) => open.region(fd).ok().and_then(super::ashmem::mapping_name),
            None => super::dma_heap::link_name(fd, st),
        }
    {
        copies::note_file(
            base,
            len,
            Default::default(),
            name,
            off,
            (st.st_dev as u64, st.st_ino),
        );
    } else if noted
        && let Some(st) = &file
        && let Some(host) = xrt::fd_path(fd)
    {
        let key = crate::cache::FileStat::from_libc(st);
        let guest = super::procfs::fd_guest_path_known(fd, Some((&key, &host))).unwrap_or_default();
        // note_file also removes the previous mapping over this range.
        copies::note_file(base, len, host, guest, off, (key.dev, key.ino));
    } else {
        copies::forget(base, base + len);
    }
    base as i64
}

/// execve in place: the old image's memory goes, the whole guest range,
/// with what is recorded about it; the heap window is reserved again.
pub fn exec_reset() -> Result<(), crate::errno::Errno> {
    let _epoch = super::verity_pager::mutation();
    let _mapping = super::memfd::mapping_change();
    super::vma_names::exec_reset();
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

// arm64 untagged_addr preserves upper-range addresses. Only apply it
// to VM operations accepting tags, never to mmap placement hints.
pub(super) fn untagged_addr(addr: u64) -> u64 {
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
    let _epoch = super::verity_pager::mutation();
    let _mapping = super::memfd::mapping_change();
    let (addr, len) = (untagged_addr(a[0]), page_up(a[1]));
    super::verity_pager::wait_pending(addr, len);
    if addr & (PAGE - 1) != 0 {
        return -(EINVAL as i64);
    }
    let frame_lo = ctx.sp.saturating_sub(32);
    if len > 0 && frame_lo < addr.saturating_add(len) && ctx.sp > addr {
        DEFERRED_UNMAPS.with(|d| d.borrow_mut().push((addr, len)));
        vm_account::with(|s| s.unmap(addr, addr + len));
        super::vma_names::forget(addr, addr + len);
        crate::diag::forget_modules(addr, addr + len);
        return 0;
    }
    if let Err(error) = super::verity_pager::forget(addr, len) {
        return -(errno::from_darwin(error.raw_os_error().unwrap_or(libc::EIO)) as i64);
    }
    copies::forget(addr, addr + len);
    if let Err(error) = super::fuse_cache::flush_range(addr, len) {
        return -(error as i64);
    }
    let result = window::unmap(addr, len);
    if result == 0 {
        vm_account::with(|s| s.unmap(addr, addr + len));
        super::vma_names::forget(addr, addr + len);
        crate::diag::forget_modules(addr, addr + len);
        super::fuse_cache::forget(addr, len);
        if let Err(error) = super::verity_pager::reconcile_memberships() {
            return -(errno::from_darwin(error.raw_os_error().unwrap_or(libc::EIO)) as i64);
        }
    }
    result
}

/// Run the munmaps deferred by [`munmap`]; called on the host stack when the
/// thread exits.
pub fn run_deferred_unmaps() -> usize {
    let _epoch = super::verity_pager::mutation();
    let _mapping = super::memfd::mapping_change();
    DEFERRED_UNMAPS.with(|d| {
        let v = std::mem::take(&mut *d.borrow_mut());
        for &(addr, len) in &v {
            if let Err(error) = super::verity_pager::forget(addr, len) {
                crate::diag!("verity deferred mapping retirement failed: {error}");
                continue;
            }
            if let Err(error) = super::fuse_cache::flush_range(addr, len) {
                crate::diag!("FUSE deferred unmap writeback failed: {error}");
            }
            super::fuse_cache::forget(addr, len);
            // SAFETY: the guest asked for this unmap; its thread is exiting.
            if unsafe { libc::munmap(addr as *mut _, len as usize) } == 0 {
                super::memfd::unmapped(addr, len);
            }
        }
        if let Err(error) = super::verity_pager::reconcile_memberships() {
            crate::diag!("verity deferred membership retirement failed: {error}");
        }
        v.len()
    })
}

fn maps_file(st: &libc::stat) -> bool {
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
fn region_file(addr: u64) -> Option<CString> {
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
    let _epoch = super::verity_pager::exclusive_mutation();
    let (addr, len) = (a[0], page_up(a[1]));
    if super::verity_pager::failed_range(addr, len) {
        return -(errno::EIO as i64);
    }
    // `mprotect_fixup`: a private mapping turning into data must fit
    // RLIMIT_DATA.
    let writable = a[2] & PROT_WRITE != 0;
    if writable
        && addr & (PAGE - 1) == 0
        && let limits = super::cred::memory_limits()
        && limits.data.0 != u64::MAX
    {
        let heap = brk_heap();
        if !vm_account::with(|s| s.may_protect(limits, heap, addr, addr + len)) {
            return -(ENOMEM as i64);
        }
    }
    let result = mprotect_owned(a);
    if result == 0 {
        if let Err(e) = super::memfd::eof::changed_protection(addr, addr + len, host_prot(a[2])) {
            return -(e as i64);
        }
        vm_account::with(|s| s.protect(addr, addr + len, writable));
    }
    result
}
fn mprotect_owned(a: [u64; 6]) -> i64 {
    let (addr, len, prot) = (a[0], page_up(a[1]), a[2] & !(PROT_BTI | PROT_MTE));
    super::verity_pager::wait_pending(addr, len);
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
    let ranges = super::verity_pager::covered(addr, len);
    if !ranges.is_empty() {
        if let Err(error) = super::verity_pager::validate_protection(addr, len, host_prot(prot)) {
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
        if let Err(error) = super::verity_pager::protect_range(addr, len, host_prot(prot)) {
            for (lo, hi, old) in previous {
                if !super::verity_pager::overlaps(lo, hi - lo) {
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
                && super::memfd::anon_name(lo).is_none()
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
        return super::jit::protect_rwx(addr, len);
    }
    let r = host_mprotect(addr, len, host_prot(prot));
    if r == 0 {
        super::verity_pager::note_protection(addr, len, host_prot(prot));
    }
    if r == -(errno::EACCES as i64) {
        // JIT pages keep their protection.
        return super::jit::protect_around(addr, len, host_prot(prot));
    }
    r
}

const MADV_DONTNEED: u64 = 4;
const MADV_WILLNEED: u64 = 3;
const MADV_FREE: u64 = 8;
const MADV_REMOVE: u64 = 9;

use patch::vm::{
    VM_FLAGS_FIXED, VM_FLAGS_OVERWRITE, VM_INHERIT_COPY, mach_vm_deallocate, mach_vm_protect,
    mach_vm_remap, task,
};

unsafe extern "C" {
    fn sys_icache_invalidate(start: *mut libc::c_void, len: usize);
    fn mach_vm_allocate(task: libc::mach_port_t, address: *mut u64, size: u64, flags: i32) -> i32;
    fn mach_vm_inherit(task: libc::mach_port_t, address: u64, size: u64, inheritance: u32) -> i32;
    fn mach_vm_read_overwrite(
        task: libc::mach_port_t,
        address: u64,
        size: u64,
        data: u64,
        out_size: *mut u64,
    ) -> i32;
}

const VM_INHERIT_SHARE: u32 = 0;

fn remap_alias(dst: u64, src: u64, len: u64, inheritance: u32) -> Result<(), i64> {
    let (mut addr, mut cur, mut max) = (dst, 0, 0);
    // SAFETY: remapping guest memory within our own task.
    let kr = unsafe {
        mach_vm_remap(
            task(),
            &mut addr,
            len,
            0,
            VM_FLAGS_FIXED | VM_FLAGS_OVERWRITE,
            task(),
            src,
            0,
            &mut cur,
            &mut max,
            inheritance,
        )
    };
    if kr != 0 {
        return Err(-(ENOMEM as i64));
    }
    Ok(())
}

/// The caller owns the source and knows every region inherits shared.
/// Avoid collecting resident page counts just to recover inheritance.
pub(super) fn remap_known_shared(dst: u64, src: u64, len: u64) -> Result<(), i64> {
    remap_alias(dst, src, len, VM_INHERIT_SHARE)
}

/// Map the pages of `[src, src+len)` at `dst` too (replacing what is
/// there), sharing them; protections and inheritance follow the source.
pub(super) fn remap_shared(dst: u64, src: u64, len: u64) -> Result<(), i64> {
    remap_alias(dst, src, len, VM_INHERIT_COPY)?;
    // mach_vm_remap sets the inheritance given; keep the source's sharing.
    for (start, end) in patch::vm::inherited_shared(src, src + len) {
        inherit_shared(dst + (start - src), end - start);
    }
    Ok(())
}

/// The caller holds the exclusive VM epoch and validated the mapping generation.
/// No unfilled executable memory is visible to another guest pthread.
pub(super) fn publish_verified_jit_page(dst: u64, bytes: &[u8]) -> std::io::Result<()> {
    unsafe {
        libc::pthread_jit_write_protect_np(1);
    }
    let _placement = arena::placing_exclusive();
    let outcome = super::thread::with_guest_threads_quiescent(|| {
        if unsafe { libc::munmap(dst as *mut _, bytes.len()) } != 0 {
            return Err(errno::last());
        }
        let protection = libc::PROT_READ | libc::PROT_WRITE | libc::PROT_EXEC;
        let mapped = unsafe {
            libc::mmap(
                dst as *mut _,
                bytes.len(),
                protection,
                libc::MAP_PRIVATE | libc::MAP_ANON | libc::MAP_JIT,
                -1,
                0,
            )
        };
        let failure = if mapped == libc::MAP_FAILED {
            Some(errno::last())
        } else if mapped as u64 != dst {
            unsafe {
                libc::munmap(mapped, bytes.len());
            }
            Some(errno::ENOMEM)
        } else {
            None
        };
        if let Some(failure) = failure {
            let restored = unsafe {
                libc::mmap(
                    dst as *mut _,
                    bytes.len(),
                    libc::PROT_NONE,
                    libc::MAP_PRIVATE | libc::MAP_ANON | libc::MAP_FIXED,
                    -1,
                    0,
                )
            };
            if restored == libc::MAP_FAILED {
                return Err(errno::last());
            }
            return Err(failure);
        }
        unsafe {
            libc::pthread_jit_write_protect_np(0);
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), mapped.cast::<u8>(), bytes.len());
            libc::pthread_jit_write_protect_np(1);
            sys_icache_invalidate(mapped, bytes.len());
        }
        Ok(())
    })
    .map_err(std::io::Error::from_raw_os_error)?;
    outcome.map_err(std::io::Error::from_raw_os_error)
}

/// Change an owned resident page without losing its private COW bytes. JIT
/// entries cannot be overwritten with Mach remap on this host kernel.
pub(super) fn reprotect_verified_page(
    address: u64,
    length: u64,
    protection: i32,
) -> std::io::Result<()> {
    let current = vmmap::info_at(address)
        .ok_or_else(|| std::io::Error::from_raw_os_error(libc::ENOMEM))?
        .prot as i32
        & 7;
    let rwx = libc::PROT_READ | libc::PROT_WRITE | libc::PROT_EXEC;
    if current != rwx && protection != rwx {
        return if unsafe { libc::mprotect(address as *mut _, length as usize, protection) } == 0 {
            Ok(())
        } else {
            Err(std::io::Error::last_os_error())
        };
    }
    if current == protection {
        return Ok(());
    }
    let mut bytes = vec![0; length as usize];
    unsafe {
        libc::pthread_jit_write_protect_np(1);
    }
    let _placement = arena::placing_exclusive();
    let result = super::thread::with_guest_threads_quiescent(|| {
        unsafe {
            std::ptr::copy_nonoverlapping(address as *const u8, bytes.as_mut_ptr(), bytes.len());
        }
        unsafe {
            libc::munmap(address as *mut _, bytes.len());
        }
        let flags = libc::MAP_PRIVATE
            | libc::MAP_ANON
            | if protection == rwx {
                libc::MAP_JIT
            } else {
                libc::MAP_FIXED
            };
        let initial = if protection == rwx {
            rwx
        } else {
            libc::PROT_READ | libc::PROT_WRITE
        };
        let mapped = unsafe { libc::mmap(address as *mut _, bytes.len(), initial, flags, -1, 0) };
        let failure = if mapped == libc::MAP_FAILED {
            Some(errno::last())
        } else if mapped as u64 != address {
            unsafe {
                libc::munmap(mapped, bytes.len());
            }
            Some(errno::ENOMEM)
        } else {
            unsafe {
                if protection == rwx {
                    libc::pthread_jit_write_protect_np(0);
                }
                std::ptr::copy_nonoverlapping(bytes.as_ptr(), mapped.cast::<u8>(), bytes.len());
                if protection == rwx {
                    libc::pthread_jit_write_protect_np(1);
                }
                sys_icache_invalidate(mapped, bytes.len());
            }
            if protection != rwx && unsafe { libc::mprotect(mapped, bytes.len(), protection) } != 0
            {
                Some(errno::last())
            } else {
                None
            }
        };
        if let Some(failure) = failure {
            unsafe {
                libc::munmap(address as *mut _, bytes.len());
            }
            let flags = libc::MAP_PRIVATE
                | libc::MAP_ANON
                | if current == rwx {
                    libc::MAP_JIT
                } else {
                    libc::MAP_FIXED
                };
            let restored = unsafe {
                libc::mmap(
                    address as *mut _,
                    bytes.len(),
                    if current == rwx {
                        rwx
                    } else {
                        libc::PROT_READ | libc::PROT_WRITE
                    },
                    flags,
                    -1,
                    0,
                )
            };
            if restored as u64 != address {
                if restored != libc::MAP_FAILED {
                    unsafe {
                        libc::munmap(restored, bytes.len());
                    }
                }
                return Err(errno::ENOMEM);
            }
            unsafe {
                if current == rwx {
                    libc::pthread_jit_write_protect_np(0);
                }
                std::ptr::copy_nonoverlapping(bytes.as_ptr(), restored.cast::<u8>(), bytes.len());
                if current == rwx {
                    libc::pthread_jit_write_protect_np(1);
                }
                sys_icache_invalidate(restored, bytes.len());
            }
            if current != rwx && unsafe { libc::mprotect(restored, bytes.len(), current) } != 0 {
                return Err(errno::last());
            }
            return Err(failure);
        }
        Ok(())
    })
    .map_err(std::io::Error::from_raw_os_error)?;
    result.map_err(std::io::Error::from_raw_os_error)
}

/// Publish a fully verified staging object without a guest-visible writable
/// interval. RWX staging first publishes fully initialized non-executable
/// bytes; execute permission is added only after the owned fixed remap.
pub(super) fn remap_verified_page(
    dst: u64,
    src: u64,
    len: u64,
    protection: i32,
    private: bool,
) -> std::io::Result<()> {
    let rwx = libc::PROT_READ | libc::PROT_WRITE | libc::PROT_EXEC;
    let jit = if private && protection & rwx == rwx {
        let staging = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len as usize,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANON | libc::MAP_JIT,
                -1,
                0,
            )
        };
        if staging == libc::MAP_FAILED {
            return Err(std::io::Error::last_os_error());
        }
        unsafe {
            libc::pthread_jit_write_protect_np(0);
            std::ptr::copy_nonoverlapping(src as *const u8, staging.cast::<u8>(), len as usize);
            libc::pthread_jit_write_protect_np(1);
            sys_icache_invalidate(staging, len as usize);
        }
        Some(staging as u64)
    } else {
        if unsafe { libc::mprotect(src as *mut _, len as usize, protection) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        None
    };
    let source = jit.unwrap_or(src);
    let (mut addr, mut current, mut maximum) = (dst, 0, 0);
    let result = unsafe {
        mach_vm_remap(
            task(),
            &mut addr,
            len,
            0,
            VM_FLAGS_FIXED | VM_FLAGS_OVERWRITE,
            task(),
            source,
            i32::from(private && jit.is_none()),
            &mut current,
            &mut maximum,
            if private {
                VM_INHERIT_COPY
            } else {
                VM_INHERIT_SHARE
            },
        )
    };
    if let Some(staging) = jit {
        unsafe {
            libc::munmap(staging as *mut _, len as usize);
        }
    }
    if result != 0 {
        return Err(std::io::Error::other(format!(
            "Mach verified remap: kr {result:#x}"
        )));
    }
    super::memfd::unmapped(dst, len);
    if jit.is_some() {
        if unsafe { libc::mprotect(dst as *mut _, len as usize, protection) } != 0 {
            let failure = std::io::Error::last_os_error();
            if unsafe { libc::mprotect(dst as *mut _, len as usize, libc::PROT_NONE) } != 0 {
                return Err(std::io::Error::other(format!(
                    "JIT publish {failure}; protection rollback {}",
                    std::io::Error::last_os_error()
                )));
            }
            return Err(failure);
        }
        current = protection;
    }

    if addr != dst || current & protection != protection {
        return Err(std::io::Error::other(format!(
            "Mach verified remap protections {current:#x}/{maximum:#x}, requested {protection:#x}"
        )));
    }
    Ok(())
}

/// Make fork children share `[addr, addr+len)` instead of copying it.
pub(super) fn inherit_shared(addr: u64, len: u64) {
    // SAFETY: changing the inheritance of our own mapping.
    unsafe { mach_vm_inherit(task(), addr, len, VM_INHERIT_SHARE) };
}

/// Fresh anonymous memory anywhere in the guest range.
pub(super) fn allocate(len: u64) -> Result<u64, i64> {
    arena::map_anon(len, libc::PROT_READ | libc::PROT_WRITE)
}

/// Linux MADV_DONTNEED on private memory must read back zeros (anonymous)
/// or the file's contents (file-backed); Darwin's does not guarantee it.
/// Replace populated private, non-executable pieces with fresh memory of
/// the same protection. Shared mappings keep their contents, as on Linux.
fn discard_private(addr: u64, len: u64) -> i64 {
    for (r, backed) in vmmap::outlines(addr, addr + len) {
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
        if let Err(e) = fresh {
            return e;
        }
        if file.is_none() {
            if let Err(error) = refill_copy(lo, n, prot) {
                return error;
            }
        }
    }
    0
}

/// Reload the file contents of copied pages in fresh `[lo, lo+n)`.
fn refill_copy(lo: u64, n: u64, prot: i32) -> Result<(), i64> {
    for (cur, copy) in copies::pieces(lo, lo + n) {
        let end = copy.end;
        let path = std::ffi::CString::new(copy.host.as_os_str().as_bytes())
            .map_err(|_| -(errno::EINVAL as i64))?;
        let source = super::verified_source::VerifiedSource::open(&path, false)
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
        // As Linux, a hole does not stop the advice for what follows it.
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
    if mapped == len { 0 } else { -(ENOMEM as i64) }
}

/// Whether every page of the range is in memory.
fn resident(lo: u64, hi: u64) -> bool {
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
pub(super) fn advise(fd: i32, offset: u64, len: u64) -> std::io::Result<()> {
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
    let _epoch = super::verity_pager::mutation();
    let _mapping = super::memfd::mapping_change();
    if super::verity_pager::failed_range(a[0], len) {
        return -(errno::EIO as i64);
    }
    let (addr, advice) = (a[0], a[2]);
    super::verity_pager::wait_pending(addr, len);
    if addr & (PAGE - 1) != 0 {
        return -(EINVAL as i64);
    }
    match advice {
        MADV_WILLNEED => read_ahead(addr, len),
        MADV_DONTNEED | MADV_REMOVE => {
            let ranges = super::verity_pager::covered(addr, len);
            if ranges.is_empty() {
                return discard_private(addr, len);
            }
            let mut cursor = addr;
            for &(lo, hi) in &ranges {
                if cursor < lo {
                    let result = discard_private(cursor, lo - cursor);
                    if result < 0 {
                        return result;
                    }
                }
                cursor = hi;
            }
            if cursor < addr + len {
                let result = discard_private(cursor, addr + len - cursor);
                if result < 0 {
                    return result;
                }
            }
            super::verity_pager::discard_range(addr, len)
                .map(|_| 0)
                .unwrap_or_else(|error| {
                    -(errno::from_darwin(error.raw_os_error().unwrap_or(libc::EIO)) as i64)
                })
        }
        MADV_FREE => {
            // SAFETY: advisory only.
            unsafe { libc::madvise(addr as *mut _, len as usize, libc::MADV_FREE) };
            0
        }
        _ => 0,
    }
}

const MREMAP_MAYMOVE: u64 = 1;
const MREMAP_FIXED: u64 = 2;
const MREMAP_DONTUNMAP: u64 = 4;

/// Map `[addr, addr+len)` as the continuation of the mapping whose last
/// page is `like`, as mremap(2) grows it: the file's following pages with
/// the same sharing and protection for a file mapping, fresh anonymous
/// memory otherwise. `addr` must be free unless `replace`.
fn extend_at(addr: u64, len: u64, like: u64, replace: bool) -> Result<(), i64> {
    let replace = replace || window::is_free(addr, len);
    let mut at = addr;
    let flags = VM_FLAGS_FIXED | if replace { VM_FLAGS_OVERWRITE } else { 0 };
    // SAFETY: allocating in our own task; FIXED without OVERWRITE fails
    // rather than replacing anything.
    if unsafe { mach_vm_allocate(task(), &mut at, len, flags) } != 0 {
        return Err(-(ENOMEM as i64));
    }
    super::memfd::unmapped(addr, len);
    let Some(r) = vmmap::region_at(like).filter(|r| r.start <= like) else {
        return Ok(());
    };
    let prot = r.prot as u64 & (PROT_READ | PROT_WRITE | PROT_EXEC);
    // A private file mapping (or a copy standing in for one) is recorded
    // with its file and offset, which a fork child's copy does not report.
    // Executable file views not recorded are translated code the guest
    // mapped private, from a cache file ([`mmap`]).
    let copy = copies::find(like);
    let file = match (&copy, &r.file) {
        (Some((c, off)), _) => Some((&c.host, off + PAGE, false)),
        (None, Some((host, _))) if prot & PROT_EXEC == 0 => {
            Some((host, r.offset + (like - r.start) + PAGE, r.shared))
        }
        _ => None,
    };
    let Some((host, off, shared)) = file else {
        // SAFETY: our fresh allocation.
        unsafe { mach_vm_protect(task(), addr, len, 0, prot as i32) };
        return Ok(());
    };
    let mapped = map_file_at(addr, len, prot, host, off, shared);
    if let Err(e) = mapped {
        window::unmap(addr, len);
        return Err(e);
    }
    if let Some((c, _)) = copy {
        copies::note_file(addr, len, c.host, c.guest, off, (c.dev, c.ino));
    }
    Ok(())
}

/// Map `host` from `off` at `addr` (replacing what is there) as the guest's
/// mmap would.
fn map_file_at(
    addr: u64,
    len: u64,
    prot: u64,
    host: &std::path::Path,
    off: u64,
    shared: bool,
) -> Result<(), i64> {
    let c = std::ffi::CString::new(host.as_os_str().as_bytes()).map_err(|_| -(ENOMEM as i64))?;
    let mode = if shared && prot & PROT_WRITE != 0 {
        libc::O_RDWR
    } else {
        libc::O_RDONLY
    };
    // SAFETY: reopening the mapping's own backing file.
    let fd = unsafe { libc::open(c.as_ptr(), mode | libc::O_CLOEXEC) };
    if fd < 0 {
        return Err(-(errno::last() as i64));
    }
    let kind = if shared { MAP_SHARED } else { MAP_PRIVATE };
    let r = mmap_owned([addr, len, prot, kind | MAP_FIXED, fd as u64, off]);
    // SAFETY: our temporary fd.
    unsafe { libc::close(fd) };
    if r < 0 { Err(r) } else { Ok(()) }
}

/// Move `[old, old+old_len)` to `new` (resized to `new_len`), replacing
/// what is at the destination.
fn move_to(old: u64, old_len: u64, new: u64, new_len: u64, keep_old: bool) -> Result<(), i64> {
    let moved = old_len.min(new_len);
    remap_shared(new, old, moved)?;
    super::memfd::note_alias(old, new, moved);
    copies::moved(old, new, moved);
    if new_len > old_len {
        extend_at(new + old_len, new_len - old_len, new + old_len - PAGE, true)?;
    }
    if keep_old {
        // MREMAP_DONTUNMAP: the old range stays mapped, empty.
        let result = discard_private(old, old_len);
        if result < 0 {
            return Err(result);
        }
    } else {
        // The old pages now live at `new`.
        window::unmap(old, old_len);
    }
    Ok(())
}

pub fn mremap(mut a: [u64; 6]) -> i64 {
    // Linux strips tags from the source, never from the placement address.
    a[0] = untagged_addr(a[0]);
    let _epoch = super::verity_pager::mutation();
    let _mapping = super::memfd::mapping_change();
    let (old, old_len, new_len, flags) = (a[0], page_up(a[1]), page_up(a[2]), a[3]);
    let kind = vm_account::with(|s| s.kind_at(old));
    // `vma_to_resize`: growth is counted against the limits.
    if let Some(kind) = kind
        && new_len > old_len
    {
        let (limits, heap) = (super::cred::memory_limits(), brk_heap());
        if !vm_account::with(|s| s.may_expand(limits, heap, kind.data(), new_len - old_len)) {
            return -(ENOMEM as i64);
        }
    }
    let result = mremap_guest(a);
    if result >= 0 {
        crate::diag::remap_modules(
            old,
            old_len,
            result as u64,
            new_len,
            flags & MREMAP_DONTUNMAP != 0,
        );
        super::vma_names::remap(
            old,
            old_len,
            result as u64,
            new_len,
            flags & MREMAP_DONTUNMAP != 0,
        );
    }
    if result >= 0
        && let Some(kind) = kind
    {
        let new = result as u64;
        vm_account::with(|s| {
            if flags & MREMAP_DONTUNMAP == 0 {
                s.unmap(old, old + old_len);
            }
            s.map(new, new + new_len, kind);
        });
    }
    if result >= 0
        && let Err(error) = super::verity_pager::reconcile_memberships()
    {
        return -(errno::from_darwin(error.raw_os_error().unwrap_or(libc::EIO)) as i64);
    }
    result
}
fn mremap_guest(a: [u64; 6]) -> i64 {
    if super::verity_pager::failed_range(a[0], page_up(a[1])) {
        return -(errno::EIO as i64);
    }
    let (old, old_len, new_len, flags, new_addr) = (a[0], page_up(a[1]), page_up(a[2]), a[3], a[4]);
    super::verity_pager::wait_pending(old, old_len);
    if flags & MREMAP_FIXED != 0 {
        super::verity_pager::wait_pending(new_addr, new_len);
    }
    if !super::verity_pager::covered(old, old_len).is_empty() {
        if old % PAGE != 0
            || new_len == 0
            || flags & !(MREMAP_MAYMOVE | MREMAP_FIXED | MREMAP_DONTUNMAP) != 0
            || flags & (MREMAP_FIXED | MREMAP_DONTUNMAP) != 0 && flags & MREMAP_MAYMOVE == 0
            || flags & MREMAP_DONTUNMAP != 0 && old_len != new_len
        {
            return -(EINVAL as i64);
        }
        let fixed = flags & MREMAP_FIXED != 0;
        let keep = flags & MREMAP_DONTUNMAP != 0;
        let destination = if fixed {
            if new_addr % PAGE != 0 || new_addr < old + old_len && old < new_addr + new_len {
                return -(EINVAL as i64);
            }
            new_addr
        } else if !keep && new_len <= old_len {
            old
        } else {
            if flags & MREMAP_MAYMOVE == 0 {
                return -(ENOMEM as i64);
            }
            match arena::map_anon(new_len, libc::PROT_NONE) {
                Ok(address) => address,
                Err(error) => return error,
            }
        };
        let result = super::verity_pager::remap(old, old_len, destination, new_len, keep, || {
            if destination == old {
                if new_len < old_len && window::unmap(old + new_len, old_len - new_len) < 0 {
                    return Err(std::io::Error::from_raw_os_error(libc::ENOMEM));
                }
            } else {
                if fixed {
                    let reservation = unsafe {
                        libc::mmap(
                            destination as *mut _,
                            new_len as usize,
                            libc::PROT_NONE,
                            libc::MAP_PRIVATE | libc::MAP_ANON | libc::MAP_FIXED,
                            -1,
                            0,
                        )
                    };
                    if reservation == libc::MAP_FAILED {
                        return Err(std::io::Error::last_os_error());
                    }
                }
                remap_shared(destination, old, old_len.min(new_len))
                    .map_err(|error| std::io::Error::from_raw_os_error((-error) as i32))?;
                if keep {
                    let blank = unsafe {
                        libc::mmap(
                            old as *mut _,
                            old_len as usize,
                            libc::PROT_NONE,
                            libc::MAP_PRIVATE | libc::MAP_ANON | libc::MAP_FIXED,
                            -1,
                            0,
                        )
                    };
                    if blank == libc::MAP_FAILED {
                        return Err(std::io::Error::last_os_error());
                    }
                } else if window::unmap(old, old_len) < 0 {
                    return Err(std::io::Error::from_raw_os_error(libc::ENOMEM));
                }
            }
            Ok(())
        });
        return match result {
            Ok(true) => destination as i64,
            Ok(false) => -(libc::EFAULT as i64),
            Err(error) => -(errno::from_darwin(error.raw_os_error().unwrap_or(libc::EIO)) as i64),
        };
    }
    let owner = match super::fuse_cache::remap_owner(old, old_len) {
        Ok(owner) => owner,
        Err(error) => return -(error as i64),
    };
    if owner.is_some() {
        if old_len > new_len
            && let Err(error) = super::fuse_cache::flush_range(old + new_len, old_len - new_len)
        {
            return -(error as i64);
        }
        if flags & MREMAP_FIXED != 0
            && let Err(error) = super::fuse_cache::flush_range(new_addr, new_len)
        {
            return -(error as i64);
        }
    }
    let tracked = super::verity_pager::mapping_view(old, old_len);
    let result = mremap_inner(a);
    if result >= 0
        && let Some(view) = tracked
    {
        if let Err(error) = super::verity_pager::moved_existing(
            view,
            result as u64,
            new_len,
            flags & MREMAP_DONTUNMAP != 0,
        ) {
            return -(errno::from_darwin(error.raw_os_error().unwrap_or(libc::EIO)) as i64);
        }
    }
    if result >= 0
        && let Some(owner) = owner
    {
        super::fuse_cache::remapped(
            owner,
            old,
            old_len,
            result as u64,
            new_len,
            flags & MREMAP_DONTUNMAP != 0,
        );
    }
    result
}
fn mremap_inner(a: [u64; 6]) -> i64 {
    let (old, old_len, new_len, flags, new_addr) = (a[0], page_up(a[1]), page_up(a[2]), a[3], a[4]);
    if old & (PAGE - 1) != 0
        || flags & !(MREMAP_MAYMOVE | MREMAP_FIXED | MREMAP_DONTUNMAP) != 0
        || (flags & (MREMAP_FIXED | MREMAP_DONTUNMAP) != 0 && flags & MREMAP_MAYMOVE == 0)
        || new_len == 0
    {
        return -(EINVAL as i64);
    }
    if flags & MREMAP_DONTUNMAP != 0 && old_len != new_len {
        return -(EINVAL as i64);
    }
    let Some(_region) = vmmap::region_at(old).filter(|r| r.start <= old) else {
        return -(libc::EFAULT as i64);
    };
    // `vma_to_resize`: a bpf object's mapping (VM_DONTEXPAND) never grows.
    if new_len > old_len && copies::find(old).is_some_and(|(c, _)| c.host.as_os_str().is_empty()) {
        return -(libc::EFAULT as i64);
    }
    let keep_old = flags & MREMAP_DONTUNMAP != 0;
    if flags & MREMAP_FIXED != 0 {
        if new_addr & (PAGE - 1) != 0 || (new_addr < old + old_len && old < new_addr + new_len) {
            return -(EINVAL as i64);
        }
        return match move_to(old, old_len, new_addr, new_len, keep_old) {
            Ok(()) => new_addr as i64,
            Err(e) => e,
        };
    }
    if old_len == 0 {
        // Linux: a second mapping of the same (shared) pages.
        let at = match allocate(new_len) {
            Ok(a) => a,
            Err(e) => return e,
        };
        return match remap_shared(at, old, new_len) {
            Ok(()) => {
                super::memfd::note_alias(old, at, new_len);
                at as i64
            }
            Err(e) => e,
        };
    }
    if !keep_old && new_len <= old_len {
        if new_len < old_len {
            copies::forget(old + new_len, old + old_len);
            window::unmap(old + new_len, old_len - new_len);
        }
        return old as i64;
    }
    if !keep_old
        && extend_at(
            old + old_len,
            new_len - old_len,
            old + old_len - PAGE,
            false,
        )
        .is_ok()
    {
        return old as i64;
    }
    if flags & MREMAP_MAYMOVE == 0 {
        return -(ENOMEM as i64);
    }
    let at = match allocate(new_len) {
        Ok(a) => a,
        Err(e) => return e,
    };
    match move_to(old, old_len, at, new_len, keep_old) {
        Ok(()) => at as i64,
        Err(e) => {
            // SAFETY: releasing our reservation.
            unsafe { mach_vm_deallocate(task(), at, new_len) };
            e
        }
    }
}

pub fn mincore(a: [u64; 6]) -> i64 {
    let (addr, len, vec) = (
        untagged_addr(a[0]),
        page_up(a[1]),
        super::user_memory::user_addr(a[2]),
    );
    if addr & (PAGE - 1) != 0 {
        return -(EINVAL as i64);
    }
    if vmmap::infos(addr, addr + len)
        .map(|r| r.end - r.start)
        .sum::<u64>()
        != len
    {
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
        super::fuse_cache::flush_range(addr, page_up(len))
    } else {
        super::fuse_cache::schedule_range(addr, page_up(len))
    };
    match flushed {
        Ok(()) => 0,
        Err(error) => -(error as i64),
    }
}

pub fn mlock(nr: u64, a: [u64; 6]) -> i64 {
    let privileged = super::cred::capable(super::cred::CAP_IPC_LOCK);
    let limit = match super::cred::own_rlimit(8, None, false) {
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
fn wire(start: u64, len: u64) -> Result<(), i32> {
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

const MEMBARRIER_CMD_QUERY: u64 = 0;
const MEMBARRIER_CMD_PRIVATE_EXPEDITED: u64 = 1 << 3;
const MEMBARRIER_CMD_REGISTER_PRIVATE_EXPEDITED: u64 = 1 << 4;
const MEMBARRIER_CMD_PRIVATE_EXPEDITED_SYNC_CORE: u64 = 1 << 5;
const MEMBARRIER_CMD_REGISTER_PRIVATE_EXPEDITED_SYNC_CORE: u64 = 1 << 6;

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

struct Brk {
    base: u64,
    cur: u64,
    mapped: u64,
    limit: u64,
}

static BRK: Mutex<Brk> = Mutex::new(Brk {
    base: 0,
    cur: 0,
    mapped: 0,
    limit: 0,
});
const BRK_RESERVE: u64 = 64 << 20;

/// Reserve the program break area near the end of the main executable.
pub fn init_brk(hint: u64) {
    let base = host_mmap(
        page_up(hint),
        BRK_RESERVE,
        libc::PROT_NONE,
        libc::MAP_PRIVATE | libc::MAP_ANON,
        -1,
        0,
    )
    .unwrap_or(0);
    let mut b = BRK.lock().unwrap();
    *b = Brk {
        base,
        cur: base,
        mapped: base,
        limit: base + BRK_RESERVE,
    };
}

/// brk: a break it cannot move to leaves it where it was, as Linux
/// answers (`check_data_rlimit`, then `do_brk_flags`' `may_expand_vm`).
pub fn brk(a: [u64; 6]) -> i64 {
    let want = a[0];
    let limits = super::cred::memory_limits();
    let _epoch = super::verity_pager::mutation();
    let mut b = BRK.lock().unwrap();
    if want == 0 || want < b.base || want > b.limit {
        return b.cur as i64;
    }
    if !vm_account::with(|s| s.brk_fits(limits, want - b.base)) {
        return b.cur as i64;
    }
    let (old_heap, new_heap) = (page_up(b.cur) - b.base, page_up(want) - b.base);
    if new_heap > old_heap
        && !vm_account::with(|s| s.may_expand(limits, old_heap, true, new_heap - old_heap))
    {
        return b.cur as i64;
    }
    let need = page_up(want);
    if need > b.mapped {
        if host_mprotect(
            b.mapped,
            need - b.mapped,
            libc::PROT_READ | libc::PROT_WRITE,
        ) != 0
        {
            return b.cur as i64;
        }
        b.mapped = need;
    }
    b.cur = want;
    vm_account::with(|s| s.set_heap(need - b.base));
    b.cur as i64
}

/// The program break's heap as Linux maps it (`start_brk` to the page
/// above the break).
fn brk_heap() -> u64 {
    let b = BRK.lock().unwrap();
    page_up(b.cur).saturating_sub(b.base)
}

/// Exec: the program's and the interpreter's segments are the guest's
/// first mappings (`load_elf_binary`), and the program's set the data
/// segment brk counts (`start_data` is the last segment's address,
/// `end_data` the furthest end of file data).
pub fn account_image(loads: &[crate::elf::Phdr], bias: u64, program: bool) {
    const PF_W: u32 = 2;
    let (mut start_data, mut end_data) = (0, 0);
    // The headers as the loader read them from the file: the image's own
    // pages may not be readable yet (an authenticated image's are verified
    // on the guest's first touch).
    vm_account::with(|s| {
        for h in loads {
            let p_flags = h.p_flags;
            let (vaddr, filesz, memsz) = (h.p_vaddr, h.p_filesz, h.p_memsz);
            let lo = (bias + vaddr) & !(PAGE - 1);
            let hi = page_up(bias + vaddr + memsz);
            let kind = vm_account::Kind {
                shared: false,
                writable: p_flags & PF_W != 0,
                stack: false,
            };
            s.map(lo, hi, kind);
            start_data = start_data.max(vaddr);
            end_data = end_data.max(vaddr + filesz);
        }
        if program {
            s.set_data_segment(end_data.saturating_sub(start_data));
        }
    });
}

/// Fork: the program break (its pages come with the guest's memory).
pub(super) fn fork_save(w: &mut super::fork_state::Writer) {
    {
        let b = BRK.lock().unwrap();
        for v in [b.base, b.cur, b.mapped, b.limit] {
            w.u64(v);
        }
    }
    vm_account::fork_save(w);
    super::vma_names::fork_save(w);
}

pub(super) fn fork_restore(r: &mut super::fork_state::Reader) {
    let v = [(); 4].map(|_| r.u64());
    *BRK.lock().unwrap() = Brk {
        base: v[0],
        cur: v[1],
        mapped: v[2],
        limit: v[3],
    };
    vm_account::fork_restore(r);
    let heap = brk_heap();
    vm_account::with(|s| s.set_heap(heap));
    super::vma_names::fork_restore(r);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn record_pages_share_writes_and_fork_inheritance() {
        let rw = libc::PROT_READ | libc::PROT_WRITE;
        // SAFETY: independent, page-aligned mappings owned by this test.
        unsafe {
            let src = libc::mmap(
                std::ptr::null_mut(),
                PAGE as usize,
                rw,
                libc::MAP_SHARED | libc::MAP_ANON,
                -1,
                0,
            );
            assert_ne!(src, libc::MAP_FAILED);
            let dst = arena::map_anon(PAGE, rw).unwrap();
            assert!(!vmmap::info_at(dst).unwrap().shared);
            remap_known_shared(dst, src as u64, PAGE).unwrap();
            assert!(vmmap::info_at(dst).unwrap().shared);
            (dst as *mut u8).write_volatile(42);
            assert_eq!(src.cast::<u8>().read_volatile(), 42);
            assert_eq!(libc::munmap(dst as *mut _, PAGE as usize), 0);
            assert_eq!(libc::munmap(src, PAGE as usize), 0);
        }
    }

    #[test]
    fn memory_locking_charges_pages_once_and_honors_linux_limits() {
        if super::super::fdtab::isolated_kernel_test(
            "sys::mem::tests::memory_locking_charges_pages_once_and_honors_linux_limits",
        ) {
            return;
        }
        let mut identity = super::super::cred::Identity::default();
        identity.cap_eff = 0;
        identity.rlimits[8] = Some((PAGE, u64::MAX));
        super::super::cred::init(identity.clone(), None);
        // SAFETY: fresh writable pages, released below.
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                (3 * PAGE) as usize,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANON,
                -1,
                0,
            )
        };
        assert_ne!(ptr, libc::MAP_FAILED);
        let at = ptr as u64;
        let lock = |addr, len| mlock(228, [addr, len, 0, 0, 0, 0]);
        let unlock = |addr, len| mlock(229, [addr, len, 0, 0, 0, 0]);
        assert_eq!(lock(at + 1, PAGE), -(ENOMEM as i64));
        assert_eq!(lock(at + 1, 1), 0);
        assert!(vmmap::region_at(at).unwrap().usage.wired);
        assert_eq!(lock(at + 2, 1), 0, "overlap is charged only once");
        assert_eq!(lock(at + PAGE, 1), -(ENOMEM as i64));
        assert_eq!(unlock(at + 1, 1), 0);
        let tagged = at | (0xb4_u64 << 56);
        assert_eq!(lock(tagged + 1, 32), 0);
        assert!(vmmap::region_at(at).unwrap().usage.wired);
        assert_eq!(unlock(tagged + 1, 32), 0);
        assert!(!vmmap::region_at(at).unwrap().usage.wired);
        assert_eq!(unlock(at + 2, 1), 0, "same page already unlocked");
        assert_eq!(lock(at + PAGE, 1), 0);
        assert_eq!(unlock(at, 3 * PAGE), 0, "partially locked range");
        assert!(!vmmap::region_at(at + PAGE).unwrap().usage.wired);
        assert!(!vmmap::region_at(at).unwrap().usage.wired);
        assert_eq!(lock(at + PAGE, 1), 0);
        assert_eq!(unlock(at + PAGE, 1), 0);
        super::super::cred::own_rlimit(8, Some([3 * PAGE, u64::MAX]), false).unwrap();
        assert_eq!(lock(at, 1), 0);
        assert_eq!(
            lock(at, 2 * PAGE),
            0,
            "partial overlap wires only new pages"
        );
        assert_eq!(unlock(at, 2 * PAGE), 0);
        assert!(!vmmap::region_at(at).unwrap().usage.wired);
        assert_eq!(lock(u64::MAX - 1, 4), -(EINVAL as i64));
        // SAFETY: make a hole in our own mapping.
        assert_eq!(
            unsafe { libc::munmap((at + PAGE) as *mut _, PAGE as usize) },
            0
        );
        assert_eq!(lock(at, 3 * PAGE), -(ENOMEM as i64));
        assert_eq!(unlock(at, 3 * PAGE), -(ENOMEM as i64));
        assert!(!vmmap::region_at(at).unwrap().usage.wired);
        super::super::cred::own_rlimit(8, Some([0, u64::MAX]), false).unwrap();
        assert_eq!(lock(at, 1), -(errno::EPERM as i64));
        identity.cap_eff = 1 << super::super::cred::CAP_IPC_LOCK;
        identity.rlimits[8] = Some((0, u64::MAX));
        super::super::cred::init(identity, None);
        assert_eq!(lock(at, 1), 0, "CAP_IPC_LOCK bypasses the guest limit");
        assert_eq!(unlock(at, 1), 0);
        // SAFETY: release the two surviving pages.
        unsafe {
            libc::munmap(ptr, PAGE as usize);
            libc::munmap((at + 2 * PAGE) as *mut _, PAGE as usize);
        }
        // Pinner's HOME budget must be real wired memory, above Linux's common
        // unprivileged limit. The host must still accept the actual wiring.
        use std::os::fd::AsRawFd;
        let bytes = 60 * 1024 * 1024;
        let path = std::env::temp_dir().join(format!("aim-pinner-lock-{}", std::process::id()));
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&path)
            .unwrap();
        std::fs::remove_file(path).unwrap();
        file.set_len(bytes as u64).unwrap();
        // Pinner maps regular files read-only and shared before locking ranges.
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                bytes,
                libc::PROT_READ,
                libc::MAP_SHARED,
                file.as_raw_fd(),
                0,
            )
        };
        assert_ne!(ptr, libc::MAP_FAILED);
        assert_eq!(
            madvise([ptr as u64, bytes as u64, MADV_WILLNEED, 0, 0, 0]),
            0
        );
        assert_eq!(lock(ptr as u64, bytes as u64), 0);
        let base = ptr as u64;
        let len = bytes as u64;
        assert!(vmmap::region_at(base).unwrap().usage.wired);
        assert!(vmmap::region_at(base + len - PAGE).unwrap().usage.wired);
        assert_eq!(unlock(base, len), 0);

        // Bypass the guest's hole check to exercise host failure on either
        // side of the split. The other half must not retain a wire.
        let hole = base + len / 2;
        // SAFETY: remove one page from the middle of our mapping.
        assert_eq!(unsafe { libc::munmap(hole as *mut _, PAGE as usize) }, 0);
        for start in [base, base + len / 3] {
            assert!(wire(start, 2 * len / 3).is_err());
            assert!(!vmmap::region_at(base).unwrap().usage.wired);
            assert!(!vmmap::region_at(base + len - PAGE).unwrap().usage.wired);
        }
        // SAFETY: release the two remaining parts of the mapping.
        unsafe {
            libc::munmap(ptr, bytes / 2);
            libc::munmap((hole + PAGE) as *mut _, bytes / 2 - PAGE as usize);
        }
    }

    #[test]
    fn discard_keeps_empty_pages_cold_and_releases_written_pages() {
        if super::super::fdtab::isolated_kernel_test(
            "sys::mem::tests::discard_keeps_empty_pages_cold_and_releases_written_pages",
        ) {
            return;
        }
        let base = host_mmap(
            0,
            3 * PAGE,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANON,
            -1,
            0,
        )
        .unwrap();
        let middle = base + PAGE;
        let discard = || {
            assert_eq!(madvise([middle, PAGE, MADV_DONTNEED, 0, 0, 0]), 0);
            let mut resident = 0i8;
            // SAFETY: the middle page is mapped and the vector holds one byte.
            assert_eq!(
                unsafe { libc::mincore(middle as *const _, PAGE as usize, &mut resident) },
                0
            );
            assert_eq!(resident & 1, 0);
        };
        discard();
        discard();
        // SAFETY: all three pages belong to this test and are writable.
        unsafe { std::ptr::write_bytes(base as *mut u8, 7, (3 * PAGE) as usize) };
        discard();
        // SAFETY: the discard preserves the mapping and its permissions.
        unsafe {
            assert_eq!((base as *const u8).read_volatile(), 7);
            assert_eq!((middle as *const u8).read_volatile(), 0);
            assert_eq!(((middle + PAGE) as *const u8).read_volatile(), 7);
            (middle as *mut u8).write_volatile(9);
            assert_eq!(libc::munmap(base as *mut _, (3 * PAGE) as usize), 0);
        }
    }

    #[test]
    fn discard_restores_clipped_file_copies_and_zeroes_the_gap() {
        if super::super::fdtab::isolated_kernel_test(
            "sys::mem::tests::discard_restores_clipped_file_copies_and_zeroes_the_gap",
        ) {
            return;
        }
        let (_guard, dir) = crate::vfs::test_view();
        let path = dir.join("data/pages");
        let page = PAGE as usize;
        std::fs::write(&path, [vec![1u8; page], vec![2; page]].concat()).unwrap();
        let base = host_mmap(
            0,
            5 * PAGE,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANON,
            -1,
            0,
        )
        .unwrap();
        // Prime the empty-range hint before recording copied file contents.
        assert_eq!(madvise([base, 5 * PAGE, MADV_DONTNEED, 0, 0, 0]), 0);
        copies::note(base, 2 * PAGE, &path, "/data/pages", 0);
        copies::note(base + 3 * PAGE, 2 * PAGE, &path, "/data/pages", 0);
        // Exercise both the untouched mapping and the populated replacement.
        for outer in [0, 9] {
            if outer != 0 {
                // SAFETY: this isolated test owns all five writable pages.
                unsafe { std::ptr::write_bytes(base as *mut u8, outer, 5 * page) };
            }
            assert_eq!(madvise([base + PAGE, 3 * PAGE, MADV_DONTNEED, 0, 0, 0]), 0);
            // SAFETY: discard leaves the entire mapping readable.
            let pages = unsafe { std::slice::from_raw_parts(base as *const u8, 5 * page) };
            for (bytes, expected) in pages.chunks_exact(page).zip([outer, 2, 0, 1, outer]) {
                assert!(bytes.iter().all(|&b| b == expected));
            }
        }
        copies::forget(base, base + 5 * PAGE);
        // SAFETY: release the test mapping, including the replaced pages.
        assert_eq!(unsafe { libc::munmap(base as *mut _, 5 * page) }, 0);
    }

    #[test]
    fn remap_shared_keeps_the_inheritance_of_each_part() {
        let source = allocate(3 * PAGE).unwrap();
        inherit_shared(source + PAGE, PAGE);
        let alias = allocate(2 * PAGE).unwrap();
        remap_shared(alias, source + PAGE, 2 * PAGE).unwrap();
        let shared: Vec<_> = patch::vm::inherited_shared(alias, alias + 2 * PAGE).collect();
        assert_eq!(shared, [(alias, alias + PAGE)]);
        let clipped: Vec<_> = patch::vm::inherited_shared(source, source + 3 * PAGE).collect();
        assert_eq!(clipped, [(source + PAGE, source + 2 * PAGE)]);
        window::unmap(source, 3 * PAGE);
        window::unmap(alias, 2 * PAGE);
    }

    #[test]
    fn willneed_requests_readahead_and_reports_invalid_ranges() {
        // madvise(2): alignment, rounding, overflow and unmapped-range errors.
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                PAGE as usize,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANON,
                -1,
                0,
            )
        };
        assert_ne!(ptr, libc::MAP_FAILED);
        let at = ptr as u64;
        assert_eq!(madvise([at, 1, MADV_WILLNEED, 0, 0, 0]), 0);
        assert_eq!(
            madvise([at + 1, 1, MADV_WILLNEED, 0, 0, 0]),
            -(EINVAL as i64)
        );
        assert_eq!(
            madvise([at, u64::MAX, MADV_WILLNEED, 0, 0, 0]),
            -(EINVAL as i64)
        );
        assert_eq!(
            madvise([u64::MAX & !(PAGE - 1), PAGE, MADV_WILLNEED, 0, 0, 0]),
            -(EINVAL as i64)
        );
        unsafe {
            libc::munmap(ptr, PAGE as usize);
        }
        assert_eq!(madvise([0, PAGE, MADV_WILLNEED, 0, 0, 0]), -(ENOMEM as i64));
    }

    #[test]
    fn readahead_and_fadvise_read_the_file() {
        use super::super::{fdtab, fs, fsops};
        let (_guard, root) = crate::vfs::test_view();
        let path = root.join("readahead");
        std::fs::write(&path, vec![7u8; 2 * PAGE as usize]).unwrap();
        let file = std::fs::File::open(&path).unwrap();
        let len = 2 * PAGE;
        // SAFETY: a mapping of the file.
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len as usize,
                libc::PROT_READ,
                libc::MAP_SHARED,
                file.as_raw_fd(),
                0,
            )
        };
        assert_ne!(ptr, libc::MAP_FAILED);
        let at = ptr as u64;
        let fd = std::os::fd::IntoRawFd::into_raw_fd(file);
        fdtab::publish_guest(fd).unwrap();
        let advise: [&dyn Fn() -> i64; 2] = [
            &|| fsops::readahead([fd as u64, 0, len, 0, 0, 0]),
            // A length of 0 is up to the end of the file.
            &|| fsops::fadvise64([fd as u64, 0, 0, 3, 0, 0]),
        ];
        for advise in advise {
            // SAFETY: drops the host's cached pages.
            assert_eq!(
                unsafe { libc::msync(ptr, len as usize, libc::MS_INVALIDATE) },
                0
            );
            assert!(!resident(at, at + len));
            assert_eq!(advise(), 0);
            let start = std::time::Instant::now();
            while !resident(at, at + len) {
                assert!(start.elapsed().as_secs() < 5, "the file was not read");
                std::thread::yield_now();
            }
        }
        // SAFETY: the mapping above.
        unsafe { libc::munmap(ptr, len as usize) };
        assert_eq!(fs::close([fd as u64, 0, 0, 0, 0, 0]), 0);
    }

    #[test]
    fn willneed_reads_the_mapped_file_past_a_hole() {
        // Alone in a process: another test may map into the hole.
        if super::super::fdtab::isolated_kernel_test(
            "sys::mem::tests::willneed_reads_the_mapped_file_past_a_hole",
        ) {
            return;
        }
        let path = std::env::temp_dir().join(format!("aim-willneed-{}", std::process::id()));
        std::fs::write(&path, vec![7u8; 4 * PAGE as usize]).unwrap();
        let file = std::fs::File::open(&path).unwrap();
        let len = 3 * PAGE;
        // SAFETY: a mapping of the file from its second page.
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len as usize,
                libc::PROT_READ,
                libc::MAP_SHARED,
                file.as_raw_fd(),
                PAGE as i64,
            )
        };
        assert_ne!(ptr, libc::MAP_FAILED);
        let at = ptr as u64;
        // SAFETY: drops the host's cached pages, then opens a hole.
        unsafe {
            assert_eq!(libc::msync(ptr, len as usize, libc::MS_INVALIDATE), 0);
            assert!(!resident(at, at + PAGE));
            assert_eq!(libc::munmap((at + PAGE) as *mut _, PAGE as usize), 0);
        }
        assert_eq!(madvise([at, len, MADV_WILLNEED, 0, 0, 0]), -(ENOMEM as i64));
        let start = std::time::Instant::now();
        while !(resident(at, at + PAGE) && resident(at + 2 * PAGE, at + len)) {
            assert!(start.elapsed().as_secs() < 5, "the file was not read");
            std::thread::yield_now();
        }
        // SAFETY: the mapping above.
        unsafe { libc::munmap(ptr, len as usize) };
        std::fs::remove_file(&path).unwrap();
    }
}
