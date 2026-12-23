use super::pages::private_page_copied;
use super::*;
use std::{
    fs::{self, File},
    os::unix::fs::FileExt,
};
#[test]
fn retirement_retries_failures_and_preserves_concurrent_changes() {
    let pending = AtomicBool::new(false);
    check_retirements(&pending, || panic!("unchanged mappings")).unwrap();
    pending.store(true, Ordering::Release);
    let error = check_retirements(&pending, || Err(io::Error::from_raw_os_error(libc::EIO)));
    assert_eq!(error.unwrap_err().raw_os_error(), Some(libc::EIO));
    assert!(pending.load(Ordering::Acquire));
    check_retirements(&pending, || {
        assert!(!pending.swap(true, Ordering::AcqRel));
        Ok(())
    })
    .unwrap();
    assert!(pending.load(Ordering::Acquire));
    check_retirements(&pending, || Ok(())).unwrap();
    assert!(!pending.load(Ordering::Acquire));
}

#[test]
fn published_failure_wakes_faults_without_restoring_unverified_access() {
    if super::super::fdtab::isolated_kernel_test(
        "sys::verity_pager::tests::published_failure_wakes_faults_without_restoring_unverified_access",
    ) {
        return;
    }
    let root = std::env::temp_dir().join(format!("aim-verity-fail-{}", std::process::id()));
    fs::create_dir(&root).unwrap();
    fs::write(root.join("data"), vec![37; PAGE as usize * 2]).unwrap();
    let file = File::open(root.join("data")).unwrap();
    let store =
        aim_storage::fsverity::Store::new(&root.join("proof"), &root.join("runtime")).unwrap();
    let admission = store.lock_inode(&file).unwrap();
    let enable = admission.begin_enable().unwrap();
    drop(admission);
    let prepared = enable
        .build(
            aim_storage::fsverity::BuildOptions::new(1, 4096, vec![], PAGE, 4096).unwrap(),
            &[],
            || false,
        )
        .unwrap();
    let proof = Arc::new(prepared.metadata_view().unwrap());
    use std::os::fd::AsRawFd;
    let memory = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            PAGE as usize * 2,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE,
            file.as_raw_fd(),
            0,
        )
    };
    assert_ne!(memory, libc::MAP_FAILED);
    let base = memory as u64;
    unsafe {
        std::ptr::write_volatile(memory.cast::<u8>(), 91);
    }
    let identity = Identity::from_fd(file.as_fd()).unwrap();
    track_existing(
        base,
        PAGE * 2,
        0,
        libc::PROT_READ | libc::PROT_WRITE,
        false,
        Arc::new(Source::original(
            PrivateFd::adopt(file.into()).unwrap(),
            None,
            None,
            Arc::new(MappingCache::new(&root.join("cache")).unwrap()),
            None,
        )),
    )
    .unwrap();
    let guard = prepare_enable(identity, proof).unwrap();
    // Adjacent intervals must not wait on this outstanding enable.
    wait_pending(base - PAGE, PAGE);
    wait_pending(base + 2 * PAGE, PAGE);
    let intent = fault_intent(base + PAGE + 17, Access::Read).unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    let waiter = std::thread::spawn(move || {
        tx.send(resolve(&intent)).unwrap();
    });
    assert!(
        rx.recv_timeout(std::time::Duration::from_millis(20))
            .is_err()
    );
    guard.fail_closed().unwrap();
    assert_eq!(
        rx.recv_timeout(std::time::Duration::from_secs(1)).unwrap(),
        FaultResult::Bus {
            address: base + PAGE + 17
        }
    );
    waiter.join().unwrap();
    assert_eq!(super::super::vmmap::info_at(base).unwrap().prot & 7, 0);
    let intent = fault_intent(base, Access::Write).unwrap();
    assert_eq!(resolve(&intent), FaultResult::Bus { address: base });
    drop(intent);
    assert_eq!(
        super::super::mem::mprotect([base, PAGE, libc::PROT_READ as u64, 0, 0, 0]),
        -(crate::errno::EIO as i64)
    );
    let alias = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            PAGE as usize * 2,
            libc::PROT_NONE,
            libc::MAP_PRIVATE | libc::MAP_ANON,
            -1,
            0,
        )
    };
    assert_ne!(alias, libc::MAP_FAILED);
    super::super::mem::remap_shared(alias as u64, base, PAGE * 2).unwrap();
    assert_eq!(
        unsafe { libc::mprotect(alias, PAGE as usize * 2, libc::PROT_READ) },
        0
    );
    assert_eq!(unsafe { std::ptr::read_volatile(alias.cast::<u8>()) }, 91);
    assert_eq!(
        unsafe { std::ptr::read_volatile(alias.cast::<u8>().add(PAGE as usize)) },
        37
    );
    {
        let _epoch = mutation();
    }
    clear().unwrap();
    assert!(used_slots().is_empty());
    assert!(mapping_view(base, PAGE * 2).is_none());
    assert!(fault_intent(base, Access::Read).is_none());
    unsafe {
        libc::munmap(memory, PAGE as usize * 2);
        libc::munmap(alias, PAGE as usize * 2);
    }
    drop(enable);
    drop(prepared);
    fs::remove_dir_all(root).unwrap();
}
#[test]
fn local_prepare_abort_restores_actual_private_cow_and_original_mapping() {
    use std::os::fd::AsRawFd;
    let root = aim_paths::scratch_dir("aim-verity-prepare");
    fs::write(root.join("data"), vec![37; PAGE as usize * 2]).unwrap();
    let file = File::open(root.join("data")).unwrap();
    let store =
        aim_storage::fsverity::Store::new(&root.join("proof"), &root.join("runtime")).unwrap();
    let admission = store.lock_inode(&file).unwrap();
    let guard = admission.begin_enable().unwrap();
    drop(admission);
    let blob = guard
        .build(
            aim_storage::fsverity::BuildOptions::new(1, 4096, vec![], PAGE, 4096).unwrap(),
            &[],
            || false,
        )
        .unwrap();
    let proof = Arc::new(blob.metadata_view().unwrap());
    assert!(
        store
            .lookup(Identity::from_fd(file.as_fd()).unwrap())
            .unwrap()
            .is_none()
    );
    let memory = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            PAGE as usize * 2,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE,
            file.as_raw_fd(),
            0,
        )
    };
    assert_ne!(memory, libc::MAP_FAILED);
    let base = memory as u64;
    unsafe { std::ptr::write_volatile(memory.cast::<u8>(), 91) };
    let data = PrivateFd::adopt(file.into()).unwrap();
    let identity = Identity::from_fd(data.as_fd()).unwrap();
    track_existing(
        base,
        PAGE * 2,
        0,
        libc::PROT_READ | libc::PROT_WRITE,
        false,
        Arc::new(Source {
            data,
            proof: None,
            description: None,
            cache: Arc::new(MappingCache::new(&root.join("cache")).unwrap()),
            extent: None,
            derivative: None,
        }),
    )
    .unwrap();
    let writable = File::options()
        .read(true)
        .write(true)
        .open(root.join("data"))
        .unwrap();
    let shared = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            PAGE as usize,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_SHARED,
            writable.as_raw_fd(),
            0,
        )
    };
    assert_ne!(shared, libc::MAP_FAILED);
    let data = PrivateFd::adopt(writable.into()).unwrap();
    track_existing(
        shared as u64,
        PAGE,
        0,
        libc::PROT_READ | libc::PROT_WRITE,
        true,
        Arc::new(Source {
            data,
            proof: None,
            description: None,
            cache: Arc::new(MappingCache::new(&root.join("cache")).unwrap()),
            extent: None,
            derivative: None,
        }),
    )
    .unwrap();
    assert_eq!(
        prepare_enable(identity, proof.clone())
            .err()
            .unwrap()
            .raw_os_error(),
        Some(libc::ETXTBSY)
    );
    assert_eq!(unsafe { std::ptr::read_volatile(memory.cast::<u8>()) }, 91);
    forget(shared as u64, PAGE).unwrap();
    unsafe {
        libc::munmap(shared, PAGE as usize);
    }
    let prepared = prepare_enable(identity, proof).unwrap();
    assert_eq!(unsafe { std::ptr::read_volatile(memory.cast::<u8>()) }, 91);
    let mutator_started = Arc::new(AtomicBool::new(false));
    let started = mutator_started.clone();
    let mutator_finished = Arc::new(AtomicBool::new(false));
    let finished = mutator_finished.clone();
    let mutator = std::thread::spawn(move || {
        started.store(true, Ordering::Release);
        let _epoch = mutation();
        assert_eq!(
            unsafe { std::ptr::read_volatile((base + PAGE) as *const u8) },
            37
        );
        finished.store(true, Ordering::Release);
    });
    while !mutator_started.load(Ordering::Acquire) {
        std::thread::yield_now();
    }
    assert!(!mutator_finished.load(Ordering::Acquire));
    let waiting = fault_intent(base + PAGE, Access::Read).unwrap();
    let entered = Arc::new(AtomicBool::new(false));
    let ready = entered.clone();
    let fault = std::thread::spawn(move || {
        ready.store(true, Ordering::Release);
        resolve(&waiting)
    });
    while !entered.load(Ordering::Acquire) {
        std::thread::yield_now();
    }
    prepared.abort().unwrap();
    assert_eq!(fault.join().unwrap(), FaultResult::Retry);
    mutator.join().unwrap();
    assert!(mutator_finished.load(Ordering::Acquire));
    assert!(store.lookup(identity).unwrap().is_none());
    assert_eq!(unsafe { std::ptr::read_volatile(memory.cast::<u8>()) }, 91);
    assert_eq!(
        unsafe { std::ptr::read_volatile((base + PAGE) as *const u8) },
        37
    );
    assert!(fault_intent(base, Access::Read).is_none());
    let view = Arc::new(blob.metadata_view().unwrap());
    let committed = prepare_enable(identity, view).unwrap();
    assert_eq!(committed.records[0].copied, [true, false]);
    committed.commit().unwrap();
    assert_eq!(unsafe { std::ptr::read_volatile(memory.cast::<u8>()) }, 91);
    let corrupt = File::options().write(true).open(root.join("data")).unwrap();
    corrupt.write_all_at(&[99], PAGE + 20).unwrap();
    drop(corrupt);
    let clean = fault_intent(base + PAGE + 20, Access::Read).unwrap();
    assert_eq!(
        resolve(&clean),
        FaultResult::Bus {
            address: base + PAGE + 20
        }
    );
    drop(clean);
    assert_eq!(unsafe { std::ptr::read_volatile(memory.cast::<u8>()) }, 91);
    assert!(store.lookup(identity).unwrap().is_none());
    forget(base, PAGE * 2).unwrap();
    unsafe {
        libc::munmap(memory, PAGE as usize * 2);
    }
    fs::remove_dir_all(root).unwrap();
}
#[test]
fn private_cow_provenance_is_reported_by_actual_mach_page_owner() {
    use std::os::fd::AsRawFd;
    let root = aim_paths::scratch_dir("aim-verity-cow");
    let path = root.join("data");
    fs::write(&path, vec![37; PAGE as usize * 2]).unwrap();
    let file = File::open(&path).unwrap();
    let map = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            PAGE as usize * 2,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE,
            file.as_raw_fd(),
            0,
        )
    };
    assert_ne!(map, libc::MAP_FAILED);
    let base = map as u64;
    assert_eq!(unsafe { std::ptr::read_volatile(map.cast::<u8>()) }, 37);
    assert!(!private_page_copied(base).unwrap());
    unsafe { std::ptr::write_volatile(map.cast::<u8>(), 91) };
    assert!(private_page_copied(base).unwrap());
    assert!(!private_page_copied(base + PAGE).unwrap());
    assert_eq!(unsafe { libc::munmap(map, PAGE as usize * 2) }, 0);
    drop(file);
    fs::remove_dir_all(root).unwrap();
}
#[test]
fn worker_verifies_touched_page_before_publish_and_rejects_corrupt_neighbor() {
    let root = aim_paths::scratch_dir("aim-verity-pager");
    let bytes = vec![37; PAGE as usize * 2];
    fs::write(root.join("data"), &bytes).unwrap();
    let data = File::open(root.join("data")).unwrap();
    let store =
        aim_storage::fsverity::Store::new(&root.join("proof"), &root.join("runtime")).unwrap();
    let admission = store.lock_inode(&data).unwrap();
    let guard = admission.begin_enable().unwrap();
    drop(admission);
    let prepared = guard
        .build(
            aim_storage::fsverity::BuildOptions::new(1, 4096, vec![], PAGE, 4096).unwrap(),
            &[],
            || false,
        )
        .unwrap();
    let proof = Arc::new(guard.commit(prepared).unwrap());
    let source = Arc::new(Source {
        data: PrivateFd::adopt(data.into()).unwrap(),
        proof: Some(proof),
        description: None,
        cache: Arc::new(MappingCache::new(&root.join("cache")).unwrap()),
        extent: None,
        derivative: None,
    });
    let memory = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            (PAGE * 3) as usize,
            libc::PROT_NONE,
            libc::MAP_PRIVATE | libc::MAP_ANON,
            -1,
            0,
        )
    };
    assert_ne!(memory, libc::MAP_FAILED);
    let base = memory as u64;
    let mut registration = register(
        base,
        PAGE * 2,
        0,
        libc::PROT_READ | libc::PROT_WRITE,
        false,
        source.clone(),
    )
    .unwrap();
    // /proc/pid/mem may read PROT_NONE, but must fault in authenticated
    // bytes through this owner rather than aliasing the empty reservation.
    let forced = register(
        base + PAGE * 2,
        PAGE,
        0,
        libc::PROT_NONE,
        false,
        source.clone(),
    )
    .unwrap();
    assert_eq!(
        super::super::proc_mem::transfer(
            super::super::proc_mem::epoch(),
            base + PAGE * 2,
            8,
            false,
            &[]
        ),
        (8, vec![37; 8])
    );
    assert_eq!(
        super::super::vmmap::info_at(base + PAGE * 2).unwrap().prot & 7,
        0
    );
    assert_eq!(
        fault_intent(base + PAGE * 2 - 1, Access::Read)
            .unwrap()
            .slot,
        registration.slot
    );
    assert_eq!(
        fault_intent(base + PAGE * 2, Access::Read).unwrap().slot,
        forced.slot
    );
    drop(forced);
    assert!(fault_intent(base + PAGE * 2, Access::Read).is_none());
    let first = fault_intent(base + 17, Access::Read).unwrap();
    assert_eq!(
        std::thread::spawn(move || resolve(&first)).join().unwrap(),
        FaultResult::Verified
    );
    assert_eq!(
        unsafe { std::ptr::read_volatile((base + 17) as *const u8) },
        37
    );
    unsafe { std::ptr::write_volatile((base + 17) as *mut u8, 91) };
    let repeated = fault_intent(base + 17, Access::Write).unwrap();
    assert_eq!(resolve(&repeated), FaultResult::Verified);
    drop(repeated);
    assert_eq!(
        unsafe { std::ptr::read_volatile((base + 17) as *const u8) },
        91
    ); // COW content is not republished over a completed page.
    registration.discard(base, PAGE).unwrap();
    let reread = fault_intent(base + 17, Access::Read).unwrap();
    assert_eq!(resolve(&reread), FaultResult::Verified);
    drop(reread);
    assert_eq!(
        unsafe { std::ptr::read_volatile((base + 17) as *const u8) },
        37
    );
    let corrupt = File::options().write(true).open(root.join("data")).unwrap();
    corrupt.write_all_at(&[99], PAGE + 20).unwrap();
    drop(corrupt);
    let second = fault_intent(base + PAGE + 20, Access::Read).unwrap();
    assert_eq!(
        resolve(&second),
        FaultResult::Bus {
            address: base + PAGE + 20
        }
    );
    drop(second);
    let execute = fault_intent(base, Access::Execute).unwrap();
    assert_eq!(resolve(&execute), FaultResult::Permission);
    drop(execute);
    assert_eq!(
        register(
            base + PAGE * 2,
            PAGE,
            0,
            libc::PROT_WRITE,
            true,
            source.clone()
        )
        .err()
        .unwrap()
        .raw_os_error(),
        Some(libc::EACCES)
    );
    let held = fault_intent(base, Access::Read).unwrap();
    let retired = Arc::new(AtomicBool::new(false));
    let finished = retired.clone();
    let cleanup = std::thread::spawn(move || {
        registration.retire();
        finished.store(true, Ordering::Release);
    });
    while fault_intent(base, Access::Read).is_some() {
        std::thread::yield_now();
    }
    assert!(!retired.load(Ordering::Acquire));
    drop(held);
    cleanup.join().unwrap();
    assert!(retired.load(Ordering::Acquire));
    assert!(fault_intent(base, Access::Read).is_none());
    assert_eq!(unsafe { libc::munmap(memory, (PAGE * 3) as usize) }, 0);
    let reservation = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            (PAGE * 3) as usize,
            libc::PROT_NONE,
            libc::MAP_PRIVATE | libc::MAP_ANON,
            -1,
            0,
        )
    };
    assert_ne!(reservation, libc::MAP_FAILED);
    let address = reservation as u64;
    retain(
        register(
            address,
            PAGE * 3,
            0,
            libc::PROT_READ | libc::PROT_WRITE,
            false,
            source,
        )
        .unwrap(),
    );
    let good = fault_intent(address + 1, Access::Read).unwrap();
    assert_eq!(resolve(&good), FaultResult::Verified);
    drop(good);
    assert!(protect_range(address, PAGE, libc::PROT_READ).unwrap());
    let denied = fault_intent(address + 1, Access::Write).unwrap();
    assert_eq!(resolve(&denied), FaultResult::Permission);
    drop(denied);
    assert!(discard_range(address, PAGE).unwrap());
    let rechecked = fault_intent(address + 1, Access::Read).unwrap();
    assert_eq!(resolve(&rechecked), FaultResult::Verified);
    drop(rechecked);
    assert_eq!(
        replace_range(address + PAGE, PAGE, || -(libc::ENOMEM as i64)),
        -(libc::ENOMEM as i64)
    );
    assert!(fault_intent(address + PAGE + 1, Access::Read).is_some());
    assert_eq!(replace_range(address + PAGE, PAGE, || 0), 0);
    assert!(fault_intent(address + PAGE + 1, Access::Read).is_none());
    assert!(fault_intent(address + 1, Access::Read).is_some());
    assert!(fault_intent(address + PAGE * 2 + 1, Access::Read).is_some());
    forget(address, PAGE * 3).unwrap();
    assert!(fault_intent(address + 1, Access::Read).is_none());
    assert_eq!(unsafe { libc::munmap(reservation, (PAGE * 3) as usize) }, 0);
    fs::remove_dir_all(root).unwrap();
}
