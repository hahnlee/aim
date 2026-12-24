use super::*;
use crate::sys::{epoll, event, fs, inotify, wait};

mod counters;
mod devices;
mod epolls;
mod eventless;
mod fifos;
mod pending_errors;
mod pidfd;
mod pipes;
mod room;
mod unconnected_tcp;
mod unix_sockets;

const O_NONBLOCK: u64 = 0o4000;
/// For a pipe whose ends' close a test awaits: a process spawned
/// meanwhile by a test running in parallel (an isolated kernel test's,
/// a sleep) would otherwise inherit and hold them open for its life.
const O_CLOEXEC: u64 = 0o2000000;
/// Every event bit a guest may ask poll for.
const ALL: i16 = POLLIN | POLLPRI | POLLOUT | POLLRDNORM | POLLRDBAND | POLLWRNORM | POLLWRBAND;

/// ppoll on one fd without waiting: (count, revents).
fn polled(fd: i64, events: i16) -> (i64, i16) {
    let mut entry = libc::pollfd {
        fd: fd as i32,
        events,
        revents: 0,
    };
    let mut timeout = [0i64; 2];
    let n = ppoll([
        &mut entry as *mut _ as u64,
        1,
        timeout.as_mut_ptr() as u64,
        0,
        0,
        0,
    ]);
    (n, entry.revents)
}

/// pselect6 on one fd in the read and write sets, without waiting:
/// (count, in the read set, in the write set).
fn selected(fd: i64) -> (i64, bool, bool) {
    let (word, bit) = (fd as usize / 64, 1u64 << (fd % 64));
    let (mut read, mut write) = ([0u64; 16], [0u64; 16]);
    read[word] = bit;
    write[word] = bit;
    let mut timeout = [0i64; 2];
    let n = pselect6([
        fd as u64 + 1,
        read.as_mut_ptr() as u64,
        write.as_mut_ptr() as u64,
        0,
        timeout.as_mut_ptr() as u64,
        0,
    ]);
    (n, read[word] == bit, write[word] == bit)
}

/// A new epoll watching `fd` for `events`, with `fd` as data.
fn watching(fd: i64, events: u32) -> i64 {
    let ep = epoll::epoll_create1([0; 6]);
    assert!(ep >= 0);
    let interest = [events as u64, fd as u64];
    assert_eq!(
        epoll::epoll_ctl([ep as u64, 1, fd as u64, interest.as_ptr() as u64, 0, 0]),
        0
    );
    ep
}

/// epoll_pwait on `ep` for up to `ms`: (count, events of the first).
fn waited(ep: i64, ms: i64) -> (i64, u64) {
    let mut event = [0u64; 2];
    let n = epoll::epoll_pwait([ep as u64, event.as_mut_ptr() as u64, 1, ms as u64, 0, 0]);
    (n, event[0])
}

fn close(fds: &[i64]) {
    for &fd in fds {
        assert_eq!(fs::close([fd as u64, 0, 0, 0, 0, 0]), 0);
    }
}

/// This thread's CPU time in nanoseconds.
fn thread_cpu() -> i64 {
    let mut t = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: a timespec on the stack.
    assert_eq!(
        unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut t) },
        0
    );
    t.tv_sec * 1_000_000_000 + t.tv_nsec
}

/// A guest IPv4 socket of `kind`, non-blocking, connected to loopback
/// `port`: (fd, connect's result).
fn connected_to(kind: u64, port: u16) -> (i64, i64) {
    let fd = crate::sys::net::socket([2, kind | O_NONBLOCK, 0, 0, 0, 0]);
    assert!(fd >= 0, "socket {fd}");
    let mut address = [0u8; 16];
    address[..2].copy_from_slice(&2u16.to_le_bytes());
    address[2..4].copy_from_slice(&port.to_be_bytes());
    address[4..8].copy_from_slice(&[127, 0, 0, 1]);
    let connected = crate::sys::net::connect([fd as u64, address.as_ptr() as u64, 16, 0, 0, 0]);
    (fd, connected)
}

/// A guest socket of `kind` connected to a closed loopback port.
fn refused(kind: u64) -> (i64, i64) {
    // Free in the protocol asked for: a port UDP has free may be TCP's.
    let any = "127.0.0.1:0";
    let address = if kind == 1 {
        std::net::TcpListener::bind(any).unwrap().local_addr()
    } else {
        std::net::UdpSocket::bind(any).unwrap().local_addr()
    };
    let port = address.unwrap().port();
    connected_to(kind, port)
}

/// Send a byte on `fd`, a UDP socket connected to a closed port, until
/// `wait` sees the ICMP port unreachable it draws, for up to 10 s:
/// Darwin rate-limits ICMP errors (net.inet.icmp.icmplim) and drops
/// them under load (#2803). A send that finds an error pending returns
/// it, so `wait`'s first event is the error of the last send.
fn refusal<E>(fd: i64, mut wait: impl FnMut() -> (i64, E)) -> (i64, E) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let byte = 0u8;
        let sent = crate::sys::net::sendto([fd as u64, &byte as *const u8 as u64, 1, 0, 0, 0]);
        assert!(sent == 1 || sent == -111, "sendto {sent}");
        let waited = wait();
        if waited.0 != 0 || std::time::Instant::now() >= deadline {
            return waited;
        }
    }
}

/// recvfrom into `buffer`, without an address.
fn received(fd: i64, buffer: &mut [u8]) -> i64 {
    crate::sys::net::recvfrom([
        fd as u64,
        buffer.as_mut_ptr() as u64,
        buffer.len() as u64,
        0,
        0,
        0,
    ])
}

/// `send`'s result, and whether it raised SIGPIPE at this thread.
fn raised(send: &dyn Fn() -> i64) -> (i64, bool) {
    // SAFETY: this thread's signal mask and pending SIGPIPE.
    unsafe {
        let mut pipe: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut pipe);
        libc::sigaddset(&mut pipe, libc::SIGPIPE);
        let mut old: libc::sigset_t = std::mem::zeroed();
        libc::pthread_sigmask(libc::SIG_BLOCK, &pipe, &mut old);
        let r = send();
        let mut pending: libc::sigset_t = std::mem::zeroed();
        libc::sigpending(&mut pending);
        let raised = libc::sigismember(&pending, libc::SIGPIPE) == 1;
        if raised {
            let mut signal = 0;
            libc::sigwait(&pipe, &mut signal);
        }
        libc::pthread_sigmask(libc::SIG_SETMASK, &old, std::ptr::null_mut());
        (r, raised)
    }
}
