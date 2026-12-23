use super::*;

fn set(fd: i64, flags: u64, value_ns: u64) -> i64 {
    let spec = [
        0i64,
        0,
        (value_ns / 1_000_000_000) as i64,
        (value_ns % 1_000_000_000) as i64,
    ];
    timerfd_settime([fd as u64, flags, spec.as_ptr() as u64, 0, 0, 0])
}

fn read_once(fd: i64) -> i64 {
    let mut n = 0u64;
    super::read(fd as i32, &mut n as *mut u64 as u64, 8).unwrap()
}

#[test]
fn relay_write_cancels_realtime_timer() {
    if fdtab::isolated_kernel_test(
        "sys::event::clock_set_tests::relay_write_cancels_realtime_timer",
    ) {
        return;
    }
    let _view = crate::vfs::test_view();
    let path = std::env::temp_dir().join(format!("aim-clock-test-{}", std::process::id()));
    let file = std::fs::File::create_new(&path).unwrap();
    follow_clock(&path).unwrap();
    std::fs::remove_file(&path).unwrap();
    *WATCHING.lock().unwrap() = true;
    let timer = timerfd_create([0, O_NONBLOCK | O_CLOEXEC, 0, 0, 0, 0]);
    assert!(timer >= 0);
    assert_eq!(
        set(
            timer,
            TFD_TIMER_ABSTIME | TFD_TIMER_CANCEL_ON_SET,
            Base::Realtime.now() + 3_600_000_000_000
        ),
        0
    );
    assert_eq!(read_once(timer), -(EAGAIN as i64));
    use std::os::unix::fs::FileExt;
    file.write_all_at(&[1; 4], 0).unwrap();
    let mut poll = libc::pollfd {
        fd: timer as i32,
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: the guest timer is an open pollable socket.
    assert_eq!(unsafe { libc::poll(&mut poll, 1, 2000) }, 1);
    assert_eq!(read_once(timer), -(ECANCELED as i64));
    assert_eq!(read_once(timer), -(EAGAIN as i64));
}

/// `timerfd_clock_was_set`: only an absolute CLOCK_REALTIME timer set
/// with TFD_TIMER_CANCEL_ON_SET is cancelled, its next read fails with
/// ECANCELED once, and a later settime clears it.
#[test]
fn a_wall_clock_step_cancels_the_timers_that_might_cancel() {
    let _view = crate::vfs::test_view();
    const REALTIME: u64 = 0;
    let hour = 3_600_000_000_000;
    let later = Base::Realtime.now() + hour;
    let cancelling = timerfd_create([REALTIME, O_NONBLOCK | O_CLOEXEC, 0, 0, 0, 0]);
    let absolute = timerfd_create([REALTIME, O_NONBLOCK | O_CLOEXEC, 0, 0, 0, 0]);
    let relative = timerfd_create([REALTIME, O_NONBLOCK | O_CLOEXEC, 0, 0, 0, 0]);
    assert_eq!(
        set(
            cancelling,
            TFD_TIMER_ABSTIME | TFD_TIMER_CANCEL_ON_SET,
            later
        ),
        0
    );
    assert_eq!(set(absolute, TFD_TIMER_ABSTIME, later), 0);
    assert_eq!(set(relative, TFD_TIMER_CANCEL_ON_SET, hour), 0);
    clock_was_set();
    assert_eq!(read_once(cancelling), -(ECANCELED as i64));
    assert_eq!(read_once(cancelling), -(EAGAIN as i64));
    assert_eq!(read_once(absolute), -(EAGAIN as i64));
    assert_eq!(read_once(relative), -(EAGAIN as i64));
    clock_was_set();
    assert_eq!(
        set(
            cancelling,
            TFD_TIMER_ABSTIME | TFD_TIMER_CANCEL_ON_SET,
            later
        ),
        0
    );
    assert_eq!(read_once(cancelling), -(EAGAIN as i64));
    for fd in [cancelling, absolute, relative] {
        assert_eq!(super::super::fs::close([fd as u64, 0, 0, 0, 0, 0]), 0);
    }
}

/// A timer keeps its expiry on its own clock: an absolute one on the
/// clock it was created on, a relative REALTIME one on MONOTONIC
/// (`__hrtimer_init`).
#[test]
fn a_timer_expires_on_its_own_clock() {
    let _view = crate::vfs::test_view();
    const REALTIME: u64 = 0;
    const BOOTTIME: u64 = 7;
    let hour = 3_600_000_000_000;
    let boottime = timerfd_create([BOOTTIME, O_NONBLOCK | O_CLOEXEC, 0, 0, 0, 0]);
    let realtime = timerfd_create([REALTIME, O_NONBLOCK | O_CLOEXEC, 0, 0, 0, 0]);
    let clock = |fd: i64| timer(fd as i32).unwrap().state.lock().unwrap().clock;
    let at = Base::Boottime.now() + hour;
    assert_eq!(set(boottime, TFD_TIMER_ABSTIME, at), 0);
    assert_eq!(clock(boottime), Base::Boottime);
    assert_eq!(
        timer(boottime as i32).unwrap().state.lock().unwrap().next,
        at
    );
    assert_eq!(set(realtime, 0, hour), 0);
    assert_eq!(clock(realtime), Base::Monotonic);
    assert_eq!(
        set(realtime, TFD_TIMER_ABSTIME, Base::Realtime.now() + hour),
        0
    );
    assert_eq!(clock(realtime), Base::Realtime);
    for fd in [boottime, realtime] {
        assert_eq!(super::super::fs::close([fd as u64, 0, 0, 0, 0, 0]), 0);
    }
}

/// An absolute BOOTTIME timer fires at its time on the boot clock,
/// through the timer kqueue.
#[test]
fn an_absolute_boottime_timer_fires() {
    let _view = crate::vfs::test_view();
    const BOOTTIME: u64 = 7;
    let fd = timerfd_create([BOOTTIME, O_NONBLOCK | O_CLOEXEC, 0, 0, 0, 0]);
    let at = Base::Boottime.now() + 20_000_000;
    assert_eq!(set(fd, TFD_TIMER_ABSTIME, at), 0);
    let mut pfd = libc::pollfd {
        fd: fd as i32,
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: one pollfd on the stack.
    assert_eq!(unsafe { libc::poll(&mut pfd, 1, 2_000) }, 1);
    assert!(Base::Boottime.now() >= at);
    assert_eq!(read_once(fd), 8);
    assert_eq!(super::super::fs::close([fd as u64, 0, 0, 0, 0, 0]), 0);
}
