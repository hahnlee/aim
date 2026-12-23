use super::super::sigframe::Siginfo;
use super::super::signal::take_process;
use super::super::{event, fs, net};
use super::*;

const F_GETFL: u64 = 3;
const F_SETFL: u64 = 4;
const O_ASYNC: u64 = 0o20000;
const FIOASYNC: u64 = 0x5452;
const SIGIO: i32 = 29;
const ENOTTY: i64 = 25;

fn fcntl(fd: i32, cmd: u64, arg: u64) -> i64 {
    fs::fcntl([fd as u64, cmd, arg, 0, 0, 0])
}

fn fioasync(fd: i32, on: i32) -> i64 {
    fs::ioctl([fd as u64, FIOASYNC, &on as *const i32 as u64, 0, 0, 0])
}

fn is_async(fd: i32) -> bool {
    fcntl(fd, F_GETFL, 0) as u64 & O_ASYNC != 0
}

fn put(fd: i32, bytes: &[u8]) {
    let r = fs::write([
        fd as u64,
        bytes.as_ptr() as u64,
        bytes.len() as u64,
        0,
        0,
        0,
    ]);
    assert_eq!(r, bytes.len() as i64);
}

fn get(fd: i32) {
    let mut bytes = [0u8; 64];
    assert!(fs::read([fd as u64, bytes.as_mut_ptr() as u64, 64, 0, 0, 0]) > 0);
}

fn take(sig: i32) -> Option<Siginfo> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        if let Some(info) = take_process(sig) {
            return Some(info);
        }
        if std::time::Instant::now() > deadline {
            return None;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

fn quiet(sig: i32) -> bool {
    std::thread::sleep(std::time::Duration::from_millis(200));
    take_process(sig).is_none()
}

fn socketpair() -> [i32; 2] {
    let mut fds = [0i32; 2];
    assert_eq!(net::socketpair([1, 1, 0, fds.as_mut_ptr() as u64, 0, 0]), 0);
    fds
}

fn close(fds: &[i32]) {
    for fd in fds {
        fdtab::close_owned_guest(*fd, false).unwrap();
    }
}

/// A socket's O_ASYNC and process owner are Darwin's: F_SETFL sets the
/// host flag, F_GETFL reports it, and Darwin's SIGIO reaches the owner.
#[test]
fn o_async_socket_signals_its_owner() {
    if fdtab::isolated_kernel_test("sys::fasync::tests::o_async_socket_signals_its_owner") {
        return;
    }
    fdtab::init();
    super::super::signal::install_host_handlers();
    let [a, b] = socketpair();
    let pid = unsafe { libc::getpid() };
    assert_eq!(fcntl(a, F_SETOWN, pid as u64), 0);
    assert_eq!(fcntl(a, F_GETOWN, 0), pid as i64);
    put(b, b"x");
    assert!(quiet(SIGIO));
    get(a);

    assert_eq!(fcntl(a, F_SETFL, O_ASYNC), 0);
    assert!(is_async(a));
    assert_ne!(unsafe { libc::fcntl(a, libc::F_GETFL) } & libc::O_ASYNC, 0);
    put(b, b"x");
    assert!(take(SIGIO).is_some());
    get(a);

    assert_eq!(fcntl(a, F_SETFL, 0), 0);
    assert!(!is_async(a));
    put(b, b"x");
    assert!(quiet(SIGIO));
    close(&[a, b]);
}

/// F_SETSIG on a socket: Darwin's owner is cleared, and each arrival of
/// data (not data already queued) sends the signal with POLL_IN, its
/// band and the fd that set O_ASYNC; a dup shares the signal, and
/// without it Darwin signals the owner again.
#[test]
fn f_setsig_socket_names_the_fd() {
    if fdtab::isolated_kernel_test("sys::fasync::tests::f_setsig_socket_names_the_fd") {
        return;
    }
    const SIGRT: i32 = 35;
    fdtab::init();
    super::super::signal::install_host_handlers();
    let [a, b] = socketpair();
    let pid = unsafe { libc::getpid() };
    assert_eq!(fcntl(a, F_SETOWN, pid as u64), 0);
    assert_eq!(fcntl(a, F_SETSIG, SIGRT as u64), 0);
    assert_eq!(fcntl(a, F_GETSIG, 0), SIGRT as i64);
    assert_eq!(fcntl(a, F_GETOWN, 0), pid as i64);
    assert_eq!(unsafe { libc::fcntl(a, libc::F_GETOWN) }, 0);
    let mut owner = [0i32; 2];
    assert_eq!(fcntl(a, F_GETOWN_EX, owner.as_mut_ptr() as u64), 0);
    assert_eq!(owner, [1, pid]);

    put(b, b"x");
    assert_eq!(fcntl(a, F_SETFL, O_ASYNC), 0);
    assert!(is_async(a));
    assert!(quiet(SIGRT) && quiet(SIGIO));
    put(b, b"y");
    let info = take(SIGRT).expect("F_SETSIG signal");
    assert_eq!((info.code, info.fields[0]), (1, 0x41));
    assert_eq!(info.fields[1] as i32, a);
    assert!(quiet(SIGIO));
    get(a);

    let alias = fs::dup([a as u64, 0, 0, 0, 0, 0]) as i32;
    assert!(alias >= 0);
    assert_eq!(fcntl(alias, F_GETSIG, 0), SIGRT as i64);

    // FIOASYNC off and on again, through the dup.
    assert_eq!(fioasync(alias, 0), 0);
    assert!(!is_async(a));
    put(b, b"x");
    assert!(quiet(SIGRT));
    get(a);
    assert_eq!(fioasync(alias, 1), 0);
    put(b, b"x");
    let info = take(SIGRT).expect("F_SETSIG signal after FIOASYNC");
    assert_eq!(info.fields[1] as i32, alias);
    get(a);

    assert_eq!(fcntl(a, F_SETSIG, 0), 0);
    assert_eq!(fcntl(alias, F_GETSIG, 0), 0);
    assert_eq!(unsafe { libc::fcntl(a, libc::F_GETOWN) }, pid);
    put(b, b"x");
    assert!(take(SIGIO).is_some());
    assert!(quiet(SIGRT));
    close(&[a, alias, b]);
}

/// Closing the fd that set O_ASYNC leaves a dup's signals; the last
/// close ends them without holding the file open. A fork child's copy
/// of the owner comes back from the fork state.
#[test]
fn registration_outlives_the_arming_fd() {
    if fdtab::isolated_kernel_test("sys::fasync::tests::registration_outlives_the_arming_fd") {
        return;
    }
    use super::super::fork_state::{Reader, Writer};
    const SIGRT: i32 = 37;
    fdtab::init();
    let [a, b] = socketpair();
    let pid = unsafe { libc::getpid() };
    assert_eq!(fcntl(a, F_SETOWN, pid as u64), 0);
    assert_eq!(fcntl(a, F_SETSIG, SIGRT as u64), 0);
    assert_eq!(fcntl(a, F_SETFL, O_ASYNC), 0);
    let alias = fs::dup([a as u64, 0, 0, 0, 0, 0]) as i32;
    assert!(alias >= 0);

    let mut w = Writer::default();
    fork_save_slots(&mut w, &crate::sys::fd_visibility::visible());
    let blob = w.into_bytes();
    let saved = lock(&FILES).take();
    let mut r = Reader::new(&blob);
    fork_restore(&mut r);
    assert!(r.ok());
    assert_eq!(fcntl(alias, F_GETSIG, 0), SIGRT as i64);
    let restored = std::mem::take(&mut *lock(&RESTORED));
    assert_eq!(restored.len(), 1);
    assert_eq!(restored[0].1, a);
    // The copy's record is the parent's own file here.
    std::mem::forget(restored);
    *lock(&FILES) = saved;

    close(&[a]);
    put(b, b"x");
    let info = take(SIGRT).expect("signal after the arming fd closed");
    assert_eq!(info.fields[1] as i32, a);
    get(alias);
    close(&[alias]);
    assert!(file(alias).is_none());
    let mut byte = 0u8;
    assert_eq!(
        fs::read([b as u64, &mut byte as *mut u8 as u64, 1, 0, 0, 0]),
        0
    );
    close(&[b]);
}

/// Without a pid table, so with no agent to carry it, a kill of SIGIO
/// to another process is Darwin's, and is delivered.
#[test]
fn a_sigio_kill_without_an_agent_is_delivered() {
    let mut child = std::process::Command::new("/bin/sleep")
        .arg("10")
        .spawn()
        .unwrap();
    let pid = child.id() as i32;
    assert!(super::super::cred::by_pid_dir().is_none());
    assert_eq!(
        super::super::signal::signal_process(pid, SIGIO, libc::SIGIO),
        0
    );
    let _ = child.kill();
    let _ = child.wait();
}

/// A pipe's FIOASYNC is O_ASYNC: the reader's owner hears each write,
/// as `send_sigio` signals it without F_SETSIG: SI_KERNEL, from no
/// process.
#[test]
fn fioasync_pipe() {
    if fdtab::isolated_kernel_test("sys::fasync::tests::fioasync_pipe") {
        return;
    }
    fdtab::init();
    super::super::signal::install_host_handlers();
    let mut p = [0i32; 2];
    assert_eq!(fs::pipe2([p.as_mut_ptr() as u64, 0, 0, 0, 0, 0]), 0);
    let pid = unsafe { libc::getpid() };
    assert_eq!(fcntl(p[0], F_SETOWN, pid as u64), 0);
    assert_eq!(fioasync(p[0], 1), 0);
    assert!(is_async(p[0]));
    put(p[1], b"x");
    let info = take(SIGIO).unwrap();
    assert_eq!((info.code, info.fields[0]), (0x80, 0));
    get(p[0]);
    assert_eq!(fioasync(p[0], 0), 0);
    assert!(!is_async(p[0]));
    put(p[1], b"x");
    assert!(quiet(SIGIO));
    close(&p);
}

/// An F_SETSIG owner of the descriptor `fd` that set O_ASYNC.
fn setsig(fd: i32, sig: i32) {
    let pid = unsafe { libc::getpid() };
    assert_eq!(fcntl(fd, F_SETOWN, pid as u64), 0);
    assert_eq!(fcntl(fd, F_SETSIG, sig as u64), 0);
    assert_eq!(fcntl(fd, F_SETFL, O_ASYNC), 0);
}

/// The reason and band of `sig`'s next signal, which names `fd`.
fn reason(sig: i32, fd: i32) -> (i32, u64) {
    let info = take(sig).expect("F_SETSIG signal");
    assert_eq!(info.fields[1] as i32, fd);
    (info.code, info.fields[0])
}

/// `pipe_read` and `pipe_write` signal the other end's owner, POLL_OUT
/// for a writer and POLL_IN for a reader, and `pipe_release` does too
/// when the other end closes.
#[test]
fn f_setsig_pipe_signals_both_ends() {
    if fdtab::isolated_kernel_test("sys::fasync::tests::f_setsig_pipe_signals_both_ends") {
        return;
    }
    const READER: i32 = 38;
    const WRITER: i32 = 39;
    fdtab::init();
    super::super::signal::install_host_handlers();
    let mut p = [0i32; 2];
    assert_eq!(fs::pipe2([p.as_mut_ptr() as u64, 0, 0, 0, 0, 0]), 0);
    setsig(p[0], READER);
    setsig(p[1], WRITER);
    put(p[1], b"x");
    assert_eq!(reason(READER, p[0]), (1, 0x41));
    // Darwin also wakes a writer for its own writes.
    flush(WRITER);
    get(p[0]);
    assert_eq!(reason(WRITER, p[1]), (2, 0x304));
    flush(WRITER);
    close(&[p[0]]);
    assert_eq!(reason(WRITER, p[1]), (2, 0x304));
    assert!(quiet(READER));
    close(&[p[1]]);

    assert_eq!(fs::pipe2([p.as_mut_ptr() as u64, 0, 0, 0, 0, 0]), 0);
    setsig(p[0], READER);
    close(&[p[1]]);
    assert_eq!(reason(READER, p[0]), (1, 0x41));
    close(&[p[0]]);
}

/// Discard what `sig` has queued.
fn flush(sig: i32) {
    std::thread::sleep(std::time::Duration::from_millis(200));
    while take_process(sig).is_some() {}
}

/// `pipe_read` signals the writer after each read: a non-blocking
/// writer that filled the pipe hears every drain, not only the first.
#[test]
fn f_setsig_pipe_writer_hears_each_drain() {
    if fdtab::isolated_kernel_test("sys::fasync::tests::f_setsig_pipe_writer_hears_each_drain")
    {
        return;
    }
    const WRITER: i32 = 46;
    const O_NONBLOCK: u64 = 0o4000;
    fdtab::init();
    super::super::signal::install_host_handlers();
    let mut p = [0i32; 2];
    assert_eq!(
        fs::pipe2([p.as_mut_ptr() as u64, O_NONBLOCK, 0, 0, 0, 0]),
        0
    );
    setsig(p[1], WRITER);
    assert_eq!(fcntl(p[1], F_SETFL, O_ASYNC | O_NONBLOCK), 0);
    // Each write fills what is free at once.
    let chunk = vec![0u8; 1 << 20];
    for round in 0..3 {
        while fs::write([p[1] as u64, chunk.as_ptr() as u64, 1 << 20, 0, 0, 0]) > 0 {}
        flush(WRITER);
        let mut bytes = vec![0u8; 1 << 20];
        while fs::read([p[0] as u64, bytes.as_mut_ptr() as u64, 1 << 20, 0, 0, 0]) > 0 {}
        let info = take(WRITER).unwrap_or_else(|| panic!("no POLL_OUT in round {round}"));
        assert_eq!((info.code, info.fields[0]), (2, 0x304));
    }
    close(&p);
}

/// A socket's peer that shuts down its writing is POLL_IN; one that
/// closes is POLL_HUP with EPOLLHUP | EPOLLERR.
#[test]
fn f_setsig_socket_hangup() {
    if fdtab::isolated_kernel_test("sys::fasync::tests::f_setsig_socket_hangup") {
        return;
    }
    const SIGRT: i32 = 41;
    fdtab::init();
    super::super::signal::install_host_handlers();
    let [a, b] = socketpair();
    setsig(a, SIGRT);
    assert_eq!(net::shutdown([b as u64, 1, 0, 0, 0, 0]), 0);
    assert_eq!(reason(SIGRT, a), (1, 0x41));
    assert!(quiet(SIGRT));
    close(&[b]);
    assert_eq!(reason(SIGRT, a), (6, 0x18));
    assert!(quiet(SIGRT) && quiet(SIGIO));
    close(&[a]);
}

/// Data and the peer's close in one wakeup are POLL_IN, then POLL_HUP;
/// data that was there before O_ASYNC is not signalled at the close.
#[test]
fn f_setsig_socket_data_then_hangup() {
    if fdtab::isolated_kernel_test("sys::fasync::tests::f_setsig_socket_data_then_hangup") {
        return;
    }
    const SIGRT: i32 = 47;
    fdtab::init();
    super::super::signal::install_host_handlers();
    let [a, b] = socketpair();
    setsig(a, SIGRT);
    let held = file(a).unwrap();
    {
        // The watcher waits for this lock: one wakeup sees both.
        let _armed = lock(&held.armed);
        put(b, b"x");
        close(&[b]);
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
    assert_eq!(reason(SIGRT, a), (1, 0x41));
    assert_eq!(reason(SIGRT, a), (6, 0x18));
    assert!(quiet(SIGRT));
    close(&[a]);

    let [a, b] = socketpair();
    put(b, b"x");
    setsig(a, SIGRT);
    close(&[b]);
    assert_eq!(reason(SIGRT, a), (6, 0x18));
    assert!(quiet(SIGRT));
    close(&[a]);
}

/// A host tty's owner and O_ASYNC stay here: Darwin's F_SETOWN of a
/// tty is TIOCSPGRP (its foreground group), and its O_ASYNC signals
/// that group.
#[test]
fn f_setsig_host_tty_owner_stays_here() {
    if fdtab::isolated_kernel_test("sys::fasync::tests::f_setsig_host_tty_owner_stays_here") {
        return;
    }
    const SIGRT: i32 = 48;
    fdtab::init();
    super::super::signal::install_host_handlers();
    // SAFETY: a new pty pair of our own.
    let (master, slave) = unsafe {
        let master = libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY);
        assert!(master >= 0 && libc::grantpt(master) == 0 && libc::unlockpt(master) == 0);
        let slave = libc::open(libc::ptsname(master), libc::O_RDWR | libc::O_NOCTTY);
        assert!(slave >= 0);
        (master, slave)
    };
    {
        let _guard = fdtab::lifecycle();
        fdtab::publish_guest(master).unwrap();
        fdtab::publish_guest(slave).unwrap();
    }
    let pid = unsafe { libc::getpid() };
    assert_eq!(fcntl(slave, F_SETOWN, pid as u64), 0);
    assert_eq!(fcntl(slave, F_GETOWN, 0), pid as i64);
    assert_eq!(fcntl(slave, F_SETSIG, SIGRT as u64), 0);
    assert_eq!(fcntl(slave, F_SETFL, O_ASYNC), 0);
    assert!(is_async(slave));
    assert_eq!(
        unsafe { libc::fcntl(slave, libc::F_GETFL) } & libc::O_ASYNC,
        0
    );
    put(master, b"x\n");
    assert_eq!(reason(SIGRT, slave), (1, 0x41));
    assert_eq!(fioasync(slave, 0), 0);
    assert!(!is_async(slave));
    put(master, b"y\n");
    assert!(quiet(SIGRT));
    close(&[slave, master]);
}

/// A fork child's copy of a file's owner is the parent's: an F_SETSIG
/// after the fork reaches it.
#[test]
fn fork_copy_shares_the_owner() {
    if fdtab::isolated_kernel_test("sys::fasync::tests::fork_copy_shares_the_owner") {
        return;
    }
    use super::super::fork_state::{Reader, Writer};
    fdtab::init();
    let [a, b] = socketpair();
    assert_eq!(fcntl(a, F_SETSIG, 40), 0);
    let mut w = Writer::default();
    fork_save_slots(&mut w, &crate::sys::fd_visibility::visible());
    let blob = w.into_bytes();
    let parent = lock(&FILES).take();
    let mut r = Reader::new(&blob);
    fork_restore(&mut r);
    assert!(r.ok());
    std::mem::take(&mut *lock(&RESTORED));
    let child = std::mem::replace(&mut *lock(&FILES), parent);
    assert_eq!(fcntl(a, F_SETSIG, 41), 0);
    let parent = std::mem::replace(&mut *lock(&FILES), child);
    assert_eq!(fcntl(a, F_GETSIG, 0), 41);
    // The copy's record is the parent's own file here.
    std::mem::forget(std::mem::replace(&mut *lock(&FILES), parent));
    close(&[a, b]);
}

/// A memfd (shmem) has no fasync: F_SETSIG and O_ASYNC are kept, and
/// a write signals nothing.
#[test]
fn f_setsig_memfd_signals_nothing() {
    if fdtab::isolated_kernel_test("sys::fasync::tests::f_setsig_memfd_signals_nothing") {
        return;
    }
    const SIGRT: i32 = 42;
    let _view = crate::vfs::test_view();
    fdtab::init();
    super::super::signal::install_host_handlers();
    let name = c"fasync";
    let fd = super::super::memfd::memfd_create([name.as_ptr() as u64, 0, 0, 0, 0, 0]) as i32;
    assert!(fd >= 0);
    setsig(fd, SIGRT);
    assert!(is_async(fd));
    put(fd, b"x");
    assert!(quiet(SIGRT) && quiet(SIGIO));
    close(&[fd]);
}

/// Exec by running linux-run again: what `exec_text` describes of the
/// fds that survive it (not a close-on-exec dup's) comes back in the
/// new image, armed on the same owner record.
#[test]
fn exec_carries_owner_and_registration() {
    if fdtab::isolated_kernel_test("sys::fasync::tests::exec_carries_owner_and_registration") {
        return;
    }
    const SIGRT: i32 = 45;
    fdtab::init();
    super::super::signal::install_host_handlers();
    let mut p = [0i32; 2];
    assert_eq!(fs::pipe2([p.as_mut_ptr() as u64, 0, 0, 0, 0, 0]), 0);
    setsig(p[0], SIGRT);
    let alias = fs::fcntl([p[0] as u64, 1030, 0, 0, 0, 0]) as i32;
    assert!(alias >= 0);
    let (text, records) = exec_text().unwrap();
    assert_eq!(text.lines().count(), 1);
    assert!(text.starts_with(&format!("{}\t", p[0])));
    // The old image's registration ends with it; its record's file is
    // the one the exec carries.
    let old = lock(&FILES).take();
    for file in old.iter().flat_map(|files| files.values()) {
        file.disarm();
    }
    exec_restore(&text).unwrap();
    drop(records);
    assert_eq!(fcntl(p[0], F_GETSIG, 0), SIGRT as i64);
    assert_eq!(fcntl(alias, F_GETSIG, 0), 0);
    put(p[1], b"x");
    assert_eq!(reason(SIGRT, p[0]), (1, 0x41));
    std::mem::forget(old);
    close(&[p[0], p[1], alias]);
}

/// An eventfd has no fasync: FIOASYNC cannot change O_ASYNC, F_SETFL
/// keeps it without effect, and its owner is never signalled.
#[test]
fn eventfd_keeps_o_async_and_owner_without_signals() {
    if fdtab::isolated_kernel_test(
        "sys::fasync::tests::eventfd_keeps_o_async_and_owner_without_signals",
    ) {
        return;
    }
    fdtab::init();
    super::super::signal::install_host_handlers();
    let fd = event::eventfd2([0, 0, 0, 0, 0, 0]) as i32;
    assert!(fd >= 0);
    assert_eq!(fioasync(fd, 1), -ENOTTY);
    assert_eq!(fioasync(fd, 0), 0);
    let pid = unsafe { libc::getpid() };
    assert_eq!(fcntl(fd, F_SETOWN, pid as u64), 0);
    assert_eq!(fcntl(fd, F_GETOWN, 0), pid as i64);
    assert_eq!(fcntl(fd, F_SETSIG, 40), 0);
    assert_eq!(fcntl(fd, F_GETSIG, 0), 40);
    assert_eq!(fcntl(fd, F_SETFL, O_ASYNC), 0);
    assert!(is_async(fd));
    assert_eq!(fioasync(fd, 1), 0);
    assert_eq!(unsafe { libc::fcntl(fd, libc::F_GETOWN) }, 0);
    put(fd, &1u64.to_le_bytes());
    assert!(quiet(SIGIO) && quiet(40));
    close(&[fd]);
}
