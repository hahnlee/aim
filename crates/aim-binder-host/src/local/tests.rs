use super::*;
use std::sync::mpsc;
use std::time::Duration;

const ADD: u32 = 1;
const GET: u32 = 2;
const ECHO: u32 = 3;
const WATCH: u32 = 4;
const CALLBACK: u32 = 5;

/// A context manager with `add(name, binder)` and `get(name)`.
struct Registry {
    process: Mutex<Weak<LocalProcess>>,
    names: Mutex<HashMap<String, Strong>>,
}

impl Service for Registry {
    fn descriptor(&self) -> &str {
        "test.IRegistry"
    }
    fn transact(&self, call: &mut Call<'_>) -> Reply {
        let process = self.process.lock().unwrap().upgrade().unwrap();
        let name = call.data.read_string16()?.unwrap();
        let mut reply = Parcel::new();
        match call.code {
            ADD => {
                let Some(Binder::Handle(h)) = call.data.read_binder()? else {
                    return Err(crate::parcel::BAD_VALUE);
                };
                self.names.lock().unwrap().insert(name, process.strong(h));
            }
            GET => {
                reply.write_binder(self.names.lock().unwrap().get(&name).map(|s| s.binder()))
            }
            _ => return Err(UNKNOWN_TRANSACTION),
        }
        Ok(reply)
    }
}

/// Echoes its argument with the caller's identity, and reports the
/// death of a binder it is given.
struct Echo {
    process: Mutex<Weak<LocalProcess>>,
    died: Mutex<mpsc::Sender<()>>,
    watched: Mutex<Vec<Strong>>,
}

impl Service for Echo {
    fn descriptor(&self) -> &str {
        "test.IEcho"
    }
    fn transact(&self, call: &mut Call<'_>) -> Reply {
        let mut reply = Parcel::new();
        match call.code {
            ECHO => {
                reply.write_i32(call.data.read_i32()?);
                reply.write_i32(call.sender_pid);
                reply.write_u32(call.sender_euid);
            }
            WATCH | CALLBACK => {
                let process = self.process.lock().unwrap().upgrade().unwrap();
                let Some(Binder::Handle(h)) = call.data.read_binder()? else {
                    return Err(crate::parcel::BAD_VALUE);
                };
                let strong = process.strong(h);
                if call.code == CALLBACK {
                    strong.transact(1, &Parcel::new(), false)?;
                    reply.write_i32(42);
                    return Ok(reply);
                }
                let died = self.died.lock().unwrap().clone();
                process.link_to_death(&strong, Box::new(move || died.send(()).unwrap()));
                self.watched.lock().unwrap().push(strong);
            }
            _ => return Err(UNKNOWN_TRANSACTION),
        }
        Ok(reply)
    }
}

/// Counts its calls; takes file descriptors.
struct Sink(AtomicI32);

impl Service for Sink {
    fn descriptor(&self) -> &str {
        "test.ISink"
    }
    fn transact(&self, _: &mut Call<'_>) -> Reply {
        self.0.fetch_add(1, Ordering::Relaxed);
        Ok(Parcel::new())
    }
    fn accepts_fds(&self) -> bool {
        true
    }
}

fn open(driver: &Arc<Driver>, pid: i32, uid: u32) -> Arc<LocalProcess> {
    LocalProcess::open(
        driver,
        Device::Binder,
        Credentials {
            pid,
            euid: uid,
            security_context: None,
        },
    )
}

struct FileKeeper(Arc<std::fs::File>);

impl Service for FileKeeper {
    fn descriptor(&self) -> &str {
        "test.IFileKeeper"
    }
    fn transact(&self, _: &mut Call<'_>) -> Reply {
        let _ = self.0.metadata().unwrap();
        Ok(Parcel::new())
    }
}

#[test]
fn shutdown_releases_service_files_and_does_not_close_reused_fd() {
    // Isolate the numeric FD reuse from other tests opening files.
    let result = aim_storage::inherited::stdio_only(&mut std::process::Command::new(
        std::env::current_exe().unwrap(),
    ))
    .args([
        "--exact",
        "local::tests::shutdown_file_fixture",
        "--ignored",
        "--nocapture",
    ])
    .output()
    .unwrap();
    assert!(
        result.status.success(),
        "{}{}",
        String::from_utf8_lossy(&result.stdout),
        String::from_utf8_lossy(&result.stderr)
    );
    assert!(
        String::from_utf8_lossy(&result.stdout)
            .contains("local::tests::shutdown_file_fixture ... ok")
    );
}

#[test]
#[ignore = "run by the isolated FD ownership test"]
fn shutdown_file_fixture() {
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    let path =
        std::env::temp_dir().join(format!("aim-native-binder-file-{}", std::process::id()));
    std::fs::write(&path, b"native service data").unwrap();
    let file = Arc::new(std::fs::File::open(&path).unwrap());
    let fd = file.as_raw_fd();
    let weak_file = Arc::downgrade(&file);
    let driver = Driver::new();
    let process = open(&driver, 410, 1000);
    process.add_service(Arc::new(FileKeeper(file.clone())));
    process.files.lock().unwrap().install(file);
    process.start();
    let weak_process = Arc::downgrade(&process);
    drop(process);
    assert!(unsafe { libc::fcntl(fd, libc::F_GETFD) } >= 0);
    let process = weak_process
        .upgrade()
        .expect("the looper retains its process");
    process.shutdown().unwrap();
    assert!(weak_file.upgrade().is_none());
    assert_eq!(unsafe { libc::fcntl(fd, libc::F_GETFD) }, -1);
    assert_eq!(
        std::io::Error::last_os_error().raw_os_error(),
        Some(libc::EBADF)
    );
    let replacement = std::fs::File::open(&path).unwrap();
    let reused = if replacement.as_raw_fd() == fd {
        replacement
    } else {
        let reused = unsafe { libc::fcntl(replacement.as_raw_fd(), libc::F_DUPFD_CLOEXEC, fd) };
        assert_eq!(reused, fd);
        std::fs::File::from(unsafe { OwnedFd::from_raw_fd(reused) })
    };
    process.shutdown().unwrap();
    drop(process);
    assert!(unsafe { libc::fcntl(reused.as_raw_fd(), libc::F_GETFD) } >= 0);
    drop(reused);
    std::fs::remove_file(path).unwrap();
}

struct BlockingFileCall {
    file: Arc<std::fs::File>,
    entered: mpsc::Sender<()>,
    resume: Mutex<mpsc::Receiver<()>>,
}
impl Service for BlockingFileCall {
    fn descriptor(&self) -> &str {
        "test.IBlockingFileCall"
    }
    fn transact(&self, call: &mut Call<'_>) -> Reply {
        self.entered.send(()).unwrap();
        self.resume.lock().unwrap().recv().unwrap();
        assert_eq!(call.data.read_i32(), Ok(1266));
        assert!(self.file.metadata().is_ok());
        Ok(Parcel::new())
    }
}

#[test]
fn shutdown_waits_for_inflight_calls_before_releasing_buffers_and_files() {
    let path =
        std::env::temp_dir().join(format!("aim-native-binder-call-{}", std::process::id()));
    std::fs::write(&path, b"inflight data").unwrap();
    let file = Arc::new(std::fs::File::open(&path).unwrap());
    let weak_file = Arc::downgrade(&file);
    let driver = Driver::new();
    let manager = start_registry(&driver);
    let server = open(&driver, 411, 1000);
    let client = open(&driver, 412, 2000);
    let (entered, waiting) = mpsc::channel();
    let (resume, resumed) = mpsc::channel();
    let service = server.add_service(Arc::new(BlockingFileCall {
        file,
        entered,
        resume: Mutex::new(resumed),
    }));
    server.start();
    let handle = publish(&server, &client, "inflight", service);
    let caller = std::thread::spawn(move || {
        let mut request = Parcel::new();
        request.write_i32(1266);
        let _ = handle.transact(1, &request, false);
    });
    waiting.recv_timeout(Duration::from_secs(5)).unwrap();
    let owner = server.clone();
    let shutdown = std::thread::spawn(move || owner.shutdown());
    while !server.stopping.load(Ordering::Acquire) {
        std::thread::yield_now();
    }
    let owner = server.clone();
    let concurrent = std::thread::spawn(move || owner.shutdown());
    assert!(!shutdown.is_finished());
    assert!(!concurrent.is_finished());
    assert!(weak_file.upgrade().is_some());
    resume.send(()).unwrap();
    shutdown.join().unwrap().unwrap();
    concurrent.join().unwrap().unwrap();
    caller.join().unwrap();
    assert!(weak_file.upgrade().is_none());
    client.shutdown().unwrap();
    manager.shutdown().unwrap();
    std::fs::remove_file(path).unwrap();
}

struct SelfShutdown(Weak<LocalProcess>);
impl Service for SelfShutdown {
    fn descriptor(&self) -> &str {
        "test.ISelfShutdown"
    }
    fn transact(&self, _: &mut Call<'_>) -> Reply {
        let error = self.0.upgrade().unwrap().shutdown().unwrap_err();
        let mut reply = Parcel::new();
        reply.write_i32(error.raw_os_error().unwrap());
        Ok(reply)
    }
}

#[test]
fn shutdown_from_own_worker_returns_deadlock_error() {
    let driver = Driver::new();
    let manager = start_registry(&driver);
    let server = open(&driver, 413, 1000);
    let client = open(&driver, 414, 2000);
    let service = server.add_service(Arc::new(SelfShutdown(Arc::downgrade(&server))));
    let local = server
        .local_service(match service {
            Binder::Local(ptr) => ptr,
            _ => unreachable!(),
        })
        .unwrap();
    server.start();
    let handle = publish(&server, &client, "self-stop", service);
    let reply = handle.transact(1, &Parcel::new(), false).unwrap();
    assert_eq!(reply.reader().read_i32(), Ok(libc::EDEADLK));
    server.shutdown().unwrap();
    client.shutdown().unwrap();
    manager.shutdown().unwrap();
    assert_eq!(
        local
            .transact(PING_TRANSACTION, &Parcel::new(), false)
            .err(),
        Some(DEAD_OBJECT)
    );
    // A received reply still owns its mapped bytes after process retirement.
    assert_eq!(reply.reader().read_i32(), Ok(libc::EDEADLK));
}

fn name(n: &str) -> Parcel {
    let mut p = Parcel::new();
    p.write_string16(Some(n));
    p
}

/// Starts a context manager serving a [`Registry`].
fn start_registry(driver: &Arc<Driver>) -> Arc<LocalProcess> {
    let manager = open(driver, 100, 1000);
    let registry = Arc::new(Registry {
        process: Mutex::new(Arc::downgrade(&manager)),
        names: Mutex::new(HashMap::new()),
    });
    let Binder::Local(ptr) = manager.add_service(registry) else {
        unreachable!()
    };
    let mut object = FlatBinderObject {
        kind: BINDER_TYPE_BINDER,
        flags: 0,
        binder: ptr,
        cookie: ptr,
    }
    .encode();
    manager
        .ioctl(manager.tid(), BINDER_SET_CONTEXT_MGR_EXT, &mut object)
        .unwrap();
    manager.start();
    manager
}

/// Registers `binder` of `server` as `n` and looks it up in `client`.
fn publish(server: &LocalProcess, client: &LocalProcess, n: &str, binder: Binder) -> Strong {
    let mut add = name(n);
    add.write_binder(Some(binder));
    server.transact(0, ADD, &add, false).unwrap();
    let reply = client.transact(0, GET, &name(n), false).unwrap();
    let Some(Binder::Handle(h)) = reply.reader().read_binder().unwrap() else {
        panic!("no {n} binder");
    };
    client.strong(h)
}

#[test]
fn native_namespace_init_identity_is_reported_on_real_driver_calls() {
    struct CallerIdentity;
    impl Service for CallerIdentity {
        fn descriptor(&self) -> &str {
            "test.INamespaceCallerIdentity"
        }
        fn transact(&self, call: &mut Call<'_>) -> Reply {
            let mut reply = Parcel::new();
            reply.write_i32(call.sender_pid);
            reply.write_u32(call.sender_euid);
            Ok(reply)
        }
    }
    let driver = Driver::new();
    let _manager = start_registry(&driver);
    let actual_host = unsafe { libc::getpid() };
    assert_ne!(actual_host, 1);
    let init = open(&driver, 1, 1000);
    init.start();
    let guest = open(&driver, 97001, 10123);
    guest.start();
    let guest_node = guest.add_service(Arc::new(CallerIdentity));
    let target = publish(&guest, &init, "namespace-init-call-target", guest_node);
    let reply = target.transact(1, &Parcel::new(), false).unwrap();
    let mut reader = reply.reader();
    assert_eq!(reader.read_i32(), Ok(1));
    assert_eq!(reader.read_u32(), Ok(1000));
    assert_eq!(reader.remaining(), 0);
    let init_node = init.add_service(Arc::new(CallerIdentity));
    let remote = publish(&init, &guest, "namespace-init-debug-owner", init_node);
    let reply = remote
        .transact(DEBUG_PID_TRANSACTION, &Parcel::new(), false)
        .unwrap();
    assert_eq!(reply.reader().read_i32(), Ok(1));
    assert_eq!(
        unsafe { libc::getpid() },
        actual_host,
        "guest credential must not alter actual host process identity"
    );
    let port = crate::mach::new_port(true).unwrap();
    let receiver = std::thread::spawn(move || {
        let mut buffer = crate::mach::Buffer::default();
        let request = crate::mach::receive(&mut buffer, port).unwrap();
        assert_eq!(
            request.pid, actual_host,
            "Mach audit identity must remain the actual host process"
        );
        assert_eq!(request.data, 1i32.to_le_bytes());
        crate::mach::reply(
            &mut buffer,
            request.reply,
            &crate::mach::Msg {
                id: 78,
                ports: Vec::new(),
                data: request.pid.to_le_bytes().to_vec(),
            },
        );
        crate::mach::drop_own_send(port);
        crate::mach::destroy_receive(port);
    });
    let reply_port = crate::mach::new_port(false).unwrap();
    let mut buffer = crate::mach::Buffer::default();
    let reply = crate::mach::call(
        &mut buffer,
        port,
        reply_port,
        &crate::mach::Msg {
            id: 77,
            ports: Vec::new(),
            data: 1i32.to_le_bytes().to_vec(),
        },
    )
    .unwrap();
    assert_eq!(reply.data, actual_host.to_le_bytes());
    crate::mach::destroy_receive(reply_port);
    receiver.join().unwrap();
}

#[test]
fn debug_pid_intrinsic_returns_actual_node_owner_on_local_and_remote_calls() {
    let driver = Driver::new();
    let _manager = start_registry(&driver);
    let owner = open(&driver, 231, 1000);
    let sink = Arc::new(Sink(AtomicI32::new(0)));
    let binder = owner.add_service(sink.clone());
    let Binder::Local(ptr) = binder else {
        unreachable!()
    };
    let local = owner.local_service(ptr).unwrap();
    {
        let _caller = CallingIdentity::enter(982, 10123);
        let response = local
            .transact(DEBUG_PID_TRANSACTION, &Parcel::new(), false)
            .unwrap();
        let mut reader = response.reader();
        assert_eq!(reader.read_i32(), Ok(231));
        assert_eq!(reader.remaining(), 0);
    }
    owner.start();
    let caller = open(&driver, 982, 10123);
    let remote = publish(&owner, &caller, "debug-pid-owner", binder);
    let response = remote
        .transact(DEBUG_PID_TRANSACTION, &Parcel::new(), false)
        .unwrap();
    let mut reader = response.reader();
    assert_eq!(reader.read_i32(), Ok(231));
    assert_eq!(reader.remaining(), 0);
    assert_eq!(sink.0.load(Ordering::Relaxed), 0);
}

/// Every binder takes a dump's output descriptor (`Binder.onTransact`);
/// a service's other calls still refuse descriptors it does not take.
#[test]
fn a_dump_reaches_a_service_that_takes_no_descriptors() {
    struct Counter(AtomicI32);
    impl Service for Counter {
        fn descriptor(&self) -> &str {
            "test.ICounter"
        }
        fn transact(&self, _: &mut Call<'_>) -> Reply {
            self.0.fetch_add(1, Ordering::Relaxed);
            Ok(Parcel::new())
        }
    }
    let driver = Driver::new();
    let process = open(&driver, 412, 1000);
    let counter = Arc::new(Counter(AtomicI32::new(0)));
    let Binder::Local(ptr) = process.add_service(counter.clone()) else {
        unreachable!()
    };
    let local = process.local_service(ptr).unwrap();
    let with_fd = || {
        let mut data = Parcel::new();
        data.write_file(Arc::new(std::fs::File::open("/dev/null").unwrap()));
        data
    };
    assert!(local.transact(DUMP_TRANSACTION, &with_fd(), false).is_ok());
    assert_eq!(counter.0.load(Ordering::Relaxed), 1);
    assert_eq!(
        local.transact(1, &with_fd(), false).err(),
        Some(FAILED_TRANSACTION)
    );
    assert_eq!(counter.0.load(Ordering::Relaxed), 1);
}

#[test]
fn local_objects_preserve_identity_and_file_lifetimes() {
    struct Echo(Weak<LocalProcess>);
    impl Service for Echo {
        fn descriptor(&self) -> &str {
            "local.echo"
        }
        fn accepts_fds(&self) -> bool {
            true
        }
        fn transact(&self, call: &mut Call<'_>) -> Reply {
            call.data.enforce_interface(self.descriptor())?;
            let mut reply = Parcel::new();
            reply.write_i32(call.sender_pid);
            reply.write_i32(call.sender_euid as i32);
            if call.code == 1 {
                let fd = call.data.read_fd()?;
                reply.write_file(self.0.upgrade().unwrap().file(fd).unwrap());
                reply.write_i32(fd as i32);
            } else if call.code != 0 {
                return Err(UNKNOWN_TRANSACTION);
            }
            Ok(reply)
        }
    }
    let driver = Driver::new();
    let process = open(&driver, 991, 1000);
    let Binder::Local(ptr) = process.add_service(Arc::new(Echo(Arc::downgrade(&process))))
    else {
        unreachable!()
    };
    let service = process.local_service(ptr).unwrap();
    assert!(process.local_service(ptr + 1).is_none());
    let mut request = Parcel::new();
    request.write_interface_token("local.echo");
    let reply = service.transact(0, &request, false).unwrap();
    let mut reader = reply.reader();
    assert_eq!(reader.read_i32().unwrap(), 991);
    assert_eq!(reader.read_i32().unwrap(), 1000);
    {
        let _identity = CallingIdentity::enter(992, 19001);
        let reply = service.transact(0, &request, false).unwrap();
        let mut reader = reply.reader();
        assert_eq!(reader.read_i32().unwrap(), 992);
        assert_eq!(reader.read_i32().unwrap(), 19001);
        // `clearCallingIdentity`: the process itself calls until the
        // guard drops.
        {
            let _system = clear_calling_identity();
            let reply = service.transact(0, &request, false).unwrap();
            let mut reader = reply.reader();
            assert_eq!(reader.read_i32().unwrap(), 991);
            assert_eq!(reader.read_i32().unwrap(), 1000);
        }
        assert_eq!(CALLER.get(), Some((992, 19001)));
    }
    assert!(CALLER.get().is_none());
    assert_eq!(
        service.transact(999, &request, false).err(),
        Some(UNKNOWN_TRANSACTION)
    );
    let wrong = Parcel::new();
    assert!(service.transact(0, &wrong, false).is_err());
    assert_eq!(
        service
            .transact(0, &request, true)
            .unwrap()
            .reader()
            .remaining(),
        0
    );
    let file: File = Arc::new(String::from("retained file"));
    request.write_file(file.clone());
    let reply = service.transact(1, &request, false).unwrap();
    let mut reader = reply.reader();
    reader.read_i32().unwrap();
    reader.read_i32().unwrap();
    let reply_fd = reader.read_fd().unwrap();
    let call_fd = reader.read_i32().unwrap() as u32;
    assert!(process.file(call_fd).is_none());
    assert!(Arc::ptr_eq(&process.file(reply_fd).unwrap(), &file));
    let retained = process.file(reply_fd).unwrap();
    drop(reply);
    assert!(process.file(reply_fd).is_none());
    assert!(Arc::ptr_eq(&retained, &file));
}

#[test]
fn serves_calls_references_and_deaths() {
    let driver = Driver::new();
    let _manager = start_registry(&driver);

    let server = open(&driver, 200, 1000);
    let (died, deaths) = mpsc::channel();
    let echo = server.add_service(Arc::new(Echo {
        process: Mutex::new(Arc::downgrade(&server)),
        died: Mutex::new(died),
        watched: Mutex::new(Vec::new()),
    }));
    server.start();
    let client = open(&driver, 300, 10123);
    let echo = publish(&server, &client, "echo", echo);
    let mut arg = Parcel::new();
    arg.write_i32(42);
    let reply = echo.transact(ECHO, &arg, false).unwrap();
    let mut r = reply.reader();
    assert_eq!(
        (r.read_i32(), r.read_i32(), r.read_u32()),
        (Ok(42), Ok(300), Ok(10123))
    );
    drop(reply);
    assert_eq!(
        client.transact(0, 99, &name("x"), false).err(),
        Some(UNKNOWN_TRANSACTION)
    );

    // The client has no looper. Its wait for the outer reply must
    // dispatch the callback and consume its completion first.
    let callback = Arc::new(Sink(AtomicI32::new(0)));
    let mut request = Parcel::new();
    request.write_binder(Some(client.add_service(callback.clone())));
    let reply = echo.transact(CALLBACK, &request, false).unwrap();
    assert_eq!(reply.reader().read_i32(), Ok(42));
    assert_eq!(callback.0.load(Ordering::Relaxed), 1);
    drop(reply);

    // A call with a file descriptor: refused by a service that takes
    // none, closed after the call by one that does.
    let sink = Arc::new(Sink(AtomicI32::new(0)));
    let sink_binder = server.add_service(sink.clone());
    let sink_handle = publish(&server, &client, "sink", sink_binder);
    let file: File = Arc::new(());
    let fd = Local {
        files: &client.files,
    }
    .install_file(file)
    .unwrap();
    let mut object = [0u8; FD_OBJECT_SIZE];
    object[..4].copy_from_slice(&BINDER_TYPE_FD.to_le_bytes());
    object[8..12].copy_from_slice(&fd.to_le_bytes());
    let mut with_fd = Parcel::new();
    with_fd.write_raw(&object, &[0]);
    assert_eq!(
        echo.transact(ECHO, &with_fd, false).err(),
        Some(FAILED_TRANSACTION)
    );
    sink_handle.transact(1, &with_fd, false).unwrap();
    assert_eq!(sink.0.load(Ordering::Relaxed), 1);
    assert!(server.files.lock().unwrap().files.is_empty());
    // A parcel's own file gets an fd for the send only.
    client.close(vec![fd]);
    let mut with_file = Parcel::new();
    with_file.write_file(Arc::new(()));
    sink_handle.transact(1, &with_file, false).unwrap();
    assert_eq!(sink.0.load(Ordering::Relaxed), 2);
    assert!(client.files.lock().unwrap().files.is_empty());

    // A node of the client, watched by the server, dies with it.
    let listener = client.add_service(Arc::new(Registry {
        process: Mutex::new(Weak::new()),
        names: Mutex::new(HashMap::new()),
    }));
    let mut watch = Parcel::new();
    watch.write_binder(Some(listener));
    echo.transact(WATCH, &watch, false).unwrap();
    driver.release(client.handle);
    deaths.recv_timeout(Duration::from_secs(5)).unwrap();
}

/// Hands out a callback node of its process with each call.
struct Gives {
    process: Mutex<Weak<LocalProcess>>,
    given: Mutex<Vec<u64>>,
}

impl Service for Gives {
    fn descriptor(&self) -> &str {
        "test.IGives"
    }
    fn transact(&self, _: &mut Call<'_>) -> Reply {
        let process = self.process.lock().unwrap().upgrade().unwrap();
        let callback = process.add_callback(Arc::new(Sink(AtomicI32::new(0))));
        let Binder::Local(ptr) = callback else {
            unreachable!()
        };
        self.given.lock().unwrap().push(ptr);
        let mut reply = Parcel::new();
        reply.write_binder(Some(callback));
        Ok(reply)
    }
}

/// A callback node never sent goes when dropped; a service stays.
#[test]
fn an_unsent_callback_node_goes_when_dropped() {
    let driver = Driver::new();
    let process = open(&driver, 211, 1000);
    let callback = process.add_callback(Arc::new(Sink(AtomicI32::new(0))));
    let service = process.add_service(Arc::new(Sink(AtomicI32::new(0))));
    process.drop_callback(callback);
    process.drop_callback(service);
    let (Binder::Local(callback), Binder::Local(service)) = (callback, service) else {
        unreachable!()
    };
    assert!(process.local_service(callback).is_none());
    assert!(process.local_service(service).is_some());
}

/// A callback node goes when the last process holding it lets it go; a
/// service stays.
#[test]
fn a_callback_node_goes_with_its_last_reference() {
    let driver = Driver::new();
    let _manager = start_registry(&driver);
    let server = open(&driver, 210, 1000);
    let gives = Arc::new(Gives {
        process: Mutex::new(Arc::downgrade(&server)),
        given: Mutex::new(Vec::new()),
    });
    let binder = server.add_service(gives.clone());
    server.start();
    let client = open(&driver, 310, 10124);
    let gives_handle = publish(&server, &client, "gives", binder);
    let reply = gives_handle.transact(0, &Parcel::new(), false).unwrap();
    let Some(Binder::Handle(h)) = reply.reader().read_binder().unwrap() else {
        panic!("no callback binder");
    };
    let callback = client.strong(h);
    drop(reply);
    let ptr = gives.given.lock().unwrap()[0];
    // Held by the client: still served.
    callback.transact(1, &Parcel::new(), false).unwrap();
    assert!(server.local_service(ptr).is_some());
    drop(callback);
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while server.local_service(ptr).is_some() {
        assert!(std::time::Instant::now() < deadline, "callback node kept");
        std::thread::sleep(Duration::from_millis(5));
    }
    let Binder::Local(service) = binder else {
        unreachable!()
    };
    assert!(server.local_service(service).is_some());
}

#[test]
fn retained_binders_and_replies_drop_after_thread_state() {
    struct Retained(RefCell<Option<(Strong, Received)>>);
    impl Drop for Retained {
        fn drop(&mut self) {
            assert!(THREAD.try_with(|_| ()).is_err());
        }
    }
    thread_local! {
        static RETAINED: Retained = const { Retained(RefCell::new(None)) };
    }

    let driver = Driver::new();
    let manager = start_registry(&driver);
    let server = open(&driver, 210, 1000);
    let gives = Arc::new(Gives {
        process: Mutex::new(Arc::downgrade(&server)),
        given: Mutex::new(Vec::new()),
    });
    let binder = server.add_service(gives.clone());
    server.start();
    let client = open(&driver, 310, 10124);
    let remote = publish(&server, &client, "tls-gives", binder);
    let caller = client.clone();
    std::thread::Builder::new()
        .name("binder-local".into())
        .spawn(move || {
            // TLS destructors run in reverse initialization order.
            RETAINED.with(|_| ());
            caller.tid();
            let reply = remote.transact(0, &Parcel::new(), false).unwrap();
            let Some(Binder::Handle(h)) = reply.reader().read_binder().unwrap() else {
                panic!("no callback binder");
            };
            let callback = caller.strong(h);
            RETAINED.with(|r| *r.0.borrow_mut() = Some((callback, reply)));
        })
        .unwrap()
        .join()
        .unwrap();
    let ptr = gives.given.lock().unwrap()[0];
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while server.local_service(ptr).is_some() {
        assert!(std::time::Instant::now() < deadline, "callback node kept");
        std::thread::sleep(Duration::from_millis(5));
    }
    client.shutdown().unwrap();
    server.shutdown().unwrap();
    manager.shutdown().unwrap();
}

/// Releases its own process while it serves a call, as a process that
/// dies mid-call.
struct Dies {
    driver: Arc<Driver>,
    process: Mutex<Weak<LocalProcess>>,
}

impl Service for Dies {
    fn descriptor(&self) -> &str {
        "test.IDies"
    }
    fn transact(&self, _: &mut Call<'_>) -> Reply {
        let process = self.process.lock().unwrap().upgrade().unwrap();
        self.driver.release(process.handle);
        Ok(Parcel::new())
    }
}

/// A call whose target dies after its completion fails with
/// DEAD_OBJECT, and the thread's next one-way call still goes out
/// (`waitForResponse` drops a synchronous call's own completion).
#[test]
fn a_failed_call_leaves_the_next_oneway_call_intact() {
    let driver = Driver::new();
    let _manager = start_registry(&driver);
    let client = open(&driver, 300, 10123);

    let doomed = open(&driver, 200, 1000);
    let dies = doomed.add_service(Arc::new(Dies {
        driver: driver.clone(),
        process: Mutex::new(Arc::downgrade(&doomed)),
    }));
    doomed.start();
    let dies = publish(&doomed, &client, "dies", dies);

    let server = open(&driver, 400, 1000);
    let sink = Arc::new(Sink(AtomicI32::new(0)));
    let sink_binder = server.add_service(sink.clone());
    server.start();
    let sink_handle = publish(&server, &client, "sink", sink_binder);

    assert_eq!(
        dies.transact(1, &Parcel::new(), false).err(),
        Some(DEAD_OBJECT)
    );
    sink_handle.transact(1, &Parcel::new(), true).unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while sink.0.load(Ordering::Relaxed) == 0 {
        assert!(
            std::time::Instant::now() < deadline,
            "the one-way call was lost"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Notes op 1 for its caller when it collects for it.
struct Noting;

impl Service for Noting {
    fn descriptor(&self) -> &str {
        "test.INoting"
    }
    fn transact(&self, call: &mut Call<'_>) -> Reply {
        if crate::appops::collecting_uid() == Some(call.sender_euid) {
            crate::appops::collect_sync(1, None);
        }
        let mut reply = Parcel::new();
        reply.write_no_exception();
        Ok(reply)
    }
}

#[test]
fn noted_ops_go_back_to_a_caller_that_collects() {
    let driver = Driver::new();
    let server = open(&driver, 100, 1000);
    let Binder::Local(ptr) = server.add_service(Arc::new(Noting)) else {
        unreachable!()
    };
    let mut object = FlatBinderObject {
        kind: BINDER_TYPE_BINDER,
        flags: 0,
        binder: ptr,
        cookie: ptr,
    }
    .encode();
    server
        .ioctl(server.tid(), BINDER_SET_CONTEXT_MGR_EXT, &mut object)
        .unwrap();
    server.start();
    let client = open(&driver, 300, 10123);
    // As BinderProxy.transact sends a call when listening for its ops.
    let call = |flags: u32| {
        let tr = TransactionData {
            target: 0,
            cookie: 0,
            code: 1,
            flags,
            sender_pid: 0,
            sender_euid: 0,
            data_size: 0,
            offsets_size: 0,
            buffer: 0,
            offsets: 0,
        };
        let mut out = Commands::default();
        out.u32(BC_TRANSACTION).bytes(&tr.encode());
        let tr = client.wait(&mut out.0, Until::Reply).unwrap().unwrap();
        let received = Received {
            process: client.arc(),
            buffer: tr.buffer,
            // SAFETY: the reply, in the receive buffer until dropped.
            data: unsafe {
                std::slice::from_raw_parts(tr.buffer as *const u8, tr.data_size as usize).into()
            },
            objects: Vec::new(),
            owned_fds: Vec::new(),
            _keepers: Default::default(),
        };
        received.data.to_vec()
    };
    let collected = call(TF_ACCEPT_FDS | crate::appops::FLAG_COLLECT_NOTED_APP_OPS);
    let mut r = Reader::new(&collected, &[]);
    assert_eq!(r.read_i32(), Ok(-127));
    assert_eq!(r.read_i32(), Ok(36));
    assert_eq!(r.read_i32(), Ok(1));
    assert_eq!(r.read_string16(), Ok(None));
    assert_eq!(r.read_i64(), Ok(1 << 1));
    let mut r = Reader::new(&collected, &[]);
    assert_eq!(r.read_exception(), Ok(Ok(())));
    assert_eq!(call(TF_ACCEPT_FDS), 0i32.to_le_bytes());
}
