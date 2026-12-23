use super::*;
fn test_owner(signal: Arc<UnixStream>) -> Arc<Owner> {
    Arc::new(Owner {
        key: SessionKey(PathBuf::from("unused-owned-test-transport")),
        state: Mutex::new(State {
            metadata: metadata::Cache::default(),
            mounted: true,
            initialized: Some(Ok(())),
            init_reply: None,
            max_write: 4096,
            aborted: false,
            next: 1,
            queue: VecDeque::new(),
            pending: BTreeMap::new(),
            devices: [(
                1,
                Device {
                    signal,
                    notified: false,
                    ready: true,
                    redirect: None,
                },
            )]
            .into(),
            files: BTreeMap::new(),
            notifications: VecDeque::new(),
            inode_locks: BTreeMap::new(),
            retiring: BTreeMap::new(),
            seen: true,
        }),
        ready: Condvar::new(),
    })
}

#[test]
fn retiring_a_root_path_owns_no_lookup_to_forget() {
    let (signal, _daemon) = UnixStream::pair().unwrap();
    let owner = test_owner(Arc::new(signal));
    for node in [1, 9] {
        owner.state.lock().unwrap().retiring.insert((node, 0), 1);
        retire(
            owner.clone(),
            Retiring {
                node,
                generation: 0,
                fh: 0,
                flags: 0x200000,
                directory: true,
                read_only: false,
                uid: 0,
                gid: 0,
                pid: 1,
            },
        );
    }
    let state = owner.state.lock().unwrap();
    assert!(state.retiring.is_empty());
    assert_eq!(state.queue.len(), 1);
    let request = state.queue.front().unwrap();
    assert_eq!(u32_at(request, 4).unwrap(), FORGET);
    assert_eq!(u64_at(request, 16).unwrap(), 9);
}

#[test]
fn notification_backpressure_never_holds_owner_lock_or_retires_live_device() {
    use std::io::{Read, Write};
    let (mut signal, mut daemon) = UnixStream::pair().unwrap();
    signal.set_nonblocking(true).unwrap();
    daemon.set_nonblocking(true).unwrap();
    // Fill the real socket send buffer, without a reader, to exercise the
    // same notification backpressure observed in the actual broker sample.
    let mut filled = 0;
    loop {
        match signal.write(&[1u8; 4096]) {
            Ok(count) => filled += count,
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
            Err(error) => panic!("fill notification buffer: {error}"),
        }
    }
    assert!(filled > 0);
    let signal = Arc::new(signal);
    let owner = test_owner(signal.clone());
    let worker = owner.clone();
    let (done, result) = mpsc::channel();
    let enqueue = std::thread::spawn(move || {
        done.send(
            worker
                .enqueue(FORGET, 9, &1u64.to_le_bytes(), 0, 0, 1, true)
                .map(|_| ()),
        )
        .unwrap();
    });
    result
        .recv_timeout(Duration::from_secs(2))
        .unwrap()
        .unwrap();
    enqueue.join().unwrap();
    {
        let state = owner
            .state
            .try_lock()
            .expect("notification held owner lock");
        assert_eq!(state.queue.len(), 1);
        assert_eq!(u32_at(state.queue.front().unwrap(), 4).unwrap(), FORGET);
        assert!(!state.aborted);
    }
    let lifecycle = signal.clone();
    let (done, result) = mpsc::channel();
    let waiter = std::thread::spawn(move || {
        done.send(wait_device_peer(&lifecycle)).unwrap();
    });
    assert!(matches!(
        result.recv_timeout(Duration::from_millis(30)),
        Err(mpsc::RecvTimeoutError::Timeout)
    ));
    // The readiness bytes really remain available even when another send
    // gets EAGAIN. A live device's nonblocking lifetime wait stays pending.
    let mut bytes = [0; 4096];
    assert!(daemon.read(&mut bytes).unwrap() > 0);
    drop(daemon);
    result
        .recv_timeout(Duration::from_secs(2))
        .unwrap()
        .unwrap();
    waiter.join().unwrap();
}
