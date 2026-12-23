//! Pipes, FIFOs and inotify.

use super::*;

/// A pipe end of `pipe2` whose other end is closed after `fill`ing the
/// pipe from its write end: 1 byte, or until full.
fn widowed_end(end: usize, full: bool) -> i64 {
    let mut pipe = [0i32; 2];
    assert_eq!(
        fs::pipe2([pipe.as_mut_ptr() as u64, O_NONBLOCK | O_CLOEXEC, 0, 0, 0, 0]),
        0
    );
    // SAFETY: writing to our own non-blocking pipe.
    while unsafe { libc::write(pipe[1], [0u8; 512].as_ptr().cast(), 1 + 511 * full as usize) } > 0
        && full
    {}
    close(&[pipe[1 - end] as i64]);
    // A host process a test running in parallel is spawning holds a
    // copy of every descriptor until its exec drops the close-on-exec
    // ones: the other end is gone once Darwin reports the hang-up.
    let mut host = libc::pollfd {
        fd: pipe[end],
        events: POLLHUP,
        revents: 0,
    };
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    // SAFETY: one pollfd on our stack.
    while unsafe { libc::poll(&mut host, 1, 0) } >= 0
        && host.revents & POLLHUP == 0
        && std::time::Instant::now() < deadline
    {
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    assert_ne!(host.revents & POLLHUP, 0, "the other end stayed open");
    pipe[end] as i64
}

/// `pipe_poll` never reports POLLPRI, POLLRDBAND or POLLWRBAND, which
/// Darwin's poll reports for a readable or writable pipe end.
#[test]
fn a_pipe_is_never_priority_or_band() {
    let _view = crate::vfs::test_view();
    let mut pipe = [0i32; 2];
    assert_eq!(fs::pipe2([pipe.as_mut_ptr() as u64, 0, 0, 0, 0, 0]), 0);
    let (read, write) = (pipe[0] as i64, pipe[1] as i64);
    assert_eq!(polled(write, ALL), (1, POLLOUT | POLLWRNORM));
    assert_eq!(
        fs::write([write as u64, b"x".as_ptr() as u64, 1, 0, 0, 0]),
        1
    );
    assert_eq!(polled(read, ALL), (1, POLLIN | POLLRDNORM));
    assert_eq!(polled(read, POLLPRI | POLLRDBAND), (0, 0));
    let mut except = [0u64; 16];
    except[read as usize / 64] = 1 << (read % 64);
    let timeout = [0i64; 2];
    assert_eq!(
        pselect6([
            read as u64 + 1,
            0,
            0,
            except.as_mut_ptr() as u64,
            timeout.as_ptr() as u64,
            0,
        ]),
        0
    );
    close(&[read, write]);
}

/// `pipe_poll` reports a named FIFO's ends, one open for both included,
/// as a pipe's: never POLLPRI, POLLRDBAND, POLLWRBAND or POLLRDHUP.
#[test]
fn a_fifo_is_never_priority_band_or_rdhup() {
    let (_view, dir) = crate::vfs::test_view();
    let name = format!("poll-fifo-{}", std::process::id());
    let host = std::ffi::CString::new(dir.join("data").join(&name).to_str().unwrap()).unwrap();
    // SAFETY: a new FIFO in the test view's data.
    assert_eq!(unsafe { libc::mkfifo(host.as_ptr(), 0o600) }, 0);
    let guest = std::ffi::CString::new(format!("/data/{name}")).unwrap();
    let open = |mode: u64| {
        let fd = fs::openat([
            -100i64 as u64,
            guest.as_ptr() as u64,
            mode | O_NONBLOCK,
            0,
            0,
            0,
        ]);
        assert!(fd >= 0, "mode {mode}: {fd}");
        fd
    };
    let (read, write, both) = (open(0), open(1), open(2));
    assert_eq!(polled(write, ALL), (1, POLLOUT | POLLWRNORM));
    assert_eq!(
        fs::write([write as u64, b"x".as_ptr() as u64, 1, 0, 0, 0]),
        1
    );
    assert_eq!(polled(read, ALL), (1, POLLIN | POLLRDNORM));
    assert_eq!(
        polled(both, ALL | POLLRDHUP),
        (1, POLLIN | POLLRDNORM | POLLOUT | POLLWRNORM)
    );
    assert_eq!(polled(both, POLLPRI | POLLRDHUP), (0, 0));
    let mut except = [0u64; 16];
    except[both as usize / 64] = 1 << (both % 64);
    let timeout = [0i64; 2];
    assert_eq!(
        pselect6([
            both as u64 + 1,
            0,
            0,
            except.as_mut_ptr() as u64,
            timeout.as_ptr() as u64,
            0,
        ]),
        0
    );
    close(&[read, write, both]);
    // SAFETY: the FIFO made above.
    assert_eq!(unsafe { libc::unlink(host.as_ptr()) }, 0);
}

/// `pipe_poll`: a write end without readers is POLLERR, never POLLHUP,
/// with POLLOUT|POLLWRNORM when the pipe isn't full, and readable and
/// writable to select, which counts POLLERR in both sets (LTP poll01,
/// epoll_wait02, select01 style).
#[test]
fn a_pipe_writer_without_readers_is_pollerr() {
    let _view = crate::vfs::test_view();
    const EPOLLOUT: u64 = 0x4;
    const EPOLLERR: u64 = 0x8;
    const EPOLLWRNORM: u64 = 0x100;
    const EPOLLET: u32 = 1 << 31;
    let fd = widowed_end(1, false);
    assert_eq!(
        polled(fd, POLLOUT | POLLWRNORM),
        (1, POLLOUT | POLLWRNORM | POLLERR)
    );
    assert_eq!(polled(fd, ALL), (1, POLLOUT | POLLWRNORM | POLLERR));
    assert_eq!(polled(fd, POLLIN), (1, POLLERR));
    assert_eq!(polled(fd, 0), (1, POLLERR));
    assert_eq!(selected(fd), (2, true, true));
    for (events, fired) in [
        (0x4 | 0x100, EPOLLOUT | EPOLLWRNORM | EPOLLERR),
        (0x1 | 0x4, EPOLLOUT | EPOLLERR),
        (0x1, EPOLLERR),
        (0, EPOLLERR),
    ] {
        let level = watching(fd, events);
        assert_eq!(waited(level, 0), (1, fired), "events {events:#x}");
        assert_eq!(waited(level, 0), (1, fired), "events {events:#x}");
        let edge = watching(fd, events | EPOLLET);
        assert_eq!(waited(edge, 0), (1, fired), "events {events:#x}");
        assert_eq!(waited(edge, 0).0, 0, "events {events:#x}");
        close(&[level, edge]);
    }
    close(&[fd]);
    // Darwin frees the pipe's buffer with its last reader, so a full
    // pipe's writer reports room too, where Linux's is POLLERR alone
    // (#2815).
    let fd = widowed_end(1, true);
    assert_eq!(polled(fd, POLLOUT), (1, POLLOUT | POLLERR));
    assert_eq!(selected(fd), (2, true, true));
    let level = watching(fd, 0x4);
    assert_eq!(waited(level, 0), (1, EPOLLOUT | EPOLLERR));
    close(&[level, fd]);
}

/// `pipe_poll`: a read end without writers is POLLHUP, with
/// POLLIN|POLLRDNORM while data is queued, and only readable to select.
#[test]
fn a_pipe_reader_without_writers_hangs_up() {
    let _view = crate::vfs::test_view();
    const EPOLLIN: u64 = 0x1;
    const EPOLLHUP: u64 = 0x10;
    const EPOLLRDNORM: u64 = 0x40;
    const EPOLLET: u32 = 1 << 31;
    let fd = widowed_end(0, false);
    assert_eq!(
        polled(fd, POLLIN | POLLRDNORM),
        (1, POLLIN | POLLRDNORM | POLLHUP)
    );
    assert_eq!(polled(fd, ALL), (1, POLLIN | POLLRDNORM | POLLHUP));
    assert_eq!(polled(fd, POLLIN | POLLRDHUP), (1, POLLIN | POLLHUP));
    assert_eq!(selected(fd), (1, true, false));
    for (events, fired) in [
        (0x1 | 0x40, EPOLLIN | EPOLLRDNORM | EPOLLHUP),
        (0x4, EPOLLHUP),
        (0, EPOLLHUP),
    ] {
        let level = watching(fd, events);
        assert_eq!(waited(level, 0), (1, fired), "events {events:#x}");
        assert_eq!(waited(level, 0), (1, fired), "events {events:#x}");
        let edge = watching(fd, events | EPOLLET);
        assert_eq!(waited(edge, 0), (1, fired), "events {events:#x}");
        assert_eq!(waited(edge, 0).0, 0, "events {events:#x}");
        close(&[level, edge]);
    }
    let mut byte = 0u8;
    assert_eq!(
        fs::read([fd as u64, &mut byte as *mut u8 as u64, 1, 0, 0, 0]),
        1
    );
    assert_eq!(polled(fd, POLLIN | POLLRDNORM), (1, POLLHUP));
    assert_eq!(polled(fd, 0), (1, POLLHUP));
    assert_eq!(polled(fd, POLLRDHUP), (1, POLLHUP));
    assert_eq!(selected(fd), (1, true, false));
    let level = watching(fd, 0x1 | 0x2000);
    assert_eq!(waited(level, 0), (1, EPOLLHUP));
    close(&[level, fd]);
}

/// inotify_poll (man 7 inotify, LTP inotify): poll, select and a
/// level-triggered epoll find an inotify readable exactly while events
/// are queued, so a wait on one whose host notes decoded to nothing
/// (here a delete outside its IN_CREATE mask) sleeps, and IN_IGNORED of
/// a removed watch makes it readable.
#[test]
fn an_inotify_is_readable_only_while_events_are_queued() {
    let (_vfs, view) = crate::vfs::test_view();
    let dir = view.join("data/inotify-readiness");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let notify = inotify::inotify_init1([O_NONBLOCK, 0, 0, 0, 0, 0]);
    assert!(notify >= 0);
    let path = std::ffi::CString::new("/data/inotify-readiness").unwrap();
    const IN_CREATE: u64 = 0x100;
    let wd = inotify::inotify_add_watch([notify as u64, path.as_ptr() as u64, IN_CREATE, 0, 0, 0]);
    assert!(wd > 0, "{wd}");
    let ep = watching(notify, 0x1);
    let mut buf = [0u64; 32];
    let buf = buf.as_mut_ptr();
    let read = || inotify::read(notify as i32, buf as u64, 256);
    let quiet = |what: &str| {
        assert_eq!(polled(notify, ALL), (0, 0), "{what}");
        assert_eq!(selected(notify), (0, false, false), "{what}");
        assert_eq!(waited(ep, 0).0, 0, "{what}");
    };
    let queued = |what: &str| {
        assert_eq!(polled(notify, ALL), (1, POLLIN | POLLRDNORM), "{what}");
        assert_eq!(selected(notify), (1, true, false), "{what}");
        assert_eq!(waited(ep, 0), (1, 0x1), "{what}");
    };
    quiet("empty");
    let file = dir.join("file");
    std::fs::write(&file, b"x").unwrap();
    queued("created");
    assert_eq!(read(), Some(32));
    quiet("drained");
    assert_eq!(read(), Some(-(crate::errno::EAGAIN as i64)));
    // Each check after its own note, as a check collects the note.
    let noise = |n: usize| {
        let entry = dir.join(format!("noise-{n}"));
        std::fs::write(&entry, b"").unwrap();
        assert_eq!(read(), Some(32));
        std::fs::remove_file(entry).unwrap();
    };
    noise(0);
    assert_eq!(polled(notify, ALL), (0, 0));
    noise(1);
    assert_eq!(selected(notify), (0, false, false));
    noise(2);
    let cpu = || {
        let mut t = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        assert_eq!(
            unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut t) },
            0
        );
        t.tv_sec as i64 * 1_000_000_000 + t.tv_nsec as i64
    };
    let (started, spent) = (std::time::Instant::now(), cpu());
    assert_eq!(waited(ep, 200).0, 0);
    assert!(started.elapsed() >= std::time::Duration::from_millis(200));
    assert!(cpu() - spent < 50_000_000, "epoll_pwait spun");
    noise(3);
    let mut entry = libc::pollfd {
        fd: notify as i32,
        events: POLLIN,
        revents: 0,
    };
    let mut timeout = [0i64, 200_000_000];
    let started = std::time::Instant::now();
    assert_eq!(
        ppoll([
            &mut entry as *mut _ as u64,
            1,
            timeout.as_mut_ptr() as u64,
            0,
            0,
            0
        ]),
        0
    );
    assert!(started.elapsed() >= std::time::Duration::from_millis(200));
    noise(4);
    let (word, bit) = (notify as usize / 64, 1u64 << (notify % 64));
    let mut set = [0u64; 16];
    set[word] = bit;
    let mut timeout = [0i64, 200_000_000];
    let started = std::time::Instant::now();
    assert_eq!(
        pselect6([
            notify as u64 + 1,
            set.as_mut_ptr() as u64,
            0,
            0,
            timeout.as_mut_ptr() as u64,
            0,
        ]),
        0
    );
    assert!(started.elapsed() >= std::time::Duration::from_millis(200));
    assert_eq!((set[word], timeout), (0, [0, 0]));
    assert_eq!(
        inotify::inotify_rm_watch([notify as u64, wd as u64, 0, 0, 0, 0]),
        0
    );
    queued("watch removed");
    assert_eq!(read(), Some(16));
    assert_eq!(unsafe { buf.read() } >> 32, 0x8000, "IN_IGNORED");
    quiet("IN_IGNORED read");
    std::fs::remove_dir_all(&dir).unwrap();
    close(&[ep, notify]);
}
