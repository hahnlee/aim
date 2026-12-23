//! Mount changes seen by other processes.

use super::super::fuse_mounts::{PRIVATE_MOUNTS, PROPAGATION_RULES};
use super::super::namespace::{NAMESPACE_VIEW, NamespaceView, refresh_namespace};
use super::super::setup::parse_map;
use super::*;

#[test]
fn journal_invalidation_survives_publisher_exit() {
    if crate::sys::fdtab::isolated_kernel_test(
        "vfs::tests::namespaces::journal_invalidation_survives_publisher_exit",
    ) {
        return;
    }
    let (_guard, _) = test_view();
    refresh_fuse_mounts().unwrap();
    let table = fuse_table().unwrap();
    let temporary = table.with_extension("test");
    std::fs::write(&temporary, "malformed").unwrap();
    let lock = fuse_table_lock().unwrap();
    let from = host_cstring(temporary).unwrap();
    let to = host_cstring(table).unwrap();
    let journal = &vfs().journal;
    // SAFETY: only a shared atomic increment and async-signal-safe
    // operations in the child. Exit immediately after replacing the file.
    let child = unsafe { libc::fork() };
    assert!(child >= 0);
    if child == 0 {
        journal.invalidate();
        unsafe { libc::_exit(libc::rename(from.as_ptr(), to.as_ptr())) };
    }
    let mut status = 0;
    assert_eq!(unsafe { libc::waitpid(child, &mut status, 0) }, child);
    drop(lock);
    assert_eq!(status, 0);
    assert_eq!(refresh_fuse_mounts(), Err(errno::EIO));
    replace_fuse_table(&fuse_table_lock().unwrap(), &[]).unwrap();
    refresh_fuse_mounts().unwrap();
}

#[test]
#[ignore = "real upstream mutation helper exercised by namespace_process_probe"]
fn namespace_upstream_probe() {
    use std::io::BufRead;
    let mut input = std::io::BufReader::new(std::io::stdin());
    let mut lines = Vec::new();
    for _ in 0..4 {
        let mut line = String::new();
        input.read_line(&mut line).unwrap();
        lines.push(line.trim_end().to_owned());
    }
    init(Path::new(&lines[0]), Some(Path::new(&lines[1]))).unwrap();
    load_own_mounts(&format!("namespace-owner\t{}\n", lines[2])).unwrap();
    add_mount(
        "/data/live-upstream-owner",
        PathBuf::from(&lines[3]),
        Area::Writable,
        "actual-upstream-child",
        "tmpfs",
    )
    .unwrap();
}

#[test]
#[ignore = "subprocess helper exercised by separate_process_mount_owner_preserves_shared_and_private_state"]
fn namespace_process_probe() {
    use std::io::BufRead;
    let mut input = std::io::BufReader::new(std::io::stdin());
    let mut lines = Vec::new();
    for _ in 0..4 {
        let mut line = String::new();
        input.read_line(&mut line).unwrap();
        lines.push(line.trim_end().to_owned());
    }
    init(Path::new(&lines[0]), Some(Path::new(&lines[1]))).unwrap();
    load_own_mounts(&format!("namespace-owner\t{}\n", lines[2])).unwrap();
    let host = PathBuf::from(&lines[3]);
    add_mount(
        "/data/live-shared-owner",
        host.clone(),
        Area::Writable,
        "actual-child",
        "tmpfs",
    )
    .unwrap();
    let inherited = own_mounts_text();
    private_mount_namespace().unwrap();
    set_mount_propagation("/", (1 << 19) | 0x4000).unwrap();
    use std::io::Write;
    struct Child(std::process::Child);
    impl Drop for Child {
        fn drop(&mut self) {
            if self.0.try_wait().ok().flatten().is_none() {
                let _ = self.0.kill();
            }
            let _ = self.0.wait();
        }
    }
    let mut upstream = Child(
        std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "vfs::tests::namespaces::namespace_upstream_probe",
                "--ignored",
                "--nocapture",
            ])
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap(),
    );
    writeln!(
        upstream.0.stdin.take().unwrap(),
        "{}\n{}\n{}\n{}",
        lines[0],
        lines[1],
        lines[2],
        lines[3]
    )
    .unwrap();
    assert!(upstream.0.wait().unwrap().success());
    refresh_fuse_mounts().unwrap();
    assert_eq!(
        lookup("/data/live-upstream-owner/file").0,
        host.join("file")
    );
    add_mount(
        "/data/live-slave-only",
        host.clone(),
        Area::Writable,
        "actual-slave-child",
        "tmpfs",
    )
    .unwrap();
    set_mount_propagation("/", (1 << 18) | 0x4000).unwrap();
    add_mount(
        "/data/live-private-owner",
        host.clone(),
        Area::Writable,
        "actual-private-child",
        "tmpfs",
    )
    .unwrap();
    refresh_fuse_mounts().unwrap();
    assert_eq!(lookup("/data/live-private-owner/file").0, host.join("file"));
    // Exec restores the shared owner, rather than a stale mount snapshot.
    load_own_mounts(&inherited).unwrap();
    refresh_fuse_mounts().unwrap();
    assert_ne!(lookup("/data/live-private-owner/file").0, host.join("file"));
    assert_eq!(lookup("/data/live-shared-owner/file").0, host.join("file"));
}

#[test]
fn separate_process_mount_owner_preserves_shared_and_private_state() {
    use std::io::Write;
    struct Child(std::process::Child);
    impl Drop for Child {
        fn drop(&mut self) {
            if self.0.try_wait().ok().flatten().is_none() {
                let _ = self.0.kill();
            }
            let _ = self.0.wait();
        }
    }
    let (_guard, root) = test_view();
    let runtime = runtime_dir().unwrap();
    let old_rules = PROPAGATION_RULES.lock().unwrap().clone();
    let old_private = PRIVATE_MOUNTS.load(Ordering::Acquire);
    let old_view = NAMESPACE_VIEW.lock().unwrap().take();
    let table = fuse_table().unwrap();
    let old_table = std::fs::read(&table).ok();
    let id = format!("live-process-{}", std::process::id());
    let owner = aim_storage::mount_namespace::Namespace::open(runtime, &id).unwrap();
    owner
        .initialize(&format!(
            "root\t/\t{}\npropagation\t/\tshared\n{}",
            crate::vfs::root().display(),
            std::fs::read_to_string(runtime.join("path-map")).unwrap()
        ))
        .unwrap();
    owner.append("propagation-flags\t/\t1064960").unwrap();
    *NAMESPACE_VIEW.lock().unwrap() = Some(NamespaceView {
        page: owner.generation().unwrap(),
        owner: owner.clone(),
        generation: 0,
        records: Default::default(),
    });
    refresh_namespace().unwrap();
    let host = root.join("live-process-host");
    std::fs::create_dir_all(&host).unwrap();
    let mut child = Child(
        std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "vfs::tests::namespaces::namespace_process_probe",
                "--ignored",
                "--nocapture",
            ])
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap(),
    );
    writeln!(
        child.0.stdin.take().unwrap(),
        "{}\n{}\n{}\n{}",
        crate::vfs::root().display(),
        runtime.join("path-map").display(),
        id,
        host.display()
    )
    .unwrap();
    assert!(child.0.wait().unwrap().success());
    refresh_fuse_mounts().unwrap();
    assert_eq!(lookup("/data/live-shared-owner/file").0, host.join("file"));
    assert_ne!(lookup("/data/live-private-owner/file").0, host.join("file"));
    assert_ne!(lookup("/data/live-slave-only/file").0, host.join("file"));
    assert_eq!(
        lookup("/data/live-upstream-owner/file").0,
        host.join("file")
    );
    let inventory = namespace_mount_points(&id).unwrap();
    assert!(
        inventory
            .iter()
            .any(|mount| mount.guest == "/data/live-shared-owner")
    );
    assert!(
        !inventory
            .iter()
            .any(|mount| mount.guest == "/data/live-private-owner")
    );
    *NAMESPACE_VIEW.lock().unwrap() = old_view;
    *PROPAGATION_RULES.lock().unwrap() = old_rules;
    PRIVATE_MOUNTS.store(old_private, Ordering::Release);
    let base = parse_map(
        &std::fs::read_to_string(runtime.join("path-map")).unwrap(),
        None,
    )
    .unwrap()
    .mounts;
    *vfs().mounts.write() = base;
    if let Some(bytes) = old_table {
        std::fs::write(table, bytes).unwrap();
    } else {
        let _ = std::fs::remove_file(table);
    }
    std::fs::remove_dir_all(host).unwrap();
}

#[test]
fn shared_namespace_generation_refreshes_mounts_and_unshare_keeps_private_owner() {
    let (_guard, root) = test_view();
    let runtime = runtime_dir().unwrap();
    let id = format!("test-namespace-{}", std::process::id());
    let owner = aim_storage::mount_namespace::Namespace::open(runtime, &id).unwrap();
    owner
        .initialize(&format!(
            "root\t/\t{}\npropagation\t/\tshared\n{}",
            crate::vfs::root().display(),
            std::fs::read_to_string(runtime.join("path-map")).unwrap()
        ))
        .unwrap();
    let old_rules = PROPAGATION_RULES.lock().unwrap().clone();
    let old_private = PRIVATE_MOUNTS.load(Ordering::Acquire);
    let previous = NAMESPACE_VIEW.lock().unwrap().take();
    *NAMESPACE_VIEW.lock().unwrap() = Some(NamespaceView {
        page: owner.generation().unwrap(),
        owner: owner.clone(),
        generation: 0,
        records: Default::default(),
    });
    refresh_namespace().unwrap();
    set_mount_propagation("/", (1 << 18) | 0x4000).unwrap();
    let host = root.join("shared-real-mount");
    std::fs::create_dir_all(&host).unwrap();
    add_mount(
        "/data/shared-owner-test",
        host.clone(),
        Area::Writable,
        "tmpfs",
        "tmpfs",
    )
    .unwrap();
    assert_eq!(lookup("/data/shared-owner-test/file").0, host.join("file"));
    let external = aim_storage::mount_namespace::Namespace::open(runtime, &id).unwrap();
    let stale = owner.read().unwrap();
    let latest = external.append("remove\t/data/shared-owner-test").unwrap();
    refresh_namespace_after(Some((&owner, stale))).unwrap();
    assert_eq!(
        NAMESPACE_VIEW.lock().unwrap().as_ref().unwrap().generation,
        latest.generation
    );
    refresh_fuse_mounts().unwrap();
    assert_ne!(lookup("/data/shared-owner-test/file").0, host.join("file"));
    let inherited = own_mounts_text();
    private_mount_namespace().unwrap();
    let private = mount_namespace_id().unwrap();
    assert_ne!(private, id);
    add_mount(
        "/data/private-owner-test",
        host.clone(),
        Area::Writable,
        "tmpfs",
        "tmpfs",
    )
    .unwrap();
    load_own_mounts(&inherited).unwrap();
    assert_eq!(mount_namespace_id().as_deref(), Some(id.as_str()));
    assert_ne!(lookup("/data/private-owner-test/file").0, host.join("file"));
    let clone = aim_storage::mount_namespace::Namespace::open(runtime, &private).unwrap();
    assert!(
        clone
            .read()
            .unwrap()
            .events
            .iter()
            .any(|event| event.contains("private-owner-test"))
    );
    *NAMESPACE_VIEW.lock().unwrap() = previous;
    *PROPAGATION_RULES.lock().unwrap() = old_rules;
    PRIVATE_MOUNTS.store(old_private, Ordering::Release);
    let base = parse_map(
        &std::fs::read_to_string(runtime.join("path-map")).unwrap(),
        None,
    )
    .unwrap()
    .mounts;
    *vfs().mounts.write() = base;
    std::fs::remove_dir_all(host).unwrap();
}

#[test]
fn interrupted_mount_journal_lock_waits_for_its_owner() {
    const CHILD: &str = "__isolated_mount_lock_fork";
    if !std::env::args().any(|argument| argument == CHILD) {
        use std::os::unix::process::CommandExt;
        struct ChildGroup(std::process::Child);
        impl Drop for ChildGroup {
            fn drop(&mut self) {
                if self.0.try_wait().ok().flatten().is_none() {
                    unsafe {
                        libc::killpg(self.0.id() as i32, libc::SIGKILL);
                    }
                    let _ = self.0.wait();
                }
            }
        }
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "vfs::tests::namespaces::interrupted_mount_journal_lock_waits_for_its_owner",
                "--skip",
                CHILD,
                "--nocapture",
            ])
            .process_group(0)
            .spawn()
            .unwrap();
        let mut child = ChildGroup(child);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            if let Some(status) = child.0.try_wait().unwrap() {
                assert!(status.success(), "isolated raw-fork fixture: {status}");
                break;
            }
            if std::time::Instant::now() >= deadline {
                unsafe {
                    libc::killpg(child.0.id() as i32, libc::SIGKILL);
                }
                child.0.wait().unwrap();
                panic!("isolated raw-fork fixture exceeded ten seconds");
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        return;
    }
    use std::os::fd::AsRawFd;
    let (_view, dir) = test_view();
    let path = dir.join("interrupted-mount-lock");
    let owner = std::fs::OpenOptions::new()
        .create(true)
        .truncate(true)
        .read(true)
        .write(true)
        .open(&path)
        .unwrap();
    let waiter = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&path)
        .unwrap();
    assert_eq!(unsafe { libc::flock(owner.as_raw_fd(), libc::LOCK_EX) }, 0);
    let mut pipe = [0; 2];
    assert_eq!(unsafe { libc::pipe(pipe.as_mut_ptr()) }, 0);
    static SIGNALS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    extern "C" fn caught(_: i32) {
        SIGNALS.fetch_add(1, Ordering::Relaxed);
    }
    let child = unsafe { libc::fork() };
    assert!(child >= 0);
    if child == 0 {
        // Only async-signal-safe libc calls after fork. The handler has no
        // SA_RESTART: the first contended flock must return EINTR.
        unsafe {
            libc::close(owner.as_raw_fd());
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = caught as *const () as usize;
            libc::sigemptyset(&mut action.sa_mask);
            if libc::sigaction(libc::SIGUSR1, &action, std::ptr::null_mut()) != 0 {
                libc::_exit(2);
            }
            libc::write(pipe[1], b"r".as_ptr().cast(), 1);
            let first = libc::flock(waiter.as_raw_fd(), libc::LOCK_EX);
            if first != -1 || errno::last() != errno::EINTR {
                libc::_exit(3);
            }
            libc::write(pipe[1], b"i".as_ptr().cast(), 1);
            let result = lock_mount_table(waiter.as_raw_fd());
            libc::_exit(if result.is_ok() && SIGNALS.load(Ordering::Relaxed) == 2 {
                0
            } else {
                4
            });
        }
    }
    let mut ready = 0u8;
    assert_eq!(
        unsafe { libc::read(pipe[0], (&mut ready as *mut u8).cast(), 1) },
        1
    );
    // Wait until the child is blocked, then deliver an ordinary signal.
    unsafe {
        libc::usleep(20_000);
    }
    assert_eq!(unsafe { libc::kill(child, libc::SIGUSR1) }, 0);
    assert_eq!(
        unsafe { libc::read(pipe[0], (&mut ready as *mut u8).cast(), 1) },
        1
    );
    assert_eq!(ready, b'i');
    unsafe {
        libc::usleep(20_000);
    }
    assert_eq!(unsafe { libc::kill(child, libc::SIGUSR1) }, 0);
    unsafe {
        libc::usleep(20_000);
    }
    let mut status = 0;
    assert_eq!(
        unsafe { libc::waitpid(child, &mut status, libc::WNOHANG) },
        0
    );
    assert_eq!(unsafe { libc::flock(owner.as_raw_fd(), libc::LOCK_UN) }, 0);
    assert_eq!(unsafe { libc::waitpid(child, &mut status, 0) }, child);
    assert!(libc::WIFEXITED(status));
    assert_eq!(libc::WEXITSTATUS(status), 0);
    unsafe {
        libc::close(pipe[0]);
        libc::close(pipe[1]);
    }
    std::fs::remove_file(path).unwrap();
    assert_eq!(lock_mount_table(-1), Err(errno::EBADF));
}

#[test]
fn default_apex_module_mount_keeps_actual_proc_fd_canonical_path() {
    if crate::sys::fdtab::isolated_kernel_test(
        "vfs::tests::namespaces::default_apex_module_mount_keeps_actual_proc_fd_canonical_path",
    ) {
        return;
    }
    let (_view, _dir) = test_view();
    let module = vfs().root.join("apex/actual.module");
    std::fs::create_dir_all(module.join("lib64")).unwrap();
    std::fs::write(module.join("lib64/library.so"), b"actual readonly module").unwrap();
    add_mount(
        "/bootstrap-apex/actual.module",
        module.clone(),
        Area::Image,
        "apex",
        "erofs",
    )
    .unwrap();
    add_mount(
        "/apex/actual.module",
        module.clone(),
        Area::Image,
        "apex",
        "erofs",
    )
    .unwrap();
    let path = CString::new("/apex/actual.module/lib64/library.so").unwrap();
    let mut context: crate::context::GuestContext = unsafe { std::mem::zeroed() };
    context.x[8] = 56;
    context.x[..4].copy_from_slice(&[LINUX_AT_FDCWD as u64, path.as_ptr() as u64, 0, 0]);
    crate::sys::dispatch(&mut context);
    let fd = context.x[0] as i64;
    assert!(fd >= 0, "module open: {fd}");
    let link = CString::new(format!("/proc/self/fd/{fd}")).unwrap();
    let mut answer = [0u8; 4096];
    context.x[8] = 78;
    context.x[..4].copy_from_slice(&[
        LINUX_AT_FDCWD as u64,
        link.as_ptr() as u64,
        answer.as_mut_ptr() as u64,
        answer.len() as u64,
    ]);
    crate::sys::dispatch(&mut context);
    let count = context.x[0] as i64;
    assert!(count > 0, "module readlink: {count}");
    assert_eq!(
        &answer[..count as usize],
        b"/apex/actual.module/lib64/library.so"
    );
    context.x[8] = 57;
    context.x[0] = fd as u64;
    crate::sys::dispatch(&mut context);
    assert_eq!(context.x[0], 0);
    context.x[8] = 56;
    context.x[..4].copy_from_slice(&[LINUX_AT_FDCWD as u64, path.as_ptr() as u64, 1, 0]);
    crate::sys::dispatch(&mut context);
    assert_eq!(context.x[0] as i64, -(errno::EROFS as i64));
    assert_eq!(
        std::fs::read(module.join("lib64/library.so")).unwrap(),
        b"actual readonly module"
    );
}
