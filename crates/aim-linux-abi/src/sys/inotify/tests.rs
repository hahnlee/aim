use super::super::fown;
use super::*;
use std::os::fd::AsRawFd;

#[test]
fn restored_aliases_share_pending_readiness() {
    if fdtab::isolated_kernel_test(
        "sys::inotify::tests::restored_aliases_share_pending_readiness",
    ) {
        return;
    }
    fdtab::init();
    let fd = inotify_init1([O_NONBLOCK, 0, 0, 0, 0, 0]) as i32;
    assert!(fd >= 0);
    let alias = super::super::fs::dup([fd as u64, 0, 0, 0, 0, 0]) as i32;
    assert!(alias >= 0);
    let Some(Kind::Inotify(ino)) = fdtab::get(fd) else {
        panic!("inotify")
    };
    ino.state
        .lock()
        .unwrap()
        .queue
        .push_back(event(1, IN_MODIFY, &[]));
    let null = std::fs::File::open("/dev/null").unwrap();
    for target in [fd, alias] {
        assert_eq!(unsafe { libc::dup2(null.as_raw_fd(), target) }, target);
    }
    after_fork_child().unwrap();
    let readable = |fd| {
        let mut poll = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        (unsafe { libc::poll(&mut poll, 1, 0) }) == 1
    };
    assert!(readable(fd) && readable(alias));
    let mut bytes = [0u8; 16];
    assert_eq!(
        read(alias, bytes.as_mut_ptr() as u64, bytes.len()),
        Some(16)
    );
    assert!(!readable(fd) && !readable(alias));
    for target in [fd, alias] {
        fdtab::close_owned_guest(target, false).unwrap();
    }
}

/// fsnotify_add_event: the queue holds max_queued_events, then one
/// IN_Q_OVERFLOW with wd -1 for all that are dropped, and once reads
/// make room the next events queue behind it; inotify_merge folds an
/// event equal to the last one queued, but never into an IN_IGNORED.
#[test]
fn a_full_queue_ends_in_one_overflow_event() {
    let mut s = State::default();
    for wd in 0..MAX_QUEUED_EVENTS as i32 + 3 {
        s.push(event(wd, IN_MODIFY, b""));
    }
    let overflow = event(-1, IN_Q_OVERFLOW, b"");
    assert_eq!(s.queue.len(), MAX_QUEUED_EVENTS + 1);
    assert_eq!(s.queue.back(), Some(&overflow));
    // The overflow event counts toward the limit, as on Linux.
    s.pop();
    s.pop();
    s.push(event(1, IN_ATTRIB, b""));
    s.push(event(2, IN_ATTRIB, b""));
    assert_eq!(s.queue.len(), MAX_QUEUED_EVENTS);
    assert_eq!(s.queue[MAX_QUEUED_EVENTS - 2], overflow);
    assert_eq!(s.queue.back(), Some(&event(1, IN_ATTRIB, b"")));
    assert_eq!(s.queue.iter().filter(|e| **e == overflow).count(), 1);
    while s.queue.len() > 1 {
        s.pop();
    }
    assert!(!s.overflowed);

    let mut s = State::default();
    for _ in 0..3 {
        s.push(event(1, IN_MODIFY, b"name"));
    }
    s.push(event(1, IN_MODIFY, b"other"));
    s.push(event(1, IN_CLOSE_WRITE, b"other"));
    for _ in 0..2 {
        s.push(event(1, IN_IGNORED, b""));
    }
    assert_eq!(s.queue.len(), 5);
}

#[test]
fn o_async_signals_the_owner_of_each_event() {
    if fdtab::isolated_kernel_test(
        "sys::inotify::tests::o_async_signals_the_owner_of_each_event",
    ) {
        return;
    }
    use super::super::signal::take_process;
    const F_GETFL: u64 = 3;
    const F_SETFL: u64 = 4;
    const O_ASYNC: u64 = 0o20000;
    const SIGIO: i32 = 29;
    const SIGRT: i32 = 35;
    fdtab::init();
    let (_vfs, view) = crate::vfs::test_view();
    std::fs::create_dir_all(view.join("data/async")).unwrap();
    let fcntl = |fd: i32, cmd, arg| super::super::fs::fcntl([fd as u64, cmd, arg, 0, 0, 0]);
    let take = |sig| {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            if let Some(info) = take_process(sig) {
                return Some(info);
            }
            if std::time::Instant::now() > deadline {
                return None;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    };
    let fd = inotify_init1([O_NONBLOCK, 0, 0, 0, 0, 0]) as i32;
    assert!(fd >= 0);
    let dir = CString::new("/data/async").unwrap();
    assert!(inotify_add_watch([fd as u64, dir.as_ptr() as u64, IN_CREATE as u64, 0, 0, 0]) > 0);
    let pid = unsafe { libc::getpid() } as u64;
    assert_eq!(fcntl(fd, fown::F_SETOWN, pid), 0);
    assert_eq!(fcntl(fd, fown::F_GETOWN, 0), pid as i64);

    // Without O_ASYNC, events queue silently.
    std::fs::write(view.join("data/async/quiet"), b"").unwrap();
    std::thread::sleep(std::time::Duration::from_millis(200));
    assert_eq!(pending_bytes(fd), Some(32));
    assert!(take_process(SIGIO).is_none());
    let mut bytes = [0u8; 64];
    assert_eq!(read(fd, bytes.as_mut_ptr() as u64, bytes.len()), Some(32));

    // O_ASYNC: an event signals the owner with no read or poll.
    assert_eq!(fcntl(fd, F_SETFL, O_NONBLOCK | O_ASYNC), 0);
    assert_ne!(fcntl(fd, F_GETFL, 0) as u64 & O_ASYNC, 0);
    std::fs::write(view.join("data/async/loud"), b"").unwrap();
    let info = take(SIGIO).expect("SIGIO");
    assert_eq!(info.code, 0x80);

    // F_SETSIG: the signal carries POLL_IN, the band and the fd.
    assert_eq!(fcntl(fd, fown::F_SETSIG, SIGRT as u64), 0);
    assert_eq!(fcntl(fd, fown::F_GETSIG, 0), SIGRT as i64);
    std::fs::write(view.join("data/async/rt"), b"").unwrap();
    let info = take(SIGRT).expect("F_SETSIG signal");
    assert_eq!((info.code, info.fields[0]), (1, 0x41));
    assert_eq!(info.fields[1] as i32, fd);
    assert_eq!(read(fd, bytes.as_mut_ptr() as u64, bytes.len()), Some(64));

    // Clearing O_ASYNC (FIOASYNC, as F_SETFL) stops the signals.
    let off = 0i32;
    let fioasync = [fd as u64, 0x5452, &off as *const i32 as u64, 0, 0, 0];
    assert_eq!(super::super::fs::ioctl(fioasync), 0);
    assert_eq!(fcntl(fd, F_GETFL, 0) as u64 & O_ASYNC, 0);
    std::fs::write(view.join("data/async/after"), b"").unwrap();
    std::thread::sleep(std::time::Duration::from_millis(200));
    assert_eq!(pending_bytes(fd), Some(32));
    assert!(take_process(SIGRT).is_none() && take_process(SIGIO).is_none());
    fdtab::close_owned_guest(fd, false).unwrap();
}

/// More notes than one kevent call returns, all fired before the
/// watcher thread decodes: each still queues its event and signal.
#[test]
fn o_async_decodes_a_burst_beyond_one_kevent_batch() {
    if fdtab::isolated_kernel_test(
        "sys::inotify::tests::o_async_decodes_a_burst_beyond_one_kevent_batch",
    ) {
        return;
    }
    const F_SETFL: u64 = 4;
    const O_ASYNC: u64 = 0o20000;
    const SIGRT: i32 = 36;
    const FILES: usize = 40;
    fdtab::init();
    let (_vfs, view) = crate::vfs::test_view();
    std::fs::create_dir_all(view.join("data/burst")).unwrap();
    let fcntl = |fd: i32, cmd, arg| super::super::fs::fcntl([fd as u64, cmd, arg, 0, 0, 0]);
    let fd = inotify_init1([O_NONBLOCK, 0, 0, 0, 0, 0]) as i32;
    assert!(fd >= 0);
    for i in 0..FILES {
        std::fs::write(view.join(format!("data/burst/{i}")), b"").unwrap();
        let path = CString::new(format!("/data/burst/{i}")).unwrap();
        let watch = [fd as u64, path.as_ptr() as u64, IN_MODIFY as u64, 0, 0, 0];
        assert!(inotify_add_watch(watch) > 0);
    }
    let pid = unsafe { libc::getpid() } as u64;
    assert_eq!(fcntl(fd, fown::F_SETOWN, pid), 0);
    assert_eq!(fcntl(fd, fown::F_SETSIG, SIGRT as u64), 0);
    assert_eq!(fcntl(fd, F_SETFL, O_NONBLOCK | O_ASYNC), 0);
    let Some(Kind::Inotify(ino)) = fdtab::get(fd) else {
        panic!("inotify")
    };
    // The watcher waits for the lock while every file is written.
    let held = ino.state.lock().unwrap();
    for i in 0..FILES {
        std::fs::write(view.join(format!("data/burst/{i}")), b"x").unwrap();
    }
    drop(held);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let mut signals = 0;
    while signals < FILES && std::time::Instant::now() < deadline {
        if super::super::signal::take_process(SIGRT).is_some() {
            signals += 1;
        } else {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }
    assert_eq!(signals, FILES);
    assert_eq!(ino.state.lock().unwrap().queue.len(), FILES);
    drop(ino);
    fdtab::close_owned_guest(fd, false).unwrap();
}
