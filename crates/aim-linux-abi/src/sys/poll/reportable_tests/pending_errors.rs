//! Pending socket errors and what clears them.

use super::pidfd::polled_for;
use super::*;

/// An edge-triggered interest reports the error's wakeup once
/// (`ep_poll_callback`), however long it stays pending.
#[test]
fn an_edge_triggered_interest_reports_a_pending_error_once() {
    let _view = crate::vfs::test_view();
    let (fd, connected) = refused(2);
    assert_eq!(connected, 0);
    let edge = watching(fd, 0x1 | 1 << 31);
    assert_eq!(refusal(fd, || waited(edge, 500)), (1, 0x8));
    assert_eq!(waited(edge, 0).0, 0);
    assert_eq!(polled(fd, POLLIN), (1, POLLERR));
    close(&[fd, edge]);
}

/// A queued datagram, a zero-length one included, is EPOLLIN with a
/// pending error's EPOLLERR (`datagram_poll`, `sock_poll`).
#[test]
fn a_queued_datagram_is_readable_with_a_pending_error() {
    let _view = crate::vfs::test_view();
    let peer = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let (fd, connected) = connected_to(2, peer.local_addr().unwrap().port());
    assert_eq!(connected, 0);
    let mut local = [0u8; 16];
    let mut len = 16u32;
    assert_eq!(
        crate::sys::net::getsockname([
            fd as u64,
            local.as_mut_ptr() as u64,
            &mut len as *mut u32 as u64,
            0,
            0,
            0
        ]),
        0
    );
    let port = u16::from_be_bytes([local[2], local[3]]);
    peer.send_to(&[], ("127.0.0.1", port)).unwrap();
    drop(peer);
    let readable = watching(fd, 0x1);
    assert_eq!(waited(readable, 2_000), (1, 0x1));
    assert_eq!(refusal(fd, || polled_for(fd, 0, 500)), (1, POLLERR));
    assert_eq!(polled(fd, POLLIN), (1, POLLIN | POLLERR));
    assert_eq!(waited(readable, 0), (1, 0x1 | 0x8));
    close(&[fd, readable]);
}

/// A datagram queued before a pending error: `sock_poll` reports
/// EPOLLIN and EPOLLERR, and `__skb_try_recv_datagram` returns the
/// error, taking it, before the datagram.
#[test]
fn a_pending_error_is_received_before_a_queued_datagram() {
    let _view = crate::vfs::test_view();
    let peer = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let (fd, connected) = connected_to(2, peer.local_addr().unwrap().port());
    assert_eq!(connected, 0);
    let mut local = [0u8; 16];
    let mut len = 16u32;
    assert_eq!(
        crate::sys::net::getsockname([
            fd as u64,
            local.as_mut_ptr() as u64,
            &mut len as *mut u32 as u64,
            0,
            0,
            0
        ]),
        0
    );
    let port = u16::from_be_bytes([local[2], local[3]]);
    peer.send_to(b"xy", ("127.0.0.1", port)).unwrap();
    drop(peer);
    let readable = watching(fd, 0x1);
    assert_eq!(waited(readable, 2_000), (1, 0x1));
    assert_eq!(refusal(fd, || polled_for(fd, 0, 500)), (1, POLLERR));
    assert_eq!(polled(fd, POLLIN), (1, POLLIN | POLLERR));
    assert_eq!(waited(readable, 0), (1, 0x1 | 0x8));
    let mut buffer = [0u8; 4];
    assert_eq!(received(fd, &mut buffer), -111);
    assert_eq!(polled(fd, POLLIN), (1, POLLIN));
    assert_eq!(waited(readable, 0), (1, 0x1));
    assert_eq!(received(fd, &mut buffer), 2);
    assert_eq!(&buffer[..2], b"xy");
    assert_eq!(received(fd, &mut buffer), -11);
    close(&[fd, readable]);
}

/// A recvmmsg that received a datagram before an error keeps the
/// error for the next call (`do_recvmmsg` writes it back to `sk_err`):
/// poll reports it, and a read returns it once.
#[test]
fn recvmmsg_keeps_an_error_after_a_datagram() {
    let _view = crate::vfs::test_view();
    let peer = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let fd = crate::sys::net::socket([2, 2, 0, 0, 0, 0]);
    assert!(fd >= 0, "socket {fd}");
    let mut address = [0u8; 16];
    address[..2].copy_from_slice(&2u16.to_le_bytes());
    address[2..4].copy_from_slice(&peer.local_addr().unwrap().port().to_be_bytes());
    address[4..8].copy_from_slice(&[127, 0, 0, 1]);
    assert_eq!(
        crate::sys::net::connect([fd as u64, address.as_ptr() as u64, 16, 0, 0, 0]),
        0
    );
    let mut local = [0u8; 16];
    let mut len = 16u32;
    assert_eq!(
        crate::sys::net::getsockname([
            fd as u64,
            local.as_mut_ptr() as u64,
            &mut len as *mut u32 as u64,
            0,
            0,
            0
        ]),
        0
    );
    peer.send_to(
        b"x",
        ("127.0.0.1", u16::from_be_bytes([local[2], local[3]])),
    )
    .unwrap();
    drop(peer);
    // Two struct mmsghdr, each one iovec of a buffer: the first takes
    // the datagram, the second blocks until the error arrives.
    let receiver = std::thread::spawn(move || {
        let mut buffers = [[0u8; 4]; 2];
        let iovs: Vec<[u64; 2]> = buffers
            .iter_mut()
            .map(|b| [b.as_mut_ptr() as u64, b.len() as u64])
            .collect();
        let mut headers = [[0u64; 8]; 2];
        for (header, iov) in headers.iter_mut().zip(&iovs) {
            header[2] = iov.as_ptr() as u64;
            header[3] = 1;
        }
        crate::sys::net::recvmmsg([fd as u64, headers.as_mut_ptr() as u64, 2, 0, 0, 0])
    });
    // The first datagram taken, the receiver blocks for the second.
    while polled(fd, POLLIN) != (0, 0) {
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    std::thread::sleep(std::time::Duration::from_millis(50));
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !receiver.is_finished() && std::time::Instant::now() < deadline {
        let byte = 0u8;
        crate::sys::net::sendto([fd as u64, &byte as *const u8 as u64, 1, 0, 0, 0]);
        std::thread::sleep(std::time::Duration::from_millis(500));
    }
    assert_eq!(receiver.join().unwrap(), 1);
    assert_eq!(polled(fd, POLLIN), (1, POLLERR));
    // A level-triggered interest re-polls the socket each wait; an
    // edge-triggered one has no wakeup to report.
    let level = watching(fd, 0x1);
    let edge = watching(fd, 0x1 | 1 << 31);
    assert_eq!(waited(level, 0), (1, 0x8));
    assert_eq!(waited(level, 0), (1, 0x8));
    assert_eq!(waited(edge, 0).0, 0);
    let mut buffer = [0u8; 4];
    assert_eq!(
        fs::read([fd as u64, buffer.as_mut_ptr() as u64, 4, 0, 0, 0]),
        -111
    );
    assert_eq!(polled(fd, POLLIN), (0, 0));
    assert_eq!(waited(level, 0).0, 0);
    close(&[fd, level, edge]);
}

/// recvmmsg keeps any socket's error after the messages it received
/// (`do_recvmmsg`), a reset TCP connection's included: the next
/// receive returns ECONNRESET, where Darwin's read end of file.
#[test]
fn recvmmsg_keeps_a_tcp_reset_after_the_data() {
    let _view = crate::vfs::test_view();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let (fd, connected) = connected_to(1, listener.local_addr().unwrap().port());
    assert_eq!(connected, -115);
    let (peer, _) = listener.accept().unwrap();
    use std::io::Write;
    (&peer).write_all(b"x").unwrap();
    let linger = libc::linger {
        l_onoff: 1,
        l_linger: 0,
    };
    // SAFETY: setting SO_LINGER on our own socket.
    assert_eq!(
        unsafe {
            libc::setsockopt(
                peer.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_LINGER,
                (&linger as *const libc::linger).cast(),
                std::mem::size_of::<libc::linger>() as u32,
            )
        },
        0
    );
    drop(peer);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    while polled(fd, POLLIN).1 & POLLHUP == 0 && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    let mut buffers = [[0u8; 4]; 2];
    let iovs: Vec<[u64; 2]> = buffers
        .iter_mut()
        .map(|b| [b.as_mut_ptr() as u64, b.len() as u64])
        .collect();
    let mut headers = [[0u64; 8]; 2];
    for (header, iov) in headers.iter_mut().zip(&iovs) {
        header[2] = iov.as_ptr() as u64;
        header[3] = 1;
    }
    assert_eq!(
        crate::sys::net::recvmmsg([fd as u64, headers.as_mut_ptr() as u64, 2, 0, 0, 0]),
        1
    );
    let mut buffer = [0u8; 4];
    assert_eq!(received(fd, &mut buffer), -104);
    assert_eq!(received(fd, &mut buffer), 0);
    close(&[fd]);
}

/// A reset with data queued: `tcp_reset` sets ECONNRESET and
/// `tcp_done` shuts the socket both ways, so it polls IN, OUT, HUP and
/// ERR, and stays readable once SO_ERROR took the error.
#[test]
fn a_reset_with_data_queued_is_readable_and_pollerr() {
    let _view = crate::vfs::test_view();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let (fd, connected) = connected_to(1, listener.local_addr().unwrap().port());
    assert_eq!(connected, -115);
    let (peer, _) = listener.accept().unwrap();
    use std::io::Write;
    (&peer).write_all(b"x").unwrap();
    let linger = libc::linger {
        l_onoff: 1,
        l_linger: 0,
    };
    // SAFETY: setting SO_LINGER on our own socket.
    assert_eq!(
        unsafe {
            libc::setsockopt(
                peer.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_LINGER,
                (&linger as *const libc::linger).cast(),
                std::mem::size_of::<libc::linger>() as u32,
            )
        },
        0
    );
    drop(peer);
    let both = watching(fd, 0x1 | 0x4);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    while waited(both, 0).1 & 0x8 == 0 && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert_eq!(waited(both, 0), (1, 0x1 | 0x4 | 0x8 | 0x10));
    assert_eq!(
        polled(fd, POLLIN | POLLOUT),
        (1, POLLIN | POLLOUT | POLLERR | POLLHUP)
    );
    let mut error = [0i32; 2];
    let mut len = 4u32;
    assert_eq!(
        crate::sys::net::getsockopt([
            fd as u64,
            1,
            4,
            error.as_mut_ptr() as u64,
            &mut len as *mut u32 as u64,
            0,
        ]),
        0
    );
    assert_eq!(error[0], 104);
    assert_eq!(waited(both, 0), (1, 0x1 | 0x4 | 0x10));
    assert_eq!(
        polled(fd, POLLIN | POLLOUT),
        (1, POLLIN | POLLOUT | POLLHUP)
    );
    close(&[fd, both]);
}

/// An AF_UNIX socket has no pending error: poll and epoll report its
/// readiness alone.
#[test]
fn a_unix_socket_reports_no_error() {
    let _view = crate::vfs::test_view();
    let mut pair = [0i32; 2];
    assert_eq!(
        crate::sys::net::socketpair([1, 1 | O_NONBLOCK, 0, pair.as_mut_ptr() as u64, 0, 0]),
        0
    );
    let (fd, other) = (pair[0] as i64, pair[1] as i64);
    let byte = 0u8;
    assert_eq!(
        crate::sys::net::sendto([other as u64, &byte as *const u8 as u64, 1, 0, 0, 0]),
        1
    );
    let both = watching(fd, 0x1 | 0x4);
    assert_eq!(waited(both, 0), (1, 0x1 | 0x4));
    assert_eq!(polled(fd, POLLIN | POLLOUT), (1, POLLIN | POLLOUT));
    assert_eq!(polled(fd, 0), (0, 0));
    let mut buffer = [0u8; 4];
    assert_eq!(received(fd, &mut buffer), 1);
    assert_eq!(waited(both, 0), (1, 0x4));
    assert_eq!(polled(fd, POLLIN), (0, 0));
    close(&[fd, other, both]);
}

/// `sock_poll` reports EPOLLERR while `sk_err` is set, here by the
/// ICMP port unreachable a connected UDP socket's send draws, whatever
/// was asked and without EPOLLIN for an empty queue (`datagram_poll`);
/// the next receive returns ECONNREFUSED once and clears it, and
/// SO_ERROR reads and clears it the same way (LTP-style).
#[test]
fn a_pending_datagram_error_is_pollerr_until_returned() {
    let _view = crate::vfs::test_view();
    for consume in ["recv", "SO_ERROR"] {
        let (fd, connected) = refused(2);
        assert_eq!(connected, 0);
        let readable = watching(fd, 0x1);
        let eventless = watching(fd, 0);
        let writable = watching(fd, 0x4);
        assert_eq!(refusal(fd, || waited(readable, 500)), (1, 0x8), "{consume}");
        assert_eq!(waited(readable, 0), (1, 0x8));
        assert_eq!(waited(eventless, 0), (1, 0x8));
        assert_eq!(waited(writable, 0), (1, 0x4 | 0x8));
        assert_eq!(polled(fd, 0), (1, POLLERR));
        assert_eq!(polled(fd, POLLIN | POLLRDNORM), (1, POLLERR));
        assert_eq!(polled(fd, POLLOUT), (1, POLLOUT | POLLERR));
        if consume == "recv" {
            let mut buffer = [0u8; 4];
            assert_eq!(received(fd, &mut buffer), -111);
            assert_eq!(received(fd, &mut buffer), -(crate::errno::EAGAIN as i64));
        } else {
            let mut error = [0i32; 2];
            let mut len = 4u32;
            let get = |error: &mut [i32; 2], len: &mut u32| {
                crate::sys::net::getsockopt([
                    fd as u64,
                    1,
                    4,
                    error.as_mut_ptr() as u64,
                    len as *mut u32 as u64,
                    0,
                ])
            };
            assert_eq!(get(&mut error, &mut len), 0);
            assert_eq!(error[0], 111);
            assert_eq!(get(&mut error, &mut len), 0);
            assert_eq!(error[0], 0);
        }
        assert_eq!(waited(readable, 0).0, 0);
        assert_eq!(waited(eventless, 0).0, 0);
        assert_eq!(waited(writable, 0), (1, 0x4));
        assert_eq!(polled(fd, 0), (0, 0));
        assert_eq!(polled(fd, POLLIN), (0, 0));
        assert_eq!(polled(fd, POLLOUT), (1, POLLOUT));
        close(&[fd, readable, eventless, writable]);
    }
}
