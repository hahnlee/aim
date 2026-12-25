use super::protect::{MADV_DONTNEED, MADV_WILLNEED};
use super::*;

#[test]
fn record_pages_share_writes_and_fork_inheritance() {
    let rw = libc::PROT_READ | libc::PROT_WRITE;
    // SAFETY: independent, page-aligned mappings owned by this test.
    unsafe {
        let src = libc::mmap(
            std::ptr::null_mut(),
            PAGE as usize,
            rw,
            libc::MAP_SHARED | libc::MAP_ANON,
            -1,
            0,
        );
        assert_ne!(src, libc::MAP_FAILED);
        let dst = arena::map_anon(PAGE, rw).unwrap();
        assert!(!vmmap::info_at(dst).unwrap().shared);
        remap_known_shared(dst, src as u64, PAGE).unwrap();
        assert!(vmmap::info_at(dst).unwrap().shared);
        (dst as *mut u8).write_volatile(42);
        assert_eq!(src.cast::<u8>().read_volatile(), 42);
        assert_eq!(libc::munmap(dst as *mut _, PAGE as usize), 0);
        assert_eq!(libc::munmap(src, PAGE as usize), 0);
    }
}

#[test]
fn memory_locking_charges_pages_once_and_honors_linux_limits() {
    if super::super::fdtab::isolated_kernel_test(
        "sys::mem::tests::memory_locking_charges_pages_once_and_honors_linux_limits",
    ) {
        return;
    }
    let mut identity = super::super::cred::Identity::default();
    identity.cap_eff = 0;
    identity.rlimits[8] = Some((PAGE, u64::MAX));
    super::super::cred::init(identity.clone(), None);
    // SAFETY: fresh writable pages, released below.
    let ptr = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            (3 * PAGE) as usize,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANON,
            -1,
            0,
        )
    };
    assert_ne!(ptr, libc::MAP_FAILED);
    let at = ptr as u64;
    let lock = |addr, len| mlock(228, [addr, len, 0, 0, 0, 0]);
    let unlock = |addr, len| mlock(229, [addr, len, 0, 0, 0, 0]);
    assert_eq!(lock(at + 1, PAGE), -(ENOMEM as i64));
    assert_eq!(lock(at + 1, 1), 0);
    assert!(vmmap::region_at(at).unwrap().usage.wired);
    assert_eq!(lock(at + 2, 1), 0, "overlap is charged only once");
    assert_eq!(lock(at + PAGE, 1), -(ENOMEM as i64));
    assert_eq!(unlock(at + 1, 1), 0);
    let tagged = at | (0xb4_u64 << 56);
    assert_eq!(lock(tagged + 1, 32), 0);
    assert!(vmmap::region_at(at).unwrap().usage.wired);
    assert_eq!(unlock(tagged + 1, 32), 0);
    assert!(!vmmap::region_at(at).unwrap().usage.wired);
    assert_eq!(unlock(at + 2, 1), 0, "same page already unlocked");
    assert_eq!(lock(at + PAGE, 1), 0);
    assert_eq!(unlock(at, 3 * PAGE), 0, "partially locked range");
    assert!(!vmmap::region_at(at + PAGE).unwrap().usage.wired);
    assert!(!vmmap::region_at(at).unwrap().usage.wired);
    assert_eq!(lock(at + PAGE, 1), 0);
    assert_eq!(unlock(at + PAGE, 1), 0);
    let protect = |prot| unsafe { libc::mprotect(ptr, PAGE as usize, prot) };
    assert_eq!(protect(libc::PROT_NONE), 0);
    assert_eq!(lock(at, 1), -(ENOMEM as i64), "nothing to populate");
    assert!(!vmmap::region_at(at).unwrap().usage.wired);
    assert_eq!(unlock(at, 1), 0);
    assert_eq!(protect(libc::PROT_READ | libc::PROT_WRITE), 0);
    super::super::cred::own_rlimit(8, Some([3 * PAGE, u64::MAX]), false).unwrap();
    assert_eq!(lock(at, 1), 0);
    assert_eq!(
        lock(at, 2 * PAGE),
        0,
        "partial overlap wires only new pages"
    );
    assert_eq!(unlock(at, 2 * PAGE), 0);
    assert!(!vmmap::region_at(at).unwrap().usage.wired);
    assert_eq!(lock(u64::MAX - 1, 4), -(EINVAL as i64));
    // SAFETY: make a hole in our own mapping.
    assert_eq!(
        unsafe { libc::munmap((at + PAGE) as *mut _, PAGE as usize) },
        0
    );
    assert_eq!(lock(at, 3 * PAGE), -(ENOMEM as i64));
    assert_eq!(unlock(at, 3 * PAGE), -(ENOMEM as i64));
    assert!(!vmmap::region_at(at).unwrap().usage.wired);
    super::super::cred::own_rlimit(8, Some([0, u64::MAX]), false).unwrap();
    assert_eq!(lock(at, 1), -(errno::EPERM as i64));
    identity.cap_eff = 1 << super::super::cred::CAP_IPC_LOCK;
    identity.rlimits[8] = Some((0, u64::MAX));
    super::super::cred::init(identity, None);
    assert_eq!(lock(at, 1), 0, "CAP_IPC_LOCK bypasses the guest limit");
    assert_eq!(unlock(at, 1), 0);
    // SAFETY: release the two surviving pages.
    unsafe {
        libc::munmap(ptr, PAGE as usize);
        libc::munmap((at + 2 * PAGE) as *mut _, PAGE as usize);
    }
    // Pinner's HOME budget must be real wired memory, above Linux's common
    // unprivileged limit. The host must still accept the actual wiring.
    use std::os::fd::AsRawFd;
    let bytes = 60 * 1024 * 1024;
    let path = std::env::temp_dir().join(format!("aim-pinner-lock-{}", std::process::id()));
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(&path)
        .unwrap();
    std::fs::remove_file(path).unwrap();
    file.set_len(bytes as u64).unwrap();
    // Pinner maps regular files read-only and shared before locking ranges.
    let ptr = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            bytes,
            libc::PROT_READ,
            libc::MAP_SHARED,
            file.as_raw_fd(),
            0,
        )
    };
    assert_ne!(ptr, libc::MAP_FAILED);
    assert_eq!(
        madvise([ptr as u64, bytes as u64, MADV_WILLNEED, 0, 0, 0]),
        0
    );
    assert_eq!(lock(ptr as u64, bytes as u64), 0);
    let base = ptr as u64;
    let len = bytes as u64;
    assert!(vmmap::region_at(base).unwrap().usage.wired);
    assert!(vmmap::region_at(base + len - PAGE).unwrap().usage.wired);
    assert_eq!(unlock(base, len), 0);

    // Bypass the guest's hole check to exercise host failure on either
    // side of the split. The other half must not retain a wire.
    let hole = base + len / 2;
    // SAFETY: remove one page from the middle of our mapping.
    assert_eq!(unsafe { libc::munmap(hole as *mut _, PAGE as usize) }, 0);
    for start in [base, base + len / 3] {
        assert!(wire(start, 2 * len / 3).is_err());
        assert!(!vmmap::region_at(base).unwrap().usage.wired);
        assert!(!vmmap::region_at(base + len - PAGE).unwrap().usage.wired);
    }
    // SAFETY: release the two remaining parts of the mapping.
    unsafe {
        libc::munmap(ptr, bytes / 2);
        libc::munmap((hole + PAGE) as *mut _, bytes / 2 - PAGE as usize);
    }
}

#[test]
fn discard_keeps_empty_pages_cold_and_releases_written_pages() {
    if super::super::fdtab::isolated_kernel_test(
        "sys::mem::tests::discard_keeps_empty_pages_cold_and_releases_written_pages",
    ) {
        return;
    }
    let base = host_mmap(
        0,
        3 * PAGE,
        libc::PROT_READ | libc::PROT_WRITE,
        libc::MAP_PRIVATE | libc::MAP_ANON,
        -1,
        0,
    )
    .unwrap();
    let middle = base + PAGE;
    let discard = || {
        assert_eq!(madvise([middle, PAGE, MADV_DONTNEED, 0, 0, 0]), 0);
        let mut resident = 0i8;
        // SAFETY: the middle page is mapped and the vector holds one byte.
        assert_eq!(
            unsafe { libc::mincore(middle as *const _, PAGE as usize, &mut resident) },
            0
        );
        assert_eq!(resident & 1, 0);
    };
    discard();
    discard();
    // SAFETY: all three pages belong to this test and are writable.
    unsafe { std::ptr::write_bytes(base as *mut u8, 7, (3 * PAGE) as usize) };
    discard();
    // SAFETY: the discard preserves the mapping and its permissions.
    unsafe {
        assert_eq!((base as *const u8).read_volatile(), 7);
        assert_eq!((middle as *const u8).read_volatile(), 0);
        assert_eq!(((middle + PAGE) as *const u8).read_volatile(), 7);
        (middle as *mut u8).write_volatile(9);
        assert_eq!(libc::munmap(base as *mut _, (3 * PAGE) as usize), 0);
    }
}

#[test]
fn discard_restores_clipped_file_copies_and_zeroes_the_gap() {
    if super::super::fdtab::isolated_kernel_test(
        "sys::mem::tests::discard_restores_clipped_file_copies_and_zeroes_the_gap",
    ) {
        return;
    }
    let (_guard, dir) = crate::vfs::test_view();
    let path = dir.join("data/pages");
    let page = PAGE as usize;
    std::fs::write(&path, [vec![1u8; page], vec![2; page]].concat()).unwrap();
    let base = host_mmap(
        0,
        5 * PAGE,
        libc::PROT_READ | libc::PROT_WRITE,
        libc::MAP_PRIVATE | libc::MAP_ANON,
        -1,
        0,
    )
    .unwrap();
    // Prime the empty-range hint before recording copied file contents.
    assert_eq!(madvise([base, 5 * PAGE, MADV_DONTNEED, 0, 0, 0]), 0);
    copies::note(base, 2 * PAGE, &path, "/data/pages", 0);
    copies::note(base + 3 * PAGE, 2 * PAGE, &path, "/data/pages", 0);
    // Exercise both the untouched mapping and the populated replacement.
    for outer in [0, 9] {
        if outer != 0 {
            // SAFETY: this isolated test owns all five writable pages.
            unsafe { std::ptr::write_bytes(base as *mut u8, outer, 5 * page) };
        }
        assert_eq!(madvise([base + PAGE, 3 * PAGE, MADV_DONTNEED, 0, 0, 0]), 0);
        // SAFETY: discard leaves the entire mapping readable.
        let pages = unsafe { std::slice::from_raw_parts(base as *const u8, 5 * page) };
        for (bytes, expected) in pages.chunks_exact(page).zip([outer, 2, 0, 1, outer]) {
            assert!(bytes.iter().all(|&b| b == expected));
        }
    }
    copies::forget(base, base + 5 * PAGE);
    // SAFETY: release the test mapping, including the replaced pages.
    assert_eq!(unsafe { libc::munmap(base as *mut _, 5 * page) }, 0);
}

#[test]
fn remap_shared_keeps_the_inheritance_of_each_part() {
    let source = allocate(3 * PAGE).unwrap();
    inherit_shared(source + PAGE, PAGE);
    let alias = allocate(2 * PAGE).unwrap();
    remap_shared(alias, source + PAGE, 2 * PAGE).unwrap();
    let shared: Vec<_> = patch::vm::inherited_shared(alias, alias + 2 * PAGE).collect();
    assert_eq!(shared, [(alias, alias + PAGE)]);
    let clipped: Vec<_> = patch::vm::inherited_shared(source, source + 3 * PAGE).collect();
    assert_eq!(clipped, [(source + PAGE, source + 2 * PAGE)]);
    window::unmap(source, 3 * PAGE);
    window::unmap(alias, 2 * PAGE);
}

#[test]
fn willneed_requests_readahead_and_reports_invalid_ranges() {
    // madvise(2): alignment, rounding, overflow and unmapped-range errors.
    let ptr = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            PAGE as usize,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANON,
            -1,
            0,
        )
    };
    assert_ne!(ptr, libc::MAP_FAILED);
    let at = ptr as u64;
    assert_eq!(madvise([at, 1, MADV_WILLNEED, 0, 0, 0]), 0);
    assert_eq!(
        madvise([at + 1, 1, MADV_WILLNEED, 0, 0, 0]),
        -(EINVAL as i64)
    );
    assert_eq!(
        madvise([at, u64::MAX, MADV_WILLNEED, 0, 0, 0]),
        -(EINVAL as i64)
    );
    assert_eq!(
        madvise([u64::MAX & !(PAGE - 1), PAGE, MADV_WILLNEED, 0, 0, 0]),
        -(EINVAL as i64)
    );
    unsafe {
        libc::munmap(ptr, PAGE as usize);
    }
    assert_eq!(madvise([0, PAGE, MADV_WILLNEED, 0, 0, 0]), -(ENOMEM as i64));
}

#[test]
fn readahead_and_fadvise_read_the_file() {
    use super::super::{fdtab, fs, fsops};
    let (_guard, root) = crate::vfs::test_view();
    let path = root.join("readahead");
    std::fs::write(&path, vec![7u8; 2 * PAGE as usize]).unwrap();
    let file = std::fs::File::open(&path).unwrap();
    let len = 2 * PAGE;
    // SAFETY: a mapping of the file.
    let ptr = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            len as usize,
            libc::PROT_READ,
            libc::MAP_SHARED,
            file.as_raw_fd(),
            0,
        )
    };
    assert_ne!(ptr, libc::MAP_FAILED);
    let at = ptr as u64;
    let fd = std::os::fd::IntoRawFd::into_raw_fd(file);
    fdtab::publish_guest(fd).unwrap();
    let advise: [&dyn Fn() -> i64; 2] = [
        &|| fsops::readahead([fd as u64, 0, len, 0, 0, 0]),
        // A length of 0 is up to the end of the file.
        &|| fsops::fadvise64([fd as u64, 0, 0, 3, 0, 0]),
    ];
    for advise in advise {
        // SAFETY: drops the host's cached pages.
        assert_eq!(
            unsafe { libc::msync(ptr, len as usize, libc::MS_INVALIDATE) },
            0
        );
        assert!(!resident(at, at + len));
        assert_eq!(advise(), 0);
        let start = std::time::Instant::now();
        while !resident(at, at + len) {
            assert!(start.elapsed().as_secs() < 5, "the file was not read");
            std::thread::yield_now();
        }
    }
    // SAFETY: the mapping above.
    unsafe { libc::munmap(ptr, len as usize) };
    assert_eq!(fs::close([fd as u64, 0, 0, 0, 0, 0]), 0);
}

#[test]
fn willneed_reads_the_mapped_file_past_a_hole() {
    // Alone in a process: another test may map into the hole.
    if super::super::fdtab::isolated_kernel_test(
        "sys::mem::tests::willneed_reads_the_mapped_file_past_a_hole",
    ) {
        return;
    }
    let path = std::env::temp_dir().join(format!("aim-willneed-{}", std::process::id()));
    std::fs::write(&path, vec![7u8; 4 * PAGE as usize]).unwrap();
    let file = std::fs::File::open(&path).unwrap();
    let len = 3 * PAGE;
    // SAFETY: a mapping of the file from its second page.
    let ptr = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            len as usize,
            libc::PROT_READ,
            libc::MAP_SHARED,
            file.as_raw_fd(),
            PAGE as i64,
        )
    };
    assert_ne!(ptr, libc::MAP_FAILED);
    let at = ptr as u64;
    // SAFETY: drops the host's cached pages, then opens a hole.
    unsafe {
        assert_eq!(libc::msync(ptr, len as usize, libc::MS_INVALIDATE), 0);
        assert!(!resident(at, at + PAGE));
        assert_eq!(libc::munmap((at + PAGE) as *mut _, PAGE as usize), 0);
    }
    assert_eq!(madvise([at, len, MADV_WILLNEED, 0, 0, 0]), -(ENOMEM as i64));
    let start = std::time::Instant::now();
    while !(resident(at, at + PAGE) && resident(at + 2 * PAGE, at + len)) {
        assert!(start.elapsed().as_secs() < 5, "the file was not read");
        std::thread::yield_now();
    }
    // SAFETY: the mapping above.
    unsafe { libc::munmap(ptr, len as usize) };
    std::fs::remove_file(&path).unwrap();
}
