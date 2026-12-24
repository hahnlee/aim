//! `unix_dgram_poll` of a socket whose peer's queue is full (#3441).

use super::*;
use std::time::{Duration, Instant};

const EPOLLOUT: u64 = 0x4;
const EPOLLONESHOT: u32 = 1 << 30;
const EPOLLET: u32 = 1 << 31;
const EAGAIN: i64 = -(crate::errno::EAGAIN as i64);

/// A bound receiver, and a sender connected to it that it is not connected
/// to, both non-blocking.
fn connected(name: &str) -> (i64, i64) {
    let mut address = 1u16.to_le_bytes().to_vec();
    address.push(0);
    address.extend(format!("aim-room-{name}-{}", std::process::id()).bytes());
    let socket = || {
        let fd = crate::sys::net::socket([1, 2 | O_NONBLOCK | O_CLOEXEC, 0, 0, 0, 0]);
        assert!(fd >= 0, "socket {fd}");
        fd
    };
    let (receiver, sender) = (socket(), socket());
    let named = |fd: i64| {
        let len = address.len() as u64;
        [fd as u64, address.as_ptr() as u64, len, 0, 0, 0]
    };
    assert_eq!(crate::sys::net::bind(named(receiver)), 0);
    assert_eq!(crate::sys::net::connect(named(sender)), 0);
    (receiver, sender)
}

fn send(fd: i64, size: usize) -> i64 {
    let bytes = vec![0u8; size];
    crate::sys::net::sendto([fd as u64, bytes.as_ptr() as u64, size as u64, 0, 0, 0])
}

fn fill(fd: i64, size: usize) {
    let sent = std::iter::repeat_with(|| send(fd, size)).find(|&n| n != size as i64);
    assert_eq!(sent, Some(EAGAIN));
}

fn receive(fd: i64) -> i64 {
    received(fd, &mut [0; 9000])
}

/// A size that ends at the queue's bytes, and one at its count of messages,
/// which Darwin's poll tells apart.
const SIZES: [usize; 2] = [8000, 1];

#[test]
fn a_datagram_socket_is_writable_once_its_full_peer_reads() {
    let _view = crate::vfs::test_view();
    for size in SIZES {
        let (receiver, fd) = connected(&format!("states-{size}"));
        let out = POLLOUT | POLLWRNORM | POLLWRBAND;
        assert_eq!(polled(fd, ALL), (1, out));
        let level = watching(fd, 0x5);
        let edge = watching(fd, 0x4 | EPOLLET);
        let once = watching(fd, 0x4 | EPOLLONESHOT);
        assert_eq!(waited(edge, 0), (1, EPOLLOUT));
        for round in 0..2 {
            fill(fd, size);
            assert_eq!(polled(fd, ALL), (0, 0), "{size} {round}");
            assert_eq!(selected(fd), (0, false, false), "{size} {round}");
            for ep in [level, edge, once] {
                assert_eq!(waited(ep, 0).0, 0, "{size} {round}");
            }
            assert_eq!(receive(receiver), size as i64);
            assert_eq!(polled(fd, ALL), (1, out), "{size} {round}");
            assert_eq!(selected(fd), (1, false, true), "{size} {round}");
            for _ in 0..2 {
                assert_eq!(waited(level, 0), (1, EPOLLOUT), "{size} {round}");
            }
            assert_eq!(waited(edge, 0), (1, EPOLLOUT), "{size} {round}");
            assert_eq!(waited(edge, 0).0, 0, "{size} {round}");
            let first = (1 - round, EPOLLOUT * (1 - round) as u64);
            assert_eq!(waited(once, 0), first, "{size} {round}");
        }
        // Another datagram sent leaves it writable to all.
        while receive(receiver) > 0 {}
        fill(fd, size);
        assert_eq!(waited(level, 0).0, 0);
        while receive(receiver) > 0 {}
        assert_eq!(send(fd, size), size as i64);
        assert_eq!(waited(level, 0), (1, EPOLLOUT));
        assert_eq!(waited(level, 0), (1, EPOLLOUT));
        // A closed peer refuses nothing.
        fill(fd, size);
        assert_eq!(polled(fd, POLLOUT), (0, 0));
        close(&[receiver]);
        assert_eq!(polled(fd, POLLOUT), (1, POLLOUT));
        close(&[level, edge, once, fd]);
    }
}

/// Waits that the read of another process ends, which sleep until then.
#[test]
fn a_blocked_wait_ends_with_the_peer_s_read() {
    if crate::sys::fdtab::isolated_kernel_test(
        "sys::poll::reportable_tests::room::a_blocked_wait_ends_with_the_peer_s_read",
    ) {
        return;
    }
    let _view = crate::vfs::test_view();
    let ppolled = |fd: i64| {
        let mut entry = libc::pollfd {
            fd: fd as i32,
            events: POLLOUT,
            revents: 0,
        };
        ppoll([&mut entry as *mut _ as u64, 1, 0, 0, 0, 0])
    };
    let selects = |fd: i64| {
        let mut set = [0u64; 16];
        set[fd as usize / 64] = 1 << (fd % 64);
        pselect6([fd as u64 + 1, 0, set.as_mut_ptr() as u64, 0, 0, 0])
    };
    let epolled = |events: u32| {
        move |fd: i64| {
            let ep = watching(fd, events);
            let n = waited(ep, -1).0;
            close(&[ep]);
            n
        }
    };
    let (level, edge) = (epolled(0x4), epolled(0x4 | EPOLLET));
    let waits: [(&str, &dyn Fn(i64) -> i64); 4] = [
        ("ppoll", &ppolled),
        ("pselect6", &selects),
        ("level", &level),
        ("edge", &edge),
    ];
    for size in SIZES {
        for (name, wait) in waits {
            let (receiver, fd) = connected(&format!("{name}-{size}"));
            // SAFETY: a child that only sleeps, receives and exits.
            let child = unsafe { libc::fork() };
            if child == 0 {
                let mut buffer = [0u8; 9000];
                unsafe {
                    libc::usleep(300_000);
                    libc::recv(receiver as i32, buffer.as_mut_ptr().cast(), buffer.len(), 0);
                    libc::sleep(30);
                    libc::_exit(0);
                }
            }
            assert!(child > 0);
            // The child alone has the receiver, and has not used it yet.
            close(&[receiver]);
            fill(fd, size);
            let (started, spent) = (Instant::now(), thread_cpu());
            assert_eq!(wait(fd), 1, "{name} {size}");
            let waited = started.elapsed();
            assert!(
                waited > Duration::from_millis(100),
                "{name} {size}: {waited:?}"
            );
            assert!(waited < Duration::from_secs(5), "{name} {size}: {waited:?}");
            assert!(thread_cpu() - spent < 50_000_000, "{name} {size} spun");
            assert_eq!(send(fd, 1), 1, "{name} {size}");
            // SAFETY: the child forked above.
            unsafe {
                libc::kill(child, libc::SIGKILL);
                libc::waitpid(child, std::ptr::null_mut(), 0);
            }
            close(&[fd]);
        }
    }
}

/// A wait that began before the peer was full sees the edge of its read.
#[test]
fn a_wait_in_progress_learns_of_the_full_peer() {
    let _view = crate::vfs::test_view();
    for size in SIZES {
        let (receiver, fd) = connected(&format!("progress-{size}"));
        let edge = watching(fd, 0x4 | EPOLLET);
        assert_eq!(waited(edge, 0), (1, EPOLLOUT));
        std::thread::scope(|scope| {
            let wait = scope.spawn(|| waited(edge, 5000));
            std::thread::sleep(Duration::from_millis(100));
            fill(fd, size);
            std::thread::sleep(Duration::from_millis(100));
            assert!(!wait.is_finished(), "{size}");
            assert_eq!(receive(receiver), size as i64);
            assert_eq!(wait.join().unwrap(), (1, EPOLLOUT), "{size}");
        });
        close(&[edge, receiver, fd]);
    }
}
