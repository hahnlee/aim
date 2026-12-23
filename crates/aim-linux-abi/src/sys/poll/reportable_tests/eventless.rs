//! Entries without events, which still report errors and hangups.

use super::pidfd::{ctl, polled_for};
use super::*;

/// ep_item_poll always reports EPOLLERR and EPOLLHUP: an interest with
/// no events still reports the peer's close, level-triggered unless
/// one-shot, and nothing before it, not even for a full buffer
/// (`sock_poll`, `pipe_poll`; LTP epoll_ctl01 style).
#[test]
fn an_eventless_interest_reports_hangup() {
    // The socketpair's and pipe's numbers are not in the guest table,
    // which other tests' descriptors would take.
    if crate::sys::fdtab::isolated_kernel_test(
        "sys::poll::reportable_tests::eventless::an_eventless_interest_reports_hangup",
    ) {
        return;
    }
    let _view = crate::vfs::test_view();
    let (mut socket, mut pipe) = ([0i32; 2], [0i32; 2]);
    // SAFETY: a socketpair and a pipe into local arrays.
    unsafe {
        assert_eq!(
            libc::socketpair(libc::AF_UNIX, libc::SOCK_STREAM, 0, socket.as_mut_ptr()),
            0
        );
        assert_eq!(libc::pipe(pipe.as_mut_ptr()), 0);
    }
    // A receive buffer smaller than what the peer can send, which
    // Darwin caps the low-water mark at.
    let small: i32 = 2048;
    // SAFETY: setting an int option on our socket.
    assert_eq!(
        unsafe {
            libc::setsockopt(
                socket[0],
                libc::SOL_SOCKET,
                libc::SO_RCVBUF,
                (&small as *const i32).cast(),
                4,
            )
        },
        0
    );
    for [local, peer] in [socket, pipe] {
        let level = watching(local as i64, 0);
        let oneshot = watching(local as i64, 1 << 30);
        // SAFETY: filling our own descriptor's buffer without blocking.
        unsafe {
            libc::fcntl(peer, libc::F_SETFL, libc::O_NONBLOCK);
            while libc::write(peer, [0u8; 512].as_ptr().cast(), 512) > 0 {}
        }
        // Waited for, not spun on.
        let cpu = thread_cpu();
        assert_eq!(waited(level, 50).0, 0);
        assert!(thread_cpu() - cpu < 25_000_000);
        assert_eq!(waited(oneshot, 0).0, 0);
        // SAFETY: our descriptor.
        unsafe { libc::close(peer) };
        assert_eq!(waited(level, 2_000), (1, 0x10));
        assert_eq!(waited(level, 0), (1, 0x10));
        assert_eq!(waited(oneshot, 0), (1, 0x10));
        assert_eq!(waited(oneshot, 0).0, 0);
        // SAFETY: our descriptor, not published to the guest table.
        unsafe { libc::close(local) };
        close(&[level, oneshot]);
    }
}

/// A refused non-blocking TCP connect: `tcp_done` shuts it both ways,
/// so `tcp_poll` reports HUP, IN and OUT, and ERR until SO_ERROR
/// returns ECONNREFUSED once.
#[test]
fn a_refused_connect_is_pollerr_until_so_error() {
    let _view = crate::vfs::test_view();
    let (fd, connected) = refused(1);
    assert_eq!(connected, -115);
    let eventless = watching(fd, 0);
    let both = watching(fd, 0x1 | 0x4);
    assert_eq!(waited(eventless, 2_000), (1, 0x8 | 0x10));
    assert_eq!(waited(both, 0), (1, 0x1 | 0x4 | 0x8 | 0x10));
    assert_eq!(
        polled(fd, POLLIN | POLLOUT),
        (1, POLLIN | POLLOUT | POLLERR | POLLHUP)
    );
    assert_eq!(
        polled(fd, ALL),
        (
            1,
            POLLIN | POLLRDNORM | POLLOUT | POLLWRNORM | POLLERR | POLLHUP
        )
    );
    assert_eq!(selected(fd), (2, true, true));
    let mut error = [0i32; 2];
    let mut len = 4u32;
    let mut get = || {
        crate::sys::net::getsockopt([
            fd as u64,
            1,
            4,
            error.as_mut_ptr() as u64,
            &mut len as *mut u32 as u64,
            0,
        ]);
        error[0]
    };
    assert_eq!(get(), 111);
    assert_eq!(get(), 0);
    assert_eq!(waited(eventless, 0), (1, 0x10));
    assert_eq!(
        polled(fd, POLLIN | POLLOUT),
        (1, POLLIN | POLLOUT | POLLHUP)
    );
    close(&[fd, eventless, both]);
}

/// Closing the last reference to a file drops its eventless interest
/// (`eventpoll_release`): a new file under the number is not in the
/// interest list.
#[test]
fn an_eventless_interest_goes_with_its_close() {
    // A closed number is reused below, which only this process's own
    // descriptors can keep vacant.
    if crate::sys::fdtab::isolated_kernel_test(
        "sys::poll::reportable_tests::eventless::an_eventless_interest_goes_with_its_close",
    ) {
        return;
    }
    let _view = crate::vfs::test_view();
    let counter = event::eventfd2([0, O_NONBLOCK, 0, 0, 0, 0]);
    let timer = event::timerfd_create([1, O_NONBLOCK, 0, 0, 0, 0]);
    let other = event::eventfd2([0, O_NONBLOCK, 0, 0, 0, 0]);
    let ep = epoll::epoll_create1([0; 6]);
    assert!(counter >= 0 && timer >= 0 && other >= 0 && ep >= 0);
    for (fd, events) in [(counter, 0u64), (timer, 0x4)] {
        let interest = [events, fd as u64];
        let ctl =
            |op: u64| epoll::epoll_ctl([ep as u64, op, fd as u64, interest.as_ptr() as u64, 0, 0]);
        assert_eq!(ctl(1), 0);
        close(&[fd]);
        assert_eq!(fs::dup3([other as u64, fd as u64, 0, 0, 0, 0]), fd);
        assert_eq!(ctl(3), -(crate::errno::ENOENT as i64));
        assert_eq!(ctl(2), -(crate::errno::ENOENT as i64));
        assert_eq!(ctl(1), 0);
        close(&[fd]);
    }
    close(&[other, ep]);
}

/// ep_eventpoll_poll, inotify_poll and pidfd_poll report only
/// EPOLLIN|EPOLLRDNORM: asked for write events, an epoll, inotify or
/// pidfd is not ready, and epoll takes the interest.
#[test]
fn a_kqueue_descriptor_is_never_writable() {
    let _view = crate::vfs::test_view();
    let inner = epoll::epoll_create1([0; 6]);
    let notify = inotify::inotify_init1([O_NONBLOCK, 0, 0, 0, 0, 0]);
    let pidfd = wait::pidfd_open([unsafe { libc::getpid() } as u64, 0, 0, 0, 0, 0]);
    for fd in [inner, notify, pidfd] {
        assert!(fd >= 0, "{fd}");
        assert_eq!(polled(fd, ALL), (0, 0), "fd {fd}");
        assert_eq!(polled(fd, POLLOUT), (0, 0), "fd {fd}");
        assert_eq!(selected(fd), (0, false, false), "fd {fd}");
        let ep = watching(fd, 0x1 | 0x4 | 0x100);
        assert_eq!(waited(ep, 0).0, 0);
        close(&[ep]);
    }
    // An epoll with a ready interest is readable, not writable.
    let counter = event::eventfd2([1, O_NONBLOCK, 0, 0, 0, 0]);
    assert!(counter >= 0);
    let ready = watching(counter, 0x1);
    let outer = watching(ready, 0x4);
    assert_eq!(polled(ready, ALL), (1, POLLIN | POLLRDNORM));
    assert_eq!(selected(ready), (1, true, false));
    assert_eq!(waited(outer, 0).0, 0);
    close(&[inner, notify, pidfd, counter, ready, outer]);
}

/// Run `action` on another thread after `ms`, as a wait is under way.
fn after(ms: u64, action: impl FnOnce() + Send + 'static) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(ms));
        action();
    })
}

/// ppoll on `fd` for no event, with a timeout of 30 s, while `action`
/// runs after 100 ms: (count, revents).
fn woken(fd: i64, action: impl FnOnce() + Send + 'static) -> (i64, i16) {
    let thread = after(100, action);
    let polled = polled_for(fd, 0, 30_000);
    thread.join().unwrap();
    polled
}

/// ppoll on `fd` for no event sleeps out its 200 ms timeout, not
/// spinning.
fn sleeps(fd: i64) {
    let (start, cpu) = (std::time::Instant::now(), thread_cpu());
    assert_eq!(polled_for(fd, 0, 200), (0, 0), "fd {fd}");
    assert!(start.elapsed().as_millis() >= 200);
    assert!(thread_cpu() - cpu < 25_000_000, "fd {fd}");
}

/// SO_LINGER of 0 on `socket`, so that closing it resets.
fn abortive(socket: &std::net::TcpStream) {
    let linger = libc::linger {
        l_onoff: 1,
        l_linger: 0,
    };
    // SAFETY: setting SO_LINGER on our own socket.
    assert_eq!(
        unsafe {
            libc::setsockopt(
                socket.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_LINGER,
                (&linger as *const libc::linger).cast(),
                std::mem::size_of::<libc::linger>() as u32,
            )
        },
        0
    );
}

/// Linux poll reports POLLERR and POLLHUP whatever was asked
/// (`sock_poll`, `tcp_poll`): a TCP socket polled for no event sleeps
/// while established, with data queued, and after the peer's FIN,
/// which `tcp_poll` reports as POLLIN|POLLRDHUP alone; the reset that
/// follows wakes the wait with POLLERR|POLLHUP (LTP poll01 style).
#[test]
fn an_eventless_tcp_poll_wakes_for_a_reset() {
    let _view = crate::vfs::test_view();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let (fd, connected) = connected_to(1, listener.local_addr().unwrap().port());
    assert_eq!(connected, -115);
    let (peer, _) = listener.accept().unwrap();
    assert_eq!(polled_for(fd, POLLOUT, 2_000), (1, POLLOUT));
    sleeps(fd);
    use std::io::Write;
    (&peer).write_all(b"x").unwrap();
    assert_eq!(polled_for(fd, POLLIN, 2_000), (1, POLLIN));
    sleeps(fd);
    peer.shutdown(std::net::Shutdown::Write).unwrap();
    assert_eq!(
        polled_for(fd, POLLRDHUP, 2_000),
        (1, POLLRDHUP),
        "the FIN arrived"
    );
    sleeps(fd);
    abortive(&peer);
    let (n, revents) = woken(fd, move || drop(peer));
    assert_eq!((n, revents), (1, POLLERR | POLLHUP));
    close(&[fd]);
}

/// A connected UDP socket polled for no event wakes for the ICMP port
/// unreachable that a send during the wait draws (`sk_error_report`),
/// with POLLERR alone (`datagram_poll`).
#[test]
fn an_eventless_udp_poll_wakes_for_an_error() {
    let _view = crate::vfs::test_view();
    let (fd, connected) = refused(2);
    assert_eq!(connected, 0);
    sleeps(fd);
    let (n, revents) = woken(fd, move || {
        assert_eq!(refusal(fd, || polled_for(fd, 0, 500)), (1, POLLERR));
    });
    assert_eq!((n, revents), (1, POLLERR));
    close(&[fd]);
}

/// An AF_UNIX stream socket polled for no event sleeps with data
/// queued and with its buffer full, and wakes with POLLHUP when the
/// peer closes (`unix_release_sock` shuts it both ways, `unix_poll`).
#[test]
fn an_eventless_unix_poll_wakes_for_the_peer_close() {
    let _view = crate::vfs::test_view();
    let mut pair = [0i32; 2];
    assert_eq!(
        crate::sys::net::socketpair([1, 1 | O_NONBLOCK, 0, pair.as_mut_ptr() as u64, 0, 0]),
        0
    );
    let (fd, other) = (pair[0] as i64, pair[1] as i64);
    sleeps(fd);
    let chunk = [0u8; 512];
    while crate::sys::net::sendto([other as u64, chunk.as_ptr() as u64, 512, 0, 0, 0]) > 0 {}
    sleeps(fd);
    sleeps(other);
    let (n, revents) = woken(fd, move || close(&[other]));
    assert_eq!((n, revents), (1, POLLHUP));
    close(&[fd]);
}

/// `pipe_poll`: a pipe end polled for no event sleeps while the other
/// is open, with data queued or the buffer full; the read end wakes with POLLHUP when the last writer
/// closes, and the write end with POLLERR, never POLLHUP, when the
/// last reader does.
#[test]
fn an_eventless_pipe_poll_wakes_for_the_other_end_close() {
    let _view = crate::vfs::test_view();
    for (end, revents) in [(0, POLLHUP), (1, POLLERR)] {
        let mut pipe = [0i32; 2];
        assert_eq!(
            fs::pipe2([pipe.as_mut_ptr() as u64, O_NONBLOCK | O_CLOEXEC, 0, 0, 0, 0]),
            0
        );
        let (fd, other) = (pipe[end] as i64, pipe[1 - end] as i64);
        sleeps(fd);
        // The read end with data queued, the write end with the
        // buffer full.
        let writer = pipe[1];
        // SAFETY: writing to our own non-blocking pipe.
        while unsafe { libc::write(writer, [0u8; 512].as_ptr().cast(), 512) } > 0 && end == 1 {}
        sleeps(fd);
        let (n, polled_revents) = woken(fd, move || close(&[other]));
        assert_eq!((n, polled_revents), (1, revents), "end {end}");
        assert_eq!(polled(fd, 0), (1, revents));
        if end == 1 {
            assert_eq!(polled(fd, POLLOUT).1 & (POLLERR | POLLHUP), POLLERR);
        }
        close(&[fd]);
    }
}

/// ppoll on `entries` for up to `ms`: the count.
fn polled_all(entries: &mut [libc::pollfd], ms: i64) -> i64 {
    let mut timeout = [ms / 1000, ms % 1000 * 1_000_000];
    ppoll([
        entries.as_mut_ptr() as u64,
        entries.len() as u64,
        timeout.as_mut_ptr() as u64,
        0,
        0,
        0,
    ])
}

/// A guest AF_UNIX stream socketpair, non-blocking.
fn unix_pair() -> (i64, i64) {
    let mut pair = [0i32; 2];
    assert_eq!(
        crate::sys::net::socketpair([1, 1 | O_NONBLOCK, 0, pair.as_mut_ptr() as u64, 0, 0]),
        0
    );
    (pair[0] as i64, pair[1] as i64)
}

pub(super) fn shut(fd: i64, how: u64) {
    assert_eq!(crate::sys::net::shutdown([fd as u64, how, 0, 0, 0, 0]), 0);
}

/// `unix_poll` reports POLLHUP only once both directions are shut
/// (`sk_shutdown == SHUTDOWN_MASK`), a receive shutdown alone as
/// POLLIN|POLLRDNORM|POLLRDHUP: a poll or epoll interest with no event
/// sleeps through the peer's SHUT_WR and its own SHUT_RD, and wakes
/// for the peer's close that completes them.
#[test]
fn an_eventless_unix_poll_sleeps_through_a_half_close() {
    let _view = crate::vfs::test_view();
    let (fd, other) = unix_pair();
    shut(other, 1);
    sleeps(fd);
    let eventless = watching(fd, 0);
    assert_eq!(waited(eventless, 50).0, 0);
    assert_eq!(
        polled(fd, POLLIN | POLLRDHUP | POLLOUT),
        (1, POLLIN | POLLRDHUP | POLLOUT)
    );
    let readable = watching(fd, 0x1 | 0x2000);
    assert_eq!(waited(readable, 0), (1, 0x1 | 0x2000));
    let (n, revents) = woken(fd, move || close(&[other]));
    assert_eq!((n, revents), (1, POLLHUP));
    assert_eq!(waited(eventless, 0), (1, 0x10));
    close(&[fd, eventless, readable]);
    let (fd, other) = unix_pair();
    shut(fd, 0);
    sleeps(fd);
    assert_eq!(polled(fd, POLLIN | POLLRDHUP), (1, POLLIN | POLLRDHUP));
    let (n, revents) = woken(fd, move || close(&[other]));
    assert_eq!((n, revents), (1, POLLHUP));
    close(&[fd]);
}

/// Entries for no event, one socket's twice, poll with others: each
/// reports its own readiness, and a hangup every entry of its socket.
#[test]
fn eventless_entries_mix_with_others() {
    let _view = crate::vfs::test_view();
    let (fd, other) = unix_pair();
    let (data, sender) = unix_pair();
    let entry = |fd: i64, events: i16| libc::pollfd {
        fd: fd as i32,
        events,
        revents: 0,
    };
    let mut entries = [
        entry(fd, 0),
        entry(data, POLLIN),
        entry(fd, 0),
        entry(fd, POLLOUT),
    ];
    assert_eq!(polled_all(&mut entries[..3], 50), 0);
    let byte = 0u8;
    assert_eq!(
        crate::sys::net::sendto([sender as u64, &byte as *const u8 as u64, 1, 0, 0, 0]),
        1
    );
    assert_eq!(polled_all(&mut entries, 2_000), 2);
    assert_eq!(entries.map(|e| e.revents), [0, POLLIN, 0, POLLOUT]);
    let mut buffer = [0u8; 4];
    assert_eq!(received(data, &mut buffer), 1);
    let thread = after(100, move || close(&[other]));
    assert_eq!(polled_all(&mut entries[..3], 5_000), 2);
    thread.join().unwrap();
    assert_eq!(entries.map(|e| e.revents)[..3], [POLLHUP, 0, POLLHUP]);
    close(&[fd, data, sender]);
}

extern "C" fn interrupt(_: i32) {}

/// A signal interrupts a poll for no event with EINTR, and the wait's
/// own descriptors go with it.
#[test]
fn an_eventless_poll_is_interruptible() {
    // A signal handler is installed for the process.
    if crate::sys::fdtab::isolated_kernel_test(
        "sys::poll::reportable_tests::eventless::an_eventless_poll_is_interruptible",
    ) {
        return;
    }
    let _view = crate::vfs::test_view();
    // SAFETY: a handler without SA_RESTART, for this process only.
    unsafe {
        let mut action: libc::sigaction = std::mem::zeroed();
        action.sa_sigaction = interrupt as *const () as usize;
        libc::sigemptyset(&mut action.sa_mask);
        assert_eq!(
            libc::sigaction(libc::SIGUSR2, &action, std::ptr::null_mut()),
            0
        );
    }
    let (fd, other) = unix_pair();
    // SAFETY: probing the lowest free descriptor number.
    let lowest_free = || unsafe {
        let probe = libc::dup(0);
        libc::close(probe);
        probe
    };
    let free = lowest_free();
    let (tx, rx) = std::sync::mpsc::channel();
    let poller = std::thread::spawn(move || {
        // SAFETY: this thread's own handle.
        tx.send(unsafe { libc::pthread_self() } as usize).unwrap();
        polled_for(fd, 0, 5_000)
    });
    let thread = rx.recv().unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    while !poller.is_finished() {
        assert!(std::time::Instant::now() < deadline);
        // SAFETY: signalling the polling thread, which is still joinable.
        assert_eq!(
            unsafe { libc::pthread_kill(thread as libc::pthread_t, libc::SIGUSR2) },
            0
        );
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    assert_eq!(poller.join().unwrap(), (-(crate::errno::EINTR as i64), 0));
    assert_eq!(lowest_free(), free);
    close(&[fd, other]);
}
