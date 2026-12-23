//! TCP sockets before, during and after a refused connection.

use super::pidfd::polled_for;
use super::*;

/// `tcp_poll`: a TCP socket never connected, bound or not, is
/// `TCP_CLOSE` with no shutdown, so hung up and writable to poll,
/// select and epoll, at once whatever the timeout, and an
/// edge-triggered or one-shot interest reports it once (LTP poll01,
/// epoll_wait01 style).
#[test]
fn an_unconnected_tcp_socket_is_hung_up_and_writable() {
    let _view = crate::vfs::test_view();
    const EPOLLOUT: u64 = 0x4;
    const EPOLLHUP: u64 = 0x10;
    const EPOLLET: u32 = 1 << 31;
    const EPOLLONESHOT: u32 = 1 << 30;
    for family in [2u64, 10] {
        let fd = crate::sys::net::socket([family, 1 | O_NONBLOCK, 0, 0, 0, 0]);
        assert!(fd >= 0, "socket {fd}");
        for bound in [false, true] {
            if bound {
                let mut address = [0u8; 28];
                address[..2].copy_from_slice(&(family as u16).to_le_bytes());
                if family == 2 {
                    address[4..8].copy_from_slice(&[127, 0, 0, 1]);
                } else {
                    address[23] = 1;
                }
                let len = if family == 2 { 16 } else { 28 };
                assert_eq!(
                    crate::sys::net::bind([fd as u64, address.as_ptr() as u64, len, 0, 0, 0]),
                    0
                );
            }
            let case = format!("family {family}, bound {bound}");
            assert_eq!(
                polled(fd, ALL),
                (1, POLLOUT | POLLWRNORM | POLLHUP),
                "{case}"
            );
            assert_eq!(polled(fd, POLLIN), (1, POLLHUP), "{case}");
            assert_eq!(polled(fd, 0), (1, POLLHUP), "{case}");
            assert_eq!(polled_for(fd, POLLIN, 60_000), (1, POLLHUP), "{case}");
            assert_eq!(selected(fd), (2, true, true), "{case}");
            for (events, fired) in [
                (0x1 | 0x4, EPOLLOUT | EPOLLHUP),
                (0x1, EPOLLHUP),
                (0, EPOLLHUP),
            ] {
                let level = watching(fd, events);
                assert_eq!(waited(level, 60_000), (1, fired), "{case}: {events:#x}");
                assert_eq!(waited(level, 0), (1, fired), "{case}: {events:#x}");
                let edge = watching(fd, events | EPOLLET);
                assert_eq!(waited(edge, 0), (1, fired), "{case}: {events:#x}");
                assert_eq!(waited(edge, 0).0, 0, "{case}: {events:#x}");
                let once = watching(fd, events | EPOLLONESHOT);
                assert_eq!(waited(once, 0), (1, fired), "{case}: {events:#x}");
                assert_eq!(waited(once, 0).0, 0, "{case}: {events:#x}");
                close(&[level, edge, once]);
            }
        }
        close(&[fd]);
    }
}

/// `inet_shutdown` of an unconnected TCP socket fails with ENOTCONN
/// but records the shutdown and wakes its waiters: shut for receiving,
/// it polls readable and RDHUP too, and an edge-triggered interest is
/// queued again by either.
#[test]
fn an_unconnected_tcp_socket_shutdown_is_recorded() {
    let _view = crate::vfs::test_view();
    const EPOLLRDHUP: u32 = 0x2000;
    for how in [0u64, 1] {
        let fd = crate::sys::net::socket([2, 1 | O_NONBLOCK, 0, 0, 0, 0]);
        assert!(fd >= 0, "socket {fd}");
        let edge = watching(fd, 0x1 | 0x4 | EPOLLRDHUP | 1 << 31);
        assert_eq!(waited(edge, 0), (1, 0x4 | 0x10), "how {how}");
        assert_eq!(waited(edge, 0).0, 0, "how {how}");
        assert_eq!(
            crate::sys::net::shutdown([fd as u64, how, 0, 0, 0, 0]),
            -107
        );
        let (revents, epoll) = if how == 0 {
            (
                POLLIN | POLLRDNORM | POLLRDHUP | POLLOUT | POLLWRNORM | POLLHUP,
                0x1 | 0x4 | EPOLLRDHUP as u64 | 0x10,
            )
        } else {
            (POLLOUT | POLLWRNORM | POLLHUP, 0x4 | 0x10)
        };
        assert_eq!(polled(fd, ALL | POLLRDHUP), (1, revents), "how {how}");
        // `tcp_recvmsg`: end of file once shut for receiving, before
        // TCP_CLOSE's ENOTCONN.
        let mut buffer = [0u8; 4];
        let read = if how == 0 { 0 } else { -107 };
        assert_eq!(received(fd, &mut buffer), read, "how {how}");
        assert_eq!(
            fs::read([fd as u64, buffer.as_mut_ptr() as u64, 4, 0, 0, 0]),
            read,
            "how {how}"
        );
        assert_eq!(selected(fd), (2, true, true), "how {how}");
        assert_eq!(waited(edge, 0), (1, epoll), "how {how}");
        assert_eq!(waited(edge, 0).0, 0, "how {how}");
        close(&[fd, edge]);
    }
}

/// `inet_shutdown` of an unconnected UDP socket fails with ENOTCONN
/// but records the shutdown and wakes its waiters, which
/// `datagram_poll` reports: shut for receiving readable and RDHUP,
/// both ways also hung up; a receive that would wait reads end of file
/// (`__skb_wait_for_more_packets`), a non-blocking one EAGAIN.
#[test]
fn an_unconnected_udp_socket_shutdown_is_recorded() {
    let _view = crate::vfs::test_view();
    const EPOLLET: u32 = 1 << 31;
    let writable = POLLOUT | POLLWRNORM | POLLWRBAND;
    let read = POLLIN | POLLRDNORM | POLLRDHUP;
    let shutdown = |fd: i64, how: u64| crate::sys::net::shutdown([fd as u64, how, 0, 0, 0, 0]);
    let fd = crate::sys::net::socket([2, 2 | O_NONBLOCK, 0, 0, 0, 0]);
    assert!(fd >= 0, "socket {fd}");
    let level = watching(fd, 0x1);
    let edge = watching(fd, 0x1 | 0x2000 | EPOLLET);
    assert_eq!(polled(fd, ALL | POLLRDHUP), (1, writable));
    assert_eq!(waited(level, 0).0, 0);
    assert_eq!(shutdown(fd, 0), -107);
    assert_eq!(polled(fd, ALL | POLLRDHUP), (1, read | writable));
    assert_eq!(selected(fd), (2, true, true));
    assert_eq!(waited(level, 0), (1, 0x1));
    assert_eq!(waited(level, 0), (1, 0x1));
    assert_eq!(waited(edge, 0), (1, 0x1 | 0x2000));
    assert_eq!(waited(edge, 0).0, 0);
    let mut buffer = [0u8; 4];
    assert_eq!(received(fd, &mut buffer), -11);
    assert_eq!(shutdown(fd, 1), -107);
    assert_eq!(polled(fd, ALL | POLLRDHUP), (1, read | writable | POLLHUP));
    assert_eq!(waited(edge, 0), (1, 0x1 | 0x2000 | 0x10));
    close(&[fd, level, edge]);

    let blocking = crate::sys::net::socket([2, 2, 0, 0, 0, 0]);
    // A receive that waited would time out rather than hang.
    let timeout = [1i64, 0];
    assert_eq!(
        crate::sys::net::setsockopt([blocking as u64, 1, 20, timeout.as_ptr() as u64, 16, 0]),
        0
    );
    assert_eq!(shutdown(blocking, 0), -107);
    assert_eq!(received(blocking, &mut buffer), 0);
    close(&[blocking]);
}

/// After a refused connect, a send or write returns the pending
/// ECONNREFUSED first, without SIGPIPE, and only then fails with EPIPE
/// (`sk_stream_error`, `sock_error`), where Darwin's fails with EPIPE
/// at once.
#[test]
fn a_send_after_a_refused_connect_returns_the_refusal_first() {
    let _view = crate::vfs::test_view();
    let byte = b"x".as_ptr() as u64;
    for write in [false, true] {
        let (fd, connected) = refused(1);
        assert_eq!(connected, -115);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while polled(fd, POLLIN).1 & POLLHUP == 0 && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let send = || {
            if write {
                fs::write([fd as u64, byte, 1, 0, 0, 0])
            } else {
                crate::sys::net::sendto([fd as u64, byte, 1, 0, 0, 0])
            }
        };
        assert_eq!(raised(&send), (-111, false), "write {write}");
        assert_eq!(raised(&send), (-32, true), "write {write}");
        close(&[fd]);
    }
}

/// `sk_stream_wait_connect`: a send or write on a TCP socket neither
/// connected nor connecting, never connected or listening, fails with
/// EPIPE and raises SIGPIPE unless MSG_NOSIGNAL (`sk_stream_error`),
/// where Darwin's fails with ENOTCONN.
#[test]
fn a_send_on_an_unconnected_tcp_socket_is_epipe() {
    let _view = crate::vfs::test_view();
    const MSG_NOSIGNAL: u64 = 0x4000;
    let fresh = crate::sys::net::socket([2, 1 | O_NONBLOCK, 0, 0, 0, 0]);
    let listener = crate::sys::net::socket([10, 1 | O_NONBLOCK, 0, 0, 0, 0]);
    let mut address = [0u8; 28];
    address[..2].copy_from_slice(&10u16.to_le_bytes());
    address[23] = 1;
    assert_eq!(
        crate::sys::net::bind([listener as u64, address.as_ptr() as u64, 28, 0, 0, 0]),
        0
    );
    assert_eq!(crate::sys::net::listen([listener as u64, 1, 0, 0, 0, 0]), 0);
    for fd in [fresh, listener] {
        let byte = b"x".as_ptr() as u64;
        let send = |flags: u64| crate::sys::net::sendto([fd as u64, byte, 1, flags, 0, 0]);
        assert_eq!(raised(&|| send(0)), (-32, true), "fd {fd}");
        assert_eq!(raised(&|| send(MSG_NOSIGNAL)), (-32, false), "fd {fd}");
        assert_eq!(
            raised(&|| fs::write([fd as u64, byte, 1, 0, 0, 0])),
            (-32, true),
            "fd {fd}"
        );
        let iov = [byte, 1];
        let header = [0u64, 0, iov.as_ptr() as u64, 1, 0, 0, 0];
        let sendmsg = |flags: u64| {
            crate::sys::net::sendmsg([fd as u64, header.as_ptr() as u64, flags, 0, 0, 0])
        };
        assert_eq!(raised(&|| sendmsg(0)), (-32, true), "fd {fd}");
        assert_eq!(raised(&|| sendmsg(MSG_NOSIGNAL)), (-32, false), "fd {fd}");
    }
    close(&[fresh, listener]);
}

/// `sk_stream_wait_connect`: a blocking send on a connecting TCP
/// socket waits for the connection up to SO_SNDTIMEO, then fails with
/// EAGAIN. The connect goes to TEST-NET-1 (RFC 5737), which nothing
/// answers, so it stays in progress.
#[test]
fn a_send_on_a_connecting_tcp_socket_waits_up_to_its_timeout() {
    let _view = crate::vfs::test_view();
    let fd = crate::sys::net::socket([2, 1 | O_NONBLOCK, 0, 0, 0, 0]);
    let mut address = [0u8; 16];
    address[..2].copy_from_slice(&2u16.to_le_bytes());
    address[2..4].copy_from_slice(&9u16.to_be_bytes());
    address[4..8].copy_from_slice(&[192, 0, 2, 1]);
    assert_eq!(
        crate::sys::net::connect([fd as u64, address.as_ptr() as u64, 16, 0, 0, 0]),
        -115,
        "TEST-NET-1 needs a route"
    );
    let byte = b"x".as_ptr() as u64;
    assert_eq!(crate::sys::net::sendto([fd as u64, byte, 1, 0, 0, 0]), -11);
    assert_eq!(fs::fcntl([fd as u64, 4, 0, 0, 0, 0]), 0);
    let timeout = [0i64, 200_000];
    assert_eq!(
        crate::sys::net::setsockopt([fd as u64, 1, 21, timeout.as_ptr() as u64, 16, 0]),
        0
    );
    let started = std::time::Instant::now();
    assert_eq!(crate::sys::net::sendto([fd as u64, byte, 1, 0, 0, 0]), -11);
    let waited = started.elapsed();
    assert!(
        waited >= std::time::Duration::from_millis(190)
            && waited < std::time::Duration::from_secs(5),
        "{waited:?}"
    );
    close(&[fd]);
}

/// A host signal with no guest signal due does not end the wait for a
/// TCP connection (`signal_pending` is what does on Linux).
#[test]
fn a_connecting_send_waits_past_a_host_signal() {
    if crate::sys::fdtab::isolated_kernel_test(
        "sys::poll::reportable_tests::unconnected_tcp::a_connecting_send_waits_past_a_host_signal",
    ) {
        return;
    }
    let _view = crate::vfs::test_view();
    extern "C" fn ignore(_: i32) {}
    // SAFETY: a handler that does nothing, without SA_RESTART, so the
    // host poll fails with EINTR.
    unsafe {
        let mut action: libc::sigaction = std::mem::zeroed();
        action.sa_sigaction = ignore as extern "C" fn(i32) as usize;
        libc::sigaction(libc::SIGUSR2, &action, std::ptr::null_mut());
    }
    let fd = crate::sys::net::socket([2, 1 | O_NONBLOCK, 0, 0, 0, 0]);
    let mut address = [0u8; 16];
    address[..2].copy_from_slice(&2u16.to_le_bytes());
    address[2..4].copy_from_slice(&9u16.to_be_bytes());
    address[4..8].copy_from_slice(&[192, 0, 2, 1]);
    assert_eq!(
        crate::sys::net::connect([fd as u64, address.as_ptr() as u64, 16, 0, 0, 0]),
        -115,
        "TEST-NET-1 needs a route"
    );
    assert_eq!(fs::fcntl([fd as u64, 4, 0, 0, 0, 0]), 0);
    let timeout = [0i64, 500_000];
    assert_eq!(
        crate::sys::net::setsockopt([fd as u64, 1, 21, timeout.as_ptr() as u64, 16, 0]),
        0
    );
    let (tx, rx) = std::sync::mpsc::channel();
    let sender = std::thread::spawn(move || {
        // SAFETY: this thread's own handle.
        tx.send(unsafe { libc::pthread_self() } as usize).unwrap();
        let started = std::time::Instant::now();
        let r = crate::sys::net::sendto([fd as u64, b"x".as_ptr() as u64, 1, 0, 0, 0]);
        (r, started.elapsed())
    });
    let thread = rx.recv().unwrap() as libc::pthread_t;
    std::thread::sleep(std::time::Duration::from_millis(100));
    // SAFETY: a live thread of this process, joined below.
    unsafe { libc::pthread_kill(thread, libc::SIGUSR2) };
    let (r, waited) = sender.join().unwrap();
    assert_eq!(r, -11);
    assert!(
        waited >= std::time::Duration::from_millis(450),
        "{waited:?}"
    );
    close(&[fd]);
}

/// `POLLEX_SET` is EPOLLPRI alone: select sleeps for its timeout on an
/// unconnected TCP socket asked only for exceptions, which `tcp_poll`
/// reports hung up and writable.
#[test]
fn select_sleeps_on_an_unconnected_tcp_socket_asked_only_for_exceptions() {
    let _view = crate::vfs::test_view();
    let fd = crate::sys::net::socket([2, 1 | O_NONBLOCK, 0, 0, 0, 0]);
    assert!(fd >= 0, "socket {fd}");
    let mut except = [0u64; 16];
    except[fd as usize / 64] = 1 << (fd % 64);
    let timeout = [0i64, 200_000_000];
    let cpu = || {
        let mut t = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: into a local timespec.
        unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut t) };
        t.tv_sec as f64 + t.tv_nsec as f64 / 1e9
    };
    let (started, spent) = (std::time::Instant::now(), cpu());
    assert_eq!(
        pselect6([
            fd as u64 + 1,
            0,
            0,
            except.as_mut_ptr() as u64,
            timeout.as_ptr() as u64,
            0,
        ]),
        0
    );
    assert!(started.elapsed() >= std::time::Duration::from_millis(190));
    let busy = cpu() - spent;
    assert!(busy < 0.02, "spun for {busy} s of CPU");
    close(&[fd]);
}

/// Two threads waiting on one epoll: an edge-triggered interest in an
/// unconnected TCP socket is delivered to one (`ep_poll`), and the
/// other waits out its timeout.
#[test]
fn an_unconnected_tcp_socket_edge_reaches_one_waiter() {
    let _view = crate::vfs::test_view();
    for _ in 0..20 {
        let fd = crate::sys::net::socket([2, 1 | O_NONBLOCK, 0, 0, 0, 0]);
        assert!(fd >= 0, "socket {fd}");
        let edge = watching(fd, 0x4 | 1 << 31);
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
        let waiters: Vec<_> = (0..2)
            .map(|_| {
                let barrier = barrier.clone();
                std::thread::spawn(move || {
                    barrier.wait();
                    let started = std::time::Instant::now();
                    (waited(edge, 50).0, started.elapsed())
                })
            })
            .collect();
        let results: Vec<_> = waiters.into_iter().map(|w| w.join().unwrap()).collect();
        assert_eq!(results.iter().map(|r| r.0).sum::<i64>(), 1, "{results:?}");
        for (n, elapsed) in &results {
            assert!(
                *n == 1 || *elapsed >= std::time::Duration::from_millis(45),
                "{results:?}"
            );
        }
        close(&[fd, edge]);
    }
}

/// `inet_csk_listen_poll`: a listening socket is only readable, once a
/// connection is queued; the connected socket is writable, no longer
/// hung up.
#[test]
fn a_listening_or_connected_tcp_socket_is_not_hung_up() {
    let _view = crate::vfs::test_view();
    let fd = crate::sys::net::socket([2, 1 | O_NONBLOCK, 0, 0, 0, 0]);
    assert!(fd >= 0, "socket {fd}");
    let mut address = [0u8; 16];
    address[..2].copy_from_slice(&2u16.to_le_bytes());
    address[4..8].copy_from_slice(&[127, 0, 0, 1]);
    assert_eq!(
        crate::sys::net::bind([fd as u64, address.as_ptr() as u64, 16, 0, 0, 0]),
        0
    );
    assert_eq!(crate::sys::net::listen([fd as u64, 1, 0, 0, 0, 0]), 0);
    let both = watching(fd, 0x1 | 0x4);
    assert_eq!(polled(fd, ALL), (0, 0));
    assert_eq!(selected(fd), (0, false, false));
    assert_eq!(waited(both, 0).0, 0);
    let mut len = 16u32;
    assert_eq!(
        crate::sys::net::getsockname([
            fd as u64,
            address.as_mut_ptr() as u64,
            &mut len as *mut u32 as u64,
            0,
            0,
            0
        ]),
        0
    );
    let port = u16::from_be_bytes([address[2], address[3]]);
    let (client, connected) = connected_to(1, port);
    assert_eq!(connected, -115);
    assert_eq!(polled_for(client, POLLOUT, 2_000), (1, POLLOUT));
    assert_eq!(polled(client, POLLIN | POLLOUT), (1, POLLOUT));
    assert_eq!(polled(client, ALL), (1, POLLOUT | POLLWRNORM));
    assert_eq!(selected(client), (1, false, true));
    // The client is connected before its last ACK queues the connection.
    assert_eq!(polled_for(fd, POLLIN, 2_000), (1, POLLIN));
    assert_eq!(polled(fd, ALL), (1, POLLIN | POLLRDNORM));
    assert_eq!(selected(fd), (1, true, false));
    assert_eq!(waited(both, 0), (1, 0x1));
    close(&[client, fd, both]);
}
