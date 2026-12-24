//! Unix sockets and their peers' closes.

use super::pidfd::polled_for;
use super::*;

/// An abstract AF_UNIX address for `name`, with its length.
fn abstract_name(name: &str) -> (Vec<u8>, u64) {
    let mut address = 1u16.to_le_bytes().to_vec();
    address.push(0);
    address.extend_from_slice(name.as_bytes());
    let len = address.len() as u64;
    (address, len)
}

/// `unix_poll` and `unix_dgram_poll`: an AF_UNIX stream or seqpacket
/// socket never connected, bound or after a refused connect, is
/// `TCP_CLOSE`, so hung up and writable (with POLLWRBAND,
/// `unix_writable`) to poll, select and epoll, at once whatever the
/// timeout, and also readable once shut for receiving, which
/// `unix_shutdown` records and succeeds at; a listening one only
/// readable once a connection is queued,
/// and never writable; a connected one writable, and after its peer's
/// close also readable and hung up (`SHUTDOWN_MASK`).
#[test]
fn an_unconnected_unix_connection_socket_is_hung_up_and_writable() {
    // A child a test running in parallel forks holds every host
    // socket, close-on-exec or not, until it execs or exits: the
    // closed peer with them.
    if crate::sys::fdtab::isolated_kernel_test(
        "sys::poll::reportable_tests::unix_sockets::an_unconnected_unix_connection_socket_is_hung_up_and_writable",
    ) {
        return;
    }
    let _view = crate::vfs::test_view();
    const EPOLLIN: u64 = 0x1;
    const EPOLLOUT: u64 = 0x4;
    const EPOLLHUP: u64 = 0x10;
    const EPOLLET: u32 = 1 << 31;
    const EPOLLONESHOT: u32 = 1 << 30;
    let unconnected = POLLOUT | POLLWRNORM | POLLWRBAND | POLLHUP;
    for ty in [1u64, 5] {
        let socket = || {
            let fd = crate::sys::net::socket([1, ty | O_NONBLOCK | O_CLOEXEC, 0, 0, 0, 0]);
            assert!(fd >= 0, "socket {fd}");
            fd
        };
        let fd = socket();
        assert_eq!(polled(fd, ALL), (1, unconnected), "type {ty}");
        assert_eq!(polled(fd, 0), (1, POLLHUP), "type {ty}");
        assert_eq!(polled_for(fd, POLLIN, 60_000), (1, POLLHUP), "type {ty}");
        assert_eq!(selected(fd), (2, true, true), "type {ty}");
        for (events, fired) in [(0x1 | 0x4, EPOLLOUT | EPOLLHUP), (0, EPOLLHUP)] {
            let level = watching(fd, events);
            assert_eq!(waited(level, 60_000), (1, fired), "type {ty}");
            assert_eq!(waited(level, 0), (1, fired), "type {ty}");
            let edge = watching(fd, events | EPOLLET);
            assert_eq!(waited(edge, 0), (1, fired), "type {ty}");
            assert_eq!(waited(edge, 0).0, 0, "type {ty}");
            let once = watching(fd, events | EPOLLONESHOT);
            assert_eq!(waited(once, 0), (1, fired), "type {ty}");
            assert_eq!(waited(once, 0).0, 0, "type {ty}");
            close(&[level, edge, once]);
        }
        let shut = socket();
        assert_eq!(crate::sys::net::shutdown([shut as u64, 0, 0, 0, 0, 0]), 0);
        assert_eq!(
            polled(shut, ALL | POLLRDHUP),
            (1, POLLIN | POLLRDNORM | POLLRDHUP | unconnected),
            "type {ty}"
        );
        close(&[shut]);
        let (absent, len) = abstract_name(&format!("aim-poll-absent-{}-{ty}", std::process::id()));
        assert_eq!(
            crate::sys::net::connect([fd as u64, absent.as_ptr() as u64, len, 0, 0, 0]),
            -111
        );
        assert_eq!(polled(fd, ALL), (1, unconnected), "type {ty}");
        let (name, len) = abstract_name(&format!("aim-poll-unix-{}-{ty}", std::process::id()));
        assert_eq!(
            crate::sys::net::bind([fd as u64, name.as_ptr() as u64, len, 0, 0, 0]),
            0
        );
        assert_eq!(polled(fd, ALL), (1, unconnected), "type {ty}");
        assert_eq!(crate::sys::net::listen([fd as u64, 4, 0, 0, 0, 0]), 0);
        let both = watching(fd, 0x1 | 0x4);
        assert_eq!(polled(fd, ALL), (0, 0), "type {ty}");
        assert_eq!(selected(fd), (0, false, false), "type {ty}");
        assert_eq!(waited(both, 0).0, 0, "type {ty}");
        let client = socket();
        assert_eq!(
            crate::sys::net::connect([client as u64, name.as_ptr() as u64, len, 0, 0, 0]),
            0
        );
        assert_eq!(polled(fd, ALL), (1, POLLIN | POLLRDNORM), "type {ty}");
        assert_eq!(waited(both, 0), (1, EPOLLIN), "type {ty}");
        assert_eq!(
            polled(client, ALL),
            (1, POLLOUT | POLLWRNORM | POLLWRBAND),
            "type {ty}"
        );
        let accepted = crate::sys::net::accept4([fd as u64, 0, 0, O_NONBLOCK | O_CLOEXEC, 0, 0]);
        assert!(accepted >= 0, "accept {accepted}");
        close(&[accepted]);
        let hung = watching(client, 0x1 | 0x4);
        assert_eq!(
            polled(client, ALL | POLLRDHUP),
            (1, POLLIN | POLLRDNORM | POLLRDHUP | unconnected),
            "type {ty}"
        );
        assert_eq!(selected(client), (2, true, true), "type {ty}");
        assert_eq!(
            waited(hung, 0),
            (1, EPOLLIN | EPOLLOUT | EPOLLHUP),
            "type {ty}"
        );
        close(&[client, hung, fd, both]);
    }
}

/// `unix_shutdown` succeeds in every state, records the shutdown and
/// wakes the waiters, where Darwin's fails with ENOTCONN for an
/// unconnected datagram socket, a listening one and a socketpair end
/// whose peer closed: shut for receiving it polls readable and RDHUP,
/// both ways also hung up (`unix_poll`, `unix_dgram_poll`).
#[test]
fn a_unix_shutdown_succeeds_in_every_state() {
    let _view = crate::vfs::test_view();
    const EPOLLET: u32 = 1 << 31;
    let read = POLLIN | POLLRDNORM | POLLRDHUP;
    let writable = POLLOUT | POLLWRNORM | POLLWRBAND;
    let shutdown = |fd: i64, how: u64| crate::sys::net::shutdown([fd as u64, how, 0, 0, 0, 0]);
    let dgram = crate::sys::net::socket([1, 2 | O_NONBLOCK, 0, 0, 0, 0]);
    let edge = watching(dgram, 0x1 | 0x2000 | EPOLLET);
    let level = watching(dgram, 0x1);
    assert_eq!(waited(level, 0).0, 0);
    assert_eq!(shutdown(dgram, 0), 0);
    assert_eq!(polled(dgram, ALL | POLLRDHUP), (1, read | writable));
    assert_eq!(selected(dgram), (2, true, true));
    assert_eq!(waited(level, 0), (1, 0x1));
    assert_eq!(waited(level, 0), (1, 0x1));
    assert_eq!(waited(edge, 0), (1, 0x1 | 0x2000));
    assert_eq!(waited(edge, 0).0, 0);
    // Shut for receiving, a receive that would wait reads end of
    // file, a non-blocking one fails with EAGAIN
    // (`__unix_dgram_recvmsg`).
    let mut buffer = [0u8; 4];
    assert_eq!(received(dgram, &mut buffer), -11);
    let blocking = crate::sys::net::socket([1, 2 | O_CLOEXEC, 0, 0, 0, 0]);
    let timeout = [1i64, 0];
    assert_eq!(
        crate::sys::net::setsockopt([blocking as u64, 1, 20, timeout.as_ptr() as u64, 16, 0]),
        0
    );
    assert_eq!(shutdown(blocking, 0), 0);
    assert_eq!(received(blocking, &mut buffer), 0);
    close(&[blocking]);
    assert_eq!(shutdown(dgram, 1), 0);
    assert_eq!(
        polled(dgram, ALL | POLLRDHUP),
        (1, read | writable | POLLHUP)
    );
    assert_eq!(waited(edge, 0), (1, 0x1 | 0x2000 | 0x10));
    close(&[dgram, edge, level]);

    let listener = crate::sys::net::socket([1, 1 | O_NONBLOCK, 0, 0, 0, 0]);
    let (name, len) = abstract_name(&format!("aim-poll-shut-{}", std::process::id()));
    assert_eq!(
        crate::sys::net::bind([listener as u64, name.as_ptr() as u64, len, 0, 0, 0]),
        0
    );
    assert_eq!(crate::sys::net::listen([listener as u64, 4, 0, 0, 0, 0]), 0);
    assert_eq!(polled(listener, ALL), (0, 0));
    // `unix_stream_read_generic`: not connected is EINVAL.
    assert_eq!(received(listener, &mut buffer), -22);
    assert_eq!(shutdown(listener, 2), 0);
    assert_eq!(received(listener, &mut buffer), -22);
    assert_eq!(polled(listener, ALL | POLLRDHUP), (1, read | POLLHUP));
    let both = watching(listener, 0x1 | 0x4);
    assert_eq!(waited(both, 0), (1, 0x1 | 0x10));
    close(&[listener, both]);

    let mut pair = [0i32; 2];
    assert_eq!(
        crate::sys::net::socketpair([1, 1 | O_NONBLOCK, 0, pair.as_mut_ptr() as u64, 0, 0]),
        0
    );
    close(&[pair[1] as i64]);
    assert_eq!(shutdown(pair[0] as i64, 2), 0);
    close(&[pair[0] as i64]);
}

/// `unix_dgram_poll`: an AF_UNIX datagram socket is never hung up for
/// being unconnected.
#[test]
fn an_unconnected_unix_datagram_socket_is_writable() {
    let _view = crate::vfs::test_view();
    let fd = crate::sys::net::socket([1, 2 | O_NONBLOCK, 0, 0, 0, 0]);
    assert!(fd >= 0, "socket {fd}");
    assert_eq!(polled(fd, ALL), (1, POLLOUT | POLLWRNORM | POLLWRBAND));
    assert_eq!(selected(fd), (1, false, true));
    let both = watching(fd, 0x1 | 0x4);
    assert_eq!(waited(both, 0), (1, 0x4));
    close(&[fd, both]);
}

/// EPOLLWRBAND is a writable datagram or AF_UNIX socket's
/// (`sock_writeable`, `unix_writable`), asked alone or with EPOLLOUT;
/// never a TCP socket's or a pipe's (`tcp_poll`, `pipe_poll`).
#[test]
fn epoll_reports_wrband_as_linux_poll_does() {
    let _view = crate::vfs::test_view();
    const EPOLLOUT: u32 = 0x4;
    const EPOLLWRBAND: u32 = 0x200;
    let udp = crate::sys::net::socket([2, 2 | O_NONBLOCK, 0, 0, 0, 0]);
    let mut pair = [0i32; 2];
    assert_eq!(
        crate::sys::net::socketpair([1, 1 | O_NONBLOCK, 0, pair.as_mut_ptr() as u64, 0, 0]),
        0
    );
    for fd in [udp, pair[0] as i64] {
        for events in [EPOLLOUT | EPOLLWRBAND, EPOLLWRBAND] {
            let ep = watching(fd, events);
            assert_eq!(waited(ep, 0), (1, events as u64), "fd {fd}: {events:#x}");
            close(&[ep]);
        }
    }
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let (tcp, connected) = connected_to(1, listener.local_addr().unwrap().port());
    assert_eq!(connected, -115);
    let (_peer, _) = listener.accept().unwrap();
    let ep = watching(tcp, EPOLLOUT | EPOLLWRBAND);
    assert_eq!(waited(ep, 2_000), (1, EPOLLOUT as u64));
    let band = watching(tcp, EPOLLWRBAND);
    assert_eq!(waited(band, 0), (0, 0));
    let mut pipe = [0i32; 2];
    assert_eq!(
        fs::pipe2([pipe.as_mut_ptr() as u64, O_CLOEXEC, 0, 0, 0, 0]),
        0
    );
    let pipe_band = watching(pipe[1] as i64, EPOLLWRBAND);
    assert_eq!(waited(pipe_band, 0), (0, 0));
    close(&[
        udp,
        pair[0] as i64,
        pair[1] as i64,
        tcp,
        ep,
        band,
        pipe[0] as i64,
        pipe[1] as i64,
        pipe_band,
    ]);
}

/// An AF_UNIX datagram socketpair half whose peer closed has no error
/// on Linux: it polls writable, and readable only for what is queued;
/// a receive returns that, and then EAGAIN; and its next send fails
/// with ECONNREFUSED, which disconnects it, the one after with ENOTCONN
/// (`unix_dgram_sendmsg`).
#[test]
fn a_unix_datagram_survivor_of_its_peer_is_not_pollerr() {
    // A child a test running in parallel forks holds the closed peer.
    if crate::sys::fdtab::isolated_kernel_test(
        "sys::poll::reportable_tests::unix_sockets::a_unix_datagram_survivor_of_its_peer_is_not_pollerr",
    ) {
        return;
    }
    let _view = crate::vfs::test_view();
    let writable = POLLOUT | POLLWRNORM | POLLWRBAND;
    let send = |fd: i64| crate::sys::net::sendto([fd as u64, b"x".as_ptr() as u64, 1, 0, 0, 0]);
    for queued in [true, false] {
        let mut pair = [0i32; 2];
        assert_eq!(
            crate::sys::net::socketpair([
                1,
                2 | O_NONBLOCK | O_CLOEXEC,
                0,
                pair.as_mut_ptr() as u64,
                0,
                0
            ]),
            0
        );
        let (fd, peer) = (pair[0] as i64, pair[1] as i64);
        if queued {
            assert_eq!(send(peer), 1);
        }
        let readable = watching(fd, 0x1);
        let both = watching(fd, 0x1 | 0x4);
        close(&[peer]);
        let (revents, events) = if queued {
            (POLLIN | POLLRDNORM | writable, 0x1 | 0x4)
        } else {
            (writable, 0x4)
        };
        assert_eq!(polled(fd, ALL), (1, revents), "queued {queued}");
        assert_eq!(waited(both, 0), (1, events), "queued {queued}");
        assert_eq!(waited(readable, 0).0, queued as i64, "queued {queued}");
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
        assert_eq!(error[0], 0, "queued {queued}");
        let mut buffer = [0u8; 4];
        if queued {
            assert_eq!(received(fd, &mut buffer), 1);
        }
        assert_eq!(received(fd, &mut buffer), -11, "queued {queued}");
        assert_eq!(send(fd), -111, "queued {queued}");
        assert_eq!(send(fd), -107, "queued {queued}");
        close(&[fd, readable, both]);
    }
    let fresh = crate::sys::net::socket([1, 2 | O_NONBLOCK, 0, 0, 0, 0]);
    assert_eq!(send(fresh), -107);
    close(&[fresh]);
}

/// An AF_UNIX datagram socketpair end, close-on-exec, as (end, peer).
fn unix_datagram_pair(nonblocking: bool) -> (i64, i64) {
    let mut pair = [0i32; 2];
    let flags = O_CLOEXEC | if nonblocking { O_NONBLOCK } else { 0 };
    assert_eq!(
        crate::sys::net::socketpair([1, 2 | flags, 0, pair.as_mut_ptr() as u64, 0, 0]),
        0
    );
    (pair[0] as i64, pair[1] as i64)
}

/// The peer of an AF_UNIX datagram socket closing while its receive
/// waits is no error: the receive waits on, to its timeout
/// (`__unix_dgram_recvmsg`), and the next send fails with ECONNREFUSED,
/// as one sent first does.
#[test]
fn a_unix_datagram_receive_waits_past_its_peers_close() {
    // A child a test running in parallel forks holds the closed peer.
    if crate::sys::fdtab::isolated_kernel_test(
        "sys::poll::reportable_tests::unix_sockets::a_unix_datagram_receive_waits_past_its_peers_close",
    ) {
        return;
    }
    let _view = crate::vfs::test_view();
    let send = |fd: i64| crate::sys::net::sendto([fd as u64, b"x".as_ptr() as u64, 1, 0, 0, 0]);
    let (fd, peer) = unix_datagram_pair(false);
    let timeout = [0i64, 500_000];
    assert_eq!(
        crate::sys::net::setsockopt([fd as u64, 1, 20, timeout.as_ptr() as u64, 16, 0]),
        0
    );
    let closer = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(100));
        close(&[peer]);
    });
    let started = std::time::Instant::now();
    let mut buffer = [0u8; 4];
    assert_eq!(received(fd, &mut buffer), -11);
    assert!(started.elapsed() >= std::time::Duration::from_millis(450));
    closer.join().unwrap();
    assert_eq!(send(fd), -111);
    assert_eq!(send(fd), -107);
    close(&[fd]);
    // A send first, with nothing having looked at the socket.
    let (fd, peer) = unix_datagram_pair(true);
    close(&[peer]);
    assert_eq!(send(fd), -111);
    assert_eq!(send(fd), -107);
    close(&[fd]);
}

/// The ECONNREFUSED send of an AF_UNIX datagram socket whose peer
/// closed disconnects it and drops what it had queued
/// (`unix_dgram_disconnected`); a connect to a new peer, or of
/// AF_UNSPEC, forgets the peer that closed.
#[test]
fn a_unix_datagram_disconnect_forgets_its_closed_peer() {
    // A child a test running in parallel forks holds the closed peer.
    if crate::sys::fdtab::isolated_kernel_test(
        "sys::poll::reportable_tests::unix_sockets::a_unix_datagram_disconnect_forgets_its_closed_peer",
    ) {
        return;
    }
    let _view = crate::vfs::test_view();
    let send = |fd: i64| crate::sys::net::sendto([fd as u64, b"x".as_ptr() as u64, 1, 0, 0, 0]);
    let mut buffer = [0u8; 4];
    let (fd, peer) = unix_datagram_pair(true);
    assert_eq!(send(peer), 1);
    close(&[peer]);
    assert_eq!(send(fd), -111);
    assert_eq!(received(fd, &mut buffer), -11);
    close(&[fd]);

    let (fd, peer) = unix_datagram_pair(true);
    close(&[peer]);
    assert_eq!(polled(fd, POLLOUT), (1, POLLOUT));
    let other = crate::sys::net::socket([1, 2 | O_NONBLOCK | O_CLOEXEC, 0, 0, 0, 0]);
    let (name, len) = abstract_name(&format!("aim-poll-reconnect-{}", std::process::id()));
    assert_eq!(
        crate::sys::net::bind([other as u64, name.as_ptr() as u64, len, 0, 0, 0]),
        0
    );
    assert_eq!(
        crate::sys::net::connect([fd as u64, name.as_ptr() as u64, len, 0, 0, 0]),
        0
    );
    assert_eq!(send(fd), 1);
    assert_eq!(received(other, &mut buffer), 1);
    close(&[fd, other]);

    let (fd, peer) = unix_datagram_pair(true);
    close(&[peer]);
    assert_eq!(polled(fd, POLLOUT), (1, POLLOUT));
    let unspec = [0u8; 16];
    assert_eq!(
        crate::sys::net::connect([fd as u64, unspec.as_ptr() as u64, 16, 0, 0, 0]),
        0
    );
    assert_eq!(send(fd), -107);
    close(&[fd]);
}

/// A peeking receive takes no datagram, nor Darwin's socket error for
/// an AF_UNIX datagram peer's close, which is none on Linux: it fails
/// with EAGAIN, as the next does.
#[test]
fn a_unix_datagram_peek_past_its_peers_close_is_eagain() {
    if crate::sys::fdtab::isolated_kernel_test(
        "sys::poll::reportable_tests::unix_sockets::a_unix_datagram_peek_past_its_peers_close_is_eagain",
    ) {
        return;
    }
    let _view = crate::vfs::test_view();
    const MSG_PEEK: u64 = 2;
    const MSG_DONTWAIT: u64 = 0x40;
    let (fd, peer) = unix_datagram_pair(false);
    close(&[peer]);
    let mut buffer = [0u8; 4];
    let peek = |buffer: &mut [u8; 4]| {
        crate::sys::net::recvfrom([
            fd as u64,
            buffer.as_mut_ptr() as u64,
            4,
            MSG_PEEK | MSG_DONTWAIT,
            0,
            0,
        ])
    };
    assert_eq!(peek(&mut buffer), -11);
    assert_eq!(peek(&mut buffer), -11);
    close(&[fd]);
}

/// `unix_dgram_connect` to a new peer, or of AF_UNSPEC, drops what the
/// socket queued from the old one (`unix_dgram_disconnected`); to the
/// same peer, nothing.
#[test]
fn a_unix_datagram_connect_to_another_peer_drops_its_queue() {
    let _view = crate::vfs::test_view();
    let send = |fd: i64| crate::sys::net::sendto([fd as u64, b"x".as_ptr() as u64, 1, 0, 0, 0]);
    let socket = || crate::sys::net::socket([1, 2 | O_NONBLOCK | O_CLOEXEC, 0, 0, 0, 0]);
    let bound = |fd: i64, name: &str| {
        let (address, len) = abstract_name(&format!("{name}-{}", std::process::id()));
        assert_eq!(
            crate::sys::net::bind([fd as u64, address.as_ptr() as u64, len, 0, 0, 0]),
            0
        );
        (address, len)
    };
    let connect = |fd: i64, (address, len): &(Vec<u8>, u64)| {
        crate::sys::net::connect([fd as u64, address.as_ptr() as u64, *len, 0, 0, 0])
    };
    let mut buffer = [0u8; 4];
    let fd = socket();
    let own = bound(fd, "aim-poll-queue-own");
    let (first, second) = (socket(), socket());
    let first_name = bound(first, "aim-poll-queue-first");
    let second_name = bound(second, "aim-poll-queue-second");
    assert_eq!(connect(first, &own), 0);
    assert_eq!(connect(fd, &first_name), 0);
    assert_eq!(send(first), 1);
    assert_eq!(connect(fd, &first_name), 0);
    assert_eq!(received(fd, &mut buffer), 1);
    assert_eq!(send(first), 1);
    assert_eq!(connect(fd, &second_name), 0);
    assert_eq!(received(fd, &mut buffer), -11);
    // An error to the old peer, which was connected back.
    assert_eq!(send(first), -104);
    assert_eq!(connect(fd, &first_name), 0);
    assert_eq!(send(first), 1);
    let unspec = [0u8; 16];
    assert_eq!(
        crate::sys::net::connect([fd as u64, unspec.as_ptr() as u64, 16, 0, 0, 0]),
        0
    );
    assert_eq!(received(fd, &mut buffer), -11);
    close(&[fd, first, second]);
}

/// A connect, or one of AF_UNSPEC, drops an AF_UNIX datagram socket's
/// queue when its peer closed too: Linux's `unix_peer` still holds the
/// peer, though Darwin disconnected from it (`unix_dgram_disconnected`).
#[test]
fn a_unix_datagram_connect_after_its_peers_close_drops_its_queue() {
    if crate::sys::fdtab::isolated_kernel_test(
        "sys::poll::reportable_tests::unix_sockets::a_unix_datagram_connect_after_its_peers_close_drops_its_queue",
    ) {
        return;
    }
    let _view = crate::vfs::test_view();
    let send = |fd: i64| crate::sys::net::sendto([fd as u64, b"x".as_ptr() as u64, 1, 0, 0, 0]);
    let other = crate::sys::net::socket([1, 2 | O_NONBLOCK | O_CLOEXEC, 0, 0, 0, 0]);
    let (name, len) = abstract_name(&format!("aim-poll-after-close-{}", std::process::id()));
    assert_eq!(
        crate::sys::net::bind([other as u64, name.as_ptr() as u64, len, 0, 0, 0]),
        0
    );
    let unspec = [0u8; 16];
    let mut buffer = [0u8; 4];
    for (to, to_len) in [(name.as_ptr(), len), (unspec.as_ptr(), 16)] {
        let (fd, peer) = unix_datagram_pair(true);
        assert_eq!(send(peer), 1);
        close(&[peer]);
        assert_eq!(
            crate::sys::net::connect([fd as u64, to as u64, to_len, 0, 0, 0]),
            0
        );
        assert_eq!(received(fd, &mut buffer), -11, "to {to_len}");
        close(&[fd]);
    }
    close(&[other]);
}
