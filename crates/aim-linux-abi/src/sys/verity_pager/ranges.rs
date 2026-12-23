//! Changes of mapped ranges: replaced, moved, protected, discarded.

use super::fork::ForkMapping;
use super::prepare::MappingView;
use super::*;

/// Serialize a fixed VM replacement with owned fault retirement. The caller
/// must leave the old VM mapping intact when its operation returns an error.
pub fn replace_range(start: u64, length: u64, operation: impl FnOnce() -> i64) -> i64 {
    let _lifecycle = LIFECYCLE.lock().unwrap();
    let end = match start.checked_add(length) {
        Some(end) => end,
        None => return -(libc::EINVAL as i64),
    };
    let mut mappings = MAPPINGS.lock().unwrap();
    let affected = mappings
        .iter()
        .filter(|registration| {
            let map = unsafe { &*registration.mapping };
            start < map.base + map.length && map.base < end
        })
        .count();
    let available = REGISTRY
        .iter()
        .filter(|slot| slot.mapping.load(Ordering::Acquire).is_null())
        .count();
    if available < affected {
        return -(libc::ENOMEM as i64);
    }
    let mut saved = Vec::new();
    let mut index = 0;
    while index < mappings.len() {
        let map = unsafe { &*mappings[index].mapping };
        if start >= map.base + map.length || end <= map.base {
            index += 1;
            continue;
        }
        saved.push(ForkMapping {
            base: map.base,
            length: map.length,
            offset: map.offset,
            shared: map.shared,
            source: map.source.clone(),
            pages: map.operation.lock().unwrap().clone(),
        });
        let mut registration = mappings.remove(index);
        registration.retire();
    }
    let result = operation();
    for mapping in saved {
        let pieces: Vec<_> = if result < 0 {
            vec![(mapping.base, mapping.base + mapping.length)]
        } else {
            [
                (mapping.base, start.min(mapping.base + mapping.length)),
                (end.max(mapping.base), mapping.base + mapping.length),
            ]
            .into_iter()
            .filter(|(lo, hi)| lo < hi)
            .collect()
        };
        for (lo, hi) in pieces {
            let first = ((lo - mapping.base) / PAGE) as usize;
            let count = ((hi - lo) / PAGE) as usize;
            let protection = mapping.pages[first].protection;
            let registration = match register_inner(
                lo,
                hi - lo,
                mapping.offset + lo - mapping.base,
                protection,
                mapping.shared,
                mapping.source.clone(),
            ) {
                Ok(registration) => registration,
                Err(error) => return -(error.raw_os_error().unwrap_or(libc::EIO) as i64),
            };
            *unsafe { &*registration.mapping }.operation.lock().unwrap() =
                mapping.pages[first..first + count].to_vec();
            mappings.push(registration);
        }
    }
    result
}

pub fn moved_existing(view: MappingView, new: u64, length: u64, keep_old: bool) -> io::Result<()> {
    if !keep_old {
        forget(view.base, view.length)?;
    }
    forget(new, length)?;
    let protection = view
        .pages
        .last()
        .map_or(libc::PROT_READ, |page| page.protection);
    let registration = register(
        new,
        length,
        view.offset,
        protection,
        view.shared,
        view.source,
    )?;
    {
        let mut pages = unsafe { &*registration.mapping }.operation.lock().unwrap();
        let count = pages.len().min(view.pages.len());
        pages[..count].copy_from_slice(&view.pages[..count]);
        for page in &mut pages[count..] {
            page.ready = true;
        }
    }
    retain(registration);
    Ok(())
}

pub fn clear() -> io::Result<()> {
    wait_pending(0, u64::MAX);
    {
        let _lifecycle = LIFECYCLE.lock().unwrap();
        // Exec keeps no pieces. Drop retires each registration behind
        // the reader barrier without copying pages or shifting the tail.
        MAPPINGS.lock().unwrap().clear();
    }
    reconcile_memberships()
}

pub fn covered(start: u64, length: u64) -> Vec<(u64, u64)> {
    let end = start.saturating_add(length);
    let mappings = MAPPINGS.lock().unwrap();
    let mut ranges: Vec<_> = mappings
        .iter()
        .filter_map(|registration| {
            let map = unsafe { &*registration.mapping };
            let lo = start.max(map.base);
            let hi = end.min(map.base + map.length);
            (lo < hi && map.source.proof.is_some()).then_some((lo, hi))
        })
        .collect();
    ranges.sort_unstable();
    ranges
}

/// Remove affected lookup slots before the VM owner changes their ranges.
/// Surviving pieces retain their original source and verified private content.
pub fn forget(start: u64, length: u64) -> io::Result<()> {
    let _lifecycle = LIFECYCLE.lock().unwrap();
    let end = start
        .checked_add(length)
        .ok_or_else(|| io::Error::from_raw_os_error(libc::EINVAL))?;
    let mut mappings = MAPPINGS.lock().unwrap();
    let mut index = 0;
    while index < mappings.len() {
        let map = unsafe { &*mappings[index].mapping };
        if start >= map.base + map.length || end <= map.base {
            index += 1;
            continue;
        }
        let base = map.base;
        let len = map.length;
        let offset = map.offset;
        let protection = map.logical_protection;
        let shared = map.shared;
        let source = map.source.clone();
        let ready = map.operation.lock().unwrap().clone();
        // Splits replace one slot with at most two. Reserve capacity before
        // retirement so registry exhaustion cannot lose a surviving mapping.
        let pieces: Vec<_> = [(base, start.min(base + len)), (end.max(base), base + len)]
            .into_iter()
            .filter(|(lo, hi)| lo < hi)
            .collect();
        if pieces.len() == 2
            && !REGISTRY
                .iter()
                .any(|slot| slot.mapping.load(Ordering::Acquire).is_null())
        {
            return Err(io::Error::from_raw_os_error(libc::ENOMEM));
        }
        let mut registration = mappings.remove(index);
        registration.retire();
        for (lo, hi) in pieces {
            let piece = register_inner(
                lo,
                hi - lo,
                offset + lo - base,
                protection,
                shared,
                source.clone(),
            )?;
            let target = unsafe { &*piece.mapping };
            let first = ((lo - base) / PAGE) as usize;
            *target.operation.lock().unwrap() =
                ready[first..first + ((hi - lo) / PAGE) as usize].to_vec();
            mappings.insert(index, piece);
            index += 1;
        }
    }
    Ok(())
}

pub fn note_protection(start: u64, length: u64, protection: i32) {
    let mappings = MAPPINGS.lock().unwrap();
    for registration in mappings.iter() {
        let map = unsafe { &*registration.mapping };
        if map.source.proof.is_some() {
            continue;
        }
        let lo = start.max(map.base);
        let hi = start.saturating_add(length).min(map.base + map.length);
        if lo >= hi {
            continue;
        }
        let mut pages = map.operation.lock().unwrap();
        for at in (lo..hi).step_by(PAGE as usize) {
            pages[((at - map.base) / PAGE) as usize].protection = protection;
        }
    }
}

pub fn validate_protection(start: u64, length: u64, protection: i32) -> io::Result<()> {
    let end = start
        .checked_add(length)
        .ok_or_else(|| io::Error::from_raw_os_error(libc::EINVAL))?;
    let mappings = MAPPINGS.lock().unwrap();
    if mappings.iter().any(|registration| {
        let map = unsafe { &*registration.mapping };
        start < map.base + map.length
            && map.base < end
            && map.source.proof.is_some()
            && map.shared
            && protection & libc::PROT_WRITE != 0
    }) {
        return Err(io::Error::from_raw_os_error(libc::EACCES));
    }
    Ok(())
}

pub fn protect_range(start: u64, length: u64, protection: i32) -> io::Result<bool> {
    let _lifecycle = LIFECYCLE.lock().unwrap();
    let end = start
        .checked_add(length)
        .ok_or_else(|| io::Error::from_raw_os_error(libc::EINVAL))?;
    let mappings = MAPPINGS.lock().unwrap();
    for registration in mappings.iter() {
        let map = unsafe { &*registration.mapping };
        if start < map.base + map.length
            && map.base < end
            && map.source.proof.is_some()
            && map.shared
            && protection & libc::PROT_WRITE != 0
        {
            return Err(io::Error::from_raw_os_error(libc::EACCES));
        }
    }
    let mut changed: Vec<(*mut Mapping, usize, u64, PageState)> = Vec::new();
    for registration in mappings.iter() {
        let map = unsafe { &*registration.mapping };
        let lo = start.max(map.base);
        let hi = end.min(map.base + map.length);
        if lo >= hi {
            continue;
        }
        let mut pages = map.operation.lock().unwrap();
        for at in (lo..hi).step_by(PAGE as usize) {
            let index = ((at - map.base) / PAGE) as usize;
            let old = pages[index];
            let result = crate::sys::mem::reprotect_verified_page(
                at,
                PAGE,
                if old.ready {
                    protection
                } else {
                    libc::PROT_NONE
                },
            );
            if let Err(error) = result {
                drop(pages);
                for (ptr, index, address, previous) in changed.into_iter().rev() {
                    let owner: &Mapping = unsafe { &*ptr };
                    let mut state = owner.operation.lock().unwrap();
                    crate::sys::mem::reprotect_verified_page(
                        address,
                        PAGE,
                        if previous.ready {
                            previous.protection
                        } else {
                            libc::PROT_NONE
                        },
                    )?;
                    state[index] = previous;
                }
                return Err(error);
            }
            pages[index].protection = protection;
            changed.push((registration.mapping, index, at, old));
        }
    }
    Ok(!changed.is_empty())
}

pub fn discard_range(start: u64, length: u64) -> io::Result<bool> {
    let mappings = MAPPINGS.lock().unwrap();
    let end = start
        .checked_add(length)
        .ok_or_else(|| io::Error::from_raw_os_error(libc::EINVAL))?;
    let mut found = false;
    for registration in mappings.iter() {
        let map = unsafe { &*registration.mapping };
        let lo = start.max(map.base);
        let hi = end.min(map.base + map.length);
        if lo < hi {
            registration.discard(lo, hi - lo)?;
            found = true;
        }
    }
    Ok(found)
}
