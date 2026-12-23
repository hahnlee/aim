use super::*;

#[test]
fn key_identifier_is_hkdf_sha512_with_the_fscrypt_info() {
    // The same construction computed with Python's hmac and hashlib.
    assert_eq!(
        key_identifier(&[0x11; 64]),
        [
            0x8c, 0x0d, 0xb1, 0x23, 0x7b, 0xaf, 0x96, 0x86, 0x81, 0xeb, 0xa8, 0xc1, 0x23, 0x9f,
            0x13, 0x2e
        ]
    );
}

#[test]
fn keyring_lock_covers_the_whole_change() {
    let dir = crate::scratch_dir("fscrypt-keyring-lock");
    let (runtime, data) = (dir.join("run"), dir.join("data"));
    fs::create_dir_all(&runtime).unwrap();
    fs::create_dir_all(&data).unwrap();
    Owner::prepare(&runtime, &data).unwrap();
    let owner = Owner::locate(&runtime).unwrap().unwrap();
    let probe = Owner::locate(&runtime).unwrap().unwrap();
    let during = owner
        .change(|_, _| probe.region.keyring().lock.owner())
        .unwrap();
    let after = probe.region.keyring().lock.owner().unwrap();
    fs::remove_dir_all(dir).unwrap();
    assert_eq!(during, Some(std::process::id() as i32));
    assert_eq!(after, None);
}

/// The users of keys are the syscall layer's tests (`sys/fscrypt.rs`).
#[test]
fn a_boot_empties_the_keyring_and_drops_the_roots_that_are_gone() {
    let dir = crate::scratch_dir("fscrypt-owner");
    let (runtime, data) = (dir.join("run"), dir.join("data"));
    fs::create_dir_all(&runtime).unwrap();
    fs::create_dir_all(data.join("root")).unwrap();
    Owner::prepare(&runtime, &data).unwrap();
    for name in ["fscrypt-keyring", "fscrypt-state"] {
        assert!(!runtime.join(name).exists());
    }
    {
        let name = LOCATOR;
        let mode = fs::metadata(runtime.join(name))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600, "{name}");
    }
    let owner = Owner::locate(&runtime).unwrap().unwrap();
    assert_eq!(owner.device(), fs::metadata(&data).unwrap().dev());
    assert!(!owner.has_policies().unwrap());
    assert!(!owner.locking());
    // A v1 context naming the descriptor [1; 8], as the layer stores it.
    let root = data.join("root");
    let context = [&[1u8, 1, 4, 0][..], &[1; 8], &[0; 16]].concat();
    let path = std::ffi::CString::new(root.as_os_str().as_bytes()).unwrap();
    let set = unsafe {
        libc::setxattr(
            path.as_ptr(),
            CONTEXT.as_ptr(),
            context.as_ptr().cast(),
            context.len(),
            0,
            0,
        )
    };
    assert_eq!(set, 0);
    let v1 = Spec::Descriptor([1; 8]);
    let inode = fs::metadata(&root).unwrap().ino();
    owner.policy_root(v1, inode).unwrap();
    assert!(owner.has_policies().unwrap());
    assert!(owner.locking());
    assert!(!owner.has_key(v1).unwrap());
    owner.add_key(v1, None).unwrap();
    assert!(!owner.locking());
    assert!(owner.has_key(v1).unwrap());
    // The next boot: the keyring is empty, the root is kept.
    Owner::prepare(&runtime, &data).unwrap();
    assert_eq!(owner.key_status(v1, 0).unwrap(), None);
    assert!(!owner.has_key(v1).unwrap());
    assert!(owner.locking());
    // A root removed during the boot (as init removes the previous
    // boot's /data/per_boot) is dropped, and with it the absent key.
    let generation = owner.region.keyring().generation();
    owner.removed(inode + 1).unwrap();
    assert_eq!(
        owner.region.keyring().generation(),
        generation
    );
    fs::remove_dir(&root).unwrap();
    owner.removed(inode).unwrap();
    assert!(owner.has_policies().unwrap());
    assert!(!owner.locking());
    Owner::prepare(&runtime, &data).unwrap();
    assert!(!owner.locking());
    // The secret persists, so names stay stable across boots.
    let mut name = *b"name";
    owner.cipher(&[0; 16], &mut name);
    let again = Owner::locate(&runtime).unwrap().unwrap();
    again.cipher(&[0; 16], &mut name);
    assert_eq!(&name, b"name");
    fs::remove_dir_all(dir).unwrap();
}

/// A policy stored on a directory whose recording a boot did not
/// reach is recorded when it is set again, and only for a root.
#[test]
fn a_policy_set_again_records_its_root() {
    let dir = crate::scratch_dir("fscrypt-rerecord");
    let (runtime, data) = (dir.join("run"), dir.join("data"));
    fs::create_dir_all(&runtime).unwrap();
    fs::create_dir_all(data.join("misc/vold")).unwrap();
    Owner::prepare(&runtime, &data).unwrap();
    let owner = Owner::locate(&runtime).unwrap().unwrap();
    owner.encrypt().unwrap();
    assert!(owner.has_policies().unwrap());
    assert!(owner.roots().unwrap().is_empty());
    let policy = [&[2u8, 1, 4, 2, 0, 0, 0, 0][..], &[7; 16]].concat();
    let misc = data.join("misc");
    store(&misc, &[&policy[..], &[0; NONCE]].concat()).unwrap();
    inherit(&misc, &misc.join("vold")).unwrap();
    owner.set_policy(&misc.join("vold"), &policy).unwrap();
    assert!(owner.roots().unwrap().is_empty());
    owner.set_policy(&misc, &policy).unwrap();
    let roots = owner.roots().unwrap();
    assert_eq!(roots.len(), 1);
    assert_eq!(roots[0].inode, fs::metadata(&misc).unwrap().ino());
    assert!(owner.locking());
    owner.set_policy(&misc, &policy).unwrap();
    assert!(owner.roots().unwrap() == roots);
    fs::remove_dir_all(dir).unwrap();
}

/// The first protector claimed is kept; another is answered with it,
/// and a record naming none is corrupt.
#[test]
fn the_ce_protector_is_claimed_once_and_a_corrupt_record_is_refused() {
    let dir = crate::scratch_dir("fscrypt-ce-protector");
    let (runtime, data) = (dir.join("run"), dir.join("data"));
    fs::create_dir_all(&runtime).unwrap();
    Owner::prepare(&runtime, &data).unwrap();
    let owner = Owner::locate(&runtime).unwrap().unwrap();
    let claim = |protector| owner.claim_ce_protection(protector).unwrap();
    assert_eq!(claim(CeProtector::Original), None);
    assert_eq!(claim(CeProtector::Original), None);
    assert_eq!(claim(CeProtector::AppHost), Some(CeProtector::Original));
    fs::write(data.join("fscrypt").join(CE_PROTECTOR), "something").unwrap();
    let error = owner.claim_ce_protection(CeProtector::AppHost).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    assert!(error.to_string().contains("corrupt"), "{error}");
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_secret_is_whole_or_absent_and_a_corrupt_one_fails_the_boot() {
    let dir = crate::scratch_dir("fscrypt-secret");
    // A boot killed before linking the secret left only the next one.
    fs::create_dir_all(dir.join("fscrypt")).unwrap();
    fs::write(dir.join("fscrypt").join(SECRET_NEXT), b"short").unwrap();
    Owner::prepare(&dir, &dir).unwrap();
    assert_eq!(
        fs::read(dir.join("fscrypt").join(SECRET)).unwrap().len(),
        32
    );
    assert!(!dir.join("fscrypt").join(SECRET_NEXT).exists());
    fs::write(dir.join("fscrypt").join(SECRET), b"short").unwrap();
    let error = Owner::prepare(&dir, &dir).err().unwrap();
    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_writer_killed_mid_change_leaves_the_keyring_whole() {
    let dir = crate::scratch_dir("fscrypt-crash");
    Owner::prepare(&dir, &dir).unwrap();
    let owner = Owner::locate(&dir).unwrap().unwrap();
    let v2 = Spec::Identifier([7; 16]);
    owner.add_key(v2, Some(1000)).unwrap();
    // A killed writer left bytes in the inactive bank without committing.
    let ring = owner.region.keyring();
    ring.stage("i07070707 10", &ring.lock.lock().unwrap())
        .unwrap();
    let status = owner.key_status(v2, 1000).unwrap().unwrap();
    assert_eq!((status.users, status.added_by_self), (1, true));
    owner.add_key(v2, Some(1001)).unwrap();
    assert_eq!(owner.key_status(v2, 1001).unwrap().unwrap().users, 2);
    assert_eq!(
        owner.remove_key(v2, 1000, false).unwrap(),
        Removal::OtherUsers
    );
    fs::remove_dir_all(dir).unwrap();
}

/// What a host process makes below an encrypted directory takes
/// its policy, as the kernel would have given it, with a nonce of its
/// own; what already has one keeps it.
#[test]
fn host_made_inodes_adopt_the_policy_of_their_tree() {
    let dir = crate::scratch_dir("fscrypt-adopt");
    let context = [&[1u8, 1, 4, 0][..], &[1; 8], &[0; 16]].concat();
    let (system, plain) = (dir.join("system"), dir.join("plain"));
    fs::create_dir_all(&plain).unwrap();
    fs::create_dir(&system).unwrap();
    store(&system, &context).unwrap();
    let nested = system.join("users/0");
    fs::create_dir_all(&nested).unwrap();
    let file = nested.join("settings.xml");
    fs::write(&file, b"").unwrap();
    adopt(&file).unwrap();
    for made in [system.join("users"), nested.clone(), file.clone()] {
        let own = super::context(&made).unwrap().expect("adopted");
        assert_eq!(policy(&own), policy(&context), "{}", made.display());
        assert_ne!(own[12..], context[12..]);
    }
    let kept = super::context(&file).unwrap();
    crate::guest_inode::record(&file, Default::default()).unwrap();
    assert_eq!(super::context(&file).unwrap(), kept);
    // A tree without a policy stays without.
    fs::write(plain.join("file"), b"").unwrap();
    adopt(&plain.join("file")).unwrap();
    assert_eq!(super::context(&plain.join("file")).unwrap(), None);
    // guest_inode::record is the host-side creation path.
    let recorded = system.join("recorded");
    fs::write(&recorded, b"").unwrap();
    crate::guest_inode::record(&recorded, Default::default()).unwrap();
    assert!(super::context(&recorded).unwrap().is_some());
    // An owner that gave its inode a policy when it made it changes
    // the guest owner without adopting.
    let changed = system.join("changed");
    fs::write(&changed, b"").unwrap();
    crate::guest_inode::change(&changed, Default::default()).unwrap();
    assert_eq!(super::context(&changed).unwrap(), None);
    // A copy made into a directory without a policy drops its source's.
    let copy = plain.join("copy");
    fs::copy(&file, &copy).unwrap();
    assert!(super::context(&copy).unwrap().is_some());
    inherit(&plain, &copy).unwrap();
    assert_eq!(super::context(&copy).unwrap(), None);
    fs::remove_dir_all(dir).unwrap();
}

/// Inodes an earlier build wrote below an encrypted directory without
/// a policy are listed, and repaired once: each takes its directory's,
/// a directory before what it holds; what has a policy, an unencrypted
/// tree and a special file are left as they are.
#[test]
fn policy_less_inodes_are_listed_and_repaired_once() {
    let dir = crate::scratch_dir("fscrypt-repair");
    let (runtime, data) = (dir.join("run"), dir.join("data"));
    let volume = data.join("data");
    fs::create_dir_all(&runtime).unwrap();
    for path in ["system/users/0", "user/0", "plain/sub"] {
        fs::create_dir_all(volume.join(path)).unwrap();
    }
    Owner::prepare(&runtime, &data).unwrap();
    let owner = Owner::locate(&runtime).unwrap().unwrap();
    // A data directory an earlier build encrypted: the table, no mark.
    replace(&data.join("fscrypt").join(TABLE_NEXT), &owner.table, "").unwrap();
    let system = [&[2u8, 1, 4, 2, 0, 0, 0, 0][..], &[7; 16], &[0; NONCE]].concat();
    let ce = [&[2u8, 1, 4, 2, 0, 0, 0, 0][..], &[9; 16], &[0; NONCE]].concat();
    store(&volume.join("system"), &system).unwrap();
    store(&volume.join("user/0"), &ce).unwrap();
    fs::write(volume.join("system/users/0/settings.xml"), b"").unwrap();
    fs::write(volume.join("user/0/written"), b"").unwrap();
    fs::write(volume.join("plain/sub/file"), b"").unwrap();
    std::os::unix::fs::symlink("target", volume.join("system/link")).unwrap();
    // A link to a directory is an inode of its own; the walk does not
    // follow it into the unencrypted tree it names.
    std::os::unix::fs::symlink("../plain", volume.join("system/plain")).unwrap();
    // A directory with a policy of its own keeps it, and what it holds
    // takes that one.
    let own = [&[2u8, 1, 4, 2, 0, 0, 0, 0][..], &[3; 16], &[0; NONCE]].concat();
    fs::create_dir(volume.join("system/own")).unwrap();
    store(&volume.join("system/own"), &own).unwrap();
    fs::write(volume.join("system/own/file"), b"").unwrap();
    let adopted = volume.join("system/adopted");
    fs::write(&adopted, b"").unwrap();
    adopt(&adopted).unwrap();
    let kept = super::context(&adopted).unwrap();
    let socket = volume.join("system/socket");
    std::os::unix::net::UnixListener::bind(&socket).unwrap();
    let sorted = |mut paths: Vec<PathBuf>| {
        paths.sort();
        paths
    };
    let expected: Vec<PathBuf> = [
        "system/link",
        "system/own/file",
        "system/plain",
        "system/users",
        "system/users/0",
        "system/users/0/settings.xml",
        "user/0/written",
    ]
    .iter()
    .map(|path| volume.join(path))
    .collect();
    assert_eq!(sorted(policy_less(&volume).unwrap()), expected);
    assert_eq!(
        sorted(owner.repair_once(&volume).unwrap().unwrap()),
        expected
    );
    assert!(policy_less(&volume).unwrap().is_empty());
    for (path, from) in [
        ("system/users/0/settings.xml", &system),
        ("system/link", &system),
        ("system/plain", &system),
        ("system/own", &own),
        ("system/own/file", &own),
        ("user/0/written", &ce),
    ] {
        let own = super::context(&volume.join(path)).unwrap().unwrap();
        assert_eq!(policy(&own), policy(from), "{path}");
    }
    assert_eq!(super::context(&adopted).unwrap(), kept);
    assert_eq!(super::context(&socket).unwrap(), None);
    for plain in ["plain", "plain/sub", "plain/sub/file"] {
        assert_eq!(super::context(&volume.join(plain)).unwrap(), None);
    }
    // Repaired once, the filesystem is whole: later mounts skip the walk.
    fs::write(volume.join("system/later"), b"").unwrap();
    assert_eq!(owner.repair_once(&volume).unwrap(), None);
    assert_eq!(policy_less(&volume).unwrap(), [volume.join("system/later")]);
    // A mark of a build before a writer fix, or one unreadable, is
    // walked again.
    let whole = data.join("fscrypt").join(WHOLE);
    for older in [format!("{}\n", WHOLE_VERSION - 1), "?".to_string()] {
        fs::write(volume.join("system/later"), b"").unwrap();
        withdraw(&volume.join("system/later")).unwrap();
        fs::write(&whole, older).unwrap();
        let repaired = owner.repair_once(&volume).unwrap().unwrap();
        assert_eq!(repaired, [volume.join("system/later")]);
        let marked = fs::read_to_string(&whole).unwrap();
        assert_eq!(marked, format!("{WHOLE_VERSION}\n"));
    }
    fs::remove_dir_all(dir).unwrap();
}

/// A walk that fails names the inode and its errno and leaves the
/// filesystem unmarked, so the next mount walks again.
#[test]
fn a_repair_that_ends_early_is_walked_again() {
    let dir = crate::scratch_dir("fscrypt-repair-fails");
    let (runtime, data) = (dir.join("run"), dir.join("data"));
    let volume = data.join("data");
    fs::create_dir_all(&runtime).unwrap();
    fs::create_dir_all(volume.join("system/locked")).unwrap();
    Owner::prepare(&runtime, &data).unwrap();
    let owner = Owner::locate(&runtime).unwrap().unwrap();
    replace(&data.join("fscrypt").join(TABLE_NEXT), &owner.table, "").unwrap();
    let context = [&[2u8, 1, 4, 2, 0, 0, 0, 0][..], &[7; 16], &[0; NONCE]].concat();
    let locked = volume.join("system/locked");
    store(&volume.join("system"), &context).unwrap();
    store(&locked, &context).unwrap();
    fs::write(locked.join("file"), b"").unwrap();
    fs::set_permissions(&locked, fs::Permissions::from_mode(0)).unwrap();
    let error = owner.repair_once(&volume).unwrap_err();
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();
    let text = error.to_string();
    assert!(
        text.contains(&locked.display().to_string()) && text.contains("os error 13"),
        "{text}"
    );
    assert!(!data.join("fscrypt").join(WHOLE).exists());
    let repaired = owner.repair_once(&volume).unwrap().unwrap();
    assert_eq!(repaired, [locked.join("file")]);
    assert_eq!(owner.repair_once(&volume).unwrap(), None);
    fs::remove_dir_all(dir).unwrap();
}

/// Entries removed while a walk runs, as on a live /data, are gone,
/// not a failure: a writer churning files and directories never fails
/// the walk.
#[test]
fn a_walk_tolerates_entries_removed_under_it() {
    let dir = crate::scratch_dir("fscrypt-walk-race");
    let context = [&[2u8, 1, 4, 2, 0, 0, 0, 0][..], &[7; 16], &[0; NONCE]].concat();
    let system = dir.join("system");
    fs::create_dir(&system).unwrap();
    store(&system, &context).unwrap();
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let churn = {
        let (system, stop) = (system.clone(), stop.clone());
        std::thread::spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                for n in 0..32 {
                    let sub = system.join(format!("d{n}"));
                    fs::create_dir_all(sub.join("deeper")).unwrap();
                    fs::write(sub.join("deeper/file"), b"").unwrap();
                }
                for n in 0..32 {
                    fs::remove_dir_all(system.join(format!("d{n}"))).unwrap();
                }
            }
        })
    };
    for _ in 0..200 {
        policy_less(&system).unwrap();
        repair(&system).unwrap();
    }
    stop.store(true, Ordering::Relaxed);
    churn.join().unwrap();
    fs::remove_dir_all(dir).unwrap();
}

/// A filesystem this build encrypts is whole from the start.
#[test]
fn a_filesystem_encrypted_now_needs_no_repair() {
    let dir = crate::scratch_dir("fscrypt-whole");
    let (runtime, data) = (dir.join("run"), dir.join("data"));
    fs::create_dir_all(&runtime).unwrap();
    fs::create_dir_all(data.join("data")).unwrap();
    Owner::prepare(&runtime, &data).unwrap();
    let owner = Owner::locate(&runtime).unwrap().unwrap();
    owner.encrypt().unwrap();
    assert_eq!(owner.repair_once(&data.join("data")).unwrap(), None);
    fs::remove_dir_all(dir).unwrap();
}
