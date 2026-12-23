use super::*;
use std::os::unix::net::UnixListener;
use std::process::{Command, Stdio};
#[test]
fn identity_stream_preserves_the_handoff_and_rejects_descriptors() {
    use std::os::fd::AsFd;
    let path = std::env::temp_dir().join(format!("aim-id-stream-{}", std::process::id()));
    let listener = UnixListener::bind(&path).unwrap();
    let client = UnixStream::connect(&path).unwrap();
    let (server, _) = listener.accept().unwrap();
    std::fs::remove_file(path).unwrap();
    let timeout = Duration::from_secs(2);
    let mut sender = Channel::new(client, None, timeout).unwrap();
    let mut receiver = Channel::new(server, None, timeout).unwrap();
    let file = std::fs::File::open(std::env::current_exe().unwrap()).unwrap();
    let identity = crate::fsverity::Identity::from_fd(file.as_fd())
        .unwrap()
        .to_bytes();
    let begin = Frame {
        operation: Operation::ForkBegin,
        transaction: 7,
        identity: [0; 36],
        generation: 1,
        error: 0,
    };
    let item = Frame {
        operation: Operation::ForkIdentity,
        identity,
        ..begin.clone()
    };
    let done = Frame {
        operation: Operation::ForkHandoff,
        ..begin.clone()
    };
    let bytes = item.encode();
    sender.borrowed().write_all(&bytes[..13]).unwrap();
    let writer = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(10));
        sender.borrowed().write_all(&bytes[13..]).unwrap();
        sender.send(&done, None).unwrap();
        sender
    });
    let ids = receiver
        .receive_identities(&begin, Operation::ForkIdentity, timeout)
        .unwrap();
    assert_eq!(ids, BTreeSet::from([identity]));
    let mut sender = writer.join().unwrap();
    assert_eq!(
        receiver.receive().unwrap().0.operation,
        Operation::ForkHandoff
    );
    let proof = PrivateFd::adopt(file.into()).unwrap();
    sender.send(&item, Some(&proof)).unwrap();
    assert_eq!(
        receiver
            .receive_identities(&begin, Operation::ForkIdentity, timeout)
            .unwrap_err()
            .raw_os_error(),
        Some(libc::EPROTO)
    );
}
#[test]
fn disconnected_accepted_peer_is_rejected_before_socket_configuration() {
    // The peer's close disconnects only once no concurrent spawn's child still
    // holds a copy of its descriptor; the fixture runs alone.
    const MARKER: &str = "VERITY_DISCONNECTED_PEER_EXECUTED";
    if crate::inode_lease::tests::isolated_fork_fixture(
        "verity_control::tests::disconnected_accepted_peer_is_rejected_before_socket_configuration",
        MARKER,
    ) {
        return;
    }
    let root =
        std::env::temp_dir().join(format!("aim-control-disconnected-{}", std::process::id()));
    std::fs::create_dir(&root).unwrap();
    let listener = UnixListener::bind(root.join("ctl")).unwrap();
    let client = UnixStream::connect(root.join("ctl")).unwrap();
    let (stream, _) = listener.accept().unwrap();
    drop(client);
    assert_eq!(
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap_err()
            .raw_os_error(),
        Some(libc::EINVAL)
    );
    let failure = match Channel::new(stream, None, Duration::from_secs(2)) {
        Err(failure) => failure,
        Ok(_) => panic!("disconnected peer authenticated"),
    };
    assert_eq!(failure.raw_os_error(), Some(libc::ENOTCONN));
    drop(listener);
    std::fs::remove_dir_all(root).unwrap();
    println!("{MARKER}");
}
#[test]
fn bound_owner_without_listener_threads_still_retires_owned_sockets() {
    use std::os::unix::fs::MetadataExt;
    let directory = EndpointDirectory::new().unwrap();
    let path = directory.path.join("ctl");
    let server = Arc::new(Server::bind(&path, Duration::from_secs(1)).unwrap());
    let paths = [path.clone(), path.with_extension("admission")];
    let mut inodes = [(0, 0); 2];
    for (index, path) in paths.iter().enumerate() {
        let stat = std::fs::symlink_metadata(path).unwrap();
        inodes[index] = (stat.dev(), stat.ino());
    }
    let root = directory.path.clone();
    let (shutdown, wake) = UnixStream::pair().unwrap();
    let owner = RunningServer {
        shutdown: Some(shutdown),
        wake: Arc::new(wake),
        server,
        process: ProcessIdentity::running(std::process::id() as i32).unwrap(),
        path,
        inodes,
        enable_inode: None,
        owned_directory: Some(directory),
        cleaned: false,
        stop: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        threads: vec![],
    };
    owner.shutdown().unwrap();
    assert!(!root.exists());
}
#[test]
fn owned_short_endpoints_support_long_runtime_and_cleanup_all_three_sockets() {
    use std::os::unix::{ffi::OsStrExt, fs::PermissionsExt};
    let root = std::env::temp_dir()
        .join(format!(
            "aim-verity-long-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ))
        .join("long-native-runtime-component".repeat(8));
    std::fs::create_dir_all(&root).unwrap();
    assert!(root.as_os_str().as_bytes().len() > 104);
    std::fs::write(root.join("data"), vec![37; 4096]).unwrap();
    let data = std::fs::File::open(root.join("data")).unwrap();
    let store = Arc::new(
        crate::fsverity::Store::new(&root.join("proof"), &root.join("leases")).unwrap(),
    );
    let owner =
        RunningServer::start_private_with_store(Duration::from_secs(2), store.clone()).unwrap();
    let endpoint = owner.endpoint().to_path_buf();
    let directory = endpoint.parent().unwrap().to_path_buf();
    assert!(!endpoint.starts_with(&root));
    assert_eq!(
        std::fs::metadata(&directory).unwrap().permissions().mode() & 0o777,
        0o700
    );
    for path in [
        endpoint.clone(),
        endpoint.with_extension("admission"),
        endpoint.with_extension("enable"),
    ] {
        assert!(path.as_os_str().as_bytes().len() < 104);
        assert!(path.exists());
    }
    let config = OwnerConfig {
        endpoint: endpoint.clone(),
        process: owner.process,
    };
    config.write(&root.join("owner")).unwrap();
    let loaded = OwnerConfig::read(&root.join("owner")).unwrap();
    assert_eq!(loaded.endpoint, endpoint);
    assert_eq!(loaded.process, owner.process);
    let (client, _control) =
        Client::attach(&loaded.endpoint, loaded.process, Duration::from_secs(2)).unwrap();
    client.admission([7; 36]).unwrap().published().unwrap();
    client.unmap([7; 36]).unwrap();
    let admission = store.lock_inode(&data).unwrap();
    let guard = admission.begin_enable().unwrap();
    drop(admission);
    let blob = guard
        .build(
            crate::fsverity::BuildOptions::new(1, 4096, vec![], 16384, 4096).unwrap(),
            &[],
            || false,
        )
        .unwrap();
    let view = blob.metadata_view().unwrap();
    let identity = crate::fsverity::Identity::from_fd(std::os::fd::AsFd::as_fd(&data)).unwrap();
    let proof = PrivateFd::allocate(|| {
        let fd = unsafe {
            libc::fcntl(
                view.backing_descriptor().as_raw_fd(),
                libc::F_DUPFD_CLOEXEC,
                0,
            )
        };
        if fd < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(unsafe { OwnedFd::from_raw_fd(fd) })
        }
    })
    .unwrap();
    let transition = client
        .enable_transition(identity.to_bytes(), &proof)
        .unwrap();
    let committed = guard.commit(blob).unwrap();
    transition.published(&committed).unwrap();
    assert!(store.lookup(identity).unwrap().is_some());
    owner.shutdown().unwrap();
    assert!(!directory.exists());
    let second =
        RunningServer::start_private_with_store(Duration::from_secs(2), store).unwrap();
    let second_directory = second.endpoint().parent().unwrap().to_path_buf();
    assert_ne!(directory, second_directory);
    drop(second);
    assert!(!second_directory.exists());
    std::fs::remove_dir_all(root.parent().unwrap()).unwrap();
}
#[test]
#[ignore = "owned subprocess helper invoked by authenticated_cross_process_frames"]
fn control_child() {
    let Some(path) =
        std::env::args().find_map(|a| a.strip_prefix("--control-endpoint=").map(String::from))
    else {
        return;
    };
    let stream = UnixStream::connect(path).unwrap();
    let mut gate = [0];
    // Do not start the channel timeout until the parent has authenticated
    // us and queued the request. EOF also releases us if the parent fails.
    std::io::stdin().read_exact(&mut gate).unwrap();
    assert_eq!(gate, [1]);
    let mut channel = Channel::new(stream, None, Duration::from_secs(2)).unwrap();
    let (frame, proof) = channel.receive().unwrap();
    assert!(proof.is_some());
    channel
        .send(
            &Frame {
                operation: Operation::Prepared,
                ..frame
            },
            None,
        )
        .unwrap();
    // receive() verifies that its peer is live after decoding the reply.
    std::io::stdin().read_exact(&mut gate).unwrap();
    assert_eq!(gate, [2]);
}
#[test]
#[ignore = "owned subprocess for authenticated_fork_handoff"]
fn fork_child() {
    let Some(root) = std::env::args().find_map(|a| {
        a.strip_prefix("--fork-owner=")
            .map(std::path::PathBuf::from)
    }) else {
        return;
    };
    let config = OwnerConfig::read(&root.join("owner")).unwrap();
    let (client, _channel) =
        Client::attach(&config.endpoint, config.process, Duration::from_secs(2)).unwrap();
    let data = std::fs::File::open(root.join("data")).unwrap();
    let identity = crate::fsverity::Identity::from_fd(std::os::fd::AsFd::as_fd(&data)).unwrap();
    let partial = std::env::args().any(|arg| arg == "--partial-fork-batch");
    let batch = partial || std::env::args().any(|arg| arg == "--full-fork-batch");
    if batch {
        for index in 0..if partial { 256 } else { 257 } {
            let file = std::fs::File::open(root.join(format!("inode-{index}"))).unwrap();
            let identity =
                crate::fsverity::Identity::from_fd(std::os::fd::AsFd::as_fd(&file)).unwrap();
            client
                .admission(identity.to_bytes())
                .unwrap()
                .published()
                .unwrap();
        }
    } else {
        client
            .admission(identity.to_bytes())
            .unwrap()
            .published()
            .unwrap();
    }
    println!("{}", client.member);
    let mut line = String::new();
    std::io::stdin().read_line(&mut line).unwrap();
}
#[test]
fn authenticated_fork_handoff_requires_actual_live_child_membership() {
    use std::io::BufRead;
    let root = std::env::temp_dir().join(format!("aim-control-fork-{}", std::process::id()));
    std::fs::create_dir(&root).unwrap();
    let endpoint = root.join("ctl");
    let owner = RunningServer::start(&endpoint, Duration::from_secs(2)).unwrap();
    OwnerConfig {
        endpoint: std::fs::canonicalize(&endpoint).unwrap(),
        process: owner.process,
    }
    .write(&root.join("owner"))
    .unwrap();
    let (parent, _channel) =
        Client::attach(&endpoint, owner.process, Duration::from_secs(2)).unwrap();
    std::fs::write(root.join("data"), b"actual fork inode").unwrap();
    let data = std::fs::File::open(root.join("data")).unwrap();
    let identity = crate::fsverity::Identity::from_fd(std::os::fd::AsFd::as_fd(&data)).unwrap();
    let lease = parent.fork_lease([identity.to_bytes()]).unwrap();
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "verity_control::tests::fork_child",
            "--ignored",
            "--nocapture",
            "--skip",
            &format!("--fork-owner={}", root.display()),
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    struct ChildGuard(std::process::Child);
    impl Drop for ChildGuard {
        fn drop(&mut self) {
            if self.0.try_wait().ok().flatten().is_none() {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
    }
    let mut child = ChildGuard(child);
    let mut reader = std::io::BufReader::new(child.0.stdout.take().unwrap());
    let member = loop {
        let mut line = String::new();
        assert!(reader.read_line(&mut line).unwrap() > 0);
        if let Ok(member) = line.trim().parse::<u64>() {
            break member;
        }
    };
    lease.child_published(member).unwrap();
    child.0.stdin.take().unwrap().write_all(b"done\n").unwrap();
    assert!(child.0.wait().unwrap().success());
    owner.shutdown().unwrap();
    std::fs::remove_dir_all(root).unwrap();
}
#[test]
fn remote_issuer_requires_actual_store_publication_receipt() {
    let root = std::env::temp_dir().join(format!("aim-control-issuer-{}", std::process::id()));
    std::fs::create_dir(&root).unwrap();
    std::fs::write(root.join("data"), vec![37; 4096]).unwrap();
    let data = std::fs::File::open(root.join("data")).unwrap();
    let store = Arc::new(
        crate::fsverity::Store::new(&root.join("proof"), &root.join("runtime")).unwrap(),
    );
    let owner = RunningServer::start_with_store(
        &root.join("ctl"),
        Duration::from_secs(2),
        store.clone(),
    )
    .unwrap();
    let (client, _control) =
        Client::attach(&root.join("ctl"), owner.process, Duration::from_secs(2)).unwrap();
    let admission = store.lock_inode(&data).unwrap();
    let guard = admission.begin_enable().unwrap();
    drop(admission);
    let blob = guard
        .build(
            crate::fsverity::BuildOptions::new(1, 4096, vec![], 16384, 4096).unwrap(),
            &[],
            || false,
        )
        .unwrap();
    let view = blob.metadata_view().unwrap();
    let identity = crate::fsverity::Identity::from_fd(std::os::fd::AsFd::as_fd(&data)).unwrap();
    let proof = PrivateFd::allocate(|| {
        let fd = unsafe {
            libc::fcntl(
                view.backing_descriptor().as_raw_fd(),
                libc::F_DUPFD_CLOEXEC,
                0,
            )
        };
        if fd < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(unsafe { OwnedFd::from_raw_fd(fd) })
        }
    })
    .unwrap();
    let invalid = client
        .enable_transition(identity.to_bytes(), &proof)
        .unwrap();
    assert!(invalid.published(&view).is_err());
    assert!(store.lookup(identity).unwrap().is_none());
    let transition = client
        .enable_transition(identity.to_bytes(), &proof)
        .unwrap();
    assert!(store.lookup(identity).unwrap().is_none());
    let committed = guard.commit(blob).unwrap();
    transition.published(&committed).unwrap();
    assert!(store.lookup(identity).unwrap().is_some());
    owner.shutdown().unwrap();
    std::fs::remove_dir_all(root).unwrap();
}
#[test]
fn batched_fork_handoff_checks_all_257_actual_child_memberships() {
    use std::io::BufRead;
    let root = std::env::temp_dir().join(format!("aim-batch-handoff-{}", std::process::id()));
    std::fs::create_dir(&root).unwrap();
    let endpoint = root.join("ctl");
    let owner = RunningServer::start(&endpoint, Duration::from_secs(5)).unwrap();
    OwnerConfig {
        endpoint: std::fs::canonicalize(&endpoint).unwrap(),
        process: owner.process,
    }
    .write(&root.join("owner"))
    .unwrap();
    let (parent, _channel) =
        Client::attach(&endpoint, owner.process, Duration::from_secs(5)).unwrap();
    std::fs::write(root.join("data"), b"actual fork inode").unwrap();
    let data = std::fs::File::open(root.join("data")).unwrap();
    let identity = crate::fsverity::Identity::from_fd(std::os::fd::AsFd::as_fd(&data)).unwrap();
    let mut identities = Vec::new();
    for index in 0..257 {
        let path = root.join(format!("inode-{index}"));
        std::fs::write(&path, b"actual child mapped inode").unwrap();
        let file = std::fs::File::open(path).unwrap();
        identities.push(
            crate::fsverity::Identity::from_fd(std::os::fd::AsFd::as_fd(&file))
                .unwrap()
                .to_bytes(),
        );
    }
    let lease = parent.fork_lease(identities).unwrap();
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "verity_control::tests::fork_child",
            "--ignored",
            "--nocapture",
            "--skip",
            &format!("--fork-owner={}", root.display()),
            "--skip",
            "--full-fork-batch",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    struct ChildGuard(std::process::Child);
    impl Drop for ChildGuard {
        fn drop(&mut self) {
            if self.0.try_wait().ok().flatten().is_none() {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
    }
    let mut child = ChildGuard(child);
    let mut reader = std::io::BufReader::new(child.0.stdout.take().unwrap());
    let member = loop {
        let mut line = String::new();
        assert!(reader.read_line(&mut line).unwrap() > 0);
        if let Ok(member) = line.trim().parse::<u64>() {
            break member;
        }
    };
    lease.child_published(member).unwrap();
    child.0.stdin.take().unwrap().write_all(b"done\n").unwrap();
    assert!(child.0.wait().unwrap().success());
    owner.shutdown().unwrap();
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn batched_fork_handoff_joins_the_child_to_every_leased_inode() {
    use std::io::BufRead;
    let root = std::env::temp_dir().join(format!("aim-batch-partial-{}", std::process::id()));
    std::fs::create_dir(&root).unwrap();
    let endpoint = root.join("ctl");
    let owner = RunningServer::start(&endpoint, Duration::from_secs(5)).unwrap();
    OwnerConfig {
        endpoint: std::fs::canonicalize(&endpoint).unwrap(),
        process: owner.process,
    }
    .write(&root.join("owner"))
    .unwrap();
    let (parent, _channel) =
        Client::attach(&endpoint, owner.process, Duration::from_secs(5)).unwrap();
    std::fs::write(root.join("data"), b"actual fork inode").unwrap();
    let data = std::fs::File::open(root.join("data")).unwrap();
    let identity = crate::fsverity::Identity::from_fd(std::os::fd::AsFd::as_fd(&data)).unwrap();
    let mut identities = Vec::new();
    for index in 0..257 {
        let path = root.join(format!("inode-{index}"));
        std::fs::write(&path, b"actual child mapped inode").unwrap();
        let file = std::fs::File::open(path).unwrap();
        identities.push(
            crate::fsverity::Identity::from_fd(std::os::fd::AsFd::as_fd(&file))
                .unwrap()
                .to_bytes(),
        );
    }
    let lease = parent.fork_lease(identities).unwrap();
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "verity_control::tests::fork_child",
            "--ignored",
            "--nocapture",
            "--skip",
            &format!("--fork-owner={}", root.display()),
            "--skip",
            "--partial-fork-batch",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    struct ChildGuard(std::process::Child);
    impl Drop for ChildGuard {
        fn drop(&mut self) {
            if self.0.try_wait().ok().flatten().is_none() {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
    }
    let mut child = ChildGuard(child);
    let mut reader = std::io::BufReader::new(child.0.stdout.take().unwrap());
    let member = loop {
        let mut line = String::new();
        assert!(reader.read_line(&mut line).unwrap() > 0);
        if let Ok(member) = line.trim().parse::<u64>() {
            break member;
        }
    };
    assert!(
        lease.child_published(member).is_ok(),
        "the child joins all 257 leased inodes at handoff, whatever it joined itself"
    );
    std::thread::sleep(Duration::from_millis(20));
    child.0.stdin.take().unwrap().write_all(b"done\n").unwrap();
    assert!(child.0.wait().unwrap().success());
    owner.shutdown().unwrap();
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn batched_fork_admits_257_real_inodes_atomically_and_rejects_duplicates() {
    let root = std::env::temp_dir().join(format!("aim-fork-batch-{}", std::process::id()));
    std::fs::create_dir(&root).unwrap();
    let endpoint = root.join("ctl");
    let owner = RunningServer::start(&endpoint, Duration::from_secs(2)).unwrap();
    let (client, _control) =
        Client::attach(&endpoint, owner.process, Duration::from_secs(2)).unwrap();
    let mut identities = Vec::new();
    for i in 0..257 {
        let path = root.join(format!("inode-{i}"));
        std::fs::write(&path, b"actual mapped inode").unwrap();
        let file = std::fs::File::open(path).unwrap();
        identities.push(
            crate::fsverity::Identity::from_fd(std::os::fd::AsFd::as_fd(&file))
                .unwrap()
                .to_bytes(),
        );
    }
    let lease = client.fork_lease(identities.clone()).unwrap();
    {
        let state = owner.server.coordinator.state.lock().unwrap();
        assert!(
            identities
                .iter()
                .all(|identity| state.inodes[identity].admissions == 1)
        );
    }
    lease.abort().unwrap();
    {
        let state = owner.server.coordinator.state.lock().unwrap();
        assert!(
            identities
                .iter()
                .all(|identity| state.inodes[identity].admissions == 0)
        );
    }
    let mut malformed = connect(
        &endpoint.with_extension("admission"),
        owner.process,
        Duration::from_secs(2),
    )
    .unwrap();
    let frame = Frame {
        operation: Operation::ForkBegin,
        transaction: client.member,
        identity: [0; 36],
        generation: 2,
        error: 0,
    };
    malformed.send(&frame, None).unwrap();
    for _ in 0..2 {
        malformed
            .send(
                &Frame {
                    operation: Operation::ForkIdentity,
                    identity: identities[0],
                    ..frame.clone()
                },
                None,
            )
            .unwrap();
    }
    assert!(malformed.receive().is_err());
    let lease = client.fork_lease(identities.clone()).unwrap();
    drop(lease);
    let deadline = std::time::Instant::now() + Duration::from_secs(1);
    loop {
        let done = {
            let state = owner.server.coordinator.state.lock().unwrap();
            identities
                .iter()
                .all(|identity| state.inodes[identity].admissions == 0)
        };
        if done {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "EOF did not release all fork admissions"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    for identity in &identities {
        let reservation = owner.server.coordinator.reserve(*identity).unwrap();
        assert!(reservation.ready());
        reservation.finish(&BTreeSet::new()).unwrap();
    }
    for count in [65537, 1] {
        let mut bad = connect(
            &endpoint.with_extension("admission"),
            owner.process,
            Duration::from_secs(2),
        )
        .unwrap();
        let frame = Frame {
            operation: Operation::ForkBegin,
            transaction: client.member,
            identity: [0; 36],
            generation: count,
            error: 0,
        };
        bad.send(&frame, None).unwrap();
        if count == 1 {
            let descriptor =
                PrivateFd::allocate(|| Ok(std::fs::File::open(root.join("inode-0"))?.into()))
                    .unwrap();
            bad.send(
                &Frame {
                    operation: Operation::ForkIdentity,
                    identity: identities[0],
                    ..frame
                },
                Some(&descriptor),
            )
            .unwrap();
        }
        assert!(bad.receive().is_err());
    }
    let lease = client.fork_lease(identities.clone()).unwrap();
    lease.abort().unwrap();
    std::thread::sleep(Duration::from_millis(20));
    owner.shutdown().unwrap();
    std::fs::remove_dir_all(root).unwrap();
}
#[test]
fn nested_admissions_do_not_wait_behind_held_requests() {
    let dir = EndpointDirectory::new().unwrap();
    let timeout = Duration::from_secs(2);
    let owner = RunningServer::start(&dir.path.join("ctl"), timeout).unwrap();
    let (client, _control) = Client::attach(owner.endpoint(), owner.process, timeout).unwrap();
    for _ in 0..3 {
        let mut held = Vec::new();
        for n in 1..=8 {
            held.push(client.admission([n; 36]).unwrap());
        }
        for admission in held {
            admission.abort().unwrap();
        }
    }
    owner.shutdown().unwrap();
}

#[test]
fn repeated_live_membership_is_one_actual_owner_until_final_unmap() {
    let owner = Arc::new(Coordinator::default());
    let process = ProcessIdentity::running(std::process::id() as i32).unwrap();
    let member = owner.register(process).unwrap();
    let identity = [8; 36];
    owner
        .admission(member, identity)
        .unwrap()
        .published()
        .unwrap();
    owner
        .admission(member, identity)
        .unwrap()
        .published()
        .unwrap();
    owner.unmap(member, identity).unwrap();
    let reservation = owner.reserve(identity).unwrap();
    assert!(reservation.peers.is_empty());
    reservation.finish(&BTreeSet::new()).unwrap();
}
#[test]
fn batched_unmap_prevalidates_every_membership_before_removing_any() {
    let owner = Arc::new(Coordinator::default());
    let process = ProcessIdentity::running(std::process::id() as i32).unwrap();
    let member = owner.register(process).unwrap();
    let first = [6; 36];
    let second = [7; 36];
    let missing = [8; 36];
    owner.admission(member, first).unwrap().published().unwrap();
    owner
        .admission(member, second)
        .unwrap()
        .published()
        .unwrap();
    assert_eq!(
        owner
            .unmap_many(member, &[first, second, missing].into_iter().collect())
            .unwrap_err()
            .raw_os_error(),
        Some(libc::ENOENT)
    );
    {
        let state = owner.state.lock().unwrap();
        assert!(state.inodes[&first].members.contains_key(&member));
        assert!(state.inodes[&second].members.contains_key(&member));
    }
    owner
        .unmap_many(member, &[first, second].into_iter().collect())
        .unwrap();
    for identity in [first, second] {
        let reservation = owner.reserve(identity).unwrap();
        assert!(reservation.peers.is_empty());
        reservation.finish(&BTreeSet::new()).unwrap();
    }
}
#[test]
fn remote_batched_unmap_retires_multiple_actual_inode_memberships() {
    let root = std::env::temp_dir().join(format!("aim-unmap-batch-{}", std::process::id()));
    std::fs::create_dir(&root).unwrap();
    let endpoint = root.join("ctl");
    let owner = RunningServer::start(&endpoint, Duration::from_secs(2)).unwrap();
    let (client, _control) =
        Client::attach(&endpoint, owner.process, Duration::from_secs(2)).unwrap();
    let mut identities = Vec::new();
    for index in 0..3 {
        let path = root.join(format!("inode-{index}"));
        std::fs::write(&path, b"actual mapped inode").unwrap();
        let file = std::fs::File::open(path).unwrap();
        let identity = crate::fsverity::Identity::from_fd(std::os::fd::AsFd::as_fd(&file))
            .unwrap()
            .to_bytes();
        client.admission(identity).unwrap().published().unwrap();
        identities.push(identity);
    }
    client.unmap_many(identities.clone()).unwrap();
    for identity in identities {
        let reservation = owner.server.coordinator.reserve(identity).unwrap();
        assert!(reservation.peers.is_empty());
        reservation.finish(&BTreeSet::new()).unwrap();
    }
    owner.shutdown().unwrap();
    std::fs::remove_dir_all(root).unwrap();
}
#[test]
fn actual_owner_config_binds_live_epoch_and_rejects_malformed_version() {
    let root = std::env::temp_dir().join(format!("aim-verity-config-{}", std::process::id()));
    std::fs::create_dir(&root).unwrap();
    let endpoint = root.join("ctl");
    let owner = RunningServer::start(&endpoint, Duration::from_millis(100)).unwrap();
    let config = OwnerConfig {
        endpoint: std::fs::canonicalize(&endpoint).unwrap(),
        process: owner.process,
    };
    let path = root.join("owner");
    config.write(&path).unwrap();
    assert_eq!(
        config.write(&path).unwrap_err().kind(),
        io::ErrorKind::AlreadyExists
    );
    let loaded = OwnerConfig::read(&path).unwrap();
    assert_eq!(loaded.process, owner.process);
    assert_eq!(loaded.endpoint, config.endpoint);
    std::fs::write(&path, b"AIMVERITY2\tinvalid\n").unwrap();
    assert_eq!(
        OwnerConfig::read(&path).err().unwrap().raw_os_error(),
        Some(libc::EINVAL)
    );
    owner.shutdown().unwrap();
    std::fs::remove_file(path).unwrap();
    std::fs::remove_dir(root).unwrap();
}
#[test]
fn authenticated_cross_process_frames() {
    cross_process_frames(Duration::ZERO);
}
#[test]
fn authenticated_cross_process_frames_with_delayed_parent() {
    cross_process_frames(Duration::from_millis(2100));
}
fn cross_process_frames(parent_delay: Duration) {
    let path = std::env::temp_dir().join(format!(
        "aim-verity-control-{}-{}",
        std::process::id(),
        parent_delay.as_millis()
    ));
    let listener = UnixListener::bind(&path).unwrap();
    let child = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "verity_control::tests::control_child",
            "--ignored",
            "--nocapture",
            "--skip",
            &format!("--control-endpoint={}", path.display()),
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    struct ChildGuard(std::process::Child);
    impl Drop for ChildGuard {
        fn drop(&mut self) {
            match self.0.try_wait() {
                Ok(Some(_)) => return,
                Ok(None) => {}
                Err(error) => eprintln!("control child status failed: {error}"),
            }
            if let Err(error) = self.0.kill() {
                eprintln!("control child termination failed: {error}");
            }
            if let Err(error) = self.0.wait() {
                eprintln!("control child reap failed: {error}");
            }
        }
    }
    let mut child = ChildGuard(child);
    let (stream, _) = listener.accept().unwrap();
    std::thread::sleep(parent_delay);
    assert!(child.0.try_wait().unwrap().is_none());
    let process = ProcessIdentity::running(child.0.id() as i32).unwrap();
    let mut channel = Channel::new(stream, Some(process), Duration::from_secs(2)).unwrap();
    let file = std::fs::File::open(std::env::current_exe().unwrap()).unwrap();
    let proof = PrivateFd::adopt(file.into()).unwrap();
    let frame = Frame {
        operation: Operation::Prepare,
        transaction: 3,
        identity: [9; 36],
        generation: 0,
        error: 0,
    };
    channel.send(&frame, Some(&proof)).unwrap();
    child.0.stdin.as_mut().unwrap().write_all(&[1]).unwrap();
    std::thread::sleep(parent_delay);
    assert!(process.is_live());
    let (reply, fd) = channel.receive().unwrap();
    assert_eq!(reply.operation, Operation::Prepared);
    assert!(fd.is_none());
    assert!(process.is_live());
    child.0.stdin.take().unwrap().write_all(&[2]).unwrap();
    assert!(child.0.wait().unwrap().success());
    assert!(!process.is_live());
    std::fs::remove_file(path).unwrap();
}
#[test]
fn admission_rollback_and_postpublication_failure_are_owner_coherent() {
    let owner = Arc::new(Coordinator::default());
    let member = owner
        .register(ProcessIdentity::running(std::process::id() as i32).unwrap())
        .unwrap();
    let identity = [1; 36];
    let admission = owner.admission(member, identity).unwrap();
    drop(admission);
    let empty = owner.reserve(identity).unwrap();
    assert!(empty.ready());
    empty.finish(&BTreeSet::new()).unwrap();
    owner
        .admission(member, identity)
        .unwrap()
        .published()
        .unwrap();
    let mut reserved = owner.reserve(identity).unwrap();
    reserved
        .prepared(
            member,
            ProcessIdentity::running(std::process::id() as i32).unwrap(),
        )
        .unwrap();
    reserved.published().unwrap();
    drop(reserved);
    assert_eq!(
        owner
            .admission(member, identity)
            .err()
            .unwrap()
            .raw_os_error(),
        Some(libc::EIO)
    );
}
