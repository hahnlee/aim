use super::control::control_to_host;
use super::message::LinuxMsghdr;
use super::*;
#[test]
fn path_scm_keeps_single_fd_payload_flags_and_proof_alive_after_sender_close() {
    if super::super::fdtab::isolated_kernel_test(
        "sys::net::path_scm_boundary_tests::path_scm_keeps_single_fd_payload_flags_and_proof_alive_after_sender_close",
    ) {
        return;
    }
    use std::os::fd::AsRawFd;
    let (_view, directory) = vfs::test_view();
    let name = format!("dev.aim.test.path-scm.{}", std::process::id());
    let _server = aim_binder_host::server::Server::start(&name).unwrap();
    super::super::binder::init(&name).unwrap();
    let file = directory.join("data/path-scm-input");
    std::fs::write(&file, b"original").unwrap();
    let path = c"/data/path-scm-input";
    let fd = super::super::fs::openat([
        vfs::LINUX_AT_FDCWD as u64,
        path.as_ptr() as u64,
        0o10000000u64 | super::super::fs::O_CLOEXEC,
        0,
        0,
        0,
    ]) as i32;
    assert!(fd >= 0);
    let rights = |fd: i32| {
        let mut value = [0u8; 24];
        value[..8].copy_from_slice(&20u64.to_ne_bytes());
        value[8..12].copy_from_slice(&1i32.to_ne_bytes());
        value[12..16].copy_from_slice(&1i32.to_ne_bytes());
        value[16..20].copy_from_slice(&fd.to_ne_bytes());
        value
    };
    let mut original = rights(fd);
    let mut exported = control_to_host(original.as_ptr() as u64, original.len()).unwrap();
    assert_eq!(exported.bytes.len(), 16);
    let proof = i32::from_ne_bytes(exported.bytes[12..16].try_into().unwrap());
    assert_ne!(proof, fd);
    assert!(fdtab::is_hidden(proof));
    assert_eq!(super::super::fs::close([fd as u64, 0, 0, 0, 0, 0]), 0);
    assert!(unsafe { libc::fcntl(proof, libc::F_GETFD) } >= 0);
    let (sender, receiver) = std::os::unix::net::UnixStream::pair().unwrap();
    fdtab::publish_guest(sender.as_raw_fd()).unwrap();
    fdtab::publish_guest(receiver.as_raw_fd()).unwrap();
    let mut payload = [b'p'];
    let mut iov = [libc::iovec {
        iov_base: payload.as_mut_ptr().cast(),
        iov_len: 1,
    }];
    assert_eq!(
        sendmsg_host(sender.as_raw_fd(), &mut iov, None, &mut exported.bytes, 0),
        1
    );
    drop(exported);
    original.fill(0);
    let mut message = LinuxMsghdr {
        name: 0,
        namelen: 0,
        _pad: 0,
        iov: iov.as_ptr() as u64,
        iovlen: 1,
        control: original.as_mut_ptr() as u64,
        controllen: 24,
        flags: 0,
        _pad2: 0,
    };
    assert_eq!(
        recvmsg_one(
            &SocketInput::capture(receiver.as_raw_fd()).unwrap(),
            &mut message as *mut _ as u64,
            L_MSG_CMSG_CLOEXEC
        ),
        1
    );
    assert_eq!(payload, [b'p']);
    assert_eq!(message.controllen, 24);
    assert_eq!(message.flags & L_MSG_CTRUNC, 0);
    let received = i32::from_ne_bytes(original[16..20].try_into().unwrap());
    assert!(matches!(fdtab::get(received), Some(Kind::Path(_))));
    assert_eq!(
        super::super::fs::fcntl([received as u64, 3, 0, 0, 0, 0]) as u64,
        0o10000000u64
    );
    let mut byte = 0u8;
    assert_eq!(
        super::super::fs::read([received as u64, (&mut byte as *mut u8) as u64, 1, 0, 0, 0]),
        -(EBADF as i64)
    );
    super::super::fs::close([received as u64, 0, 0, 0, 0, 0]);
    let ordinary = std::fs::File::open(&file).unwrap();
    fdtab::publish_guest(ordinary.as_raw_fd()).unwrap();
    let normal = rights(ordinary.as_raw_fd());
    let control = control_to_host(normal.as_ptr() as u64, normal.len()).unwrap();
    let held = i32::from_ne_bytes(control.bytes[12..16].try_into().unwrap());
    let mut original_stat: libc::stat = unsafe { std::mem::zeroed() };
    let mut held_stat: libc::stat = unsafe { std::mem::zeroed() };
    assert_eq!(
        unsafe { libc::fstat(ordinary.as_raw_fd(), &mut original_stat) },
        0
    );
    assert_eq!(unsafe { libc::fstat(held, &mut held_stat) }, 0);
    assert_eq!(
        (held_stat.st_dev, held_stat.st_ino),
        (original_stat.st_dev, original_stat.st_ino)
    );
    assert_eq!(unsafe { libc::lseek(held, 2, libc::SEEK_SET) }, 2);
    assert_eq!(
        unsafe { libc::lseek(ordinary.as_raw_fd(), 0, libc::SEEK_CUR) },
        2
    );
    for endpoint in [
        sender.as_raw_fd(),
        receiver.as_raw_fd(),
        ordinary.as_raw_fd(),
    ] {
        fdtab::withdraw_guest(endpoint).unwrap();
        fdtab::on_close(endpoint);
    }
    std::fs::remove_file(file).unwrap();
}
