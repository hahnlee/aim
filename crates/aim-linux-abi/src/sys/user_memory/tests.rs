use super::*;
fn isolated(name: &str) -> bool {
    if super::super::fdtab::isolated_kernel_test(&format!("sys::user_memory::tests::{name}")) {
        return true;
    }
    false
}

struct Mapping(*mut libc::c_void);
impl Mapping {
    fn new() -> Self {
        let address = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                (2 * PAGE) as usize,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANON,
                -1,
                0,
            )
        };
        assert_ne!(address, libc::MAP_FAILED);
        Self(address)
    }
    fn address(&self) -> u64 {
        self.0 as u64
    }
}
impl Drop for Mapping {
    fn drop(&mut self) {
        assert_eq!(unsafe { libc::munmap(self.0, (2 * PAGE) as usize) }, 0);
    }
}

#[test]
fn append_exposes_only_complete_user_copies() {
    if isolated("append_exposes_only_complete_user_copies") {
        return;
    }
    let mapping = Mapping::new();
    let edge = mapping.address() + PAGE;
    write_exact(edge - 16, &[42; 32]).unwrap();
    assert_eq!(
        unsafe {
            libc::mprotect(
                mapping.0.byte_add(PAGE as usize),
                PAGE as usize,
                libc::PROT_NONE,
            )
        },
        0
    );
    let mut bytes = Vec::with_capacity(64);
    bytes.push(7);
    assert_eq!(
        copy_into_spare(&mut bytes, edge - 16, 32),
        Err(errno::EFAULT)
    );
    assert_eq!(bytes, [7]);
    copy_into_spare(&mut bytes, edge - 16, 16).unwrap();
    assert_eq!(bytes[0], 7);
    assert_eq!(bytes[1..], [42; 16]);
}

#[test]
fn prepared_ranges_need_each_page_s_access_and_write_nothing() {
    if isolated("prepared_ranges_need_each_page_s_access_and_write_nothing") {
        return;
    }
    let mapping = Mapping::new();
    let address = mapping.address();
    write_exact(address + PAGE - 3, b"edge\0").unwrap();
    // Across the page boundary, from an unaligned start.
    assert_eq!(prepare_write(address + PAGE - 3, 6), Ok(()));
    assert_eq!(prepare_read(address + 1, 2 * PAGE as usize - 1), Ok(()));
    assert_eq!(read_exact(address + PAGE - 3, 5).unwrap(), b"edge\0");
    assert_eq!(
        unsafe {
            libc::mprotect(
                mapping.0.byte_add(PAGE as usize),
                PAGE as usize,
                libc::PROT_READ,
            )
        },
        0
    );
    assert_eq!(prepare_write(address, PAGE as usize), Ok(()));
    assert_eq!(prepare_write(address + PAGE - 3, 6), Err(errno::EFAULT));
    assert_eq!(prepare_read(address + PAGE - 3, 6), Ok(()));
    // A regular file's transfer finds the read-only page itself: its
    // preparation writes nothing, so a page it does not fill is left
    // as it was (shared, clean, uncommitted).
    assert_eq!(prepare_file_write(address + PAGE - 3, 6, true), Ok(()));
    assert_eq!(
        prepare_file_write(address + PAGE - 3, 6, false),
        Err(errno::EFAULT)
    );
    assert_eq!(prepare_file_write(address + PAGE, 6, false), Ok(()));
    assert_eq!(read_exact(address + PAGE - 3, 5).unwrap(), b"edge\0");
    assert_eq!(
        unsafe {
            libc::mprotect(
                mapping.0.byte_add(PAGE as usize),
                PAGE as usize,
                libc::PROT_NONE,
            )
        },
        0
    );
    assert_eq!(prepare_read(address + PAGE - 3, 6), Err(errno::EFAULT));
    assert_eq!(
        prepare_file_write(address + PAGE - 3, 6, true),
        Err(errno::EFAULT)
    );
    assert_eq!(prepare_read(1, 1), Err(errno::EFAULT));
    assert_eq!(prepare_write(0, 0), Ok(()));
}

#[test]
fn gather_preserves_vector_order_and_rejects_a_late_fault() {
    if isolated("gather_preserves_vector_order_and_rejects_a_late_fault") {
        return;
    }
    let vector = |data: &[u8]| libc::iovec {
        iov_base: data.as_ptr().cast_mut().cast(),
        iov_len: data.len(),
    };
    let mut parts = [vector(b"first"), vector(b""), vector(b"last")];
    parts[1].iov_base = std::ptr::null_mut();
    assert_eq!(gather(&parts).unwrap(), b"firstlast");
    parts[2].iov_base = std::ptr::dangling_mut::<u8>().cast();
    assert_eq!(gather(&parts), Err(errno::EFAULT));
}

#[test]
fn copies_owned_bytes_and_contains_bad_addresses_and_permissions() {
    if isolated("copies_owned_bytes_and_contains_bad_addresses_and_permissions") {
        return;
    }
    assert_eq!(read_exact(1, 1), Err(errno::EFAULT));
    assert_eq!(write_exact(1, b"bad"), Err(errno::EFAULT));
    let mut host = b"host".to_vec();
    assert_eq!(
        read_exact(host.as_ptr() as u64, host.len()).unwrap(),
        b"host"
    );
    write_exact(host.as_mut_ptr() as u64, b"copy").unwrap();
    assert_eq!(host, b"copy");
    let mapping = Mapping::new();
    let address = mapping.address();
    write_exact(address, b"guest\0").unwrap();
    // SAFETY: every byte sequence is a valid u32, even at an unaligned address.
    assert_eq!(
        unsafe { read_value::<u32>(address + 1) },
        Ok(u32::from_ne_bytes(*b"uest"))
    );
    assert_eq!(read_exact(address, 6).unwrap(), b"guest\0");
    assert_eq!(read_cstr(address, 6).unwrap(), b"guest");
    assert_eq!(read_cstr(address, 5), Err(ENAMETOOLONG));
    assert_eq!(read_exact(0, 1), Err(errno::EFAULT));
    assert_eq!(read_cstr(0, PATH_MAX), Err(errno::EFAULT));
    assert_eq!(read_exact(u64::MAX, 2), Err(errno::EFAULT));
    assert_eq!(read_exact(0, 0).unwrap(), b"");
    assert_eq!(
        unsafe { libc::mprotect(mapping.0, PAGE as usize, libc::PROT_READ) },
        0
    );
    assert_eq!(write_exact(address, b"changed"), Err(errno::EFAULT));
    assert_eq!(read_cstr(address, 6).unwrap(), b"guest");
}

#[test]
fn nul_before_unreadable_next_page_stops_without_touching_it() {
    if isolated("nul_before_unreadable_next_page_stops_without_touching_it") {
        return;
    }
    let mapping = Mapping::new();
    let address = mapping.address();
    for length in [127, 128, 129, 256, 1023, PATH_MAX - 1] {
        let at = address + PAGE - length as u64 - 1;
        let bytes = vec![b'x'; length];
        write_exact(at, &bytes).unwrap();
        write_exact(at + length as u64, &[0]).unwrap();
        assert_eq!(read_cstr(at, length), Err(ENAMETOOLONG));
        assert_eq!(read_cstr(at, length + 1).unwrap(), bytes);
    }
    let end = address + PAGE - 4;
    write_exact(end, b"end\0").unwrap();
    assert_eq!(
        unsafe { libc::mprotect((address + PAGE) as *mut _, PAGE as usize, libc::PROT_NONE) },
        0
    );
    assert_eq!(read_cstr(end, PATH_MAX).unwrap(), b"end");
    assert_eq!(read_exact(end, 5), Err(errno::EFAULT));
    // SAFETY: every byte sequence is a valid u64.
    assert_eq!(unsafe { read_value::<u64>(end) }, Err(errno::EFAULT));
    write_exact(end + 3, b"!").unwrap();
    assert_eq!(read_cstr(end, PATH_MAX), Err(errno::EFAULT));
}
#[test]
fn copies_fault_after_validation_without_dereferencing_user_memory() {
    if isolated("copies_fault_after_validation_without_dereferencing_user_memory") {
        return;
    }
    let memory = Mapping::new();
    let address = memory.address();
    BEFORE_COPY.with(|slot| {
        *slot.borrow_mut() = Some(Box::new(move || {
            assert_eq!(
                unsafe { libc::mprotect(address as *mut _, PAGE as usize, libc::PROT_NONE) },
                0
            );
        }))
    });
    assert_eq!(read_exact(address, 16), Err(errno::EFAULT));
    assert_eq!(
        unsafe { libc::mprotect(memory.0, PAGE as usize, libc::PROT_READ | libc::PROT_WRITE) },
        0
    );
    BEFORE_COPY.with(|slot| {
        *slot.borrow_mut() = Some(Box::new(move || {
            assert_eq!(unsafe { libc::munmap(address as *mut _, PAGE as usize) }, 0);
        }))
    });
    assert_eq!(write_exact(address, b"race"), Err(errno::EFAULT));
}

#[test]
fn atomic_fault_returns_efault_and_releases_the_callers_lock() {
    if isolated("atomic_fault_returns_efault_and_releases_the_callers_lock") {
        return;
    }
    let memory = Mapping::new();
    let address = memory.address();
    use std::sync::{Mutex, atomic::Ordering::SeqCst};
    let lock = Mutex::new(());
    let compare = || -> i64 {
        let _guard = lock.lock().unwrap();
        assert_eq!(
            user_try!(UserWord(address).compare_exchange(0, 7, SeqCst, SeqCst)),
            Ok(0)
        );
        0
    };
    BEFORE_COPY.with(|slot| {
        *slot.borrow_mut() = Some(Box::new(move || {
            assert_eq!(
                unsafe { libc::mprotect(address as *mut _, PAGE as usize, libc::PROT_NONE) },
                0
            );
        }))
    });
    assert_eq!(compare(), -(errno::EFAULT as i64));
    assert!(lock.try_lock().is_ok());
    assert_eq!(
        unsafe { libc::mprotect(memory.0, PAGE as usize, libc::PROT_READ | libc::PROT_WRITE) },
        0
    );
    assert_eq!(
        UserWord(address).compare_exchange(0, 7, SeqCst, SeqCst),
        Ok(Ok(0))
    );
    assert_eq!(
        UserWord(address).compare_exchange(0, 9, SeqCst, SeqCst),
        Ok(Err(7))
    );
    assert_eq!(UserWord(address).load(SeqCst), Ok(7));
    UserWord(address).store(11, SeqCst).unwrap();
    assert_eq!(UserWord(address).load(SeqCst), Ok(11));
    assert_eq!(
        unsafe { libc::mprotect(memory.0, PAGE as usize, libc::PROT_READ) },
        0
    );
    assert_eq!(
        UserWord(address).compare_exchange(11, 12, SeqCst, SeqCst),
        Err(errno::EFAULT)
    );
    assert_eq!(UserWord(address).store(12, SeqCst), Err(errno::EFAULT));
    assert_eq!(UserWord(address).load(SeqCst), Ok(11));
}

#[test]
fn concurrent_host_protection_changes_leave_copies_fault_contained() {
    if isolated("concurrent_host_protection_changes_leave_copies_fault_contained") {
        return;
    }
    let memory = Mapping::new();
    let address = memory.address();
    use std::sync::atomic::{AtomicBool, Ordering};
    let stop = AtomicBool::new(false);
    std::thread::scope(|scope| {
        scope.spawn(|| {
            while !stop.load(Ordering::Relaxed) {
                for prot in [libc::PROT_NONE, libc::PROT_READ | libc::PROT_WRITE] {
                    assert_eq!(
                        unsafe { libc::mprotect(address as *mut _, PAGE as usize, prot) },
                        0
                    );
                }
            }
        });
        for _ in 0..2000 {
            assert!(matches!(
                read_exact(address, 16),
                Ok(_) | Err(errno::EFAULT)
            ));
            assert!(matches!(
                write_exact(address, &[0; 16]),
                Ok(()) | Err(errno::EFAULT)
            ));
        }
        stop.store(true, Ordering::Relaxed);
    });
}

#[test]
fn small_direct_copies_benchmark() {
    // The timed API path is range arithmetic, TLS and ordinary loads/stores;
    // it has no VM query, syscall or Mach call. Warm TLS/allocator first.
    let source = 0x1234_5678_9abc_def0u64.to_ne_bytes();
    let mut destination = [0u8; 8];
    let address = destination.as_mut_ptr() as u64;
    write_exact(address, &source).unwrap();
    const COPIES: u32 = 1_000_000;
    let start = std::time::Instant::now();
    for _ in 0..COPIES {
        write_exact(std::hint::black_box(address), std::hint::black_box(&source)).unwrap();
    }
    let elapsed = start.elapsed();
    assert_eq!(destination, source);
    eprintln!(
        "{COPIES} direct 8-byte copies: {:.1} ns/copy",
        elapsed.as_nanos() as f64 / COPIES as f64
    );
    assert!(elapsed.as_nanos() / (COPIES as u128) < 1000);
}

#[test]
fn unaligned_pairs_preserve_bytes_around_both_ranges() {
    let source: [u8; 64] = std::array::from_fn(|i| i as u8);
    for start in 0..16 {
        let mut out = [0xffu8; 64];
        let at = 15 - start;
        // SAFETY: the source array outlives the copy.
        unsafe {
            write_mapped(
                out[at..].as_mut_ptr() as u64,
                source[start..].as_ptr() as u64,
                33,
            )
        }
        .unwrap();
        assert_eq!(out[at..at + 33], source[start..start + 33]);
        assert!(out[..at].iter().chain(&out[at + 33..]).all(|&b| b == 0xff));
    }
}

#[test]
fn fixups_return_remaining_bytes_for_both_copy_endpoints() {
    if isolated("fixups_return_remaining_bytes_for_both_copy_endpoints") {
        return;
    }
    let memory = Mapping::new();
    let address = memory.address();
    unsafe { std::ptr::write_bytes(memory.0.cast::<u8>(), 0x5a, PAGE as usize) };
    assert_eq!(
        unsafe { libc::mprotect((address + PAGE) as *mut _, PAGE as usize, libc::PROT_NONE) },
        0
    );
    #[repr(align(16))]
    struct Aligned([u8; 64]);
    let mut target = Aligned([0; 64]);
    // SAFETY: the protected page remains mapped throughout both copies.
    unsafe {
        let inaccessible = address + PAGE + 1;
        let at = target.0.as_mut_ptr() as u64;
        assert_eq!(write_mapped(at, inaccessible, 33), Err(errno::EFAULT));
        assert_eq!(write_mapped(inaccessible, at, 33), Err(errno::EFAULT));
    }
    for (prefix, count) in [(16, 32), (32, 64), (8, 32), (24, 48), (3, 7)] {
        let mut aligned = Aligned([0xa5; 64]);
        let bytes = &mut aligned.0;
        initialize_fault_slot();
        let copied =
            unsafe { aim_user_copy(address + PAGE - prefix, bytes.as_mut_ptr() as u64, count) };
        assert_eq!(copied.remaining, count - prefix as usize);
        assert_eq!(copied.error, errno::EFAULT as usize);
        assert_eq!(&bytes[..prefix as usize], vec![0x5a; prefix as usize]);
        assert_eq!(
            &bytes[prefix as usize..count],
            vec![0xa5; count - prefix as usize]
        );
        let copied =
            unsafe { aim_user_copy(bytes.as_ptr() as u64, address + PAGE - prefix, count) };
        assert_eq!(copied.remaining, count - prefix as usize);
        assert_eq!(copied.error, errno::EFAULT as usize);
    }
}

#[test]
fn only_exception_table_instructions_recover() {
    let mut context: super::super::sigframe::DarwinMcontext = unsafe { std::mem::zeroed() };
    context.pc = aim_user_copy as *const () as u64;
    assert!(!recover_fault(&mut context, 0));
    // The STR immediately after LDAR writes the owned output, and must
    // never be mistaken for a guest access.
    context.pc = unsafe { aim_user_atomic_ex_table[2].pc } + 4;
    assert!(!recover_fault(&mut context, 0));
    context.pc = read_exact as *const () as u64;
    assert!(!recover_fault(&mut context, 0));
}

#[test]
fn cold_verified_rodata_is_paged_before_copy_and_corruption_exposes_no_bytes() {
    if isolated("cold_verified_rodata_is_paged_before_copy_and_corruption_exposes_no_bytes") {
        return;
    }
    use super::super::verity_pager::{self, MappingCache, Source};
    use aim_storage::{
        fsverity::{BuildOptions, Store},
        private_fd::PrivateFd,
    };
    use std::{
        fs::{self, File},
        os::unix::fs::FileExt,
        sync::Arc,
    };
    let root = aim_paths::scratch_dir("aim-user-copy-proof");
    let mut bytes = vec![0; (2 * PAGE) as usize];
    bytes[128..141].copy_from_slice(b"cold-rodata!\0");
    bytes[PAGE as usize - 4..PAGE as usize].copy_from_slice(b"tail");
    fs::write(root.join("original"), &bytes).unwrap();
    let data = File::open(root.join("original")).unwrap();
    let store = Store::new(&root.join("proof"), &root.join("runtime")).unwrap();
    let admission = store.lock_inode(&data).unwrap();
    let guard = admission.begin_enable().unwrap();
    drop(admission);
    let prepared = guard
        .build(
            BuildOptions::new(1, 4096, vec![], PAGE, 4096).unwrap(),
            &[],
            || false,
        )
        .unwrap();
    let proof = Arc::new(guard.commit(prepared).unwrap());
    let source = Arc::new(Source::original(
        PrivateFd::adopt(data.into()).unwrap(),
        Some(proof),
        None,
        Arc::new(MappingCache::new(&root.join("cache")).unwrap()),
        None,
    ));
    let memory = Mapping::new();
    let address = memory.address();
    assert_eq!(
        unsafe { libc::mprotect(memory.0, (2 * PAGE) as usize, libc::PROT_NONE) },
        0
    );
    let registration =
        verity_pager::register(address, 2 * PAGE, 0, libc::PROT_READ, false, source.clone())
            .unwrap();
    assert_eq!(
        crate::patch::vm::region(address).unwrap().2 & libc::PROT_READ,
        0
    );
    assert_eq!(read_cstr(address + 128, PATH_MAX).unwrap(), b"cold-rodata!");
    assert_ne!(
        crate::patch::vm::region(address).unwrap().2 & libc::PROT_READ,
        0
    );
    assert_eq!(write_exact(address + 128, b"overwrite"), Err(errno::EFAULT));
    let atomic_memory = Mapping::new();
    assert_eq!(
        unsafe { libc::mprotect(atomic_memory.0, (2 * PAGE) as usize, libc::PROT_NONE) },
        0
    );
    let atomic_registration = verity_pager::register(
        atomic_memory.address(),
        2 * PAGE,
        0,
        libc::PROT_READ,
        false,
        source.clone(),
    )
    .unwrap();
    use std::sync::atomic::Ordering::SeqCst;
    assert_eq!(UserWord(atomic_memory.address()).load(SeqCst), Ok(0));
    assert_eq!(
        UserWord(atomic_memory.address()).store(7, SeqCst),
        Err(errno::EFAULT)
    );
    assert_eq!(
        UserWord(atomic_memory.address()).compare_exchange(0, 7, SeqCst, SeqCst),
        Err(errno::EFAULT)
    );
    drop(atomic_registration);
    drop(atomic_memory);

    File::options()
        .write(true)
        .open(root.join("original"))
        .unwrap()
        .write_all_at(&[99], PAGE + 20)
        .unwrap();
    // Both APIs return only the error, even though the first page is valid.
    assert_eq!(read_exact(address + PAGE - 4, 8), Err(errno::EIO));
    assert_eq!(read_cstr(address + PAGE - 4, PATH_MAX), Err(errno::EIO));
    assert_eq!(
        crate::patch::vm::region(address + PAGE).unwrap().2 & libc::PROT_READ,
        0
    );
    assert_eq!(read_cstr(address + 128, PATH_MAX).unwrap(), b"cold-rodata!");
    drop(registration);
    drop(memory);
    drop(source);
    fs::remove_dir_all(root).unwrap();
}
