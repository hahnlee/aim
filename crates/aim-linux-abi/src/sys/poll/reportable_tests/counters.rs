//! Eventfd, timerfd and sync file readiness.

use super::pidfd::ctl;
use super::*;

#[test]
fn a_sync_file_reports_only_completion_even_when_the_writer_closes() {
    let _view = crate::vfs::test_view();
    crate::sys::sync_file::init();
    let (file, writer) = aim_sync_file::pair().unwrap();
    let fd = i64::from(aim_sync_file::give_to_guest(file).unwrap());
    let dup = fs::dup([fd as u64, 0, 0, 0, 0, 0]);
    assert!(dup >= 0);
    let ep = watching(dup, ALL as u32);
    assert_eq!(polled(fd, ALL), (0, 0));
    assert_eq!(waited(ep, 0).0, 0);
    writer.signal(1);
    assert_eq!(polled(dup, ALL), (1, POLLIN));
    assert_eq!(polled(fd, ALL & !POLLIN), (0, 0));
    assert_eq!(selected(dup), (1, true, false));
    assert_eq!(waited(ep, 1000), (1, POLLIN as u64));
    {
        let pin = crate::sys::fdtab::pin_guest(dup as i32).unwrap();
        let h = libc::pollfd {
            fd: pin.descriptor().as_raw_fd(),
            events: POLLIN,
            revents: POLLIN | POLLHUP,
        };
        assert_eq!(guest_revents(dup as i32, Some(&pin), &h, ALL), POLLIN);
    }
    close(&[ep, dup, fd]);
}

/// timerfd_poll: a timerfd is never writable, and readable only once
/// it expired (LTP timerfd01, poll01).
#[test]
fn a_timerfd_is_only_readable() {
    let _view = crate::vfs::test_view();
    const MONOTONIC: u64 = 1;
    let fd = event::timerfd_create([MONOTONIC, O_NONBLOCK, 0, 0, 0, 0]);
    assert!(fd >= 0);
    let read_write = watching(fd, 0x1 | 0x4 | 0x100);
    let write_only = watching(fd, 0x4 | 0x100);
    assert_eq!(polled(fd, ALL), (0, 0));
    assert_eq!(selected(fd), (0, false, false));
    assert_eq!(waited(read_write, 0).0, 0);
    let spec = [0i64, 0, 0, 20_000_000];
    assert_eq!(
        event::timerfd_settime([fd as u64, 0, spec.as_ptr() as u64, 0, 0, 0]),
        0
    );
    assert_eq!(waited(read_write, 2_000), (1, 0x1));
    assert_eq!(polled(fd, ALL), (1, POLLIN));
    assert_eq!(polled(fd, POLLOUT | POLLWRNORM | POLLRDNORM), (0, 0));
    assert_eq!(selected(fd), (1, true, false));
    assert_eq!(waited(write_only, 50).0, 0);
    close(&[fd, read_write, write_only]);
}

/// eventfd_poll reports EPOLLIN and EPOLLOUT, never their socket's
/// EPOLLRDNORM and EPOLLWRNORM.
#[test]
fn an_eventfd_is_never_rdnorm_or_wrnorm() {
    let _view = crate::vfs::test_view();
    let counter = event::eventfd2([1, O_NONBLOCK, 0, 0, 0, 0]);
    assert!(counter >= 0);
    assert_eq!(polled(counter, ALL), (1, POLLIN | POLLOUT));
    assert_eq!(polled(counter, POLLRDNORM | POLLWRNORM), (0, 0));
    assert_eq!(selected(counter), (2, true, true));
    let ep = watching(counter, 0x1 | 0x4 | 0x40 | 0x100);
    assert_eq!(waited(ep, 0), (1, 0x1 | 0x4));
    close(&[counter, ep]);
}

/// An interest stripped of every event is still the fd's: replacing
/// the file under its number (dup3 closes it, so `eventpoll_release`
/// drops the item) lets ADD take the number again, and MOD find none.
#[test]
fn an_eventless_interest_goes_with_its_file() {
    let _view = crate::vfs::test_view();
    let fd = event::timerfd_create([1, O_NONBLOCK, 0, 0, 0, 0]);
    let other = event::eventfd2([0, O_NONBLOCK, 0, 0, 0, 0]);
    assert!(fd >= 0 && other >= 0);
    let ep = watching(fd, 0x4);
    let interest = [0x1u64, fd as u64];
    let ctl =
        |op: u64| epoll::epoll_ctl([ep as u64, op, fd as u64, interest.as_ptr() as u64, 0, 0]);
    assert_eq!(ctl(1), -(crate::errno::EEXIST as i64));
    assert_eq!(fs::dup3([other as u64, fd as u64, 0, 0, 0, 0]), fd);
    assert_eq!(ctl(3), -(crate::errno::ENOENT as i64));
    assert_eq!(ctl(1), 0);
    close(&[fd, other, ep]);
}

fn write_count(fd: i64, v: u64) -> i64 {
    event::write(fd as i32, &v as *const u64 as u64, 8).unwrap()
}

fn read_count(fd: i64) -> Result<u64, i64> {
    let mut v = 0u64;
    match event::read(fd as i32, &mut v as *mut u64 as u64, 8).unwrap() {
        8 => Ok(v),
        error => Err(error),
    }
}

/// eventfd_write: a write that would take the count past
/// ULLONG_MAX - 1 fails with EAGAIN without blocking, and eventfd_poll
/// drops POLLOUT while a write of 1 would (LTP eventfd01).
#[test]
fn an_eventfd_count_stops_at_its_maximum() {
    let _view = crate::vfs::test_view();
    let counter = event::eventfd2([5, O_NONBLOCK, 0, 0, 0, 0]);
    assert!(counter >= 0);
    let ep = watching(counter, 0x4);
    assert_eq!(write_count(counter, u64::MAX), -(EINVAL as i64));
    assert_eq!(
        write_count(counter, u64::MAX - 5),
        -(crate::errno::EAGAIN as i64)
    );
    assert_eq!(polled(counter, ALL), (1, POLLIN | POLLOUT));
    assert_eq!(write_count(counter, u64::MAX - 6), 8);
    assert_eq!(polled(counter, ALL), (1, POLLIN));
    assert_eq!(selected(counter), (1, true, false));
    assert_eq!(waited(ep, 0).0, 0);
    assert_eq!(write_count(counter, 1), -(crate::errno::EAGAIN as i64));
    assert_eq!(write_count(counter, 0), 8);
    assert_eq!(read_count(counter), Ok(u64::MAX - 1));
    assert_eq!(polled(counter, ALL), (1, POLLOUT));
    assert_eq!(waited(ep, 0), (1, 0x4));
    assert_eq!(read_count(counter), Err(-(crate::errno::EAGAIN as i64)));
    close(&[counter, ep]);
}

/// A blocking write that would overflow the count sleeps until a read
/// makes room, and is then added (LTP eventfd01's blocking case).
#[test]
fn an_overflowing_eventfd_write_waits_for_a_read() {
    let _view = crate::vfs::test_view();
    let counter = event::eventfd2([0, 0, 0, 0, 0, 0]);
    assert!(counter >= 0);
    assert_eq!(write_count(counter, 10), 8);
    let reader = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(50));
        read_count(counter)
    });
    let start = std::time::Instant::now();
    assert_eq!(write_count(counter, u64::MAX - 10), 8);
    assert!(start.elapsed() >= std::time::Duration::from_millis(40));
    assert_eq!(reader.join().unwrap(), Ok(10));
    assert_eq!(polled(counter, ALL), (1, POLLIN | POLLOUT));
    assert_eq!(read_count(counter), Ok(u64::MAX - 10));
    close(&[counter]);
}
