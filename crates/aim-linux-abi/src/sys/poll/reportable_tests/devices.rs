//! Files Darwin's poll and kqueue refuse as invalid (#3519).

use super::*;

const EPOLLIN: u64 = 0x1;
const EPOLLET: u32 = 1 << 31;

fn open(path: &std::ffi::CStr, mode: u64) -> i64 {
    let fd = fs::openat([
        -100i64 as u64,
        path.as_ptr() as u64,
        mode | O_CLOEXEC,
        0,
        0,
        0,
    ]);
    assert!(fd >= 0, "{path:?}: {fd}");
    fd
}

/// `DEFAULT_POLLMASK`: a file without a poll operation is always ready, and
/// epoll_ctl refuses it with EPERM.
#[test]
fn a_file_without_poll_is_always_ready() {
    let _view = crate::vfs::test_view();
    const DIRECTORY: u64 = 0o40000;
    let files = [
        (c"/dev/null", 2),
        (c"/dev/zero", 0),
        (c"/dev/urandom", 0),
        (c"/dev/urandom", 2),
        (c"/data", DIRECTORY),
    ];
    for (path, mode) in files {
        let fd = open(path, mode);
        let all = POLLIN | POLLOUT | POLLRDNORM | POLLWRNORM;
        assert_eq!(polled(fd, ALL), (1, all), "{path:?}");
        assert_eq!(polled(fd, POLLOUT), (1, POLLOUT), "{path:?}");
        assert_eq!(polled(fd, 0), (0, 0), "{path:?}");
        assert_eq!(polled(fd, POLLPRI | POLLWRBAND), (0, 0), "{path:?}");
        assert_eq!(selected(fd), (2, true, true), "{path:?}");
        let ep = epoll::epoll_create1([0; 6]);
        let interest = [0x1u64, 0];
        let add = [ep as u64, 1, fd as u64, interest.as_ptr() as u64, 0, 0];
        assert_eq!(epoll::epoll_ctl(add), -1, "{path:?}");
        close(&[ep, fd]);
    }
}

/// `random_poll`: a seeded pool is readable, and wants no writes.
#[test]
fn the_random_device_is_readable() {
    let _view = crate::vfs::test_view();
    for mode in [0, 2] {
        let fd = open(c"/dev/random", mode);
        assert_eq!(polled(fd, ALL), (1, POLLIN | POLLRDNORM));
        assert_eq!(polled(fd, POLLOUT), (0, 0));
        assert_eq!(selected(fd), (1, true, false));
        let level = watching(fd, 0x5);
        assert_eq!(waited(level, -1), (1, EPOLLIN));
        assert_eq!(waited(level, 0), (1, EPOLLIN));
        assert_eq!(polled(level, POLLIN), (1, POLLIN));
        let edge = watching(fd, 0x1 | EPOLLET);
        assert_eq!(waited(edge, 0), (1, EPOLLIN));
        assert_eq!(waited(edge, 0).0, 0);
        let writable = watching(fd, 0x4);
        assert_eq!(waited(writable, 0).0, 0);
        close(&[fd]);
        assert_eq!(waited(level, 0).0, 0);
        close(&[level, edge, writable]);
    }
}
