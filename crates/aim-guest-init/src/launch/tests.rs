use super::*;

#[test]
fn owned_mount_receipts_retire_on_exit_error_and_shutdown() {
    for mode in [
        "exit",
        "signal",
        "echild",
        "drop",
        "reused",
        "foreign",
        "malformed",
    ] {
        let directory = aim_paths::scratch_dir("aim-mount-retire");
        fs::create_dir(directory.join("image")).unwrap();
        let layout = Layout::new(
            directory.join("image"),
            directory.join("data"),
            Some(directory.join("run")),
        );
        let table = layout.identity_dir().join("by-pid");
        fs::create_dir_all(&table).unwrap();
        let log = fs::File::create(directory.join("log")).unwrap();
        let linux_run = LinuxRun {
            binary: "/unused/linux-run".into(),
            image: layout.image.clone(),
            path_map_file: layout.path_map_file(),
            binder: None,
            gpu: None,
            vulkan: None,
            display: None,
            trace: false,
            options: LinuxRunOptions::default(),
        };
        let mut launcher = HostLauncher::new(linux_run, layout);
        let pid = spawn(&["/usr/bin/true".into()], &[], &[], log.as_raw_fd(), true).unwrap();
        launcher.children.insert(pid);
        let process =
            aim_storage::process_namespace::ProcessIdentity::running(pid as i32).unwrap();
        launcher.mount_children.insert(pid, process);
        aim_storage::process_namespace::register_mount_namespace(&table, process, "owned")
            .unwrap();

        match mode {
            "reused" | "foreign" => super::mount_fixture::overwrite(
                &table,
                process.host_pid,
                format!(
                    "AIMPROCNS1\t{}\t{}\t{}\treplacement\n",
                    process.host_pid + i32::from(mode == "foreign"),
                    process.start_seconds + u64::from(mode == "reused"),
                    process.start_microseconds,
                ),
            )
            .unwrap(),
            "malformed" => {
                super::mount_fixture::overwrite(&table, process.host_pid, b"damaged").unwrap()
            }
            _ => {}
        }
        let before = super::mount_fixture::snapshot(&table, process.host_pid).unwrap();
        if mode == "drop" {
            drop(launcher);
        } else {
            assert_eq!(
                unsafe {
                    libc::kill(
                        pid as i32,
                        if mode == "signal" {
                            libc::SIGKILL
                        } else {
                            libc::SIGCONT
                        },
                    )
                },
                0
            );
            if mode == "echild" {
                assert_eq!(
                    unsafe { libc::waitpid(pid as i32, std::ptr::null_mut(), 0) },
                    pid as i32
                );
                assert!(launcher.reap().is_empty());
            } else {
                let exits = launcher.reap_all().unwrap();
                assert_eq!(exits.len(), 1);
                assert_eq!(
                    exits[0].1,
                    if mode == "signal" {
                        Exit::Signal(libc::SIGKILL)
                    } else {
                        Exit::Code(0)
                    }
                );
            }
            assert!(launcher.children.is_empty());
            assert!(launcher.mount_children.is_empty());
        }
        if matches!(mode, "reused" | "foreign" | "malformed") {
            assert_eq!(
                super::mount_fixture::snapshot(&table, process.host_pid).unwrap(),
                before,
                "{mode}"
            );
        } else {
            assert!(
                aim_storage::process_namespace::mount_registrations(&table)
                    .unwrap()
                    .is_empty(),
                "{mode}"
            );
        }
        fs::remove_dir_all(directory).unwrap();
    }
}

#[test]
fn host_reap_all_waits_for_every_owned_child() {
    let directory =
        std::env::temp_dir().join(format!("aim-host-reap-all-{}", std::process::id()));
    fs::create_dir_all(directory.join("image")).unwrap();
    let layout = Layout::new(
        directory.join("image"),
        directory.join("data"),
        Some(directory.join("run")),
    );
    let linux_run = LinuxRun {
        binary: "/unused/linux-run".into(),
        image: layout.image.clone(),
        path_map_file: layout.path_map_file(),
        binder: None,
        gpu: None,
        vulkan: None,
        display: None,
        trace: false,
        options: LinuxRunOptions::default(),
    };
    let mut launcher = HostLauncher::new(linux_run, layout);
    // SAFETY: the child touches no shared Rust state and waits for the
    // launcher's shutdown signal.
    let pid = unsafe { libc::fork() };
    assert!(pid >= 0);
    if pid == 0 {
        unsafe {
            libc::setpgid(0, 0);
            loop {
                libc::pause();
            }
        }
    }
    // Both sides set the group, so the kill below never precedes it.
    unsafe {
        libc::setpgid(pid, pid);
    }
    launcher.children.insert(pid as u32);
    launcher.kill_group(pid as u32, libc::SIGKILL);
    let exits = launcher.reap_all().unwrap();
    assert_eq!(exits.len(), 1);
    assert_eq!(exits[0].0, pid as u32);
    assert!(matches!(exits[0].1, Exit::Signal(libc::SIGKILL)));
    assert_eq!(
        unsafe { libc::waitpid(pid, std::ptr::null_mut(), libc::WNOHANG) },
        -1,
        "owned child must already be reaped"
    );
    fs::remove_dir_all(directory).unwrap();
}

/// A service's SIGTERM reaches it even when init's thread has it
/// blocked, as a launcher's inherited mask would (#2704).
#[test]
fn a_service_starts_with_no_signal_blocked() {
    let log = fs::File::open("/dev/null").unwrap();
    let mut term: libc::sigset_t = 0;
    let mut old: libc::sigset_t = 0;
    // SAFETY: masks of this test's own thread, restored below.
    unsafe {
        libc::sigemptyset(&mut term);
        libc::sigaddset(&mut term, libc::SIGTERM);
        libc::pthread_sigmask(libc::SIG_BLOCK, &term, &mut old);
    }
    let spawned = spawn(
        &["/bin/sleep".into(), "60".into()],
        &[],
        &[],
        log.as_raw_fd(),
        false,
    );
    // SAFETY: as above.
    unsafe { libc::pthread_sigmask(libc::SIG_SETMASK, &old, std::ptr::null_mut()) };
    let pid = spawned.unwrap() as i32;
    let mut status = 0;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    // SAFETY: signalling and reaping the child this test started.
    unsafe {
        libc::kill(pid, libc::SIGTERM);
        while libc::waitpid(pid, &mut status, libc::WNOHANG) == 0 {
            if std::time::Instant::now() > deadline {
                libc::kill(pid, libc::SIGKILL);
                libc::waitpid(pid, &mut status, 0);
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }
    assert!(libc::WIFSIGNALED(status));
    assert_eq!(libc::WTERMSIG(status), libc::SIGTERM);
}

/// A service takes SIGPIPE's default action, which init's children
/// have, not this process's ignored one (the Rust runtime's).
#[test]
fn a_service_starts_with_the_default_sigpipe() {
    let log = fs::File::open("/dev/null").unwrap();
    let pid = spawn(
        &[
            "/bin/sh".into(),
            "-c".into(),
            "kill -PIPE $$; exit 3".into(),
        ],
        &[],
        &[],
        log.as_raw_fd(),
        false,
    )
    .unwrap() as i32;
    let mut status = 0;
    // SAFETY: reaping the child this test started.
    assert_eq!(unsafe { libc::waitpid(pid, &mut status, 0) }, pid);
    assert!(libc::WIFSIGNALED(status));
    assert_eq!(libc::WTERMSIG(status), libc::SIGPIPE);
}

#[test]
fn host_nonblocking_reap_retires_an_already_reaped_owner() {
    let directory =
        std::env::temp_dir().join(format!("aim-host-reap-echild-{}", std::process::id()));
    fs::create_dir_all(directory.join("image")).unwrap();
    let layout = Layout::new(
        directory.join("image"),
        directory.join("data"),
        Some(directory.join("run")),
    );
    let linux_run = LinuxRun {
        binary: "/unused/linux-run".into(),
        image: layout.image.clone(),
        path_map_file: layout.path_map_file(),
        binder: None,
        gpu: None,
        vulkan: None,
        display: None,
        trace: false,
        options: LinuxRunOptions::default(),
    };
    let mut launcher = HostLauncher::new(linux_run, layout);
    // SAFETY: the child exits immediately without touching shared state.
    let pid = unsafe { libc::fork() };
    assert!(pid >= 0);
    if pid == 0 {
        unsafe { libc::_exit(0) }
    }
    assert_eq!(unsafe { libc::waitpid(pid, std::ptr::null_mut(), 0) }, pid);
    launcher.children.insert(pid as u32);
    assert!(launcher.reap().is_empty());
    assert!(
        launcher.children.is_empty(),
        "ECHILD must retire the launcher's stale ownership record"
    );
    fs::remove_dir_all(directory).unwrap();
}

#[test]
fn host_reap_all_retires_an_already_reaped_owner() {
    let directory =
        std::env::temp_dir().join(format!("aim-host-reap-all-echild-{}", std::process::id()));
    fs::create_dir_all(directory.join("image")).unwrap();
    let layout = Layout::new(
        directory.join("image"),
        directory.join("data"),
        Some(directory.join("run")),
    );
    let linux_run = LinuxRun {
        binary: "/unused/linux-run".into(),
        image: layout.image.clone(),
        path_map_file: layout.path_map_file(),
        binder: None,
        gpu: None,
        vulkan: None,
        display: None,
        trace: false,
        options: LinuxRunOptions::default(),
    };
    let mut launcher = HostLauncher::new(linux_run, layout);
    // SAFETY: the child exits immediately without touching shared state.
    let pid = unsafe { libc::fork() };
    assert!(pid >= 0);
    if pid == 0 {
        unsafe { libc::_exit(0) }
    }
    assert_eq!(unsafe { libc::waitpid(pid, std::ptr::null_mut(), 0) }, pid);
    launcher.children.insert(pid as u32);
    assert!(launcher.reap_all().unwrap().is_empty());
    assert!(
        launcher.children.is_empty(),
        "ECHILD must retire stale ownership before launcher Drop can signal it"
    );
    fs::remove_dir_all(directory).unwrap();
}

#[test]
fn posix_child_stays_stopped_until_native_identity_is_published() {
    let directory = aim_paths::scratch_dir("aim-posix-launch");
    let marker = directory.join("child-ran");
    let log = fs::File::create(directory.join("log")).unwrap();
    let pid = spawn(
        &["/usr/bin/touch".into(), marker.display().to_string()],
        &[],
        &[],
        log.as_raw_fd(),
        true,
    )
    .unwrap();
    struct Child(i32);
    impl Drop for Child {
        fn drop(&mut self) {
            unsafe {
                libc::kill(self.0, libc::SIGKILL);
                libc::waitpid(self.0, std::ptr::null_mut(), 0);
            }
        }
    }
    let child = Child(pid as i32);
    let process = aim_storage::process_namespace::ProcessIdentity::running(child.0).unwrap();
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of_val(&info) as i32;
    assert_eq!(
        unsafe {
            libc::proc_pidinfo(
                child.0,
                libc::PROC_PIDTBSDINFO,
                1,
                (&mut info as *mut libc::proc_bsdinfo).cast(),
                size,
            )
        },
        size
    );
    assert_eq!(info.pbi_status, 4 /* XNU SSTOP */);
    assert!(!marker.exists());
    assert!(process.is_live());
    fs::write(
        directory.join("native-receipt"),
        format!(
            "{}:{}:{}",
            process.host_pid, process.start_seconds, process.start_microseconds
        ),
    )
    .unwrap();
    assert_eq!(unsafe { libc::kill(child.0, libc::SIGCONT) }, 0);
    let mut status = 0;
    assert_eq!(unsafe { libc::waitpid(child.0, &mut status, 0) }, child.0);
    assert!(libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0);
    assert!(marker.exists());
    std::mem::forget(child);
    fs::remove_dir_all(directory).unwrap();
}

#[test]
fn descriptor_names_follow_init() {
    assert_eq!(
        descriptor_env_name("ANDROID_SOCKET_", "ot-daemon"),
        "ANDROID_SOCKET_ot_daemon"
    );
    assert_eq!(
        descriptor_env_name("ANDROID_FILE_", "/dev/kmsg"),
        "ANDROID_FILE__dev_kmsg"
    );
}

#[test]
fn native_service_socket_has_allocator_inode_owner_separate_from_bound_path() {
    let dir = std::env::temp_dir().join(format!("gi-socket-owner-{}", std::process::id()));
    let sockets = dir.join("dev/socket");
    fs::create_dir_all(&sockets).unwrap();
    let spec = SocketSpec {
        name: "owned-listener".into(),
        socket_type: SocketType::Stream,
        passcred: false,
        listen: true,
        perm: 0o660,
        uid: 2000,
        gid: 3003,
        host_path: sockets.join("owned-listener"),
        env_name: "ANDROID_SOCKET_owned_listener".into(),
        fd: 3,
    };
    let (fd, _, receipt) = create_owned_socket(&spec, &dir).unwrap();
    let identity = aim_storage::socket_inode::identity(fd.as_raw_fd()).unwrap();
    assert_eq!(receipt.identity, identity);
    receipt.validate(fd.as_raw_fd()).unwrap();
    let owner = aim_storage::socket_inode::Table::lock(&dir, receipt)
        .unwrap()
        .read()
        .unwrap()
        .unwrap();
    assert_eq!((owner.uid, owner.gid, owner.mode), (0, 0, 0o777));
    let path_owner = crate::guest_inode::read(&spec.host_path).unwrap().unwrap();
    assert_eq!(
        (path_owner.uid, path_owner.gid, path_owner.mode),
        (Some(2000), Some(3003), Some(0o660))
    );
    drop(fd);
    fs::remove_dir_all(dir).unwrap();
}

/// A datagram socket (logd's `logdw`) holds what Linux's does, not
/// Darwin's 4 KiB.
#[test]
fn a_dgram_socket_gets_linux_buffers() {
    let dir = std::env::temp_dir().join(format!("gi-sock-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let spec = SocketSpec {
        name: "logdw".into(),
        socket_type: SocketType::Dgram,
        passcred: true,
        listen: false,
        perm: 0o222,
        uid: 0,
        gid: 0,
        host_path: dir.join("logdw"),
        env_name: "ANDROID_SOCKET_logdw".into(),
        fd: 3,
    };
    let (fd, _) = create_socket(&spec).unwrap();
    let mut v: libc::c_int = 0;
    let mut len = size_of::<libc::c_int>() as libc::socklen_t;
    // SAFETY: reading an int option of our socket into a local.
    unsafe {
        libc::getsockopt(
            fd.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_RCVBUF,
            (&mut v as *mut libc::c_int).cast(),
            &mut len,
        )
    };
    assert!(v >= 212_992, "{v}");
    let _ = fs::remove_dir_all(&dir);
}
