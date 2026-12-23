use super::*;
use std::{fs, os::unix::fs::DirBuilderExt, path::PathBuf};
/// A test's runtime directory by its canonical path, removed after
/// the test.
struct Runtime {
    path: PathBuf,
    _root: aim_paths::Scratch,
}
impl std::ops::Deref for Runtime {
    type Target = std::path::Path;
    fn deref(&self) -> &std::path::Path {
        &self.path
    }
}
impl AsRef<std::path::Path> for Runtime {
    fn as_ref(&self) -> &std::path::Path {
        &self.path
    }
}
fn runtime() -> Runtime {
    // A unique name: an earlier run with this pid may have left one.
    let root = aim_paths::Scratch::new("aim-pty-transport");
    fs::set_permissions(&root, std::os::unix::fs::PermissionsExt::from_mode(0o700)).unwrap();
    Runtime {
        path: fs::canonicalize(&root).unwrap(),
        _root: root,
    }
}
#[test]
fn mach_frame_preserves_unaligned_payload_and_rejects_nonzero_padding() {
    let receiver = Port::allocate(1).unwrap();
    assert_eq!(
        unsafe { mach_port_insert_right(task(), receiver.name, receiver.name, 20) },
        0
    );
    let destination = SendRight::adopt(receiver.name).unwrap();
    for length in [1, 2, 3, 5, 7, 268] {
        let data = vec![b'x'; length];
        send(
            destination.name(),
            0,
            false,
            &Frame {
                data: data.clone(),
                ..Default::default()
            },
            &[],
        )
        .unwrap();
        let received = receive(receiver.name, Duration::from_secs(1)).unwrap();
        assert_eq!(received.frame.data, data);
    }
    send(
        destination.name(),
        0,
        false,
        &Frame {
            data: vec![b'x'; 2],
            ..Default::default()
        },
        &[],
    )
    .unwrap();
    let mut words = [0u64; 600];
    assert_eq!(
        unsafe {
            mach_msg(
                words.as_mut_ptr().cast(),
                2 | 0x100 | 0x400 | (3 << 24),
                0,
                4800,
                receiver.name,
                1000,
                0,
            )
        },
        0
    );
    let bytes =
        unsafe { std::slice::from_raw_parts_mut(words.as_mut_ptr().cast::<u8>(), 4800) };
    assert_eq!(get(bytes, 4), 72);
    bytes[70] = 1;
    assert_eq!(
        decode(words).err().unwrap().raw_os_error(),
        Some(libc::EPROTO)
    );
}
#[test]
fn written_carrier_retires_without_stopping_server() {
    #[repr(C)]
    struct CarrierEvent {
        bits: u32,
        size: u32,
        remote: u32,
        local: u32,
        voucher: u32,
        id: i32,
        tag: u64,
        fd: i32,
        eof: u32,
    }
    let runtime = runtime();
    let actual = ProcessIdentity::running(unsafe { libc::getpid() }).unwrap();
    let name = format!("dev.aim.pty-written-carrier.{}", actual.host_pid);
    let mut server = Server::register(&name, &runtime).unwrap();
    let pair = Arc::new(Pair::allocate(&runtime).unwrap());
    let capability = server.registry.grant(pair.clone(), Side::Master).unwrap();
    let carrier = server.registry.carrier(&capability.right).unwrap();
    let retained = server.registry.carriers.values().next().unwrap();
    let mut words = [0u64; 600];
    let message = CarrierEvent {
        bits: 19,
        size: 40,
        remote: 0,
        local: server.registry.bridge_port.as_ref().unwrap().name,
        voucher: 0,
        id: 0x50545943,
        tag: retained.tag,
        fd: retained.reader.as_raw_fd(),
        eof: 0,
    };
    unsafe { words.as_mut_ptr().cast::<CarrierEvent>().write(message) };
    let header = unsafe { &*words.as_ptr().cast::<Header>() };
    assert!(server.registry.bridge_event(header, &words).unwrap());
    assert!(server.registry.carriers.is_empty());
    drop(carrier);
    drop(capability);
    drop(pair);

    let worker = std::thread::spawn(move || server.run());
    let client = Client::lookup(&name, actual).unwrap();
    let master = client.allocate(2).unwrap();
    let slave = client.open_slave(&master, 2).unwrap();
    assert_eq!(client.write(&slave, b"x").unwrap(), 1);
    let mut byte = [0];
    assert_eq!(client.read(&master, &mut byte).unwrap(), 1);
    assert_eq!(byte, *b"x");
    drop(slave);
    drop(master);
    client.shutdown().unwrap();
    worker.join().unwrap().unwrap();
    assert_eq!(fs::read_dir(&runtime).unwrap().count(), 0);
    fs::remove_dir(runtime).unwrap();
}
#[test]
fn stale_no_senders_notification_is_idempotent_and_server_accepts_next_pty() {
    let runtime = runtime();
    let actual = ProcessIdentity::running(unsafe { libc::getpid() }).unwrap();
    let name = format!("dev.aim.pty-stale-notification.{}", actual.host_pid);
    let mut server = Server::register(&name, &runtime).unwrap();
    let pair = Arc::new(Pair::allocate(&runtime).unwrap());
    let capability = server.registry.grant(pair.clone(), Side::Master).unwrap();
    let local = *server.registry.descriptions.keys().next().unwrap();
    let notification = Header {
        size: 36,
        local,
        id: 70,
        ..Default::default()
    };
    server.description_event(&notification).unwrap();
    drop(capability);
    server.description_event(&notification).unwrap();
    assert_eq!(
        server
            .description_event(&Header {
                size: 36,
                local,
                id: 71,
                ..Default::default()
            })
            .unwrap_err()
            .raw_os_error(),
        Some(libc::EPROTO)
    );
    drop(pair);

    let worker = std::thread::spawn(move || server.run());
    let client = Client::lookup(&name, actual).unwrap();
    let master = client.allocate(2).unwrap();
    let slave = client.open_slave(&master, 2).unwrap();
    assert_eq!(client.write(&slave, b"x").unwrap(), 1);
    let mut byte = [0];
    assert_eq!(client.read(&master, &mut byte).unwrap(), 1);
    assert_eq!(byte, *b"x");
    drop(slave);
    drop(master);
    client.shutdown().unwrap();
    worker.join().unwrap().unwrap();
    assert_eq!(fs::read_dir(&runtime).unwrap().count(), 0);
    fs::remove_dir(runtime).unwrap();
}
#[test]
#[ignore = "real session child of virtual_session_detach_preserves_unread_output"]
fn session_child() {
    use std::io::{BufRead, Write};
    assert!(unsafe { libc::setsid() } > 0);
    unsafe {
        libc::alarm(8);
    }
    let mut mask: libc::sigset_t = unsafe { std::mem::zeroed() };
    unsafe {
        libc::sigemptyset(&mut mask);
        libc::sigaddset(&mut mask, libc::SIGHUP);
        libc::sigaddset(&mut mask, libc::SIGCONT);
        assert_eq!(
            libc::pthread_sigmask(libc::SIG_BLOCK, &mask, std::ptr::null_mut()),
            0
        );
    }
    let mut line = String::new();
    std::io::stdin().lock().read_line(&mut line).unwrap();
    let fields = line.trim().split(',').collect::<Vec<_>>();
    let owner = ProcessIdentity {
        host_pid: fields[1].parse().unwrap(),
        start_seconds: fields[2].parse().unwrap(),
        start_microseconds: fields[3].parse().unwrap(),
    };
    let client = Client::lookup(fields[0], owner).unwrap();
    let receiver = Port::allocate(1).unwrap();
    assert_eq!(
        unsafe { mach_port_insert_right(task(), receiver.name, receiver.name, 20) },
        0
    );
    let right = SendRight::adopt(receiver.name).unwrap();
    let name = format!("dev.aim.pty-session-child.{}", std::process::id());
    crate::posix_control::register_service(&name, &right).unwrap();
    println!("SESSION_RECEIVER {name}");
    std::io::stdout().flush().unwrap();
    let mut message = receive(receiver.name, Duration::from_secs(3)).unwrap();
    assert_eq!(message.actor, owner);
    assert_eq!(message.ports.len(), 1);
    let master = message.ports.pop().unwrap();
    let slave = client.slave_from_right(&master, 2).unwrap();
    let pid = unsafe { libc::getpid() };
    assert_eq!(client.tty_session(&slave).unwrap(), (pid, pid));
    assert_eq!(
        unsafe { libc::tcgetsid(slave.capability.descriptor().as_raw_fd()) },
        -1,
        "Darwin controlling tty would revoke the keeper on exit"
    );
    client.claim_tty(&slave, false).unwrap();
    client.set_foreground(&slave, pid).unwrap();
    assert_eq!(
        client
            .set_foreground(&slave, -1)
            .unwrap_err()
            .raw_os_error(),
        Some(libc::EINVAL)
    );
    assert_eq!(client.write(&slave, &[b'x'; 268]).unwrap(), 268);
    client.detach_tty(&slave).unwrap();
    let (mut first, mut second) = (0, 0);
    assert_eq!(unsafe { libc::sigwait(&mask, &mut first) }, 0);
    assert_eq!(unsafe { libc::sigwait(&mask, &mut second) }, 0);
    assert!(
        [first, second].contains(&libc::SIGHUP) && [first, second].contains(&libc::SIGCONT)
    );
    assert_eq!(
        client.tty_session(&slave).unwrap_err().raw_os_error(),
        Some(libc::ENOTTY)
    );
    drop(slave);
    drop(master);
    println!("VIRTUAL_SESSION_CHILD_EXECUTED");
}
#[test]
fn virtual_session_detach_preserves_unread_output() {
    if super::super::tests::isolated(
        "pty_owner::transport::tests::virtual_session_detach_preserves_unread_output",
    ) {
        return;
    }
    use std::{
        io::{BufRead, BufReader, Write},
        process::{Command, Stdio},
    };
    let runtime = runtime();
    let pairs = runtime.join("pairs");
    fs::DirBuilder::new().mode(0o700).create(&pairs).unwrap();
    let table = runtime.join("identity/by-pid");
    fs::create_dir_all(&table).unwrap();
    let namespace = crate::mount_namespace::Namespace::open(&runtime, "session").unwrap();
    namespace
        .initialize(&format!("root\t/\t{}\n", pairs.display()))
        .unwrap();
    let actual = ProcessIdentity::running(unsafe { libc::getpid() }).unwrap();
    let name = format!("dev.aim.pty-session-owner.{}", actual.host_pid);
    let owner = RunningServer::start_with_credentials(&name, &pairs, &table).unwrap();
    let client = Client::lookup(&name, actual).unwrap();
    let master = client.allocate(2).unwrap();
    struct Child(std::process::Child);
    impl Drop for Child {
        fn drop(&mut self) {
            if self.0.try_wait().unwrap().is_none() {
                self.0.kill().unwrap();
            }
            self.0.wait().unwrap();
        }
    }
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args([
            "--exact",
            "pty_owner::transport::tests::session_child",
            "--ignored",
            "--nocapture",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped());
    use std::os::unix::process::CommandExt;
    // Block before exec so every libtest thread inherits the wait set,
    // with the default actions: Darwin discards a blocked signal whose
    // action is SIG_IGN (as `nohup` leaves SIGHUP).
    unsafe {
        command.pre_exec(|| {
            let mut mask: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&mut mask);
            libc::sigaddset(&mut mask, libc::SIGHUP);
            libc::sigaddset(&mut mask, libc::SIGCONT);
            if libc::sigprocmask(libc::SIG_BLOCK, &mask, std::ptr::null_mut()) < 0
                || libc::signal(libc::SIGHUP, libc::SIG_DFL) == libc::SIG_ERR
                || libc::signal(libc::SIGCONT, libc::SIG_DFL) == libc::SIG_ERR
            {
                Err(io::Error::last_os_error())
            } else {
                Ok(())
            }
        });
    }
    let mut child = Child(command.spawn().unwrap());
    let process = ProcessIdentity::running(child.0.id() as i32).unwrap();
    crate::process_namespace::register_mount_namespace(&table, process, namespace.id())
        .unwrap();
    fs::write(
        table.join(process.host_pid.to_string()),
        "uid\t2000\ncap_effective\t0x0\n",
    )
    .unwrap();
    writeln!(
        child.0.stdin.as_mut().unwrap(),
        "{name},{},{},{}",
        actual.host_pid,
        actual.start_seconds,
        actual.start_microseconds
    )
    .unwrap();
    let mut output = BufReader::new(child.0.stdout.take().unwrap());
    let mut line = String::new();
    let receiver = loop {
        line.clear();
        assert!(output.read_line(&mut line).unwrap() > 0);
        if let Some(name) = line.trim().strip_prefix("SESSION_RECEIVER ") {
            break name.to_string();
        }
    };
    let destination = crate::posix_control::Client::lookup(&receiver)
        .unwrap()
        .capability()
        .unwrap();
    send(
        destination.name(),
        0,
        false,
        &Frame::default(),
        &[master.capability.right()],
    )
    .unwrap();
    let mut marker = false;
    let mut transcript = String::new();
    loop {
        line.clear();
        if output.read_line(&mut line).unwrap() == 0 {
            break;
        }
        marker |= line.contains("VIRTUAL_SESSION_CHILD_EXECUTED");
        transcript.push_str(&line);
    }
    let status = child.0.wait().unwrap();
    assert!(status.success(), "session child {status}: {transcript}");
    assert!(marker);
    let mut notification = libc::pollfd {
        fd: master.capability.notification().unwrap().as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    assert_eq!(unsafe { libc::poll(&mut notification, 1, 2000) }, 1);
    let mut bytes = [0; 268];
    assert_eq!(client.read(&master, &mut bytes).unwrap(), 268);
    assert!(bytes.iter().all(|byte| *byte == b'x'));
    drop(master);
    owner.shutdown().unwrap();
    fs::remove_dir_all(runtime).unwrap();
}
#[test]
fn final_description_event_wakes_master_without_query_and_preserves_bytes() {
    if super::super::tests::isolated(
        "pty_owner::transport::tests::final_description_event_wakes_master_without_query_and_preserves_bytes",
    ) {
        return;
    }
    let runtime = runtime();
    let actual = ProcessIdentity::running(unsafe { libc::getpid() }).unwrap();
    let name = format!("dev.aim.pty-test.{}", actual.host_pid);
    let mut server = Server::register(&name, &runtime).unwrap();
    let worker = std::thread::spawn(move || server.run().unwrap());
    let client = Client::lookup(&name, actual).unwrap();
    let master = client.allocate(2 | 0x800).unwrap();
    assert!(!client.readiness(&master).unwrap().hangup);
    let mut name = [0i8; 128];
    assert_eq!(
        unsafe {
            libc::ioctl(
                master.capability.descriptor().as_raw_fd(),
                0x40807453u64 as libc::c_ulong,
                name.as_mut_ptr(),
            )
        },
        0
    );
    let path = unsafe { std::ffi::CStr::from_ptr(name.as_ptr()) }.to_bytes();
    let index = client.index(&master).unwrap();
    assert_eq!(client.index_of_slave(path).unwrap(), index);
    assert_eq!(client.slave_of_index(index).unwrap(), path);
    let slave = client.open_slave_index(index, 2 | 0x100 | 0x800).unwrap();
    let duplicate = slave.try_clone().unwrap();
    let bytes = [b'x'; 268];
    assert_eq!(client.write(&slave, &bytes).unwrap(), 268);
    drop(slave);
    assert!(!client.readiness(&master).unwrap().hangup);
    let pin = master.capability.try_clone().unwrap();
    let (fdtx, fdrx) = std::sync::mpsc::sync_channel(1);
    let blocked = std::thread::spawn(move || {
        let fd = pin.notification().unwrap().as_raw_fd();
        let mut poll = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        fdtx.send(()).unwrap();
        assert_eq!(unsafe { libc::poll(&mut poll, 1, 2000) }, 1);
        assert!(poll.revents & libc::POLLIN != 0);
    });
    fdrx.recv_timeout(Duration::from_secs(1)).unwrap();
    drop(duplicate);
    blocked.join().unwrap();
    // No readiness RPC occurred between the last close and the actual FD wake.
    assert_eq!(
        client.readiness(&master).unwrap(),
        Readiness {
            readable: true,
            hangup: true
        }
    );
    let mut answer = [0; 268];
    assert_eq!(client.read(&master, &mut answer).unwrap(), 268);
    assert_eq!(answer, bytes);
    assert_eq!(
        client
            .read(&master, &mut answer)
            .unwrap_err()
            .raw_os_error(),
        Some(libc::EIO)
    );
    let slave = client.open_slave(&master, 2).unwrap();
    assert!(!client.readiness(&master).unwrap().hangup);
    let mut notification = libc::pollfd {
        fd: master.capability.notification().unwrap().as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    assert_eq!(unsafe { libc::poll(&mut notification, 1, 0) }, 0);
    client.set_flags(&master, 0).unwrap();
    assert_eq!(client.flags(&master).unwrap() & 0x800, 0);
    assert_ne!(
        unsafe { libc::fcntl(master.capability.descriptor().as_raw_fd(), libc::F_GETFL) }
            & libc::O_NONBLOCK,
        0,
        "native immutable status is separate from logical flags"
    );
    drop(slave);
    drop(master);
    client.shutdown().unwrap();
    worker.join().unwrap();
    assert_eq!(fs::read_dir(&runtime).unwrap().count(), 0);
    fs::remove_dir(runtime).unwrap();
}
/// devpts numbering: each guest pair gets the lowest free index, an
/// index is handed out again only once its pair is released, and the
/// host's slave numbers are not names the guest can open.
#[test]
fn indices_are_the_guests_own_lowest_free_first() {
    if super::super::tests::isolated(
        "pty_owner::transport::tests::indices_are_the_guests_own_lowest_free_first",
    ) {
        return;
    }
    let runtime = runtime();
    let actual = ProcessIdentity::running(unsafe { libc::getpid() }).unwrap();
    let name = format!("dev.aim.pty-index-test.{}", actual.host_pid);
    let mut server = Server::register(&name, &runtime).unwrap();
    let worker = std::thread::spawn(move || server.run().unwrap());
    let client = Client::lookup(&name, actual).unwrap();
    let masters: Vec<_> = (0..3)
        .map(|_| client.allocate(2 | 0x800).unwrap())
        .collect();
    let indices: Vec<_> = masters.iter().map(|m| client.index(m).unwrap()).collect();
    assert_eq!(indices, [0, 1, 2]);
    assert_eq!(client.indices().unwrap(), [0, 1, 2]);
    let mut masters = masters.into_iter();
    let (first, second, third) = (
        masters.next().unwrap(),
        masters.next().unwrap(),
        masters.next().unwrap(),
    );
    // Released once the owner has retired its last close.
    drop(second);
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while client.indices().unwrap() != [0, 2] {
        assert!(std::time::Instant::now() < deadline, "index 1 not released");
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(
        client
            .open_slave_index(1, 2)
            .err()
            .and_then(|e| e.raw_os_error()),
        Some(libc::ENOENT)
    );
    assert_eq!(
        client
            .slave_of_index(7)
            .err()
            .and_then(|e| e.raw_os_error()),
        Some(libc::ENOENT)
    );
    assert_eq!(
        client
            .index_of_slave(b"/dev/ttys999")
            .err()
            .and_then(|e| e.raw_os_error()),
        Some(libc::ENOENT)
    );
    let reused = client.allocate(2 | 0x800).unwrap();
    assert_eq!(client.index(&reused).unwrap(), 1);
    let next = client.allocate(2 | 0x800).unwrap();
    assert_eq!(client.index(&next).unwrap(), 3);
    drop((first, third, reused, next));
    client.shutdown().unwrap();
    worker.join().unwrap();
}
#[test]
fn master_final_close_wakes_slave_without_observer_retention() {
    if super::super::tests::isolated(
        "pty_owner::transport::tests::master_final_close_wakes_slave_without_observer_retention",
    ) {
        return;
    }
    let runtime = runtime();
    let actual = ProcessIdentity::running(unsafe { libc::getpid() }).unwrap();
    let name = format!("dev.aim.pty-slave-hup.{}", actual.host_pid);
    let owner = RunningServer::start(&name, &runtime).unwrap();
    let client = Client::lookup(&name, actual).unwrap();
    let master = client.allocate(2).unwrap();
    let slave = client.open_slave(&master, 2).unwrap();
    let weak = master.capability.observe().unwrap();
    assert!(!client.readiness(&slave).unwrap().hangup);
    drop(master);
    let mut notification = libc::pollfd {
        fd: slave.capability.notification().unwrap().as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    assert_eq!(unsafe { libc::poll(&mut notification, 1, 2000) }, 1);
    assert!(weak.status.retired());
    assert!(slave.capability.status().hangup());
    let readiness = client.readiness(&slave).unwrap();
    assert!(readiness.readable && readiness.hangup);
    assert_eq!(client.read(&slave, &mut [0; 1]).unwrap(), 0);
    assert_eq!(
        client.write(&slave, b"x").unwrap_err().raw_os_error(),
        Some(libc::EIO)
    );
    drop(slave);
    drop(weak);
    owner.shutdown().unwrap();
    fs::remove_dir(runtime).unwrap();
}
#[test]
fn opaque_carrier_and_weak_observer_keep_correct_endpoint_lifetime() {
    if super::super::tests::isolated(
        "pty_owner::transport::tests::opaque_carrier_and_weak_observer_keep_correct_endpoint_lifetime",
    ) {
        return;
    }
    let runtime = runtime();
    let actual = ProcessIdentity::running(unsafe { libc::getpid() }).unwrap();
    let name = format!("dev.aim.pty-carrier.{}", actual.host_pid);
    let owner = RunningServer::start(&name, &runtime).unwrap();
    let locator = runtime.join("owner");
    owner.config.write(&locator).unwrap();
    let config = OwnerConfig::read(&locator, actual).unwrap();
    let mut foreign = actual;
    foreign.start_microseconds = foreign.start_microseconds.wrapping_add(1);
    assert_eq!(
        OwnerConfig::read(&locator, foreign)
            .unwrap_err()
            .raw_os_error(),
        Some(libc::EPERM)
    );
    let alias = runtime.join("owner-alias");
    std::os::unix::fs::symlink(&locator, &alias).unwrap();
    assert_eq!(
        OwnerConfig::read(&alias, actual)
            .unwrap_err()
            .raw_os_error(),
        Some(libc::ELOOP)
    );
    fs::remove_file(alias).unwrap();
    let client = Client::lookup(&config.endpoint, config.process).unwrap();
    let master = client.allocate(2).unwrap();
    let slave = client.open_slave(&master, 2).unwrap();
    let observer = slave.capability.observe().unwrap();
    let carrier = client.export_carrier(&slave).unwrap();
    assert_eq!(client.classify(carrier.as_fd()).unwrap(), CLASS);
    let impostor = std::fs::File::open("/dev/null").unwrap();
    assert_eq!(client.classify(impostor.as_fd()).unwrap(), 0);
    assert_eq!(client.write(&slave, &[b'x'; 268]).unwrap(), 268);
    drop(slave);
    assert!(
        !client.readiness(&master).unwrap().hangup,
        "opaque FD keeps actual native OFD alive"
    );
    let restored = client.import_carrier(carrier).unwrap();
    assert_eq!(restored.side, Side::Slave);
    assert_eq!(client.flags(&restored).unwrap() & 3, 2);
    drop(restored);
    let mut ready = libc::pollfd {
        fd: master.capability.notification().unwrap().as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    assert_eq!(unsafe { libc::poll(&mut ready, 1, 2000) }, 1);
    assert!(
        observer.status.retired(),
        "weak watch does not retain SEND right or opaque carrier"
    );
    assert!(master.capability.status().hangup());
    let mut bytes = [0; 268];
    assert_eq!(client.read(&master, &mut bytes).unwrap(), 268);
    assert!(bytes.iter().all(|byte| *byte == b'x'));
    assert_eq!(
        client.read(&master, &mut bytes).unwrap_err().raw_os_error(),
        Some(libc::EIO)
    );
    drop(observer);
    drop(master);
    owner.shutdown().unwrap();
    fs::remove_file(locator).unwrap();
    fs::remove_dir(runtime).unwrap();
}
#[test]
fn queued_capability_right_keeps_ofd_lease_until_received_and_final_drop() {
    if super::super::tests::isolated(
        "pty_owner::transport::tests::queued_capability_right_keeps_ofd_lease_until_received_and_final_drop",
    ) {
        return;
    }
    let runtime = runtime();
    let pair = Arc::new(Pair::allocate(&runtime).unwrap());
    let mut registry = Registry::new().unwrap();
    let master = registry.grant(pair.clone(), Side::Master).unwrap();
    let slave = registry.grant(pair.clone(), Side::Slave).unwrap();
    let receiver = Port::allocate(1).unwrap();
    assert_eq!(
        unsafe { mach_port_insert_right(task(), receiver.name, receiver.name, 20) },
        0
    );
    let destination = SendRight::adopt(receiver.name).unwrap();
    send(
        destination.name(),
        0,
        false,
        &Frame::default(),
        &[slave.right()],
    )
    .unwrap();
    drop(slave);
    assert_eq!(
        registry
            .receive_event(Duration::from_millis(10))
            .unwrap_err()
            .raw_os_error(),
        Some(libc::ETIMEDOUT)
    );
    assert!(!pair.master_readiness().unwrap().hangup);
    let mut message = receive(receiver.name, Duration::from_secs(1)).unwrap();
    let duplicate = message.ports[0].try_clone().unwrap();
    message.ports.clear();
    assert_eq!(
        registry
            .receive_event(Duration::from_millis(10))
            .unwrap_err()
            .raw_os_error(),
        Some(libc::ETIMEDOUT)
    );
    drop(duplicate);
    registry.receive_event(Duration::from_secs(1)).unwrap();
    assert_eq!(registry.count(), 1);
    assert!(pair.master_readiness().unwrap().hangup);
    let mut poll = libc::pollfd {
        fd: master.notification().unwrap().as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    assert_eq!(unsafe { libc::poll(&mut poll, 1, 0) }, 1);
    drop(master);
    registry.receive_event(Duration::from_secs(1)).unwrap();
    assert_eq!(registry.count(), 0);
    drop(registry);
    drop(pair);
    fs::remove_dir(runtime).unwrap();
}
#[test]
#[ignore = "owned crash child exercised by client_crash_retires_ofd_and_wakes_master"]
fn crash_client() {
    use std::io::{BufRead, Write};
    let mut line = String::new();
    std::io::stdin().lock().read_line(&mut line).unwrap();
    let fields = line.trim().split(',').collect::<Vec<_>>();
    let owner = ProcessIdentity {
        host_pid: fields[1].parse().unwrap(),
        start_seconds: fields[2].parse().unwrap(),
        start_microseconds: fields[3].parse().unwrap(),
    };
    let client = Client::lookup(fields[0], owner).unwrap();
    let name = format!("dev.aim.pty-crash-transfer.{}", std::process::id());
    let receiver = Port::allocate(1).unwrap();
    assert_eq!(
        unsafe { mach_port_insert_right(task(), receiver.name, receiver.name, 20) },
        0
    );
    let destination = SendRight::adopt(receiver.name).unwrap();
    crate::posix_control::register_service(&name, &destination).unwrap();
    println!("PTY_CAPABILITY_RECEIVER_READY");
    std::io::stdout().flush().unwrap();
    let mut message = receive(receiver.name, Duration::from_secs(2)).unwrap();
    assert_eq!(message.actor, owner);
    assert_eq!(message.ports.len(), 1);
    let master = message.ports.pop().unwrap();
    let slave = client.slave_from_right(&master, 2).unwrap();
    assert_eq!(client.write(&slave, &[b'x'; 268]).unwrap(), 268);
    println!("PTY_CRASH_CLIENT_READY");
    std::io::stdout().flush().unwrap();
    loop {
        std::thread::park();
    }
}
#[test]
fn client_crash_retires_ofd_and_wakes_master() {
    if super::super::tests::isolated(
        "pty_owner::transport::tests::client_crash_retires_ofd_and_wakes_master",
    ) {
        return;
    }
    use std::{
        io::{BufRead, Write},
        process::{Command, Stdio},
    };
    let runtime = runtime();
    let actual = ProcessIdentity::running(unsafe { libc::getpid() }).unwrap();
    let name = format!("dev.aim.pty-crash-test.{}", actual.host_pid);
    let mut server = Server::register(&name, &runtime).unwrap();
    let worker = std::thread::spawn(move || server.run().unwrap());
    let client = Client::lookup(&name, actual).unwrap();
    let master = client.allocate(2).unwrap();
    struct Child(std::process::Child);
    impl Drop for Child {
        fn drop(&mut self) {
            if self.0.try_wait().ok().flatten().is_none() {
                let _ = self.0.kill();
            }
            let _ = self.0.wait();
        }
    }
    let mut child = Child(
        Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "pty_owner::transport::tests::crash_client",
                "--ignored",
                "--nocapture",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    writeln!(
        child.0.stdin.take().unwrap(),
        "{name},{},{},{}",
        actual.host_pid,
        actual.start_seconds,
        actual.start_microseconds
    )
    .unwrap();
    let mut output = io::BufReader::new(child.0.stdout.take().unwrap());
    let mut line = String::new();
    loop {
        line.clear();
        assert!(output.read_line(&mut line).unwrap() > 0);
        if line.trim() == "PTY_CAPABILITY_RECEIVER_READY" {
            break;
        }
    }
    let destination = crate::posix_control::Client::lookup(&format!(
        "dev.aim.pty-crash-transfer.{}",
        child.0.id()
    ))
    .unwrap()
    .capability()
    .unwrap();
    send(
        destination.name(),
        0,
        false,
        &Frame::default(),
        &[master.capability.right()],
    )
    .unwrap();
    loop {
        line.clear();
        assert!(output.read_line(&mut line).unwrap() > 0);
        if line.trim() == "PTY_CRASH_CLIENT_READY" {
            break;
        }
    }
    assert!(!client.readiness(&master).unwrap().hangup);
    child.0.kill().unwrap();
    assert!(!child.0.wait().unwrap().success());
    let mut poll = libc::pollfd {
        fd: master.capability.notification().unwrap().as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    assert_eq!(
        unsafe { libc::poll(&mut poll, 1, 2000) },
        1,
        "crash must cause unsolicited HUP notification"
    );
    assert_eq!(
        client.readiness(&master).unwrap(),
        Readiness {
            readable: true,
            hangup: true
        }
    );
    let mut bytes = [0; 268];
    assert_eq!(client.read(&master, &mut bytes).unwrap(), 268);
    assert!(bytes.iter().all(|byte| *byte == b'x'));
    drop(master);
    client.shutdown().unwrap();
    worker.join().unwrap();
    fs::remove_dir(runtime).unwrap();
}
