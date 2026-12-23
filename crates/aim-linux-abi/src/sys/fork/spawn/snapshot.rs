//! The parent's memory as the child maps it.

use super::*;

#[repr(C, packed(4))]
#[derive(Clone, Copy, Default)]
pub(super) struct Header {
    pub(super) bits: u32,
    pub(super) size: u32,
    pub(super) remote: Port,
    pub(super) local: Port,
    pub(super) voucher: Port,
    pub(super) id: i32,
}

#[repr(C, packed(4))]
#[derive(Clone, Copy)]
pub(super) struct OolPorts {
    pub(super) address: u64,
    pub(super) deallocate: u8,
    pub(super) copy: u8,
    pub(super) disposition: u8,
    pub(super) kind: u8,
    pub(super) count: u32,
}

#[repr(C, packed(4))]
#[derive(Clone, Copy)]
pub(super) struct Ool {
    pub(super) address: u64,
    pub(super) deallocate: u8,
    pub(super) copy: u8,
    pub(super) pad: u8,
    pub(super) kind: u8,
    pub(super) size: u32,
}

/// The handover message: the memory entries and the state blob.
#[repr(C, packed(4))]
#[derive(Clone, Copy)]
pub(super) struct Payload {
    pub(super) header: Header,
    pub(super) descriptors: u32,
    pub(super) entries: OolPorts,
    pub(super) blob: Ool,
}

#[repr(C, packed(4))]
pub(super) struct Received<T> {
    pub(super) msg: T,
    pub(super) trailer: [u8; 128],
}

// ---- memory -----------------------------------------------------------------------

/// How the child gets one VM entry of the parent's guest range.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Backing {
    /// A copy-on-write copy (memory entry).
    Copy,
    /// The same memory (memory entry).
    Share,
    /// Fresh zero-filled memory: the entry was never touched.
    Fresh,
}

pub(super) struct Region {
    pub(super) start: u64,
    pub(super) len: u64,
    prot: i32,
    max_prot: i32,
    backing: Backing,
    /// A copy that the previous region's memory entry covers too, or
    /// fresh memory allocated with the previous region's: adjacent entries
    /// of either are taken as one, one memory entry and one mapping (or
    /// allocation) instead of one per VM entry, and each keeps its own
    /// protection.
    joined: bool,
}

/// Memory entries of every guest mapping, with their table. The ports are
/// ours until they are sent.
pub(super) struct Snapshot {
    pub(super) regions: Vec<Region>,
    pub(super) entries: Vec<Port>,
}

impl Drop for Snapshot {
    fn drop(&mut self) {
        for &e in &self.entries {
            // SAFETY: our send rights to the memory entries.
            unsafe { mach_port_deallocate(task(), e) };
        }
    }
}

fn in_window(addr: u64) -> bool {
    (window::BASE..window::BASE + window::SIZE).contains(&addr)
}

/// Whether region `r` may be copied or allocated with the region before
/// it, `prev`: adjacent copies or adjacent fresh memory, neither of them
/// JIT memory (`map_jit`), both in the heap window or both outside it.
fn joins(prev: &Region, r: &Region) -> bool {
    prev.backing == r.backing
        && r.backing != Backing::Share
        && prev.prot != VM_PROT_ALL
        && r.prot != VM_PROT_ALL
        && prev.start + prev.len == r.start
        && in_window(prev.start) == in_window(r.start)
}

/// The regions from `i` that one memory entry (or allocation) covers:
/// `regions[i]` and the regions joined to it.
fn run(regions: &[Region], i: usize) -> usize {
    1 + regions[i + 1..].iter().take_while(|r| r.joined).count()
}

pub(super) fn snapshot() -> Result<Snapshot, i64> {
    let mut s = Snapshot {
        regions: Vec::new(),
        entries: Vec::new(),
    };
    let mut at = arena::LO;
    while let Some(i) = vmmap::info_at(at) {
        if i.start >= arena::HI {
            break;
        }
        at = i.end;
        let start = i.start.max(arena::LO);
        let len = i.end.min(arena::HI) - start;
        if i.tag == window::TAG {
            // Reserved heap window pages: the child reserves its own.
            continue;
        }
        // The string pages are the process's stack, mapped from its record.
        let backing = if i.shared && !crate::sys::procrec::is_strings(start) {
            Backing::Share
        } else if i.empty {
            Backing::Fresh
        } else {
            Backing::Copy
        };
        let mut region = Region {
            start,
            len,
            prot: i.prot as i32 & VM_PROT_ALL,
            max_prot: i.max_prot as i32 & VM_PROT_ALL,
            backing,
            joined: false,
        };
        region.joined = s.regions.last().is_some_and(|prev| joins(prev, &region));
        s.regions.push(region);
    }
    let mut i = 0;
    while i < s.regions.len() {
        let n = run(&s.regions, i);
        if s.regions[i].backing != Backing::Fresh {
            let (port, max_prot) = entry(&s.regions[i..i + n])?;
            s.entries.push(port);
            s.regions[i].max_prot = max_prot;
        }
        i += n;
    }
    Ok(s)
}

/// A memory entry for `regions` (one shared region, or a run of adjacent
/// copies), with the maximum protection the child's mapping of it may
/// have.
///
/// A copy may become anything. The memory itself allows what its mapping
/// here allows at most, but Darwin refuses some of those for an entry (a
/// file mapped shared refuses the execute permission it may be given with
/// mprotect), so less is asked for until the protection it has now.
pub(super) fn entry(regions: &[Region]) -> Result<(Port, i32), i64> {
    let first = &regions[0];
    let (start, prot, max_prot, backing) = (first.start, first.prot, first.max_prot, first.backing);
    let len = regions.iter().map(|r| r.len).sum::<u64>();
    let perms: &[i32] = match backing {
        Backing::Share => &[max_prot, max_prot & !VM_PROT_EXECUTE, prot],
        _ => &[VM_PROT_ALL],
    };
    let flag = match backing {
        Backing::Share => MAP_MEM_VM_SHARE,
        _ => MAP_MEM_VM_COPY,
    };
    // A copy needs to read the pages.
    let unreadable: Vec<&Region> = regions
        .iter()
        .filter(|r| r.backing == Backing::Copy && r.prot & VM_PROT_READ == 0)
        .collect();
    let restore = |opened: &[&Region]| {
        for r in opened {
            // SAFETY: restoring the protection of our own guest memory.
            unsafe { mach_vm_protect(task(), r.start, r.len, 0, r.prot) };
        }
    };
    for (n, r) in unreadable.iter().enumerate() {
        // SAFETY: changing the protection of our own guest memory, restored
        // below.
        if unsafe { mach_vm_protect(task(), r.start, r.len, 0, r.prot | VM_PROT_READ) } != 0 {
            restore(&unreadable[..n]);
            return Err(-(ENOMEM as i64));
        }
    }
    let (mut size, mut port, mut kr, mut max) = (len, 0, -1, 0);
    for &perm in perms.iter().filter(|&&p| p & prot == prot) {
        size = len;
        max = perm;
        // SAFETY: a memory entry for our own mappings.
        kr = unsafe {
            mach_make_memory_entry_64(task(), &mut size, start, perm | flag, &mut port, 0)
        };
        if kr == 0 {
            break;
        }
    }
    restore(&unreadable);
    if kr != 0 || size < len {
        crate::diag!(
            "[linux-abi] fork: no memory entry for {start:#x}..{:#x} (kr {kr:#x})",
            start + len
        );
        if kr == 0 {
            // SAFETY: the entry we just made.
            unsafe { mach_port_deallocate(task(), port) };
        }
        return Err(-(ENOMEM as i64));
    }
    Ok((port, max))
}

pub(super) fn save_regions(w: &mut Writer, regions: &[Region]) {
    w.seq(regions.iter(), |w, r| {
        w.u64(r.start);
        w.u64(r.len);
        w.i32(r.prot);
        w.i32(r.max_prot);
        w.u32(r.backing as u32);
        w.bool(r.joined);
    });
}

/// Map the parent's guest memory at its addresses.
pub(super) fn map_regions(r: &mut Reader, entries: &[Port]) -> Result<(), String> {
    let regions = r.seq(|r| Region {
        start: r.u64(),
        len: r.u64(),
        prot: r.i32(),
        max_prot: r.i32(),
        backing: match r.u32() {
            0 => Backing::Copy,
            1 => Backing::Share,
            _ => Backing::Fresh,
        },
        joined: r.bool(),
    });
    let mut entries = entries.iter();
    let mut i = 0;
    while i < regions.len() {
        let n = run(&regions, i);
        let all = &regions[i..i + n];
        let (g, joined) = (&all[0], &all[1..]);
        i += n;
        // Only the heap window is mapped (reserved) here already.
        let overwrite = if in_window(g.start) {
            VM_FLAGS_OVERWRITE
        } else {
            0
        };
        let flags = VM_FLAGS_FIXED | overwrite;
        if g.prot == VM_PROT_ALL {
            let src = if g.backing == Backing::Fresh {
                None
            } else {
                let Some(&e) = entries.next() else {
                    return Err("fork: fewer memory entries than regions".into());
                };
                Some(e)
            };
            map_jit(g.start, g.len, src)?;
            continue;
        }
        let mut addr = g.start;
        let len = g.len + joined.iter().map(|r| r.len).sum::<u64>();
        // SAFETY (all arms): mapping the parent's memory into our own guest
        // range, which nothing else of ours uses.
        let kr = unsafe {
            match g.backing {
                Backing::Fresh => {
                    let kr = mach_vm_allocate(task(), &mut addr, len, flags);
                    if kr == 0 {
                        reprotect(VM_PROT_DEFAULT, all)
                    } else {
                        kr
                    }
                }
                b => {
                    let Some(&e) = entries.next() else {
                        return Err("fork: fewer memory entries than regions".into());
                    };
                    let inherit = match b {
                        Backing::Share => VM_INHERIT_SHARE,
                        _ => VM_INHERIT_COPY,
                    };
                    let kr = map_entry(&mut addr, len, flags, e, g.prot, g.max_prot, inherit);
                    if kr == 0 && !joined.is_empty() {
                        // The mapping has the first region's protection.
                        reprotect(g.prot, joined)
                    } else {
                        kr
                    }
                }
            }
        };
        if kr != 0 {
            return Err(format!(
                "fork: cannot map {:#x}..{:#x} (kr {kr:#x})",
                g.start,
                g.start + len
            ));
        }
    }
    Ok(())
}

/// Give each of `regions`, mapped with protection `mapped`, its own,
/// one call for each span of adjacent regions of one protection.
fn reprotect(mapped: i32, regions: &[Region]) -> Kr {
    let mut i = 0;
    while i < regions.len() {
        let (start, prot) = (regions[i].start, regions[i].prot);
        let n = regions[i..].iter().take_while(|r| r.prot == prot).count();
        let len = regions[i..i + n].iter().map(|r| r.len).sum::<u64>();
        i += n;
        if prot == mapped {
            continue;
        }
        // SAFETY: our own mapping of the parent's copy.
        let kr = unsafe { mach_vm_protect(task(), start, len, 0, prot) };
        if kr != 0 {
            return kr;
        }
    }
    0
}

/// Map memory entry `e` at `addr` with protection `prot`. Execute is
/// added after the mapping: a page faulted through an entry mapped
/// executable is taken from every other mapping of it on each fault, so
/// the processes sharing a library's code would refault it endlessly
/// (#444). Code made executable with mprotect has no such cost.
pub(super) fn map_entry(
    addr: &mut u64,
    len: u64,
    flags: i32,
    e: Port,
    prot: i32,
    max: i32,
    inherit: u32,
) -> Kr {
    // SAFETY: the caller owns the target range.
    unsafe {
        let kr = mach_vm_map(
            task(),
            addr,
            len,
            0,
            flags,
            e,
            0,
            0,
            prot & !VM_PROT_EXECUTE,
            max,
            inherit,
        );
        if kr == 0 && prot & VM_PROT_EXECUTE != 0 {
            mach_vm_protect(task(), *addr, len, 0, prot)
        } else {
            kr
        }
    }
}

/// JIT memory (RWX, `jit`): a fresh `MAP_JIT` mapping at the parent's
/// address, filled from the parent's copy `src`.
fn map_jit(start: u64, len: u64, src: Option<Port>) -> Result<(), String> {
    let mut tmp = 0;
    if let Some(e) = src {
        // SAFETY: mapping the parent's copy anywhere, to read it.
        let kr = unsafe {
            mach_vm_map(
                task(),
                &mut tmp,
                len,
                0,
                VM_FLAGS_ANYWHERE,
                e,
                0,
                0,
                VM_PROT_READ,
                VM_PROT_READ,
                VM_INHERIT_COPY,
            )
        };
        if kr != 0 {
            return Err(format!(
                "fork: cannot read JIT memory at {start:#x} (kr {kr:#x})"
            ));
        }
    }
    let r = crate::sys::jit::map_at(start, len, (tmp != 0).then_some(tmp as *const u8));
    if tmp != 0 {
        // SAFETY: the view mapped above.
        unsafe { mach_vm_deallocate(task(), tmp, len) };
    }
    r.map_err(|e| format!("fork: cannot map JIT memory at {start:#x} ({e})"))
}
