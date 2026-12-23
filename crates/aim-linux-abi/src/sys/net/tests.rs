/// A fork child's copy of a socket keeps the shutdowns recorded where
/// Darwin's failed and the error a recvmmsg kept, which Linux keeps in
/// the `struct sock` the child shares.
#[test]
fn a_fork_keeps_a_sockets_recorded_shutdown_and_kept_error() {
    use super::*;
    let s = Sock::of(SockType::Stream, Family::Unix);
    s.shutdown.store(RCV_SHUTDOWN + 4, Ordering::Relaxed);
    s.kept_error.store(104, Ordering::Relaxed);
    let mut writer = super::super::fork_state::Writer::default();
    save_sock(&s, &mut writer);
    let saved = writer.into_bytes();
    let child = load_sock(&mut super::super::fork_state::Reader::new(&saved));
    assert_eq!(child.shutdown.load(Ordering::Relaxed), RCV_SHUTDOWN + 4);
    assert_eq!(child.kept_error.load(Ordering::Relaxed), 104);
}

/// An error a recvmmsg kept comes before what is queued on an AF_UNIX
/// datagram or seqpacket socket (`__skb_try_recv_datagram`), after it
/// on a stream one (`unix_stream_read_generic`).
#[test]
fn a_unix_kept_error_comes_before_or_after_the_queue_by_type() {
    use super::*;
    let _view = crate::vfs::test_view();
    for (ty, first) in [(2u64, true), (5, true), (1, false)] {
        let mut pair = [0i32; 2];
        assert_eq!(
            socketpair([
                1,
                ty | 0o4000 | 0o2000000,
                0,
                pair.as_mut_ptr() as u64,
                0,
                0
            ]),
            0
        );
        let (fd, peer) = (pair[0] as u64, pair[1] as u64);
        assert_eq!(sendto([peer, b"q".as_ptr() as u64, 1, 0, 0, 0]), 1);
        let Some(Kind::Sock(s)) = fdtab::get(fd as i32) else {
            panic!("type {ty}: no socket");
        };
        s.kept_error.store(104, Ordering::Relaxed);
        let mut buffer = [0u8; 4];
        let mut receive = || recvfrom([fd, buffer.as_mut_ptr() as u64, 4, 0, 0, 0]);
        let order = if first { [-104, 1] } else { [1, -104] };
        assert_eq!([receive(), receive()], order, "type {ty}");
        for fd in [fd, peer] {
            assert_eq!(super::super::fs::close([fd, 0, 0, 0, 0, 0]), 0);
        }
    }
}

/// A write borrows an AF_UNIX datagram socket's fd, and duplicates that of
/// a stream one, which can wait for its peer.
#[test]
fn a_write_borrows_only_a_datagram_socket() {
    use super::*;
    use std::os::fd::AsRawFd;
    let _view = crate::vfs::test_view();
    for (ty, borrowed) in [(2u64, true), (1, false)] {
        let mut pair = [0i32; 2];
        let made = socketpair([1, ty | 0o2000000, 0, pair.as_mut_ptr() as u64, 0, 0]);
        assert_eq!(made, 0);
        let pin = fdtab::pin_guest_write(pair[0]).unwrap();
        assert_eq!(pin.descriptor().as_raw_fd() == pair[0], borrowed);
        drop(pin);
        let (fd, peer) = (pair[0] as u64, pair[1] as u64);
        let written = super::super::fs::write([fd, b"line".as_ptr() as u64, 4, 0, 0, 0]);
        assert_eq!(written, 4);
        let mut buffer = [0u8; 8];
        let received = recvfrom([peer, buffer.as_mut_ptr() as u64, 8, 0, 0, 0]);
        assert_eq!(received, 4);
        for fd in pair {
            assert_eq!(super::super::fs::close([fd as u64, 0, 0, 0, 0, 0]), 0);
        }
    }
}

/// A raw socket's read() is `raw_recvmsg`'s, which returns a pending
/// error before any datagram (`skb_recv_datagram`). Darwin opens raw
/// sockets only for root, so the raw socket here is a UDP host socket
/// with a raw socket's Linux state, and its error one a recvmmsg kept.
#[test]
fn a_raw_socket_read_returns_its_pending_error_first() {
    use super::*;
    let _view = crate::vfs::test_view();
    let fd = socket([2, 2 | 0o4000, 0, 0, 0, 0]);
    assert!(fd >= 0, "socket {fd}");
    let raw = Sock::of(SockType::Raw, Family::Inet(InetOpts::default()));
    raw.kept_error.store(111, Ordering::Relaxed);
    fdtab::insert(fd as i32, Kind::Sock(raw));
    let mut buffer = [0u8; 4];
    let read = |buffer: &mut [u8; 4]| {
        super::super::fs::read([fd as u64, buffer.as_mut_ptr() as u64, 4, 0, 0, 0])
    };
    assert_eq!(read(&mut buffer), -111);
    assert_eq!(read(&mut buffer), -11);
    assert_eq!(super::super::fs::close([fd as u64, 0, 0, 0, 0, 0]), 0);
}

#[test]
fn proxy_scm_receipt_reexport_dup_and_revocation_keep_owner_class() {
    if super::super::fdtab::isolated_kernel_test(
        "sys::net::tests::proxy_scm_receipt_reexport_dup_and_revocation_keep_owner_class",
    ) {
        return;
    }
    use aim_binder_host::{proxy_file, server::Server};
    use std::os::fd::{AsRawFd, IntoRawFd};
    use std::os::unix::net::UnixStream;
    let name = format!("dev.aim.test.proxy-registry.{}", std::process::id());
    let _server = Server::start(&name).unwrap();
    super::super::binder::init(&name).unwrap();
    let path = std::env::temp_dir().join(format!("aim-linux-proxy-scm-{}", std::process::id()));
    let file = std::fs::OpenOptions::new()
        .create_new(true)
        .read(true)
        .write(true)
        .open(&path)
        .unwrap();
    let (owner, capability, worker) = proxy_file::open(file).unwrap();
    let fd = capability.into_raw_fd();
    super::fdtab::insert(fd, super::Kind::ProxyFile);
    let (sender, receiver) = UnixStream::pair().unwrap();
    super::fdtab::publish_guest(fd).unwrap();
    super::fdtab::publish_guest(sender.as_raw_fd()).unwrap();
    super::fdtab::publish_guest(receiver.as_raw_fd()).unwrap();
    let transfer = |fd: i32| {
        super::fdtab::publish_guest(fd).unwrap();
        let mut control = [0u8; 24];
        control[..8].copy_from_slice(&20u64.to_ne_bytes());
        control[8..12].copy_from_slice(&1i32.to_ne_bytes());
        control[12..16].copy_from_slice(&1i32.to_ne_bytes());
        control[16..20].copy_from_slice(&fd.to_ne_bytes());
        let mut payload = [b'x'];
        let iov = libc::iovec {
            iov_base: payload.as_mut_ptr().cast(),
            iov_len: 1,
        };
        let mut msg = super::LinuxMsghdr {
            name: 0,
            namelen: 0,
            _pad: 0,
            iov: &iov as *const _ as u64,
            iovlen: 1,
            control: control.as_mut_ptr() as u64,
            controllen: 24,
            flags: 0,
            _pad2: 0,
        };
        assert_eq!(
            super::sendmsg_one(
                &super::SocketInput::capture(sender.as_raw_fd()).unwrap(),
                &msg,
                0
            ),
            1
        );
        control.fill(0);
        assert_eq!(
            super::recvmsg_one(
                &super::SocketInput::capture(receiver.as_raw_fd()).unwrap(),
                &mut msg as *mut _ as u64,
                super::L_MSG_CMSG_CLOEXEC
            ),
            1
        );
        assert_eq!(msg.flags & super::L_MSG_CTRUNC, 0);
        let received = i32::from_ne_bytes(control[16..20].try_into().unwrap());
        assert!(super::super::proxy_file::is_proxy(received));
        assert!(unsafe { libc::fcntl(received, libc::F_GETFD) } & libc::FD_CLOEXEC != 0);
        received
    };
    let received = transfer(fd);
    super::super::fs::close([fd as u64, 0, 0, 0, 0, 0]);
    let exported = transfer(received);
    let duplicate = super::super::fs::dup([exported as u64, 0, 0, 0, 0, 0]) as i32;
    assert!(super::super::proxy_file::is_proxy(duplicate));
    let bytes = b"typed";
    assert_eq!(
        super::super::fs::write([received as u64, bytes.as_ptr() as u64, 5, 0, 0, 0]),
        5
    );
    assert_eq!(super::super::proxy_file::seek(duplicate, 0, 1), 5);
    owner.revoke();
    assert_eq!(super::super::proxy_file::sync(exported), -1);
    for fd in [received, exported, duplicate] {
        super::super::fs::close([fd as u64, 0, 0, 0, 0, 0]);
    }
    for endpoint in [sender.as_raw_fd(), receiver.as_raw_fd()] {
        super::fdtab::withdraw_guest(endpoint).unwrap();
        super::fdtab::on_close(endpoint);
    }
    drop(worker);
    std::fs::remove_file(path).unwrap();
}
use super::*;

#[test]
fn abstract_names_round_trip() {
    for n in [&b"logd"[..], b"jdwp-control", b"a/b c\0d"] {
        assert_eq!(unescape(&escape(n)), n);
    }
}

#[test]
fn multicast_all_is_recorded_per_socket() {
    if fdtab::isolated_kernel_test("sys::net::tests::multicast_all_is_recorded_per_socket") {
        return;
    }
    let (_view, _directory) = crate::vfs::test_view();
    let fd = socket([L_AF_INET6 as u64, L_SOCK_DGRAM, 0, 0, 0, 0]) as i32;
    assert!(fd >= 0);
    let get = || {
        let (mut v, mut l) = (-1i32, 4u32);
        let r = getsockopt([
            fd as u64,
            IPPROTO_IP,
            L_IP_MULTICAST_ALL,
            &mut v as *mut i32 as u64,
            &mut l as *mut u32 as u64,
            0,
        ]);
        (r, v)
    };
    let set = |v: i32, len: u64| {
        setsockopt([
            fd as u64,
            IPPROTO_IP,
            L_IP_MULTICAST_ALL,
            &v as *const i32 as u64,
            len,
            0,
        ])
    };
    assert_eq!(get(), (0, 1));
    assert_eq!(set(0, 4), 0);
    assert_eq!(get(), (0, 0));
    assert_eq!(set(2, 4), -(EINVAL as i64));
    assert_eq!(set(1, 1), 0);
    assert_eq!(get(), (0, 1));
    assert_eq!(set(0, 0), -(EINVAL as i64));
    fdtab::withdraw_guest(fd).unwrap();
    fdtab::on_close(fd);
    // SAFETY: our socket.
    unsafe { libc::close(fd) };
}

#[test]
fn tcp_user_timeout_round_trips() {
    if fdtab::isolated_kernel_test("sys::net::tests::tcp_user_timeout_round_trips") {
        return;
    }
    // SAFETY: a host socket this test owns.
    let fd = unsafe { libc::socket(libc::AF_INET, libc::SOCK_STREAM, 0) };
    assert!(fd >= 0);
    let prior = match fdtab::get(fd) {
        Some(Kind::Sock(socket)) => match socket.family {
            Family::Inet(_) => "Inet",
            Family::Unix => "Unix",
            Family::Netlink(_) => "Netlink",
            Family::Packet(_) => "Packet",
        },
        Some(_) => "nonSocket",
        None => "none",
    };
    assert_eq!(
        prior,
        "none",
        "fresh native TCP fd inherited unrelated metadata: fd={fd} visible={} hidden={}",
        fdtab::visible(fd),
        fdtab::is_hidden(fd)
    );
    adopt(fd);
    fdtab::publish_guest(fd).unwrap();
    assert!(
        matches!(fdtab::get(fd),Some(Kind::Sock(socket)) if matches!(socket.family,Family::Inet(_))),
        "actual TCP socket did not receive Inet state"
    );
    let get = || {
        let (mut v, mut l) = (-1i32, 4u32);
        let r = getsockopt([
            fd as u64,
            IPPROTO_TCP,
            L_TCP_USER_TIMEOUT,
            &mut v as *mut i32 as u64,
            &mut l as *mut u32 as u64,
            0,
        ]);
        (r, v)
    };
    let set = |v: i32| {
        setsockopt([
            fd as u64,
            IPPROTO_TCP,
            L_TCP_USER_TIMEOUT,
            &v as *const i32 as u64,
            4,
            0,
        ])
    };
    assert_eq!(get(), (0, 0));
    assert_eq!(set(1500), 0);
    assert_eq!(get(), (0, 1500));
    assert_eq!(
        get_int(fd, libc::IPPROTO_TCP, TCP_RXT_CONNDROPTIME),
        Some(2)
    );
    assert_eq!(set(-1), -(EINVAL as i64));
    fdtab::withdraw_guest(fd).unwrap();
    fdtab::on_close(fd);
    // SAFETY: our socket.
    unsafe { libc::close(fd) };
}

#[test]
fn frame_header_round_trips() {
    let c = Cred {
        pid: 42,
        uid: 1036,
        gid: 1037,
    };
    let (len, d) = parse_header(&header(99, c));
    assert_eq!((len, d.pid, d.uid, d.gid), (99, 42, 1036, 1037));
}

#[test]
fn partial_frame_advances_across_empty_vectors_without_moving_the_tail() {
    let mut bytes = [0u8; 12];
    let base = bytes.as_mut_ptr();
    let mut vectors = [(0, 4), (4, 0), (4, 5), (9, 3)].map(|(offset, iov_len)| libc::iovec {
        iov_base: base.wrapping_add(offset).cast(),
        iov_len,
    });
    let tail = vectors.as_ptr().wrapping_add(2);
    let rest = super::advance(&mut vectors, 6);
    assert_eq!(rest.as_ptr(), tail);
    assert_eq!(rest[0].iov_base, base.wrapping_add(6).cast());
    assert_eq!(rest[0].iov_len, 3);
    let rest = super::advance(rest, 3);
    assert_eq!(rest.len(), 1);
    assert_eq!(rest[0].iov_base, base.wrapping_add(9).cast());
    assert!(super::advance(rest, 3).is_empty());
}
