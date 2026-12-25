//! Names of anonymous mappings (`prctl(PR_SET_VMA, PR_SET_VMA_ANON_NAME)`,
//! Linux's mm/madvise.c `anon_vma_name`), which `/proc/<pid>/maps` and
//! `smaps` show as `[anon:<name>]` (fs/proc/task_mmu.c `get_vma_name`).
//!
//! Linux keeps a name with each VMA: naming part of a mapping splits it, a
//! split (mprotect, partial munmap) keeps the name on both parts, mremap
//! carries it with the pages, and a new mapping over the range has none.
//! The layer's mappings are Darwin's VM map entries, which do not split
//! where a name ends, so [`vma_attrs`] keeps the names by range and the
//! entries are cut where they change when the maps are read.

use std::sync::Arc;

use super::mem::PAGE;
use super::{user_memory, vma_attrs};
use crate::errno::{EBADF, EFAULT, EINVAL, ENOMEM};

/// `PR_SET_VMA_ANON_NAME`.
const PR_SET_VMA_ANON_NAME: u64 = 0;
/// `ANON_VMA_NAME_MAX_LEN`, with the terminator.
const ANON_VMA_NAME_MAX_LEN: usize = 80;

/// The names of `[lo, hi)` cut into pieces that each have one name or none,
/// in order. An empty result means the whole mapping is unnamed.
pub(super) fn pieces(lo: u64, hi: u64) -> Vec<(u64, u64, Option<Arc<str>>)> {
    let mut out = Vec::new();
    let mut cur = lo;
    for (start, end, name) in vma_attrs::with(|attrs| attrs.names.within(lo, hi)) {
        if start > cur {
            out.push((cur, start, None));
        }
        out.push((start, end, Some(name)));
        cur = end;
    }
    if cur < hi && !out.is_empty() {
        out.push((cur, hi, None));
    }
    out
}

/// `is_valid_name_char`: printable, and none of the characters that would
/// make `maps` ambiguous.
fn valid_name_char(c: u8) -> bool {
    c > 0x1f && c < 0x7f && !b"\\`$[]".contains(&c)
}

/// `prctl(PR_SET_VMA, option, addr, size, arg)` (`prctl_set_vma`,
/// `madvise_set_anon_name`): names the anonymous mappings of the range,
/// or clears their names with a null `arg`.
pub(super) fn prctl_set_vma(option: u64, addr: u64, size: u64, arg: u64) -> i64 {
    if option != PR_SET_VMA_ANON_NAME {
        return -(EINVAL as i64);
    }
    let name: Option<Arc<str>> = if arg == 0 {
        None
    } else {
        // `strndup_user(uname, ANON_VMA_NAME_MAX_LEN)`.
        let bytes = match user_memory::read_cstr(arg, ANON_VMA_NAME_MAX_LEN) {
            Ok(bytes) => bytes,
            Err(e) if e == EFAULT => return -(EFAULT as i64),
            Err(_) => return -(EINVAL as i64),
        };
        if !bytes.iter().all(|&c| valid_name_char(c)) {
            return -(EINVAL as i64);
        }
        Some(String::from_utf8_lossy(&bytes).into())
    };
    if addr & (PAGE - 1) != 0 {
        return -(EINVAL as i64);
    }
    let len = size.wrapping_add(PAGE - 1) & !(PAGE - 1);
    if size != 0 && len == 0 {
        return -(EINVAL as i64);
    }
    let Some(end) = addr.checked_add(len) else {
        return -(EINVAL as i64);
    };
    if end == addr {
        return 0;
    }
    // `madvise_walk_vmas`: each mapping of the range in turn, a file
    // mapping refused, a hole reported once the rest is named.
    let mut cur = addr;
    let mut unmapped = false;
    for vma in super::procfs::vmas_in(addr, end) {
        let (start, stop) = (vma.region.start, vma.region.end);
        if start > cur {
            unmapped = true;
        }
        // `madvise_vma_anon_name`: only anonymous mappings (shared ones
        // included) take a name.
        if vma.file || vma.shmem {
            return -(EBADF as i64);
        }
        vma_attrs::with(|attrs| attrs.names.set(start, stop, name.clone()));
        cur = stop;
    }
    if cur < end || unmapped {
        return -(ENOMEM as i64);
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_these_characters_make_a_name() {
        assert!(
            b"dalvik-main space (region space)"
                .iter()
                .all(|&c| valid_name_char(c))
        );
        for c in [b'[', b']', b'$', b'`', b'\\', 0x7f, b'\n'] {
            assert!(!valid_name_char(c), "{c:#x}");
        }
    }
}
