use super::*;
use std::io::{Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
struct Server {
    key: SessionKey,
    device: Option<OwnedFd>,
    broker: Option<std::thread::JoinHandle<Result<(), Errno>>>,
    daemon: Option<std::thread::JoinHandle<()>>,
    bytes: Arc<Mutex<Vec<u8>>>,
    fail: Arc<AtomicBool>,
    writes: Arc<AtomicU64>,
    released: Arc<AtomicBool>,
    generation: Arc<AtomicU64>,
    replacement: Arc<Mutex<Vec<u8>>>,
    requests: Arc<Mutex<Vec<(u32, u64)>>>,
    _exclusive: std::sync::MutexGuard<'static, ()>,
}
/// The process's writeback (`MAPPINGS`, the worker, `FAILED`) is one
/// per process, and `shutdown_writeback` reports every mapping's error:
/// one actual server at a time, or one fixture's failing writes fail
/// another's shutdown.
static EXCLUSIVE: Mutex<()> = Mutex::new(());
fn respond(fd: i32, request: &[u8], error: i32, body: &[u8]) {
    let mut out = Vec::new();
    out.extend(((16 + body.len()) as u32).to_le_bytes());
    out.extend(error.to_le_bytes());
    out.extend(&request[8..16]);
    out.extend(body);
    assert_eq!(
        super::super::fuse::write_device(fd, &out).unwrap(),
        out.len()
    );
}
fn next(fd: i32) -> Result<Vec<u8>, Errno> {
    let mut bytes = vec![0; super::super::fuse::MAX_MESSAGE];
    let count = super::super::fuse::read_device(fd, &mut bytes, false)?;
    bytes.truncate(count);
    Ok(bytes)
}
fn device(key: &SessionKey) -> OwnedFd {
    let fd = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM, 0) };
    assert!(fd >= 0);
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    let address = |path: &std::path::Path| {
        let mut address: libc::sockaddr_un = unsafe { std::mem::zeroed() };
        address.sun_family = libc::AF_UNIX as _;
        address.sun_len = std::mem::size_of_val(&address) as u8;
        assert!(path.as_os_str().as_bytes().len() < address.sun_path.len());
        for (dst, src) in address.sun_path.iter_mut().zip(path.as_os_str().as_bytes()) {
            *dst = *src as _;
        }
        address
    };
    let local = address(&key.transport().with_extension("d1"));
    let remote = address(key.transport());
    assert_eq!(
        unsafe {
            libc::bind(
                fd.as_raw_fd(),
                (&local as *const libc::sockaddr_un).cast(),
                std::mem::size_of_val(&local) as _,
            )
        },
        0
    );
    assert_eq!(
        unsafe {
            libc::connect(
                fd.as_raw_fd(),
                (&remote as *const libc::sockaddr_un).cast(),
                std::mem::size_of_val(&remote) as _,
            )
        },
        0
    );
    let duplicate = unsafe { libc::dup(fd.as_raw_fd()) };
    assert!(duplicate >= 0);
    let mut stream = unsafe { std::os::unix::net::UnixStream::from_raw_fd(duplicate) };
    let mut frame = Vec::new();
    frame.extend(b"AIMFUSE1");
    frame.extend(9u32.to_le_bytes());
    frame.extend(1u64.to_le_bytes());
    frame.extend(0u32.to_le_bytes());
    stream.write_all(&frame).unwrap();
    let mut reply = [0; 8];
    stream.read_exact(&mut reply).unwrap();
    assert_eq!(i32::from_le_bytes(reply[..4].try_into().unwrap()), 0);
    assert_eq!(u32::from_le_bytes(reply[4..].try_into().unwrap()), 0);
    let marker = libc::linger {
        l_onoff: 0,
        l_linger: super::super::fuse::DEVICE_MARKER,
    };
    assert_eq!(
        unsafe {
            libc::setsockopt(
                fd.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_LINGER,
                (&marker as *const libc::linger).cast(),
                std::mem::size_of_val(&marker) as _,
            )
        },
        0
    );
    fd
}
impl Server {
    fn new() -> Self {
        let exclusive = EXCLUSIVE.lock().unwrap_or_else(|e| e.into_inner());
        static NEXT: AtomicU64 = AtomicU64::new(0);
        // A directory a killed earlier run of the same pid left is
        // another run's; take the next name, as #1917's fixtures do.
        let dir = loop {
            let dir = std::env::temp_dir().join(format!(
                "fc-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::SeqCst)
            ));
            match fs::create_dir(&dir) {
                Ok(()) => break dir,
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(error) => panic!("{}: {error}", dir.display()),
            }
        };
        let key = SessionKey::from_transport(dir.join("c.sock"));
        let path = key.transport().to_owned();
        let broker = std::thread::spawn(move || super::super::fuse::serve_broker(&path));
        while !key.listening() {
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        let device = device(&key);
        let fd = device.as_raw_fd();
        super::super::fuse::Client::from_key(&key)
            .unwrap()
            .mount()
            .unwrap();
        let init = next(fd).unwrap();
        assert_eq!(u32::from_le_bytes(init[4..8].try_into().unwrap()), 26);
        let mut reply = vec![0; 64];
        reply[..4].copy_from_slice(&7u32.to_le_bytes());
        reply[4..8].copy_from_slice(&39u32.to_le_bytes());
        reply[20..24].copy_from_slice(&(CHUNK as u32).to_le_bytes());
        respond(fd, &init, 0, &reply);
        let bytes = Arc::new(Mutex::new(vec![b'a'; 16384]));
        let fail = Arc::new(AtomicBool::new(false));
        let writes = Arc::new(AtomicU64::new(0));
        let released = Arc::new(AtomicBool::new(false));
        let generation = Arc::new(AtomicU64::new(0));
        let replacement = Arc::new(Mutex::new(vec![b'b'; 16384]));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let data = bytes.clone();
        let new_data = replacement.clone();
        let current = generation.clone();
        let received = requests.clone();
        let failures = fail.clone();
        let written = writes.clone();
        let release = released.clone();
        let daemon = std::thread::spawn(move || {
            while let Ok(packet) = next(fd) {
                let opcode = u32::from_le_bytes(packet[4..8].try_into().unwrap());
                if matches!(opcode, 1 | 14 | 15 | 16 | 18 | 2) {
                    let identity = if matches!(opcode, 1 | 14) {
                        current.load(Ordering::SeqCst)
                    } else {
                        word(&packet, 40).unwrap()
                    };
                    received.lock().unwrap().push((opcode, identity));
                }
                let contents = |fh| match fh {
                    71 => &data,
                    72 => &new_data,
                    _ => panic!("unexpected FUSE fh {fh}"),
                };
                match opcode {
                    1 => {
                        assert_eq!(&packet[40..], b"f\0");
                        let mut body = vec![0; 128];
                        body[..8].copy_from_slice(&5u64.to_le_bytes());
                        body[8..16]
                            .copy_from_slice(&current.load(Ordering::SeqCst).to_le_bytes());
                        respond(fd, &packet, 0, &body);
                    }
                    14 => {
                        let mut body = vec![0; 16];
                        body[..8].copy_from_slice(
                            &(71 + current.load(Ordering::SeqCst)).to_le_bytes(),
                        );
                        respond(fd, &packet, 0, &body);
                    }
                    3 => {
                        let mut body = vec![0; 104];
                        let fh = if word(&packet, 40).unwrap() & 1 != 0 {
                            word(&packet, 48).unwrap()
                        } else {
                            71 + current.load(Ordering::SeqCst)
                        };
                        body[24..32].copy_from_slice(
                            &(contents(fh).lock().unwrap().len() as u64).to_le_bytes(),
                        );
                        body[76..80].copy_from_slice(&0o100600u32.to_le_bytes());
                        respond(fd, &packet, 0, &body);
                    }
                    15 => {
                        let data = contents(word(&packet, 40).unwrap());
                        let offset = word(&packet, 48).unwrap() as usize;
                        let size =
                            u32::from_le_bytes(packet[56..60].try_into().unwrap()) as usize;
                        let bytes = data.lock().unwrap();
                        respond(
                            fd,
                            &packet,
                            0,
                            &bytes[offset..(offset + size).min(bytes.len())],
                        );
                    }
                    16 => {
                        let data = contents(word(&packet, 40).unwrap());
                        written.fetch_add(1, Ordering::SeqCst);
                        if failures.load(Ordering::SeqCst) {
                            respond(fd, &packet, -EIO, &[]);
                        } else {
                            let offset = word(&packet, 48).unwrap() as usize;
                            let size =
                                u32::from_le_bytes(packet[56..60].try_into().unwrap()) as usize;
                            data.lock().unwrap()[offset..offset + size]
                                .copy_from_slice(&packet[80..80 + size]);
                            let mut body = [0; 8];
                            body[..4].copy_from_slice(&(size as u32).to_le_bytes());
                            respond(fd, &packet, 0, &body);
                        }
                    }
                    18 => {
                        respond(fd, &packet, 0, &[]);
                        release.store(true, Ordering::SeqCst);
                    }
                    2 => {}
                    20 | 25 => respond(fd, &packet, 0, &[]),
                    opcode => panic!("unexpected FUSE opcode {opcode}"),
                }
            }
        });
        Self {
            key,
            device: Some(device),
            broker: Some(broker),
            daemon: Some(daemon),
            bytes,
            fail,
            writes,
            released,
            generation,
            replacement,
            requests,
            _exclusive: exclusive,
        }
    }
    fn file(&self) -> (OwnedFd, Arc<Open>) {
        let policy = super::super::fuse::MountPolicy {
            uid: 0,
            gid: 0,
            allow_other: true,
            default_permissions: false,
            read_only: false,
        };
        let fd = super::super::fuse::open_description(
            &self.key, 5, 0, 71, 2, false, "f", "/test/f", 0, &policy, 0, 0, 1,
        )
        .unwrap();
        let fd = unsafe { OwnedFd::from_raw_fd(fd) };
        let file = Arc::new(Open {
            guest: "/test/f".into(),
            route: crate::vfs::FuseRoute {
                session: self.key.transport().to_owned(),
                relative: "f".into(),
                uid: 0,
                gid: 0,
                allow_other: true,
                default_permissions: false,
                read_only: false,
            },
            node: 5,
            generation: 0,
            fh: 71,
            flags: 2,
            open_flags: 0,
            broker_owned: true,
            directory: false,
            offset: Mutex::new(0),
        });
        (fd, file)
    }
}
impl Drop for Server {
    fn drop(&mut self) {
        let _ = shutdown_writeback();
        if std::thread::panicking() {
            // A failed test never reached its forgets: its session's
            // mappings and retained writebacks go, as with the
            // process's exit, so their descriptions close and the
            // broker ends instead of waiting for them.
            let session = self.key.transport();
            MAPPINGS
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .retain(|m| m.cache.source.route.session != session);
            FAILED
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .retain(|(owner, _, _), _| owner != session);
        }
        super::super::fuse::abort(&self.key).unwrap();
        self.device.take();
        self.daemon.take().unwrap().join().unwrap();
        self.broker.take().unwrap().join().unwrap().unwrap();
        assert!(!self.key.transport().parent().unwrap().exists());
    }
}
fn wait(condition: impl Fn() -> bool) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    while !condition() {
        assert!(std::time::Instant::now() < deadline);
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
}
#[test]
fn actual_server_async_writeback_retains_closed_fd_and_private_cow() {
    let server = Server::new();
    let (fd, file) = server.file();
    let cache = prepare(file.clone(), fd.as_raw_fd(), true, true).unwrap();
    let mapping = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            16384,
            3,
            libc::MAP_SHARED,
            cache.fd(),
            0,
        )
    };
    assert_ne!(mapping, libc::MAP_FAILED);
    note(cache.clone(), mapping as u64, 16384, 0, true).unwrap();
    let private = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            16384,
            3,
            libc::MAP_PRIVATE,
            cache.fd(),
            0,
        )
    };
    assert_ne!(private, libc::MAP_FAILED);
    note(cache.clone(), private as u64, 16384, 0, false).unwrap();
    drop(fd);
    assert!(!server.released.load(Ordering::SeqCst));
    unsafe {
        *(private as *mut u8) = b'p';
        *(mapping as *mut u8).add(17) = b'z';
    }
    schedule_range(mapping as u64, 16384).unwrap();
    wait(|| server.bytes.lock().unwrap()[17] == b'z');
    assert_eq!(server.bytes.lock().unwrap()[0], b'a');
    shutdown_writeback().unwrap();
    forget(mapping as u64, 16384);
    forget(private as u64, 16384);
    unsafe {
        libc::munmap(mapping, 16384);
        libc::munmap(private, 16384);
    }
    drop(cache);
    wait(|| server.released.load(Ordering::SeqCst));
}
#[test]
fn actual_server_writeback_error_is_reported_after_retry_and_acknowledged_once() {
    let server = Server::new();
    let (fd, file) = server.file();
    let cache = prepare(file.clone(), fd.as_raw_fd(), true, true).unwrap();
    let mapping = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            16384,
            3,
            libc::MAP_SHARED,
            cache.fd(),
            0,
        )
    };
    assert_ne!(mapping, libc::MAP_FAILED);
    note(cache.clone(), mapping as u64, 16384, 0, true).unwrap();
    server.fail.store(true, Ordering::SeqCst);
    unsafe {
        *(mapping as *mut u8) = b'z';
    }
    schedule_range(mapping as u64, 16384).unwrap();
    wait(|| cache.error_state().unwrap().0 > 0);
    assert!(server.writes.load(Ordering::SeqCst) > 0);
    assert_eq!(server.bytes.lock().unwrap()[0], b'a');
    server.fail.store(false, Ordering::SeqCst);
    assert_eq!(flush_file(&file), Err(EIO));
    assert_eq!(server.bytes.lock().unwrap()[0], b'z');
    assert_eq!(flush_file(&file), Ok(()));
    shutdown_writeback().unwrap();
    forget(mapping as u64, 16384);
    unsafe {
        libc::munmap(mapping, 16384);
    }
    drop(cache);
    drop(fd);
    wait(|| server.released.load(Ordering::SeqCst));
}
#[test]
fn actual_notifications_refresh_pages_and_last_forget_evicts_old_inode() {
    let server = Server::new();
    let (fd, file) = server.file();
    let cache = prepare(file, fd.as_raw_fd(), true, true).unwrap();
    let mapping = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            16384,
            3,
            libc::MAP_SHARED,
            cache.fd(),
            0,
        )
    };
    assert_ne!(mapping, libc::MAP_FAILED);
    note(cache.clone(), mapping as u64, 16384, 0, true).unwrap();
    let notify = |node: u64, offset: i64, len: u64| {
        let mut packet = Vec::new();
        packet.extend(40u32.to_le_bytes());
        packet.extend(2i32.to_le_bytes());
        packet.extend(0u64.to_le_bytes());
        packet.extend(node.to_le_bytes());
        packet.extend(offset.to_le_bytes());
        packet.extend(len.to_le_bytes());
        assert_eq!(
            super::super::fuse::write_device(
                server.device.as_ref().unwrap().as_raw_fd(),
                &packet
            )
            .unwrap(),
            40
        );
    };
    // Attribute-only and uncached-inode notifications require no guessed
    // handle, including transient LOOKUPs which never produced a file fd.
    notify(999, -1, 0);
    notify(999, 0, 16384);
    drain_notifications(&server.key).unwrap();
    server.bytes.lock().unwrap()[3] = b'n';
    notify(5, 0, 16384);
    drain_notifications(&server.key).unwrap();
    wait(|| unsafe { *(mapping as *const u8).add(3) == b'n' });
    assert_eq!(server.writes.load(Ordering::SeqCst), 0);
    assert_eq!(evict_inode(&server.key, 5, 0), Err(crate::errno::EBUSY));
    shutdown_writeback().unwrap();
    forget(mapping as u64, 16384);
    unsafe {
        libc::munmap(mapping, 16384);
    }
    drop(cache);
    drop(fd);
    wait(|| server.released.load(Ordering::SeqCst));
    evict_inode(&server.key, 5, 0).unwrap();
    server.bytes.lock().unwrap()[3] = b'g';
    let (fd, file) = server.file();
    let fresh = prepare(file, fd.as_raw_fd(), false, false).unwrap();
    let mut bytes = [0; 4];
    read_exact(&fresh.data, &mut bytes, 0).unwrap();
    assert_eq!(bytes, b"aaag"[0..4]);
    drop(fresh);
    server.released.store(false, Ordering::SeqCst);
    drop(fd);
    wait(|| server.released.load(Ordering::SeqCst));
}
#[test]
fn actual_broker_node_reuse_preserves_mapped_generation_and_request_order() {
    let server = Server::new();
    let route = crate::vfs::FuseRoute {
        session: server.key.transport().to_owned(),
        relative: "f".into(),
        uid: 0,
        gid: 0,
        allow_other: true,
        default_permissions: false,
        read_only: false,
    };
    let open = || {
        let raw = fuse_client::open_fd(route.clone(), "/test/f".into(), 2, 0).unwrap();
        let fd = unsafe { OwnedFd::from_raw_fd(raw) };
        let file = fuse_client::get(raw).unwrap();
        (fd, file)
    };
    let map = |cache: &Arc<Cache>| {
        let address = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                16384,
                3,
                libc::MAP_SHARED,
                cache.fd(),
                0,
            )
        };
        assert_ne!(address, libc::MAP_FAILED);
        note(cache.clone(), address as u64, 16384, 0, true).unwrap();
        shutdown_writeback().unwrap();
        address
    };
    let (old_fd, old_file) = open();
    assert_eq!(old_file.generation, 0);
    let old_cache = prepare(old_file.clone(), old_fd.as_raw_fd(), true, true).unwrap();
    let old = map(&old_cache);
    fuse_client::close(old_fd.as_raw_fd());
    drop(old_fd);
    drop(old_file);

    // Reuse the wire node with a different genuine entry generation while
    // the old VMA alone retains its description and lookup reference.
    server.generation.store(1, Ordering::SeqCst);
    let (new_fd, new_file) = open();
    assert_eq!(new_file.generation, 1);
    assert_eq!(
        super::super::fuse::description(new_fd.as_raw_fd())
            .unwrap()
            .generation,
        1
    );
    assert_eq!(
        super::super::fuse::description_io(new_fd.as_raw_fd(), false, Some(0), &[], 4).unwrap(),
        b"bbbb"
    );
    assert_eq!(read_cached(&new_file, 0, 4).unwrap(), b"bbbb");
    let new_cache = prepare(new_file.clone(), new_fd.as_raw_fd(), true, true).unwrap();
    let new = map(&new_cache);
    unsafe {
        assert_eq!(
            std::slice::from_raw_parts(old.cast::<u8>(), 16384),
            vec![b'a'; 16384]
        );
        assert_eq!(
            std::slice::from_raw_parts(new.cast::<u8>(), 16384),
            vec![b'b'; 16384]
        );
        *old.cast::<u8>().add(17) = b'x';
        *new.cast::<u8>().add(29) = b'y';
    }
    flush_range(old as u64, 16384).unwrap();
    flush_range(new as u64, 16384).unwrap();
    assert_eq!(server.bytes.lock().unwrap()[17], b'x');
    assert_eq!(server.bytes.lock().unwrap()[29], b'a');
    assert_eq!(server.replacement.lock().unwrap()[17], b'b');
    assert_eq!(server.replacement.lock().unwrap()[29], b'y');
    assert_eq!(
        *server.requests.lock().unwrap(),
        vec![
            (1, 0),
            (14, 0),
            (15, 71),
            (1, 1),
            (14, 1),
            (15, 72),
            (15, 72),
            (16, 71),
            (16, 72),
        ]
    );

    // RELEASE and its lookup decrement wait for the final mapping lease,
    // regardless of the order in which the two generations disappear.
    fuse_client::close(new_fd.as_raw_fd());
    drop(new_fd);
    drop(new_file);
    forget(new as u64, 16384);
    assert_eq!(unsafe { libc::munmap(new, 16384) }, 0);
    drop(new_cache);
    wait(|| {
        server
            .requests
            .lock()
            .unwrap()
            .iter()
            .filter(|(op, _)| *op == 2)
            .count()
            == 1
    });
    assert_eq!(unsafe { *old.cast::<u8>().add(17) }, b'x');
    unsafe {
        *old.cast::<u8>().add(18) = b'z';
    }
    // Final retirement must write dirty pages before releasing the old FH.
    forget(old as u64, 16384);
    assert_eq!(unsafe { libc::munmap(old, 16384) }, 0);
    drop(old_cache);
    wait(|| {
        server
            .requests
            .lock()
            .unwrap()
            .iter()
            .filter(|(op, _)| *op == 2)
            .count()
            == 2
    });
    assert_eq!(server.bytes.lock().unwrap()[18], b'z');
    assert_eq!(server.replacement.lock().unwrap()[18], b'b');

    // Even the same generation cannot attach to pages from a completed
    // FORGET lifetime. No direct cache eviction is used by this test.
    server.replacement.lock().unwrap().fill(b'c');
    let (fd, file) = open();
    assert_eq!(read_cached(&file, 0, 4).unwrap(), b"cccc");
    fuse_client::close(fd.as_raw_fd());
    drop(fd);
    drop(file);
    wait(|| {
        server
            .requests
            .lock()
            .unwrap()
            .iter()
            .filter(|(op, _)| *op == 2)
            .count()
            == 3
    });
    let requests = server.requests.lock().unwrap();
    assert_eq!(
        *requests,
        vec![
            (1, 0),
            (14, 0),
            (15, 71),
            (1, 1),
            (14, 1),
            (15, 72),
            (15, 72),
            (16, 71),
            (16, 72),
            (18, 72),
            (2, 1),
            (16, 71),
            (18, 71),
            (2, 1),
            (1, 1),
            (14, 1),
            (15, 72),
            (18, 72),
            (2, 1),
        ]
    );
    let mut nlookup = 0;
    for &(opcode, value) in requests.iter() {
        if opcode == 1 {
            nlookup += 1;
        }
        if opcode == 2 {
            nlookup -= value;
        }
    }
    assert_eq!(nlookup, 0);
}
#[test]
#[ignore = "subprocess helper; invoked with its actual broker key by the SIGKILL test"]
fn sigkill_mmap_writer_helper() {
    let path = std::env::args()
        .find_map(|arg| arg.strip_prefix("fuse-child-input=").map(str::to_owned))
        .expect("actual broker key CLI argument");
    let key = SessionKey::from_transport(path.into());
    let policy = super::super::fuse::MountPolicy {
        uid: 0,
        gid: 0,
        allow_other: true,
        default_permissions: false,
        read_only: false,
    };
    let raw = super::super::fuse::open_description(
        &key,
        5,
        0,
        71,
        2,
        false,
        "f",
        "/test/f",
        0,
        &policy,
        0,
        0,
        std::process::id(),
    )
    .unwrap();
    let fd = unsafe { OwnedFd::from_raw_fd(raw) };
    let file = Arc::new(Open {
        guest: "/test/f".into(),
        route: crate::vfs::FuseRoute {
            session: key.transport().to_owned(),
            relative: "f".into(),
            uid: 0,
            gid: 0,
            allow_other: true,
            default_permissions: false,
            read_only: false,
        },
        node: 5,
        generation: 0,
        fh: 71,
        flags: 2,
        open_flags: 0,
        broker_owned: true,
        directory: false,
        offset: Mutex::new(0),
    });
    let cache = prepare(file, fd.as_raw_fd(), true, true).unwrap();
    let mapping = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            16384,
            3,
            libc::MAP_SHARED,
            cache.fd(),
            0,
        )
    };
    assert_ne!(mapping, libc::MAP_FAILED);
    note(cache, mapping as u64, 16384, 0, true).unwrap();
    unsafe {
        *(mapping as *mut u8).add(99) = b'k';
    }
    println!("AIM_FUSE_DIRTY");
    std::io::stdout().flush().unwrap();
    loop {
        std::thread::park();
    }
}
#[test]
fn actual_broker_writes_dirty_shared_inode_after_writer_sigkill_before_release() {
    use std::io::BufRead;
    use std::os::unix::process::ExitStatusExt;
    let server = Server::new();
    let mut child = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "sys::fuse_cache::tests::sigkill_mmap_writer_helper",
            "--ignored",
            "--nocapture",
        ])
        .arg(format!(
            "fuse-child-input={}",
            server.key.transport().display()
        ))
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut output = std::io::BufReader::new(child.stdout.take().unwrap());
    let mut line = String::new();
    loop {
        line.clear();
        assert!(
            output.read_line(&mut line).unwrap() > 0,
            "writer helper exited without dirty mapping"
        );
        if line.contains("AIM_FUSE_DIRTY") {
            break;
        }
    }
    assert_eq!(server.bytes.lock().unwrap()[99], b'a');
    assert_eq!(server.writes.load(Ordering::SeqCst), 0);
    assert_eq!(unsafe { libc::kill(child.id() as i32, libc::SIGKILL) }, 0);
    assert_eq!(child.wait().unwrap().signal(), Some(libc::SIGKILL));
    wait(|| server.released.load(Ordering::SeqCst));
    assert_eq!(server.bytes.lock().unwrap()[99], b'k');
    assert!(server.writes.load(Ordering::SeqCst) > 0);
}
