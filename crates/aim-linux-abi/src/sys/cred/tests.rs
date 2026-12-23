use super::*;

#[test]
fn renicing_checks_owner_then_target_limit() {
    let caller = Identity {
        uid: [10050; 4],
        cap_eff: 0,
        ..Identity::default()
    };
    let mut target = caller.clone();
    target.rlimits[RLIMIT_NICE] = Some((20, 40));
    assert_eq!(renice_permission(&caller, &target, 10, 0), Ok(()));
    assert_eq!(
        renice_permission(&caller, &target, 10, -1),
        Err(-(EACCES as i64))
    );
    assert_eq!(renice_permission(&caller, &target, -4, -4), Ok(()));
    assert_eq!(renice_permission(&caller, &target, -4, 19), Ok(()));
    target.uid = [10051; 4];
    assert_eq!(
        renice_permission(&caller, &target, 10, 10),
        Err(-(EPERM as i64))
    );
    target.uid[1] = caller.uid[1];
    assert_eq!(renice_permission(&caller, &target, 10, 0), Ok(()));
    target.uid[1] = 10051;
    target.uid[2] = caller.uid[1];
    assert_eq!(
        renice_permission(&caller, &target, 10, 19),
        Err(-(EPERM as i64))
    );
    let privileged = Identity {
        cap_eff: 1 << CAP_SYS_NICE,
        ..caller
    };
    assert_eq!(renice_permission(&privileged, &target, 19, -20), Ok(()));
    target.uid = privileged.uid;
    target.rlimits[RLIMIT_NICE] = Some((40, 40));
    let unprivileged = Identity {
        cap_eff: 0,
        ..privileged
    };
    assert_eq!(renice_permission(&unprivileged, &target, 19, -20), Ok(()));
}

const LOGD: &str = "# aim-guest-init identity v1\nservice\tlogd\nuid\t1036\ngid\t1036\n\
    groups\t1000 1032 3009\ncap_effective\t0x440000000\ncap_permitted\t0x440000000\n\
    cap_inheritable\t0x440000000\ncap_ambient\t0x440000000\ncap_bounding\t0x440000000\n\
    seclabel\t\npriority\t10\noom_score_adj\t-1000\nrlimit\t7\t32768\t32768\n\
    rlimit\t13\t40\t40\nrlimit\t7\t1024\tunlimited\nfuture\tkey\n";

#[test]
fn identity_files_parse_and_round_trip() {
    let id = Identity::parse(LOGD).unwrap();
    assert_eq!((id.uid, id.gid), ([1036; 4], [1036; 4]));
    assert_eq!(id.groups, [1000, 1032, 3009]);
    assert_eq!((id.cap_eff, id.cap_bset), (0x4_4000_0000, 0x4_4000_0000));
    assert_eq!((id.priority, id.oom_score_adj), (10, -1000));
    // Later lines for a resource win.
    assert_eq!(id.rlimits[7], Some((1024, u64::MAX)));
    assert_eq!(id.rlimits[13], Some((40, 40)));
    assert_eq!(Identity::parse(&id.to_text()).unwrap(), id);

    let mut split = id.clone();
    split.uid = [1000, 0, 0, 0];
    split.securebits = SECBIT_KEEP_CAPS;
    assert_eq!(Identity::parse(&split.to_text()).unwrap(), split);
    // A saved id other than the effective one, as kill(2) checks it.
    split.uid = [10060, 10060, 10050, 10060];
    split.gid = [10060, 0, 10050, 0];
    assert_eq!(Identity::parse(&split.to_text()).unwrap(), split);
}

#[test]
fn capabilities_default_as_init_leaves_them() {
    let root = Identity::parse("uid\t0\ngid\t0\n").unwrap();
    assert_eq!((root.cap_eff, root.cap_perm), (CAP_FULL, CAP_FULL));
    let shell = Identity::parse("uid\t2000\ngid\t2000\n").unwrap();
    assert_eq!(
        (shell.cap_eff, shell.cap_perm, shell.cap_bset),
        (0, 0, CAP_FULL)
    );
}

#[test]
fn dropping_root_clears_capabilities_unless_kept() {
    let mut id = Identity::default();
    let old = id.uid;
    id.uid = [1000; 4];
    id.fix_setuid(old);
    assert_eq!((id.cap_eff, id.cap_perm), (0, 0));

    let mut id = Identity {
        securebits: SECBIT_KEEP_CAPS,
        ..Identity::default()
    };
    let old = id.uid;
    id.uid = [1000; 4];
    id.fix_setuid(old);
    assert_eq!((id.cap_eff, id.cap_perm), (0, CAP_FULL));
}

#[test]
fn exec_keeps_ambient_capabilities_for_non_root() {
    let mut id = Identity::parse(LOGD).unwrap();
    id.exec_transform();
    assert_eq!((id.cap_eff, id.cap_perm), (0x4_4000_0000, 0x4_4000_0000));
    let mut root = Identity {
        cap_bset: 0xff,
        ..Identity::default()
    };
    root.exec_transform();
    assert_eq!((root.cap_eff, root.cap_perm), (0xff, 0xff));
}

#[test]
fn shared_entries_replace_init_links_and_handle_large_groups() {
    let dir = std::env::temp_dir().join(format!("aim-cred-test-{}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    let file = dir.join("logd.identity");
    std::fs::write(&file, LOGD).unwrap();
    let pid = std::process::id() as i32;
    let path = dir.join(pid.to_string());
    std::os::unix::fs::symlink(&file, &path).unwrap();
    let mut id = Identity::parse(LOGD).unwrap();
    let read = || process_identity::with_entry(&path, |text| Identity::parse(text).unwrap());
    assert_eq!(read().unwrap(), id);
    for n in [0, 500, 1200, 65536, 0, 0] {
        id.uid = [id.uid[0] + 1; 4];
        id.groups = (0..n).collect();
        process_identity::publish(&dir, pid, &id.to_text()).unwrap();
        assert_eq!(read().unwrap(), id);
        assert!(!path.exists());
        assert_eq!(process_identity::pids(&dir).unwrap(), vec![pid]);
    }
    assert_eq!(std::fs::read_to_string(&file).unwrap(), LOGD);
    process_identity::forget(&dir, pid).unwrap();
    assert!(read().is_err());
    assert!(process_identity::pids(&dir).unwrap().is_empty());
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn prlimit_answers_efault_for_memory_it_cannot_copy() {
    if super::super::fdtab::isolated_kernel_test(
        "sys::cred::tests::prlimit_answers_efault_for_memory_it_cannot_copy",
    ) {
        return;
    }
    crate::diag::install_signal_handlers();
    const RLIMIT_NPROC: u64 = 6;
    let page = 16384;
    // SAFETY: two fresh anonymous pages, unmapped below.
    let p = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            2 * page,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANON,
            -1,
            0,
        )
    };
    assert_ne!(p, libc::MAP_FAILED);
    let at = p as u64;
    assert_eq!(prlimit(163, [RLIMIT_NPROC, at, 0, 0, 0, 0]), 0);
    // SAFETY: our page.
    let [soft, hard] = unsafe { (p as *const [u64; 2]).read() };
    assert!(soft <= hard);
    // A write that would straddle into an inaccessible page, and a
    // read-only page (Chromium's AssertMemoryIsReadOnly).
    // SAFETY: our second page.
    assert_eq!(
        unsafe { libc::mprotect(p.byte_add(page), page, libc::PROT_NONE) },
        0
    );
    let end = at + page as u64 - 8;
    assert_eq!(
        prlimit(163, [RLIMIT_NPROC, end, 0, 0, 0, 0]),
        -(EFAULT as i64)
    );
    // SAFETY: our page.
    assert_eq!(unsafe { libc::mprotect(p, page, libc::PROT_READ) }, 0);
    assert_eq!(
        prlimit(163, [RLIMIT_NPROC, at, 0, 0, 0, 0]),
        -(EFAULT as i64)
    );
    assert_eq!(
        prlimit(261, [0, RLIMIT_NPROC, 0, at, 0, 0]),
        -(EFAULT as i64)
    );
    // Reading the new limit (the current one) from it is fine; an
    // inaccessible one is not. The pages stay mapped until the end, so
    // no other thread can map memory there meanwhile and have the
    // limit read from it.
    assert_eq!(prlimit(164, [RLIMIT_NPROC, at, 0, 0, 0, 0]), 0);
    // SAFETY: our pages.
    assert_eq!(unsafe { libc::mprotect(p, 2 * page, libc::PROT_NONE) }, 0);
    assert_eq!(
        prlimit(164, [RLIMIT_NPROC, at, 0, 0, 0, 0]),
        -(EFAULT as i64)
    );
    // SAFETY: our pages.
    assert_eq!(unsafe { libc::munmap(p, 2 * page) }, 0);
}
