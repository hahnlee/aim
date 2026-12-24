//! `/proc/<pid>/smaps` and `smaps_rollup` (proc(5); Linux 6.12's
//! fs/proc/task_mmu.c, `show_smap` and `show_smaps_rollup`), from the page
//! counts Darwin keeps of each VM map entry ([`vmmap::Usage`]).
//!
//! Linux accounts page by page: a page one page table maps is private, one
//! that n map is shared, and 1/n of it is in each mapper's Pss. Darwin
//! counts per entry, so the accounting is approximated:
//!
//! - Whether resident pages are shared follows the entry's share mode: all
//!   private (`SM_PRIVATE`, `SM_LARGE_PAGE`) or all shared (the shared
//!   modes). Copied on write (`SM_COW`), the pages of a top object only
//!   this entry references and those a shadow keeps for it alone are
//!   private, the rest shared.
//! - A shared page's mappers are the references to the entry's objects,
//!   less a file's own (as xnu's `fill_procregioninfo` discounts it). A
//!   reference that is no mapping (a memory entry's, say) counts too, so
//!   Pss of shared memory can be lower than Linux's. With one left the
//!   pages are private.
//! - Darwin counts dirty pages but does not place them: they go to the
//!   private pages first (a copied page is a written one), then to the
//!   shared.
//! - Swap is the pages in Darwin's compressor, as Android's zram holds
//!   them; SwapPss divides them by the mappers of a shared entry.
//! - Anonymous is all of an anonymous private mapping and, of a private
//!   mapping of a file, its private dirty pages (the copies writes made).
//!   Shared anonymous memory and memfds are shmem, as on Linux.
//! - Referenced is the resident pages `mincore` finds referenced.
//! - LazyFree is 0: Darwin's MADV_FREE leaves pages clean, not apart.
//! - Nothing merges pages (KSM) or maps huge pages (THP, hugetlb): 0, and
//!   THPeligible 0.
//! - VmFlags has what the protections, sharing, the stack and mlock tell.

use std::fmt::Write;

use super::mem::PAGE;
use super::procfs::{self, Vma};
use super::vmmap::{SM_COW, SM_EMPTY, SM_LARGE_PAGE, SM_PRIVATE, Usage};

/// Pss is kept in bytes with this many fractional bits, as Linux keeps it.
const PSS_SHIFT: u32 = 12;

/// What memory a mapping holds, as Linux sorts its Pss in the rollup.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Kind {
    Anon,
    File,
    Shmem,
}

/// A mapping's sizes, or the rollup's, in bytes; the Pss sizes and Locked
/// in bytes << `PSS_SHIFT`.
#[derive(Debug, Default, PartialEq)]
struct Stats {
    rss: u64,
    pss: u64,
    pss_dirty: u64,
    pss_anon: u64,
    pss_file: u64,
    pss_shmem: u64,
    shared_clean: u64,
    shared_dirty: u64,
    private_clean: u64,
    private_dirty: u64,
    referenced: u64,
    anonymous: u64,
    swap: u64,
    swap_pss: u64,
    locked: u64,
}

impl Stats {
    fn add(&mut self, s: &Stats) {
        self.rss += s.rss;
        self.pss += s.pss;
        self.pss_dirty += s.pss_dirty;
        self.pss_anon += s.pss_anon;
        self.pss_file += s.pss_file;
        self.pss_shmem += s.pss_shmem;
        self.shared_clean += s.shared_clean;
        self.shared_dirty += s.shared_dirty;
        self.private_clean += s.private_clean;
        self.private_dirty += s.private_dirty;
        self.referenced += s.referenced;
        self.anonymous += s.anonymous;
        self.swap += s.swap;
        self.swap_pss += s.swap_pss;
        self.locked += s.locked;
    }
}

/// The sizes of a mapping with Darwin's counts `u`: of `kind`, mapped
/// private or shared, from a host file (whose pager holds a reference) or
/// not, with `referenced` of its pages referenced.
fn account(u: &Usage, kind: Kind, private_map: bool, host_file: bool, referenced: u64) -> Stats {
    let r = u.resident;
    let (private, mappers) = match u.share_mode {
        SM_PRIVATE | SM_LARGE_PAGE | SM_EMPTY => (r, 1),
        SM_COW => (
            (u.private_resident + u.shared_now_private).min(r),
            u.ref_count.max(2),
        ),
        _ => {
            let m = u.ref_count.saturating_sub(host_file as u32).max(1);
            (if m == 1 { r } else { 0 }, m)
        }
    };
    let mappers = mappers as u64;
    let shared = r - private;
    let dirty = u.dirtied.min(r);
    let private_dirty = dirty.min(private);
    let shared_dirty = dirty - private_dirty;
    let bytes = |pages: u64| pages * PAGE;
    let pss = |private: u64, shared: u64| {
        (bytes(private) << PSS_SHIFT) + (bytes(shared) << PSS_SHIFT) / mappers
    };
    let all = pss(private, shared);
    let anonymous = match kind {
        Kind::Anon => r,
        _ if private_map => private_dirty,
        _ => 0,
    };
    let anon_pss = if kind == Kind::Anon {
        all
    } else {
        (bytes(anonymous) << PSS_SHIFT).min(all)
    };
    let swap_mappers = if matches!(u.share_mode, SM_PRIVATE | SM_LARGE_PAGE | SM_EMPTY | SM_COW) {
        1
    } else {
        mappers
    };
    Stats {
        rss: bytes(r),
        pss: all,
        pss_dirty: pss(private_dirty, shared_dirty),
        pss_anon: anon_pss,
        pss_file: if kind == Kind::File {
            all - anon_pss
        } else {
            0
        },
        pss_shmem: if kind == Kind::Shmem {
            all - anon_pss
        } else {
            0
        },
        shared_clean: bytes(shared - shared_dirty),
        shared_dirty: bytes(shared_dirty),
        private_clean: bytes(private - private_dirty),
        private_dirty: bytes(private_dirty),
        referenced: bytes(referenced.min(r)),
        anonymous: bytes(anonymous),
        swap: bytes(u.swapped_out),
        swap_pss: (bytes(u.swapped_out) << PSS_SHIFT) / swap_mappers,
        locked: if u.wired { all } else { 0 },
    }
}

const CHUNK_PAGES: usize = 256;
type PageBuffer = [libc::c_char; CHUNK_PAGES];

/// The resident pages of `[start, end)` of this process that `mincore`
/// finds referenced (by this process or another).
fn referenced(mut start: u64, end: u64, resident: u64, scratch: &mut PageBuffer) -> u64 {
    let mut count = 0;
    // account caps Referenced at the resident count from the VM walk.
    // Sparse reservations often reach that bound in the first chunk.
    while start < end && count < resident {
        let len = (end - start).min(scratch.len() as u64 * PAGE);
        // SAFETY: scratch holds one byte per page of this page-aligned range.
        if unsafe { libc::mincore(start as *const _, len as usize, scratch.as_mut_ptr()) } != 0 {
            return 0;
        }
        count += count_referenced(&scratch[..(len / PAGE) as usize]);
        start += len;
    }
    count
}

fn kind(v: &Vma) -> Kind {
    if v.shmem || (!v.file && v.region.shared) {
        Kind::Shmem
    } else if v.file {
        Kind::File
    } else {
        Kind::Anon
    }
}

fn count_referenced(pages: &[libc::c_char]) -> u64 {
    let flags = libc::MINCORE_REFERENCED | libc::MINCORE_REFERENCED_OTHER;
    pages
        .iter()
        .filter(|&&b| b as i32 & libc::MINCORE_INCORE != 0 && b as i32 & flags != 0)
        .count() as u64
}

/// Split large page scans at a VMA boundary. Only mappings with resident
/// pages need mincore. Keep workers local to this read so no idle host
/// thread survives into a later guest fork.
fn mapping_stats(vmas: &[Vma]) -> Vec<Stats> {
    let mut batches = Vec::new();
    let mut start = 0;
    let mut pages = 0;
    let mut total = 0;
    for (i, v) in vmas.iter().enumerate() {
        let r = &v.region;
        if r.usage.resident == 0 {
            continue;
        }
        let n = (r.end - r.start) / PAGE;
        if pages != 0 && pages + n > 8 * CHUNK_PAGES as u64 {
            batches.push((pages, &vmas[start..i]));
            start = i;
            pages = 0;
        }
        pages += n;
        total += n;
    }
    if batches.is_empty() || total < 32 * CHUNK_PAGES as u64 {
        return scan_stats(vmas);
    }
    batches.push((pages, &vmas[start..]));
    let workers = if total >= 128 * CHUNK_PAGES as u64 {
        4
    } else {
        2
    };
    scan_batches(&batches, workers)
}

// Sparse mappings can finish early. Take the largest remaining batch
// first, but publish the results in the original address order.
fn scan_batches(batches: &[(u64, &[Vma])], workers: usize) -> Vec<Stats> {
    use std::sync::{Mutex, OnceLock};
    let results: Vec<_> = batches.iter().map(|_| OnceLock::new()).collect();
    let mut order: Vec<_> = (0..batches.len()).collect();
    order.sort_unstable_by_key(|&i| batches[i].0);
    let queue = Mutex::new(order);
    let scan = || loop {
        let Some(i) = queue.lock().unwrap().pop() else {
            break;
        };
        results[i].set(scan_stats(batches[i].1)).unwrap();
    };
    std::thread::scope(|scope| {
        for _ in 1..workers.min(batches.len()) {
            if std::thread::Builder::new()
                .spawn_scoped(scope, scan)
                .is_err()
            {
                break;
            }
        }
        scan();
    });
    let mut all = Vec::with_capacity(batches.iter().map(|(_, v)| v.len()).sum());
    for batch in results {
        all.extend(batch.into_inner().unwrap());
    }
    all
}

/// Query adjacent small resident mappings together. Split the page flags
/// at the original VMA boundaries before applying each resident limit.
fn scan_stats(mut vmas: &[Vma]) -> Vec<Stats> {
    let mut scratch = [0; CHUNK_PAGES];
    let mut all = Vec::with_capacity(vmas.len());
    while let Some((v, rest)) = vmas.split_first() {
        let r = &v.region;
        let mut end = r.end;
        let mut n = 1;
        if r.usage.resident != 0 {
            for next in rest {
                let next = &next.region;
                if next.start != end
                    || next.usage.resident == 0
                    || next.end - r.start > CHUNK_PAGES as u64 * PAGE
                {
                    break;
                }
                end = next.end;
                n += 1;
            }
        }
        // A mapping may have disappeared since the walk. On failure
        // retry individually so its neighbours still get their counts.
        // SAFETY: the contiguous group fits in scratch, one byte per page.
        if n > 1
            && unsafe {
                libc::mincore(
                    r.start as *const _,
                    (end - r.start) as usize,
                    scratch.as_mut_ptr(),
                )
            } == 0
        {
            for part in &vmas[..n] {
                let lo = ((part.region.start - r.start) / PAGE) as usize;
                let hi = ((part.region.end - r.start) / PAGE) as usize;
                all.push(stats(part, count_referenced(&scratch[lo..hi])));
            }
        } else {
            for part in &vmas[..n] {
                let region = &part.region;
                all.push(stats(
                    part,
                    referenced(
                        region.start,
                        region.end,
                        region.usage.resident,
                        &mut scratch,
                    ),
                ));
            }
        }
        vmas = &vmas[n..];
    }
    all
}

fn stats(v: &Vma, referenced: u64) -> Stats {
    let u = &v.region.usage;
    account(
        u,
        kind(v),
        !v.region.shared,
        v.region.file.is_some(),
        referenced,
    )
}

/// One line of sizes: the label, then kB right-aligned to column 24.
fn put(out: &mut String, label: &str, bytes: u64) {
    // Most counters are zero. The labels are ASCII and end before column 24.
    if bytes >> 10 == 0 {
        out.push_str(label);
        out.push_str(&"                       0 kB\n"[label.len()..]);
        return;
    }
    let kb = bytes >> 10;
    let width = (kb.ilog10() + 1) as usize;
    let pad = (label.len() + 1).max(16).max(24 - width);
    out.push_str(label);
    out.push_str(&"                        "[label.len()..pad]);
    let _ = writeln!(out, "{kb} kB");
}

/// `__show_smap`: the sizes after a mapping's (or the rollup's) header.
fn put_stats(out: &mut String, s: &Stats, rollup: bool) {
    let pss = |v: u64| v >> PSS_SHIFT;
    put(out, "Rss:", s.rss);
    put(out, "Pss:", pss(s.pss));
    put(out, "Pss_Dirty:", pss(s.pss_dirty));
    if rollup {
        put(out, "Pss_Anon:", pss(s.pss_anon));
        put(out, "Pss_File:", pss(s.pss_file));
        put(out, "Pss_Shmem:", pss(s.pss_shmem));
    }
    put(out, "Shared_Clean:", s.shared_clean);
    put(out, "Shared_Dirty:", s.shared_dirty);
    put(out, "Private_Clean:", s.private_clean);
    put(out, "Private_Dirty:", s.private_dirty);
    put(out, "Referenced:", s.referenced);
    put(out, "Anonymous:", s.anonymous);
    for label in [
        "KSM:",
        "LazyFree:",
        "AnonHugePages:",
        "ShmemPmdMapped:",
        "FilePmdMapped:",
        "Shared_Hugetlb:",
        "Private_Hugetlb:",
    ] {
        put(out, label, 0);
    }
    put(out, "Swap:", s.swap);
    put(out, "SwapPss:", pss(s.swap_pss));
    put(out, "Locked:", pss(s.locked));
}

/// `show_smap_vma_flags`: the two-letter names of the mapping's `VM_*`
/// flags in their bits' order.
fn put_vm_flags(out: &mut String, v: &Vma) {
    let (prot, max, shared) = (v.region.prot, v.region.usage.max_prot, v.region.shared);
    let flags = [
        ("rd", prot & 1 != 0),
        ("wr", prot & 2 != 0),
        ("ex", prot & 4 != 0),
        ("sh", shared),
        ("mr", max & 1 != 0),
        ("mw", max & 2 != 0),
        ("me", max & 4 != 0),
        ("ms", shared),
        ("gd", v.name == "[stack]"),
        ("lo", v.region.usage.wired),
    ];
    out.push_str("VmFlags: ");
    for (name, _) in flags.iter().filter(|(_, set)| *set) {
        out.push_str(name);
        out.push(' ');
    }
    out.push('\n');
}

/// This process's `smaps`, or with `rollup` its `smaps_rollup`.
pub(super) fn smaps(rollup: bool) -> String {
    let vmas = procfs::vmas();
    let all = mapping_stats(&vmas);
    if rollup {
        let lo = vmas.first().map_or(0, |v| v.region.start);
        let hi = vmas.last().map_or(0, |v| v.region.end);
        format_rollup(lo, hi, &all)
    } else {
        // Each mapping has 22 size lines of 28 bytes plus its header and flags.
        let mut out = String::with_capacity(vmas.len() * 768);
        for (v, s) in vmas.iter().zip(&all) {
            put_vma(&mut out, v, s);
        }
        out
    }
}

fn put_vma(out: &mut String, v: &Vma, s: &Stats) {
    v.write_header(out);
    put(out, "Size:", v.region.end - v.region.start);
    put(out, "KernelPageSize:", PAGE);
    put(out, "MMUPageSize:", PAGE);
    put_stats(out, s, false);
    out.push_str("THPeligible:           0\n");
    put_vm_flags(out, v);
}

/// `show_smaps_rollup`: a header from the first mapping's start to the last
/// one's end, then every mapping's sizes added up.
fn format_rollup(lo: u64, hi: u64, all: &[Stats]) -> String {
    let mut total = Stats::default();
    for s in all {
        total.add(s);
    }
    let mut out = format!("{lo:08x}-{hi:08x} ---p 00000000 00:00 0");
    procfs::push_name(&mut out, 0, "[rollup]");
    out.push('\n');
    put_stats(&mut out, &total, true);
    out
}

#[cfg(test)]
mod tests {
    use super::super::vmmap::Region;
    use super::*;

    const SM_SHARED: u32 = 4;

    fn usage(share_mode: u32, ref_count: u32, resident: u64, dirtied: u64) -> Usage {
        Usage {
            max_prot: 7,
            share_mode,
            ref_count,
            resident,
            dirtied,
            ..Default::default()
        }
    }

    fn vma(start: u64, pages: u64, prot: u32, shared: bool, name: &str, usage: Usage) -> Vma {
        let region = Region {
            start,
            end: start + pages * PAGE,
            prot,
            shared,
            offset: 0,
            file: None,
            deleted: false,
            usage,
        };
        Vma {
            region,
            offset: 0,
            dev: 0,
            ino: 0,
            name: name.into(),
            file: false,
            shmem: false,
        }
    }

    /// An anonymous private mapping is private and anonymous; its dirty
    /// pages are private dirty, and Pss is Rss.
    #[test]
    fn a_private_anonymous_mapping_is_private() {
        let u = Usage {
            swapped_out: 2,
            ..usage(SM_PRIVATE, 1, 10, 4)
        };
        let s = account(&u, Kind::Anon, true, false, 3);
        assert_eq!(
            (s.rss, s.pss >> PSS_SHIFT, s.pss_anon),
            (10 * PAGE, 10 * PAGE, s.pss)
        );
        assert_eq!(
            (
                s.private_dirty,
                s.private_clean,
                s.shared_clean,
                s.shared_dirty
            ),
            (4 * PAGE, 6 * PAGE, 0, 0)
        );
        assert_eq!((s.anonymous, s.referenced), (10 * PAGE, 3 * PAGE));
        assert_eq!((s.swap, s.swap_pss >> PSS_SHIFT), (2 * PAGE, 2 * PAGE));
    }

    /// After a fork, the pages still shared with the other process count
    /// half; the copies (in the top object) count whole.
    #[test]
    fn copied_on_write_pages_split_into_private_and_shared() {
        let u = Usage {
            private_resident: 3,
            ..usage(SM_COW, 2, 8, 5)
        };
        let s = account(&u, Kind::Anon, true, false, 0);
        assert_eq!((s.private_dirty, s.private_clean), (3 * PAGE, 0));
        assert_eq!((s.shared_dirty, s.shared_clean), (2 * PAGE, 3 * PAGE));
        assert_eq!(s.pss >> PSS_SHIFT, 3 * PAGE + 5 * PAGE / 2);
        assert_eq!(s.pss_dirty >> PSS_SHIFT, 3 * PAGE + 2 * PAGE / 2);
    }

    /// A file three processes map shared: the file's pager reference is
    /// not a mapper, so each has a third of it; none of it is anonymous.
    /// Mapped by one, it is private.
    #[test]
    fn a_shared_file_divides_by_its_mappers() {
        let s = account(&usage(SM_SHARED, 4, 9, 0), Kind::File, false, true, 9);
        assert_eq!(
            (s.shared_clean, s.private_clean, s.anonymous),
            (9 * PAGE, 0, 0)
        );
        assert_eq!(
            (s.pss >> PSS_SHIFT, s.pss_file, s.pss_anon),
            (3 * PAGE, s.pss, 0)
        );
        let one = account(&usage(SM_SHARED, 2, 9, 0), Kind::File, false, true, 0);
        assert_eq!((one.private_clean, one.shared_clean), (9 * PAGE, 0));
    }

    /// A private mapping of a file: its written pages are anonymous
    /// copies, the rest the file's.
    #[test]
    fn a_private_file_mapping_has_its_copies_anonymous() {
        let s = account(&usage(SM_PRIVATE, 1, 6, 2), Kind::File, true, true, 0);
        assert_eq!(
            (
                s.anonymous,
                s.pss_anon >> PSS_SHIFT,
                s.pss_file >> PSS_SHIFT
            ),
            (2 * PAGE, 2 * PAGE, 4 * PAGE)
        );
    }

    #[test]
    fn zero_kilobytes_keep_the_same_columns_as_larger_counts() {
        let mut text = String::new();
        for label in ["Pss:", "Pss_Shmem:", "Private_Hugetlb:"] {
            for bytes in [0, 1023, 1024, 123456789 << 10, u64::MAX] {
                let pad = (label.len() + 1).max(16);
                let expected = format!("{label:<pad$}{:>w$} kB\n", bytes >> 10, w = 24 - pad);
                text.clear();
                put(&mut text, label, bytes);
                assert_eq!(text, expected);
            }
        }
    }

    /// proc(5)'s layout: the `maps` line, the sizes in kB right-aligned to
    /// column 24, THPeligible, then VmFlags with a space after each.
    #[test]
    fn a_mapping_is_shown_as_linux_shows_it() {
        let u = Usage {
            wired: true,
            ..usage(SM_PRIVATE, 1, 2, 1)
        };
        let v = vma(0x7000_0000, 4, 3, false, "[stack]", u);
        let s = account(&u, kind(&v), true, false, 1);
        let mut text = String::new();
        put_vma(&mut text, &v, &s);
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(
            lines[0],
            format!(
                "70000000-70010000 rw-p 00000000 00:00 0{}[stack]",
                " ".repeat(34)
            )
        );
        let mut repeated = text.clone();
        put_vma(&mut repeated, &v, &s);
        assert_eq!(repeated, text.repeat(2));
        assert_eq!(lines[1], "Size:                 64 kB");
        assert_eq!(lines[2], "KernelPageSize:       16 kB");
        assert_eq!(lines[3], "MMUPageSize:          16 kB");
        assert_eq!(lines[4], "Rss:                  32 kB");
        assert_eq!(lines[5], "Pss:                  32 kB");
        assert_eq!(lines[6], "Pss_Dirty:            16 kB");
        let labels: Vec<&str> = lines[1..]
            .iter()
            .map(|l| l.split(':').next().unwrap())
            .collect();
        assert_eq!(
            labels,
            [
                "Size",
                "KernelPageSize",
                "MMUPageSize",
                "Rss",
                "Pss",
                "Pss_Dirty",
                "Shared_Clean",
                "Shared_Dirty",
                "Private_Clean",
                "Private_Dirty",
                "Referenced",
                "Anonymous",
                "KSM",
                "LazyFree",
                "AnonHugePages",
                "ShmemPmdMapped",
                "FilePmdMapped",
                "Shared_Hugetlb",
                "Private_Hugetlb",
                "Swap",
                "SwapPss",
                "Locked",
                "THPeligible",
                "VmFlags"
            ]
        );
        assert!(lines.contains(&"Private_Hugetlb:       0 kB"));
        assert!(lines.contains(&"Locked:               32 kB"));
        assert_eq!(lines[23], "THPeligible:           0");
        assert_eq!(lines[24], "VmFlags: rd wr mr mw me gd lo ");
        assert!(text.ends_with(" \n"));
    }

    /// The rollup's header spans the mappings and its sizes add up, with
    /// Pss sorted into anonymous, file and shmem.
    #[test]
    fn the_rollup_adds_every_mapping() {
        let a = account(&usage(SM_PRIVATE, 1, 2, 2), Kind::Anon, true, false, 0);
        let f = account(&usage(SM_SHARED, 3, 4, 0), Kind::File, false, true, 0);
        let m = account(&usage(SM_PRIVATE, 1, 1, 1), Kind::Shmem, false, true, 0);
        let text = format_rollup(0x1000_0000, 0x7fff_0000, &[a, f, m]);
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(
            lines[0],
            format!(
                "10000000-7fff0000 ---p 00000000 00:00 0{}[rollup]",
                " ".repeat(34)
            )
        );
        assert_eq!(
            &lines[1..7],
            [
                "Rss:                 112 kB",
                "Pss:                  80 kB",
                "Pss_Dirty:            48 kB",
                "Pss_Anon:             32 kB",
                "Pss_File:             32 kB",
                "Pss_Shmem:            16 kB",
            ]
        );
        assert_eq!(lines[7], "Shared_Clean:         64 kB");
        assert_eq!(lines.last(), Some(&"Locked:                0 kB"));
        assert!(!text.contains("VmFlags") && !text.contains("Size:"));
    }

    /// Keeps `pages` touched pages from `start` referenced: under load Darwin
    /// ages the others' reference bits away between two reads.
    fn wire(start: u64, pages: usize) {
        // SAFETY: the caller's live mapping, whose removal unwires it.
        let r = unsafe { libc::mlock(start as *const _, pages * PAGE as usize) };
        assert_eq!(r, 0, "{}", std::io::Error::last_os_error());
    }

    #[test]
    fn large_sparse_scan_preserves_mapping_order_and_counts() {
        // More batches than workers, with the largest batch last in address order.
        let chunks = [8, 24, 16, 32, 8, 40];
        let len = chunks.iter().sum::<usize>() * CHUNK_PAGES * PAGE as usize;
        // SAFETY: reserve anonymous address space and touch only 21 pages.
        let p = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANON,
                -1,
                0,
            )
        };
        assert_ne!(p, libc::MAP_FAILED);
        let mut ranges = Vec::new();
        let mut start = p as u64;
        for (i, chunks) in chunks.into_iter().enumerate() {
            let pages = chunks * CHUNK_PAGES;
            for j in 0..=i {
                // SAFETY: each range has at least six writable pages.
                unsafe { *((start + j as u64 * PAGE) as *mut u8) = 1 };
            }
            wire(start, i + 1);
            let u = usage(SM_PRIVATE, 1, i as u64 + 1, i as u64 + 1);
            ranges.push(vma(start, pages as u64, 3, false, "", u));
            start += pages as u64 * PAGE;
        }
        let parallel = mapping_stats(&ranges);
        let serial = scan_stats(&ranges);
        // SAFETY: all workers have returned and the reservation is still live.
        unsafe { libc::munmap(p, len) };
        assert_eq!(parallel, serial);
    }

    /// This process's own smaps: every mapping parses, and an anonymous
    /// mapping's Rss grows as its pages are touched.
    #[test]
    fn touched_pages_grow_rss() {
        let pages = 2 * CHUNK_PAGES + 1;
        let len = pages * PAGE as usize;
        // SAFETY: a fresh anonymous mapping, unmapped below.
        let p = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANON,
                -1,
                0,
            )
        };
        assert_ne!(p, libc::MAP_FAILED);
        let start = p as u64;
        // Darwin may have joined the mapping to a neighbor: the one
        // containing it.
        let rss = || {
            let text = smaps(false);
            let mut lines = text.lines().skip_while(|l| {
                let (lo, hi) = l
                    .split_once(' ')
                    .and_then(|(r, _)| r.split_once('-'))
                    .unwrap_or(("", ""));
                let range = u64::from_str_radix(lo, 16)
                    .ok()
                    .zip(u64::from_str_radix(hi, 16).ok());
                !range.is_some_and(|(lo, hi)| (lo..hi).contains(&start))
            });
            assert!(lines.next().is_some(), "the mapping is listed");
            let rss = lines.find_map(|l| l.strip_prefix("Rss:")).unwrap();
            rss.trim()
                .strip_suffix(" kB")
                .unwrap()
                .parse::<u64>()
                .unwrap()
        };
        let before = rss();
        for i in 0..32 {
            // SAFETY: within the mapping.
            unsafe { *(p as *mut u8).add(i * PAGE as usize) = 1 };
        }
        assert!(rss() >= before + 32 * PAGE / 1024, "before {before} kB");
        // Touch the single page in the final partial chunk. Compare the
        // bounded scan with one mincore query over the entire mapping.
        let mut scratch = [0; CHUNK_PAGES];
        let end = start + len as u64;
        assert_eq!(referenced(start, end, 0, &mut scratch), 0);
        // SAFETY: the last byte of the mapping made above.
        unsafe { *p.cast::<u8>().add(len - 1) = 1 };
        wire(start, 32);
        wire(end - PAGE, 1);
        let mut full = vec![0; pages];
        // SAFETY: one output byte per page of this live mapping.
        assert_eq!(unsafe { libc::mincore(p, len, full.as_mut_ptr()) }, 0);
        let flags = libc::MINCORE_REFERENCED | libc::MINCORE_REFERENCED_OTHER;
        let expected = full
            .iter()
            .filter(|&&b| b as i32 & libc::MINCORE_INCORE != 0 && b as i32 & flags != 0)
            .count() as u64;
        // Split a live range into two adjacent mappings with different
        // reference counts. Compare the batch with independent queries.
        let pair = [
            vma(end - 4 * PAGE, 2, 3, false, "", usage(SM_PRIVATE, 1, 1, 0)),
            vma(end - 2 * PAGE, 2, 3, false, "", usage(SM_PRIVATE, 1, 1, 0)),
        ];
        let batch = mapping_stats(&pair);
        assert_eq!(scan_batches(&[(1, &pair[..1]), (2, &pair[1..])], 2), batch);
        for (v, actual) in pair.iter().zip(batch) {
            assert_eq!(actual, mapping_stats(std::slice::from_ref(v))[0]);
        }
        for resident in [1, 32, 33, pages as u64] {
            assert_eq!(
                referenced(start, end, resident, &mut scratch).min(resident),
                expected.min(resident)
            );
        }
        let rollup = smaps(true);
        assert!(rollup.lines().nth(1).unwrap().starts_with("Rss:"));
        // SAFETY: the mapping made above.
        unsafe { libc::munmap(p, len) };
    }
}
