//! Mach anonymous mappings do not fault beyond the logical end of a file.
//! Preserve the requested protections while the complete pages past EOF
//! are inaccessible. Fault translation must never lock the mapping table.
use super::{Key, Memfd, PAGE, errno, vmmap, with};
use std::sync::atomic::{AtomicPtr, AtomicUsize, Ordering::SeqCst};

#[derive(Clone, Copy)]
pub(super) struct Guard {
    pub lo: u64,
    pub hi: u64,
    pub prot: i32,
}

static ACTIVE: AtomicPtr<Vec<Guard>> = AtomicPtr::new(std::ptr::null_mut());
static READERS: AtomicUsize = AtomicUsize::new(0);

pub(in crate::sys) fn fault(addr: u64, need: i32) -> bool {
    READERS.fetch_add(1, SeqCst);
    let ptr = ACTIVE.load(SeqCst);
    // SAFETY: publication retains the old snapshot through the last reader.
    let bus = unsafe { ptr.as_ref() }.is_some_and(|ranges| {
        ranges
            .iter()
            .any(|r| r.lo <= addr && addr < r.hi && r.prot & need == need)
    });
    READERS.fetch_sub(1, SeqCst);
    bus
}

// Writers hold MEMFDS. Readers run only in the synchronous fault handler.
pub(super) fn publish(m: &std::collections::HashMap<Key, Memfd>) {
    let ranges: Vec<_> = m.values().flat_map(|f| f.eof.iter().copied()).collect();
    let ptr = if ranges.is_empty() {
        std::ptr::null_mut()
    } else {
        Box::into_raw(Box::new(ranges))
    };
    let old = ACTIVE.swap(ptr, SeqCst);
    if !old.is_null() {
        while READERS.load(SeqCst) != 0 {
            std::hint::spin_loop();
        }
        unsafe { drop(Box::from_raw(old)) };
    }
}

pub(super) fn child() {
    READERS.store(0, SeqCst);
}

fn protect(lo: u64, hi: u64, prot: i32) -> Result<(), i32> {
    if lo < hi && unsafe { libc::mprotect(lo as *mut _, (hi - lo) as usize, prot) } != 0 {
        return Err(errno::last());
    }
    Ok(())
}

// Remove only the overlap, retaining the protections of both fragments.
pub(super) fn cut(ranges: &mut Vec<Guard>, lo: u64, hi: u64) -> Vec<Guard> {
    let mut removed = Vec::new();
    if !ranges.iter().any(|r| r.lo < hi && lo < r.hi) {
        return removed;
    }
    for r in std::mem::take(ranges) {
        if r.lo >= hi || r.hi <= lo {
            ranges.push(r);
            continue;
        }
        if r.lo < lo {
            ranges.push(Guard { hi: lo, ..r });
        }
        if r.hi > hi {
            ranges.push(Guard { lo: hi, ..r });
        }
        removed.push(Guard {
            lo: r.lo.max(lo),
            hi: r.hi.min(hi),
            ..r
        });
    }
    removed
}

pub(in crate::sys) fn changed_protection(lo: u64, hi: u64, prot: i32) -> Result<(), i32> {
    if ACTIVE.load(SeqCst).is_null() {
        return Ok(());
    }
    with(|m| {
        let mut changed = false;
        for f in m.values_mut() {
            for r in cut(&mut f.eof, lo, hi) {
                protect(r.lo, r.hi, libc::PROT_NONE)?;
                f.eof.push(Guard { prot, ..r });
                changed = true;
            }
        }
        if changed {
            publish(m);
        }
        Ok(())
    })
}

fn resize(f: &mut Memfd, size: u64) -> Result<(), i32> {
    let end = size.div_ceil(PAGE) * PAGE;
    for &(base, len, off) in &f.views {
        let boundary = base + end.saturating_sub(off).min(len);
        for r in cut(&mut f.eof, base, boundary) {
            protect(r.lo, r.hi, r.prot)?;
        }
        if boundary == base + len {
            continue;
        }
        let mut missing = vec![Guard {
            lo: boundary,
            hi: base + len,
            prot: 0,
        }];
        for old in &f.eof {
            cut(&mut missing, old.lo, old.hi);
        }
        for gap in missing {
            let regions: Vec<_> = vmmap::infos(gap.lo, gap.hi).collect();
            for r in regions {
                protect(r.start, r.end, libc::PROT_NONE)?;
                f.eof.push(Guard {
                    lo: r.start,
                    hi: r.end,
                    prot: r.prot as i32,
                });
            }
        }
    }
    Ok(())
}

pub(super) fn refresh(k: Key, size: u64) -> Result<(), i32> {
    with(|m| {
        let Some(f) = m.get_mut(&k) else {
            return Ok(());
        };
        if f.anon.is_none() || f.views.is_empty() {
            return Ok(());
        }
        let changed = !f.eof.is_empty();
        let result = resize(f, size);
        if changed || !f.eof.is_empty() {
            publish(m);
        }
        result
    })
}

// A peer can request revalidation, never supply an address, protection,
// or file length. Only our own retained identity selects the mapping.
pub(in crate::sys) fn revalidate(k: Key) -> Result<(), i32> {
    use std::os::unix::fs::MetadataExt;
    if let Some(n) = with(|m| m.get(&k)?.inode.as_ref().map(|h| h.len.load(SeqCst))) {
        return refresh(k, n);
    }
    let path = with(|m| m.get(&k).and_then(|f| f.viewer.clone()));
    let Some(path) = path else { return Ok(()) };
    let st = std::fs::symlink_metadata(path).map_err(super::super::control::error)?;
    if (st.dev(), st.ino()) != k {
        return Err(errno::from_darwin(libc::ESTALE));
    }
    refresh(k, st.len())
}

pub(super) fn resized(k: Key, fd: i32, size: u64) -> Result<(), i32> {
    refresh(k, size)?;
    let me = std::process::id() as i32;
    if let Some(o) = super::native::get(fd) {
        for slot in &o.inode.viewers {
            let pid = slot.pid.load(SeqCst);
            if pid > 0
                && pid != me
                && super::super::pidns::contains(pid)
                && super::super::pidns::running(pid)
                && let Err(e) = super::super::ptrace::memfd_revalidate(pid, k)
                && super::super::pidns::running(pid)
                && !super::super::pidns::ending(pid)
            {
                return Err(e);
            }
        }
        return Ok(());
    }
    for name in super::attr_names(fd) {
        let Some(pid) = name
            .strip_prefix(super::VIEW_ATTR)
            .and_then(|p| p.parse::<i32>().ok())
        else {
            continue;
        };
        if pid == me
            || pid <= 0
            || !super::super::pidns::contains(pid)
            || !super::super::pidns::running(pid)
        {
            continue;
        }
        let Ok(attr) = std::ffi::CString::new(name) else {
            continue;
        };
        if !super::attr_text(fd, &attr).is_some_and(|text| text.contains(':')) {
            continue;
        }
        if let Err(e) = super::super::ptrace::memfd_revalidate(pid, k)
            && super::super::pidns::running(pid)
            && !super::super::pidns::ending(pid)
        {
            return Err(e);
        }
    }
    Ok(())
}
