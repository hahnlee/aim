//! Program loading as Linux's `binfmt_elf` does it: reserve the image span,
//! place PT_LOAD segments at a load bias honouring their alignment, load the
//! PT_INTERP interpreter the same way, and build the initial stack
//! (argc, argv, envp, auxv).
//!
//! A file with a translation-cache entry (or one with nothing to rewrite) is
//! mapped file-backed: read-only segments shared, writable ones
//! copy-on-write. Anything else is copied and rewritten before it becomes
//! executable (see `xrt`), and a BoringSSL FIPS module in it gets its
//! integrity hash recomputed (see `xlate::fips`).

use crate::sys::verified_source::VerifiedSource;
use std::collections::BTreeMap;
use std::ffi::CStr;
use std::os::fd::AsRawFd;
use std::path::Path;

use crate::elf::{self, PF_R, PF_W, PF_X, PT_INTERP, PT_LOAD, PT_PHDR};
use crate::{patch, xlate, xrt};

pub const PAGE: u64 = 16384;

fn page_down(v: u64) -> u64 {
    v & !(PAGE - 1)
}
fn page_up(v: u64) -> u64 {
    (v + PAGE - 1) & !(PAGE - 1)
}

#[derive(Debug)]
pub struct Image {
    pub bias: u64,
    pub entry: u64,
    pub phdr: u64,
    pub phnum: u64,
    /// The PT_LOAD headers, as read from the file.
    pub loads: Vec<elf::Phdr>,
    pub end: u64,
    pub interp: Option<String>,
    /// Where the code came from (translation cache, original, load time).
    pub source: String,
    /// Sites rewritten at load time (zero for file-backed images).
    pub stats: patch::PatchStats,
}

fn prot_of(flags: u32) -> i32 {
    let mut p = 0;
    if flags & PF_R != 0 {
        p |= libc::PROT_READ;
    }
    if flags & PF_W != 0 {
        p |= libc::PROT_WRITE;
    }
    if flags & PF_X != 0 {
        p |= libc::PROT_EXEC;
    }
    p
}

trait KernelRead {
    fn read_exact_at(&self, bytes: &mut [u8], offset: u64) -> Result<(), crate::errno::Errno>;
}
impl KernelRead for VerifiedSource {
    fn read_exact_at(&self, bytes: &mut [u8], offset: u64) -> Result<(), crate::errno::Errno> {
        self.read_exact_at(bytes, offset)
    }
}
impl KernelRead for xrt::VerifiedArtifact {
    fn read_exact_at(&self, bytes: &mut [u8], offset: u64) -> Result<(), crate::errno::Errno> {
        self.read_exact_at(bytes, offset)
    }
}
struct Headers {
    hdr: elf::Header,
    phdrs: Vec<elf::Phdr>,
    loads: Vec<elf::Phdr>,
    lo: u64,
    hi: u64,
    align: u64,
}

// Translated images can place the table in a new segment after the original ELF.
fn read_phdrs(
    file: &dyn KernelRead,
    hdr: &elf::Header,
) -> Result<Vec<elf::Phdr>, crate::errno::Errno> {
    let mut table = vec![0; hdr.e_phnum as usize * 56];
    file.read_exact_at(&mut table, hdr.e_phoff)?;
    Ok(elf::parse_phdr_table(&table))
}

fn read_headers(file: &dyn KernelRead, name: &str) -> Result<Headers, String> {
    let mut head = [0u8; 64];
    file.read_exact_at(&mut head, 0)
        .map_err(|e| format!("{name}: {e}"))?;
    let hdr = elf::parse_header(&head).map_err(|e| format!("{name}: {e}"))?;
    let phdrs = read_phdrs(file, &hdr).map_err(|e| format!("{name}: {e}"))?;
    validate_kernel_loads(&phdrs).map_err(|error| format!("{name}: Linux errno {error}"))?;
    let loads: Vec<_> = phdrs
        .iter()
        .filter(|p| p.p_type == PT_LOAD)
        .copied()
        .collect();
    if loads.is_empty() {
        return Err(format!("{name}: no PT_LOAD segments"));
    }
    let lo = page_down(loads.iter().map(|p| p.p_vaddr).min().unwrap());
    let hi = page_up(loads.iter().map(|p| p.p_vaddr + p.p_memsz).max().unwrap());
    let align = loads.iter().map(|p| p.p_align).max().unwrap().max(PAGE);
    if !align.is_power_of_two() {
        return Err(format!(
            "{name}: PT_LOAD alignment {align:#x} is not a power of two"
        ));
    }
    Ok(Headers {
        hdr,
        phdrs,
        loads,
        lo,
        hi,
        align,
    })
}

/// Reserve the whole span (plus alignment slack for ET_DYN), like the
/// kernel's total_mapping_size reservation. Returns the load bias.
fn reserve(h: &Headers, name: &str) -> Result<u64, String> {
    let span = h.hi - h.lo;
    if h.hdr.e_type == elf::ET_DYN {
        let r = crate::sys::map_guest_anon(span + h.align, libc::PROT_NONE)
            .map_err(|_| format!("{name}: cannot reserve {span:#x} bytes"))?;
        let start = (r + h.align - 1) & !(h.align - 1);
        // SAFETY: trimming our own reservation.
        unsafe {
            if start > r {
                libc::munmap(r as *mut _, (start - r) as usize);
            }
            let tail = r + span + h.align - (start + span);
            if tail > 0 {
                libc::munmap((start + span) as *mut _, tail as usize);
            }
        }
        Ok(start - h.lo)
    } else {
        // SAFETY: ET_EXEC must live at its link address.
        let r = unsafe {
            libc::mmap(
                h.lo as *mut _,
                span as usize,
                libc::PROT_NONE,
                libc::MAP_PRIVATE | libc::MAP_ANON,
                -1,
                0,
            )
        };
        if r as u64 != h.lo {
            return Err(format!(
                "{name}: ET_EXEC range {:#x} is not available",
                h.lo
            ));
        }
        Ok(0)
    }
}

/// Whether every PT_LOAD can be mapped from the file page by page.
fn file_mappable(h: &Headers) -> bool {
    h.loads
        .iter()
        .all(|p| p.p_align >= PAGE && p.p_vaddr % PAGE == p.p_offset % PAGE)
        && h.loads
            .windows(2)
            .all(|w| page_up(w[0].p_vaddr + w[0].p_memsz) <= page_down(w[1].p_vaddr))
}

/// Map an ELF file from the host path `host`; `name` labels it in diagnostics.
pub fn load_elf(host: &CStr, name: &str) -> Result<Image, String> {
    let path = host.to_str().map_err(|e| e.to_string())?;
    let original =
        VerifiedSource::open(host, true).map_err(|error| format!("{name}: Linux errno {error}"))?;
    if original.protected() {
        let original = std::sync::Arc::new(original);
        let length = original
            .len()
            .map_err(|error| format!("{name}: Linux errno {error}"))?;
        let plan = xrt::prepare_verified_exec(original.clone(), Path::new(path), 0, length)
            .map_err(|error| format!("{name}: Linux errno {error}"))?;
        match plan {
            xrt::VerifiedExecPlan::Translated(artifact) => {
                let h = read_headers(artifact.as_ref(), name)?;
                if !file_mappable(&h) {
                    return Err(format!(
                        "{name}: authenticated derivative segments cannot be mapped"
                    ));
                }
                let bias = reserve(&h, name)?;
                map_verified_segments(
                    &original,
                    &h,
                    bias,
                    name,
                    Some(crate::sys::VerityDerivative::Artifact(artifact.clone())),
                )?;
                return finish(
                    artifact.as_ref(),
                    h,
                    bias,
                    name,
                    "authenticated derivative demand pages".into(),
                    patch::PatchStats::default(),
                );
            }
            xrt::VerifiedExecPlan::Identity(_) => {
                let h = read_headers(original.as_ref(), name)?;
                if file_mappable(&h) {
                    let bias = reserve(&h, name)?;
                    map_verified_segments(&original, &h, bias, name, None)?;
                    return finish(
                        original.as_ref(),
                        h,
                        bias,
                        name,
                        "authenticated original demand pages".into(),
                        patch::PatchStats::default(),
                    );
                }
            }
            xrt::VerifiedExecPlan::Rewrite(plan) => {
                let h = read_headers(original.as_ref(), name)?;
                let bias = reserve(&h, name)?;
                let (pages, stats) =
                    crate::sys::VerityRewritePages::prepare(plan, bias, bias + h.lo, bias + h.hi)
                        .map_err(|error| format!("{name}: authenticated rewrite plan: {error}"))?;
                if file_mappable(&h) {
                    map_verified_segments(
                        &original,
                        &h,
                        bias,
                        name,
                        Some(crate::sys::VerityDerivative::Rewrite(pages)),
                    )?;
                } else {
                    let pages = crate::sys::VerityComposedPages::new(pages)
                        .map_err(|error| format!("{name}: composed rewrite layout: {error}"))?;
                    let source = original
                        .mapping_source(Some((0, h.hi - h.lo)))
                        .map_err(|error| format!("{name}: Linux errno {error}"))?
                        .ok_or_else(|| format!("{name}: composed source missing"))?;
                    let source = std::sync::Arc::try_unwrap(source)
                        .map_err(|_| format!("{name}: composed source aliased"))?;
                    crate::sys::verity_composed(bias + h.lo, source, pages)
                        .map_err(|error| format!("{name}: composed rewrite map: {error}"))?;
                }
                return finish(
                    original.as_ref(),
                    h,
                    bias,
                    name,
                    "authenticated rewrite demand pages".into(),
                    stats,
                );
            }
        }
        let h = read_headers(original.as_ref(), name)?;
        let bias = reserve(&h, name)?;
        let stats = map_copied(&original, &h, bias, name)?;
        return finish(
            original.as_ref(),
            h,
            bias,
            name,
            "authenticated load-time rewrite".into(),
            stats,
        );
    }
    if !original.protected()
        && let xrt::LoaderSource::File(mapped, what) = xrt::loader_source(Path::new(path))
    {
        let file = VerifiedSource::open(
            &std::ffi::CString::new(mapped.as_os_str().as_encoded_bytes())
                .map_err(|e| e.to_string())?,
            false,
        )
        .map_err(|e| format!("{name}: Linux errno {e}"))?;
        let h = read_headers(&file, name)?;
        if file_mappable(&h) {
            let bias = reserve(&h, name)?;
            map_file_backed(&file, &h, bias, name)?;
            xrt::note_mapped(&mapped, name);
            let source = format!("{what}: {}", mapped.display());
            return finish(&file, h, bias, name, source, patch::PatchStats::default());
        }
    }
    let file = original;
    let h = read_headers(&file, name)?;
    let bias = reserve(&h, name)?;
    let stats = map_copied(&file, &h, bias, name)?;
    for p in h.loads.iter().filter(|p| p.p_filesz > 0) {
        let start = page_down(bias + p.p_vaddr);
        let len = page_up(bias + p.p_vaddr + p.p_filesz) - start;
        crate::sys::note_copy(start, len, Path::new(path), name, page_down(p.p_offset));
    }
    finish(&file, h, bias, name, "load-time rewrite".into(), stats)
}

fn map_verified_segments(
    original: &VerifiedSource,
    h: &Headers,
    bias: u64,
    name: &str,
    derivative: Option<crate::sys::VerityDerivative>,
) -> Result<(), String> {
    for segment in &h.loads {
        let start = page_down(bias + segment.p_vaddr);
        let file_end = bias + segment.p_vaddr + segment.p_filesz;
        let mem_end = page_up(bias + segment.p_vaddr + segment.p_memsz);
        let protection = prot_of(segment.p_flags);
        if segment.p_filesz > 0 {
            let length = page_up(file_end) - start;
            let offset = page_down(segment.p_offset);
            let file_bytes = segment.p_offset - offset + segment.p_filesz;
            let source = original
                .mapping_source(Some((offset, offset + file_bytes)))
                .map_err(|error| format!("{name}: Linux errno {error}"))?
                .ok_or_else(|| format!("{name}: verified mapping owner missing"))?;
            let source = std::sync::Arc::try_unwrap(source)
                .map_err(|_| format!("{name}: mapping owner aliased before admission"))?;
            let source = match &derivative {
                Some(crate::sys::VerityDerivative::Artifact(artifact)) => {
                    source.with_derivative(artifact.clone())
                }
                Some(crate::sys::VerityDerivative::Rewrite(pages)) => {
                    source.with_rewrite(pages.clone())
                }
                Some(crate::sys::VerityDerivative::Composed(_)) => {
                    return Err(format!(
                        "{name}: composed image requires its whole-image mapping owner"
                    ));
                }
                None => Ok(source),
            }
            .map_err(|error| format!("{name}: derivative owner: {error}"))?;
            crate::sys::verity_segment(
                start,
                length,
                offset,
                file_bytes,
                protection,
                std::sync::Arc::new(source),
            )
            .map_err(|error| format!("{name}: verified segment: {error}"))?;
        }
        let bss = if segment.p_filesz > 0 {
            page_up(file_end)
        } else {
            start
        };
        if mem_end > bss {
            let result = unsafe {
                libc::mmap(
                    bss as *mut _,
                    (mem_end - bss) as usize,
                    protection,
                    libc::MAP_PRIVATE | libc::MAP_ANON | libc::MAP_FIXED,
                    -1,
                    0,
                )
            };
            if result == libc::MAP_FAILED {
                return Err(format!(
                    "{name}: cannot map anonymous bss: {}",
                    std::io::Error::last_os_error()
                ));
            }
        }
    }
    Ok(())
}

fn map_file_backed(
    file: &VerifiedSource,
    h: &Headers,
    bias: u64,
    name: &str,
) -> Result<(), String> {
    let fd = file.as_raw_fd();
    for p in &h.loads {
        let start = page_down(bias + p.p_vaddr);
        let file_end = bias + p.p_vaddr + p.p_filesz;
        let mem_end = page_up(bias + p.p_vaddr + p.p_memsz);
        let writable = p.p_flags & PF_W != 0;
        if p.p_filesz > 0 {
            let len = page_up(file_end) - start;
            let (initial, flags) = if writable {
                (libc::PROT_READ | libc::PROT_WRITE, libc::MAP_PRIVATE)
            } else {
                // Read-only first: Darwin refuses PROT_EXEC on an unsigned
                // file mapping but allows mprotect to it (ADR 0012,
                // "Platform probes").
                (libc::PROT_READ, libc::MAP_SHARED)
            };
            // SAFETY: mapping the file inside our reservation.
            let r = unsafe {
                libc::mmap(
                    start as *mut _,
                    len as usize,
                    initial,
                    flags | libc::MAP_FIXED,
                    fd,
                    page_down(p.p_offset) as i64,
                )
            };
            if r == libc::MAP_FAILED {
                return Err(format!(
                    "{name}: cannot map segment at {start:#x}: {}",
                    std::io::Error::last_os_error()
                ));
            }
            if writable && page_up(file_end) > file_end {
                // SAFETY: zeroing the start of bss in the private page.
                unsafe {
                    std::ptr::write_bytes(
                        file_end as *mut u8,
                        0,
                        (page_up(file_end) - file_end) as usize,
                    )
                };
            }
        }
        let anon_start = if p.p_filesz > 0 {
            page_up(file_end)
        } else {
            start
        };
        if mem_end > anon_start {
            // SAFETY: anonymous bss inside our reservation.
            let r = unsafe {
                libc::mmap(
                    anon_start as *mut _,
                    (mem_end - anon_start) as usize,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_PRIVATE | libc::MAP_ANON | libc::MAP_FIXED,
                    -1,
                    0,
                )
            };
            if r == libc::MAP_FAILED {
                return Err(format!("{name}: cannot map bss at {anon_start:#x}"));
            }
        }
        let prot = prot_of(p.p_flags);
        // SAFETY: final protection of the segment we mapped.
        if unsafe { libc::mprotect(start as *mut _, (mem_end - start) as usize, prot) } != 0 {
            return Err(format!(
                "{name}: mprotect {start:#x} failed: {}",
                std::io::Error::last_os_error()
            ));
        }
    }
    Ok(())
}

/// Copy the segments into anonymous memory and rewrite the code before it
/// becomes executable (the no-cache path).
fn map_copied(
    file: &VerifiedSource,
    h: &Headers,
    bias: u64,
    name: &str,
) -> Result<patch::PatchStats, String> {
    let span = h.hi - h.lo;
    // Populate: every page writable while file contents are copied in.
    // SAFETY: remapping inside our reservation.
    let r = unsafe {
        libc::mmap(
            (bias + h.lo) as *mut _,
            span as usize,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANON | libc::MAP_FIXED,
            -1,
            0,
        )
    };
    if r == libc::MAP_FAILED {
        return Err(format!("{name}: cannot map image"));
    }
    // Pages between segments stay inaccessible, as with the kernel loader.
    let mut page_prot: BTreeMap<u64, i32> = BTreeMap::new();
    for p in &h.loads {
        let dst = bias + p.p_vaddr;
        // SAFETY: dst..dst+memsz lies within the RW mapping above.
        let seg = unsafe { std::slice::from_raw_parts_mut(dst as *mut u8, p.p_filesz as usize) };
        file.read_exact_at(seg, p.p_offset)
            .map_err(|e| format!("{name}: {e}"))?;
        let mut pg = page_down(dst);
        while pg < dst + p.p_memsz {
            *page_prot.entry(pg).or_insert(0) |= prot_of(p.p_flags);
            pg += PAGE;
        }
    }
    // Sites from the translator's code/data identification; a blind scan of
    // the executable segments only if the file cannot be analyzed.
    let len = file
        .len()
        .map_err(|error| format!("{name}: Linux errno {error}"))?;
    let whole = file
        .read_exact_vec(0, len as usize)
        .map_err(|error| format!("{name}: Linux errno {error}"))?;
    let analysis = xlate::elf::parse(&whole).ok().map(|e| xlate::analyze(&e));
    let fips_hash = analysis
        .as_ref()
        .and_then(|analysis| analysis.fips.as_ref().map(|module| module.hash_vaddr));
    let stats = match analysis {
        Some(a) => {
            let sites: Vec<_> = a
                .sites
                .iter()
                .map(|s| (bias + s.vaddr, s.kind, s.rt))
                .collect();
            let stats = patch::rewrite_sites(&sites, bias + h.lo, bias + h.hi, true);
            if let Some(m) = &a.fips {
                // Every segment is still mapped read-write.
                // SAFETY: the module and its hash lie in the loaded segments.
                unsafe {
                    let mem = |(lo, hi): (u64, u64)| {
                        std::slice::from_raw_parts((bias + lo) as *const u8, (hi - lo) as usize)
                    };
                    let hash = xlate::fips::digest(mem(m.text), m.rodata.map(mem));
                    std::ptr::copy_nonoverlapping(
                        hash.as_ptr(),
                        (bias + m.hash_vaddr) as *mut u8,
                        32,
                    );
                }
            }
            stats
        }
        None => {
            let mut stats = patch::PatchStats::default();
            for p in h.loads.iter().filter(|p| p.p_flags & PF_X != 0) {
                stats.add(&patch::rewrite_region(bias + p.p_vaddr, p.p_filesz));
            }
            stats
        }
    };
    let mut pg = bias + h.lo;
    while pg < bias + h.hi {
        let prot = page_prot.get(&pg).copied().unwrap_or(libc::PROT_NONE);
        // SAFETY: applying final protections inside our mapping.
        if unsafe { libc::mprotect(pg as *mut _, PAGE as usize, prot) } != 0 {
            return Err(format!(
                "{name}: mprotect {pg:#x} failed: {}",
                std::io::Error::last_os_error()
            ));
        }
        pg += PAGE;
    }
    if file.protected() && file_mappable(h) {
        for segment in h.loads.iter().filter(|segment| {
            segment.p_flags & PF_X == 0
                && segment.p_filesz > 0
                && !fips_hash.is_some_and(|hash| {
                    hash >= segment.p_vaddr && hash < segment.p_vaddr + segment.p_memsz
                })
        }) {
            let start = page_down(bias + segment.p_vaddr);
            let length = page_up(bias + segment.p_vaddr + segment.p_filesz) - start;
            let offset = page_down(segment.p_offset);
            let file_bytes = segment.p_offset - offset + segment.p_filesz;
            let source = file
                .mapping_source(Some((offset, offset + file_bytes)))
                .map_err(|error| format!("{name}: Linux errno {error}"))?
                .ok_or_else(|| format!("{name}: protected source owner missing"))?;
            if unsafe {
                libc::mmap(
                    start as *mut _,
                    length as usize,
                    libc::PROT_NONE,
                    libc::MAP_PRIVATE | libc::MAP_ANON | libc::MAP_FIXED,
                    -1,
                    0,
                )
            } == libc::MAP_FAILED
            {
                return Err(format!("{name}: cannot reserve verified data segment"));
            }
            crate::sys::verity_segment(
                start,
                length,
                offset,
                file_bytes,
                prot_of(segment.p_flags),
                source,
            )
            .map_err(|error| format!("{name}: verified data segment: {error}"))?;
        }
    }
    Ok(stats)
}

fn read_interp(file: &dyn KernelRead, h: &Headers, name: &str) -> Result<Option<String>, String> {
    let Some(p) = h.phdrs.iter().find(|p| p.p_type == PT_INTERP) else {
        return Ok(None);
    };
    let mut s = vec![0u8; p.p_filesz as usize];
    file.read_exact_at(&mut s, p.p_offset)
        .map_err(|e| format!("{name}: {e}"))?;
    let end = s.iter().position(|&c| c == 0).unwrap_or(s.len());
    Ok(Some(String::from_utf8_lossy(&s[..end]).into_owned()))
}

/// The interpreter (PT_INTERP) the ELF file at `host` names, read as
/// [`load_elf`] reads it: what `execve` checks before the old image goes.
// Linux binfmt_elf passes p_offset - ELF_PAGEOFFSET(p_vaddr) to mmap.
// An incongruent offset is EINVAL at the actual kernel page size.
fn validate_kernel_loads(phdrs: &[elf::Phdr]) -> Result<(), crate::errno::Errno> {
    if phdrs.iter().any(|segment| {
        segment.p_type == PT_LOAD && segment.p_offset % PAGE != segment.p_vaddr % PAGE
    }) {
        return Err(crate::errno::EINVAL);
    }
    Ok(())
}
// Consume the descriptor used to classify the ELF before resetting guest FDs.
pub(crate) fn interpreter_errno(
    source: VerifiedSource,
) -> Result<Option<String>, crate::errno::Errno> {
    let mut header = [0u8; 64];
    source.read_exact_at(&mut header, 0)?;
    let parsed = elf::parse_header(&header).map_err(|_| crate::errno::ENOEXEC)?;
    let end = parsed
        .e_phoff
        .checked_add(parsed.e_phnum as u64 * 56)
        .ok_or(crate::errno::ENOEXEC)?;
    let size = source.len()?;
    if end > size {
        return Err(crate::errno::ENOEXEC);
    }
    let phdrs = read_phdrs(&source, &parsed)?;
    validate_kernel_loads(&phdrs)?;
    let Some(interp) = phdrs.iter().find(|p| p.p_type == PT_INTERP) else {
        return Ok(None);
    };
    if interp
        .p_offset
        .checked_add(interp.p_filesz)
        .is_none_or(|end| end > size)
    {
        return Err(crate::errno::ENOEXEC);
    }
    let bytes = source.read_exact_vec(interp.p_offset, interp.p_filesz as usize)?;
    let end = bytes
        .iter()
        .position(|byte| *byte == 0)
        .unwrap_or(bytes.len());
    Ok(Some(String::from_utf8_lossy(&bytes[..end]).into_owned()))
}
pub fn interpreter(host: &CStr) -> Result<Option<String>, String> {
    let path = host.to_str().map_err(|e| e.to_string())?;
    let file = VerifiedSource::open(host, true).map_err(|e| format!("{path}: Linux errno {e}"))?;
    read_interp(&file, &read_headers(&file, path)?, path)
}

fn finish(
    file: &dyn KernelRead,
    h: Headers,
    bias: u64,
    name: &str,
    source: String,
    stats: patch::PatchStats,
) -> Result<Image, String> {
    crate::diag::register_module(bias + h.lo, bias + h.hi, name.to_string());
    let phdr = match h.phdrs.iter().find(|p| p.p_type == PT_PHDR) {
        Some(p) => bias + p.p_vaddr,
        None => {
            // The phdrs must be inside the first PT_LOAD's file image.
            let first = h.loads[0];
            if h.hdr.e_phoff < first.p_offset || h.hdr.e_phoff >= first.p_offset + first.p_filesz {
                return Err(format!("{name}: program headers are not loaded"));
            }
            bias + first.p_vaddr + (h.hdr.e_phoff - first.p_offset)
        }
    };
    let interp = read_interp(file, &h, name)?;
    Ok(Image {
        bias,
        entry: bias + h.hdr.e_entry,
        phdr,
        phnum: h.hdr.e_phnum as u64,
        loads: h.loads.clone(),
        end: bias + h.hi,
        interp,
        source,
        stats,
    })
}

// auxv tags
const AT_NULL: u64 = 0;
const AT_PHDR: u64 = 3;
const AT_PHENT: u64 = 4;
const AT_PHNUM: u64 = 5;
const AT_PAGESZ: u64 = 6;
const AT_BASE: u64 = 7;
const AT_FLAGS: u64 = 8;
const AT_ENTRY: u64 = 9;
const AT_UID: u64 = 11;
const AT_EUID: u64 = 12;
const AT_GID: u64 = 13;
const AT_EGID: u64 = 14;
const AT_PLATFORM: u64 = 15;
const AT_HWCAP: u64 = 16;
const AT_CLKTCK: u64 = 17;
const AT_SECURE: u64 = 23;
const AT_RANDOM: u64 = 25;
const AT_HWCAP2: u64 = 26;
const AT_EXECFN: u64 = 31;
const AT_SYSINFO_EHDR: u64 = 33;
const AT_MINSIGSTKSZ: u64 = 51;

const STACK_SIZE: u64 = 8 << 20;

pub struct StackInputs<'a> {
    pub argv: &'a [Vec<u8>],
    pub envp: &'a [Vec<u8>],
    pub execfn: &'a [u8],
    pub program: &'a Image,
    pub interp_base: u64,
}

/// Build the Linux initial process stack and return the initial sp.
pub fn build_stack(inp: &StackInputs) -> Result<u64, String> {
    let base = crate::sys::map_guest_anon(STACK_SIZE, libc::PROT_READ | libc::PROT_WRITE)
        .map_err(|_| "cannot allocate the guest stack".to_string())?;
    // Guard page at the bottom.
    // SAFETY: our own mapping.
    unsafe { libc::mprotect(base as *mut _, PAGE as usize, libc::PROT_NONE) };
    let mut top = base + STACK_SIZE;

    let mut push_bytes = |bytes: &[u8]| -> u64 {
        top -= bytes.len() as u64;
        // SAFETY: inside the stack mapping.
        unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), top as *mut u8, bytes.len()) };
        top
    };
    let cstr = |s: &[u8]| {
        let mut v = s.to_vec();
        v.push(0);
        v
    };
    let execfn = push_bytes(&cstr(inp.execfn));
    let envs: Vec<u64> = inp
        .envp
        .iter()
        .rev()
        .map(|s| push_bytes(&cstr(s)))
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    let args: Vec<u64> = inp
        .argv
        .iter()
        .rev()
        .map(|s| push_bytes(&cstr(s)))
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    let platform = push_bytes(b"aarch64\0");
    let mut rnd = [0u8; 16];
    // SAFETY: local buffer.
    unsafe { libc::getentropy(rnd.as_mut_ptr().cast(), rnd.len()) };
    let random = push_bytes(&rnd);

    let vdso = crate::vdso::map()?;
    let (hwcap, hwcap2) = crate::hwcap::host_hwcaps();
    let id = crate::sys::cred::current();
    let (uid, euid, gid, egid) = (
        id.uid[0] as u64,
        id.uid[1] as u64,
        id.gid[0] as u64,
        id.gid[1] as u64,
    );
    let p = inp.program;
    let auxv: [(u64, u64); crate::sys::AUXV_LEN] = [
        (AT_SYSINFO_EHDR, vdso),
        (AT_MINSIGSTKSZ, crate::sys::sigframe::STACK_NEEDED),
        (AT_HWCAP, hwcap),
        (AT_PAGESZ, PAGE),
        (AT_CLKTCK, 100),
        (AT_PHDR, p.phdr),
        (AT_PHENT, 56),
        (AT_PHNUM, p.phnum),
        (AT_BASE, inp.interp_base),
        (AT_FLAGS, 0),
        (AT_ENTRY, p.entry),
        (AT_UID, uid),
        (AT_EUID, euid),
        (AT_GID, gid),
        (AT_EGID, egid),
        (AT_SECURE, 0),
        (AT_RANDOM, random),
        (AT_HWCAP2, hwcap2),
        (AT_EXECFN, execfn),
        (AT_PLATFORM, platform),
        (AT_NULL, 0),
    ];

    let words = 1 + args.len() + 1 + envs.len() + 1 + auxv.len() * 2;
    let mut sp = (top - words as u64 * 8) & !15;
    let start = sp;
    let mut put = |v: u64| {
        // SAFETY: inside the stack mapping.
        unsafe { (sp as *mut u64).write(v) };
        sp += 8;
    };
    put(args.len() as u64);
    args.iter().for_each(|&a| put(a));
    put(0);
    envs.iter().for_each(|&e| put(e));
    put(0);
    for (k, v) in auxv {
        put(k);
        put(v);
    }
    let span = |ptrs: &[u64], strs: &[Vec<u8>]| match (ptrs.first(), ptrs.last(), strs.last()) {
        (Some(&lo), Some(&hi), Some(s)) => (lo, hi + s.len() as u64 + 1),
        _ => (0, 0),
    };
    crate::sys::note_stack(crate::sys::StackInfo {
        lo: base,
        hi: base + STACK_SIZE,
        start_stack: start,
        args: span(&args, inp.argv),
        env: span(&envs, inp.envp),
        auxv: auxv.map(|(k, v)| [k, v]),
    });
    Ok(start)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_relocated_program_headers_without_the_gap() {
        struct SparseElf;
        const TABLE: u64 = 1 << 30;
        impl KernelRead for SparseElf {
            fn read_exact_at(
                &self,
                bytes: &mut [u8],
                offset: u64,
            ) -> Result<(), crate::errno::Errno> {
                match (offset, bytes.len()) {
                    (0, 64) => {
                        bytes[..6].copy_from_slice(b"\x7fELF\x02\x01");
                        bytes[16..18].copy_from_slice(&elf::ET_DYN.to_le_bytes());
                        bytes[18..20].copy_from_slice(&elf::EM_AARCH64.to_le_bytes());
                        bytes[32..40].copy_from_slice(&TABLE.to_le_bytes());
                        bytes[54..56].copy_from_slice(&56u16.to_le_bytes());
                        bytes[56..58].copy_from_slice(&2u16.to_le_bytes());
                    }
                    (TABLE, 112) => {
                        bytes[..4].copy_from_slice(&PT_PHDR.to_le_bytes());
                        bytes[56..60].copy_from_slice(&PT_LOAD.to_le_bytes());
                        bytes[96..104].copy_from_slice(&PAGE.to_le_bytes());
                    }
                    _ => return Err(crate::errno::EIO),
                }
                Ok(())
            }
        }
        let h = read_headers(&SparseElf, "sparse").unwrap();
        assert_eq!(h.hdr.e_phoff, TABLE);
        assert_eq!(h.phdrs[0].p_type, PT_PHDR);
        assert_eq!(h.hi, PAGE);
    }
}
