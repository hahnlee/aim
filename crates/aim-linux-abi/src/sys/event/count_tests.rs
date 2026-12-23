use super::*;

#[test]
fn notification_uses_an_anonymous_pipe() {
    let _view = crate::vfs::test_view();
    let fd = eventfd2([0; 6]);
    assert!(fd >= 0);
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    assert_eq!(unsafe { libc::fstat(fd as i32, &mut st) }, 0);
    assert_eq!(st.st_mode & libc::S_IFMT, libc::S_IFIFO);
    assert_eq!(super::super::fs::close([fd as u64, 0, 0, 0, 0, 0]), 0);
}

fn write_count(fd: i64, v: u64) -> i64 {
    super::write(fd as i32, &v as *const u64 as u64, 8).unwrap()
}

fn read_count(fd: i64) -> i64 {
    let mut v = 0u64;
    match super::read(fd as i32, &mut v as *mut u64 as u64, 8).unwrap() {
        8 => v as i64,
        error => error,
    }
}

/// Whether the guest end is writable now, as poll, select and epoll
/// see it.
fn writable(fd: i64) -> bool {
    let mut entry = libc::pollfd {
        fd: match super::fdtab::get(fd as i32) {
            Some(super::Kind::Event(e)) => e.writer(),
            _ => unreachable!(),
        },
        events: libc::POLLOUT,
        revents: 0,
    };
    // SAFETY: one pollfd on the stack.
    unsafe { libc::poll(&mut entry, 1, 0) == 1 }
}

/// Whether a write on `fd` has started waiting for reads.
fn watched(fd: i64) -> bool {
    match fdtab::get(fd as i32) {
        Some(Kind::Event(e)) => e.waiting(),
        _ => false,
    }
}

/// Blocks until a write on `fd` waits for reads.
fn until_watched(fd: i64) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    while !watched(fd) {
        assert!(std::time::Instant::now() < deadline);
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
}

/// A write waiting for room for a value that overflows leaves the fd
/// writable while a write of 1 would not block: `eventfd_poll` reports
/// EPOLLOUT from the count alone. A read then lets the write in.
#[test]
fn a_waiting_overflowing_write_leaves_the_count_writable() {
    let _view = crate::vfs::test_view();
    let counter = eventfd2([10, 0, 0, 0, 0, 0]);
    assert!(counter >= 0);
    let writer = std::thread::spawn(move || write_count(counter, u64::MAX - 10));
    until_watched(counter);
    std::thread::sleep(std::time::Duration::from_millis(20));
    assert!(!writer.is_finished());
    assert!(writable(counter));
    let ep = super::super::epoll::epoll_create1([O_CLOEXEC, 0, 0, 0, 0, 0]);
    assert!(ep >= 0);
    let event = [libc::POLLOUT as u64, 7];
    assert_eq!(
        super::super::epoll::epoll_ctl([
            ep as u64,
            1,
            counter as u64,
            event.as_ptr() as u64,
            0,
            0
        ]),
        0
    );
    let mut output = [0u64; 2];
    assert_eq!(
        super::super::epoll::epoll_pwait([ep as u64, output.as_mut_ptr() as u64, 1, 0, 0, 0]),
        1
    );
    assert_eq!(output[0] as u32, libc::POLLOUT as u32);
    assert_eq!(read_count(counter), 10);
    assert_eq!(writer.join().unwrap(), 8);
    assert!(writable(counter));
    assert_eq!(read_count(counter), (u64::MAX - 10) as i64);
    assert_eq!(super::super::fs::close([ep as u64, 0, 0, 0, 0, 0]), 0);
    assert_eq!(super::super::fs::close([counter as u64, 0, 0, 0, 0, 0]), 0);
}

/// The lowest free host fd, which the guest's next open takes.
fn lowest_free() -> i32 {
    // SAFETY: duplicating stdin to the lowest free slot, then closing it.
    unsafe {
        let fd = libc::fcntl(0, libc::F_DUPFD, 0);
        assert!(fd >= 0);
        libc::close(fd);
        fd
    }
}

/// A waiting write keeps its own descriptors out of the guest's way:
/// the guest's next open still takes the lowest free number.
#[test]
fn a_waiting_write_takes_no_guest_fd() {
    // Other tests open and close fds concurrently.
    if fdtab::isolated_kernel_test("sys::event::count_tests::a_waiting_write_takes_no_guest_fd")
    {
        return;
    }
    let _view = crate::vfs::test_view();
    let counter = eventfd2([10, 0, 0, 0, 0, 0]);
    assert!(counter >= 0);
    let free = lowest_free();
    let writer = std::thread::spawn(move || write_count(counter, u64::MAX - 10));
    until_watched(counter);
    std::thread::sleep(std::time::Duration::from_millis(20));
    assert!(!writer.is_finished());
    assert_eq!(lowest_free(), free);
    assert_eq!(read_count(counter), 10);
    assert_eq!(writer.join().unwrap(), 8);
    assert_eq!(lowest_free(), free);
    assert_eq!(super::super::fs::close([counter as u64, 0, 0, 0, 0, 0]), 0);
}

extern "C" fn interrupt(_: i32) {}

/// A blocked overflowing write that a signal interrupts fails with
/// EINTR and leaves the count, and the fd writable, as they were.
#[test]
fn an_interrupted_overflowing_write_leaves_the_count_writable() {
    // A signal handler is installed for the process.
    if fdtab::isolated_kernel_test(
        "sys::event::count_tests::an_interrupted_overflowing_write_leaves_the_count_writable",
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
    let counter = eventfd2([10, 0, 0, 0, 0, 0]);
    assert!(counter >= 0);
    let (tx, rx) = std::sync::mpsc::channel();
    let writer = std::thread::spawn(move || {
        // SAFETY: this thread's own handle.
        tx.send(unsafe { libc::pthread_self() } as usize).unwrap();
        write_count(counter, u64::MAX - 10)
    });
    let thread = rx.recv().unwrap();
    until_watched(counter);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    // Until it lands in the wait rather than just before it.
    while !writer.is_finished() {
        assert!(std::time::Instant::now() < deadline);
        // SAFETY: signalling the writer thread, which is still joinable.
        assert_eq!(
            unsafe { libc::pthread_kill(thread as libc::pthread_t, libc::SIGUSR2) },
            0
        );
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    assert_eq!(writer.join().unwrap(), -(errno::EINTR as i64));
    assert!(writable(counter));
    assert_eq!(read_count(counter), 10);
    assert_eq!(super::super::fs::close([counter as u64, 0, 0, 0, 0, 0]), 0);
}

#[test]
fn observe_publishes_existing_count_once() {
    let _view = crate::vfs::test_view();
    let fd = eventfd2([0, O_NONBLOCK, 0, 0, 0, 0]);
    assert!(fd >= 0);
    let Some(Kind::Event(e)) = fdtab::get(fd as i32) else {
        panic!()
    };
    assert_eq!(write_count(fd, 9), 8);
    let mut probe = libc::pollfd {
        fd: fd as i32,
        events: libc::POLLIN,
        revents: 0,
    };
    assert_eq!(unsafe { libc::poll(&mut probe, 1, 0) }, 0);
    e.observe(fd as i32);
    assert_eq!(unsafe { libc::poll(&mut probe, 1, 0) }, 1);
    assert_eq!(read_count(fd), 9);
    assert_eq!(unsafe { libc::poll(&mut probe, 1, 0) }, 0);
    assert_eq!(super::super::fs::close([fd as u64, 0, 0, 0, 0, 0]), 0);
}

#[test]
fn concurrent_mappings_share_one_counter() {
    if fdtab::isolated_kernel_test(
        "sys::event::count_tests::concurrent_mappings_share_one_counter",
    ) {
        return;
    }
    let _view = crate::vfs::test_view();
    let fd = eventfd2([0, O_NONBLOCK, 0, 0, 0, 0]);
    assert!(fd >= 0);
    let Some(Kind::Event(e)) = fdtab::get(fd as i32) else {
        panic!("eventfd")
    };
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    assert_eq!(unsafe { libc::fstat(e.shared, &mut st) }, 0);
    assert_eq!(st.st_mode & libc::S_IFMT, 0);
    let dup = |fd| {
        let n = unsafe { libc::dup(fd) };
        assert!(n >= 0);
        fdtab::hide(n)
    };
    let other =
        EventFd::map(dup(e.peer.load(Ordering::Relaxed)), false, dup(e.shared)).unwrap();
    let writer = std::thread::spawn(move || {
        let one = 1u64;
        for _ in 0..1000 {
            assert_eq!(other.write(fd as i32, &one as *const _ as u64, 8), 8);
        }
    });
    for _ in 0..1000 {
        assert_eq!(write_count(fd, 1), 8);
    }
    writer.join().unwrap();
    assert_eq!(read_count(fd), 2000);
    assert_eq!(read_count(fd), -(EAGAIN as i64));
    assert_eq!(super::super::fs::close([fd as u64, 0, 0, 0, 0, 0]), 0);
}
