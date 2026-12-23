use super::*;
use std::os::{fd::AsRawFd, unix::fs::DirBuilderExt};
struct GuestFd(i32);
impl Drop for GuestFd {
    fn drop(&mut self) {
        if super::super::fdtab::visible(self.0) {
            super::super::fdtab::close_owned_guest(self.0, false).unwrap();
        }
    }
}
fn publish(description: Arc<Description>) -> GuestFd {
    let _guard = super::super::fdtab::lifecycle();
    let fd = unsafe {
        libc::fcntl(
            description.descriptor().as_raw_fd(),
            libc::F_DUPFD_CLOEXEC,
            3,
        )
    };
    assert!(fd >= 0);
    super::super::fdtab::insert(fd, super::super::fdtab::Kind::Pty(description));
    super::super::fdtab::publish_guest(fd).unwrap();
    GuestFd(fd)
}
#[test]
fn exec_close_keeps_description_until_native_close_commit() {
    if super::super::fdtab::isolated_kernel_test(
        "sys::pty_owner::tests::exec_close_keeps_description_until_native_close_commit",
    ) {
        return;
    }
    let (_guard, root) = crate::vfs::test_view();
    let runtime = root.join("pty-owner-exec-close");
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&runtime)
        .unwrap();
    let runtime = std::fs::canonicalize(runtime).unwrap();
    let name = format!("dev.aim.pty-abi-exec-close.{}", std::process::id());
    let owner =
        aim_storage::pty_owner::transport::RunningServer::start(&name, &runtime).unwrap();
    let client = Arc::new(Client::lookup(&name, owner.config.process).unwrap());
    let endpoint = client.allocate(2).unwrap();
    let master = Arc::new(Description { client, endpoint });
    let slave = publish(master.open_slave(2).unwrap());
    let observed = master.clone();
    super::super::fdtab::BEFORE_EXEC_NATIVE_CLOSE.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(move || {
            let notification = observed.endpoint.capability.notification().unwrap();
            let mut event = libc::pollfd {
                fd: notification.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            assert_eq!(
                unsafe { libc::poll(&mut event, 1, 100) },
                0,
                "PTY retirement became observable before native close commit"
            );
            assert!(!observed.endpoint.capability.status().hangup());
        }))
    });
    super::super::fdtab::close_exec_batch(vec![slave.0]).unwrap();
    assert!(!super::super::fdtab::visible(slave.0));
    std::mem::forget(slave);
    let notification = master.endpoint.capability.notification().unwrap();
    let mut event = libc::pollfd {
        fd: notification.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    assert_eq!(unsafe { libc::poll(&mut event, 1, 2000) }, 1);
    assert!(master.endpoint.capability.status().hangup());
    drop(master);
    owner.shutdown().unwrap();
    std::fs::remove_dir(runtime).unwrap();
}
#[test]
fn actual_typed_dispatch_preserves_output_flags_and_final_close() {
    if super::super::fdtab::isolated_kernel_test(
        "sys::pty_owner::tests::actual_typed_dispatch_preserves_output_flags_and_final_close",
    ) {
        return;
    }
    let (_guard, root) = crate::vfs::test_view();
    let runtime = root.join("pty-owner");
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&runtime)
        .unwrap();
    let runtime = std::fs::canonicalize(runtime).unwrap();
    let name = format!("dev.aim.pty-abi.{}", std::process::id());
    let owner =
        aim_storage::pty_owner::transport::RunningServer::start(&name, &runtime).unwrap();
    let client = Arc::new(Client::lookup(&name, owner.config.process).unwrap());
    let endpoint = client.allocate(2).unwrap();
    let master_description = Arc::new(Description { client, endpoint });
    let slave_description = master_description.open_slave(2).unwrap();
    let master = publish(master_description.clone());
    let slave = publish(slave_description);
    for request in [
        0x5401, 0x5402, 0x5413, 0x5414, 0x80045430, 0x80045439, 0x40045431,
    ] {
        assert_eq!(
            super::super::fs::ioctl([master.0 as u64, request, 1, 0, 0, 0]),
            -(errno::EFAULT as i64)
        );
    }
    let input = [b'x'; 268];
    assert_eq!(
        super::super::fs::write([
            slave.0 as u64,
            input.as_ptr() as u64,
            input.len() as u64,
            0,
            0,
            0
        ]),
        268
    );
    assert_eq!(
        super::super::fs::fcntl([slave.0 as u64, 3, 0, 0, 0, 0]) & 0x800,
        0
    );
    assert_eq!(
        super::super::fs::fcntl([slave.0 as u64, 4, 0x802, 0, 0, 0]),
        0
    );
    assert_ne!(
        super::super::fs::fcntl([slave.0 as u64, 3, 0, 0, 0, 0]) & 0x800,
        0
    );
    let duplicate = super::super::fs::dup([slave.0 as u64, 0, 0, 0, 0, 0]);
    assert!(duplicate >= 0);
    let duplicate = GuestFd(duplicate as i32);
    drop(slave);
    assert!(!master_description.endpoint.capability.status().hangup());
    drop(duplicate);
    let notification = master_description
        .endpoint
        .capability
        .notification()
        .unwrap();
    let mut event = libc::pollfd {
        fd: notification.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    assert_eq!(unsafe { libc::poll(&mut event, 1, 2000) }, 1);
    assert!(master_description.endpoint.capability.status().hangup());
    let mut output = [0; 268];
    assert_eq!(
        super::super::fs::read([
            master.0 as u64,
            output.as_mut_ptr() as u64,
            output.len() as u64,
            0,
            0,
            0
        ]),
        268
    );
    assert_eq!(output, input);
    assert_eq!(
        super::super::fs::read([master.0 as u64, output.as_mut_ptr() as u64, 1, 0, 0, 0]),
        -(errno::EIO as i64)
    );
    drop(master);
    let endpoint = master_description.client.allocate(2).unwrap();
    let waiting = Arc::new(Description {
        client: master_description.client.clone(),
        endpoint,
    });
    let peer = publish(waiting.open_slave(2).unwrap());
    let waiting = publish(waiting);
    let epoll = super::super::epoll::epoll_create1([0; 6]);
    assert!(epoll >= 0);
    let epoll = GuestFd(epoll as i32);
    let event = [1u64, 0x1259];
    assert_eq!(
        super::super::epoll::epoll_ctl([
            epoll.0 as u64,
            1,
            waiting.0 as u64,
            event.as_ptr() as u64,
            0,
            0
        ]),
        0
    );
    let updated = [1u64, 0x125a];
    assert_eq!(
        super::super::epoll::epoll_ctl([
            epoll.0 as u64,
            3,
            waiting.0 as u64,
            updated.as_ptr() as u64,
            0,
            0
        ]),
        0
    );
    assert_eq!(
        super::super::epoll::epoll_ctl([epoll.0 as u64, 2, waiting.0 as u64, 0, 0, 0]),
        0
    );
    assert_eq!(
        super::super::epoll::epoll_ctl([
            epoll.0 as u64,
            1,
            waiting.0 as u64,
            updated.as_ptr() as u64,
            0,
            0
        ]),
        0
    );
    let slave_event = [1u64, 0xdead];
    assert_eq!(
        super::super::epoll::epoll_ctl([
            epoll.0 as u64,
            1,
            peer.0 as u64,
            slave_event.as_ptr() as u64,
            0,
            0
        ]),
        0
    );
    let barrier = Arc::new(std::sync::Barrier::new(2));
    let closing = barrier.clone();
    let closer = std::thread::spawn(move || {
        closing.wait();
        drop(peer);
    });
    super::super::poll::BEFORE_WAIT.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(move || {
            barrier.wait();
        }))
    });
    let mut descriptor = libc::pollfd {
        fd: waiting.0,
        events: libc::POLLIN,
        revents: 0,
    };
    let mut timeout = [2i64, 0];
    assert_eq!(
        super::super::poll::ppoll([
            &mut descriptor as *mut _ as u64,
            1,
            timeout.as_mut_ptr() as u64,
            0,
            0,
            0
        ]),
        1
    );
    assert_ne!(descriptor.revents & libc::POLLHUP, 0);
    closer.join().unwrap();
    let mut event = [0u64; 2];
    assert_eq!(
        super::super::epoll::epoll_pwait([
            epoll.0 as u64,
            event.as_mut_ptr() as u64,
            1,
            2000,
            0,
            0
        ]),
        1
    );
    assert_ne!(event[0] & 0x10, 0);
    assert_eq!(
        event[1], 0x125a,
        "modified watch must retain its data without delivering the closed slave"
    );
    drop(epoll);
    drop(waiting);
    drop(master_description);
    owner.shutdown().unwrap();
    std::fs::remove_dir(runtime).unwrap();
}

/// `tty_fasync`: a pty's O_ASYNC is its description's, and input for
/// the master signals its F_SETSIG owner with POLL_IN and the fd.
#[test]
fn o_async_master_signals_input() {
    if super::super::fdtab::isolated_kernel_test(
        "sys::pty_owner::tests::o_async_master_signals_input",
    ) {
        return;
    }
    use super::super::fs::{fcntl, ioctl, write};
    const SIGRT: i32 = 43;
    const O_ASYNC: i64 = 0o20000;
    super::super::fdtab::init();
    super::super::signal::install_host_handlers();
    let (_guard, root) = crate::vfs::test_view();
    let runtime = root.join("pty-owner-async");
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&runtime)
        .unwrap();
    let runtime = std::fs::canonicalize(runtime).unwrap();
    let name = format!("dev.aim.pty-abi-async.{}", std::process::id());
    let owner =
        aim_storage::pty_owner::transport::RunningServer::start(&name, &runtime).unwrap();
    let client = Arc::new(Client::lookup(&name, owner.config.process).unwrap());
    let endpoint = client.allocate(2).unwrap();
    let master_description = Arc::new(Description { client, endpoint });
    let slave = publish(master_description.open_slave(2).unwrap());
    let master = publish(master_description.clone());
    let pid = unsafe { libc::getpid() } as u64;
    assert_eq!(fcntl([master.0 as u64, 8, pid, 0, 0, 0]), 0);
    assert_eq!(fcntl([master.0 as u64, 10, SIGRT as u64, 0, 0, 0]), 0);
    assert_eq!(fcntl([master.0 as u64, 4, O_ASYNC as u64, 0, 0, 0]), 0);
    assert_ne!(fcntl([master.0 as u64, 3, 0, 0, 0, 0]) & O_ASYNC, 0);
    assert_eq!(
        unsafe { libc::fcntl(master.0, libc::F_GETFL) } & libc::O_ASYNC,
        0
    );
    let input = *b"x\n";
    assert_eq!(
        write([slave.0 as u64, input.as_ptr() as u64, 2, 0, 0, 0]),
        2
    );
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let info = loop {
        if let Some(info) = super::super::signal::take_process(SIGRT) {
            break info;
        }
        assert!(std::time::Instant::now() < deadline, "no POLL_IN signal");
        std::thread::sleep(std::time::Duration::from_millis(10));
    };
    assert_eq!((info.code, info.fields[0]), (1, 0x41));
    assert_eq!(info.fields[1] as i32, master.0);
    let off = 0i32;
    assert_eq!(
        ioctl([master.0 as u64, 0x5452, &off as *const i32 as u64, 0, 0, 0]),
        0
    );
    assert_eq!(fcntl([master.0 as u64, 3, 0, 0, 0, 0]) & O_ASYNC, 0);
    drop(master);
    drop(slave);
    drop(master_description);
    owner.shutdown().unwrap();
    std::fs::remove_dir(runtime).unwrap();
}
