use super::*;

#[test]
fn gather_transaction_moves_snapshots_in_wire_order() {
    struct Memory(HashMap<u64, Vec<u8>>);
    impl UserMemory for Memory {
        fn read(&mut self, address: u64, len: usize) -> Result<Vec<u8>, Errno> {
            let bytes = self.0.remove(&address).unwrap();
            assert_eq!(bytes.len(), len);
            Ok(bytes)
        }
        fn write(&mut self, _: u64, _: &[u8]) -> Result<(), Errno> {
            unreachable!()
        }
    }

    let mut data = FlatBinderObject {
        kind: BINDER_TYPE_FD,
        binder: 7,
        ..Default::default()
    }
    .encode()
    .to_vec();
    let mut offsets = Writer::default();
    offsets.u64(0).u64(data.len() as u64);
    let ptr = BufferObject {
        buffer: 0x3000,
        length: 8,
        ..Default::default()
    };
    data.extend(ptr.encode());
    offsets.u64(data.len() as u64);
    let array = FdArrayObject {
        num_fds: 2,
        parent: 1,
        parent_offset: 0,
    };
    data.extend(array.encode());
    let tr = TransactionData {
        buffer: 0x1000,
        data_size: data.len() as u64,
        offsets: 0x2000,
        offsets_size: offsets.0.len() as u64,
        ..Default::default()
    };
    let mut parent = Writer::default();
    parent.u32(7).u32(9);
    let parts = [
        (tr.buffer, data),
        (tr.offsets, offsets.0),
        (ptr.buffer, parent.0),
    ];
    let original = parts
        .each_ref()
        .map(|(addr, bytes)| (*addr, bytes.as_ptr()));
    let mut mem = Memory(HashMap::from(parts));
    let mut io = Ioctl::default();
    gather_transaction(&tr, true, &mut mem, &mut io);
    assert_eq!(io.fds, [7, 9]);
    assert_eq!(io.segments.len(), original.len());
    for ((addr, bytes), expected) in io.segments.iter().zip(original) {
        assert_eq!((*addr, bytes.as_ptr()), expected);
    }
}

fn is_socket(fd: i32) -> bool {
    // SAFETY: fstat into a local buffer.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    unsafe { libc::fstat(fd, &mut st) == 0 && st.st_mode & libc::S_IFMT == libc::S_IFSOCK }
}

/// Placeholders are distinct close-on-exec sockets high up, and a
/// number the process closed behind the pool's back is replaced.
#[test]
fn placeholders_are_sockets_and_survive_a_closed_one() {
    let mut pool = Placeholders::default();
    pool.refill(RESERVED_FDS);
    assert_eq!(pool.fds.len(), RESERVED_FDS);
    let mut sorted = pool.fds.clone();
    sorted.sort();
    sorted.dedup();
    assert_eq!(sorted.len(), RESERVED_FDS);
    for &fd in &pool.fds {
        assert!(fd >= RESERVED_FD_BASE && is_socket(fd));
        // SAFETY: plain fcntl on our fd.
        assert_eq!(unsafe { libc::fcntl(fd, libc::F_GETFD) }, libc::FD_CLOEXEC);
    }
    let gone = pool.fds[0];
    // SAFETY: closing our own placeholder, as a guest might.
    unsafe { libc::close(gone) };
    pool.refill(RESERVED_FDS + 1);
    assert_eq!(pool.fds.len(), RESERVED_FDS + 1);
    assert!(pool.fds.iter().all(|&fd| pool.holds(fd)));
    pool.close();
}

/// Closing a pool leaves a number the process reused for a file of its
/// own open.
#[test]
fn closing_placeholders_spares_a_reused_number() {
    use std::os::fd::AsRawFd;
    let mut pool = Placeholders::default();
    pool.refill(2);
    let reused = pool.fds[1];
    let file = std::fs::File::open("/dev/null").unwrap();
    // SAFETY: the process puts a file of its own over a placeholder.
    assert_eq!(unsafe { libc::dup2(file.as_raw_fd(), reused) }, reused);
    pool.close();
    assert_eq!(identity(reused), identity(file.as_raw_fd()));
    // SAFETY: the duplicate the test made.
    unsafe { libc::close(reused) };
}

/// A thread's placeholders close when it ends, as a guest thread's do
/// at its exit.
#[test]
fn placeholders_close_when_their_thread_ends() {
    let (fds, socket) = std::thread::spawn(|| {
        with_thread(|t| {
            t.reserved.refill(RESERVED_FDS);
            (t.reserved.fds.clone(), t.reserved.socket)
        })
        .unwrap()
    })
    .join()
    .unwrap();
    assert_eq!(fds.len(), RESERVED_FDS);
    // A test running alongside may take a number again, but not with
    // this socket.
    assert!(fds.iter().all(|&fd| identity(fd) != socket));
}
#[test]
fn failed_host_descriptor_install_cannot_succeed_with_a_placeholder() {
    use std::os::fd::AsRawFd;
    let source = std::fs::File::open("/dev/null").unwrap();
    assert_eq!(install(source.as_raw_fd(), mach::NULL), Err(errno::EBADF));
    assert!(unsafe { libc::fcntl(source.as_raw_fd(), libc::F_GETFD) } >= 0);
    let port = mach::fd_to_port(source.as_raw_fd()).unwrap();
    assert_eq!(install(-1, port), Err(errno::EBADF));
    assert!(unsafe { libc::fcntl(source.as_raw_fd(), libc::F_GETFD) } >= 0);
}
