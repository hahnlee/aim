use super::*;

#[test]
fn a_read_into_a_partly_read_only_buffer_moves_the_offset_by_what_it_copied() {
    if isolated_kernel_test(
        "sys::fdtab::tests::a_read_into_a_partly_read_only_buffer_moves_the_offset_by_what_it_copied",
    ) {
        return;
    }
    use std::os::fd::IntoRawFd;
    let (_guard, root) = crate::vfs::test_view();
    let path = root.join("partial-read");
    let bytes: Vec<u8> = (0..65536u32).map(|i| i as u8).collect();
    std::fs::write(&path, &bytes).unwrap();
    let fd = std::fs::File::open(path).unwrap().into_raw_fd();
    publish_guest(fd).unwrap();
    let page = super::super::mem::PAGE as usize;
    // SAFETY: a private mapping this test owns: its second page read-only.
    let buffer = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            2 * page,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANON,
            -1,
            0,
        )
    };
    assert_ne!(buffer, libc::MAP_FAILED);
    let second = unsafe { buffer.byte_add(page) };
    assert_eq!(unsafe { libc::mprotect(second, page, libc::PROT_READ) }, 0);
    // Darwin advances the offset by the pages a faulting copy filled and
    // reports EFAULT; Linux returns their bytes.
    let across = buffer as u64;
    let read = |at: u64, length: u64| super::super::fs::read([fd as u64, at, length, 0, 0, 0]);
    let offset = |to: u64, whence: u64| super::super::fs::lseek([fd as u64, to, whence, 0, 0, 0]);
    assert_eq!(read(across, page as u64 + 4096), page as i64);
    assert_eq!(offset(0, 1), page as i64);
    assert_eq!(offset(0, 0), 0);
    // Within one page a fault copies nothing; a positioned read moves
    // no offset.
    assert_eq!(read(second as u64, 4), -(crate::errno::EFAULT as i64));
    let pread = super::super::fs::pread64([fd as u64, across, page as u64 + 4096, 0, 0, 0]);
    assert_eq!(pread, page as i64);
    assert_eq!(offset(0, 1), 0);
    assert_eq!(read(buffer as u64, 8), 8);
    assert_eq!(
        unsafe { std::slice::from_raw_parts(buffer as *const u8, 8) },
        &bytes[..8]
    );
    assert_eq!(read(buffer as u64, 8), 8);
    assert_eq!(
        unsafe { std::slice::from_raw_parts(buffer as *const u8, 8) },
        &bytes[8..16]
    );
    assert_eq!(unsafe { libc::munmap(buffer, 2 * page) }, 0);
    assert_eq!(super::super::fs::close([fd as u64, 0, 0, 0, 0, 0]), 0);
}

#[test]
fn exec_adopts_only_published_descriptors() {
    if isolated_kernel_test("sys::fdtab::tests::exec_adopts_only_published_descriptors") {
        return;
    }
    use std::os::fd::{AsRawFd, IntoRawFd};
    let (_guard, _) = crate::vfs::test_view();
    let host = std::fs::OpenOptions::new()
        .write(true)
        .open("/dev/urandom")
        .unwrap();
    let guest = host.try_clone().unwrap().into_raw_fd();
    publish_guest(guest).unwrap();
    assert!(!visible(host.as_raw_fd()));
    adopt_plain();
    assert!(matches!(get(guest), Some(Kind::Random)));
    assert!(get(host.as_raw_fd()).is_none());
    assert_eq!(super::super::fs::close([guest as u64, 0, 0, 0, 0, 0]), 0);
}

#[test]
fn a_pin_knows_the_pipe_of_the_fd_as_it_is_now() {
    use super::super::fs;
    use crate::sys::poll::PipeEnd;
    if isolated_kernel_test("sys::fdtab::tests::a_pin_knows_the_pipe_of_the_fd_as_it_is_now") {
        return;
    }
    let _view = crate::vfs::test_view();
    let mut ends = [0i32; 2];
    assert_eq!(fs::pipe2([ends.as_mut_ptr() as u64, 0, 0, 0, 0, 0]), 0);
    let end = |fd: i32| {
        // As found, then as noted.
        let found = pin_guest_io(fd).unwrap().pipe();
        assert_eq!(pin_guest_io(fd).unwrap().pipe(), found);
        assert_eq!(pin_guest(fd).unwrap().pipe(), found);
        found.map(|pipe| (pipe.end, pipe.named))
    };
    let [reader, writer] = ends;
    assert_eq!(end(reader), Some((PipeEnd::Read, false)));
    assert_eq!(end(writer), Some((PipeEnd::Write, false)));
    let dup3 = |from: i32, to: i32| fs::dup3([from as u64, to as u64, 0, 0, 0, 0]);
    assert_eq!(dup3(writer, reader), reader as i64);
    assert_eq!(end(reader), Some((PipeEnd::Write, false)));
    let null = std::fs::File::open("/dev/null").unwrap();
    let null = std::os::fd::IntoRawFd::into_raw_fd(null);
    publish_guest(null).unwrap();
    assert_eq!(dup3(null, reader), reader as i64);
    assert_eq!(end(reader), None);
}

#[test]
fn regular_cache_is_invalidated_by_exec_and_owner_installation() {
    if isolated_kernel_test(
        "sys::fdtab::tests::regular_cache_is_invalidated_by_exec_and_owner_installation",
    ) {
        return;
    }
    use std::os::fd::IntoRawFd;
    let (_guard, root) = crate::vfs::test_view();
    let path = root.join("cache-owner");
    std::fs::write(&path, b"data").unwrap();
    let fd = std::fs::File::open(path).unwrap().into_raw_fd();
    publish_guest(fd).unwrap();
    assert!(pin_guest_io(fd).unwrap().regular_access().is_some());
    assert_ne!(PLAIN[fd as usize].load(Ordering::Relaxed), 0);
    adopt_plain();
    assert_eq!(PLAIN[fd as usize].load(Ordering::Relaxed), 0);
    assert!(pin_guest_io(fd).unwrap().regular_access().is_some());
    insert(
        fd,
        Kind::Path(PathDescription::new(super::super::fs::O_PATH, None)),
    );
    assert_eq!(PLAIN[fd as usize].load(Ordering::Relaxed), 0);
    assert!(pin_guest_io(fd).unwrap().regular_access().is_none());
    let mut byte = 0u8;
    assert_eq!(
        super::super::fs::read([fd as u64, (&mut byte as *mut u8) as u64, 1, 0, 0, 0]),
        -(crate::errno::EBADF as i64)
    );
    assert_eq!(
        super::super::fs::lseek([fd as u64, 0, 0, 0, 0, 0]),
        -(crate::errno::EBADF as i64)
    );
    assert_eq!(super::super::fs::close([fd as u64, 0, 0, 0, 0, 0]), 0);
}

unsafe extern "C" {
    fn posix_spawn_file_actions_addinherit_np(
        actions: *mut libc::posix_spawn_file_actions_t,
        fd: libc::c_int,
    ) -> libc::c_int;
}

/// A hidden fd goes high even when the soft RLIMIT_NOFILE is above
/// what the descriptor table can hold, and stays where `posix_spawn`
/// can pass it to a fork child.
#[test]
fn a_hidden_fd_goes_high_and_stays_inheritable() {
    // SAFETY: raising this test process's soft limit to its hard one.
    unsafe {
        let mut lim: libc::rlimit = std::mem::zeroed();
        libc::getrlimit(libc::RLIMIT_NOFILE, &mut lim);
        lim.rlim_cur = lim.rlim_max;
        libc::setrlimit(libc::RLIMIT_NOFILE, &lim);
    }
    // SAFETY: a new kqueue of our own.
    let kq = unsafe { libc::kqueue() };
    let fd = hide(kq);
    assert!(fd >= hidden_base() && fd < 10240, "{fd}");
    // A pin arrives already duplicated high. Rehiding preserves its slot.
    unhide(fd);
    assert_eq!(hide(fd), fd);
    assert!(is_hidden(fd));
    // SAFETY: a file action list of our own, destroyed here.
    let r = unsafe {
        let mut actions: libc::posix_spawn_file_actions_t = std::ptr::null_mut();
        libc::posix_spawn_file_actions_init(&mut actions);
        let r = posix_spawn_file_actions_addinherit_np(&mut actions, fd);
        libc::posix_spawn_file_actions_destroy(&mut actions);
        r
    };
    assert_eq!(r, 0, "fd {fd} cannot be passed to a fork child");
    unhide(fd);
    // SAFETY: our fd.
    unsafe { libc::close(fd) };
}

/// A fork child hides the parent's hidden fds it inherited, not the
/// numbers of those it did not, and keeps its own.
#[test]
fn a_fork_child_hides_only_inherited_fds() {
    // SAFETY: a new pipe of our own.
    let (own, inherited) = unsafe {
        let mut p = [0; 2];
        libc::pipe(p.as_mut_ptr());
        (p[0], p[1])
    };
    // Not open here, as a parent's kqueue is not in the child: a number
    // above any descriptor table, which no other test's fd can take.
    let gone = i32::MAX;
    keep_hidden(own);
    keep_inherited_hidden(vec![inherited, gone]);
    assert!(is_hidden(own) && is_hidden(inherited) && !is_hidden(gone));
    for fd in [own, inherited] {
        unhide(fd);
        // SAFETY: our fds.
        unsafe { libc::close(fd) };
    }
}
#[test]
fn socket_pin_checks_the_owner_after_source_reuse() {
    use std::os::fd::AsRawFd;
    use std::os::unix::net::UnixStream;
    if isolated_kernel_test("sys::fdtab::tests::socket_pin_checks_the_owner_after_source_reuse") {
        return;
    }
    let (source, replacement) = UnixStream::pair().unwrap();
    let fd = source.as_raw_fd();
    publish_guest(fd).unwrap();
    let first = pin_guest(fd).unwrap();
    assert!(matches!(first.kind(), Some(Kind::Sock(_))));
    let second = pin_guest(fd).unwrap();
    on_close(fd);
    assert_eq!(unsafe { libc::dup2(replacement.as_raw_fd(), fd) }, fd);
    super::super::net::adopt(fd);
    assert!(matches!(get(fd), Some(Kind::Sock(_))));
    let checkpoint = super::super::close_effects::release_checkpoint;
    let before = checkpoint();
    drop(first);
    assert_eq!(checkpoint(), before);
    drop(second);
    assert_eq!(checkpoint(), before + 1);
    on_close(fd);
    withdraw_guest(fd).unwrap();
}

#[test]
fn capability_refresh_skips_regular_files_but_checks_sockets() {
    if isolated_kernel_test(
        "sys::fdtab::tests::capability_refresh_skips_regular_files_but_checks_sockets",
    ) {
        return;
    }
    use std::os::fd::IntoRawFd;
    let (_guard, root) = crate::vfs::test_view();
    let file = std::fs::File::create(root.join("ordinary"))
        .unwrap()
        .into_raw_fd();
    let socket = std::os::unix::net::UnixDatagram::unbound()
        .unwrap()
        .into_raw_fd();
    publish_guest(file).unwrap();
    publish_guest(socket).unwrap();
    let mut checked = 0;
    refresh_visible_capability_snapshot(vec![file, socket], |held| {
        assert!(aim_binder_host::carrier::same_endpoint(held, socket).unwrap());
        checked += 1;
        Ok(0)
    })
    .unwrap();
    assert_eq!(checked, 1);
    close_owned_guest(socket, true).unwrap();
    close_owned_guest(file, true).unwrap();
}
