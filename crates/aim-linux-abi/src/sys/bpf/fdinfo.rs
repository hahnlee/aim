//! `fdinfo` of BPF objects (`bpf_map_show_fdinfo`, `bpf_prog_show_fdinfo`,
//! `bpf_btf_show_fdinfo`).
use super::*;

pub(in crate::sys) fn fdinfo(fd: i32) -> Option<String> {
    let (h, _) = read_header(fd)?;
    Some(match h.kind {
        KIND_MAP => {
            let entry =
                h.key_size.next_multiple_of(8) as u64 + h.value_size.next_multiple_of(8) as u64;
            format!(
                "map_type:\t{}\nkey_size:\t{}\nvalue_size:\t{}\nmax_entries:\t{}\n\
                 map_flags:\t{:#x}\nmap_extra:\t0x0\nmemlock:\t{}\nmap_id:\t{}\nfrozen:\t{}\n",
                h.ty,
                h.key_size,
                h.value_size,
                h.max_entries,
                h.flags,
                entry * h.max_entries as u64,
                h.id,
                h.frozen.load(std::sync::atomic::Ordering::SeqCst)
            )
        }
        KIND_BTF => format!("btf_id:\t{}\n", h.id),
        // Programs count as JITed, as `info_by_fd` has them, and do not run.
        _ => format!(
            "prog_type:\t{}\nprog_jited:\t1\nprog_tag:\t0000000000000000\nmemlock:\t{}\n\
             prog_id:\t{}\nrun_time_ns:\t0\nrun_cnt:\t0\nrecursion_misses:\t0\nverified_insns:\t{}\n",
            h.ty,
            (h.max_entries as u64 * 8).next_multiple_of(4096),
            h.id,
            h.max_entries
        ),
    })
}
