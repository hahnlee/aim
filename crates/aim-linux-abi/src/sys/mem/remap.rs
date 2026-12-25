//! `mremap`, and aliases of a mapping.

use super::advise::{MREMAP_DONTUNMAP, MREMAP_FIXED, MREMAP_MAYMOVE, discard_private};
use super::heap::brk_heap;
use super::map::mmap_owned;
use super::*;

unsafe extern "C" {
    fn sys_icache_invalidate(start: *mut libc::c_void, len: usize);
    fn mach_vm_allocate(task: libc::mach_port_t, address: *mut u64, size: u64, flags: i32) -> i32;
    fn mach_vm_inherit(task: libc::mach_port_t, address: u64, size: u64, inheritance: u32) -> i32;
    pub(super) fn mach_vm_read_overwrite(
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
pub(in crate::sys) fn remap_known_shared(dst: u64, src: u64, len: u64) -> Result<(), i64> {
    remap_alias(dst, src, len, VM_INHERIT_SHARE)
}

/// Map the pages of `[src, src+len)` at `dst` too (replacing what is
/// there), sharing them; protections and inheritance follow the source.
pub(in crate::sys) fn remap_shared(dst: u64, src: u64, len: u64) -> Result<(), i64> {
    remap_alias(dst, src, len, VM_INHERIT_COPY)?;
    // mach_vm_remap sets the inheritance given; keep the source's sharing.
    for (start, end) in patch::vm::inherited_shared(src, src + len) {
        inherit_shared(dst + (start - src), end - start);
    }
    Ok(())
}

/// The caller holds the exclusive VM epoch and validated the mapping generation.
/// No unfilled executable memory is visible to another guest pthread.
pub(in crate::sys) fn publish_verified_jit_page(dst: u64, bytes: &[u8]) -> std::io::Result<()> {
    unsafe {
        libc::pthread_jit_write_protect_np(1);
    }
    let _placement = arena::placing_exclusive();
    let outcome = crate::sys::thread::with_guest_threads_quiescent(|| {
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
pub(in crate::sys) fn reprotect_verified_page(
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
    let result = crate::sys::thread::with_guest_threads_quiescent(|| {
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
pub(in crate::sys) fn remap_verified_page(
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
    crate::sys::memfd::unmapped(dst, len);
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
pub(in crate::sys) fn inherit_shared(addr: u64, len: u64) {
    // SAFETY: changing the inheritance of our own mapping.
    unsafe { mach_vm_inherit(task(), addr, len, VM_INHERIT_SHARE) };
}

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
    crate::sys::memfd::unmapped(addr, len);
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
    crate::sys::memfd::note_alias(old, new, moved);
    copies::moved(old, new, moved);
    if new_len > old_len {
        extend_at(new + old_len, new_len - old_len, new + old_len - PAGE, true)?;
    }
    if keep_old {
        // MREMAP_DONTUNMAP: the old range stays mapped, empty.
        discard_private(old, old_len)?;
    } else {
        // The old pages now live at `new`.
        window::unmap(old, old_len);
    }
    Ok(())
}

pub fn mremap(mut a: [u64; 6]) -> i64 {
    // Linux strips tags from the source, never from the placement address.
    a[0] = untagged_addr(a[0]);
    let _epoch = crate::sys::verity_pager::mutation();
    let _mapping = crate::sys::memfd::mapping_change();
    let (old, old_len, new_len, flags) = (a[0], page_up(a[1]), page_up(a[2]), a[3]);
    if arena::touches_darwin(old, old_len) {
        return -(errno::EFAULT as i64);
    }
    if flags & MREMAP_FIXED != 0 && arena::touches_darwin(a[4], new_len) {
        return -(ENOMEM as i64);
    }
    let kind = vm_account::with(|s| s.kind_at(old));
    // `vma_to_resize`: growth is counted against the limits.
    if let Some(kind) = kind
        && new_len > old_len
    {
        let (limits, heap) = (crate::sys::cred::memory_limits(), brk_heap());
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
        crate::sys::vma_attrs::remap(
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
        && let Err(error) = crate::sys::verity_pager::reconcile_memberships()
    {
        return -(errno::from_darwin(error.raw_os_error().unwrap_or(libc::EIO)) as i64);
    }
    result
}

fn mremap_guest(a: [u64; 6]) -> i64 {
    if crate::sys::verity_pager::failed_range(a[0], page_up(a[1])) {
        return -(errno::EIO as i64);
    }
    let (old, old_len, new_len, flags, new_addr) = (a[0], page_up(a[1]), page_up(a[2]), a[3], a[4]);
    crate::sys::verity_pager::wait_pending(old, old_len);
    if flags & MREMAP_FIXED != 0 {
        crate::sys::verity_pager::wait_pending(new_addr, new_len);
    }
    if !crate::sys::verity_pager::covered(old, old_len).is_empty() {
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
        let result =
            crate::sys::verity_pager::remap(old, old_len, destination, new_len, keep, || {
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
    let owner = match crate::sys::fuse_cache::remap_owner(old, old_len) {
        Ok(owner) => owner,
        Err(error) => return -(error as i64),
    };
    if owner.is_some() {
        if old_len > new_len
            && let Err(error) =
                crate::sys::fuse_cache::flush_range(old + new_len, old_len - new_len)
        {
            return -(error as i64);
        }
        if flags & MREMAP_FIXED != 0
            && let Err(error) = crate::sys::fuse_cache::flush_range(new_addr, new_len)
        {
            return -(error as i64);
        }
    }
    let tracked = crate::sys::verity_pager::mapping_view(old, old_len);
    let result = mremap_inner(a);
    if result >= 0
        && let Some(view) = tracked
    {
        if let Err(error) = crate::sys::verity_pager::moved_existing(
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
        crate::sys::fuse_cache::remapped(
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
                crate::sys::memfd::note_alias(old, at, new_len);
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
