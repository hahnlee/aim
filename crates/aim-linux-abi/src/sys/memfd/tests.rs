use super::*;

fn create(name: &str, flags: u64) -> i32 {
    let name = CString::new(name).unwrap();
    memfd_create([name.as_ptr() as u64, flags, 0, 0, 0, 0]) as i32
}

fn close(fd: i32) {
    fdtab::on_close(fd);
    // SAFETY: our test fd.
    unsafe { libc::close(fd) };
}

fn unmap(start: u64, len: u64) {
    let ctx = unsafe { std::mem::zeroed() };
    assert_eq!(super::super::mem::munmap(&ctx, [start, len, 0, 0, 0, 0]), 0);
}

#[test]
fn fixed_data_alias_survives_original_unmap() {
    if fdtab::isolated_kernel_test(
        "sys::memfd::tests::fixed_data_alias_survives_original_unmap",
    ) {
        return;
    }
    let _view = crate::vfs::test_view();
    let fd = create("fixed", MFD_CLOEXEC | MFD_ALLOW_SEALING);
    assert_eq!(truncate(fd, (2 * PAGE) as i64, key(fd).unwrap()), 0);
    assert_eq!(add_seals(fd, F_SEAL_SHRINK | F_SEAL_GROW), 0);
    let first = super::super::mem::mmap([0, 2 * PAGE, 3, 1, fd as u64, 0]);
    assert!(first > 0);
    let Some(second) = map_shared(fd, super::super::arena::LO, PAGE, 3, false, PAGE) else {
        panic!("expected Mach alias")
    };
    assert!(second > 0);
    unsafe {
        (second as *mut u8).write(42);
    }
    assert_eq!(unsafe { ((first as u64 + PAGE) as *const u8).read() }, 42);
    unmap(first as u64, 2 * PAGE);
    assert_eq!(add_seals(fd, F_SEAL_WRITE), -(libc::EBUSY as i64));
    let mut b = 0u8;
    assert_eq!(
        rw(fd, (&raw mut b) as u64, 1, Some(PAGE as i64), false).unwrap(),
        1
    );
    assert_eq!(b, 42);
    unmap(second as u64, PAGE);
    assert_eq!(add_seals(fd, F_SEAL_WRITE), 0);
    close(fd);
}

#[test]
fn fork_inherits_a_mapping_after_last_close() {
    if fdtab::isolated_kernel_test(
        "sys::memfd::tests::fork_inherits_a_mapping_after_last_close",
    ) {
        return;
    }
    let _view = crate::vfs::test_view();
    let fd = create("mapping-only", MFD_CLOEXEC);
    assert_eq!(truncate(fd, PAGE as i64, key(fd).unwrap()), 0);
    let k = key(fd).unwrap();
    let at = super::super::mem::mmap([0, PAGE, 3, 1, fd as u64, 0]);
    assert!(at > 0);
    assert!(vmmap::info_at(at as u64).unwrap().shared);
    // SAFETY: the writable mapping outlives its last descriptor.
    unsafe { (at as *mut u8).write(42) };
    close(fd);
    after_fork_child().unwrap();
    assert_eq!(
        super::super::mem::mprotect([at as u64, PAGE, 5, 0, 0, 0]),
        0
    );
    after_fork_child().unwrap();
    assert_eq!(unsafe { (at as *const u8).read() }, 42);
    unmap(at as u64, PAGE);
    assert!(!with(|m| m.contains_key(&k)));
}

/// mmap(2): MAP_FIXED replaces only its pages; failed requests replace none.
#[test]
fn partial_replacement_keeps_offsets_and_can_convert_without_an_fd() {
    let _view = crate::vfs::test_view();
    let fd = create("pieces", 0);
    assert_eq!(truncate(fd, (6 * PAGE) as i64, key(fd).unwrap()), 0);
    let k = key(fd).unwrap();
    let at = super::super::mem::mmap([0, 4 * PAGE, 3, 1, fd as u64, PAGE]);
    assert!(at > 0);
    let at = at as u64;
    unsafe {
        (at as *mut u8).write(41);
        ((at + 3 * PAGE) as *mut u8).write(97);
    }
    close(fd);
    assert_eq!(
        super::super::mem::mmap([at, PAGE, 3, 0x100022, u64::MAX, 0]),
        -(errno::EEXIST as i64)
    );
    assert_eq!(
        super::super::mem::mmap([at + 1, PAGE, 3, 0x32, u64::MAX, 0]),
        -(EINVAL as i64)
    );
    assert_eq!(with(|m| m[&k].views.clone()), [(at, 4 * PAGE, PAGE)]);
    assert_eq!(
        super::super::mem::mmap([at + PAGE, 2 * PAGE, 3, 0x32, u64::MAX, 0]),
        (at + PAGE) as i64
    );
    assert_eq!(
        with(|m| m[&k].views.clone()),
        [(at, PAGE, PAGE), (at + 3 * PAGE, PAGE, 4 * PAGE)]
    );
    assert_eq!(super::super::mem::mprotect([at, PAGE, 5, 0, 0, 0]), 0);
    assert!(with(|m| m[&k].anon.is_some()));
    assert_eq!(unsafe { (at as *const u8).read() }, 41);
    assert_eq!(unsafe { ((at + 3 * PAGE) as *const u8).read() }, 97);
    unmap(at, PAGE);
    assert!(with(|m| m.contains_key(&k)));
    unmap(at + PAGE, 3 * PAGE);
    assert!(!with(|m| m.contains_key(&k)));
}

/// mremap(2): moving/shrinking and old_size=0 retain shared references,
/// while MREMAP_FIXED drops the destination's previous reference.
#[test]
fn remap_transfers_file_and_converted_view_lifetimes() {
    let _view = crate::vfs::test_view();
    for prot in [3, 5] {
        let fd = create("remap-source", 0);
        assert_eq!(truncate(fd, (3 * PAGE) as i64, key(fd).unwrap()), 0);
        assert_eq!(
            rw(fd, c"Q".as_ptr() as u64, 1, Some(PAGE as i64), true).unwrap(),
            1
        );
        let k = key(fd).unwrap();
        let at = super::super::mem::mmap([0, 2 * PAGE, prot, 1, fd as u64, PAGE]);
        assert!(at > 0);
        close(fd);
        let victim = create("remap-destination", 0);
        assert_eq!(truncate(victim, PAGE as i64, key(victim).unwrap()), 0);
        let vk = key(victim).unwrap();
        let dst = super::super::mem::mmap([0, PAGE, 5, 1, victim as u64, 0]);
        assert!(dst > 0);
        close(victim);
        assert_eq!(
            super::super::mem::mremap([at as u64, 2 * PAGE, PAGE, 3, dst as u64, 0]),
            dst
        );
        assert!(!with(|m| m.contains_key(&vk)));
        assert_eq!(with(|m| m[&k].views.clone()), [(dst as u64, PAGE, PAGE)]);
        let alias = super::super::mem::mremap([dst as u64, 0, PAGE, 1, 0, 0]);
        assert!(alias > 0);
        assert_eq!(unsafe { (alias as *const u8).read() }, b'Q');
        unmap(dst as u64, PAGE);
        assert!(with(|m| m.contains_key(&k)));
        unmap(alias as u64, PAGE);
        assert!(!with(|m| m.contains_key(&k)));
    }
}

#[test]
fn fork_snapshot_keeps_converted_ranges_and_partial_offsets() {
    let _view = crate::vfs::test_view();
    let fd = create("inherited-jit", 0);
    assert_eq!(truncate(fd, (4 * PAGE) as i64, key(fd).unwrap()), 0);
    let k = key(fd).unwrap();
    let at = super::super::mem::mmap([0, 3 * PAGE, 5, 1, fd as u64, PAGE]);
    assert!(at > 0);
    unmap(at as u64 + PAGE, PAGE);
    let expected = with(|m| m[&k].views.clone());
    assert_eq!(expected.len(), 2);
    let mut writer = super::super::fork_state::Writer::default();
    fork_save(&mut writer);
    let bytes = writer.into_bytes();
    let mut reader = super::super::fork_state::Reader::new(&bytes);
    fork_restore(&mut reader);
    assert!(reader.ok());
    assert_eq!(with(|m| m[&k].views.clone()), expected);
    // fdtab restore adopts each inherited descriptor after memfd restore.
    fdtab::adopt_untyped(fd);
    close(fd);
    unmap(at as u64, PAGE);
    assert!(with(|m| m.contains_key(&k)));
    unmap(at as u64 + 2 * PAGE, PAGE);
    assert!(!with(|m| m.contains_key(&k)));
}

#[test]
fn concurrent_close_and_last_partial_unmaps_retire_once() {
    let _view = crate::vfs::test_view();
    for _ in 0..32 {
        let fd = create("parallel-jit", 0);
        assert_eq!(truncate(fd, (2 * PAGE) as i64, key(fd).unwrap()), 0);
        let k = key(fd).unwrap();
        let at = super::super::mem::mmap([0, 2 * PAGE, 5, 1, fd as u64, 0]);
        assert!(at > 0);
        let barrier = std::sync::Barrier::new(3);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                barrier.wait();
                close(fd);
            });
            scope.spawn(|| {
                barrier.wait();
                unmap(at as u64, PAGE);
            });
            barrier.wait();
            unmap(at as u64 + PAGE, PAGE);
        });
        assert!(!with(|m| m.contains_key(&k)));
    }
}

/// Linux memfd_create(2): pages go with the last reference, regardless
/// of whether descriptors or mappings are dropped first (#552).
#[test]
fn executable_backing_goes_with_the_last_view() {
    let _view = crate::vfs::test_view();
    let size = 64 << 20;
    for round in 0..3 {
        let fd = create("short-jit", 0);
        assert!(fd >= 0);
        assert_eq!(truncate(fd, size as i64, key(fd).unwrap()), 0);
        let k = key(fd).unwrap();
        let views: Vec<_> = [3, 5, 3]
            .into_iter()
            .map(|prot| {
                let addr = super::super::mem::mmap([0, size, prot, 1, fd as u64, 0]);
                assert!(addr > 0, "round {round}: {addr}");
                addr as u64
            })
            .collect();
        let (base, _) = with(|m| m[&k].anon.unwrap());
        unsafe { (views[0] as *mut u8).write(42) };
        close(fd);
        for &addr in &views[..2] {
            unmap(addr, size);
            assert!(with(|m| m.contains_key(&k)));
        }
        assert_eq!(unsafe { (views[2] as *const u8).read() }, 42);
        unmap(views[2], size / 2);
        assert!(with(|m| m.contains_key(&k)));
        unmap(views[2] + size / 2, size / 2);
        assert!(!with(|m| m.contains_key(&k)));
        assert!(anon_name(base).is_none());
        assert!(!vmmap::region_at(base).is_some_and(|r| r.start <= base && base < r.end));
    }
}

#[test]
fn returned_descriptor_and_syscall_pin_keep_converted_contents() {
    if fdtab::isolated_kernel_test(
        "sys::memfd::tests::returned_descriptor_and_syscall_pin_keep_converted_contents",
    ) {
        return;
    }
    let _view = crate::vfs::test_view();
    let fd = create("returned-jit", 0);
    assert!(fd >= 0);
    assert_eq!(truncate(fd, PAGE as i64, key(fd).unwrap()), 0);
    let k = key(fd).unwrap();
    let view = super::super::mem::mmap([0, PAGE, 3, 1, fd as u64, 0]);
    assert!(view > 0);
    let executable = super::super::mem::mmap([0, PAGE, 5, 1, fd as u64, 0]);
    assert!(executable > 0);
    unmap(executable as u64, PAGE);
    let foreign = unsafe { libc::dup(fd) };
    assert!(foreign >= 0);
    close(fd);
    assert!(!needs_host_exec());
    unsafe { (view as *mut u8).write(91) };
    fdtab::adopt_untyped(foreign);
    assert!(needs_host_exec());
    assert!(!with(|m| m[&k].orphaned));
    // A received descriptor is adopted and published by its owner. A raw
    // host dup must not depend on visibility left by another test's fd.
    assert!(unsafe { libc::fcntl(foreign, libc::F_GETFD) } >= 0);
    assert_eq!(fdtab::require_guest_visible(foreign), Err(errno::EBADF));
    fdtab::publish_guest(foreign).unwrap();
    let pin = fdtab::pin_guest(foreign).unwrap();
    close(foreign);
    assert!(needs_host_exec());
    unmap(view as u64, PAGE);
    assert!(with(|m| m.contains_key(&k)));
    let mut byte = 0u8;
    assert_eq!(
        rw(
            pin.descriptor().as_raw_fd(),
            (&raw mut byte) as u64,
            1,
            Some(0),
            false
        ),
        Some(1)
    );
    assert_eq!(byte, 91);
    drop(pin);
    assert!(!needs_host_exec());
    assert!(!with(|m| m.contains_key(&k)));
}

#[test]
fn closed_file_view_can_still_become_executable_and_be_replaced() {
    let _view = crate::vfs::test_view();
    let fd = create("closed-jit", 0);
    assert!(fd >= 0);
    assert_eq!(truncate(fd, PAGE as i64, key(fd).unwrap()), 0);
    let k = key(fd).unwrap();
    let view = super::super::mem::mmap([0, PAGE, 3, 1, fd as u64, 0]);
    assert!(view > 0);
    close(fd);
    assert!(with(|m| m.contains_key(&k)));
    assert_eq!(
        super::super::mem::mprotect([view as u64, PAGE, 5, 0, 0, 0]),
        0
    );
    let replaced = super::super::mem::mmap([view as u64, PAGE, 3, 0x32, u64::MAX, 0]);
    assert_eq!(replaced, view);
    assert!(!with(|m| m.contains_key(&k)));
    unmap(view as u64, PAGE);
}

#[test]
fn deferred_last_view_is_reclaimed_at_thread_exit() {
    let _view = crate::vfs::test_view();
    let fd = create("deferred-jit", 0);
    assert!(fd >= 0);
    assert_eq!(truncate(fd, PAGE as i64, key(fd).unwrap()), 0);
    let k = key(fd).unwrap();
    let view = super::super::mem::mmap([0, PAGE, 5, 1, fd as u64, 0]);
    assert!(view > 0);
    close(fd);
    let mut ctx: crate::context::GuestContext = unsafe { std::mem::zeroed() };
    ctx.sp = view as u64 + PAGE / 2;
    assert_eq!(
        super::super::mem::munmap(&ctx, [view as u64, PAGE, 0, 0, 0, 0]),
        0
    );
    assert!(with(|m| m.contains_key(&k)));
    assert_eq!(super::super::mem::run_deferred_unmaps(), 1);
    assert!(!with(|m| m.contains_key(&k)));
}

#[test]
fn seal_rules() {
    // memfd_create reaches the guest's view.
    let _view = crate::vfs::test_view();
    let fd = create("t", MFD_ALLOW_SEALING);
    assert!(fd >= 0);
    let st = stat_fd(fd).unwrap();
    assert_eq!(fdtab::anon_name(fd).unwrap(), "/memfd:t (deleted)");
    assert_eq!(st.st_mode & 0o777, 0o777);
    // SAFETY: our test fd.
    truncate(fd, 4096, key(fd).unwrap());
    assert_eq!(add_seals(fd, 0x40), -(EINVAL as i64));
    assert_eq!(add_seals(fd, F_SEAL_SHRINK), 0);
    assert!(resize_sealed(fd, 0));
    assert!(!resize_sealed(fd, 8192));
    assert_eq!(add_seals(fd, F_SEAL_SEAL | F_SEAL_WRITE), 0);
    assert!(write_sealed(fd));
    assert_eq!(add_seals(fd, F_SEAL_GROW), -(EPERM as i64));
    assert_eq!(
        get_seals(fd) as u32,
        F_SEAL_SHRINK | F_SEAL_SEAL | F_SEAL_WRITE
    );
    close(fd);
    let plain = create("plain", 0);
    assert_eq!(get_seals(plain) as u32, F_SEAL_SEAL);
    close(plain);
}

#[test]
fn executable_view_keeps_what_was_written_through_a_mapping() {
    // memfd_create reaches the guest's view.
    let _view = crate::vfs::test_view();
    let fd = create("jit", 0);
    let size = 8 << 20;
    // SAFETY: our test fd, sparse.
    truncate(fd, size, key(fd).unwrap());
    // The guest's writable view (PROT_READ | PROT_WRITE, MAP_SHARED).
    let rw = super::super::mem::mmap([0, size as u64, 3, 1, fd as u64, 0]);
    assert!(rw > 0);
    let rw = rw as *mut u8;
    // SAFETY: data written through the mapping at the start and past
    // a hole.
    unsafe {
        std::ptr::copy_nonoverlapping(b"head".as_ptr(), rw, 4);
        std::ptr::copy_nonoverlapping(b"tail".as_ptr(), rw.add((4 << 20) + 7), 4);
    }
    let Some(view) = map_shared(
        fd,
        0,
        size as u64,
        libc::PROT_READ | libc::PROT_EXEC,
        false,
        0,
    ) else {
        panic!("not converted");
    };
    assert!(view > 0);
    // SAFETY: the view is readable and `size` long; the writable view
    // now maps the same memory.
    unsafe {
        let v = std::slice::from_raw_parts(view as *const u8, size as usize);
        assert_eq!(&v[..4], b"head");
        assert_eq!(&v[(4 << 20) + 7..(4 << 20) + 11], b"tail");
        assert!(v[4..(4 << 20) + 7].iter().all(|&b| b == 0));
        std::ptr::copy_nonoverlapping(b"code".as_ptr(), rw.add(64), 4);
        assert_eq!(&v[64..68], b"code");
    }
    unmap(view as u64, size as u64);
    unmap(rw as u64, size as u64);
    let k = key(fd).unwrap();
    close(fd);
    assert!(!with(|m| m.contains_key(&k)));
}

/// F_SEAL_EXEC on an executable memfd brings the write seals; a
/// MFD_NOEXEC_SEAL memfd is not executable and sealable.
#[test]
fn exec_seal() {
    // memfd_create reaches the guest's view.
    let _view = crate::vfs::test_view();
    let fd = create("x", MFD_ALLOW_SEALING);
    assert_eq!(add_seals(fd, F_SEAL_EXEC), 0);
    assert_eq!(
        get_seals(fd) as u32,
        F_SEAL_EXEC | F_SEAL_SHRINK | F_SEAL_GROW | F_SEAL_WRITE | F_SEAL_FUTURE_WRITE
    );
    close(fd);
    let fd = create("n", MFD_NOEXEC_SEAL);
    assert_eq!(stat_fd(fd).unwrap().st_mode & 0o777, 0o666);
    assert_eq!(get_seals(fd) as u32, F_SEAL_EXEC);
    assert_eq!(add_seals(fd, F_SEAL_GROW), 0);
    close(fd);
}

/// A reopen is a new description of the same memfd; an fd the table
/// never saw (as one received from another process) is still one.
#[test]
fn reopen_and_foreign_fds() {
    // memfd_create reaches the guest's view.
    let _view = crate::vfs::test_view();
    let fd = create("chromium-ashmem", MFD_ALLOW_SEALING);
    // SAFETY: our test fd.
    assert_eq!(rw(fd, b"shared".as_ptr() as u64, 6, None, true), Some(6));
    let ro = reopen(fd, libc::O_RDONLY).unwrap() as i32;
    let mut b = [0u8; 6];
    assert_eq!(rw(ro, b.as_mut_ptr() as u64, 6, None, false), Some(6));
    assert_eq!(&b, b"shared");
    assert_eq!(
        rw(ro, b.as_ptr() as u64, 1, None, true),
        Some(-(errno::EBADF as i64))
    );
    assert_eq!(add_seals(ro, F_SEAL_GROW), -(EPERM as i64));
    assert_eq!(add_seals(fd, F_SEAL_SHRINK | F_SEAL_FUTURE_WRITE), 0);
    assert_eq!(get_seals(ro) as u32, F_SEAL_SHRINK | F_SEAL_FUTURE_WRITE);
    assert_eq!(
        reopen(fd, libc::O_RDWR | libc::O_TRUNC),
        Some(-(EPERM as i64))
    );
    // SAFETY: a host dup the fd table does not know.
    let foreign = unsafe { libc::dup(fd) };
    fdtab::adopt_untyped(foreign);
    assert!(write_sealed(foreign));
    assert_eq!(
        fdtab::anon_name(foreign).unwrap(),
        "/memfd:chromium-ashmem (deleted)"
    );
    for f in [fd, ro, foreign] {
        close(f);
    }
    // SAFETY: plain test file.
    let other = unsafe { libc::open(c"/dev/null".as_ptr(), libc::O_RDWR) };
    assert_eq!(get_seals(other), -(EINVAL as i64));
    assert!(reopen(other, libc::O_RDONLY).is_none());
    // SAFETY: our fd.
    unsafe { libc::close(other) };
}

/// `check_sysctl_memfd_noexec` at each `vm.memfd_noexec` scope.
#[test]
fn noexec_scopes() {
    let none = MFD_CLOEXEC;
    assert_eq!(noexec_flags(none, 0), Ok(none | MFD_EXEC));
    assert_eq!(
        noexec_flags(none | MFD_NOEXEC_SEAL, 0),
        Ok(none | MFD_NOEXEC_SEAL)
    );
    assert_eq!(noexec_flags(none, 1), Ok(none | MFD_NOEXEC_SEAL));
    assert_eq!(noexec_flags(none | MFD_EXEC, 1), Ok(none | MFD_EXEC));
    assert_eq!(noexec_flags(none, 2), Ok(none | MFD_NOEXEC_SEAL));
    assert_eq!(noexec_flags(none | MFD_EXEC, 2), Err(crate::errno::EACCES));
    assert_eq!(noexec_flags(MFD_NOEXEC_SEAL, 2), Ok(MFD_NOEXEC_SEAL));
}
