use super::rw::{special_read_kernel, special_write_kernel};
use super::*;
use std::os::fd::AsRawFd;

fn call(number: u64, args: [u64; 6]) -> i64 {
    let context = crate::context::init_thread();
    unsafe {
        (&mut (*context).x)[..6].copy_from_slice(&args);
        (*context).x[8] = number;
        super::super::dispatch(&mut *context);
        (*context).x[0] as i64
    }
}
fn pair() -> [i32; 2] {
    let mut descriptors = [-1; 2];
    assert_eq!(
        net::socketpair([
            1,
            1 | 0x800 | 0x80000,
            0,
            descriptors.as_mut_ptr() as u64,
            0,
            0
        ]),
        0
    );
    descriptors
}
fn closed(fd: i32) {
    assert_eq!(close([fd as u64, 0, 0, 0, 0, 0]), 0);
}
fn vector(bytes: &mut [u8]) -> libc::iovec {
    libc::iovec {
        iov_base: bytes.as_mut_ptr().cast(),
        iov_len: bytes.len(),
    }
}

#[test]
fn public_unix_socket_scalar_vector_and_offset_minus_one_io_use_retained_authority() {
    if fdtab::isolated_kernel_test(
        "sys::fs::retained_socket_io_tests::public_unix_socket_scalar_vector_and_offset_minus_one_io_use_retained_authority",
    ) {
        return;
    }
    let (_view, _directory) = vfs::test_view();
    let sockets = pair();
    let mut received = [0u8; 4];
    assert_eq!(
        write([sockets[0] as u64, b"live".as_ptr() as u64, 4, 0, 0, 0]),
        4
    );
    assert_eq!(
        read([sockets[1] as u64, received.as_mut_ptr() as u64, 4, 0, 0, 0]),
        4
    );
    assert_eq!(&received, b"live");
    let mut tx_a = *b"ve";
    let mut tx_b = *b"ct";
    let source = [vector(&mut tx_a), vector(&mut tx_b)];
    let mut a = [0u8; 2];
    let mut b = [0u8; 2];
    let target = [vector(&mut a), vector(&mut b)];
    assert_eq!(
        writev([sockets[1] as u64, source.as_ptr() as u64, 2, 0, 0, 0]),
        4
    );
    assert_eq!(
        readv([sockets[0] as u64, target.as_ptr() as u64, 2, 0, 0, 0]),
        4
    );
    assert_eq!((&a, &b), (&*b"ve", &*b"ct"));
    assert_eq!(
        call(
            287,
            [sockets[0] as u64, source.as_ptr() as u64, 2, u64::MAX, 0, 0]
        ),
        4
    );
    a.fill(0);
    b.fill(0);
    assert_eq!(
        call(
            286,
            [sockets[1] as u64, target.as_ptr() as u64, 2, u64::MAX, 0, 0]
        ),
        4
    );
    assert_eq!((&a, &b), (&*b"ve", &*b"ct"));
    // An ordinary positioned socket operation remains ESPIPE.
    assert_eq!(
        call(286, [sockets[0] as u64, target.as_ptr() as u64, 2, 0, 0, 0]),
        -29
    );
    let pin = fdtab::pin_guest(sockets[0]).unwrap();
    let hidden = pin.descriptor().as_raw_fd();
    assert!(fdtab::is_hidden(hidden));
    for call in [read, write] {
        assert_eq!(
            call([hidden as u64, received.as_mut_ptr() as u64, 4, 0, 0, 0]),
            -(EBADF as i64)
        );
    }
    for call in [readv, writev] {
        assert_eq!(
            call([hidden as u64, target.as_ptr() as u64, 2, 0, 0, 0]),
            -(EBADF as i64)
        );
    }
    for writing in [false, true] {
        assert_eq!(
            call(
                if writing { 287 } else { 286 },
                [hidden as u64, target.as_ptr() as u64, 2, u64::MAX, 0, 0]
            ),
            -(EBADF as i64)
        );
    }
    assert_eq!(
        read([sockets[1] as u64, received.as_mut_ptr() as u64, 4, 0, 0, 0]),
        -(errno::EAGAIN as i64)
    );
    drop(pin);
    super::super::close_effects::flush().unwrap();
    for fd in sockets {
        closed(fd);
    }
}

#[test]
fn retained_socket_kernel_io_survives_public_close_and_numeric_reuse() {
    if fdtab::isolated_kernel_test(
        "sys::fs::retained_socket_io_tests::retained_socket_kernel_io_survives_public_close_and_numeric_reuse",
    ) {
        return;
    }
    let (_view, _directory) = vfs::test_view();
    let original = pair();
    let replacement = pair();
    let pin = fdtab::pin_guest(original[0]).unwrap();
    let hidden = pin.descriptor().as_raw_fd();
    closed(original[0]);
    assert_eq!(
        dup3([replacement[0] as u64, original[0] as u64, 0, 0, 0, 0]),
        original[0] as i64
    );
    let mut byte = [b'o'];
    assert_eq!(special_write_kernel(&pin, &[vector(&mut byte)]), Some(1));
    let mut received = [0u8];
    assert_eq!(
        read([original[1] as u64, received.as_mut_ptr() as u64, 1, 0, 0, 0]),
        1
    );
    assert_eq!(received, [b'o']);
    assert_eq!(
        write([original[0] as u64, b"r".as_ptr() as u64, 1, 0, 0, 0]),
        1
    );
    assert_eq!(
        read([
            replacement[1] as u64,
            received.as_mut_ptr() as u64,
            1,
            0,
            0,
            0
        ]),
        1
    );
    assert_eq!(received, [b'r']);
    assert_eq!(
        write([original[1] as u64, b"p".as_ptr() as u64, 1, 0, 0, 0]),
        1
    );
    assert_eq!(
        write([replacement[1] as u64, b"q".as_ptr() as u64, 1, 0, 0, 0]),
        1
    );
    assert_eq!(special_read_kernel(&pin, &[vector(&mut received)]), Some(1));
    assert_eq!(received, [b'p']);
    assert_eq!(
        read([original[0] as u64, received.as_mut_ptr() as u64, 1, 0, 0, 0]),
        1
    );
    assert_eq!(received, [b'q']);
    assert_eq!(
        write([hidden as u64, b"x".as_ptr() as u64, 1, 0, 0, 0]),
        -(EBADF as i64)
    );
    drop(pin);
    super::super::close_effects::flush().unwrap();
    assert_eq!(
        read([original[1] as u64, received.as_mut_ptr() as u64, 1, 0, 0, 0]),
        0,
        "last actual original pin closes the original socket"
    );
    for fd in [original[0], original[1], replacement[0], replacement[1]] {
        closed(fd);
    }
}
