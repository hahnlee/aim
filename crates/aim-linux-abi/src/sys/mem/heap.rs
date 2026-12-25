//! The program break.

use super::*;

struct Brk {
    base: u64,
    cur: u64,
    mapped: u64,
    limit: u64,
}

static BRK: Mutex<Brk> = Mutex::new(Brk {
    base: 0,
    cur: 0,
    mapped: 0,
    limit: 0,
});

const BRK_RESERVE: u64 = 64 << 20;

/// Reserve the program break area near the end of the main executable.
pub fn init_brk(hint: u64) {
    let base = host_mmap(
        page_up(hint),
        BRK_RESERVE,
        libc::PROT_NONE,
        libc::MAP_PRIVATE | libc::MAP_ANON,
        -1,
        0,
    )
    .unwrap_or(0);
    let mut b = BRK.lock().unwrap();
    *b = Brk {
        base,
        cur: base,
        mapped: base,
        limit: base + BRK_RESERVE,
    };
}

/// brk: a break it cannot move to leaves it where it was, as Linux
/// answers (`check_data_rlimit`, then `do_brk_flags`' `may_expand_vm`).
pub fn brk(a: [u64; 6]) -> i64 {
    let want = a[0];
    let limits = crate::sys::cred::memory_limits();
    let _epoch = crate::sys::verity_pager::mutation();
    let mut b = BRK.lock().unwrap();
    if want == 0 || want < b.base || want > b.limit {
        return b.cur as i64;
    }
    if !vm_account::with(|s| s.brk_fits(limits, want - b.base)) {
        return b.cur as i64;
    }
    let (old_heap, new_heap) = (page_up(b.cur) - b.base, page_up(want) - b.base);
    if new_heap > old_heap
        && !vm_account::with(|s| s.may_expand(limits, old_heap, true, new_heap - old_heap))
    {
        return b.cur as i64;
    }
    let need = page_up(want);
    if need > b.mapped {
        if host_mprotect(
            b.mapped,
            need - b.mapped,
            libc::PROT_READ | libc::PROT_WRITE,
        ) != 0
        {
            return b.cur as i64;
        }
        b.mapped = need;
    }
    b.cur = want;
    vm_account::with(|s| s.set_heap(need - b.base));
    b.cur as i64
}

/// The program break's heap as Linux maps it (`start_brk` to the page
/// above the break).
pub(super) fn brk_heap() -> u64 {
    let b = BRK.lock().unwrap();
    page_up(b.cur).saturating_sub(b.base)
}

/// Exec: the program's and the interpreter's segments are the guest's
/// first mappings (`load_elf_binary`), and the program's set the data
/// segment brk counts (`start_data` is the last segment's address,
/// `end_data` the furthest end of file data).
pub fn account_image(loads: &[crate::elf::Phdr], bias: u64, program: bool) {
    const PF_W: u32 = 2;
    let (mut start_data, mut end_data) = (0, 0);
    // The headers as the loader read them from the file: the image's own
    // pages may not be readable yet (an authenticated image's are verified
    // on the guest's first touch).
    vm_account::with(|s| {
        for h in loads {
            let p_flags = h.p_flags;
            let (vaddr, filesz, memsz) = (h.p_vaddr, h.p_filesz, h.p_memsz);
            let lo = (bias + vaddr) & !(PAGE - 1);
            let hi = page_up(bias + vaddr + memsz);
            let kind = vm_account::Kind {
                shared: false,
                writable: p_flags & PF_W != 0,
                stack: false,
            };
            s.map(lo, hi, kind);
            start_data = start_data.max(vaddr);
            end_data = end_data.max(vaddr + filesz);
        }
        if program {
            s.set_data_segment(end_data.saturating_sub(start_data));
        }
    });
}

/// Fork: the program break (its pages come with the guest's memory).
pub(in crate::sys) fn fork_save(w: &mut crate::sys::fork_state::Writer) {
    {
        let b = BRK.lock().unwrap();
        for v in [b.base, b.cur, b.mapped, b.limit] {
            w.u64(v);
        }
    }
    vm_account::fork_save(w);
    crate::sys::vma_attrs::fork_save(w);
}

pub(in crate::sys) fn fork_restore(r: &mut crate::sys::fork_state::Reader) {
    let v = [(); 4].map(|_| r.u64());
    *BRK.lock().unwrap() = Brk {
        base: v[0],
        cur: v[1],
        mapped: v[2],
        limit: v[3],
    };
    vm_account::fork_restore(r);
    let heap = brk_heap();
    vm_account::with(|s| s.set_heap(heap));
    crate::sys::vma_attrs::fork_restore(r);
}
