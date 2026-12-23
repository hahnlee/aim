use super::*;

#[test]
fn journal_keys_borrow_the_first_record_and_ignore_bad_field_counts() {
    let text = String::from("/dir/\t1\t2\t755\n/dir\t9\t-\t-\textra\n/dir\t8\t-\n");
    let map = parse(&text);
    let (key, value) = map.get_key_value("/dir").unwrap();
    assert_eq!(key.as_ptr(), text.as_ptr());
    assert_eq!(value.uid, Some(1));
}

#[test]
fn device_key_preserves_full_width_generation_identity() {
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    st.st_dev = i32::MIN;
    st.st_ino = u64::MAX;
    st.st_gen = u32::MAX;
    st.st_birthtime = i64::MIN;
    st.st_birthtime_nsec = i64::MIN;
    assert_eq!(
        device_key(&st, &mut [0; 96]),
        "/@devfs/-2147483648/18446744073709551615/4294967295/-9223372036854775808/-9223372036854775808"
    );
}

#[test]
fn latest_line_wins_field_by_field() {
    let m = parse("/dev/socket/logd\t1036\t1036\t666\n/dev/socket/logd\t-\t1000\t-\nbad line\n");
    assert_eq!(
        m["/dev/socket/logd"],
        Attr {
            uid: Some(1036),
            gid: Some(1000),
            mode: Some(0o666)
        }
    );
}

#[test]
fn guest_attribute_round_trips_with_absent_fields() {
    for a in [
        Attr::default(),
        Attr {
            uid: Some(10123),
            gid: None,
            mode: Some(0o4750),
        },
        Attr {
            uid: Some(0),
            gid: Some(u32::MAX - 1),
            mode: None,
        },
    ] {
        assert_eq!(decode(&encode(a)), Some(a));
    }
    let b = encode(Attr {
        uid: Some(1000),
        gid: Some(1001),
        mode: Some(0o771),
    });
    // guest-init's encoding (guest_inode.rs) of the same record.
    assert_eq!(b, *b"DAGI\x01\x07\0\0\xe8\x03\0\0\xe9\x03\0\0\xf9\x01\0\0");
    assert_eq!(decode(&b[..19]), None);
    let mut bad = b;
    bad[5] = 8;
    assert_eq!(decode(&bad), None);
}

#[test]
fn permission_bits() {
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    st.st_mode = libc::S_IFREG | 0o640;
    st.st_uid = 1000;
    st.st_gid = 1001;
    let permits = |stat: &libc::stat, mask, uid, gid| {
        let mut id = super::super::cred::Identity::default();
        id.uid = [uid; 4];
        id.gid = [gid; 4];
        if uid != 0 {
            id.cap_eff = 0;
            id.cap_perm = 0;
        }
        super::permits(stat, mask, &id, FS)
    };
    assert!(permits(&st, 6, 1000, 5));
    assert!(permits(&st, 4, 7, 1001));
    assert!(!permits(&st, 2, 7, 1001));
    assert!(!permits(&st, 4, 7, 7));
    assert!(permits(&st, 6, 0, 0));
    assert!(!permits(&st, 1, 0, 0));
}

#[test]
fn dac_identity_groups_and_capability_execute_rules() {
    let mut stat: libc::stat = unsafe { std::mem::zeroed() };
    stat.st_mode = libc::S_IFREG | 0o040;
    stat.st_uid = 10100;
    stat.st_gid = 10200;
    let mut id = super::super::cred::Identity {
        uid: [10300; 4],
        gid: [10300; 4],
        cap_eff: 0,
        cap_perm: 0,
        ..Default::default()
    };
    assert!(!permits(&stat, 4, &id, FS));
    id.groups.push(10200);
    assert!(permits(&stat, 4, &id, FS));
    id.uid[FS] = 10100;
    assert!(!permits(&stat, 4, &id, FS));
    id.cap_eff = 1 << 1;
    assert!(permits(&stat, 6, &id, FS));
    assert!(!permits(&stat, 1, &id, FS));
    stat.st_mode |= 1;
    assert!(permits(&stat, 1, &id, FS));
    id.cap_eff = 1 << 2;
    stat.st_mode = libc::S_IFREG;
    assert!(permits(&stat, 4, &id, FS));
    assert!(!permits(&stat, 2, &id, FS));
    assert!(!permits(&stat, 1, &id, FS));
    stat.st_mode = libc::S_IFDIR;
    assert!(permits(&stat, 1, &id, FS));
    id.cap_perm = 1 << 1;
    id.uid[REAL] = 10300;
    assert!(!permits(&stat, 2, &id, REAL));
    id.uid[REAL] = 0;
    assert!(permits(&stat, 2, &id, REAL));
}

#[test]
#[ignore = "subprocess helper exercised by inode_lock_serializes_aliases_across_processes"]
fn inode_lock_child_probe() {
    use std::io::BufRead;
    let mut input = std::io::BufReader::new(std::io::stdin());
    let mut root = String::new();
    let mut map = String::new();
    let mut path = String::new();
    input.read_line(&mut root).unwrap();
    input.read_line(&mut map).unwrap();
    input.read_line(&mut path).unwrap();
    crate::vfs::init(
        std::path::Path::new(root.trim()),
        Some(std::path::Path::new(map.trim())),
    )
    .unwrap();
    let file = std::fs::File::open(path.trim()).unwrap();
    use std::os::fd::AsRawFd;
    let host = Host::Fd(file.as_raw_fd());
    let stat = host_stat(host).unwrap();
    println!("inode-child-ready");
    use std::io::Write as _;
    std::io::stdout().flush().unwrap();
    with_inode_lock(host, &stat, || {
        record_checked(
            host,
            || "/data/inode-child-alias".into(),
            Attr {
                gid: Some(10777),
                mode: Some(0o6777),
                ..Default::default()
            },
        )
    })
    .unwrap();
    println!("inode-child-acquired");
}

#[test]
fn inode_lock_serializes_aliases_across_processes() {
    use std::io::{BufRead, Write};
    use std::os::fd::AsRawFd;
    let (_guard, root) = crate::vfs::test_view();
    let first = root.join("inode-parent-anchor");
    let alias = root.join("inode-child-alias");
    std::fs::write(&first, b"owned").unwrap();
    std::fs::hard_link(&first, &alias).unwrap();
    let file = std::fs::File::open(&first).unwrap();
    let host = Host::Fd(file.as_raw_fd());
    let stat = host_stat(host).unwrap();
    let mut child = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "sys::attrs::tests::inode_lock_child_probe",
            "--ignored",
            "--nocapture",
        ])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    with_inode_lock(host, &stat, || {
        let mut input = child.stdin.take().unwrap();
        writeln!(input, "{}", crate::vfs::root().display()).unwrap();
        writeln!(
            input,
            "{}",
            crate::vfs::runtime_dir()
                .unwrap()
                .join("path-map")
                .display()
        )
        .unwrap();
        writeln!(input, "{}", alias.display()).unwrap();
        drop(input);
        let mut output = std::io::BufReader::new(child.stdout.take().unwrap());
        let mut line = String::new();
        loop {
            line.clear();
            assert!(output.read_line(&mut line).unwrap() > 0);
            if line.contains("inode-child-ready") {
                break;
            }
        }
        child.stdout = Some(output.into_inner());
        std::thread::sleep(std::time::Duration::from_millis(40));
        assert!(
            child.try_wait().unwrap().is_none(),
            "child bypassed inode lock"
        );
        record_checked(
            host,
            || "/data/inode-parent-anchor".into(),
            Attr {
                uid: Some(10666),
                ..Default::default()
            },
        )
        .map(|()| assert_eq!(written(file.as_raw_fd(), 1), 1))
    })
    .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
    let recorded = guest_attr(host).unwrap();
    assert_eq!(recorded.uid, Some(10666));
    assert_eq!(recorded.gid, Some(10777));
    assert_eq!(written(file.as_raw_fd(), 1), 1);
    let cached = WRITE_MODES[file.as_raw_fd() as usize].load(Ordering::Acquire);
    assert_eq!(cached & 0o7777, 0o6777);
    std::fs::remove_file(alias).unwrap();
    std::fs::remove_file(first).unwrap();
}

#[test]
fn directory_search_uses_the_selected_credentials_and_still_checks_type() {
    let (_guard, root) = vfs::test_view();
    let guest = "/data/privileged-search";
    std::fs::create_dir(root.join("data/privileged-search")).unwrap();
    table_record_key(
        guest,
        Attr {
            mode: Some(0),
            ..Default::default()
        },
    )
    .unwrap();
    let host = std::ffi::CString::new(vfs::lookup(guest).0.as_os_str().as_encoded_bytes()).unwrap();
    let mut stat = host_stat(Host::Path(&host)).unwrap();
    let mut id = super::super::cred::Identity {
        uid: [10101; 4],
        gid: [10101; 4],
        ..Default::default()
    };
    for cap in [1 << CAP_DAC_OVERRIDE, 1 << CAP_DAC_READ_SEARCH] {
        id.cap_eff = cap;
        assert_eq!(search(guest, &id, FS, Some(&stat)), Ok(()));
    }
    assert_eq!(
        search(guest, &id, REAL, Some(&stat)),
        Err(crate::errno::EACCES)
    );
    id.cap_eff = 0;
    assert_eq!(
        search(guest, &id, FS, Some(&stat)),
        Err(crate::errno::EACCES)
    );
    id.uid[REAL] = 0;
    assert_eq!(search(guest, &id, REAL, Some(&stat)), Ok(()));
    stat.st_mode = libc::S_IFREG;
    assert_eq!(
        search(guest, &id, REAL, Some(&stat)),
        Err(crate::errno::ENOTDIR)
    );
}

#[test]
fn cached_directory_search_observes_mode_table_changes() {
    let (_guard, root) = vfs::test_view();
    let guest = "/data/search-mode";
    std::fs::create_dir(root.join("data/search-mode")).unwrap();
    let id = super::super::cred::Identity {
        uid: [10101; 4],
        gid: [10101; 4],
        cap_eff: 0,
        cap_perm: 0,
        ..Default::default()
    };
    let set_mode = |mode| {
        table_record_key(
            guest,
            Attr {
                mode: Some(mode),
                ..Default::default()
            },
        )
        .unwrap();
    };
    set_mode(0o711);
    let host = std::ffi::CString::new(vfs::lookup(guest).0.as_os_str().as_encoded_bytes()).unwrap();
    let stat = host_stat(Host::Path(&host)).unwrap();
    let check = || search(guest, &id, FS, Some(&stat));
    assert_eq!(check(), Ok(()));
    assert!(cached_inode(&stat).is_some());
    set_mode(0o700);
    assert_eq!(check(), Err(crate::errno::EACCES));
    set_mode(0o711);
    assert_eq!(check(), Ok(()));
}

#[test]
fn readers_merge_new_records_from_another_handle() {
    let (_guard, _root) = crate::vfs::test_view();
    let writer = InodeState::open(vfs::runtime_dir().unwrap()).unwrap();
    writer
        .append_attrs(
            "/table-generation",
            aim_storage::guest_inode::GuestInode {
                uid: Some(1234),
                gid: Some(42),
                mode: None,
            },
        )
        .unwrap();
    assert_eq!(table_lookup_key("/table-generation").uid, Some(1234));
    writer
        .append_attrs(
            "/table-generation",
            aim_storage::guest_inode::GuestInode {
                uid: Some(4321),
                gid: None,
                mode: None,
            },
        )
        .unwrap();
    let a = table_lookup_key("/table-generation");
    assert_eq!((a.uid, a.gid), (Some(4321), Some(42)));
}

/// A creation records its owner and its mode in one attribute write,
/// with an inherited S_ISGID on a directory.
#[test]
fn a_creation_records_owner_and_mode_at_once() {
    let (_guard, root) = crate::vfs::test_view();
    let at = crate::vfs::LINUX_AT_FDCWD as u64;
    let guest = |name: &str| std::ffi::CString::new(format!("/data/{name}")).unwrap();
    let host = |name: &str| {
        std::ffi::CString::new(root.join("data").join(name).as_os_str().as_encoded_bytes()).unwrap()
    };
    let _ = std::fs::remove_dir_all(root.join("data/created-once"));
    let parent = guest("created-once");
    assert_eq!(
        super::super::fsops::mkdirat([at, parent.as_ptr() as u64, 0o2770, 0, 0, 0]),
        0
    );
    record_checked(
        Host::Path(&host("created-once")),
        || "/data/created-once".into(),
        Attr {
            gid: Some(1077),
            mode: Some(0o2770),
            ..Default::default()
        },
    )
    .unwrap();
    let (uid, _) = ids(FS);
    let dir = guest("created-once/dir");
    assert_eq!(
        super::super::fsops::mkdirat([at, dir.as_ptr() as u64, 0o751, 0, 0, 0]),
        0
    );
    let umask = super::super::pstate::current_umask();
    assert_eq!(
        guest_attr(Host::Path(&host("created-once/dir"))),
        Some(Attr {
            uid: Some(uid),
            gid: Some(1077),
            mode: Some(0o2000 | (0o751 & !umask)),
        })
    );
    let sticky = guest("created-once/sticky");
    assert_eq!(
        super::super::fsops::mkdirat([at, sticky.as_ptr() as u64, 0o1751, 0, 0, 0]),
        0
    );
    assert_eq!(
        guest_attr(Host::Path(&host("created-once/sticky")))
            .unwrap()
            .mode,
        Some(0o3000 | (0o751 & !umask))
    );
    let file = guest("created-once/file");
    let fd = super::super::fs::openat([at, file.as_ptr() as u64, 0o101, 0o640, 0, 0]);
    assert!(fd >= 0, "{fd}");
    assert_eq!(super::super::fs::close([fd as u64, 0, 0, 0, 0, 0]), 0);
    assert_eq!(
        guest_attr(Host::Path(&host("created-once/file"))),
        Some(Attr {
            uid: Some(uid),
            gid: Some(1077),
            mode: Some(0o640 & !umask),
        })
    );
    std::fs::remove_dir_all(root.join("data/created-once")).unwrap();
}

#[test]
fn processes_share_what_they_read() {
    use std::os::fd::AsRawFd;
    let (_guard, root) = crate::vfs::test_view();
    let path = root.join(format!("data/shared-attrs-{}", std::process::id()));
    let file = std::fs::File::create(&path).unwrap();
    let host = Host::Fd(file.as_raw_fd());
    // An exec'd process has read nothing itself.
    let known = || {
        *INODES.lock().unwrap() = None;
        cached_inode(&host_stat(host).unwrap())
    };
    assert_eq!(known(), None);
    lookup(host, String::new);
    assert_eq!(known(), Some((None, None)));
    let stored = Attr {
        uid: Some(u32::MAX - 1),
        gid: None,
        mode: Some(0o7777),
    };
    record_checked(host, String::new, stored).unwrap();
    assert_eq!(known(), Some((Some(stored), None)));
    aim_storage::guest_inode::change(
        &path,
        aim_storage::guest_inode::GuestInode {
            gid: Some(9),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(known(), None);
    std::fs::remove_file(path).unwrap();
}

#[test]
fn a_reading_survives_its_shared_form() {
    let attrs = [
        None,
        Some(Attr::default()),
        Some(Attr {
            uid: Some(0),
            gid: Some(u32::MAX),
            mode: Some(0),
        }),
    ];
    for guest in attrs {
        for original in attrs {
            for generation in [None, Some(0), Some(u32::MAX)] {
                let k = Known::unpack(
                    Known {
                        ctime: (-1, 999_999_999),
                        generation,
                        guest,
                        original,
                    }
                    .pack(),
                );
                assert_eq!(k.ctime, (-1, 999_999_999));
                assert_eq!(
                    (k.generation, k.guest, k.original),
                    (generation, guest, original)
                );
            }
        }
    }
}

#[test]
fn a_store_is_remembered_until_the_inode_changes() {
    use std::os::fd::AsRawFd;
    let (_guard, root) = crate::vfs::test_view();
    let path = root.join(format!("data/stored-attrs-{}", std::process::id()));
    let file = std::fs::File::create(&path).unwrap();
    let name = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).unwrap();
    let change = |uid, mode| Attr {
        uid,
        mode,
        ..Default::default()
    };
    let known = || cached_inode(&host_stat(Host::Fd(file.as_raw_fd())).unwrap());
    for host in [Host::Fd(file.as_raw_fd()), Host::Path(&name)] {
        record_checked(host, String::new, change(Some(7), None)).unwrap();
        record_checked(host, String::new, change(None, Some(0o640))).unwrap();
        let stored = change(Some(7), Some(0o640));
        assert_eq!(known(), Some((Some(stored), None)));
        assert_eq!(guest_attr(host), Some(stored));
        // A write moves the ctime, but not the attributes.
        std::os::unix::fs::FileExt::write_at(&file, b"x", 0).unwrap();
        assert_eq!(known(), Some((Some(stored), None)));
        // Another process's store changes the generation.
        aim_storage::guest_inode::change(
            &path,
            aim_storage::guest_inode::GuestInode {
                uid: Some(8),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(known(), None);
        assert_eq!(lookup(host, String::new).uid, Some(8));
    }
    std::fs::remove_file(path).unwrap();
}

#[test]
fn recording_rechecks_the_inode_after_locking() {
    let (_guard, root) = crate::vfs::test_view();
    let path = root.join("inode-lock-replaced");
    let replacement = root.join("inode-lock-new");
    std::fs::write(&path, b"").unwrap();
    std::fs::write(&replacement, b"").unwrap();
    let name = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).unwrap();
    let host = Host::Path(&name);
    let stat = host_stat(host).unwrap();
    std::fs::rename(replacement, &path).unwrap();
    let result = lock_current_inode(host, stat, |_| Ok(()));
    assert_eq!(result, Err(crate::errno::from_darwin(libc::ESTALE)));
    std::fs::remove_file(path).unwrap();
}

#[test]
fn locked_fd_stat_reflects_changes_after_identity_lookup() {
    use std::os::fd::AsRawFd;
    let (_guard, root) = crate::vfs::test_view();
    let path = root.join("inode-stat-refresh");
    let file = std::fs::File::create(&path).unwrap();
    let host = Host::Fd(file.as_raw_fd());
    let initial = host_stat(host).unwrap();
    file.set_len(37).unwrap();
    let size = lock_current_inode(host, initial, |stat| Ok(stat.st_size)).unwrap();
    assert_eq!(size, 37);
    std::fs::remove_file(path).unwrap();
}

#[test]
fn inode_locks_exclude_this_process_s_threads_by_inode() {
    use std::sync::mpsc;
    use std::time::Duration;
    let (_guard, root) = crate::vfs::test_view();
    let paths = ["inode-lock-thread-a", "inode-lock-thread-b"].map(|name| {
        let path = root.join(name);
        std::fs::write(&path, b"").unwrap();
        std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).unwrap()
    });
    let lock = |path: std::ffi::CString, done: mpsc::Sender<()>| {
        std::thread::spawn(move || {
            let stat = host_stat(Host::Path(&path)).unwrap();
            with_inode_lock(Host::Path(&path), &stat, || Ok(done.send(()).unwrap())).unwrap();
        })
    };
    let first = host_stat(Host::Path(&paths[0])).unwrap();
    let (done, finished) = mpsc::channel();
    let (same, other) = with_inode_lock(Host::Path(&paths[0]), &first, || {
        let same = lock(paths[0].clone(), done.clone());
        let other = lock(paths[1].clone(), done.clone());
        finished.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(finished.recv_timeout(Duration::from_millis(50)).is_err());
        Ok((same, other))
    })
    .unwrap();
    finished.recv_timeout(Duration::from_secs(5)).unwrap();
    same.join().unwrap();
    other.join().unwrap();
    for path in paths {
        std::fs::remove_file(path.to_str().unwrap()).unwrap();
    }
}

#[test]
fn checked_record_rejects_invalid_fd_and_table_write_failure() {
    let (_guard, _root) = crate::vfs::test_view();
    assert_eq!(
        record_checked(
            Host::Fd(-1),
            || "/data/invalid-descriptor".into(),
            Attr {
                mode: Some(0o600),
                ..Default::default()
            }
        ),
        Err(crate::errno::EBADF)
    );
    let fixture = vfs::runtime_dir().unwrap().join("readonly-fixture");
    FAIL_ATTRS.with(|fail| fail.set(true));
    std::fs::write(&fixture, b"readonly").unwrap();
    use std::os::unix::ffi::OsStrExt;
    let image = std::ffi::CString::new(fixture.as_os_str().as_bytes()).unwrap();
    let result = record_checked(
        Host::Image(&image),
        || "/readonly-fixture".into(),
        Attr {
            mode: Some(0o600),
            ..Default::default()
        },
    );
    std::fs::remove_file(fixture).unwrap();
    assert_eq!(result, Err(crate::errno::ENOSPC));
}

#[test]
fn a_fork_child_keeps_what_was_read_and_sees_later_changes() {
    use crate::sys::fork_state::{Reader, Writer};
    use std::os::unix::ffi::OsStrExt;
    let (_view, dir) = vfs::test_view();
    let f = dir.join(format!("data/fork-attrs-{}", std::process::id()));
    std::fs::write(&f, b"x").unwrap();
    let h = std::ffi::CString::new(f.as_os_str().as_bytes()).unwrap();
    let a = Attr {
        uid: Some(10123),
        gid: Some(10123),
        mode: Some(0o640),
    };
    record(Host::Path(&h), String::new, a);
    assert_eq!(lookup(Host::Path(&h), String::new), a);
    let mut w = Writer::default();
    fork_save(&mut w);
    let blob = w.into_bytes();
    *INODES.lock().unwrap() = None;
    let mut r = Reader::new(&blob);
    fork_restore(&mut r);
    assert!(r.ok());
    // The child has the parent's reading of the inode...
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: host path, local buffer.
    assert_eq!(unsafe { libc::lstat(h.as_ptr(), &mut st) }, 0);
    assert_eq!(cached_inode(&st), Some((Some(a), None)));
    // ...until the inode changes, from any process: a chmod updates
    // the attribute, the ctime and the generation.
    record(
        Host::Path(&h),
        String::new,
        Attr {
            mode: Some(0o600),
            ..Attr::default()
        },
    );
    fork_restore(&mut Reader::new(&blob));
    assert_eq!(
        lookup(Host::Path(&h), String::new),
        Attr {
            mode: Some(0o600),
            ..a
        }
    );
    std::fs::remove_file(&f).unwrap();
}

/// What carrying the attributes costs a fork (#478): `cargo test -p
/// aim-linux-abi --lib --release fork_carry_cost -- --ignored
/// --nocapture`.
#[test]
#[ignore]
fn fork_carry_cost() {
    use crate::sys::fork_state::{Reader, Writer};
    let _view = vfs::test_view();
    let a = Attr {
        uid: Some(1000),
        gid: Some(1000),
        mode: Some(0o644),
    };
    for n in [1_000u64, 10_000] {
        *INODES.lock().unwrap() = Some(
            (0..n)
                .map(|i| {
                    let original = Some(a);
                    let k = Known {
                        ctime: (i as i64, 0),
                        generation: None,
                        guest: None,
                        original,
                    };
                    ((1, i), k)
                })
                .collect(),
        );
        let start = std::time::Instant::now();
        let mut w = Writer::default();
        fork_save(&mut w);
        let blob = w.into_bytes();
        let saved = start.elapsed();
        fork_restore(&mut Reader::new(&blob));
        eprintln!(
            "{n} inodes: {} bytes, save {} us, restore {} us",
            blob.len(),
            saved.as_micros(),
            (start.elapsed() - saved).as_micros()
        );
    }
    *INODES.lock().unwrap() = None;
}

#[test]
fn read_only_files_keep_inode_owners_and_table_fallback() {
    use std::os::unix::fs::PermissionsExt;

    let (_guard, root) = vfs::test_view();
    let guest = "/data/owner-list";
    let path = root.join("data/owner-list");
    let name = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).unwrap();
    let host = Host::Path(&name);
    assert!(!lacks_owner_attrs(&name));
    std::fs::write(&path, b"data").unwrap();
    // Written below without the writers' announcement.
    let set = |host, name: &CStr, value: &[u8]| {
        let set = super::set(host, name, value);
        attributes_changed(&host_stat(host).unwrap());
        set
    };
    assert!(set(host, c"dev.aim.unrelated", b"x").unwrap());
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o444)).unwrap();
    let owner = |uid| Attr {
        uid: Some(uid),
        ..Default::default()
    };
    table_record_key(guest, owner(1234)).unwrap();
    assert_eq!(lookup(host, || guest.into()).uid, Some(1234));

    let original = b"DARI\x01\0\0\0\x05\x04\0\0\xe8\x03\0\0\xe8\x41\0\0";
    assert!(set(host, INODE, original).unwrap());
    assert!(!lacks_owner_attrs(&name));
    assert_eq!(lookup(host, || guest.into()).gid, Some(1000));
    assert!(set(host, GUEST, &encode(owner(4321))).unwrap());
    assert_eq!(lookup(host, || guest.into()), owner(4321));

    for i in 0..8 {
        let key = std::ffi::CString::new(format!("dev.aim.unrelated.{i}")).unwrap();
        assert!(set(host, &key, b"x").unwrap());
    }
    assert!(!lacks_owner_attrs(&name));
    assert_eq!(lookup(host, || guest.into()), owner(4321));
}

#[test]
fn original_inodes_decode() {
    // clatd's directory in the tethering APEX: clat:system 040750.
    let b = b"DARI\x01\0\0\0\x05\x04\0\0\xe8\x03\0\0\xe8\x41\0\0";
    assert_eq!(
        decode_original(b),
        Some(Attr {
            uid: Some(1029),
            gid: Some(1000),
            mode: Some(0o750),
        })
    );
    assert_eq!(decode_original(&b[..19]), None);
    assert_eq!(
        decode_original(b"DARI\x02\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0"),
        None
    );
}
