//! A process's memory map, from the host's regions.

use super::*;

/// A mapping as `maps` and `smaps` show it.
pub(in crate::sys) struct Vma {
    pub region: vmmap::Region,
    pub offset: u64,
    pub dev: u64,
    pub ino: u64,
    /// Its name in the line, if any.
    pub name: String,
    /// Mapped from a file of the guest.
    pub file: bool,
    /// A memfd's memory.
    pub shmem: bool,
}

impl Vma {
    /// Append directly to the report, preserving the name column per line.
    pub(in crate::sys) fn write_header(&self, out: &mut String) {
        use std::fmt::Write;
        let at = out.len();
        let r = &self.region;
        let prot = r.prot;
        let perms = [
            if prot & 1 != 0 { 'r' } else { '-' },
            if prot & 2 != 0 { 'w' } else { '-' },
            if prot & 4 != 0 { 'x' } else { '-' },
            if r.shared { 's' } else { 'p' },
        ];
        let [read, write, exec, sharing] = perms;
        write!(
            out,
            "{:08x}-{:08x} {read}{write}{exec}{sharing} {:08x} {:02x}:{:02x} {}",
            r.start,
            r.end,
            self.offset,
            (self.dev >> 24) & 0xff,
            self.dev & 0xff_ffff,
            self.ino
        )
        .unwrap();
        if !self.name.is_empty() {
            push_name(out, at, &self.name);
        }
        out.push('\n');
    }
}

/// Linux-format `/proc/self/maps` from the VM map.
pub(in crate::sys) fn maps() -> String {
    let regions = vmas();
    let mut out = String::with_capacity(regions.len() * 80);
    for v in regions {
        v.write_header(&mut out);
    }
    out
}

/// This process's mappings, from the VM map.
pub(in crate::sys) fn vmas() -> Vec<Vma> {
    // First-fit allocation concentrates small mappings near the arena base.
    vmas_with_probe(crate::sys::arena::LO + (1 << 30))
}

pub(super) fn vmas_with_probe(probe: u64) -> Vec<Vma> {
    // Darwin returns a vnode path one region at a time. Walk the guest
    // arena while decoding the lower host mappings. Never split a mapping
    // and count its resident pages on both sides of the boundary.
    let split = crate::sys::arena::LO;
    if vmmap::info_at(split).is_none_or(|r| r.start < split) {
        return vmas_in(0, u64::MAX);
    }
    std::thread::scope(|scope| {
        let Ok(worker) = std::thread::Builder::new().spawn_scoped(scope, move || {
            let serial = || [vmmap::regions(split, u64::MAX).collect(), Vec::new()];
            let Some(r) = vmmap::info_at(probe).filter(|r| r.start < crate::sys::arena::HI) else {
                return serial();
            };
            let at = if r.start < probe { r.end } else { r.start };
            let Ok(tail) = std::thread::Builder::new()
                .spawn_scoped(scope, move || whole_regions(at, u64::MAX))
            else {
                return serial();
            };
            let head = whole_regions(split, at);
            match (head, tail.join().expect("upper VM map")) {
                (Some(head), Some(tail)) => [head, tail],
                _ => serial(),
            }
        }) else {
            return vmas_in(0, u64::MAX);
        };
        let upper = std::iter::once_with(|| worker.join().expect("guest VM map"))
            .flatten()
            .flatten();
        let kernel = aim_storage::kernfs::kernel_mappings();
        let lower = vmmap::guest_regions(0, split, &kernel);
        describe_regions(lower.chain(upper), &kernel)
    })
}

// A concurrent remap can move an entry across the chosen boundary.
// Darwin reports counts for the entire entry, so retry without the split.
pub(super) fn whole_regions(mut lo: u64, hi: u64) -> Option<Vec<vmmap::Region>> {
    let mut regions = Vec::new();
    while lo < hi {
        let Some(r) = vmmap::region_at(lo) else { break };
        if r.start >= hi {
            break;
        }
        if r.start < lo || r.end <= lo || r.end > hi {
            return None;
        }
        lo = r.end;
        regions.push(r);
    }
    Some(regions)
}

/// This process's mappings in `[lo, hi)`, cut to it.
pub(in crate::sys) fn vmas_in(lo: u64, hi: u64) -> Vec<Vma> {
    let kernel = aim_storage::kernfs::kernel_mappings();
    describe_regions(vmmap::guest_regions(lo, hi, &kernel), &kernel)
}

fn describe_regions(
    regions: impl Iterator<Item = vmmap::Region>,
    kernel: &KernelMappings,
) -> Vec<Vma> {
    let paths = vfs::HostPathView::capture();
    let stack = stack().unwrap_or_default();
    let mut out = Vec::new();
    let mut regions = regions
        .filter(|r| !kernel.contain(r.start, r.end))
        .peekable();
    while let Some(mut r) = regions.next() {
        // The string pages are the top of the stack, mapped from the
        // process record (`procrec`): one `[stack]` with the rest.
        if crate::sys::procrec::is_strings(r.start) {
            r.shared = false;
            r.file = None;
        }
        while let Some(n) = regions.next_if(|n| {
            n.start == r.end && n.prot == r.prot && crate::sys::procrec::is_strings(n.start)
        }) {
            r.end = n.end;
            r.usage.merge(&n.usage);
        }
        let prot = r.prot;
        let (mut offset, mut dev, mut ino, mut name) = (0u64, 0u64, 0u64, String::new());
        // A host file outside the guest's view (linux-run, dyld, host
        // libraries, the process record) reads as anonymous memory: its
        // path is the Mac's, not a file of the guest.
        let mut shmem = false;
        let guest_file = r.file.as_ref().and_then(|(path, st)| {
            crate::xrt::original_guest_path_for(st)
                .or_else(|| paths.as_ref().and_then(|view| view.guest_path(path)))
                .map(|n| {
                    (
                        if r.deleted {
                            n + super::process::DELETED
                        } else {
                            n
                        },
                        st.dev,
                        st.ino,
                    )
                })
        });
        if let Some((n, d, i)) = guest_file {
            // A fork child's copy of a private file mapping reports
            // offset 0 (`copies`).
            offset = crate::sys::copies::offset(r.start).unwrap_or(r.offset);
            dev = d;
            ino = i;
            name = n;
        } else if let Some((c, off)) = crate::sys::copies::find(r.start) {
            offset = off;
            dev = c.dev;
            ino = c.ino;
            shmem = c.host.as_os_str().is_empty();
            name = c.guest;
        } else if r.start < stack.hi && stack.lo < r.end && prot != 0 {
            name = "[stack]".into();
        } else if let Some(n) = crate::vdso::name_of(r.start) {
            name = n.into();
        } else if let Some(n) = crate::sys::memfd::anon_name(r.start) {
            name = n;
            shmem = true;
        }
        // `get_vma_name`: an anonymous mapping that is no stack or vDSO
        // shows its name, and Linux's VMAs end where the name changes.
        let pieces = if name.is_empty() && !shmem {
            crate::sys::vma_names::pieces(r.start, r.end)
        } else {
            Vec::new()
        };
        if pieces.is_empty() {
            out.push(Vma {
                offset,
                dev,
                ino,
                region: r,
                name,
                file: ino != 0,
                shmem,
            });
            continue;
        }
        let pages = (r.end - r.start) / crate::sys::mem::PAGE;
        for (start, end, n) in pieces {
            let piece = vmmap::Region {
                start,
                end,
                prot: r.prot,
                shared: r.shared,
                offset: r.offset,
                file: r.file.clone(),
                deleted: r.deleted,
                usage: r.usage.share((end - start) / crate::sys::mem::PAGE, pages),
            };
            let name = match n {
                Some(n) if r.shared => format!("[anon_shmem:{n}]"),
                Some(n) => format!("[anon:{n}]"),
                None => String::new(),
            };
            out.push(Vma {
                offset,
                dev,
                ino,
                region: piece,
                name,
                file: false,
                shmem: false,
            });
        }
    }
    out
}

/// A mapping's name after its `maps` line, from column 73 on.
pub(in crate::sys) fn push_name(line: &mut String, start: usize, name: &str) {
    line.extend(std::iter::repeat_n(
        ' ',
        73usize.saturating_sub(line.len() - start).max(1),
    ));
    line.push_str(name);
}
