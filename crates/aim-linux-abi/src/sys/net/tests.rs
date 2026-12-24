/// A fork child's copy of a socket without an inode record, which has no
/// state to share, keeps the shutdowns recorded where Darwin's failed and
/// the error a recvmmsg kept.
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

/// An error a recvmmsg kept wakes no edge-triggered interest, but comes with
/// the next event of one (`ep_send_events` polls anew).
#[test]
fn a_kept_error_comes_with_the_next_edge() {
    use super::*;
    use crate::sys::epoll::{epoll_create1, epoll_ctl, epoll_pwait};
    let _view = crate::vfs::test_view();
    let mut pair = [0i32; 2];
    let ty = L_SOCK_DGRAM | L_SOCK_CLOEXEC;
    assert_eq!(socketpair([1, ty, 0, pair.as_mut_ptr() as u64, 0, 0]), 0);
    let (fd, peer) = (pair[0] as u64, pair[1] as u64);
    let epfd = epoll_create1([0o2000000, 0, 0, 0, 0, 0]) as u64;
    // EPOLLIN | EPOLLET, then the data.
    let interest = [0x8000_0001u32, 0, 7, 0];
    assert_eq!(epoll_ctl([epfd, 1, fd, interest.as_ptr() as u64, 0, 0]), 0);
    let wait = || {
        let mut event = [0u32; 4];
        let n = epoll_pwait([epfd, event.as_mut_ptr() as u64, 1, 0, 0, 8]);
        (n, event[0])
    };
    let Some(Kind::Sock(s)) = fdtab::get(fd as i32) else {
        panic!("no socket");
    };
    s.kept_error.store(104, Ordering::Relaxed);
    assert_eq!(wait(), (0, 0));
    assert_eq!(sendto([peer, b"q".as_ptr() as u64, 1, 0, 0, 0]), 1);
    assert_eq!(wait(), (1, 0x1 | 0x8));
    for fd in [fd, peer, epfd] {
        assert_eq!(super::super::fs::close([fd, 0, 0, 0, 0, 0]), 0);
    }
}

/// A socket received again is the same socket: what one description takes or
/// sets, the other finds, and a new socket starts without any of it.
#[test]
fn a_received_socket_shares_its_state_and_a_new_one_none() {
    use super::*;
    if fdtab::isolated_kernel_test(
        "sys::net::tests::a_received_socket_shares_its_state_and_a_new_one_none",
    ) {
        return;
    }
    let _view = crate::vfs::test_view();
    let close = |fd: i32| assert_eq!(super::super::fs::close([fd as u64, 0, 0, 0, 0, 0]), 0);
    let state = |fd: i32| match fdtab::get(fd) {
        Some(Kind::Sock(s)) => s,
        _ => panic!("no socket"),
    };
    let fd = socket([1, 1 | 0o2000000, 0, 0, 0, 0]) as i32;
    let sent = state(fd);
    sent.kept_error.store(104, Ordering::Relaxed);
    sent.local.set(Some(b"name"));
    let export = export_socket_pinned(fdtab::pin_guest(fd).unwrap()).unwrap();
    // SAFETY: a descriptor of this test's own.
    let copy = unsafe { libc::fcntl(export.backing_fd, libc::F_DUPFD_CLOEXEC, 0) };
    adopt(copy);
    install_socket_receipt(copy, export.receipt).unwrap();
    fdtab::publish_guest(copy).unwrap();
    drop(export);
    let received = state(copy);
    assert!(received.same(&sent));
    assert_eq!(received.local.get().as_deref(), Some(&b"name"[..]));
    let error = |fd: i32| {
        let (mut value, mut size) = (0i32, 4u32);
        let (value_at, size_at) = (&raw mut value as u64, &raw mut size as u64);
        assert_eq!(getsockopt([fd as u64, 1, 4, value_at, size_at, 0]), 0);
        value
    };
    assert_eq!([error(copy), error(fd)], [104, 0]);
    let index = received.state.shared.get().unwrap().index();
    drop((sent, received));
    close(fd);
    close(copy);
    let next = socket([1, 1 | 0o2000000, 0, 0, 0, 0]) as i32;
    let fresh = state(next);
    assert_eq!(fresh.state.shared.get().unwrap().index(), index);
    assert_eq!(fresh.local.get(), None);
    drop(fresh);
    close(next);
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

/// Threads that send or receive on one datagram socket with MSG_DONTWAIT
/// take turns: EAGAIN means a full or an empty queue only.
#[test]
fn concurrent_datagram_calls_do_not_fail_for_each_other() {
    use super::*;
    const DONTWAIT: u64 = 0x40;
    const EACH: usize = 100;
    let _view = crate::vfs::test_view();
    let mut unix = [0i32; 2];
    let made = socketpair([1, 2 | 0o2000000, 0, unix.as_mut_ptr() as u64, 0, 0]);
    assert_eq!(made, 0);
    let udp = [0; 2].map(|_| socket([2, 2 | 0o2000000, 0, 0, 0, 0]) as i32);
    let mut address = [0u8; 16];
    address[0] = 2;
    address[4..8].copy_from_slice(&[127, 0, 0, 1]);
    let (at, mut len) = (address.as_mut_ptr() as u64, 16u32);
    assert_eq!(bind([udp[1] as u64, at, 16, 0, 0, 0]), 0);
    assert_eq!(
        getsockname([udp[1] as u64, at, (&raw mut len) as u64, 0, 0, 0]),
        0
    );
    assert_eq!(connect([udp[0] as u64, at, 16, 0, 0, 0]), 0);
    for [sender, receiver] in [unix, udp] {
        let four = |call: &(dyn Fn() -> i64 + Sync)| {
            std::thread::scope(|scope| {
                let calls = [(); 4].map(|_| scope.spawn(|| [(); EACH].map(|_| call())));
                calls.map(|thread| thread.join().unwrap()).concat()
            })
        };
        for _ in 0..20 {
            let line = [7u8; 64];
            let sent = four(&|| sendto([sender as u64, line.as_ptr() as u64, 64, DONTWAIT, 0, 0]));
            assert!(sent.iter().all(|&r| r == 64), "{sent:?}");
            let received = four(&|| {
                let mut buffer = [0u8; 64];
                recvfrom([
                    receiver as u64,
                    buffer.as_mut_ptr() as u64,
                    64,
                    DONTWAIT,
                    0,
                    0,
                ])
            });
            assert!(received.iter().all(|&r| r == 64), "{received:?}");
        }
        for fd in [sender, receiver] {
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

use super::address::parse_header;
use super::create::Cred;
use super::options::{IPPROTO_IP, L_IP_MULTICAST_ALL, L_TCP_USER_TIMEOUT, TCP_RXT_CONNDROPTIME};
use super::query_options::RCV_SHUTDOWN;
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
    let rest = super::send::advance(&mut vectors, 6);
    assert_eq!(rest.as_ptr(), tail);
    assert_eq!(rest[0].iov_base, base.wrapping_add(6).cast());
    assert_eq!(rest[0].iov_len, 3);
    let rest = super::send::advance(rest, 3);
    assert_eq!(rest.len(), 1);
    assert_eq!(rest[0].iov_base, base.wrapping_add(9).cast());
    assert!(super::send::advance(rest, 3).is_empty());
}
