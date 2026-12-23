//! Shared mappings of a memfd and the seals they hold back.

use super::*;

// Map the daemon's entries into one contiguous source. An extent keeps
// its identity across independent growth in different processes.
fn distributed_range(fd: i32, size: u64) -> Result<u64, i64> {
    use crate::patch::vm::{VM_FLAGS_FIXED, VM_FLAGS_OVERWRITE, mach_vm_map, task};
    let base = crate::sys::mem::allocate(size)?;
    let result = (|| {
        let mut offset = 0;
        while offset < size {
            let (entry, writable) =
                crate::sys::binder::memfd_extent(fd, offset).map_err(|e| -(e as i64))?;
            let mut at = base + offset;
            // SAFETY: replace only our reservation. The source is RW,
            // with execute available on a separately protected alias.
            let kr = unsafe {
                mach_vm_map(
                    task(),
                    &mut at,
                    (size - offset).min(EXTENT),
                    0,
                    VM_FLAGS_FIXED | VM_FLAGS_OVERWRITE,
                    entry,
                    0,
                    0,
                    if writable { 3 } else { 1 },
                    if writable { 7 } else { 5 },
                    0,
                )
            };
            aim_binder_host::mach::release_send(entry);
            if kr != 0 {
                return Err(-(errno::ENOMEM as i64));
            }
            offset += EXTENT;
        }
        Ok(base)
    })();
    if result.is_err() {
        aim_binder_host::mach::unmap(base, size);
    }
    result
}

// RECLAIM pins the current contiguous source during I/O and replacement.
// Re-aliasing its prefix (instead of copying it) preserves existing mappings,
// including aliases inherited by fork children.
pub(super) fn grow(k: Key, fd: i32, old: (u64, u64), end: u64) -> Result<(u64, u64), i64> {
    let end = if end <= old.1 {
        if source_writable(old.0)
            || access_flags(fd) & libc::O_ACCMODE != libc::O_RDWR
            || write_sealed(fd)
        {
            return Ok(old);
        }
        old.1
    } else {
        end.max(old.1.saturating_mul(2).min(old.1 + (64 << 20)))
    };
    let size = end.checked_add(PAGE - 1).ok_or(-(libc::EFBIG as i64))? & !(PAGE - 1);
    let base = distributed_range(fd, size)?;
    let result = install_source(k, base, size);
    if let Err(e) = result {
        aim_binder_host::mach::unmap(base, size);
        return Err(e);
    }
    aim_binder_host::mach::unmap(old.0, old.1);
    Ok((base, size))
}

fn install_source(k: Key, base: u64, size: u64) -> Result<(), i64> {
    with(|m| {
        let f = m.get_mut(&k).ok_or(-(errno::ENOENT as i64))?;
        native::viewer(
            f.inode.as_ref().ok_or(-(errno::EBADF as i64))?,
            Some((base, size)),
        )
        .map_err(|e| -(e as i64))?;
        f.anon = Some((base, size));
        Ok(())
    })
}

pub(super) fn ensure_range(k: Key, fd: i32, min_size: u64) -> Result<(u64, u64), i64> {
    if let Some(a) = with(|m| m.get(&k).and_then(|f| f.anon)) {
        return grow(k, fd, a, min_size);
    }
    let size = min_size
        .checked_add(PAGE - 1)
        .ok_or(-(libc::EFBIG as i64))?
        & !(PAGE - 1);
    let base = distributed_range(fd, size)?;
    if let Err(e) = install_source(k, base, size) {
        aim_binder_host::mach::unmap(base, size);
        return Err(e);
    }
    Ok((base, size))
}

/// Remove just the replaced pieces, retaining both sides and their offsets.
fn remove_views(m: &mut HashMap<Key, Memfd>, lo: u64, hi: u64) -> bool {
    if lo >= hi {
        return false;
    }
    let mut last = false;
    let mut changed = false;
    for f in m.values_mut() {
        changed |= !eof::cut(&mut f.eof, lo, hi).is_empty();
        if !f.views.iter().any(|&(b, n, _)| b < hi && lo < b + n) {
            continue;
        }
        for (b, n, off) in std::mem::take(&mut f.views) {
            let end = b + n;
            if end <= lo || hi <= b {
                f.views.push((b, n, off));
            } else {
                if b < lo {
                    f.views.push((b, lo - b, off));
                }
                if hi < end {
                    f.views.push((hi, end - hi, off + hi - b));
                }
            }
        }
        last |= f.orphaned && f.views.is_empty();
    }
    if changed {
        eof::publish(m);
    }
    last
}

/// A successful host unmap or replacement, including partial VM mutations.
/// Reclaim only at a last unmap; unrelated memory needs no VM query.
pub(in crate::sys) fn unmapped(start: u64, len: u64) {
    if with(|m| remove_views(m, start, start + len)) {
        reclaim();
    }
}

/// This process mapped memfd `k` shared at `[start, start+len)` from `off`.
pub fn note_view(k: Key, start: u64, len: u64, off: u64) {
    let replaced = with(|m| {
        let replaced = remove_views(m, start, start + len);
        if let Some(f) = m.get_mut(&k) {
            f.views.push((start, len, off));
        }
        replaced
    });
    if replaced {
        reclaim();
    }
}

/// mremap made `[to, to+len)` another view of `[from, from+len)`.
pub fn note_alias(from: u64, to: u64, len: u64) {
    let replaced = with(|m| {
        let aliases: Vec<(Key, u64, u64, u64)> = m
            .iter()
            .flat_map(|(&k, f)| f.views.iter().map(move |&v| (k, v)))
            .filter_map(|(k, (start, vlen, off))| {
                let (lo, hi) = (start.max(from), (start + vlen).min(from + len));
                (lo < hi).then(|| (k, to + (lo - from), hi - lo, off + (lo - start)))
            })
            .collect();
        let guards: Vec<_> = m
            .iter()
            .flat_map(|(&k, f)| {
                f.eof.iter().filter_map(move |r| {
                    let lo = from.max(r.lo);
                    let hi = (from + len).min(r.hi);
                    (lo < hi).then(|| {
                        (
                            k,
                            eof::Guard {
                                lo: to + (lo - from),
                                hi: to + (hi - from),
                                prot: r.prot,
                            },
                        )
                    })
                })
            })
            .collect();
        let replaced = remove_views(m, to, to + len);
        if !guards.is_empty() {
            for (k, r) in guards {
                m.get_mut(&k).unwrap().eof.push(r);
            }
            eof::publish(m);
        }
        for (k, start, len, off) in aliases {
            m.get_mut(&k).unwrap().views.push((start, len, off));
        }
        replaced
    });
    if replaced {
        reclaim();
    }
}

pub fn map_shared(fd: i32, addr: u64, len: u64, prot: i32, fixed: bool, off: u64) -> Option<i64> {
    let Some(st) = stat_fd(fd) else {
        return None;
    };
    let k = key_of(&st);
    let _guard = match state_lock() {
        Ok(lock) => lock,
        Err(error) => return Some(error),
    };

    // A shared view of a description open for writing may be written
    // (`VM_MAYWRITE`), whatever its protection now.
    // SAFETY: plain fcntl.
    let access = access_flags(fd) & libc::O_ACCMODE;
    let writable = access == libc::O_RDWR;
    if access == libc::O_WRONLY || !writable && prot & libc::PROT_WRITE != 0 {
        return Some(-(errno::EACCES as i64));
    }

    let seals = read_seals(fd);
    if prot & libc::PROT_WRITE != 0 && seals & (F_SEAL_WRITE | F_SEAL_FUTURE_WRITE) != 0 {
        return Some(-(EPERM as i64));
    }
    let source_guard = RECLAIM.lock().unwrap();
    let (base, size) = match ensure_range(k, fd, off + len) {
        Ok(a) => a,
        Err(e) => return Some(e),
    };
    if off + len > size {
        return Some(-(libc::ENOMEM as i64));
    }
    let target = if fixed {
        addr
    } else {
        match crate::sys::mem::allocate(len) {
            Ok(a) => a,
            Err(e) => return Some(e),
        }
    };
    if let Err(e) = crate::sys::mem::remap_known_shared(target, base + off, len) {
        return Some(e);
    }
    drop(source_guard);
    note_view(k, target, len, off);
    // SAFETY: the view we just created.
    if unsafe { libc::mprotect(target as *mut _, len as usize, prot) } < 0 {
        return Some(-(errno::last() as i64));
    }
    seal_view(fd, target, len, prot);
    if off + len > st.st_size as u64
        && let Err(e) = eof::refresh(k, st.st_size as u64)
    {
        return Some(-(e as i64));
    }
    Some(target as i64)
}
