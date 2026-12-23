use super::*;
use std::{
    fs::File,
    io::{Read, Write},
    os::{
        fd::{AsFd, AsRawFd, FromRawFd},
        unix::ffi::OsStrExt,
    },
};
const CHILD: &str = "sys::fork::spawn::fd_owner_tests::receipt_child";
#[test]
#[ignore = "actual subprocess of canonical_guest_and_explicit_private_receipts_survive_actual_spawn"]
fn receipt_child() {
    let argument = std::env::args()
        .find(|arg| arg.starts_with("FORK_FD_OWNER="))
        .unwrap();
    let fields = argument
        .strip_prefix("FORK_FD_OWNER=")
        .unwrap()
        .split('|')
        .collect::<Vec<_>>();
    assert_eq!(fields.len(), 10);
    let guest = fields[0].parse::<i32>().unwrap();
    let high = fields[1].parse::<i32>().unwrap();
    let unrelated = fields[2].parse::<i32>().unwrap();
    let event = fields[3].parse::<i32>().unwrap();
    let timer = fields[4].parse::<i32>().unwrap();
    let ino = fields[7].parse::<i32>().unwrap();
    let fence = fields[8].parse::<i32>().unwrap();
    let retired = fields[9].parse::<i32>().unwrap();
    reserve_fds(fields[5]).unwrap();
    assert!(!fdtab::visible(high));
    assert!(fdtab::is_hidden(high));
    assert_ne!(
        unsafe { libc::fcntl(high, libc::F_GETFD) } & libc::FD_CLOEXEC,
        0
    );
    assert_eq!(
        unsafe { libc::fcntl(unrelated, libc::F_GETFD) },
        -1,
        "unrelated native private fd inherited"
    );
    assert!(!fdtab::is_hidden(unrelated));
    let mut blob = Vec::new();
    File::open(fields[6])
        .unwrap()
        .read_to_end(&mut blob)
        .unwrap();
    let mut reader = Reader::new(&blob);
    fdtab::fork_restore(&mut reader);
    crate::sys::sync_file::fork_restore(&mut reader);
    assert!(reader.intact());
    assert_eq!(unsafe { libc::fcntl(retired, libc::F_GETFD) }, -1);
    assert!(!fdtab::is_hidden(retired));
    let replaced = unsafe { libc::dup2(1, retired) };
    assert_eq!(replaced, retired);
    fdtab::publish_guest(retired).unwrap();
    assert_eq!(crate::sys::fs::close([retired as u64, 0, 0, 0, 0, 0]), 0);
    fdtab::after_fork_child().unwrap();
    for (fd, cloexec, status) in reader.seq(|r| (r.i32(), r.bool(), r.i32())) {
        restore_descriptor_flags(fd, cloexec, status).unwrap();
    }
    assert!(reader.ok());
    assert!(fdtab::visible(guest));
    assert!(!fdtab::visible(high));
    assert!(fdtab::is_hidden(high));
    let mut bytes = [0u8; 32];
    assert_eq!(
        crate::sys::fs::read([guest as u64, bytes.as_mut_ptr() as u64, 32, 0, 0, 0]),
        12
    );
    assert_eq!(&bytes[..12], b"actual bytes");
    assert_eq!(crate::sys::fs::close([guest as u64, 0, 0, 0, 0, 0]), 0);
    assert!(!fdtab::visible(guest));
    let mut private_bytes = [0u8; 12];
    assert_eq!(
        unsafe { libc::pread(high, private_bytes.as_mut_ptr().cast(), 12, 0) },
        12
    );
    assert_eq!(&private_bytes, b"actual bytes");
    assert_eq!(crate::sys::fs::close([high as u64, 0, 0, 0, 0, 0]), -9);
    assert_eq!(
        crate::sys::event::read(event, bytes.as_mut_ptr() as u64, 8),
        Some(8)
    );
    assert_eq!(u64::from_ne_bytes(bytes[..8].try_into().unwrap()), 3);
    let mut spec = [0u8; 32];
    spec[16..24].copy_from_slice(&1i64.to_le_bytes());
    assert_eq!(
        crate::sys::event::timerfd_settime([timer as u64, 0, spec.as_ptr() as u64, 0, 0, 0]),
        0
    );
    assert_eq!(crate::sys::fs::close([event as u64, 0, 0, 0, 0, 0]), 0);
    assert_eq!(crate::sys::fs::close([timer as u64, 0, 0, 0, 0, 0]), 0);
    let watch_file = std::path::Path::new(fields[6])
        .parent()
        .unwrap()
        .join("watch-location");
    let host = std::fs::read_to_string(watch_file).unwrap();
    File::options()
        .append(true)
        .open(host)
        .unwrap()
        .write_all(b"changed")
        .unwrap();
    let mut event_bytes = [0u8; 128];
    assert!(crate::sys::inotify::read(ino, event_bytes.as_mut_ptr() as u64, 128).unwrap() > 0);
    assert_eq!(crate::sys::fs::close([ino as u64, 0, 0, 0, 0, 0]), 0);
    assert!(matches!(
        aim_sync_file::state(unsafe { std::os::fd::BorrowedFd::borrow_raw(fence) }),
        aim_sync_file::State::Active
    ));
    assert_eq!(crate::sys::fs::close([fence as u64, 0, 0, 0, 0, 0]), 0);
    fdtab::close_fork_private(high).unwrap();
    let recycled = unsafe { libc::fcntl(1, libc::F_DUPFD_CLOEXEC, high) };
    assert_eq!(recycled, high);
    fdtab::publish_guest(recycled).unwrap();
    assert_eq!(crate::sys::fs::close([recycled as u64, 0, 0, 0, 0, 0]), 0);
    std::fs::write(
        std::path::Path::new(fields[6])
            .parent()
            .unwrap()
            .join("child-verified"),
        b"FORK_FD_OWNER_CHILD_EXECUTED",
    )
    .unwrap();
    println!("FORK_FD_OWNER_CHILD_EXECUTED");
}
#[test]
fn canonical_guest_and_explicit_private_receipts_survive_actual_spawn() {
    if fdtab::isolated_kernel_test(
        "sys::fork::spawn::fd_owner_tests::canonical_guest_and_explicit_private_receipts_survive_actual_spawn",
    ) {
        return;
    }
    fdtab::install_storage_registrar().unwrap();
    let directory = std::env::temp_dir().join(format!("aim-fork-owner-{}", std::process::id()));
    std::fs::create_dir(&directory).unwrap();
    let data = directory.join("data");
    std::fs::write(&data, b"actual bytes").unwrap();
    let guest = File::open(&data).unwrap();
    fdtab::publish_guest(guest.as_raw_fd()).unwrap();
    let unrelated =
        aim_storage::private_fd::PrivateFile::allocate(|| File::open("/dev/null")).unwrap();
    let unrelated_fd = unrelated.as_raw_fd();
    let raw = unsafe { libc::fcntl(guest.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 11000) };
    assert!(raw >= 11000);
    let high = unsafe { std::os::fd::OwnedFd::from_raw_fd(raw) };
    crate::sys::fd_visibility::hide(raw).unwrap();
    fdtab::keep_hidden(raw);
    let event = crate::sys::event::eventfd2([3, 0, 0, 0, 0, 0]) as i32;
    assert!(event >= 0);
    let timer = crate::sys::event::timerfd_create([1, 0, 0, 0, 0, 0]) as i32;
    assert!(timer >= 0);
    let (_vfs, view) = crate::vfs::test_view();
    let watch_host = view.join("data/watch");
    std::fs::write(&watch_host, b"watched").unwrap();
    std::fs::write(
        directory.join("watch-location"),
        watch_host.to_str().unwrap(),
    )
    .unwrap();
    let ino = crate::sys::inotify::inotify_init1([0, 0, 0, 0, 0, 0]) as i32;
    assert!(ino >= 0);
    let watch = CString::new("/data/watch").unwrap();
    assert!(
        crate::sys::inotify::inotify_add_watch([ino as u64, watch.as_ptr() as u64, 2, 0, 0, 0])
            >= 0
    );
    crate::sys::sync_file::init();
    let (fence, producer) = aim_sync_file::pair().unwrap();
    let fence = aim_sync_file::give_to_guest(fence).unwrap();
    let retired = aim_sync_file::inherited()[0];
    let mut writer = Writer::default();
    let guard = fdtab::lifecycle();
    let files = fdtab::fork_guest_snapshot().unwrap();
    // A producer publishes after the transfer list is frozen. The
    // child cannot restore a slot that posix_spawn never received.
    let late = File::open("/dev/null").unwrap();
    fdtab::publish_guest(late.as_raw_fd()).unwrap();
    fdtab::fork_save_slots(&mut writer, &files.slots);
    fdtab::withdraw_guest(late.as_raw_fd()).unwrap();
    drop(late);
    crate::sys::sync_file::fork_save(&mut writer);
    writer.seq(files.flags.iter(), |w, (fd, cloexec, status)| {
        w.i32(*fd);
        w.bool(*cloexec);
        w.i32(*status)
    });
    let private = writer.take_private().unwrap();
    let explicit = fdtab::hold_fork_private(high.as_fd()).unwrap();
    let stdout =
        fdtab::hold_fork_private(unsafe { std::os::fd::BorrowedFd::borrow_raw(1) }).unwrap();
    let stderr =
        fdtab::hold_fork_private(unsafe { std::os::fd::BorrowedFd::borrow_raw(2) }).unwrap();
    let mut transfers = Vec::new();
    for owner in files
        .owners
        .iter()
        .chain(private.iter())
        .chain([&explicit, &stdout, &stderr])
    {
        transfers.push((owner.source().as_raw_fd(), owner.target()));
    }
    let reservation = reservation_text(&files.queues, &files.flags, &transfers, &[]).unwrap();
    drop(guard);
    let blob = directory.join("state");
    File::create(&blob)
        .unwrap()
        .write_all(&writer.into_bytes())
        .unwrap();
    let marker = format!(
        "FORK_FD_OWNER={}|{}|{}|{}|{}|{}|{}|{}|{}|{}",
        guest.as_raw_fd(),
        raw,
        unrelated_fd,
        event,
        timer,
        reservation.to_str().unwrap(),
        blob.display(),
        ino,
        fence,
        retired
    );
    let executable =
        CString::new(std::env::current_exe().unwrap().as_os_str().as_bytes()).unwrap();
    let arguments = [
        executable.clone(),
        CString::new("--exact").unwrap(),
        CString::new(CHILD).unwrap(),
        CString::new("--ignored").unwrap(),
        CString::new("--nocapture").unwrap(),
        CString::new("--skip").unwrap(),
        CString::new(marker).unwrap(),
    ];
    let mut argv = arguments.iter().map(|arg| arg.as_ptr()).collect::<Vec<_>>();
    argv.push(std::ptr::null());
    let port = new_port().unwrap();
    let pid = spawn_program(&executable, &argv, &transfers, port).unwrap();
    struct Child(Option<i32>);
    impl Drop for Child {
        fn drop(&mut self) {
            if let Some(pid) = self.0 {
                unsafe {
                    libc::kill(pid, libc::SIGKILL);
                    libc::waitpid(pid, std::ptr::null_mut(), 0);
                }
            }
        }
    }
    let mut child = Child(Some(pid));
    let mut status = 0;
    assert_eq!(unsafe { libc::waitpid(pid, &mut status, 0) }, pid);
    child.0 = None;
    assert!(libc::WIFEXITED(status));
    assert_eq!(libc::WEXITSTATUS(status), 0);
    assert_eq!(
        std::fs::read(directory.join("child-verified")).unwrap(),
        b"FORK_FD_OWNER_CHILD_EXECUTED"
    );
    unsafe {
        mach_port_deallocate(task(), port);
        mach_port_mod_refs(task(), port, MACH_PORT_RIGHT_RECEIVE, -1);
    }
    assert_eq!(
        crate::sys::fs::close([guest.as_raw_fd() as u64, 0, 0, 0, 0, 0]),
        0
    );
    std::mem::forget(guest);
    assert_eq!(crate::sys::fs::close([event as u64, 0, 0, 0, 0, 0]), 0);
    assert_eq!(crate::sys::fs::close([timer as u64, 0, 0, 0, 0, 0]), 0);
    assert_eq!(crate::sys::fs::close([ino as u64, 0, 0, 0, 0, 0]), 0);
    assert_eq!(crate::sys::fs::close([fence as u64, 0, 0, 0, 0, 0]), 0);
    drop(producer);
    drop(high);
    fdtab::unhide(raw);
    crate::sys::fd_visibility::private_closed(raw);
    std::fs::remove_dir_all(directory).unwrap();
}
#[test]
#[ignore = "actual subprocess of private_vfork_writer_keeps_parent_blocked_until_exec_or_exit"]
fn vfork_receipt_child() {
    let marker = std::env::args()
        .find(|arg| arg.starts_with("VFORK_OWNER="))
        .unwrap();
    let fields = marker
        .strip_prefix("VFORK_OWNER=")
        .unwrap()
        .split('|')
        .collect::<Vec<_>>();
    assert_eq!(fields.len(), 7);
    let rd = fields[0].parse::<i32>().unwrap();
    let wr = fields[1].parse::<i32>().unwrap();
    let ready = fields[2].parse::<i32>().unwrap();
    let command = fields[3].parse::<i32>().unwrap();
    reserve_fds(fields[4]).unwrap();
    fdtab::close_fork_private(rd).unwrap();
    assert_eq!(
        unsafe { libc::fcntl(wr, libc::F_GETFD) } & libc::FD_CLOEXEC,
        libc::FD_CLOEXEC
    );
    assert_eq!(unsafe { libc::write(ready, b"r".as_ptr().cast(), 1) }, 1);
    let mut byte = 0u8;
    assert_eq!(
        unsafe { libc::read(command, (&mut byte as *mut u8).cast(), 1) },
        1
    );
    std::fs::write(fields[6], b"VFORK_OWNER_CHILD_EXECUTED").unwrap();
    if fields[5] == "exec" {
        use std::os::unix::process::CommandExt;
        let error = std::process::Command::new("/usr/bin/true").exec();
        panic!("actual vfork writer exec failed: {error}");
    }
    assert_eq!(fields[5], "exit");
}
#[test]
fn private_vfork_writer_keeps_parent_blocked_until_exec_or_exit() {
    if fdtab::isolated_kernel_test(
        "sys::fork::spawn::fd_owner_tests::private_vfork_writer_keeps_parent_blocked_until_exec_or_exit",
    ) {
        return;
    }
    fdtab::install_storage_registrar().unwrap();
    fn pipe() -> [std::os::fd::OwnedFd; 2] {
        let mut fds = [0; 2];
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        unsafe {
            [
                std::os::fd::OwnedFd::from_raw_fd(fds[0]),
                std::os::fd::OwnedFd::from_raw_fd(fds[1]),
            ]
        }
    }
    for mode in ["exec", "exit"] {
        let done = pipe();
        let ready = pipe();
        let command = pipe();
        let mut writer = Writer::default();
        save_vfork(
            &mut writer,
            Some((done[0].as_raw_fd(), done[1].as_raw_fd())),
        );
        writer.retain_private(ready[1].as_raw_fd());
        writer.retain_private(command[0].as_raw_fd());
        writer.retain_private(2);
        let owners = writer.take_private().unwrap();
        let transfers = owners
            .iter()
            .map(|owner| (owner.source().as_raw_fd(), owner.target()))
            .collect::<Vec<_>>();
        let spec = reservation_text(&[], &[], &transfers, &[]).unwrap();
        let completion =
            std::env::temp_dir().join(format!("aim-vfork-owner-{}-{mode}", std::process::id()));
        let marker = format!(
            "VFORK_OWNER={}|{}|{}|{}|{}|{mode}|{}",
            done[0].as_raw_fd(),
            done[1].as_raw_fd(),
            ready[1].as_raw_fd(),
            command[0].as_raw_fd(),
            spec.to_str().unwrap(),
            completion.display()
        );
        let exe =
            CString::new(std::env::current_exe().unwrap().as_os_str().as_bytes()).unwrap();
        let args = [
            exe.clone(),
            CString::new("--exact").unwrap(),
            CString::new("sys::fork::spawn::fd_owner_tests::vfork_receipt_child").unwrap(),
            CString::new("--ignored").unwrap(),
            CString::new("--nocapture").unwrap(),
            CString::new("--skip").unwrap(),
            CString::new(marker).unwrap(),
        ];
        let mut argv = args.iter().map(|arg| arg.as_ptr()).collect::<Vec<_>>();
        argv.push(std::ptr::null());
        let port = new_port().unwrap();
        let pid = spawn_program(&exe, &argv, &transfers, port).unwrap();
        struct Child(Option<i32>);
        impl Drop for Child {
            fn drop(&mut self) {
                if let Some(pid) = self.0 {
                    unsafe {
                        libc::kill(pid, libc::SIGKILL);
                        libc::waitpid(pid, std::ptr::null_mut(), 0);
                    }
                }
            }
        }
        let mut child = Child(Some(pid));
        drop(owners);
        let [done_reader, done_writer] = done;
        drop(done_writer);
        let mut event = libc::pollfd {
            fd: ready[0].as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        assert_eq!(unsafe { libc::poll(&mut event, 1, 2000) }, 1);
        let mut byte = 0u8;
        assert_eq!(
            unsafe { libc::read(ready[0].as_raw_fd(), (&mut byte as *mut u8).cast(), 1) },
            1
        );
        event.fd = done_reader.as_raw_fd();
        event.revents = 0;
        assert_eq!(
            unsafe { libc::poll(&mut event, 1, 0) },
            0,
            "parent resumed before child exec/exit"
        );
        assert_eq!(
            unsafe { libc::write(command[1].as_raw_fd(), b"go".as_ptr().cast(), 1) },
            1
        );
        assert_eq!(unsafe { libc::poll(&mut event, 1, 2000) }, 1);
        assert_eq!(
            unsafe { libc::read(done_reader.as_raw_fd(), (&mut byte as *mut u8).cast(), 1) },
            0
        );
        let mut status = 0;
        assert_eq!(unsafe { libc::waitpid(pid, &mut status, 0) }, pid);
        child.0 = None;
        assert!(libc::WIFEXITED(status));
        assert_eq!(libc::WEXITSTATUS(status), 0);
        assert_eq!(
            std::fs::read(&completion).unwrap(),
            b"VFORK_OWNER_CHILD_EXECUTED"
        );
        std::fs::remove_file(completion).unwrap();
        unsafe {
            mach_port_deallocate(task(), port);
            mach_port_mod_refs(task(), port, MACH_PORT_RIGHT_RECEIVE, -1);
        }
    }
}
