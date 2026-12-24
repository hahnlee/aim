use super::control::control_to_guest;
use super::*;
use std::os::fd::AsRawFd;

fn rights(fd: i32) -> Vec<u8> {
    let mut bytes = Vec::new();
    bytes.extend_from_slice(&16u32.to_ne_bytes());
    bytes.extend_from_slice(&libc::SOL_SOCKET.to_ne_bytes());
    bytes.extend_from_slice(&libc::SCM_RIGHTS.to_ne_bytes());
    bytes.extend_from_slice(&fd.to_ne_bytes());
    bytes
}
fn receive_control(sender: i32, receiver: i32, fd: i32) -> IncomingControl {
    let mut byte = [1u8];
    let mut iov = [libc::iovec {
        iov_base: byte.as_mut_ptr().cast(),
        iov_len: 1,
    }];
    let mut control = rights(fd);
    assert_eq!(sendmsg_host(sender, &mut iov, None, &mut control, 0), 1);
    let mut incoming = IncomingControl::buffer(128);
    let (n, _, len, _) = recvmsg_host(receiver, &mut iov, &mut incoming, false, 0).unwrap();
    assert_eq!(n, 1);
    incoming.truncate(len);
    assert_eq!(incoming.owned.len(), 1);
    incoming
}
#[test]
fn incoming_control_closes_rights_after_rest_read_error_and_truncation() {
    if fdtab::isolated_kernel_test(
        "sys::net::incoming_control_tests::incoming_control_closes_rights_after_rest_read_error_and_truncation",
    ) {
        return;
    }
    let name = format!("dev.aim.test.incoming-scm.{}", std::process::id());
    let _server = aim_binder_host::server::Server::start(&name).unwrap();
    super::super::binder::init(&name).unwrap();
    let (sender, receiver) = std::os::unix::net::UnixStream::pair().unwrap();
    let (proof, observer) = std::os::unix::net::UnixStream::pair().unwrap();
    let incoming = receive_control(sender.as_raw_fd(), receiver.as_raw_fd(), proof.as_raw_fd());
    let received = incoming.owned[0].0;
    assert!(!fdtab::visible(received));
    assert_eq!(
        unsafe { libc::fcntl(received, libc::F_GETFD) } & libc::FD_CLOEXEC,
        0,
        "ordinary raw SCM receipt remains inheritable in this kernel instance"
    );
    drop(proof);
    let file = std::fs::File::open("/dev/null").unwrap();
    let mut byte = 0u8;
    let result = (|| -> Result<(), i64> {
        let _control = incoming;
        recv_exact(
            file.as_raw_fd(),
            vec![libc::iovec {
                iov_base: (&mut byte as *mut u8).cast(),
                iov_len: 1,
            }],
            0,
            || false,
        )?;
        Ok(())
    })();
    assert!(result.is_err());
    assert_eq!(unsafe { libc::fcntl(received, libc::F_GETFD) }, -1);
    assert_eq!(
        unsafe {
            libc::recv(
                observer.as_raw_fd(),
                (&mut byte as *mut u8).cast(),
                1,
                libc::MSG_DONTWAIT,
            )
        },
        0
    );

    let (proof, observer) = std::os::unix::net::UnixStream::pair().unwrap();
    let mut incoming = receive_control(sender.as_raw_fd(), receiver.as_raw_fd(), proof.as_raw_fd());
    let received = incoming.owned[0].0;
    drop(proof);
    assert_eq!(
        control_to_guest(&mut incoming, None, 0, false, 0, 0).unwrap(),
        (0, L_MSG_CTRUNC)
    );
    drop(incoming);
    assert_eq!(unsafe { libc::fcntl(received, libc::F_GETFD) }, -1);
    assert_eq!(
        unsafe {
            libc::recv(
                observer.as_raw_fd(),
                (&mut byte as *mut u8).cast(),
                1,
                libc::MSG_DONTWAIT,
            )
        },
        0
    );
}
#[test]
fn incoming_control_inherited_inet_retains_transport_without_guessing_creation_owner() {
    if super::super::fdtab::isolated_kernel_test(
        "sys::net::incoming_control_tests::incoming_control_inherited_inet_retains_transport_without_guessing_creation_owner",
    ) {
        return;
    }
    for bind_address in ["127.0.0.1:0", "[::1]:0"] {
        let socket = std::net::UdpSocket::bind(bind_address).unwrap();
        let fd = socket.as_raw_fd();
        adopt(fd);
        fdtab::publish_guest(fd).unwrap();
        let input = SocketInput::capture(fd).unwrap();
        let state = any_sock(&input).unwrap();
        assert!(matches!(state.family, Family::Inet(_)));
        assert!(state.inet_owner.lock().unwrap().is_none());
        let mut destination = vec![
            0u8;
            if socket.local_addr().unwrap().is_ipv4() {
                16
            } else {
                28
            }
        ];
        let family = if destination.len() == 16 {
            L_AF_INET
        } else {
            L_AF_INET6
        };
        destination[..2].copy_from_slice(&family.to_ne_bytes());
        if family == L_AF_INET {
            destination[4..8].copy_from_slice(&[127, 0, 0, 1]);
        } else {
            destination[23] = 1;
        }
        assert_eq!(
            connect([
                fd as u64,
                destination.as_ptr() as u64,
                destination.len() as u64,
                0,
                0,
                0
            ]),
            0
        );
        let mut peer = [0u8; 28];
        let mut len = peer.len() as u32;
        assert_eq!(
            getpeername([
                fd as u64,
                peer.as_mut_ptr() as u64,
                &mut len as *mut _ as u64,
                0,
                0,
                0
            ]),
            0
        );
        assert_eq!(&peer[2..4], &[0, 0]);
        assert!(state.inet_owner.lock().unwrap().is_none());
        drop(input);
        fdtab::withdraw_guest(fd).unwrap();
        fdtab::on_close(fd);
    }
}

#[test]
fn incoming_control_socket_input_retains_original_description_after_close_reuse() {
    if super::super::fdtab::isolated_kernel_test(
        "sys::net::incoming_control_tests::incoming_control_socket_input_retains_original_description_after_close_reuse",
    ) {
        return;
    }
    use std::os::fd::IntoRawFd;
    let (original, original_peer) = std::os::unix::net::UnixStream::pair().unwrap();
    let (replacement, replacement_peer) = std::os::unix::net::UnixStream::pair().unwrap();
    let fd = original.into_raw_fd();
    let state = Sock::of(SockType::Stream, Family::Unix);
    fdtab::insert(fd, Kind::Sock(state.clone()));
    fdtab::publish_guest(fd).unwrap();
    let input = SocketInput::capture(fd).unwrap();
    {
        let _guard = fdtab::lifecycle();
        fdtab::withdraw_guest(fd).unwrap();
        fdtab::on_close(fd);
        assert_eq!(unsafe { libc::close(fd) }, 0);
        assert_eq!(unsafe { libc::dup2(replacement.as_raw_fd(), fd) }, fd);
        fdtab::insert(fd, Kind::Sock(Sock::new(fd, SockType::Dgram)));
        fdtab::publish_guest(fd).unwrap();
    }
    assert!(Arc::ptr_eq(&any_sock(&input).unwrap(), &state));
    assert!(matches!(sock(&input).unwrap().ty, SockType::Stream));
    assert_eq!(
        unsafe { libc::write(original_peer.as_raw_fd(), b"o".as_ptr().cast(), 1) },
        1
    );
    assert_eq!(
        unsafe { libc::write(replacement_peer.as_raw_fd(), b"r".as_ptr().cast(), 1) },
        1
    );
    let mut byte = 0u8;
    let iov = [libc::iovec {
        iov_base: (&mut byte as *mut u8).cast(),
        iov_len: 1,
    }];
    assert_eq!(recv(&input, &iov, false, 0, 0).unwrap().n, 1);
    assert_eq!(byte, b'o');
    assert_eq!(
        unsafe { libc::read(fd, (&mut byte as *mut u8).cast(), 1) },
        1
    );
    assert_eq!(byte, b'r');
    drop(input);
    assert_eq!(
        unsafe {
            libc::recv(
                original_peer.as_raw_fd(),
                (&mut byte as *mut u8).cast(),
                1,
                libc::MSG_DONTWAIT,
            )
        },
        0
    );
    fdtab::withdraw_guest(fd).unwrap();
    fdtab::on_close(fd);
    unsafe {
        libc::close(fd);
    }
}

#[test]
fn incoming_control_fragmented_seqpacket_eof_closes_undeliverable_rights() {
    if super::super::fdtab::isolated_kernel_test(
        "sys::net::incoming_control_tests::incoming_control_fragmented_seqpacket_eof_closes_undeliverable_rights",
    ) {
        return;
    }
    let (sender, receiver) = std::os::unix::net::UnixStream::pair().unwrap();
    let fd = receiver.as_raw_fd();
    fdtab::insert(fd, Kind::Sock(Sock::new(fd, SockType::SeqPacket)));
    let (proof, observer) = std::os::unix::net::UnixStream::pair().unwrap();
    let mut byte = [1u8];
    let mut iov = [libc::iovec {
        iov_base: byte.as_mut_ptr().cast(),
        iov_len: 1,
    }];
    let mut control = rights(proof.as_raw_fd());
    assert_eq!(
        sendmsg_host(sender.as_raw_fd(), &mut iov, None, &mut control, 0),
        1
    );
    drop(proof);
    sender.shutdown(std::net::Shutdown::Write).unwrap();
    fdtab::publish_guest(fd).unwrap();
    let input = SocketInput::capture(fd).unwrap();
    let received = recv(&input, &iov, false, 128, 0).unwrap();
    assert_eq!(received.n, 0);
    assert!(received.ctrl.owned.is_empty());
    assert_eq!(
        unsafe {
            libc::recv(
                observer.as_raw_fd(),
                byte.as_mut_ptr().cast(),
                1,
                libc::MSG_DONTWAIT,
            )
        },
        0
    );
    fdtab::withdraw_guest(fd).unwrap();
    fdtab::on_close(fd);
}

#[test]
fn incoming_control_publication_and_partial_rollback_preserve_ownership() {
    if super::super::fdtab::isolated_kernel_test(
        "sys::net::incoming_control_tests::incoming_control_publication_and_partial_rollback_preserve_ownership",
    ) {
        return;
    }
    let name = format!("dev.aim.test.incoming-publish.{}", std::process::id());
    let _server = aim_binder_host::server::Server::start(&name).unwrap();
    super::super::binder::init(&name).unwrap();
    let (sender, receiver) = std::os::unix::net::UnixStream::pair().unwrap();
    let proof = std::fs::File::open("/dev/null").unwrap();
    let mut incoming = receive_control(sender.as_raw_fd(), receiver.as_raw_fd(), proof.as_raw_fd());
    let fd = incoming.owned[0].0;
    let mut output = [0u8; 24];
    assert_eq!(
        control_to_guest(&mut incoming, None, 0, true, output.as_mut_ptr() as u64, 24).unwrap(),
        (24, 0)
    );
    assert!(fdtab::visible(fd));
    assert!(incoming.owned.is_empty());
    drop(incoming);
    assert!(unsafe { libc::fcntl(fd, libc::F_GETFD) } >= 0);
    fdtab::withdraw_guest(fd).unwrap();
    fdtab::on_close(fd);
    unsafe {
        libc::close(fd);
    }

    let mut first = receive_control(sender.as_raw_fd(), receiver.as_raw_fd(), proof.as_raw_fd());
    let mut second = receive_control(sender.as_raw_fd(), receiver.as_raw_fd(), proof.as_raw_fd());
    let a = first.owned[0].0;
    let b = second.owned[0].0;
    first.bytes.extend_from_slice(&second.bytes);
    first.owned.append(&mut second.owned);
    fdtab::keep_hidden(b);
    let mut failed_output = [0xabu8; 48];
    assert_eq!(
        control_to_guest(
            &mut first,
            None,
            0,
            false,
            failed_output.as_mut_ptr() as u64,
            48
        ),
        Err(-(EBADF as i64))
    );
    drop(first);
    fdtab::unhide(b);
    assert!(!fdtab::visible(a));
    assert_eq!(unsafe { libc::fcntl(a, libc::F_GETFD) }, -1);
    assert_eq!(unsafe { libc::fcntl(b, libc::F_GETFD) }, -1);
    assert_eq!(failed_output, [0xab; 48]);
}
