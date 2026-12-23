use super::*;
use std::{
    io::Write,
    process::{Command, Stdio},
};
struct Child(std::process::Child);
impl Drop for Child {
    fn drop(&mut self) {
        if self.0.try_wait().ok().flatten().is_none() {
            let _ = self.0.kill();
        }
        let _ = self.0.wait();
    }
}
fn sleeper() -> Child {
    Child(Command::new("/bin/sleep").arg("60").spawn().unwrap())
}
fn test_table(init: ProcessIdentity) -> PathBuf {
    std::env::temp_dir().join(format!(
        "aim-pidns-test-{}-{}-{}",
        init.host_pid, init.start_seconds, init.start_microseconds
    ))
}
#[test]
fn watcher_tears_down_only_its_namespace_after_sigkill() {
    struct Owner(std::sync::Arc<std::sync::atomic::AtomicBool>);
    impl Drop for Owner {
        fn drop(&mut self) {
            self.0.store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }
    let retired = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let owner = Owner(retired.clone());
    let mut init = sleeper();
    let mut member = sleeper();
    let mut outside = sleeper();
    let identity = ProcessIdentity::running(init.0.id() as i32).unwrap();
    let table = test_table(identity);
    let watched = table.clone();
    let (tx, rx) = std::sync::mpsc::channel();
    let watcher = std::thread::spawn(move || {
        watch_table(&watched, identity, || {
            tx.send(()).unwrap();
            Ok(owner)
        })
    });
    rx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(!retired.load(std::sync::atomic::Ordering::SeqCst));
    aim_storage::process_identity::publish(&table, member.0.id() as i32, "uid\t1000\n")
        .unwrap();
    init.0.kill().unwrap();
    init.0.wait().unwrap();
    watcher.join().unwrap().unwrap();
    assert!(retired.load(std::sync::atomic::Ordering::SeqCst));
    assert!(!table.exists());
    use std::os::unix::process::ExitStatusExt;
    assert_eq!(member.0.wait().unwrap().signal(), Some(libc::SIGKILL));
    assert!(outside.0.try_wait().unwrap().is_none());
}
/// A native init's members die with it even when it is SIGKILLed, as
/// those of a Linux pid namespace whose init exits (#2763).
#[test]
fn init_watcher_kills_an_existing_namespace_after_sigkill() {
    let mut init = sleeper();
    let mut member = sleeper();
    let mut outside = sleeper();
    let identity = ProcessIdentity::running(init.0.id() as i32).unwrap();
    let table = test_table(identity);
    std::fs::create_dir(&table).unwrap();
    for process in [&init, &member] {
        std::fs::write(table.join(process.0.id().to_string()), "member").unwrap();
    }
    let watched = table.clone();
    let (tx, rx) = std::sync::mpsc::channel();
    let watcher = std::thread::spawn(move || {
        watch_existing_table(&watched, identity, || {
            tx.send(()).unwrap();
            Ok(())
        })
    });
    rx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(member.0.try_wait().unwrap().is_none());
    let lock = std::fs::File::open(table.join(WATCHER)).unwrap();
    assert_ne!(
        unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
        0
    );
    init.0.kill().unwrap();
    init.0.wait().unwrap();
    aim_storage::process_namespace::wait_for_watcher(&table).unwrap();
    use std::os::unix::process::ExitStatusExt;
    assert_eq!(
        member.0.try_wait().unwrap().and_then(|s| s.signal()),
        Some(libc::SIGKILL)
    );
    watcher.join().unwrap().unwrap();
    assert!(outside.0.try_wait().unwrap().is_none());
    std::fs::remove_dir_all(table).unwrap();
}
/// The watcher kills the members of the table its init ran with, even
/// once a later boot renamed it away and made a new table at its path,
/// and leaves the new table and its processes alone.
#[test]
fn init_watcher_kills_only_its_own_table_after_a_new_one_replaces_it() {
    let mut init = sleeper();
    let mut member = sleeper();
    let mut newcomer = sleeper();
    let identity = ProcessIdentity::running(init.0.id() as i32).unwrap();
    let table = test_table(identity);
    std::fs::create_dir(&table).unwrap();
    for process in [&init, &member] {
        std::fs::write(table.join(process.0.id().to_string()), "member").unwrap();
    }
    let watched = table.clone();
    let (tx, rx) = std::sync::mpsc::channel();
    let watcher = std::thread::spawn(move || {
        watch_existing_table(&watched, identity, || {
            tx.send(()).unwrap();
            Ok(())
        })
    });
    rx.recv_timeout(Duration::from_secs(5)).unwrap();
    let swept = table.with_extension("swept");
    std::fs::rename(&table, &swept).unwrap();
    std::fs::create_dir(&table).unwrap();
    std::fs::write(table.join(newcomer.0.id().to_string()), "member").unwrap();
    init.0.kill().unwrap();
    init.0.wait().unwrap();
    watcher.join().unwrap().unwrap();
    use std::os::unix::process::ExitStatusExt;
    assert_eq!(member.0.wait().unwrap().signal(), Some(libc::SIGKILL));
    assert!(newcomer.0.try_wait().unwrap().is_none());
    assert!(table.join(newcomer.0.id().to_string()).exists());
    std::fs::remove_dir_all(table).unwrap();
    std::fs::remove_dir_all(swept).unwrap();
}
#[test]
fn watcher_rejects_a_reused_pid_before_creating_a_table() {
    let init = sleeper();
    let mut identity = ProcessIdentity::running(init.0.id() as i32).unwrap();
    let table = test_table(identity);
    identity.start_seconds -= 1;
    let error = watch_table::<()>(&table, identity, || panic!("not ready")).unwrap_err();
    assert_eq!(error.raw_os_error(), Some(libc::ESRCH));
    assert!(!table.exists());
}
#[test]
fn watcher_does_not_remove_a_replacement_table() {
    let mut init = sleeper();
    let identity = ProcessIdentity::running(init.0.id() as i32).unwrap();
    let table = test_table(identity);
    let watched = table.clone();
    let (tx, rx) = std::sync::mpsc::channel();
    let watcher = std::thread::spawn(move || {
        watch_table(&watched, identity, || {
            tx.send(()).unwrap();
            Ok(())
        })
    });
    rx.recv_timeout(Duration::from_secs(5)).unwrap();
    let old = table.with_extension("old");
    std::fs::rename(&table, &old).unwrap();
    std::fs::create_dir(&table).unwrap();
    std::fs::write(table.join("replacement"), "keep").unwrap();
    init.0.kill().unwrap();
    init.0.wait().unwrap();
    watcher.join().unwrap().unwrap();
    assert_eq!(std::fs::read(table.join("replacement")).unwrap(), b"keep");
    std::fs::remove_dir_all(table).unwrap();
    std::fs::remove_dir_all(old).unwrap();
}
#[test]
fn watcher_removes_a_table_if_readiness_fails() {
    let init = sleeper();
    let identity = ProcessIdentity::running(init.0.id() as i32).unwrap();
    let table = test_table(identity);
    let error = watch_table::<()>(&table, identity, || {
        Err(io::Error::from_raw_os_error(libc::EPIPE))
    })
    .unwrap_err();
    assert_eq!(error.raw_os_error(), Some(libc::EPIPE));
    assert!(!table.exists());
}
#[test]
fn sweeping_retains_a_watchers_table_until_its_lock_is_released() {
    let mut init = sleeper();
    let identity = ProcessIdentity::running(init.0.id() as i32).unwrap();
    let root = test_table(identity);
    let table = root.join(format!("{PRIVATE}{}", identity.host_pid));
    std::fs::create_dir_all(&table).unwrap();
    let holder = std::fs::File::create(table.join(WATCHER)).unwrap();
    assert_eq!(unsafe { libc::flock(holder.as_raw_fd(), libc::LOCK_EX) }, 0);
    init.0.kill().unwrap();
    init.0.wait().unwrap();
    sweep_tables(&root).unwrap();
    assert!(table.exists());
    drop(holder);
    // A concurrent subprocess test can briefly inherit the descriptor
    // between fork and exec, before close-on-exec releases its copy.
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while table.exists() && std::time::Instant::now() < deadline {
        sweep_tables(&root).unwrap();
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(!table.exists());
    std::fs::remove_dir(root).unwrap();
}
#[test]
#[ignore = "subprocess helper exercised by registered_init_maps_actual_process_without_touching_host_pid_one"]
fn child_mapping_probe() {
    let mut table = String::new();
    std::io::stdin().read_line(&mut table).unwrap();
    super::super::cred::init(
        super::super::cred::Identity::default(),
        Some(std::path::PathBuf::from(table.trim())),
    );
    let table = std::path::PathBuf::from(table.trim());
    let input = std::fs::read_to_string(table.join("test-paths")).unwrap();
    let mut paths = input.lines();
    crate::vfs::init(
        std::path::Path::new(paths.next().unwrap()),
        Some(std::path::Path::new(paths.next().unwrap())),
    )
    .unwrap();
    assert_eq!(
        host_pid(1).unwrap(),
        init_registration().unwrap().unwrap().process.host_pid
    );
    assert_ne!(host_pid(1).unwrap(), 1);
    let host = host_pid(1).unwrap();
    assert!(init_signal_allowed(host, 0).unwrap());
    assert!(init_signal_allowed(host, 15).unwrap());
    assert!(!init_signal_allowed(host, 9).unwrap());
    assert!(!init_signal_allowed(host, 19).unwrap());
    // Dropped, as Linux drops a signal init does not handle: the send
    // succeeds.
    assert_eq!(super::super::signal::kill([1, 9, 0, 0, 0, 0]), 0);
    assert_eq!(super::super::signal::kill([1, 0, 0, 0, 0, 0]), 0);
    let header = [0x20080522u32, 1];
    let mut capabilities = [0u32; 6];
    assert_eq!(
        super::super::cred::capget([
            header.as_ptr() as u64,
            capabilities.as_mut_ptr() as u64,
            0,
            0,
            0,
            0
        ]),
        0
    );
    let mut queue = [0u8; 128];
    let info =
        super::super::sigframe::Siginfo::from_sender(15, -1, unsafe { libc::getpid() }, 0);
    unsafe { info.write(queue.as_mut_ptr() as u64) }.unwrap();
    assert_eq!(
        super::super::signal::rt_sigqueueinfo([1, 15, queue.as_ptr() as u64, 0, 0, 0]),
        -(crate::errno::EOPNOTSUPP as i64)
    );
    let mut status = 0i32;
    assert_eq!(
        super::super::wait::wait4([1, (&mut status as *mut i32) as u64, 1, 0, 0, 0]),
        -(libc::ECHILD as i64)
    );
    assert_eq!(
        super::super::pstate::getpgid([1, 0, 0, 0, 0, 0]),
        id_in_ns(unsafe { libc::getpgid(host) }) as i64
    );
    assert_eq!(
        super::super::pstate::getsid([1, 0, 0, 0, 0, 0]),
        id_in_ns(unsafe { libc::getsid(host) }) as i64
    );
    assert_eq!(
        super::super::cred::getpriority([0, 1, 0, 0, 0, 0]),
        20 - unsafe { libc::getpriority(libc::PRIO_PROCESS, host as u32) } as i64
    );
    assert_eq!(guest_pid(host_pid(1).unwrap()).unwrap(), 1);
    assert_eq!(syscall_pid(unsafe { libc::getpid() }).unwrap(), unsafe {
        libc::getpid()
    });
    assert!(
        !contains(1),
        "Darwin PID1 must not become a host-roster member"
    );
    let path = std::ffi::CString::new("/proc/1/mountinfo").unwrap();
    let fd = super::super::fs::openat([
        crate::vfs::LINUX_AT_FDCWD as u64,
        path.as_ptr() as u64,
        0,
        0,
        0,
        0,
    ]);
    assert!(fd >= 0, "mountinfoopen {fd}");
    let mut buffer = [0u8; 8192];
    let read = super::super::fs::read([
        fd as u64,
        buffer.as_mut_ptr() as u64,
        buffer.len() as u64,
        0,
        0,
        0,
    ]);
    assert!(read > 0);
    assert!(String::from_utf8_lossy(&buffer[..read as usize]).contains("/actual-init-mount"));
    assert_eq!(super::super::fs::close([fd as u64, 0, 0, 0, 0, 0]), 0);
    assert_eq!(super::super::process::getppid(), 1);
}
#[test]
fn registered_init_maps_actual_process_without_touching_host_pid_one() {
    let root = aim_paths::scratch_dir("aim-init-map");
    let actual =
        aim_storage::process_namespace::ProcessIdentity::running(unsafe { libc::getpid() })
            .unwrap();
    aim_storage::process_namespace::InitRegistration::register(
        &root,
        actual,
        "actual-mount-owner",
    )
    .unwrap();
    aim_storage::process_namespace::register_mount_namespace(
        &root,
        actual,
        "actual-mount-owner",
    )
    .unwrap();
    let runtime = root
        .parent()
        .unwrap()
        .join(format!("runtime-init-map-{}", std::process::id()));
    std::fs::create_dir_all(&runtime).unwrap();
    let image = runtime.join("image");
    std::fs::create_dir(&image).unwrap();
    let mount = runtime.join("actual-mount");
    std::fs::create_dir(&mount).unwrap();
    let map = runtime.join("path-map");
    let text = format!(
        "root\t/\t{}\nrw\t/data\t{}\n",
        image.display(),
        runtime.display()
    );
    std::fs::write(&map, &text).unwrap();
    let owner =
        aim_storage::mount_namespace::Namespace::open(&runtime, "actual-mount-owner").unwrap();
    owner.initialize(&text).unwrap();
    owner
        .append(&format!(
            "rw\t/actual-init-mount\t{}\ttmpfs\ttmpfs\n",
            mount.display()
        ))
        .unwrap();
    std::fs::write(
        root.join(actual.host_pid.to_string()),
        b"actual-host-roster",
    )
    .unwrap();
    std::fs::write(
        root.join("test-paths"),
        format!("{}\n{}\n", image.display(), map.display()),
    )
    .unwrap();
    aim_storage::process_namespace::register_init_signals(&root, actual, 1u64 << (15 - 1))
        .unwrap();
    aim_storage::process_namespace::InitRegistration::read(&root)
        .unwrap()
        .activate_pid_mapping(&root)
        .unwrap();
    let mut child = Child(
        Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "sys::pidns::registration_tests::child_mapping_probe",
                "--ignored",
                "--nocapture",
            ])
            .stdin(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let child_identity =
        aim_storage::process_namespace::ProcessIdentity::running(child.0.id() as i32).unwrap();
    aim_storage::process_namespace::register_mount_namespace(
        &root,
        child_identity,
        "actual-mount-owner",
    )
    .unwrap();
    writeln!(child.0.stdin.take().unwrap(), "{}", root.display()).unwrap();
    assert!(child.0.wait().unwrap().success());
    std::fs::remove_dir_all(root).unwrap();
    std::fs::remove_dir_all(runtime).unwrap();
}
