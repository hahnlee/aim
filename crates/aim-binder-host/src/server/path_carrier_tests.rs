use super::retained::regular_file_from_fd;
use super::worker::Gathered;
use super::*;
use std::{
    ffi::CString,
    os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd},
};
struct FiniteScmService {
    port: Port,
    thread: Option<std::thread::JoinHandle<()>>,
}
impl FiniteScmService {
    fn join(&mut self) {
        self.thread.take().unwrap().join().unwrap();
    }
}
impl Drop for FiniteScmService {
    fn drop(&mut self) {
        mach::destroy_receive(self.port);
        mach::release_send(self.port);
        if let Some(thread) = self.thread.take() {
            if thread.join().is_err() {
                eprintln!("SCM fixture service unwound");
            }
        }
    }
}
#[test]
fn binder_socket_authority_retains_actual_backing_and_rejects_foreign_receipts() {
    const MARKER: &str = "BINDER_SOCKET_AUTHORITY_EXECUTED";
    if crate::socket_scm::tests::isolated_exec_fixture(
        "server::path_carrier_tests::binder_socket_authority_retains_actual_backing_and_rejects_foreign_receipts",
        MARKER,
    ) {
        return;
    }
    let service = crate::socket_scm::Service::start().unwrap();
    use std::os::unix::ffi::OsStrExt;
    let channel = std::os::unix::net::UnixStream::connect(std::path::Path::new(
        std::ffi::OsStr::from_bytes(&service.endpoint().path),
    ))
    .unwrap();
    let queue = aim_storage::socket_queue_root::SocketQueueRoot::new(channel.as_fd()).unwrap();
    crate::socket_scm::authenticate(channel.as_raw_fd(), service.endpoint()).unwrap();
    let (backing, peer) = std::os::unix::net::UnixStream::pair().unwrap();
    let receipt = aim_storage::socket_inode::Receipt::mint(backing.as_raw_fd()).unwrap();
    crate::socket_scm::request_create(channel.as_raw_fd(), backing.as_raw_fd(), receipt).unwrap();
    let carrier = crate::socket_scm::tests::receive_ready(channel.as_raw_fd())
        .unwrap()
        .descriptor
        .unwrap();
    let port = mach::fd_to_port(backing.as_raw_fd()).unwrap();
    let mut io: Ioctl = Ioctl {
        fds: vec![8],
        file_classes: vec![crate::socket_scm::CLASS],
        regular: vec![None],
        sockets: vec![Some(receipt)],
        ..Default::default()
    };
    assert!(valid_exported_files(&io, &[port]));
    io.sockets[0].as_mut().unwrap().generation[0] ^= 1;
    assert!(!valid_exported_files(&io, &[port]));
    io.sockets[0] = Some(receipt);
    let foreign = mach::fd_to_port(peer.as_raw_fd()).unwrap();
    assert!(!valid_exported_files(&io, &[foreign]));
    mach::release_send(foreign);
    io.sockets[0] = None;
    assert!(!valid_exported_files(&io, &[port]));
    io.sockets[0] = Some(receipt);
    io.file_classes[0] = 0;
    assert!(!valid_exported_files(&io, &[port]));
    mach::release_send(port);
    let file = file_from_fd(carrier.as_fd()).unwrap();
    assert_eq!(file_class(&file), Some(crate::socket_scm::CLASS));
    let queued = file.clone();
    drop(file);
    drop(backing);
    drop(carrier);
    crate::socket_scm::request_drain(channel.as_raw_fd()).unwrap();
    drop(crate::socket_scm::tests::receive_ready(channel.as_raw_fd()).unwrap());
    let received = file_fd(&queued).unwrap();
    receipt.validate(received.as_raw_fd()).unwrap();
    assert_eq!(queued.downcast_ref::<FilePort>().unwrap().3, Some(receipt));
    let mut duplicate = received.try_clone().unwrap();
    drop(queued);
    drop(received);
    use std::io::{Read, Write};
    let mut peer = peer;
    peer.write_all(b"queued payload").unwrap();
    let mut bytes = [0; 14];
    duplicate.read_exact(&mut bytes).unwrap();
    assert_eq!(&bytes, b"queued payload");
    let mut byte = 0u8;
    assert_eq!(
        unsafe {
            libc::recv(
                peer.as_raw_fd(),
                (&mut byte as *mut u8).cast(),
                1,
                libc::MSG_DONTWAIT,
            )
        },
        -1
    );
    drop(duplicate);
    assert_eq!(
        unsafe {
            libc::recv(
                peer.as_raw_fd(),
                (&mut byte as *mut u8).cast(),
                1,
                libc::MSG_DONTWAIT,
            )
        },
        0,
        "last B/fileport reference releases peer EOF"
    );
    queue.prepare_last_close(channel.as_fd()).unwrap();
    drop(channel);
    drop(queue);
    drop(service);
    println!("{MARKER}");
}
#[test]
fn actual_client_socket_scm_rpc_repeated_resolve_preserves_receipt_and_exact_eof() {
    const MARKER: &str = "SCM_CLIENT_RPC_EXACT_EOF_EXECUTED";
    if crate::socket_scm::tests::isolated_exec_fixture(
        "server::path_carrier_tests::actual_client_socket_scm_rpc_repeated_resolve_preserves_receipt_and_exact_eof",
        MARKER,
    ) {
        return;
    }
    use std::os::unix::ffi::OsStrExt;
    let (backing, peer) = std::os::unix::net::UnixStream::pair().unwrap();
    let receipt = aim_storage::socket_inode::Receipt::mint(backing.as_raw_fd()).unwrap();
    let socket_service = crate::socket_scm::Service::start().unwrap();
    let service = mach::new_port(true).unwrap();
    let descriptor = socket_service.endpoint().clone();
    let worker = std::thread::spawn(move || {
        let mut buffer = Buffer::default();
        let request = mach::receive(&mut buffer, service).unwrap();
        assert_eq!(request.id, wire::SOCKET_SCM_CHANNEL);
        assert!(request.ports.is_empty());
        assert_eq!(request.data, [1]);
        let mut data = 0i32.to_le_bytes().to_vec();
        data.extend(descriptor.encode());
        let message = Msg {
            id: wire::REPLY,
            ports: crate::socket_scm::status::rights(),
            data,
        };
        mach::reply_bounded(&mut buffer, request.reply, &message, 1000).unwrap();
    });
    let mut worker = FiniteScmService {
        port: service,
        thread: Some(worker),
    };
    let client = crate::client::Client::from_service_port(service);
    let endpoint = client.socket_scm_endpoint().unwrap();
    let channel = std::os::unix::net::UnixStream::connect(std::path::Path::new(
        std::ffi::OsStr::from_bytes(&endpoint.path),
    ))
    .unwrap();
    let _channel_root =
        aim_storage::socket_queue_root::SocketQueueRoot::new(channel.as_fd()).unwrap();
    crate::socket_scm::authenticate(channel.as_raw_fd(), &endpoint).unwrap();
    worker.join();
    // No worker is receiving now. Only a live, empty view can answer.
    let mut buf = Buffer::default();
    assert!(client.try_drain_sockets(&mut buf).unwrap());
    let port = crate::socket_scm::status::rights()[0].0;
    let view = crate::socket_scm::status::View::map(port).unwrap();
    assert!(view.empty());
    crate::socket_scm::request_create(channel.as_raw_fd(), backing.as_raw_fd(), receipt).unwrap();
    let reply = crate::socket_scm::tests::receive_ready(channel.as_raw_fd()).unwrap();
    let carrier = reply.descriptor.unwrap();
    assert_eq!(reply.receipt, Some(receipt));
    assert!(!view.empty());
    drop(backing);
    for _ in 0..2 {
        crate::socket_scm::request_resolve(channel.as_raw_fd(), carrier.as_raw_fd()).unwrap();
        let reply = crate::socket_scm::tests::receive_ready(channel.as_raw_fd()).unwrap();
        assert_eq!(reply.receipt, Some(receipt));
        let imported = reply.descriptor.unwrap();
        receipt.validate(imported.as_raw_fd()).unwrap();
        drop(imported);
    }
    drop(carrier);
    crate::socket_scm::request_drain(channel.as_raw_fd()).unwrap();
    let drained = crate::socket_scm::tests::receive_ready(channel.as_raw_fd()).unwrap();
    assert_eq!(drained.class, 0);
    assert!(drained.descriptor.is_none());
    assert!(drained.receipt.is_none());
    assert!(view.empty());
    drop(worker);
    assert!(client.try_drain_sockets(&mut buf).is_err());
    _channel_root.prepare_last_close(channel.as_fd()).unwrap();
    drop(channel);
    drop(_channel_root);
    drop(socket_service);
    let mut byte = 0u8;
    assert_eq!(
        unsafe {
            libc::recv(
                peer.as_raw_fd(),
                (&mut byte as *mut u8).cast(),
                1,
                libc::MSG_DONTWAIT,
            )
        },
        0
    );
    println!("{MARKER}");
}
#[test]
fn actual_client_regular_scm_control_rpc_preserves_identity_writer_and_drains_eof() {
    const MARKER: &str = "REGULAR_SCM_RPC_LIFETIME_FIXTURE_EXECUTED";
    if crate::socket_scm::tests::isolated_exec_fixture(
        "server::path_carrier_tests::actual_client_regular_scm_control_rpc_preserves_identity_writer_and_drains_eof",
        MARKER,
    ) {
        return;
    }
    use std::fs::OpenOptions;
    let path = std::env::temp_dir().join(format!("aim-scm-control-{}", std::process::id()));
    std::fs::create_dir(&path).unwrap();
    let backing = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(path.join("source"))
        .unwrap();
    let writer = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(path.join("writers"))
        .unwrap();
    let contender = OpenOptions::new()
        .read(true)
        .write(true)
        .open(path.join("writers"))
        .unwrap();
    assert_eq!(unsafe { libc::flock(writer.as_raw_fd(), libc::LOCK_SH) }, 0);
    let metadata = wire::RegularMetadata {
        flags: 2,
        uid: 1000,
        gid: 1001,
        identity: crate::regular_file::identity(backing.as_fd()).unwrap(),
        writer: true,
    };
    let service = mach::new_port(true).unwrap();
    let owner = std::thread::spawn(move || {
        let mut buffer = Buffer::default();
        for _ in 0..3 {
            let Ok(request) = mach::receive(&mut buffer, service) else {
                return;
            };
            if let Err(panic) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                serve_regular_control(&request, &mut buffer)
            })) {
                for port in &request.ports {
                    mach::release_send(*port);
                }
                mach::release_send(request.reply);
                std::panic::resume_unwind(panic);
            }
        }
    });
    let mut owner = FiniteScmService {
        port: service,
        thread: Some(owner),
    };
    let client = crate::client::Client::from_service_port(service);
    let port = client
        .create_regular_scm(backing.as_raw_fd(), Some(writer.as_raw_fd()), &metadata)
        .unwrap();
    let carrier = unsafe { OwnedFd::from_raw_fd(mach::port_to_fd(port.as_port()).unwrap()) };
    drop(port);
    drop(backing);
    drop(writer);
    let resolved = client.resolve_regular_scm(carrier.as_raw_fd()).unwrap();
    assert_eq!(resolved.metadata, metadata);
    let data =
        unsafe { OwnedFd::from_raw_fd(mach::port_to_fd(resolved.backing.as_port()).unwrap()) };
    let lease = unsafe {
        OwnedFd::from_raw_fd(mach::port_to_fd(resolved.writer.as_ref().unwrap().as_port()).unwrap())
    };
    assert_eq!(
        crate::regular_file::identity(data.as_fd()).unwrap(),
        metadata.identity
    );
    drop(resolved);
    drop(carrier);
    drop(data);
    drop(lease);
    client.drain_regular_scm(&metadata.identity).unwrap();
    owner.join();
    assert_eq!(
        unsafe { libc::flock(contender.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
        0
    );
    drop(owner);
    std::fs::remove_dir_all(path).unwrap();
    println!("{MARKER}");
}
#[test]
fn regular_sidecar_count_and_backing_incarnation_are_checked_before_driver_adoption() {
    use std::fs::OpenOptions;
    let path = std::env::temp_dir().join(format!(
        "aim-binder-regular-validation-{}",
        std::process::id()
    ));
    std::fs::create_dir(&path).unwrap();
    let source = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(path.join("source"))
        .unwrap();
    let writer = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(path.join("writers"))
        .unwrap();
    let backing = mach::fd_to_port(source.as_raw_fd()).unwrap();
    let lock = mach::fd_to_port(writer.as_raw_fd()).unwrap();
    let metadata = wire::RegularMetadata {
        flags: 2,
        uid: 1000,
        gid: 1001,
        identity: crate::regular_file::identity(source.as_fd()).unwrap(),
        writer: true,
    };
    let mut io: Ioctl = Ioctl {
        fds: vec![9],
        file_classes: vec![crate::regular_file::CLASS],
        regular: vec![Some(metadata)],
        sockets: vec![None],
        ..Default::default()
    };
    assert!(valid_exported_files(&io, &[backing, lock]));
    assert!(!valid_exported_files(&io, &[backing]));
    assert!(!valid_exported_files(&io, &[backing, lock, lock]));
    io.regular[0].as_mut().unwrap().identity[8] ^= 1;
    assert!(!valid_exported_files(&io, &[backing, lock]));
    mach::release_send(backing);
    mach::release_send(lock);
    std::fs::remove_dir_all(path).unwrap();
}
#[test]
fn regular_writer_sidecar_survives_real_binder_reply_buffer_and_sender_close() {
    const MARKER: &str = "REGULAR_SIDECAR_REPLY_EXECUTED";
    if crate::socket_scm::tests::isolated_exec_fixture(
        "server::path_carrier_tests::regular_writer_sidecar_survives_real_binder_reply_buffer_and_sender_close",
        MARKER,
    ) {
        return;
    }
    use crate::{
        local::{Call, LocalProcess, Reply, Service},
        parcel::{Binder, Parcel},
    };
    use std::{fs::OpenOptions, sync::Weak};
    struct Echo(Weak<LocalProcess>);
    impl Service for Echo {
        fn descriptor(&self) -> &str {
            "test.RegularLease"
        }
        fn accepts_fds(&self) -> bool {
            true
        }
        fn transact(&self, call: &mut Call<'_>) -> Reply {
            let fd = call.data.read_fd()?;
            let mut reply = Parcel::new();
            reply.write_file(self.0.upgrade().unwrap().file(fd).unwrap());
            Ok(reply)
        }
    }
    let path = std::env::temp_dir().join(format!(
        "aim-binder-regular-roundtrip-{}",
        std::process::id()
    ));
    std::fs::create_dir(&path).unwrap();
    let source = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(path.join("source"))
        .unwrap();
    let writer = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(path.join("writers"))
        .unwrap();
    let contender = OpenOptions::new()
        .read(true)
        .write(true)
        .open(path.join("writers"))
        .unwrap();
    assert_eq!(unsafe { libc::flock(writer.as_raw_fd(), libc::LOCK_SH) }, 0);
    let metadata = wire::RegularMetadata {
        flags: 2,
        uid: 1000,
        gid: 1001,
        identity: crate::regular_file::identity(source.as_fd()).unwrap(),
        writer: true,
    };
    let file =
        regular_file_from_fd(source.as_fd(), Some(writer.as_fd()), metadata.clone()).unwrap();
    let driver = Driver::new();
    let open = |pid| {
        LocalProcess::open(
            &driver,
            Device::Binder,
            Credentials {
                pid,
                euid: 1000,
                security_context: None,
            },
        )
    };
    let owner = open(701);
    let caller = open(702);
    let Binder::Local(ptr) = owner.add_service(Arc::new(Echo(Arc::downgrade(&owner)))) else {
        unreachable!()
    };
    let mut object = aim_binder_driver::uapi::FlatBinderObject {
        kind: aim_binder_driver::uapi::BINDER_TYPE_BINDER,
        flags: aim_binder_driver::uapi::FLAT_BINDER_FLAG_ACCEPTS_FDS,
        binder: ptr,
        cookie: ptr,
    }
    .encode();
    let mut control = Gathered::default();
    driver
        .ioctl(
            owner.proc_handle(),
            701,
            aim_binder_driver::uapi::BINDER_SET_CONTEXT_MGR_EXT,
            &mut object,
            &mut control,
        )
        .unwrap();
    owner.start();
    let mut request = Parcel::new();
    request.write_file(file);
    drop(source);
    drop(writer);
    let reply = caller.transact(0, 1, &request, false).unwrap();
    drop(request);
    let fd = reply.reader().read_fd().unwrap();
    let file = caller.file(fd).unwrap();
    let stored = file.downcast_ref::<FilePort>().unwrap();
    assert_eq!(stored.2.as_ref().unwrap().metadata, metadata);
    let mut received = file_fd(&file).unwrap();
    assert!(
        received.try_clone().unwrap().into_owned_fd().is_err(),
        "typed regular owners cannot be extracted as bare fds"
    );
    drop(file);
    drop(reply);
    assert!(
        caller.file(fd).is_none(),
        "reply buffer closes its single public FD"
    );
    assert_eq!(
        unsafe { libc::flock(contender.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
        -1
    );
    use std::io::{Read, Seek, SeekFrom, Write};
    received.write_all(b"actual backing").unwrap();
    received.seek(SeekFrom::Start(0)).unwrap();
    let mut bytes = Vec::new();
    received.read_to_end(&mut bytes).unwrap();
    assert_eq!(bytes, b"actual backing");
    drop(received);
    // The owner releases its copy of the reply's file after the driver
    // completed the reply, as libbinder destroys a reply Parcel after
    // sending it; once it has stopped, the received descriptor was the last.
    owner.shutdown().unwrap();
    assert_eq!(
        unsafe { libc::flock(contender.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
        0,
        "last writer descriptor releases the lease"
    );
    std::fs::remove_dir_all(path).unwrap();
    println!("{MARKER}");
}
#[test]
fn regular_fileport_keeps_exact_writer_lock_until_final_reference_closes() {
    const MARKER: &str = "REGULAR_FILEPORT_LIFETIME_FIXTURE_EXECUTED";
    if crate::socket_scm::tests::isolated_exec_fixture(
        "server::path_carrier_tests::regular_fileport_keeps_exact_writer_lock_until_final_reference_closes",
        MARKER,
    ) {
        return;
    }
    use std::fs::OpenOptions;
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let path = std::env::temp_dir().join(format!(
        "aim-binder-regular-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    std::fs::create_dir(&path).unwrap();
    let source = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(path.join("source"))
        .unwrap();
    let writer = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(path.join("writers"))
        .unwrap();
    let contender = OpenOptions::new()
        .read(true)
        .write(true)
        .open(path.join("writers"))
        .unwrap();
    assert_eq!(unsafe { libc::flock(writer.as_raw_fd(), libc::LOCK_SH) }, 0);
    let metadata = wire::RegularMetadata {
        flags: 2,
        uid: 1000,
        gid: 1001,
        identity: crate::regular_file::identity(source.as_fd()).unwrap(),
        writer: true,
    };
    let file =
        regular_file_from_fd(source.as_fd(), Some(writer.as_fd()), metadata.clone()).unwrap();
    drop(source);
    drop(writer);
    let queued = file.clone();
    drop(file);
    assert_eq!(
        unsafe { libc::flock(contender.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
        -1
    );
    assert_eq!(
        std::io::Error::last_os_error().raw_os_error(),
        Some(libc::EWOULDBLOCK)
    );
    let stored = queued.downcast_ref::<FilePort>().unwrap();
    assert_eq!(stored.2.as_ref().unwrap().metadata, metadata);
    let received = unsafe {
        OwnedFd::from_raw_fd(mach::port_to_fd(stored.2.as_ref().unwrap().writer.unwrap()).unwrap())
    };
    let flags = unsafe { libc::fcntl(received.as_raw_fd(), libc::F_GETFD) };
    assert!(flags >= 0);
    assert_ne!(flags & libc::FD_CLOEXEC, 0);
    drop(queued);
    assert_eq!(
        unsafe { libc::flock(contender.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
        -1
    );
    drop(received);
    assert_eq!(
        unsafe { libc::flock(contender.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
        0,
        "last real fileport/fd close must release the writer immediately"
    );
    std::fs::remove_dir_all(path).unwrap();
    println!("{MARKER}");
}
#[test]
fn path_fileport_creation_preserves_kernel_descriptor_and_linux_error_contract() {
    assert_eq!(
        path_creation_errno(std::io::Error::from_raw_os_error(libc::EPROTO)),
        71
    );
    assert_eq!(
        path_creation_errno(std::io::Error::from_raw_os_error(libc::EAGAIN)),
        11
    );
    let name = CString::new(std::env::temp_dir().as_os_str().as_encoded_bytes()).unwrap();
    let fd = unsafe { libc::open(name.as_ptr(), libc::O_EVTONLY | libc::O_CLOEXEC) };
    assert!(fd >= 0);
    let backing = unsafe { OwnedFd::from_raw_fd(fd) };
    let port = mach::fd_to_port(backing.as_raw_fd()).unwrap();
    assert_eq!(
        create_path_fileport(port, crate::path_file::O_PATH | 0x10000, &[]).unwrap_err(),
        errno::EINVAL
    );
    let flags = crate::path_file::O_PATH | 0x4000 | 0x8000;
    let (ports, metadata) = create_path_fileport(port, flags, &[]).unwrap();
    mach::release_send(port);
    assert_eq!(ports.len(), 1);
    assert_eq!(metadata, crate::path_file::CLASS.to_le_bytes());
    let carrier = unsafe { OwnedFd::from_raw_fd(mach::port_to_fd(ports[0].0).unwrap()) };
    mach::release_send(ports[0].0);
    assert_eq!(
        registered_descriptor_class(carrier.as_raw_fd()).unwrap(),
        crate::path_file::CLASS
    );
    let imported = crate::path_file::unwrap(carrier.as_fd()).unwrap();
    assert_eq!(imported.flags, flags);
    let mut before = std::mem::MaybeUninit::<libc::stat>::uninit();
    let mut after = std::mem::MaybeUninit::<libc::stat>::uninit();
    assert_eq!(
        unsafe { libc::fstat(backing.as_raw_fd(), before.as_mut_ptr()) },
        0
    );
    assert_eq!(
        unsafe { libc::fstat(imported.backing.as_raw_fd(), after.as_mut_ptr()) },
        0
    );
    let before = unsafe { before.assume_init() };
    let after = unsafe { after.assume_init() };
    assert_eq!(
        (before.st_dev, before.st_ino, before.st_mode),
        (after.st_dev, after.st_ino, after.st_mode)
    );
    let file = file_from_fd(carrier.as_fd()).unwrap();
    assert_eq!(file_class(&file), Some(crate::path_file::CLASS));
}
