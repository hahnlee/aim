//! Pidfd readiness.

use super::*;

/// pidfd_poll: an exited process's pidfd is readable, and also hung up
/// once the process is reaped (LTP pidfd_open03).
#[test]
fn a_reaped_process_pidfd_hangs_up() {
    if crate::sys::fdtab::isolated_kernel_test(
        "sys::poll::reportable_tests::pidfd::a_reaped_process_pidfd_hangs_up",
    ) {
        return;
    }
    let _view = crate::vfs::test_view();
    let child = std::process::Command::new("/usr/bin/true").spawn().unwrap();
    let pid = child.id() as i32;
    let pidfd = wait::open_pidfd(pid, false);
    assert!(pidfd >= 0, "{pidfd}");
    let ep = watching(pidfd, 0x1);
    let mut entry = libc::pollfd {
        fd: pidfd as i32,
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: one pollfd on the stack.
    assert_eq!(unsafe { libc::poll(&mut entry, 1, 5_000) }, 1);
    assert_eq!(polled(pidfd, POLLIN | POLLRDNORM), (1, POLLIN | POLLRDNORM));
    assert_eq!(waited(ep, 0), (1, 0x1));
    // SAFETY: reaping the child spawned above.
    assert_eq!(unsafe { libc::waitpid(pid, std::ptr::null_mut(), 0) }, pid);
    assert_eq!(polled(pidfd, POLLIN), (1, POLLIN | POLLHUP));
    assert_eq!(waited(ep, 0), (1, 0x1 | 0x10));
    assert_eq!(selected(pidfd), (1, true, false));
    close(&[pidfd, ep]);
}

/// ppoll on one fd for `events`, waiting up to `ms`: (count, revents).
pub(super) fn polled_for(fd: i64, events: i16, ms: i64) -> (i64, i16) {
    let mut entry = libc::pollfd {
        fd: fd as i32,
        events,
        revents: 0,
    };
    let mut timeout = [ms / 1000, ms % 1000 * 1_000_000];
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

/// pidfd_poll reports EPOLLHUP once the process is reaped, which
/// ep_item_poll and poll report whatever was asked: an interest in no
/// events sleeps while the process runs and while it is a zombie, and
/// wakes for the reap; an edge-triggered one gets an edge at the exit
/// and another at the reap.
#[test]
fn an_eventless_pidfd_interest_wakes_for_the_reap() {
    if crate::sys::fdtab::isolated_kernel_test(
        "sys::poll::reportable_tests::pidfd::an_eventless_pidfd_interest_wakes_for_the_reap",
    ) {
        return;
    }
    let _view = crate::vfs::test_view();
    let mut child = std::process::Command::new("/bin/sleep")
        .arg("60")
        .spawn()
        .unwrap();
    let pid = child.id() as i32;
    let pidfd = wait::open_pidfd(pid, false);
    assert!(pidfd >= 0, "{pidfd}");
    let level = watching(pidfd, 0);
    let edge = watching(pidfd, 0x1 | 1 << 31);
    let once = watching(pidfd, 1 << 30);
    let asleep = || {
        let cpu = thread_cpu();
        assert_eq!(polled_for(pidfd, 0, 50), (0, 0));
        assert_eq!(waited(level, 50).0, 0);
        assert!(thread_cpu() - cpu < 25_000_000);
    };
    asleep();
    assert_eq!(waited(edge, 0).0, 0);
    child.kill().unwrap();
    let mut entry = libc::pollfd {
        fd: pidfd as i32,
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: one pollfd on the stack.
    assert_eq!(unsafe { libc::poll(&mut entry, 1, 5_000) }, 1);
    asleep();
    assert_eq!(waited(edge, 0), (1, 0x1));
    assert_eq!(waited(edge, 0).0, 0);
    let sleepers = [
        std::thread::spawn(move || waited(level, 5_000)),
        std::thread::spawn(move || {
            let (n, revents) = polled_for(pidfd, 0, 5_000);
            (n, revents as u64)
        }),
    ];
    std::thread::sleep(std::time::Duration::from_millis(50));
    // SAFETY: reaping the child spawned above.
    assert_eq!(unsafe { libc::waitpid(pid, std::ptr::null_mut(), 0) }, pid);
    for (sleeper, hangup) in sleepers.into_iter().zip([0x10, POLLHUP as u64]) {
        assert_eq!(sleeper.join().unwrap(), (1, hangup));
    }
    assert_eq!(polled(pidfd, 0), (1, POLLHUP));
    assert_eq!(waited(level, 0), (1, 0x10));
    assert_eq!(waited(edge, 0), (1, 0x1 | 0x10));
    assert_eq!(waited(edge, 0).0, 0);
    assert_eq!(waited(once, 0), (1, 0x10));
    assert_eq!(waited(once, 0).0, 0);
    // Closing the pidfd ends the interest, reap included.
    close(&[pidfd]);
    let cpu = thread_cpu();
    assert_eq!(waited(level, 50).0, 0);
    assert!(thread_cpu() - cpu < 25_000_000);
    close(&[level, edge, once]);
}

/// A pidfd opened on a zombie (to which Darwin attaches no process
/// filter) still wakes for the reap when this process reaps it.
#[test]
fn a_zombie_pidfd_wakes_for_its_reap_here() {
    if crate::sys::fdtab::isolated_kernel_test(
        "sys::poll::reportable_tests::pidfd::a_zombie_pidfd_wakes_for_its_reap_here",
    ) {
        return;
    }
    let _view = crate::vfs::test_view();
    let child = std::process::Command::new("/usr/bin/true").spawn().unwrap();
    let pid = child.id() as i32;
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    // SAFETY: waiting for the zombie without reaping it.
    assert_eq!(
        unsafe {
            libc::waitid(
                libc::P_PID,
                pid as u32,
                &mut info,
                libc::WEXITED | libc::WNOWAIT,
            )
        },
        0
    );
    let pidfd = wait::open_pidfd(pid, false);
    assert!(pidfd >= 0, "{pidfd}");
    let level = watching(pidfd, 0);
    assert_eq!(polled(pidfd, 0), (0, 0));
    assert_eq!(waited(level, 0).0, 0);
    assert_eq!(wait::wait4([pid as u64, 0, 0, 0, 0, 0]), pid as i64);
    assert_eq!(polled(pidfd, 0), (1, POLLHUP));
    assert_eq!(waited(level, 0), (1, 0x10));
    close(&[pidfd, level]);
}

/// epoll_ctl `op` of `fd` in `ep` for `events`.
pub(super) fn ctl(ep: i64, op: u64, fd: i64, events: u32) -> i64 {
    let interest = [events as u64, fd as u64];
    epoll::epoll_ctl([ep as u64, op, fd as u64, interest.as_ptr() as u64, 0, 0])
}

/// A pidfd held by a process other than the parent wakes for the reap
/// the parent does (NOTE_REAP); EPOLLONESHOT is re-armed by
/// EPOLL_CTL_MOD and EPOLL_CTL_DEL drops the reap knote; closing the
/// pidfd closes its reap watch.
#[test]
fn a_pidfd_wakes_for_another_parents_reap() {
    if crate::sys::fdtab::isolated_kernel_test(
        "sys::poll::reportable_tests::pidfd::a_pidfd_wakes_for_another_parents_reap",
    ) {
        return;
    }
    use std::io::BufRead;
    let _view = crate::vfs::test_view();
    // The shell is the parent: it reaps the sleep when it ends.
    let mut shell = std::process::Command::new("/bin/sh")
        .args(["-c", "sleep 0.3 & echo $!; wait"])
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut line = String::new();
    std::io::BufReader::new(shell.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    let pid: i32 = line.trim().parse().unwrap();
    let pidfd = wait::open_pidfd(pid, false);
    assert!(pidfd >= 0, "{pidfd}");
    let level = watching(pidfd, 0);
    let once = watching(pidfd, 1 << 30);
    let removed = watching(pidfd, 0);
    assert_eq!(ctl(removed, 2, pidfd, 0), 0);
    assert_eq!(polled_for(pidfd, 0, 0), (0, 0));
    assert_eq!(waited(level, 5_000), (1, 0x10));
    assert_eq!(polled(pidfd, 0), (1, POLLHUP));
    assert_eq!(waited(once, 0), (1, 0x10));
    assert_eq!(waited(once, 0).0, 0);
    assert_eq!(ctl(once, 3, pidfd, 1 << 30), 0);
    assert_eq!(waited(once, 0), (1, 0x10));
    assert_eq!(waited(once, 0).0, 0);
    let cpu = thread_cpu();
    assert_eq!(waited(removed, 50).0, 0);
    assert!(thread_cpu() - cpu < 25_000_000);
    let watch = wait::reap_watch(pidfd as i32).unwrap().1;
    close(&[pidfd]);
    // SAFETY: probing a descriptor number.
    assert!(unsafe { libc::fcntl(watch, libc::F_GETFD) } < 0);
    assert!(shell.wait().unwrap().success());
    close(&[level, once, removed]);
}

/// A dup of a pidfd (dup, fcntl F_DUPFD_CLOEXEC, dup3 over another
/// file) is the same open file, so the same pidfd: it signals, waits
/// and polls readable at the exit and hung up at the reap through the
/// one reap watch, which closing the original leaves to the dups until
/// the last of them closes.
#[test]
fn a_dup_of_a_pidfd_is_the_same_pidfd() {
    if crate::sys::fdtab::isolated_kernel_test(
        "sys::poll::reportable_tests::pidfd::a_dup_of_a_pidfd_is_the_same_pidfd",
    ) {
        return;
    }
    let _view = crate::vfs::test_view();
    let mut child = std::process::Command::new("/bin/sleep")
        .arg("60")
        .spawn()
        .unwrap();
    let pid = child.id() as i32;
    let pidfd = wait::open_pidfd(pid, false);
    assert!(pidfd >= 0, "{pidfd}");
    let duped = fs::dup([pidfd as u64, 0, 0, 0, 0, 0]);
    // F_DUPFD_CLOEXEC.
    let cloexec = fs::fcntl([pidfd as u64, 1030, 0, 0, 0, 0]);
    let replaced = event::eventfd2([0, O_NONBLOCK, 0, 0, 0, 0]);
    assert!(duped >= 0 && cloexec >= 0 && replaced >= 0);
    assert_eq!(
        fs::dup3([pidfd as u64, replaced as u64, 0, 0, 0, 0]),
        replaced
    );
    let watch = wait::reap_watch(pidfd as i32).unwrap().1;
    close(&[pidfd]);
    for fd in [duped, cloexec, replaced] {
        assert_eq!(wait::reap_watch(fd as i32).unwrap().1, watch);
        assert_eq!(wait::pidfd_send_signal([fd as u64, 0, 0, 0, 0, 0]), 0);
    }
    let level = watching(duped, 0);
    let readable = watching(cloexec, 0x1);
    assert_eq!(polled(replaced, POLLIN), (0, 0));
    child.kill().unwrap();
    assert_eq!(waited(readable, 5_000), (1, 0x1));
    assert_eq!(polled(replaced, POLLIN), (1, POLLIN));
    // waitid(P_PIDFD, WEXITED | WNOWAIT) on a dup.
    let mut info = [0i32; 32];
    assert_eq!(
        wait::waitid([
            3,
            replaced as u64,
            info.as_mut_ptr() as u64,
            0x4 | 0x0100_0000,
            0,
            0
        ]),
        0
    );
    assert_eq!(info[4], pid);
    assert_eq!(waited(level, 0).0, 0);
    child.wait().unwrap();
    assert_eq!(waited(level, 5_000), (1, 0x10));
    assert_eq!(polled(replaced, 0), (1, POLLHUP));
    close(&[duped, cloexec, level, readable]);
    // SAFETY: probing descriptor numbers.
    assert!(unsafe { libc::fcntl(watch, libc::F_GETFD) } >= 0);
    close(&[replaced]);
    assert!(unsafe { libc::fcntl(watch, libc::F_GETFD) } < 0);
}

/// Two dups of one pidfd in one epoll are two interests, each with its
/// own reap knote, as an epitem is per file and fd: both report the
/// reap, and deleting another, or one firing one-shot, leaves the rest.
#[test]
fn two_dups_of_a_pidfd_in_one_epoll_each_report_the_reap() {
    if crate::sys::fdtab::isolated_kernel_test(
        "sys::poll::reportable_tests::pidfd::two_dups_of_a_pidfd_in_one_epoll_each_report_the_reap",
    ) {
        return;
    }
    let _view = crate::vfs::test_view();
    let mut child = std::process::Command::new("/bin/sleep")
        .arg("60")
        .spawn()
        .unwrap();
    let pidfd = wait::open_pidfd(child.id() as i32, false);
    assert!(pidfd >= 0, "{pidfd}");
    let once = fs::dup([pidfd as u64, 0, 0, 0, 0, 0]);
    let level = fs::dup([pidfd as u64, 0, 0, 0, 0, 0]);
    assert!(once >= 0 && level >= 0);
    let ep = watching(pidfd, 0);
    assert_eq!(ctl(ep, 1, once, 1 << 30), 0);
    assert_eq!(ctl(ep, 1, level, 0), 0);
    assert_eq!(ctl(ep, 2, pidfd, 0), 0);
    child.kill().unwrap();
    child.wait().unwrap();
    // epoll_pwait for up to four events: (data, events) of each.
    let ready = |ms: u64| {
        let mut events = [0u64; 8];
        let n = epoll::epoll_pwait([ep as u64, events.as_mut_ptr() as u64, 4, ms, 0, 0]);
        assert!(n >= 0, "{n}");
        let mut got: Vec<(u64, u64)> = (0..n as usize)
            .map(|i| (events[2 * i + 1], events[2 * i]))
            .collect();
        got.sort();
        got
    };
    let mut got = ready(5_000);
    if got.len() < 2 {
        got.extend(ready(1_000));
        got.sort();
    }
    assert_eq!(got, [(once as u64, 0x10), (level as u64, 0x10)]);
    assert_eq!(ready(0), [(level as u64, 0x10)]);
    close(&[pidfd, once, level, ep]);
}
