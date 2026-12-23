//! `mmap`.

use super::protect::maps_file;
use super::rewrite::rewrite_file_copy;
use super::*;

/// The mapping itself; `mapped` records a new one at its address, under the
/// VM epoch with it.
pub(super) fn mmap_guest(mut a: [u64; 6], mapped: impl FnOnce(u64)) -> i64 {
    if a[3] & MAP_ANONYMOUS != 0 {
        let _epoch = crate::sys::verity_pager::mutation();
        let _mapping = crate::sys::memfd::mapping_change();
        let result = mmap_owned(a);
        if result >= 0
            && let Err(error) = crate::sys::verity_pager::reconcile_memberships()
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
        crate::sys::fdtab::pin_private_mapping(guest_fd)
    } else {
        crate::sys::fdtab::pin_guest(guest_fd)
    };
    let held = match pin {
        Ok(held) => held,
        Err(error) => return -(error as i64),
    };
    if matches!(held.kind(), Some(crate::sys::fdtab::Kind::Path(_))) {
        return -(crate::errno::EBADF as i64);
    }
    let status = matches!(held.kind(),Some(crate::sys::fdtab::Kind::Snapshot(open)) if &*open.name == crate::sys::selinuxfs::STATUS);
    if !status && crate::sys::control::shared(held.kind())
        || matches!(held.kind(), Some(crate::sys::fdtab::Kind::ProcMem(_)))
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
        Some(crate::sys::fdtab::Kind::Bpf(_)) if a[1] == 0 || a[5] & (PAGE - 1) != 0 => {
            return -(EINVAL as i64);
        }
        Some(crate::sys::fdtab::Kind::Bpf(_)) => match crate::sys::bpf::mmap_pieces(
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
        Some(crate::sys::fdtab::Kind::Regular(description)) => Some(description.clone()),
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
    let _epoch = crate::sys::verity_pager::mutation();
    if a[3] & MAP_FIXED != 0 {
        crate::sys::verity_pager::wait_pending(a[0], page_up(a[1]));
    }
    let _mapping = crate::sys::memfd::mapping_change();
    a[4] = held.descriptor().as_raw_fd() as u64;
    let result = match (object, regular) {
        (Some(pieces), _) => mmap_object(a, &pieces, status),
        (None, Some(description)) => mmap_regular(a, held, description),
        (None, None) => mmap_owned(a),
    };
    if let Some(admission) = admission {
        let finish = if result >= 0 {
            crate::sys::verity_pager::publish_membership(identity.unwrap(), admission)
        } else {
            admission.abort()
        };
        if let Err(error) = finish {
            if result >= 0 {
                let _ = crate::sys::verity_pager::forget(result as u64, page_up(a[1]));
                window::unmap(result as u64, page_up(a[1]));
            }
            return -(errno::from_darwin(error.raw_os_error().unwrap_or(libc::EIO)) as i64);
        }
    }
    if result >= 0
        && let Err(error) = crate::sys::verity_pager::reconcile_memberships()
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
        let Some(obj) = crate::sys::bpf::backing(a[4] as i32) else {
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
    held: crate::sys::fdtab::Pinned,
    description: std::sync::Arc<crate::sys::regular_file::Description>,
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
    let cache = match crate::sys::verity_pager::MappingCache::runtime() {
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
    let source = std::sync::Arc::new(crate::sys::verity_pager::Source {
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
        crate::sys::verity_pager::register(base, length, a[5], host_prot(a[2]), shared, source)
            .map(crate::sys::verity_pager::retain)
    } else {
        crate::sys::verity_pager::track_existing(
            base,
            length,
            a[5],
            host_prot(a[2]),
            shared,
            source,
        )
    };
    if let Err(error) = tracked {
        window::unmap(base, length);
        return -(errno::from_darwin(error.raw_os_error().unwrap_or(libc::EIO)) as i64);
    }
    result
}

/// Kernel callers retain their authenticated private descriptor separately.
/// This entry never treats a hidden kernel carrier as a guest descriptor.
pub(super) fn mmap_owned(a: [u64; 6]) -> i64 {
    if a[3] & MAP_FIXED != 0 && crate::sys::verity_pager::overlaps(a[0], page_up(a[1])) {
        return crate::sys::verity_pager::replace_range(a[0], page_up(a[1]), || mmap_kernel(a));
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
    if len == 0 || off & (PAGE - 1) != 0 {
        return -(EINVAL as i64);
    }
    if flags & MAP_ANONYMOUS == 0
        && let Some(file) = crate::sys::fuse_client::get(fd)
    {
        let shared = matches!(flags & MAP_TYPE, MAP_SHARED | MAP_SHARED_VALIDATE);
        let cache = match crate::sys::fuse_cache::prepare(file, fd, shared, prot & PROT_WRITE != 0)
        {
            Ok(cache) => cache,
            Err(error) => return -(error as i64),
        };
        let result = mmap_owned([addr, len, prot, flags, cache.fd() as u64, off]);
        if result >= 0 {
            if let Err(error) =
                crate::sys::fuse_cache::note(cache, result as u64, page_up(len), off, shared)
            {
                window::unmap(result as u64, page_up(len));
                return -(error as i64);
            }
        }
        return result;
    }
    if flags & MAP_ANONYMOUS == 0
        && fd >= 0
        && let Some(r) = crate::sys::binder::mmap(addr, len, prot, flags, fd)
    {
        if r >= 0 {
            crate::sys::memfd::unmapped(r as u64, page_up(len));
            if flags & MAP_FIXED != 0 {
                crate::diag::forget_modules(r as u64, r as u64 + page_up(len));
            }
        }
        return r;
    }
    let ashmem = match crate::sys::fdtab::get(fd) {
        Some(crate::sys::fdtab::Kind::Ashmem(open)) if flags & MAP_ANONYMOUS == 0 => Some(open),
        _ => None,
    };
    // The pinned backing file is the same for both device checks and
    // the private mapping decision. Query it once per mmap.
    let file = if flags & MAP_ANONYMOUS == 0 && fd >= 0 {
        let mut st = match crate::sys::attrs::host_stat(crate::sys::attrs::Host::Fd(fd)) {
            Ok(st) => st,
            Err(error) => return -(error as i64),
        };
        if let Some(open) = &ashmem {
            if let Err(e) = crate::sys::ashmem::before_mmap(open, fd, &mut st, len, prot, off) {
                return e;
            }
        } else {
            crate::sys::dma_heap::describe(fd, &mut st);
            if let Some(e) = crate::sys::dma_heap::before_mmap(&st, len, off) {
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
    if fixed && let Err(error) = crate::sys::fuse_cache::flush_range(addr, len) {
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
        && let Some(r) = crate::sys::sharedfile::map(fd, addr, len, prot as i32, fixed, off)
    {
        match r {
            Ok(b) => {
                crate::sys::memfd::unmapped(b, len);
                (b, Finish::Nothing)
            }
            Err(e) => return e,
        }
    } else if shared {
        if !anon
            && let Some(r) =
                crate::sys::memfd::map_shared(fd, addr, len, host_prot(prot), fixed, off)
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
                crate::sys::jit::protect_rwx(base, len)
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
    crate::sys::fuse_cache::forget(base, len);
    if let Some(st) = &file
        && let Some(name) = match &ashmem {
            Some(open) => open
                .region(fd)
                .ok()
                .and_then(crate::sys::ashmem::mapping_name),
            None => crate::sys::dma_heap::link_name(fd, st),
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
        let guest =
            crate::sys::procfs::fd_guest_path_known(fd, Some((&key, &host))).unwrap_or_default();
        // note_file also removes the previous mapping over this range.
        copies::note_file(base, len, host, guest, off, (key.dev, key.ino));
    } else {
        copies::forget(base, base + len);
    }
    base as i64
}
