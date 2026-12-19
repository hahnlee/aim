use super::*;
use std::os::fd::FromRawFd;

#[test]
fn poll_keeps_unknown_and_negative_fd_semantics_and_select_guest_indexes() {
    if super::super::fdtab::isolated_kernel_test(
        "sys::poll::pin_tests::poll_keeps_unknown_and_negative_fd_semantics_and_select_guest_indexes",
    ) {
        return;
    }
    let (_view, _root) = crate::vfs::test_view();
    let mut raw = [0; 2];
    assert_eq!(unsafe { libc::pipe(raw.as_mut_ptr()) }, 0);
    let read = unsafe { std::os::fd::OwnedFd::from_raw_fd(raw[0]) };
    let write = unsafe { std::os::fd::OwnedFd::from_raw_fd(raw[1]) };
    super::super::fdtab::publish_guest(read.as_raw_fd()).unwrap();
    let byte = b'x';
    assert_eq!(
        unsafe { libc::write(write.as_raw_fd(), (&byte as *const u8).cast(), 1) },
        1
    );
    let mut entries = [
        libc::pollfd {
            fd: read.as_raw_fd(),
            events: POLLIN,
            revents: 0,
        },
        libc::pollfd {
            fd: write.as_raw_fd(),
            events: POLLOUT,
            revents: 0,
        },
        libc::pollfd {
            fd: -1,
            events: POLLIN,
            revents: 0,
        },
    ];
    let mut timeout = [0u64; 2];
    assert_eq!(
        ppoll([
            entries.as_mut_ptr() as u64,
            3,
            timeout.as_mut_ptr() as u64,
            0,
            0,
            0
        ]),
        2
    );
    assert_eq!(entries[0].revents, POLLIN);
    assert_eq!(entries[1].revents, POLLNVAL);
    assert_eq!(entries[2].revents, 0);
    let fd = read.as_raw_fd() as usize;
    let mut selected = vec![0u64; (fd + 1).div_ceil(64)];
    selected[fd / 64] |= 1 << (fd % 64);
    assert_eq!(
        pselect6([
            (fd + 1) as u64,
            selected.as_mut_ptr() as u64,
            0,
            0,
            timeout.as_mut_ptr() as u64,
            0
        ]),
        1
    );
    assert_eq!(selected[fd / 64], 1 << (fd % 64));
    super::super::fdtab::withdraw_guest(read.as_raw_fd()).unwrap();
    assert_eq!(
        pselect6([
            (fd + 1) as u64,
            selected.as_mut_ptr() as u64,
            0,
            0,
            timeout.as_mut_ptr() as u64,
            0
        ]),
        -(EBADF as i64)
    );
}
