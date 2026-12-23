use super::*;
#[test]
fn queue_pressure_waits_instead_of_returning_io_error() {
    let receive = Receive::new().unwrap();
    assert_eq!(
        unsafe { mach_port_insert_right(task(), receive.0, receive.0, 20) },
        0
    );
    let right = SendRight::adopt(receive.0).unwrap();
    let client = Client::from_right(right.try_clone().unwrap());
    let endpoint = Endpoint {
        receive,
        _send: right,
    };
    let producer = std::thread::spawn(move || -> io::Result<()> {
        let mut pending = Vec::new();
        for request in 1..=32 {
            pending.push(client.begin(Frame::new(Operation::Get, request), None)?);
        }
        for request in pending {
            assert_eq!(request.wait(Duration::from_secs(5))?.errno, 0);
        }
        Ok(())
    });
    // Exceed the old one-second send deadline with a full native queue.
    std::thread::sleep(Duration::from_millis(1200));
    let received = (|| -> io::Result<()> {
        for _ in 0..32 {
            let request = endpoint.receive(Duration::from_secs(2))?;
            request.reply.send(request.frame)?;
        }
        Ok(())
    })();
    producer.join().unwrap().unwrap();
    received.unwrap();
}
#[test]
fn close_does_not_interrupt_a_nonblocking_lock() {
    use std::os::fd::AsFd;
    let directory = crate::scratch_dir("aim-close-lock");
    let path = directory.join("file");
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(&path)
        .unwrap();
    let key = Identity::from_fd(file.as_fd()).unwrap().to_bytes();
    let worker = Arc::new(Worker {
        state: Mutex::new(State::default()),
        changed: Condvar::new(),
    });
    worker.state.lock().unwrap().files.insert(
        1,
        Arc::new(Backing {
            fd: file.into(),
            key,
            access: 2,
        }),
    );
    let mut frame = Frame::new(Operation::Set, 1);
    frame.ticket = 1;
    frame.range = Range {
        kind: 0,
        start: 0x40000002,
        len: 510,
    };
    let file = worker.reserve(frame).unwrap();
    let closing = worker.clone();
    let close = std::thread::spawn(move || closing.close(Some(key)));
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    while !worker.state.lock().unwrap().closing.contains(&key) {
        assert!(std::time::Instant::now() < deadline);
        std::thread::yield_now();
    }
    let reply = worker.run(frame, file);
    close.join().unwrap().unwrap();
    std::fs::remove_file(path).unwrap();
    std::fs::remove_dir(directory).unwrap();
    assert_eq!(
        reply.errno, 0,
        "F_SETLK read shared range must not return host errno {}",
        reply.errno
    );
}
#[test]
fn close_keeps_a_sleeping_lock_and_its_backing() {
    use std::os::fd::AsFd;
    let directory = crate::scratch_dir("aim-close-wait");
    let path = directory.join("file");
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(&path)
        .unwrap();
    let key = Identity::from_fd(file.as_fd()).unwrap().to_bytes();
    let worker = Worker {
        state: Mutex::new(State::default()),
        changed: Condvar::new(),
    };
    let mut register = Frame::new(Operation::Register, 1);
    register.key = key;
    register.access = 2;
    let ticket = worker
        .register(register, Some(SendRight::from_fd(file.as_fd()).unwrap()))
        .unwrap();
    let mut frame = Frame::new(Operation::Wait, 2);
    frame.ticket = ticket;
    frame.range = Range {
        kind: 1,
        start: 0x40000002,
        len: 510,
    };
    let backing = worker.reserve(frame).unwrap();
    worker.close(Some(key)).unwrap();
    assert!(!worker.state.lock().unwrap().active[&frame.request].cancelled);
    assert_eq!(
        worker
            .register(register, Some(SendRight::from_fd(file.as_fd()).unwrap()))
            .unwrap(),
        ticket
    );
    assert_eq!(
        worker.run(frame, backing).errno,
        0,
        "close must not manufacture EINTR for F_SETLKW"
    );
    assert!(worker.state.lock().unwrap().files.contains_key(&ticket));
    worker.close(Some(key)).unwrap();
    assert!(worker.state.lock().unwrap().files.is_empty());
    drop(file);
    std::fs::remove_dir_all(directory).unwrap();
}
#[test]
fn linux_negative_ranges_and_protocol_are_checked() {
    assert_eq!(
        normalize(1, 0, 10, -6, 0, 0).unwrap(),
        Range {
            kind: 1,
            start: 4,
            len: 6
        }
    );
    assert_eq!(normalize(0, 1, -2, 0, 10, 0).unwrap().start, 8);
    assert_eq!(
        normalize(1, 0, 1, -2, 0, 0).unwrap_err().raw_os_error(),
        Some(libc::EINVAL)
    );
    assert_eq!(
        normalize(1, 0, i64::MAX, 2, 0, 0)
            .unwrap_err()
            .raw_os_error(),
        Some(libc::EOVERFLOW)
    );
    let mut frame = Frame::new(Operation::Set, 12);
    frame.guest_pid = unsafe { libc::getpid() };
    let decoded = Frame::decode(&frame.encode()).unwrap();
    assert_eq!(decoded.request, 12);
    assert_eq!(decoded.guest_pid, frame.guest_pid);
    let mut bytes = frame.encode();
    bytes[74] = 1;
    assert!(Frame::decode(&bytes).is_err());
}
#[test]
fn kernel_audit_generation_rejects_stale_pid_messages() {
    let pid = unsafe { libc::getpid() };
    let (_, version) = process_generation(pid).unwrap();
    assert_eq!(
        authenticate_actor(pid, version).unwrap(),
        ProcessIdentity::running(pid).unwrap()
    );
    assert_eq!(
        authenticate_actor(pid, version.wrapping_add(1))
            .unwrap_err()
            .raw_os_error(),
        Some(libc::EPERM)
    );
    // mach_msg_audit_trailer_t has audit PID at40 and PID version at48;
    // these are the sender's queued kernel snapshot, not message payload.
    let mut trailer = [0u8; 52];
    put(&mut trailer, 40, pid as u32);
    put(&mut trailer, 48, version.wrapping_add(1));
    assert_eq!(
        authenticate_actor(word(&trailer, 40) as i32, word(&trailer, 48))
            .unwrap_err()
            .raw_os_error(),
        Some(libc::EPERM)
    );
}
struct Holder {
    child: Option<std::process::Child>,
    client: Client,
    pid: i32,
}
impl Holder {
    fn new() -> Self {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let name = format!(
            "com.aim.posix-proof.{}.{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        );
        let current = std::env::current_exe().unwrap();
        let directory = current.parent().unwrap();
        let directory = if directory.file_name().is_some_and(|part| part == "deps") {
            directory.parent().unwrap()
        } else {
            directory
        };
        let actor = ProcessIdentity::running(unsafe { libc::getpid() }).unwrap();
        let endpoint = Endpoint::register(&name).unwrap();
        let child = std::process::Command::new(directory.join("aim-lock-holder"))
            .args([
                "--service-name",
                &name,
                "--controller-pid",
                &actor.host_pid.to_string(),
                "--controller-seconds",
                &actor.start_seconds.to_string(),
                "--controller-microseconds",
                &actor.start_microseconds.to_string(),
            ])
            .spawn()
            .unwrap();
        let pid = child.id() as i32;
        let client = endpoint
            .accept_holder(
                ProcessIdentity::running(pid).unwrap(),
                Duration::from_secs(5),
            )
            .unwrap();
        Self {
            child: Some(child),
            client,
            pid,
        }
    }
    fn stop(mut self) {
        let reply = self
            .client
            .call(Frame::new(Operation::Exit, request()), None)
            .unwrap();
        assert_eq!(reply.errno, 0);
        assert!(self.child.take().unwrap().wait().unwrap().success());
    }
}
impl Drop for Holder {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            if child.try_wait().unwrap().is_none() {
                let _ = child.kill();
            }
            let _ = child.wait();
        }
    }
}
fn request() -> u64 {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}
#[test]
fn holder_ready_requires_the_spawned_process_and_a_command_port() {
    let name = format!("com.aim.posix-ready-test.{}", std::process::id());
    let endpoint = Endpoint::register(&name).unwrap();
    let client = Client::lookup(&name).unwrap();
    let actor = ProcessIdentity::running(std::process::id() as i32).unwrap();
    let mut stale = actor;
    stale.start_seconds -= 1;
    let timeout = Duration::from_secs(1);
    for (expected, port, errno) in [
        (stale, Some(&client.port), libc::EPERM),
        (actor, None, libc::EPROTO),
    ] {
        let _pending = client
            .begin_right(Frame::new(Operation::Attach, request()), port)
            .unwrap();
        assert_eq!(
            endpoint
                .accept_holder(expected, timeout)
                .err()
                .unwrap()
                .raw_os_error(),
            Some(errno)
        );
    }
}
#[test]
fn attach_reply_rejects_another_actual_process_as_controller() {
    let helper = Holder::new();
    let expected = ProcessIdentity::running(helper.pid).unwrap();
    let endpoint =
        Endpoint::register(&format!("com.aim.posix-wrong-reply.{}", std::process::id()))
            .unwrap();
    let client =
        Client::lookup(&format!("com.aim.posix-wrong-reply.{}", std::process::id())).unwrap();
    let request = Frame::new(Operation::Attach, request());
    let pending = client.begin(request, None).unwrap();
    let message = endpoint.receive(Duration::from_secs(1)).unwrap();
    assert_eq!(
        message.actor,
        ProcessIdentity::running(unsafe { libc::getpid() }).unwrap()
    );
    let mut response = message.frame;
    response.guest_pid = unsafe { libc::getpid() };
    message.reply.send(response).unwrap();
    assert_eq!(
        pending
            .wait_authenticated(Duration::from_secs(1), expected)
            .unwrap_err()
            .raw_os_error(),
        Some(libc::EPERM)
    );
    helper.stop();
}
fn register(holder: &Holder, file: &std::fs::File) -> u64 {
    use std::os::fd::AsFd;
    let mut frame = Frame::new(Operation::Register, request());
    frame.key = Identity::from_fd(file.as_fd()).unwrap().to_bytes();
    frame.access = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETFL) } & libc::O_ACCMODE;
    let reply = holder.client.call(frame, Some(file.as_fd())).unwrap();
    assert_eq!(reply.errno, 0, "register fileport");
    reply.ticket
}
fn set(holder: &Holder, ticket: u64, kind: i16, start: i64, len: i64) -> Frame {
    let mut frame = Frame::new(Operation::Set, request());
    frame.ticket = ticket;
    frame.range = Range { kind, start, len };
    holder.client.call(frame, None).unwrap()
}
#[test]
fn actual_holder_keeps_process_locks_across_private_pin_and_cancels_waits() {
    use std::os::fd::AsFd;
    let first = Holder::new();
    let second = Holder::new();
    let path = std::env::temp_dir().join(format!("aim-posix-holders-{}", std::process::id()));
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(&path)
        .unwrap();
    std::fs::write(&path, b"real lock owner").unwrap();
    let key = Identity::from_fd(file.as_fd()).unwrap();
    let a = register(&first, &file);
    let b = register(&second, &file);
    assert_eq!(set(&first, a, 1, 0, 8).errno, 0);
    let mut ofd = libc::flock {
        l_start: 0,
        l_len: 8,
        l_pid: 0,
        l_type: libc::F_WRLCK as i16,
        l_whence: libc::SEEK_SET as i16,
    };
    assert_eq!(unsafe { libc::fcntl(file.as_raw_fd(), 90, &mut ofd) }, -1);
    assert!(
        matches!(
            io::Error::last_os_error().raw_os_error(),
            Some(libc::EACCES) | Some(libc::EAGAIN)
        ),
        "real host OFD lock must conflict"
    );
    assert!(matches!(
        set(&second, b, 1, 0, 8).errno,
        libc::EACCES | libc::EAGAIN
    ));
    let duplicate = file.try_clone().unwrap();
    let mut byte = 0u8;
    assert_eq!(
        unsafe { libc::pread(duplicate.as_raw_fd(), (&mut byte as *mut u8).cast(), 1, 0) },
        1
    );
    assert_eq!(byte, b'r');
    drop(duplicate);
    assert!(
        matches!(set(&second, b, 1, 0, 8).errno, libc::EACCES | libc::EAGAIN),
        "private caller close must not release holder lock"
    );
    assert_eq!(register(&first, &file), a);
    assert!(
        matches!(set(&second, b, 1, 0, 8).errno, libc::EACCES | libc::EAGAIN),
        "redundant fileport must not create and close a same-inode fd"
    );
    let mut get = Frame::new(Operation::Get, request());
    get.ticket = b;
    get.range = Range {
        kind: 1,
        start: 0,
        len: 8,
    };
    let observed = second.client.call(get, None).unwrap();
    assert_eq!(observed.errno, 0);
    assert_eq!(observed.host_pid, first.pid);
    assert_eq!(
        observed.range,
        Range {
            kind: 1,
            start: 0,
            len: 8
        }
    );
    let mut wait = Frame::new(Operation::Wait, request());
    wait.ticket = b;
    wait.range = get.range;
    let pending = second.client.begin(wait, None).unwrap();
    assert_eq!(
        pending
            .wait(Duration::from_millis(30))
            .unwrap_err()
            .raw_os_error(),
        Some(libc::ETIMEDOUT)
    );
    let mut cancel = Frame::new(Operation::Cancel, request());
    cancel.ticket = wait.request;
    assert_eq!(second.client.call(cancel, None).unwrap().errno, 0);
    assert_eq!(
        pending.wait(Duration::from_secs(1)).unwrap().errno,
        libc::EINTR
    );
    assert!(matches!(
        set(&second, b, 1, 0, 8).errno,
        libc::EACCES | libc::EAGAIN
    ));
    let mut close = Frame::new(Operation::Close, request());
    close.key = key.to_bytes();
    assert_eq!(first.client.call(close, None).unwrap().errno, 0);
    assert_eq!(set(&second, b, 1, 0, 8).errno, 0);
    assert_eq!(set(&second, b, 2, 0, 0).errno, 0);
    let a = register(&first, &file);
    assert_eq!(set(&first, a, 1, 0, 8).errno, 0);
    assert_eq!(set(&second, b, 1, 8, 8).errno, 0);
    let mut waits = Frame::new(Operation::Wait, request());
    waits.ticket = a;
    waits.range = Range {
        kind: 1,
        start: 8,
        len: 8,
    };
    let pending = first.client.begin(waits, None).unwrap();
    assert_eq!(
        pending
            .wait(Duration::from_millis(30))
            .unwrap_err()
            .raw_os_error(),
        Some(libc::ETIMEDOUT)
    );
    let mut cycle = Frame::new(Operation::Wait, request());
    cycle.ticket = b;
    cycle.range = Range {
        kind: 1,
        start: 0,
        len: 8,
    };
    assert_eq!(
        second.client.call(cycle, None).unwrap().errno,
        libc::EDEADLK
    );
    assert_eq!(set(&second, b, 2, 0, 0).errno, 0);
    assert_eq!(pending.wait(Duration::from_secs(1)).unwrap().errno, 0);
    assert_eq!(set(&first, a, 2, 0, 0).errno, 0);
    assert_eq!(set(&first, a, 0, 0, 8).errno, 0);
    assert_eq!(set(&second, b, 0, 0, 8).errno, 0);
    assert!(matches!(
        set(&second, b, 1, 0, 8).errno,
        libc::EACCES | libc::EAGAIN
    ));
    drop(file);
    std::fs::remove_file(path).unwrap();
    first.stop();
    second.stop();
}
