use super::*;
use crate::{
    context::GuestContext,
    errno::{EAGAIN, EBADF, EFAULT},
    sys::{self, fs},
};

mod waits;

use waits::value;

fn isolated(name: &str) -> bool {
    fdtab::isolated_kernel_test(&format!("sys::signalfd::tests::{name}"))
}

fn context() -> &'static mut GuestContext {
    let ctx = Box::leak(Box::new(unsafe { std::mem::zeroed() }));
    let stacks = unsafe { crate::context::bind(ctx, 0) };
    sys::register_current(ctx, stacks);
    ctx
}

fn create(mask: u64, flags: u64) -> i64 {
    signalfd4([u64::MAX, &mask as *const u64 as u64, 8, flags, 0, 0])
}

fn receive(fd: i64, bytes: &mut [u8]) -> i64 {
    fs::read([
        fd as u64,
        bytes.as_mut_ptr() as u64,
        bytes.len() as u64,
        0,
        0,
        0,
    ])
}

fn queue(sig: u64, value: u64, thread: bool) {
    if thread {
        return directed(sys::thread::gettid() as u64, sig, value);
    }
    let mut info = Siginfo::from_sender(sig as i32, -1, 123, 456);
    info.fields[1] = value;
    let pid = sys::process::getpid() as u64;
    assert_eq!(
        signal::rt_sigqueueinfo([pid, sig, &info as *const _ as u64, 0, 0, 0]),
        0
    );
}

/// Queue `sig` for this process's thread `tid`.
fn directed(tid: u64, sig: u64, value: u64) {
    let mut info = Siginfo::from_sender(sig as i32, -1, 123, 456);
    info.fields[1] = value;
    let pid = sys::process::getpid() as u64;
    assert_eq!(
        signal::rt_tgsigqueueinfo([pid, tid, sig, &info as *const _ as u64, 0, 0]),
        0
    );
}

#[test]
fn signalfd4_01() {
    if isolated("signalfd4_01") {
        return;
    }
    let _view = crate::vfs::test_view();
    for flags in [0, CLOEXEC, NONBLOCK, NONBLOCK | CLOEXEC] {
        let fd = create(0, flags);
        assert!(fd >= 0, "create: {fd}");
        let fd = fd as u64;
        assert_eq!(
            fs::fcntl([fd, 1, 0, 0, 0, 0]),
            i64::from(flags & CLOEXEC != 0)
        );
        assert_eq!(
            fs::fcntl([fd, 3, 0, 0, 0, 0]) & NONBLOCK as i64,
            (flags & NONBLOCK) as i64
        );
        for input in [0, 1, 2, 3, u64::MAX, 0] {
            assert_eq!(fs::fcntl([fd, 2, input, 0, 0, 0]), 0);
            assert_eq!(fs::fcntl([fd, 1, 0, 0, 0, 0]), (input & 1) as i64);
        }
        assert_eq!(fs::close([fd, 0, 0, 0, 0, 0]), 0);
    }
}

#[test]
fn signalfd4_02() {
    if isolated("signalfd4_02") {
        return;
    }
    let _view = crate::vfs::test_view();
    let mask = 0u64;
    let ptr = &mask as *const _ as u64;
    for size in [0, 7, 9, 128] {
        assert_eq!(signalfd4([u64::MAX, ptr, size, 0, 0, 0]), -(EINVAL as i64));
    }
    for flags in [1, 2, 0x8000_0000, NONBLOCK | 1] {
        assert_eq!(create(0, flags), -(EINVAL as i64));
    }
    assert_eq!(signalfd4([u64::MAX, 0, 8, 0, 0, 0]), -(EFAULT as i64));
    assert_eq!(
        signalfd4([(-2i64) as u64, ptr, 8, 0, 0, 0]),
        -(EBADF as i64)
    );
    let ordinary = sys::event::eventfd2([0; 6]);
    assert!(ordinary >= 0);
    assert_eq!(
        signalfd4([ordinary as u64, ptr, 8, 0, 0, 0]),
        -(EINVAL as i64)
    );
    assert_eq!(fs::close([ordinary as u64, 0, 0, 0, 0, 0]), 0);
}

#[test]
fn signalfd01() {
    if isolated("signalfd01") {
        return;
    }
    let _view = crate::vfs::test_view();
    let ctx = context();
    let mask = (1u64 << 9) | (1 << 11) | (1 << 34);
    assert_eq!(
        signal::rt_sigprocmask([0, &mask as *const _ as u64, 0, 8, 0, 0]),
        0
    );
    let fd = sys::handle(
        ctx,
        74,
        [
            u64::MAX,
            &mask as *const _ as u64,
            8,
            NONBLOCK | CLOEXEC,
            0,
            0,
        ],
    );
    assert!(fd >= 0);
    let alias = fs::dup([fd as u64, 0, 0, 0, 0, 0]);
    assert!(alias >= 0);
    let mut bytes = [0xabu8; 385];
    assert_eq!(receive(fd, &mut bytes[..127]), -(EINVAL as i64));
    assert_eq!(receive(fd, &mut bytes), -(EAGAIN as i64));
    queue(10, 10, false);
    queue(10, 99, false); // Standard signals coalesce.
    queue(12, 12, true); // Thread-directed queue is consulted first.
    queue(35, 35, false);
    queue(35, 36, false); // Real-time signals retain their FIFO values.
    assert_eq!(receive(alias, &mut bytes), 384);
    for (index, (sig, value)) in [(12u32, 12u64), (10, 10), (35, 35)].into_iter().enumerate() {
        let mut expected = [0; 128];
        expected[..4].copy_from_slice(&sig.to_le_bytes());
        expected[8..12].copy_from_slice(&(-1i32).to_le_bytes());
        expected[12..16].copy_from_slice(&123u32.to_le_bytes());
        expected[16..20].copy_from_slice(&456u32.to_le_bytes());
        expected[44..48].copy_from_slice(&(value as u32).to_le_bytes());
        expected[48..56].copy_from_slice(&value.to_le_bytes());
        assert_eq!(&bytes[index * 128..(index + 1) * 128], &expected);
    }
    assert_eq!(bytes[384], 0xab);
    let empty = signal::UNBLOCKABLE;
    assert_eq!(
        signalfd4([fd as u64, &empty as *const _ as u64, 8, 0, 0, 0]),
        fd
    );
    assert_eq!(receive(alias, &mut bytes), -(EAGAIN as i64));
    let updated = 1u64 << 34;
    assert_eq!(
        signalfd4([alias as u64, &updated as *const _ as u64, 8, 0, 0, 0]),
        alias
    );
    assert_eq!(receive(fd, &mut bytes), 128);
    assert_eq!(u64::from_le_bytes(bytes[48..56].try_into().unwrap()), 36);
    assert_eq!(fs::fcntl([fd as u64, 1, 0, 0, 0, 0]), 1);
    assert_eq!(fs::fcntl([alias as u64, 1, 0, 0, 0, 0]), 0);
    assert_eq!(receive(fd, &mut bytes), -(EAGAIN as i64));
    for fd in [fd, alias] {
        assert_eq!(fs::close([fd as u64, 0, 0, 0, 0, 0]), 0);
    }
}

fn block(mask: u64) {
    assert_eq!(
        signal::rt_sigprocmask([0, &mask as *const _ as u64, 0, 8, 0, 0]),
        0
    );
}

fn polled(fd: i64, ms: i64) -> i64 {
    let mut entry = libc::pollfd {
        fd: fd as i32,
        events: 1,
        revents: 0,
    };
    let mut timeout = [ms / 1000, ms % 1000 * 1_000_000];
    let n = sys::poll::ppoll([
        &mut entry as *mut _ as u64,
        1,
        timeout.as_mut_ptr() as u64,
        0,
        0,
        0,
    ]);
    assert!(n == 0 || entry.revents == 1, "revents {}", entry.revents);
    n
}

fn later(sig: u64) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(100));
        queue(sig, 7, false);
    })
}

#[test]
fn pending_signal_is_readable_in_poll_and_epoll() {
    if isolated("pending_signal_is_readable_in_poll_and_epoll") {
        return;
    }
    let _view = crate::vfs::test_view();
    context();
    let mask = 1u64 << 34;
    block(mask | 1 << 35);
    let fd = create(mask, NONBLOCK);
    assert!(fd >= 0);
    let ep = sys::epoll::epoll_create1([0; 6]);
    assert!(ep >= 0);
    let interest = [1u64, 42];
    assert_eq!(
        sys::epoll::epoll_ctl([ep as u64, 1, fd as u64, interest.as_ptr() as u64, 0, 0]),
        0
    );
    assert_eq!(polled(fd, 0), 0);
    queue(36, 1, false); // Outside the mask.
    assert_eq!(polled(fd, 0), 0);
    queue(35, 1, false);
    let mut event = [0u64; 2];
    let wait = |event: &mut [u64; 2], ms| {
        sys::epoll::epoll_pwait([ep as u64, event.as_mut_ptr() as u64, 1, ms, 0, 0])
    };
    assert_eq!((polled(fd, 0), wait(&mut event, 0), event), (1, 1, [1, 42]));
    let mut bytes = [0u8; 256];
    assert_eq!(receive(fd, &mut bytes), 128);
    assert_eq!((polled(fd, 0), wait(&mut event, 0)), (0, 0));
    // A mask that now covers a pending signal is readable, and stops
    // being readable when it no longer does.
    let wide = mask | 1 << 35;
    assert_eq!(
        signalfd4([fd as u64, &wide as *const _ as u64, 8, 0, 0, 0]),
        fd
    );
    assert_eq!(polled(fd, 0), 1);
    assert_eq!(
        signalfd4([fd as u64, &mask as *const _ as u64, 8, 0, 0, 0]),
        fd
    );
    assert_eq!(polled(fd, 0), 0);
    // Arrival wakes a waiting poll and epoll.
    let sender = later(35);
    assert_eq!(polled(fd, 5000), 1);
    sender.join().unwrap();
    assert_eq!(receive(fd, &mut bytes), 128);
    let sender = later(35);
    assert_eq!(wait(&mut event, 5000), 1);
    sender.join().unwrap();
    for fd in [fd, ep] {
        assert_eq!(fs::close([fd as u64, 0, 0, 0, 0, 0]), 0);
    }
}

#[test]
fn blocking_read_waits_for_a_signal() {
    if isolated("blocking_read_waits_for_a_signal") {
        return;
    }
    let _view = crate::vfs::test_view();
    context();
    let mask = 1u64 << 34;
    block(mask);
    let fd = create(mask, 0);
    assert!(fd >= 0);
    let sender = later(35);
    let mut bytes = [0u8; 128];
    assert_eq!(receive(fd, &mut bytes), 128);
    sender.join().unwrap();
    assert_eq!(u32::from_le_bytes(bytes[..4].try_into().unwrap()), 35);
    // A mask update wakes a reader to look again.
    let other = 1u64 << 35;
    let alias = fs::dup([fd as u64, 0, 0, 0, 0, 0]);
    block(mask | other);
    queue(36, 1, false);
    let updater = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(100));
        assert_eq!(
            signalfd4([alias as u64, &other as *const _ as u64, 8, 0, 0, 0]),
            alias
        );
    });
    assert_eq!(receive(fd, &mut bytes), 128);
    updater.join().unwrap();
    assert_eq!(u32::from_le_bytes(bytes[..4].try_into().unwrap()), 36);
    for fd in [fd, alias] {
        assert_eq!(fs::close([fd as u64, 0, 0, 0, 0, 0]), 0);
    }
}

#[test]
fn readv_fills_records_across_vectors() {
    if isolated("readv_fills_records_across_vectors") {
        return;
    }
    let _view = crate::vfs::test_view();
    context();
    let mask = 1u64 << 34;
    block(mask);
    let fd = create(mask, NONBLOCK);
    queue(35, 1, false);
    queue(35, 2, false);
    let mut bytes = [0u8; 300];
    let (first, rest) = bytes.split_at_mut(100);
    let vectors = [
        libc::iovec {
            iov_base: first.as_mut_ptr().cast(),
            iov_len: 100,
        },
        libc::iovec {
            iov_base: rest.as_mut_ptr().cast(),
            iov_len: 200,
        },
    ];
    assert_eq!(
        fs::readv([fd as u64, vectors.as_ptr() as u64, 2, 0, 0, 0]),
        256
    );
    assert_eq!(u64::from_le_bytes(bytes[48..56].try_into().unwrap()), 1);
    assert_eq!(u64::from_le_bytes(bytes[176..184].try_into().unwrap()), 2);
    assert_eq!(fs::close([fd as u64, 0, 0, 0, 0, 0]), 0);
}

/// The fork and exec state round trips in this process: the restored
/// description is a new socket under the same fds, with the mask, the
/// fd flags and O_NONBLOCK, readable only for signals pending here.
fn reinstalled(restore: impl FnOnce(i64, i64)) {
    let _view = crate::vfs::test_view();
    context();
    let mask = 1u64 << 34;
    block(mask);
    let fd = create(mask, NONBLOCK | CLOEXEC);
    let alias = fs::dup([fd as u64, 0, 0, 0, 0, 0]);
    queue(35, 1, false);
    assert_eq!(polled(alias, 0), 1);
    restore(fd, alias);
    // The old socket's token stays with the old description.
    let mut bytes = [0u8; 128];
    assert_eq!(polled(fd, 0), 0);
    assert_eq!(receive(alias, &mut bytes), -(crate::errno::EAGAIN as i64));
    assert_eq!(fs::fcntl([fd as u64, 1, 0, 0, 0, 0]), 1);
    assert_eq!(fs::fcntl([alias as u64, 1, 0, 0, 0, 0]), 0);
    queue(35, 2, false);
    assert_eq!(polled(alias, 0), 1);
    assert_eq!(receive(fd, &mut bytes), 128);
    assert_eq!(u64::from_le_bytes(bytes[48..56].try_into().unwrap()), 2);
    let other = 1u64 << 35;
    assert_eq!(
        signalfd4([alias as u64, &other as *const _ as u64, 8, 0, 0, 0]),
        alias
    );
    assert_eq!(description_of(fd).mask(), other);
    for fd in [fd, alias] {
        assert_eq!(fs::close([fd as u64, 0, 0, 0, 0, 0]), 0);
    }
}

fn description_of(fd: i64) -> Arc<SignalFd> {
    let Some(Kind::Signal(description)) = fdtab::get(fd as i32) else {
        panic!("signalfd {fd} missing");
    };
    description
}

fn identity(fd: BorrowedFd<'_>) -> (i32, u64) {
    use std::os::fd::AsRawFd;
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    assert_eq!(unsafe { libc::fstat(fd.as_raw_fd(), &mut st) }, 0);
    assert_eq!(
        st.st_mode & libc::S_IFMT,
        0,
        "expected Darwin shared memory"
    );
    (st.st_dev, st.st_ino)
}

/// Consume this process's pending signal, as a new process has none.
fn forget_pending() {
    let set = 1u64 << 34;
    let timeout = [0i64; 2];
    assert_eq!(
        signal::rt_sigtimedwait([&set as *const _ as u64, 0, timeout.as_ptr() as u64, 8, 0, 0]),
        35
    );
}

#[test]
fn fork_child_has_its_own_readiness() {
    if isolated("fork_child_has_its_own_readiness") {
        return;
    }
    reinstalled(|fd, alias| {
        let parent = description_of(fd);
        let mut writer = sys::fork_state::Writer::default();
        fdtab::fork_save(&mut writer);
        let saved = writer.into_bytes();
        for fd in [fd, alias] {
            fdtab::withdraw_guest(fd as i32).unwrap();
            fdtab::on_close(fd as i32);
        }
        forget_pending();
        let mut reader = sys::fork_state::Reader::new(&saved);
        fdtab::fork_restore(&mut reader);
        assert!(reader.ok());
        // The child received the parent's mask object, which stays the
        // parent's here: an update through either is the other's.
        fdtab::take_restored_private_targets();
        let child = description_of(fd);
        assert_eq!(identity(shared(&child)), identity(shared(&parent)));
        let other = 1u64 << 35;
        assert_eq!(
            signalfd4([alias as u64, &other as *const _ as u64, 8, 0, 0, 0]),
            alias
        );
        assert_eq!(parent.mask(), other);
        parent.shared.word().store(1 << 34, SeqCst);
        assert_eq!(child.mask(), 1 << 34);
    });
}

#[test]
fn exec_keeps_signalfd() {
    if isolated("exec_keeps_signalfd") {
        return;
    }
    reinstalled(|fd, alias| {
        let image = description_of(fd);
        let file = identity(shared(&image));
        let text = fdtab::regular_exec_text().unwrap();
        for fd in [fd, alias] {
            fdtab::on_close(fd as i32);
        }
        forget_pending();
        fdtab::restore_regular_exec(&text).unwrap();
        // The old image ends without dropping its description; the new
        // one has its mask object.
        std::mem::forget(image);
        assert_eq!(identity(shared(&description_of(fd))), file);
    });
}

#[test]
fn record_layouts() {
    let mut info = Siginfo::new(17, 1); // CLD_EXITED
    info.fields = [7 | 8 << 32, 3, 11, 12, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
    let out = record(&info);
    let word = |out: &[u8; 128], at: usize| u32::from_le_bytes(out[at..at + 4].try_into().unwrap());
    let long = |out: &[u8; 128], at: usize| u64::from_le_bytes(out[at..at + 8].try_into().unwrap());
    assert_eq!((word(&out, 12), word(&out, 16), word(&out, 40)), (7, 8, 3));
    assert_eq!(
        (long(&out, 56), long(&out, 64), long(&out, 48)),
        (11, 12, 0)
    );
    info.code = 0x80; // SI_KERNEL: pid and uid only.
    let out = record(&info);
    assert_eq!((word(&out, 12), word(&out, 40), long(&out, 56)), (7, 0, 0));
    info.code = -6; // SI_TKILL: the _rt layout.
    let out = record(&info);
    assert_eq!((word(&out, 12), word(&out, 44), long(&out, 48)), (7, 3, 3));
    info.signo = 7; // SIGBUS, BUS_MCEERR_AR: address and its lsb.
    info.code = 4;
    let out = record(&info);
    assert_eq!(
        (long(&out, 72), out[80], word(&out, 12)),
        (7 | 8 << 32, 3, 0)
    );
    info.code = 6; // Beyond NSIGBUS: the _sigpoll layout.
    let out = record(&info);
    assert_eq!((word(&out, 28), word(&out, 20), long(&out, 72)), (7, 3, 0));
    info.code = -2; // SI_TIMER: tid, overrun, value.
    let out = record(&info);
    assert_eq!((word(&out, 24), word(&out, 32), long(&out, 48)), (7, 8, 3));
    info.signo = 31; // SIGSYS, SYS_SECCOMP: call address, syscall, arch.
    info.code = 1;
    let out = record(&info);
    assert_eq!(
        (long(&out, 88), word(&out, 84), word(&out, 96)),
        (7 | 8 << 32, 3, 0)
    );
    assert!(out[100..].iter().all(|&byte| byte == 0));
}
