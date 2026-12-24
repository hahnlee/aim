//! `pipe_poll` of a named FIFO whose other end is gone (#2819): poll01,
//! epoll_wait02 and select01 style.

use super::*;
use std::time::{Duration, Instant};

const EPOLLIN: u64 = 0x1;
const EPOLLOUT: u64 = 0x4;
const EPOLLERR: u64 = 0x8;
const EPOLLHUP: u64 = 0x10;
const EPOLLONESHOT: u32 = 1 << 30;
const EPOLLET: u32 = 1 << 31;
const READ: u64 = 0;
const WRITE: u64 = 1;

/// A FIFO in the test view's data.
struct Fifo {
    host: std::ffi::CString,
    guest: std::ffi::CString,
}

impl Fifo {
    fn new(dir: &std::path::Path, name: &str) -> Self {
        let name = format!("{name}-{}", std::process::id());
        let host = std::ffi::CString::new(dir.join("data").join(&name).to_str().unwrap()).unwrap();
        // SAFETY: a new FIFO in the test view's data.
        assert_eq!(unsafe { libc::mkfifo(host.as_ptr(), 0o600) }, 0);
        Self {
            host,
            guest: std::ffi::CString::new(format!("/data/{name}")).unwrap(),
        }
    }

    fn open(&self, mode: u64) -> i64 {
        let path = self.guest.as_ptr() as u64;
        let fd = fs::openat([-100i64 as u64, path, mode | O_CLOEXEC, 0, 0, 0]);
        assert!(fd >= 0, "mode {mode:#o}: {fd}");
        fd
    }

    /// A read end and a write end, both non-blocking.
    fn ends(&self) -> (i64, i64) {
        let read = self.open(READ | O_NONBLOCK);
        (read, self.open(WRITE | O_NONBLOCK))
    }

    fn unlink(&self) {
        // SAFETY: the FIFO made above.
        unsafe { libc::unlink(self.host.as_ptr()) };
    }
}

impl Drop for Fifo {
    fn drop(&mut self) {
        self.unlink();
    }
}

/// ppoll on one fd for up to 5 s: a process spawned by a test running in
/// parallel holds the end just closed until its exec.
fn awaited(fd: i64, events: i16) -> (i64, i16) {
    let mut entry = libc::pollfd {
        fd: fd as i32,
        events,
        revents: 0,
    };
    let mut timeout = [5i64, 0];
    let timeout = timeout.as_mut_ptr() as u64;
    let n = ppoll([&mut entry as *mut _ as u64, 1, timeout, 0, 0, 0]);
    (n, entry.revents)
}

fn read(fd: i64) -> i64 {
    let mut byte = 0u8;
    fs::read([fd as u64, &mut byte as *mut u8 as u64, 1, 0, 0, 0])
}

fn write(fd: i64, bytes: &[u8]) -> i64 {
    fs::write([
        fd as u64,
        bytes.as_ptr() as u64,
        bytes.len() as u64,
        0,
        0,
        0,
    ])
}

/// Clear O_NONBLOCK, as a reader that opened without waiting does.
fn block(fd: i64) {
    assert_eq!(fs::fcntl([fd as u64, 4, 0, 0, 0, 0]), 0);
}

#[test]
fn a_fifo_reader_without_writers_hangs_up() {
    let (_view, dir) = crate::vfs::test_view();
    let fifo = Fifo::new(dir, "reader");
    let fd = fifo.open(READ | O_NONBLOCK);
    // No hangup before the first writer, even once a read found none.
    assert_eq!(polled(fd, ALL), (0, 0));
    assert_eq!(read(fd), 0);
    assert_eq!(polled(fd, ALL), (0, 0));
    let writer = fifo.open(WRITE);
    assert_eq!(polled(fd, ALL), (0, 0));
    assert_eq!(read(fd), -(crate::errno::EAGAIN as i64));
    assert_eq!(write(writer, b"x"), 1);
    close(&[writer]);
    assert_eq!(read(fd), 1);
    // It stays however often it is read, by a dup too.
    let dup = fs::dup([fd as u64, 0, 0, 0, 0, 0]);
    for fd in [fd, dup] {
        assert_eq!(awaited(fd, ALL), (1, POLLHUP));
        assert_eq!(polled(fd, 0), (1, POLLHUP));
        assert_eq!(selected(fd), (1, true, false));
        assert_eq!(read(fd), 0);
    }
    assert_eq!(polled(fd, POLLIN), (1, POLLHUP));
    close(&[dup]);
    for events in [0x1, 0x4, 0] {
        let level = watching(fd, events);
        assert_eq!(waited(level, 0), (1, EPOLLHUP), "events {events:#x}");
        assert_eq!(waited(level, 0), (1, EPOLLHUP), "events {events:#x}");
        let outer = watching(level, 0x1);
        assert_eq!(waited(outer, 0), (1, EPOLLIN), "events {events:#x}");
        assert_eq!(polled(level, POLLIN), (1, POLLIN));
        close(&[outer, level]);
    }
    let once = watching(fd, 0x1 | EPOLLONESHOT);
    assert_eq!(waited(once, 0), (1, EPOLLHUP));
    assert_eq!(waited(once, 0).0, 0);
    // A writer ends it, whose close is an edge again.
    let edge = watching(fd, 0x1 | EPOLLET);
    for _ in 0..2 {
        assert_eq!(waited(edge, 5000), (1, EPOLLHUP));
        assert_eq!(waited(edge, 0).0, 0);
        let writer = fifo.open(WRITE);
        assert_eq!(polled(fd, ALL), (0, 0));
        assert_eq!(waited(edge, 0).0, 0);
        assert_eq!(waited(once, 0).0, 0);
        close(&[writer]);
    }
    close(&[once, edge, fd]);
}

/// A poll of an epoll takes no wakeup from the wait on it: one that began
/// before the FIFO, whose hangup no knote fires for, still sees it.
#[test]
fn a_poll_of_an_epoll_leaves_its_waiters_wakeup() {
    let (_view, dir) = crate::vfs::test_view();
    let fifo = Fifo::new(dir, "epoll-waiter");
    let (fd, writer) = fifo.ends();
    close(&[writer]);
    assert_eq!(awaited(fd, 0), (1, POLLHUP));
    let ep = epoll::epoll_create1([0; 6]);
    for _ in 0..30 {
        let done = std::sync::atomic::AtomicBool::new(false);
        std::thread::scope(|scope| {
            let waiter = scope.spawn(|| waited(ep, 5000));
            let poller = scope.spawn(|| {
                while !done.load(std::sync::atomic::Ordering::Relaxed) {
                    polled(ep, POLLIN);
                }
            });
            std::thread::sleep(Duration::from_millis(5));
            let interest = [0x1u64, 0];
            let ctl = |op: u64| {
                epoll::epoll_ctl([ep as u64, op, fd as u64, interest.as_ptr() as u64, 0, 0])
            };
            let start = Instant::now();
            assert_eq!(ctl(1), 0);
            assert_eq!(waiter.join().unwrap(), (1, EPOLLHUP));
            assert!(start.elapsed() < Duration::from_secs(2));
            done.store(true, std::sync::atomic::Ordering::Relaxed);
            poller.join().unwrap();
            assert_eq!(ctl(2), 0);
        });
    }
    close(&[ep, fd]);
}

/// A blocking reader's poll after its end, linked or not.
#[test]
fn a_blocking_fifo_reader_ends_and_hangs_up() {
    let (_view, dir) = crate::vfs::test_view();
    let fifo = Fifo::new(dir, "blocking");
    let (fd, writer) = fifo.ends();
    block(fd);
    std::thread::scope(|scope| {
        let reader = scope.spawn(|| (read(fd), read(fd)));
        std::thread::sleep(Duration::from_millis(50));
        assert!(!reader.is_finished());
        assert_eq!(write(writer, b"x"), 1);
        std::thread::sleep(Duration::from_millis(50));
        close(&[writer]);
        assert_eq!(reader.join().unwrap(), (1, 0));
    });
    assert_eq!(polled(fd, POLLIN), (1, POLLHUP));
    // Neither a writer nor a hangup: the end, at once.
    let fresh = Fifo::new(dir, "fresh");
    let quiet = fresh.open(READ | O_NONBLOCK);
    block(quiet);
    assert_eq!(read(quiet), 0);
    assert_eq!(polled(quiet, POLLIN), (0, 0));
    fifo.unlink();
    assert_eq!(read(fd), 0);
    assert_eq!(polled(fd, POLLIN), (1, POLLHUP));
    close(&[fd, quiet]);
}

#[test]
fn a_fifo_writer_without_readers_is_pollerr() {
    let (_view, dir) = crate::vfs::test_view();
    let fifo = Fifo::new(dir, "writer");
    let (reader, fd) = fifo.ends();
    assert_eq!(polled(fd, ALL), (1, POLLOUT | POLLWRNORM));
    assert_eq!(polled(fd, 0), (0, 0));
    close(&[reader]);
    // Polling raises no signal, writing does.
    assert_eq!(raised(&|| awaited(fd, 0).0), (1, false));
    assert_eq!(polled(fd, ALL), (1, POLLOUT | POLLWRNORM | POLLERR));
    assert_eq!(selected(fd), (2, true, true));
    assert_eq!(raised(&|| write(fd, b"x")), (-32, true));
    for (events, fired) in [(0x4, EPOLLOUT | EPOLLERR), (0x1, EPOLLERR), (0, EPOLLERR)] {
        let level = watching(fd, events);
        assert_eq!(waited(level, 0), (1, fired), "events {events:#x}");
        assert_eq!(waited(level, 0), (1, fired), "events {events:#x}");
        let edge = watching(fd, events | EPOLLET);
        assert_eq!(waited(edge, 0), (1, fired), "events {events:#x}");
        assert_eq!(waited(edge, 0).0, 0, "events {events:#x}");
        close(&[level, edge]);
    }
    let reader = fifo.open(READ | O_NONBLOCK);
    assert_eq!(polled(fd, ALL), (1, POLLOUT | POLLWRNORM));
    // A full one is not writable, and a write blocked on it ends.
    while write(fd, &[0; 512]) > 0 {}
    assert_eq!(polled(fd, ALL), (0, 0));
    block(fd);
    std::thread::scope(|scope| {
        let writer = scope.spawn(|| raised(&|| write(fd, &[0; 512])));
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(polled(fd, ALL), (0, 0));
        close(&[reader]);
        assert_eq!(writer.join().unwrap(), (-32, true));
    });
    assert_eq!(polled(fd, ALL), (1, POLLERR));
    close(&[fd]);
}

/// Waits without limit that the other end's close ends, a killed process's
/// included, and that sleep until then.
#[test]
fn a_blocked_wait_ends_with_the_fifo_s_other_end() {
    let (_view, dir) = crate::vfs::test_view();
    let fifo = Fifo::new(dir, "waits");
    let forever = |fd: i64, events: i16| {
        let mut entry = libc::pollfd {
            fd: fd as i32,
            events,
            revents: 0,
        };
        let n = ppoll([&mut entry as *mut _ as u64, 1, 0, 0, 0, 0]);
        assert_eq!(n, 1);
        entry.revents
    };
    let select = |fd: i64| {
        let mut set = [0u64; 16];
        set[fd as usize / 64] = 1 << (fd % 64);
        pselect6([fd as u64 + 1, set.as_mut_ptr() as u64, 0, 0, 0, 0])
    };
    let waits: [(&str, bool, &dyn Fn(i64)); 7] = [
        ("ppoll", true, &|fd| {
            assert_eq!(forever(fd, POLLIN), POLLHUP)
        }),
        ("eventless", true, &|fd| assert_eq!(forever(fd, 0), POLLHUP)),
        ("pselect6", true, &|fd| assert_eq!(select(fd), 1)),
        ("epoll", true, &|fd| {
            let ep = watching(fd, 0x1 | EPOLLET);
            assert_eq!(waited(ep, -1), (1, EPOLLHUP));
            close(&[ep]);
        }),
        ("nested", true, &|fd| {
            let ep = watching(fd, 0x1);
            let outer = watching(ep, 0x1);
            assert_eq!(forever(ep, POLLIN), POLLIN);
            assert_eq!(waited(outer, -1), (1, EPOLLIN));
            close(&[outer, ep]);
        }),
        ("added", true, &|fd| {
            let ep = epoll::epoll_create1([0; 6]);
            std::thread::scope(|scope| {
                let wait = scope.spawn(|| waited(ep, -1));
                std::thread::sleep(Duration::from_millis(20));
                let interest = [0x1u64, 0];
                let interest = interest.as_ptr() as u64;
                let added = epoll::epoll_ctl([ep as u64, 1, fd as u64, interest, 0, 0]);
                assert_eq!(added, 0);
                assert_eq!(wait.join().unwrap(), (1, EPOLLHUP));
            });
            close(&[ep]);
        }),
        ("writer", false, &|fd| assert_eq!(forever(fd, 0), POLLERR)),
    ];
    for (name, reader, wait) in waits {
        let (read, write) = fifo.ends();
        let (fd, other) = if reader { (read, write) } else { (write, read) };
        // The other end's last holder is a process that is killed.
        use std::os::fd::FromRawFd;
        // SAFETY: a new descriptor, owned by the command until the spawn.
        let held = unsafe {
            let held = libc::fcntl(other as i32, libc::F_DUPFD_CLOEXEC, 0);
            std::process::Stdio::from_raw_fd(held)
        };
        let mut child = std::process::Command::new("/bin/sleep")
            .arg("60")
            .stdin(held)
            .spawn()
            .unwrap();
        close(&[other]);
        std::thread::scope(|scope| {
            let started = Instant::now();
            scope.spawn(|| {
                std::thread::sleep(Duration::from_millis(300));
                child.kill().unwrap();
                child.wait().unwrap();
            });
            let spent = thread_cpu();
            wait(fd);
            let waited = started.elapsed();
            assert!(waited >= Duration::from_millis(300), "{name}: {waited:?}");
            assert!(waited < Duration::from_secs(5), "{name}: {waited:?}");
            assert!(thread_cpu() - spent < 50_000_000, "{name} spun");
        });
        close(&[fd]);
    }
}

/// A signal that arrives with the hangup does not hide it: Linux polls the
/// files again before it gives up for a signal.
#[test]
fn a_fifo_hangup_precedes_a_signal() {
    // A child a test running in parallel spawns holds the closed end until
    // its exec, which may follow the signal.
    if crate::sys::fdtab::isolated_kernel_test(
        "sys::poll::reportable_tests::fifos::a_fifo_hangup_precedes_a_signal",
    ) {
        return;
    }
    let (_view, dir) = crate::vfs::test_view();
    let fifo = Fifo::new(dir, "signal");
    extern "C" fn ignore(_: i32) {}
    // SAFETY: a handler that does nothing, restored below.
    let old = unsafe {
        let mut action: libc::sigaction = std::mem::zeroed();
        action.sa_sigaction = ignore as *const () as usize;
        let mut old = std::mem::zeroed();
        assert_eq!(libc::sigaction(libc::SIGWINCH, &action, &mut old), 0);
        old
    };
    // SAFETY: this thread.
    let waiter = unsafe { libc::pthread_self() } as usize;
    let ppolled = |fd: i64| {
        let mut entry = libc::pollfd {
            fd: fd as i32,
            events: POLLIN,
            revents: 0,
        };
        ppoll([&mut entry as *mut _ as u64, 1, 0, 0, 0, 0])
    };
    let epolled = |fd: i64| {
        let ep = watching(fd, 0x1);
        let n = waited(ep, -1).0;
        close(&[ep]);
        n
    };
    let waits: [&dyn Fn(i64) -> i64; 2] = [&ppolled, &epolled];
    for wait in waits {
        let (read, write) = fifo.ends();
        std::thread::scope(|scope| {
            scope.spawn(|| {
                // Into the longest wait between two looks at the FIFO.
                std::thread::sleep(Duration::from_millis(200));
                close(&[write]);
                // SAFETY: the waiting thread, which outlives this one.
                unsafe { libc::pthread_kill(waiter as libc::pthread_t, libc::SIGWINCH) };
            });
            assert_eq!(wait(read), 1);
        });
        close(&[read]);
    }
    // SAFETY: the action replaced above.
    unsafe { libc::sigaction(libc::SIGWINCH, &old, std::ptr::null_mut()) };
}
