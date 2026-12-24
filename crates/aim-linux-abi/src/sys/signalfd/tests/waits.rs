//! Readiness and waits.

use super::*;

fn poll_events(fd: i64, events: i16) -> (i64, i16) {
    let mut entry = libc::pollfd {
        fd: fd as i32,
        events,
        revents: 0,
    };
    let mut timeout = [0i64; 2];
    let n = sys::poll::ppoll([
        &mut entry as *mut _ as u64,
        1,
        timeout.as_mut_ptr() as u64,
        0,
        0,
        0,
    ]);
    (n, entry.revents)
}

fn epoll_with(fd: i64, events: u64) -> i64 {
    let ep = sys::epoll::epoll_create1([0; 6]);
    assert!(ep >= 0);
    let interest = [events, 7];
    assert_eq!(
        sys::epoll::epoll_ctl([ep as u64, 1, fd as u64, interest.as_ptr() as u64, 0, 0]),
        0
    );
    ep
}

fn epoll_now(ep: i64) -> (i64, [u64; 2]) {
    let mut event = [0u64; 2];
    let n = sys::epoll::epoll_pwait([ep as u64, event.as_mut_ptr() as u64, 1, 0, 0, 0]);
    (n, event)
}

#[test]
fn readiness_is_pollin_only() {
    if isolated("waits::readiness_is_pollin_only") {
        return;
    }
    let _view = crate::vfs::test_view();
    context();
    let mask = 1u64 << 34;
    block(mask);
    let fd = create(mask, NONBLOCK);
    assert!(fd >= 0);
    // POLLIN, POLLPRI, POLLOUT, POLLRDNORM, POLLWRNORM.
    let all = 0x1 | 0x2 | 0x4 | 0x40 | 0x100;
    assert_eq!(poll_events(fd, all), (0, 0));
    let read_write = epoll_with(fd, 0x1 | 0x4 | 0x40);
    let write_only = epoll_with(fd, 0x4);
    assert_eq!(epoll_now(read_write).0, 0);
    queue(35, 1, false);
    assert_eq!(poll_events(fd, all), (1, 0x1));
    assert_eq!(poll_events(fd, 0x4 | 0x40), (0, 0));
    assert_eq!(epoll_now(read_write), (1, [0x1, 7]));
    assert_eq!(epoll_now(write_only).0, 0);
    // The write-only interest is registered all the same.
    let interest = [0x4u64, 8];
    assert_eq!(
        sys::epoll::epoll_ctl([
            write_only as u64,
            3,
            fd as u64,
            interest.as_ptr() as u64,
            0,
            0
        ]),
        0
    );
    // select: in the read set, never in the write set.
    let (mut read, mut write) = (1u64 << fd, 1u64 << fd);
    let mut timeout = [0i64; 2];
    assert_eq!(
        sys::poll::pselect6([
            fd as u64 + 1,
            &mut read as *mut _ as u64,
            &mut write as *mut _ as u64,
            0,
            timeout.as_mut_ptr() as u64,
            0,
        ]),
        1
    );
    assert_eq!((read, write), (1 << fd, 0));
    for fd in [fd, read_write, write_only] {
        assert_eq!(fs::close([fd as u64, 0, 0, 0, 0, 0]), 0);
    }
}

fn selected(fd: i64, ms: i64) -> i64 {
    let mut read = 1u64 << fd;
    let mut timeout = [ms / 1000, ms % 1000 * 1_000_000];
    let n = sys::poll::pselect6([
        fd as u64 + 1,
        &mut read as *mut _ as u64,
        0,
        0,
        timeout.as_mut_ptr() as u64,
        0,
    ]);
    assert_eq!(read, if n == 1 { 1 << fd } else { 0 });
    n
}

fn epoll_for(ep: i64, ms: i64) -> i64 {
    let mut event = [0u64; 2];
    let n = sys::epoll::epoll_pwait([ep as u64, event.as_mut_ptr() as u64, 1, ms as u64, 0, 0]);
    assert!(n == 0 || event == [0x1, 7], "event {event:?}");
    n
}

/// Each of poll, select and epoll, waiting `ms`.
fn waits(fd: i64, ep: i64, ms: i64) -> [i64; 3] {
    [polled(fd, ms), selected(fd, ms), epoll_for(ep, ms)]
}

pub(super) fn value(bytes: &[u8]) -> u64 {
    u64::from_le_bytes(bytes[48..56].try_into().unwrap())
}

/// signalfd_poll: a signal tgkill'ed to another thread, which blocks
/// it, is not readable here; this thread's own and the process's are.
#[test]
fn another_threads_signal_is_not_readable_here() {
    if isolated("waits::another_threads_signal_is_not_readable_here") {
        return;
    }
    let _view = crate::vfs::test_view();
    context();
    let mask = 1u64 << 34;
    block(mask);
    let fd = create(mask, NONBLOCK);
    let ep = epoll_with(fd, 0x1);
    let (queued, done) = (std::sync::mpsc::channel(), std::sync::mpsc::channel::<()>());
    let other = std::thread::spawn(move || {
        context();
        block(mask);
        queue(35, 1, true);
        queued.0.send(()).unwrap();
        done.1.recv().unwrap();
        // Still its own: no other thread took it.
        let timeout = [0i64; 2];
        assert_eq!(
            signal::rt_sigtimedwait([
                &mask as *const _ as u64,
                0,
                timeout.as_ptr() as u64,
                8,
                0,
                0
            ]),
            35
        );
    });
    queued.1.recv().unwrap();
    assert_eq!(waits(fd, ep, 0), [0; 3]);
    // A wait is not woken for it either.
    let start = std::time::Instant::now();
    assert_eq!(waits(fd, ep, 100), [0; 3]);
    assert!(start.elapsed() >= std::time::Duration::from_millis(300));
    let mut bytes = [0u8; RECORD];
    assert_eq!(receive(fd, &mut bytes), -(EAGAIN as i64));
    queue(35, 2, true);
    assert_eq!(waits(fd, ep, 0), [1; 3]);
    assert_eq!((receive(fd, &mut bytes), value(&bytes)), (128, 2));
    assert_eq!(waits(fd, ep, 0), [0; 3]);
    queue(35, 3, false);
    assert_eq!(waits(fd, ep, 0), [1; 3]);
    assert_eq!((receive(fd, &mut bytes), value(&bytes)), (128, 3));
    assert_eq!(receive(fd, &mut bytes), -(EAGAIN as i64));
    done.0.send(()).unwrap();
    other.join().unwrap();
    for fd in [fd, ep] {
        assert_eq!(fs::close([fd as u64, 0, 0, 0, 0, 0]), 0);
    }
}

/// A signal tgkill'ed to a thread waiting in poll, select or epoll
/// wakes it, though only its own queue holds it.
#[test]
fn a_directed_signal_wakes_the_waiting_thread() {
    if isolated("waits::a_directed_signal_wakes_the_waiting_thread") {
        return;
    }
    let _view = crate::vfs::test_view();
    context();
    let mask = 1u64 << 34;
    block(mask);
    let fd = create(mask, NONBLOCK);
    let ep = epoll_with(fd, 0x1);
    let tid = sys::thread::gettid() as u64;
    let mut bytes = [0u8; RECORD];
    let waits: [(fn(i64, i64) -> i64, i64); 3] = [(polled, fd), (selected, fd), (epoll_for, ep)];
    for (wait, target) in waits {
        let sender = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(100));
            directed(tid, 35, 4);
        });
        assert_eq!(wait(target, 5000), 1);
        sender.join().unwrap();
        assert_eq!((receive(fd, &mut bytes), value(&bytes)), (128, 4));
    }
    for fd in [fd, ep] {
        assert_eq!(fs::close([fd as u64, 0, 0, 0, 0, 0]), 0);
    }
}

/// `ep_eventpoll_poll` runs `signalfd_poll` in the context of the thread
/// that polls the epoll, or waits on one that watches it, at any depth.
#[test]
fn a_nested_signalfd_is_read_as_the_waiter() {
    if isolated("waits::a_nested_signalfd_is_read_as_the_waiter") {
        return;
    }
    let _view = crate::vfs::test_view();
    context();
    let mask = 1u64 << 34;
    block(mask);
    let fd = create(mask, NONBLOCK);
    let inner = epoll_with(fd, 0x1);
    let outer = epoll_with(inner, 0x1);
    let outermost = epoll_with(outer, 0x1);
    let all = |ms| {
        [
            polled(inner, ms),
            selected(inner, ms),
            epoll_for(outer, ms),
            polled(outer, ms),
            epoll_for(outermost, ms),
        ]
    };
    let (queued, done) = (std::sync::mpsc::channel(), std::sync::mpsc::channel::<()>());
    let other = std::thread::spawn(move || {
        context();
        block(mask);
        queue(35, 1, true);
        queued.0.send(()).unwrap();
        done.1.recv().unwrap();
        // It is this thread's to see.
        assert_eq!((polled(inner, 0), epoll_for(outermost, 0)), (1, 1));
        let mut bytes = [0u8; RECORD];
        assert_eq!((receive(fd, &mut bytes), value(&bytes)), (128, 1));
    });
    queued.1.recv().unwrap();
    assert_eq!(all(0), [0; 5]);
    sleeps(500, 0, || all(100).iter().sum());
    let mut bytes = [0u8; RECORD];
    queue(35, 2, true);
    assert_eq!(all(0), [1; 5]);
    // A wait for nothing the inner epoll reports sleeps on.
    assert_eq!(poll_events(inner, libc::POLLOUT), (0, 0));
    assert_eq!((receive(fd, &mut bytes), value(&bytes)), (128, 2));
    assert_eq!(all(0), [0; 5]);
    done.0.send(()).unwrap();
    other.join().unwrap();
    let tid = sys::thread::gettid() as u64;
    let waits: [(fn(i64, i64) -> i64, i64); 5] = [
        (polled, inner),
        (selected, inner),
        (epoll_for, outer),
        (polled, outer),
        (epoll_for, outermost),
    ];
    for (wait, target) in waits {
        let sender = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(100));
            directed(tid, 35, 4);
        });
        sleeps(50, 1, || wait(target, 5000));
        sender.join().unwrap();
        assert_eq!((receive(fd, &mut bytes), value(&bytes)), (128, 4));
    }
    for fd in [fd, inner, outer, outermost] {
        assert_eq!(fs::close([fd as u64, 0, 0, 0, 0, 0]), 0);
    }
}

/// An edge-triggered interest in an epoll reports a signalfd it watches
/// once for each signal sent, whichever queue holds it.
#[test]
fn epoll_edges_on_a_nested_signalfd() {
    if isolated("waits::epoll_edges_on_a_nested_signalfd") {
        return;
    }
    let _view = crate::vfs::test_view();
    context();
    let mask = 1u64 << 34;
    block(mask | 1 << 35);
    let fd = create(mask, NONBLOCK);
    let inner = epoll_with(fd, 0x1);
    let edge = epoll_with(inner, 0x1 | 1 << 31);
    let mut bytes = [0u8; RECORD];
    for thread in [true, false] {
        queue(35, 1, thread);
        assert_eq!((epoll_for(edge, 0), epoll_for(edge, 0)), (1, 0));
        sleeps(100, 0, || epoll_for(edge, 100));
        queue(36, 1, false);
        assert_eq!((epoll_for(edge, 0), epoll_for(edge, 0)), (1, 0));
        assert_eq!((receive(fd, &mut bytes), value(&bytes)), (128, 1));
    }
    // Blocked, where the token and the inner epoll both wake the wait.
    let sender = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(100));
        queue(35, 2, false);
    });
    assert_eq!(epoll_for(edge, 5000), 1);
    sender.join().unwrap();
    sleeps(100, 0, || epoll_for(edge, 100));
    // An inner edge its own wait took is not readable to a poll.
    let taken = epoll_with(fd, 0x1 | 1 << 31);
    assert_eq!((polled(taken, 0), epoll_for(taken, 0)), (1, 1));
    sleeps(100, 0, || polled(taken, 100));
    for fd in [fd, inner, edge, taken] {
        assert_eq!(fs::close([fd as u64, 0, 0, 0, 0, 0]), 0);
    }
}

/// Edge-triggered and one-shot epoll on this thread's own signal: it
/// is reported again only after a newer wakeup (`ep_poll_callback`),
/// or once.
#[test]
fn epoll_edges_on_the_waiters_own_signal() {
    if isolated("waits::epoll_edges_on_the_waiters_own_signal") {
        return;
    }
    let _view = crate::vfs::test_view();
    context();
    let mask = 1u64 << 34;
    block(mask | 1 << 35);
    let fd = create(mask, NONBLOCK);
    let edge = epoll_with(fd, 0x1 | 1 << 31);
    let once = epoll_with(fd, 0x1 | 1 << 30);
    queue(35, 1, true);
    assert_eq!((epoll_for(edge, 0), epoll_for(edge, 0)), (1, 0));
    let start = std::time::Instant::now();
    assert_eq!(epoll_for(edge, 100), 0);
    assert!(start.elapsed() >= std::time::Duration::from_millis(100));
    // Any signal sent to the process wakes it, outside the mask too.
    queue(36, 1, false);
    assert_eq!((epoll_for(edge, 0), epoll_for(edge, 0)), (1, 0));
    assert_eq!((epoll_for(once, 0), epoll_for(once, 0)), (1, 0));
    let interest = [0x1u64 | 1 << 30, 7];
    assert_eq!(
        sys::epoll::epoll_ctl([once as u64, 3, fd as u64, interest.as_ptr() as u64, 0, 0]),
        0
    );
    assert_eq!(epoll_for(once, 0), 1);
    for fd in [fd, edge, once] {
        assert_eq!(fs::close([fd as u64, 0, 0, 0, 0, 0]), 0);
    }
}

/// The calling thread's CPU time, which a busy wait would spend.
fn cpu() -> std::time::Duration {
    let mut t = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: a timespec we own.
    assert_eq!(
        unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut t) },
        0
    );
    std::time::Duration::new(t.tv_sec as u64, t.tv_nsec as u32)
}

/// `f` returns `n` after sleeping at least `ms` without spinning.
fn sleeps(ms: u64, n: i64, f: impl FnOnce() -> i64) {
    let (start, spent) = (std::time::Instant::now(), cpu());
    assert_eq!(f(), n);
    assert!(start.elapsed() >= std::time::Duration::from_millis(ms));
    assert!(cpu() - spent < std::time::Duration::from_millis(ms / 20));
}

/// signalfd_poll reports POLLIN alone: a poll or select for anything
/// else sleeps through a signal readable for the thread.
#[test]
fn a_wait_without_pollin_sleeps_on_a_readable_signalfd() {
    if isolated("waits::a_wait_without_pollin_sleeps_on_a_readable_signalfd") {
        return;
    }
    let _view = crate::vfs::test_view();
    context();
    let mask = 1u64 << 34;
    block(mask);
    let fd = create(mask, NONBLOCK);
    queue(35, 1, true);
    let mut entry = libc::pollfd {
        fd: fd as i32,
        events: libc::POLLOUT,
        revents: 0,
    };
    // ppoll and pselect6 write the time left back into their timespec.
    let mut timeout = [0i64, 300_000_000];
    sleeps(300, 0, || {
        sys::poll::ppoll([
            &mut entry as *mut _ as u64,
            1,
            timeout.as_mut_ptr() as u64,
            0,
            0,
            0,
        ])
    });
    let (mut write, mut timeout) = (1u64 << fd, [0i64, 300_000_000]);
    sleeps(300, 0, || {
        sys::poll::pselect6([
            fd as u64 + 1,
            0,
            &mut write as *mut _ as u64,
            0,
            timeout.as_mut_ptr() as u64,
            0,
        ])
    });
    let mut bytes = [0u8; RECORD];
    assert_eq!((receive(fd, &mut bytes), value(&bytes)), (128, 1));
    assert_eq!(fs::close([fd as u64, 0, 0, 0, 0, 0]), 0);
}

/// A read dequeues without waking the waiters (`signalfd_dequeue`), so
/// an edge-triggered epoll does not report what is left again.
#[test]
fn a_read_does_not_requeue_an_edge() {
    if isolated("waits::a_read_does_not_requeue_an_edge") {
        return;
    }
    let _view = crate::vfs::test_view();
    context();
    let mask = 1u64 << 34 | 1 << 35;
    block(mask);
    let fd = create(mask, NONBLOCK);
    let edge = epoll_with(fd, 0x1 | 1 << 31);
    queue(35, 1, true);
    queue(36, 2, false);
    assert_eq!(epoll_for(edge, 0), 1);
    let mut bytes = [0u8; RECORD];
    assert_eq!((receive(fd, &mut bytes), value(&bytes)), (128, 1));
    assert_eq!(epoll_for(edge, 0), 0);
    queue(35, 3, true);
    assert_eq!(epoll_for(edge, 0), 1);
    for fd in [fd, edge] {
        assert_eq!(fs::close([fd as u64, 0, 0, 0, 0, 0]), 0);
    }
}

/// A signalfd another thread removes from the interest list during a
/// wait no longer wakes it.
#[test]
fn a_removed_interest_does_not_wake_the_waiter() {
    if isolated("waits::a_removed_interest_does_not_wake_the_waiter") {
        return;
    }
    let _view = crate::vfs::test_view();
    context();
    let mask = 1u64 << 34;
    block(mask);
    let fd = create(mask, NONBLOCK);
    let ep = epoll_with(fd, 0x1);
    let tid = sys::thread::gettid() as u64;
    let remover = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(50));
        let none = [0u64; 2];
        assert_eq!(
            sys::epoll::epoll_ctl([ep as u64, 2, fd as u64, none.as_ptr() as u64, 0, 0]),
            0
        );
        directed(tid, 35, 1);
    });
    sleeps(300, 0, || epoll_for(ep, 300));
    remover.join().unwrap();
    let mut bytes = [0u8; RECORD];
    assert_eq!((receive(fd, &mut bytes), value(&bytes)), (128, 1));
    for fd in [fd, ep] {
        assert_eq!(fs::close([fd as u64, 0, 0, 0, 0, 0]), 0);
    }
}

#[test]
fn poll_reads_a_mask_another_process_changed() {
    if isolated("waits::poll_reads_a_mask_another_process_changed") {
        return;
    }
    let _view = crate::vfs::test_view();
    context();
    let (mask, other) = (1u64 << 34, 1u64 << 35);
    block(mask | other);
    let fd = create(mask, NONBLOCK);
    let ep = epoll_with(fd, 0x1);
    queue(36, 1, false);
    assert_eq!(polled(fd, 0), 0);
    // Another process holding the file writes the mask, with no signal
    // here to refresh the token.
    let description = description_of(fd);
    description.shared.word().store(other, SeqCst);
    assert_eq!(polled(fd, 0), 1);
    assert_eq!(epoll_now(ep), (1, [0x1, 7]));
    description.shared.word().store(mask, SeqCst);
    assert_eq!(epoll_now(ep).0, 0);
    assert_eq!(polled(fd, 0), 0);
    // A one-shot interest whose only readiness was stale stays armed,
    // as `ep_item_poll` found nothing to report.
    let once = epoll_with(fd, 0x1 | 1 << 30);
    description.shared.word().store(other, SeqCst);
    assert_eq!(polled(fd, 0), 1);
    description.shared.word().store(mask, SeqCst);
    assert_eq!(epoll_now(once).0, 0);
    queue(35, 1, false);
    assert_eq!(epoll_now(once), (1, [0x1, 7]));
    assert_eq!(epoll_now(once).0, 0);
    for fd in [fd, ep, once] {
        assert_eq!(fs::close([fd as u64, 0, 0, 0, 0, 0]), 0);
    }
}

#[test]
fn a_blocked_read_follows_a_mask_another_process_changed() {
    if isolated("waits::a_blocked_read_follows_a_mask_another_process_changed") {
        return;
    }
    let _view = crate::vfs::test_view();
    context();
    let (mask, other) = (1u64 << 34, 1u64 << 35);
    block(mask | other);
    let fd = create(mask, 0);
    // Another process holding the file moves the mask, which does not
    // wake this one's reader; the next signal sent here does, outside
    // the mask the reader started with (`signalfd_notify`).
    let description = description_of(fd);
    let sender = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(100));
        description.shared.word().store(other, SeqCst);
        queue(36, 2, false);
    });
    let mut bytes = [0u8; RECORD];
    assert_eq!(receive(fd, &mut bytes), RECORD as i64);
    sender.join().unwrap();
    assert_eq!(u32::from_le_bytes(bytes[..4].try_into().unwrap()), 36);
    assert_eq!(fs::close([fd as u64, 0, 0, 0, 0, 0]), 0);
}

#[test]
fn a_fault_after_a_record_returns_the_records_before_it() {
    if isolated("waits::a_fault_after_a_record_returns_the_records_before_it") {
        return;
    }
    let _view = crate::vfs::test_view();
    context();
    let mask = 1u64 << 34;
    block(mask);
    let fd = create(mask, NONBLOCK);
    let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as usize;
    // SAFETY: a private anonymous mapping of our own.
    let p = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            2 * page,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANON,
            -1,
            0,
        )
    };
    assert_ne!(p, libc::MAP_FAILED);
    // SAFETY: our second page.
    assert_eq!(
        unsafe { libc::mprotect(p.byte_add(page), page, libc::PROT_NONE) },
        0
    );
    for value in 1..=3 {
        queue(35, value, false);
    }
    // The copy itself faults, as when another thread unmaps the buffer
    // during a read: the syscall layer has checked the range before.
    let description = description_of(fd);
    let read = |at: usize, len: usize| {
        let vector = libc::iovec {
            iov_base: at as *mut _,
            iov_len: len,
        };
        read(fd as i32, &description, &[vector])
    };
    let first = p as usize + page - RECORD;
    assert_eq!(read(first, 2 * RECORD), RECORD as i64);
    // SAFETY: the record copied into our first page.
    assert_eq!(unsafe { ((first + 48) as *const u64).read_unaligned() }, 1);
    // The signal whose record faulted is consumed, as on Linux; with
    // no record copied the read fails.
    assert_eq!(
        read(p as usize + page, RECORD),
        -(crate::errno::EFAULT as i64)
    );
    let mut bytes = [0u8; RECORD];
    assert_eq!(receive(fd, &mut bytes), -(crate::errno::EAGAIN as i64));
    // SAFETY: our mapping.
    assert_eq!(unsafe { libc::munmap(p, 2 * page) }, 0);
    assert_eq!(fs::close([fd as u64, 0, 0, 0, 0, 0]), 0);
}

extern "C" fn exit_with_a_pending_signal(_: *mut libc::c_void) -> *mut libc::c_void {
    context();
    block(1 << 34);
    queue(35, 1, true);
    sys::thread::exit([0; 6])
}

#[test]
fn an_exiting_thread_takes_its_pending_signals() {
    if isolated("waits::an_exiting_thread_takes_its_pending_signals") {
        return;
    }
    let _view = crate::vfs::test_view();
    context();
    let mask = 1u64 << 34;
    block(mask);
    let fd = create(mask, NONBLOCK);
    // SAFETY: a joinable thread we join.
    unsafe {
        let mut thread: libc::pthread_t = std::mem::zeroed();
        assert_eq!(
            libc::pthread_create(
                &mut thread,
                std::ptr::null(),
                exit_with_a_pending_signal,
                std::ptr::null_mut()
            ),
            0
        );
        assert_eq!(libc::pthread_join(thread, std::ptr::null_mut()), 0);
    }
    // The token is gone from the socket itself, which a wait already
    // blocked on it watches, not only from what a new poll reads.
    let mut host = libc::pollfd {
        fd: fd as i32,
        events: libc::POLLIN,
        revents: 0,
    };
    assert_eq!(unsafe { libc::poll(&mut host, 1, 0) }, 0);
    assert_eq!(polled(fd, 0), 0);
    let mut bytes = [0u8; RECORD];
    assert_eq!(receive(fd, &mut bytes), -(crate::errno::EAGAIN as i64));
    assert_eq!(fs::close([fd as u64, 0, 0, 0, 0, 0]), 0);
}
