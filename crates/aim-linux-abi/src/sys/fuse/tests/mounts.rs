//! Mounts of a FUSE filesystem.

use super::*;

#[test]
fn fusectl_lists_only_mounted_connections_and_abort_unblocks_guest_request() {
    let (_view, _root) = crate::vfs::test_view();
    let connection = Connection::new();
    let root = "/sys/fs/fuse/connections";
    let before = match crate::sys::fuse_sysfs::node(root).unwrap().unwrap() {
        crate::sys::procfs::Node::Dir(entries) => entries.len(),
        _ => panic!("fusectl root must be directory"),
    };
    let number = u64::from_str_radix(
        connection
            .key
            .transport()
            .parent()
            .unwrap()
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .strip_prefix("af-")
            .unwrap(),
        16,
    )
    .unwrap();
    assert!(
        !crate::vfs::runtime_dir()
            .unwrap()
            .join("fuse-connections")
            .join(number.to_string())
            .exists()
    );
    initialize(&connection);
    assert_eq!(
        crate::sys::fuse_sysfs::mounted(&connection.key).unwrap(),
        number
    );
    let entries = match crate::sys::fuse_sysfs::node(root).unwrap().unwrap() {
        crate::sys::procfs::Node::Dir(entries) => entries,
        _ => panic!("fusectl root must be directory"),
    };
    assert_eq!(entries.len(), before + 1);
    assert!(
        entries
            .iter()
            .any(|entry| entry.name == number.to_string().as_bytes())
    );
    let client = Client::from_key(&connection.key).unwrap();
    let task = std::thread::spawn(move || client.request(1, 1, b"pending\0", 0, 0, 1));
    let packet = next(connection.fd);
    assert_eq!(u32::from_le_bytes(packet[4..8].try_into().unwrap()), 1);
    let path = format!("{root}/{number}/abort");
    let fd = crate::sys::shared_files::opened(crate::sys::fuse_sysfs::open(&path, 1).unwrap());
    assert!(fd >= 0);
    let byte = b"1";
    assert_eq!(
        crate::sys::fs::write([fd as u64, byte.as_ptr() as u64, 1, 0, 0, 0]),
        1
    );
    crate::sys::fs::close([fd as u64, 0, 0, 0, 0, 0]);
    assert_eq!(task.join().unwrap().err(), Some(107));
    fs::remove_file(
        crate::vfs::runtime_dir()
            .unwrap()
            .join("fuse-connections")
            .join(number.to_string()),
    )
    .unwrap();
}

#[test]
fn bind_mount_directory_checks_use_fuse_daemon_not_missing_anchor_children() {
    let (_view, root) = crate::vfs::test_view();
    let connection = Connection::new();
    initialize(&connection);
    let anchor = root.join("bind-fuse-anchor");
    fs::create_dir_all(&anchor).unwrap();
    let lower = root.join("bind-fuse-lower");
    fs::create_dir_all(&lower).unwrap();
    let options =
        crate::sys::fuse_mount::parse(b"fd=17,rootmode=40000,user_id=0,group_id=0,allow_other,")
            .unwrap();
    crate::vfs::add_fuse_mount(
        "/mnt/aim-bind-fuse",
        connection.key.transport().to_owned(),
        anchor.clone(),
        "fuse",
        &options,
        false,
    )
    .unwrap();
    crate::vfs::add_mount(
        "/mnt/aim-bind-lower",
        lower,
        crate::vfs::Area::Writable,
        "lower",
        "bind",
    )
    .unwrap();
    let source = std::ffi::CString::new("/mnt/aim-bind-lower").unwrap();
    let target = std::ffi::CString::new("/mnt/aim-bind-fuse/Android").unwrap();
    assert!(!anchor.join("Android").exists());
    let (done, completed) = mpsc::channel();
    let task = std::thread::spawn(move || {
        let result = crate::sys::mount::mount([
            source.as_ptr() as u64,
            target.as_ptr() as u64,
            0,
            4096,
            0,
            0,
        ]);
        done.send(result).unwrap();
    });
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        if let Ok(result) = completed.try_recv() {
            assert_eq!(result, 0);
            break;
        }
        assert!(std::time::Instant::now() < deadline);
        if poll_device(connection.fd).unwrap() & 1 == 0 {
            std::thread::sleep(Duration::from_millis(1));
            continue;
        }
        let packet = next(connection.fd);
        let opcode = u32::from_le_bytes(packet[4..8].try_into().unwrap());
        let node = u64::from_le_bytes(packet[16..24].try_into().unwrap());
        match opcode {
            1 => {
                assert_eq!(&packet[40..], b"Android\0");
                let mut entry = vec![0; 128];
                entry[..8].copy_from_slice(&2u64.to_le_bytes());
                entry[100..104].copy_from_slice(&0o040755u32.to_le_bytes());
                respond(connection.fd, &packet, 0, &entry);
            }
            3 => {
                assert!(node == 1 || node == 2);
                let mut attr = vec![0; 104];
                attr[76..80].copy_from_slice(&0o040755u32.to_le_bytes());
                respond(connection.fd, &packet, 0, &attr);
            }
            FORGET => {}
            _ => panic!("unexpected bind request {opcode}"),
        }
    }
    task.join().unwrap();
    assert!(!anchor.join("Android").exists());
    assert!(crate::vfs::remove_mount("/mnt/aim-bind-fuse/Android").unwrap());
    assert!(crate::vfs::remove_mount("/mnt/aim-bind-fuse").unwrap());
    assert!(crate::vfs::remove_mount("/mnt/aim-bind-lower").unwrap());
}

#[test]
fn fuse_transferred_mount_device_daemon_death_aborts_pending_lookup() {
    let mut connection = Connection::new();
    initialize(&connection);
    // Binder passes a duplicate of vold's device to the original daemon.
    let daemon = unsafe { libc::dup(connection.fd) };
    assert!(daemon >= 0);
    // Release the sender before the first bind lookup, as std::move(fd)
    // does in original EmulatedVolume::doMount.
    unsafe {
        libc::close(connection.fd);
    }
    connection.fd = -1;
    let client = Client::from_key(&connection.key).unwrap();
    let (sent, received) = mpsc::channel();
    let pending = std::thread::spawn(move || {
        sent.send(client.request(1, 1, b"Android\0", 0, 0, 1).err())
            .unwrap();
    });
    let packet = next(daemon);
    assert_eq!(u32::from_le_bytes(packet[4..8].try_into().unwrap()), 1);
    assert!(received.try_recv().is_err());
    // A killed original daemon closes its duplicate without replying.
    unsafe {
        libc::close(daemon);
    }
    assert_eq!(
        received.recv_timeout(Duration::from_secs(5)).unwrap(),
        Some(107)
    );
    pending.join().unwrap();
}

#[test]
fn detached_recursive_fuse_bind_leaves_no_cloned_descendant_mounts() {
    if crate::sys::fdtab::isolated_kernel_test(
        "sys::fuse::tests::mounts::detached_recursive_fuse_bind_leaves_no_cloned_descendant_mounts",
    ) {
        return;
    }
    let (_view, root) = crate::vfs::test_view();
    let mut connection = Connection::new();
    initialize(&connection);
    let parent = root.join("dead-fuse-parent");
    let anchor = root.join("dead-fuse-anchor");
    let data = root.join("dead-fuse-data");
    let obb = root.join("dead-fuse-obb");
    for path in [&parent, &anchor, &data, &obb] {
        fs::create_dir_all(path).unwrap();
    }
    let options =
        crate::sys::fuse_mount::parse(b"fd=17,rootmode=40000,user_id=0,group_id=0,allow_other,")
            .unwrap();
    let source = "/mnt/aim-dead-source";
    let fuse = "/mnt/aim-dead-source/emulated";
    let alias = "/mnt/aim-dead-installer";
    crate::vfs::add_mount(
        source,
        parent.clone(),
        crate::vfs::Area::Writable,
        "source",
        "bind",
    )
    .unwrap();
    crate::vfs::add_fuse_mount(
        fuse,
        connection.key.transport().to_owned(),
        anchor,
        "fuse",
        &options,
        false,
    )
    .unwrap();
    for (name, lower) in [("data", data), ("obb", obb)] {
        crate::vfs::add_mount(
            &format!("{fuse}/0/Android/{name}"),
            lower,
            crate::vfs::Area::Writable,
            name,
            "bind",
        )
        .unwrap();
    }
    crate::vfs::bind_mount_recursive(source, alias, parent, crate::vfs::Area::Writable, true)
        .unwrap();
    for name in ["data", "obb"] {
        assert!(crate::vfs::is_mountpoint(&format!(
            "{alias}/emulated/0/Android/{name}"
        )));
    }

    // MediaProvider death closes the daemon device. Resolving through the
    // disconnected parent no longer works. MNT_DETACH on the recursive bind
    // root removes the cloned FUSE and Android/data + obb submounts without a
    // daemon-served child lookup.
    unsafe {
        libc::close(connection.fd);
    }
    connection.fd = -1;
    connection.worker.take().unwrap().join().unwrap().unwrap();
    assert!(
        crate::vfs::resolve(
            crate::vfs::LINUX_AT_FDCWD,
            format!("{alias}/emulated/0/Android/obb").as_bytes(),
            false
        )
        .is_err()
    );
    let target = std::ffi::CString::new(alias).unwrap();
    assert_eq!(
        crate::sys::mount::umount2([target.as_ptr() as u64, 8, 0, 0, 0, 0]),
        -(crate::errno::EBUSY as i64)
    );
    assert!(crate::vfs::is_mountpoint(&format!(
        "{alias}/emulated/0/Android/obb"
    )));
    for mountpoint in [alias, source] {
        let target = std::ffi::CString::new(mountpoint).unwrap();
        assert_eq!(
            crate::sys::mount::umount2([target.as_ptr() as u64, 8 | 2, 0, 0, 0, 0]),
            0,
            "umount {mountpoint}"
        );
        assert_eq!(crate::vfs::own_mounts_text().lines().filter_map(|line| line.split('\t').nth(1)).filter(|guest| *guest == mountpoint || guest.starts_with(&format!("{mountpoint}/"))).count(), 0, "detached descendants below {mountpoint}");
    }
}

#[test]
fn vfs_path_walk_releases_lookup_references_on_success_and_errors() {
    let (_guard, root) = crate::vfs::test_view();
    let connection = Connection::new();
    initialize(&connection);
    let mount = "/mnt/aim-lookup-reference";
    let anchor = root.join("lookup-reference-anchor");
    fs::create_dir_all(&anchor).unwrap();
    let options =
        crate::sys::fuse_mount::parse(b"fd=17,rootmode=40000,user_id=0,group_id=0,allow_other,")
            .unwrap();
    crate::vfs::add_fuse_mount(
        mount,
        connection.key.transport().to_owned(),
        anchor,
        "fuse",
        &options,
        false,
    )
    .unwrap();
    let device = connection.fd;
    let daemon = std::thread::spawn(move || {
        let mut refs = std::collections::BTreeMap::<u64, i64>::new();
        let mut lookups = 0;
        let mut forgets = 0;
        loop {
            let packet = next(device);
            let opcode = u32::from_le_bytes(packet[4..8].try_into().unwrap());
            let node = u64::from_le_bytes(packet[16..24].try_into().unwrap());
            match opcode {
                1 => {
                    let name = &packet[40..];
                    let inode = match name {
                        b"file\0" => 10,
                        b"denied\0" => {
                            respond(device, &packet, -crate::errno::EACCES, &[]);
                            continue;
                        }
                        b"link\0" => 12,
                        _ => panic!("unexpected lookup {name:?}"),
                    };
                    *refs.entry(inode).or_default() += 1;
                    lookups += 1;
                    let mut entry = vec![0; 128];
                    entry[..8].copy_from_slice(&inode.to_le_bytes());
                    let mode: u32 = if inode == 12 { 0o120777 } else { 0o100644 };
                    entry[100..104].copy_from_slice(&mode.to_le_bytes());
                    respond(device, &packet, 0, &entry);
                }
                3 => {
                    let mut attr = vec![0; 104];
                    attr[16..24].copy_from_slice(&node.to_le_bytes());
                    let mode: u32 = if node == 1 {
                        0o040755
                    } else if node == 12 {
                        0o120777
                    } else {
                        0o100644
                    };
                    attr[76..80].copy_from_slice(&mode.to_le_bytes());
                    respond(device, &packet, 0, &attr);
                }
                5 => {
                    assert_eq!(node, 12);
                    assert_eq!(refs.get(&node), Some(&1));
                    respond(device, &packet, -crate::errno::EINVAL, &[]);
                }
                FORGET => {
                    let count = u64::from_le_bytes(packet[40..48].try_into().unwrap());
                    *refs.entry(node).or_default() -= count as i64;
                    forgets += count;
                    assert!(refs[&node] >= 0, "duplicate FORGET for {node}");
                }
                17 => {
                    respond(device, &packet, 0, &[0; 80]);
                    break;
                }
                _ => panic!("unexpected FUSE opcode {opcode}"),
            }
        }
        assert_eq!(lookups, 2);
        assert_eq!(forgets, 2);
        assert!(refs.values().all(|count| *count == 0));
    });
    assert!(
        crate::vfs::resolve(
            crate::vfs::LINUX_AT_FDCWD,
            format!("{mount}/file").as_bytes(),
            true
        )
        .is_ok()
    );
    assert_eq!(
        crate::vfs::resolve(
            crate::vfs::LINUX_AT_FDCWD,
            format!("{mount}/denied").as_bytes(),
            true
        )
        .err(),
        Some(crate::errno::EACCES)
    );
    assert_eq!(
        crate::vfs::resolve(
            crate::vfs::LINUX_AT_FDCWD,
            format!("{mount}/link").as_bytes(),
            true
        )
        .err(),
        Some(crate::errno::EINVAL)
    );
    // A following real request makes the daemon drain all preceding no-reply FORGETs.
    Client::from_key(&connection.key)
        .unwrap()
        .request(17, 1, &[], 0, 0, 1)
        .unwrap();
    daemon.join().unwrap();
    assert!(crate::vfs::remove_mount(mount).unwrap());
}
