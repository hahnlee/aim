use super::control::control_to_host;
use super::*;
#[test]
fn hidden_proof_descriptors_cannot_be_used_or_sent_as_guest_sockets() {
    if fdtab::isolated_kernel_test(
        "sys::net::hidden_net_boundary_tests::hidden_proof_descriptors_cannot_be_used_or_sent_as_guest_sockets",
    ) {
        return;
    }
    use std::os::fd::AsRawFd;
    let (proof, peer) = std::os::unix::net::UnixStream::pair().unwrap();
    let fd = proof.as_raw_fd();
    fdtab::keep_hidden(fd);
    struct Hidden(i32);
    impl Drop for Hidden {
        fn drop(&mut self) {
            fdtab::unhide(self.0);
        }
    }
    let _hidden = Hidden(fd);
    let args = [fd as u64, 0, 0, 0, 0, 0];
    for (name, call) in [
        ("bind", bind as fn([u64; 6]) -> i64),
        ("connect", connect),
        ("listen", listen),
        ("accept4", accept4),
        ("getsockname", getsockname),
        ("getpeername", getpeername),
        ("shutdown", shutdown),
        ("sendto", sendto),
        ("recvfrom", recvfrom),
        ("sendmsg", sendmsg),
        ("recvmsg", recvmsg),
        ("sendmmsg", sendmmsg),
        ("recvmmsg", recvmmsg),
        ("setsockopt", setsockopt),
        ("getsockopt", getsockopt),
    ] {
        assert_eq!(
            call(args),
            -(EBADF as i64),
            "hidden descriptor accepted by {name}: roleVisible={} hidden={}",
            fdtab::visible(fd),
            fdtab::is_hidden(fd)
        );
    }
    assert_eq!(
        super::super::fs::read([fd as u64, 0, 0, 0, 0, 0]),
        -(EBADF as i64)
    );
    assert_eq!(
        super::super::fs::write([fd as u64, 0, 0, 0, 0, 0]),
        -(EBADF as i64)
    );
    let mut rights = [0u8; 24];
    rights[..8].copy_from_slice(&20u64.to_ne_bytes());
    rights[8..12].copy_from_slice(&(L_SOL_SOCKET as i32).to_ne_bytes());
    rights[12..16].copy_from_slice(&L_SCM_RIGHTS.to_ne_bytes());
    rights[16..20].copy_from_slice(&fd.to_ne_bytes());
    assert!(
        matches!(control_to_host(rights.as_ptr() as u64,rights.len()), Err(error) if error == -(EBADF as i64))
    );
    assert!(super::super::procfs::fd_link(fd).is_none());
    // Kernel libc still owns a usable proof socket; guest checks did not
    // shut it down or alter its data while rejecting the guessed number.
    assert_eq!(unsafe { libc::write(fd, b"k".as_ptr().cast(), 1) }, 1);
    let mut byte = 0u8;
    assert_eq!(
        unsafe { libc::read(peer.as_raw_fd(), (&mut byte as *mut u8).cast(), 1) },
        1
    );
    assert_eq!(byte, b'k');
}
