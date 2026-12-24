use super::*;
#[test]
fn queue_pressure_waits_instead_of_returning_io_error() {
    let name = format!("com.aim.posix-pressure.{}", std::process::id());
    let endpoint = Endpoint::register(&name).unwrap();
    let client = Client::lookup(&name).unwrap();
    let actual = ProcessIdentity::running(std::process::id() as i32).unwrap();
    let producer = std::thread::spawn(move || -> io::Result<()> {
        let mut pending = Vec::new();
        for request in 1..=32 {
            pending.push(client.begin(Frame::new(Operation::Attach, request))?);
        }
        for request in pending {
            let reply = request.wait_authenticated(Duration::from_secs(5), actual)?;
            assert_eq!(reply.errno, 0);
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
fn a_signal_does_not_end_the_wait_for_a_reply() {
    extern "C" fn ignore(_: i32) {}
    let name = format!("com.aim.posix-interrupt.{}", std::process::id());
    let endpoint = Endpoint::register(&name).unwrap();
    let client = Client::lookup(&name).unwrap();
    let actual = ProcessIdentity::running(std::process::id() as i32).unwrap();
    // SAFETY: a handler that does nothing, without SA_RESTART.
    unsafe {
        let mut action: libc::sigaction = std::mem::zeroed();
        action.sa_sigaction = ignore as *const () as usize;
        assert_eq!(
            libc::sigaction(libc::SIGUSR2, &action, std::ptr::null_mut()),
            0
        );
    }
    let waiter = std::thread::spawn(move || {
        client
            .begin(Frame::new(Operation::Attach, 1))?
            .wait_authenticated(Duration::from_secs(5), actual)
    });
    let request = endpoint.receive(Duration::from_secs(2)).unwrap();
    for _ in 0..20 {
        use std::os::unix::thread::JoinHandleExt;
        std::thread::sleep(Duration::from_millis(5));
        // SAFETY: the waiter is not joined yet.
        assert_eq!(
            unsafe { libc::pthread_kill(waiter.as_pthread_t(), libc::SIGUSR2) },
            0
        );
    }
    request.reply.send(request.frame).unwrap();
    assert_eq!(waiter.join().unwrap().unwrap().errno, 0);
}
#[test]
fn protocol_is_checked() {
    let mut frame = Frame::new(Operation::ExternalAttach, 12);
    frame.errno = libc::EPERM;
    frame.guest_pid = 41;
    let decoded = Frame::decode(&frame.encode()).unwrap();
    assert_eq!(decoded.operation, Operation::ExternalAttach);
    assert_eq!(decoded.request, 12);
    assert_eq!(decoded.errno, libc::EPERM);
    assert_eq!(decoded.guest_pid, 41);
    // Its magic, its operation and its padding.
    for at in [0, 8, 12] {
        let mut bytes = frame.encode();
        bytes[at] = 9;
        assert!(Frame::decode(&bytes).is_err());
    }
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
}
#[test]
fn a_reply_of_another_process_than_the_controller_is_refused() {
    let name = format!("com.aim.posix-wrong-reply.{}", std::process::id());
    let endpoint = Endpoint::register(&name).unwrap();
    let client = Client::lookup(&name).unwrap();
    let actual = ProcessIdentity::running(std::process::id() as i32).unwrap();
    let parent = ProcessIdentity::running(unsafe { libc::getppid() }).unwrap();
    let mut earlier = actual;
    earlier.start_seconds -= 1;
    for (controller, errno) in [
        (actual, None),
        (parent, Some(libc::EPERM)),
        (earlier, Some(libc::EPERM)),
    ] {
        let pending = client.begin(Frame::new(Operation::Attach, 1)).unwrap();
        let message = endpoint.receive(Duration::from_secs(1)).unwrap();
        assert_eq!(message.actor, actual);
        message.reply.send(message.frame).unwrap();
        let reply = pending.wait_authenticated(Duration::from_secs(1), controller);
        assert_eq!(reply.err().and_then(|error| error.raw_os_error()), errno);
    }
}
