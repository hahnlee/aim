#[test]
fn fuse_lookup_tracks_mount_shadow_and_removal() {
    let (_view, dir) = super::test_view();
    let path = "/route-test/file";
    let mut walk = Walk::root(path.len());
    walk.guest = path.to_owned();
    let mut host = PathBuf::new();
    let options = crate::sys::fuse_mount::parse(
        b"fd=3,rootmode=40000,user_id=0,group_id=0,default_permissions",
    )
    .unwrap();
    assert!(super::fuse_route(path).is_none());
    super::add_fuse_mount(
        "/route-test",
        dir.join("session"),
        dir.to_owned(),
        "fuse",
        &options,
        false,
    )
    .unwrap();
    assert!(matches!(walk.component(&mut host), Err(r) if r.relative == "file"));
    assert_eq!(super::fuse_route(path).unwrap().relative, "file");
    assert!(matches!(open_mount(path), OpenMount::Fuse(r) if r.relative == "file"));
    super::add_mount(
        "/route-test",
        dir.to_owned(),
        super::Area::Writable,
        "tmpfs",
        "tmpfs",
    )
    .unwrap();
    assert!(super::fuse_route(path).is_none());
    assert!(matches!(walk.component(&mut host), Ok(Area::Writable)));
    assert_eq!(host, dir.join("file"));
    assert!(matches!(open_mount(path), OpenMount::Other));
    assert!(super::remove_mount("/route-test").unwrap());
    assert!(matches!(walk.component(&mut host), Err(r) if r.default_permissions));
    assert!(matches!(open_mount(path), OpenMount::Fuse(r) if r.default_permissions));
    assert!(super::fuse_route(path).unwrap().default_permissions);
    assert!(super::remove_mount("/route-test").unwrap());
    assert!(super::fuse_route(path).is_none());
}

#[test]
fn open_follows_the_top_kernel_mount() {
    let (_view, dir) = test_view();
    let path = "/open-mount/file";
    for kind in ["bpf", "cgroup2", "cgroup:cpuset"] {
        add_mount("/open-mount", dir.to_owned(), Area::Writable, kind, kind).unwrap();
        if kind == "bpf" {
            assert!(matches!(open_mount(path), OpenMount::Bpf));
        } else {
            assert!(matches!(open_mount(path), OpenMount::Cgroup));
        }
        assert!(matches!(open_mount("/open-mounts/file"), OpenMount::Other));
        assert!(remove_mount("/open-mount").unwrap());
    }
}

/// The table's visibility of each mount and its generation follow
/// every write.
#[test]
fn mount_visibility_follows_each_change() {
    let (_view, dir) = super::test_view();
    let (first, second) = (dir.join("visibility-first"), dir.join("visibility-second"));
    std::fs::create_dir_all(&first).unwrap();
    std::fs::create_dir_all(&second).unwrap();
    let before = super::vfs().mounts.read().generation();
    assert_eq!(super::lookup("/visibility/file").1, super::Area::Image);
    for host in [&first, &second] {
        super::add_mount(
            "/visibility",
            host.clone(),
            super::Area::Writable,
            "tmpfs",
            "tmpfs",
        )
        .unwrap();
        assert_eq!(super::lookup("/visibility/file").0, host.join("file"));
        assert_eq!(
            super::lookup("/visibility-other/file").1,
            super::Area::Image
        );
    }
    let mounts = super::vfs().mounts.read();
    assert!(mounts.generation() >= before + 2);
    for (index, mount) in mounts.iter().enumerate() {
        assert_eq!(mounts.visible(index), !super::hidden(&mounts, mount));
    }
    drop(mounts);
    assert_eq!(super::lookup("/visibility/file").0, second.join("file"));
}
/// A walk through the image hands its checks the image's lstat it
/// keeps with the image's symlink answers, the first time and after.
#[test]
fn checks_get_the_images_kept_lstat() {
    use std::os::unix::fs::MetadataExt;
    let (_view, dir) = super::test_view();
    let image = dir.join("root/walk-image");
    std::fs::create_dir_all(image.join("sub")).unwrap();
    for _ in 0..2 {
        let mut seen = Vec::new();
        super::resolve_checked(
            super::LINUX_AT_FDCWD,
            b"/walk-image/sub/file",
            false,
            |directory, known| {
                if let Some(known) = known {
                    let host = std::fs::metadata(dir.join("root").join(&directory[1..])).unwrap();
                    assert_eq!(known.st_ino, host.ino());
                }
                seen.push((directory.to_owned(), known.is_some()));
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(
            seen,
            [
                ("/", true),
                ("/walk-image", true),
                ("/walk-image/sub", true)
            ]
            .map(|(directory, known)| (directory.to_string(), known))
        );
    }
}

#[test]
fn canonical_walk_excludes_aliases_and_checks_search_at_each_level() {
    use std::os::unix::fs::{MetadataExt, symlink};
    let (_view, _) = super::test_view();
    let dir = super::root().join("canonical");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("file"), b"contents").unwrap();
    symlink("file", dir.join("link")).unwrap();
    let dev = dir.metadata().unwrap().dev() as i32;
    let allow = |_: &str, _: Option<&libc::stat>| true;
    assert!(super::image_walk("/canonical/file", dev, allow));
    assert!(!super::canonical_image_path("/canonical/file", allow));
    assert!(!super::image_walk("/canonical/file", dev, |p, _| p != "/canonical"));
    for path in [
        "",
        "/",
        "canonical",
        "/canonical/link",
        "/canonical/.",
        "/canonical/../canonical",
        "/canonical//file",
        "/canonical/file/",
        "/canonical/file/child",
        "/canonical/missing",
        "/data",
    ] {
        assert!(!super::image_walk(path, dev, allow), "{path}");
    }
}

#[test]
fn writable_stat_belongs_only_to_the_final_component_of_this_walk() {
    use std::os::unix::fs::{MetadataExt, symlink};
    let (_view, _) = super::test_view();
    let root = super::lookup("/data/walk-stat").0;
    std::fs::create_dir_all(root.join("sub")).unwrap();
    let file = root.join("file");
    std::fs::write(&file, b"one").unwrap();
    symlink("file", root.join("link")).unwrap();

    let query = |path: &[u8], follow| {
        super::resolve_for_stat(super::LINUX_AT_FDCWD, path, follow, |_, _| Ok(()))
            .unwrap()
            .1
    };
    symlink("sub//../link", root.join("nested")).unwrap();
    symlink("/data/walk-stat/nested", root.join("absolute")).unwrap();
    assert_eq!(
        query(b"/data/walk-stat/absolute", true).unwrap().st_ino,
        file.metadata().unwrap().ino()
    );
    let link = b"/data/walk-stat/link";
    let st = query(link, true).unwrap();
    assert_eq!(st.st_ino, file.metadata().unwrap().ino());
    assert_eq!(st.st_size, 3);
    assert!(query(link, false).is_none());
    assert!(query(b"/data/walk-stat/sub/..", true).is_none());

    std::fs::write(&file, b"longer").unwrap();
    assert_eq!(query(link, true).unwrap().st_size, 6);
    std::fs::remove_file(file).unwrap();
    assert!(query(link, true).is_none());
}

#[test]
fn image_stat_requires_the_read_only_volume_and_a_non_link() {
    use std::os::unix::fs::{MetadataExt, symlink};
    let (_view, _) = super::test_view();
    let root = super::root().join("image-stat");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("file"), b"contents").unwrap();
    symlink("file", root.join("link")).unwrap();
    let resolve =
        |follow| super::resolve(super::LINUX_AT_FDCWD, b"/image-stat/link", follow).unwrap();
    let file = resolve(true);
    let stat = super::image_node(root.join("file").as_os_str())
        .unwrap()
        .1
        .unwrap();
    assert_eq!(stat.st_ino, root.join("file").metadata().unwrap().ino());
    // The path map protects the guest view, but this fixture lives on
    // a writable host volume. Its cached stat cannot serve a final open.
    assert!(file.read_only());
    assert!(file.image_stat().is_none());
    assert!(
        super::image_node(root.join("link").as_os_str())
            .unwrap()
            .1
            .is_none()
    );
    let cached = || {
        super::link_target(&root.join("link"), super::Area::Image)
            .0
            .unwrap()
    };
    let first = cached();
    let second = cached();
    assert_eq!(&*first, b"file");
    assert_eq!(first.as_ptr(), second.as_ptr());
    assert!(resolve(false).image_stat().is_none());
}

#[test]
fn absolute_symlink_resets_the_prefix_and_keeps_the_pending_suffix() {
    let (_view, root) = super::test_view();
    let base = root.join("data/walk-reset");
    std::fs::create_dir_all(base.join("sub")).unwrap();
    std::os::unix::fs::symlink("/../../data//walk-reset/sub", base.join("absolute")).unwrap();
    std::os::unix::fs::symlink("../absolute", base.join("sub/relative")).unwrap();
    let result = super::resolve(
        super::LINUX_AT_FDCWD,
        b"/data/walk-reset/sub/relative/../file",
        true,
    )
    .unwrap();
    assert_eq!(result.guest, "/data/walk-reset/file");
    assert_eq!(
        result.host.to_bytes(),
        base.join("file").as_os_str().as_encoded_bytes()
    );
}

/// A walk hands each directory's check the lstat it took of that
/// directory as a component, and none after a symlink or `..`.
#[test]
fn checks_get_the_walks_lstat_of_each_component() {
    use std::os::unix::fs::MetadataExt;
    let (_view, root) = super::test_view();
    let base = root.join("data/walk-known");
    std::fs::create_dir_all(base.join("a/b")).unwrap();
    let _ = std::fs::remove_file(base.join("link"));
    std::os::unix::fs::symlink("a", base.join("link")).unwrap();
    let mut seen = Vec::new();
    super::resolve_checked(
        super::LINUX_AT_FDCWD,
        b"/data/walk-known/link/b/../b/file",
        false,
        |directory, known| {
            if let Some(known) = known
                && directory != "/"
            {
                let host = std::fs::metadata(root.join(&directory[1..])).unwrap();
                assert_eq!(
                    (known.st_dev as u64, known.st_ino),
                    (host.dev(), host.ino())
                );
            }
            seen.push((directory.to_owned(), known.is_some()));
            Ok(())
        },
    )
    .unwrap();
    let expected = [
        ("/", true),
        ("/data", true),
        ("/data/walk-known", true),
        ("/data/walk-known", false),
        ("/data/walk-known/a", true),
        ("/data/walk-known/a/b", true),
        ("/data/walk-known/a", false),
        ("/data/walk-known/a/b", true),
    ];
    assert_eq!(
        seen,
        expected
            .iter()
            .map(|(directory, known)| (directory.to_string(), *known))
            .collect::<Vec<_>>()
    );
    std::fs::remove_dir_all(base).unwrap();
}
#[test]
fn relative_dirfd_requires_a_published_directory_and_absolute_path_ignores_it() {
    const MARKER: &str = "aim-dirfd-publication-owned-child";
    if !std::env::args().any(|argument| argument == MARKER) {
        let mut child=std::process::Command::new(std::env::current_exe().unwrap()).args(["--exact","vfs::tests::relative_dirfd_requires_a_published_directory_and_absolute_path_ignores_it","--nocapture","--skip",MARKER]).stdout(std::process::Stdio::piped()).spawn().unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break status;
            }
            if std::time::Instant::now() >= deadline {
                child.kill().unwrap();
                child.wait().unwrap();
                panic!("owned dirfd fixture exceeded deadline");
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        };
        use std::io::Read;
        let mut output = String::new();
        child
            .stdout
            .take()
            .unwrap()
            .read_to_string(&mut output)
            .unwrap();
        assert!(status.success(), "{output}");
        assert!(output.contains("DIRFD_PUBLICATION_EXECUTED"));
        return;
    }
    println!("DIRFD_PUBLICATION_EXECUTED");
    use std::os::fd::AsRawFd;
    let (_view, root) = super::test_view();
    let dir = std::fs::File::open(root.join("data")).unwrap();
    assert!(matches!(
        super::resolve(dir.as_raw_fd(), b"item", false),
        Err(crate::errno::EBADF)
    ));
    crate::sys::fdtab::publish_guest(dir.as_raw_fd()).unwrap();
    assert_eq!(
        super::resolve(dir.as_raw_fd(), b"item", false)
            .unwrap()
            .guest,
        "/data/item"
    );
    crate::sys::fdtab::withdraw_guest(dir.as_raw_fd()).unwrap();
    let path = root.join("data/plain");
    std::fs::write(&path, b"data").unwrap();
    let file = std::fs::File::open(path).unwrap();
    crate::sys::fdtab::publish_guest(file.as_raw_fd()).unwrap();
    assert!(matches!(
        super::resolve(file.as_raw_fd(), b"item", false),
        Err(crate::errno::ENOTDIR)
    ));
    assert_eq!(
        super::resolve(file.as_raw_fd(), b"/data/item", false)
            .unwrap()
            .guest,
        "/data/item"
    );
    crate::sys::fdtab::withdraw_guest(file.as_raw_fd()).unwrap();
}
use super::*;

#[test]
fn journal_invalidation_survives_publisher_exit() {
    if crate::sys::fdtab::isolated_kernel_test(
        "vfs::tests::journal_invalidation_survives_publisher_exit",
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
                "vfs::tests::namespace_upstream_probe",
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
                "vfs::tests::namespace_process_probe",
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
                "vfs::tests::interrupted_mount_journal_lock_waits_for_its_owner",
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
        "vfs::tests::default_apex_module_mount_keeps_actual_proc_fd_canonical_path",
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

#[test]
fn inverse_root_bind_keeps_library_path_and_more_specific_mount() {
    use std::os::fd::{AsRawFd, IntoRawFd};
    let (_view, dir) = test_view();
    let root = vfs().root.clone();
    let library = root.join("system/lib64/inverse-root-library.so");
    std::fs::create_dir_all(library.parent().unwrap()).unwrap();
    std::fs::write(&library, b"actual library path owner").unwrap();
    let file = std::fs::File::open(&library).unwrap();
    let mut path = [0u8; libc::PATH_MAX as usize];
    assert_eq!(
        unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETPATH, path.as_mut_ptr()) },
        0
    );
    let host = PathBuf::from(std::ffi::OsStr::from_bytes(
        &path[..path.iter().position(|byte| *byte == 0).unwrap()],
    ));
    assert_eq!(
        guest_path_of_host(&host).as_deref(),
        Some("/system/lib64/inverse-root-library.so")
    );
    let alias = "/inverse-reboot-root/mount_tmp";
    bind_mount_recursive("/", alias, root.clone(), Area::Image, false).unwrap();
    assert_eq!(
        lookup(&format!("{alias}/system/lib64/inverse-root-library.so")).0,
        library
    );
    assert_eq!(
        guest_path_of_host(&host).as_deref(),
        Some("/system/lib64/inverse-root-library.so")
    );
    assert_eq!(guest_path_of_host(&root).as_deref(), Some("/"));
    let fd = file.into_raw_fd();
    crate::sys::fdtab::publish_guest(fd).unwrap();
    let link = CString::new(format!("/proc/self/fd/{fd}")).unwrap();
    let mut answer = [0u8; libc::PATH_MAX as usize];
    let mut context: crate::context::GuestContext = unsafe { std::mem::zeroed() };
    context.x[8] = 78;
    context.x[..4].copy_from_slice(&[
        LINUX_AT_FDCWD as u64,
        link.as_ptr() as u64,
        answer.as_mut_ptr() as u64,
        answer.len() as u64,
    ]);
    crate::sys::dispatch(&mut context);
    let count = context.x[0] as i64;
    assert!(count > 0, "actual proc-fd readlink: {count}");
    assert_eq!(
        &answer[..count as usize],
        b"/system/lib64/inverse-root-library.so"
    );
    context.x[8] = 57;
    context.x[0] = fd as u64;
    crate::sys::dispatch(&mut context);
    assert_eq!(context.x[0] as i64, 0);
    let nested = dir.join("inverse-specific-library");
    std::fs::create_dir_all(&nested).unwrap();
    std::fs::write(nested.join("library.so"), b"actual nested mount").unwrap();
    add_mount(
        "/system/lib64/inverse-specific",
        nested.clone(),
        Area::Writable,
        "tmpfs",
        "tmpfs",
    )
    .unwrap();
    assert_eq!(
        guest_path_of_host(&nested.canonicalize().unwrap().join("library.so")).as_deref(),
        Some("/system/lib64/inverse-specific/library.so")
    );
    assert!(remove_mount("/system/lib64/inverse-specific").unwrap());
    assert!(remove_mount(alias).unwrap());
    std::fs::remove_file(library).unwrap();
    std::fs::remove_dir_all(nested).unwrap();
}

#[test]
fn canonical_host_aliases_preserve_deepest_shortest_and_hidden_mounts() {
    let (_view, dir) = test_view();
    let data = dir.join("data");
    let nested = data.join("inverse-alias");
    std::fs::create_dir_all(&nested).unwrap();
    let alias = dir.join("inverse-host-alias");
    std::os::unix::fs::symlink(&data, &alias).unwrap();
    let canonical = nested.canonicalize().unwrap();
    add_mount(
        "/inverse-parent",
        data.canonicalize().unwrap(),
        Area::Writable,
        "tmpfs",
        "tmpfs",
    )
    .unwrap();
    add_mount(
        "/inverse-short",
        alias.join("inverse-alias"),
        Area::Writable,
        "tmpfs",
        "tmpfs",
    )
    .unwrap();
    add_mount(
        "/inverse-long-name",
        alias.join("inverse-alias"),
        Area::Writable,
        "tmpfs",
        "tmpfs",
    )
    .unwrap();
    assert_eq!(
        guest_path_of_host(&canonical.join("file")).as_deref(),
        Some("/inverse-short/file")
    );
    let read = HostPathView::capture().unwrap();
    assert_eq!(
        read.guest_path(&canonical.join("file")).as_deref(),
        Some("/inverse-short/file")
    );
    let hidden_host = dir.join("inverse-hidden");
    std::fs::create_dir_all(&hidden_host).unwrap();
    add_mount(
        "/inverse-short",
        hidden_host,
        Area::Writable,
        "tmpfs",
        "tmpfs",
    )
    .unwrap();
    assert_eq!(
        guest_path_of_host(&canonical.join("file")).as_deref(),
        Some("/inverse-long-name/file")
    );
    assert_eq!(
        read.guest_path(&canonical.join("file")).as_deref(),
        Some("/inverse-short/file")
    );
    let next_read = HostPathView::capture().unwrap();
    assert_eq!(
        next_read.guest_path(&canonical.join("file")).as_deref(),
        Some("/inverse-long-name/file")
    );
    assert!(remove_mount("/inverse-short").unwrap());
    assert!(remove_mount("/inverse-short").unwrap());
    assert!(remove_mount("/inverse-long-name").unwrap());
    assert!(remove_mount("/inverse-parent").unwrap());
    std::fs::remove_file(alias).unwrap();
    std::fs::remove_dir_all(nested).unwrap();
}
#[test]
fn inverse_procfs_read_resolves_aliases_once_and_new_reads_see_retargeting() {
    let (_view, dir) = test_view();
    let before = dir.join("inverse-before");
    let after = dir.join("inverse-after");
    let alias = dir.join("inverse-changing-alias");
    std::fs::create_dir_all(&before).unwrap();
    std::fs::create_dir_all(&after).unwrap();
    std::os::unix::fs::symlink(&before, &alias).unwrap();
    add_mount(
        "/inverse-changing",
        alias.clone(),
        Area::Writable,
        "tmpfs",
        "tmpfs",
    )
    .unwrap();
    let read = HostPathView::capture().unwrap();
    let before_file = before.canonicalize().unwrap().join("file");
    assert_eq!(
        read.guest_path(&before_file).as_deref(),
        Some("/inverse-changing/file")
    );
    std::fs::remove_file(&alias).unwrap();
    std::os::unix::fs::symlink(&after, &alias).unwrap();
    assert_eq!(
        read.guest_path(&before_file).as_deref(),
        Some("/inverse-changing/file")
    );
    assert_eq!(
        guest_path_of_host(&after.canonicalize().unwrap().join("file")).as_deref(),
        Some("/inverse-changing/file")
    );
    assert!(guest_path_of_host(&before_file).is_none());
    assert!(remove_mount("/inverse-changing").unwrap());
    std::fs::remove_file(alias).unwrap();
    std::fs::remove_dir(before).unwrap();
    std::fs::remove_dir(after).unwrap();
}

#[test]
fn canonical_host_requires_an_exact_existing_path() {
    let (_view, dir) = test_view();
    let root = dir.canonicalize().unwrap();
    let real = root.join("canonical-real");
    let alias = root.join("canonical-link");
    std::fs::create_dir_all(real.join("nested")).unwrap();
    std::os::unix::fs::symlink(&real, &alias).unwrap();
    assert!(host_path_is_canonical(&real));
    for path in [
        alias.clone(),
        alias.join("nested"),
        real.join("nested/.."),
        real.join("missing"),
    ] {
        assert!(!host_path_is_canonical(&path));
        assert_eq!(
            canonical_host(&path).as_deref(),
            path.canonicalize().ok().as_deref()
        );
    }
    std::fs::remove_file(alias).unwrap();
    std::fs::remove_dir_all(real).unwrap();
}

#[test]
fn inverse_view_resolves_again_only_mounts_not_canonical() {
    let (_view, dir) = test_view();
    let canonical = dir.join("inverse-canonical");
    std::fs::create_dir_all(&canonical).unwrap();
    let canonical = canonical.canonicalize().unwrap();
    let alias = dir.join("inverse-canonical-alias");
    std::os::unix::fs::symlink(&canonical, &alias).unwrap();
    for (guest, host) in [
        ("/inverse-canonical", &canonical),
        ("/inverse-through-alias", &alias),
    ] {
        add_mount(guest, host.clone(), Area::Writable, "tmpfs", "tmpfs").unwrap();
    }
    let read = HostPathView::capture().unwrap();
    let aliases: Vec<&str> = read
        .visible
        .aliases
        .iter()
        .map(|(g, _)| g.as_str())
        .collect();
    assert!(aliases.contains(&"/inverse-through-alias"));
    assert!(!aliases.contains(&"/inverse-canonical"));
    assert!(remove_mount("/inverse-canonical").unwrap());
    assert!(remove_mount("/inverse-through-alias").unwrap());
    std::fs::remove_file(alias).unwrap();
    std::fs::remove_dir(canonical).unwrap();
}

#[test]
fn map_keeps_propagation_order_and_requires_three_fields() {
    let map = parse_map("propagation\t/a\tshared\npropagation\t/a\tslave\n", None).unwrap();
    assert_eq!(
        map.rules,
        vec![
            ("/a".into(), Propagation::Shared),
            ("/a".into(), Propagation::Slave)
        ]
    );
    assert!(parse_map("propagation\t/a\tunknown", None).is_err());
    assert!(parse_map("rw\t/a\t/b\t", None).is_err());
}

#[test]
fn map_parses_and_orders_longest_first() {
    let text = "# aim-guest-init path map v1\n\
                root\t/\t/img\n\
                rw\t/dev\t/r/dev\n\
                rw\t/apex/apex-info-list.xml\t/r/a.xml\n\
                kernfs\t/proc\t/r/kernfs/proc\n";
    let PathMap {
        root, mounts: m, ..
    } = parse_map(text, None).unwrap();
    assert_eq!(root, Some(PathBuf::from("/img")));
    assert_eq!(m[0].guest, "/apex/apex-info-list.xml");
    assert_eq!(m.last().unwrap().guest, "/dev");
    assert!(parse_map("bogus\t/\t/x\n", None).is_err());
    assert!(parse_map("rw\t/x\n", None).is_err());
    let m = parse_map("cgroup2\t/sys/fs/cgroup\t/r/cgroup\n", None)
        .unwrap()
        .mounts;
    assert_eq!(
        (m[0].area, m[0].fstype.as_deref()),
        (Area::Writable, Some("cgroup2"))
    );
}

#[test]
fn own_mounts_shadow_the_map_until_unmounted() {
    let (_view, dir) = test_view();
    let (data, tmp) = (dir.join("data"), dir.join("tmp"));
    std::fs::create_dir_all(&tmp).unwrap();

    add_mount("/data/app", tmp.clone(), Area::Writable, "tmpfs", "tmpfs").unwrap();
    assert_eq!(lookup("/data/app/x").0, tmp.join("x"));
    assert_eq!(lookup("/data/other").0, data.join("other"));
    assert!(
        mount_points()
            .unwrap()
            .iter()
            .any(|m| m.guest == "/data/app" && m.fstype.as_deref() == Some("tmpfs"))
    );
    // Test explicit mount reconstruction, not a shared namespace handle
    // (which must observe its live removals rather than rewind them).
    let text = own_mounts_text()
        .lines()
        .filter(|line| {
            !line.starts_with("namespace-owner\t") && !line.starts_with("namespace-runtime\t")
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(move_mount("/data/app", "/data/moved").unwrap());
    assert_eq!(lookup("/data/moved").0, tmp);
    assert!(remove_mount("/data/moved").unwrap());
    assert!(!remove_mount("/data/moved").unwrap());
    assert!(
        !remove_mount("/data").unwrap(),
        "path map entries are not unmounted"
    );

    load_own_mounts(&text).unwrap();
    assert_eq!(lookup("/data/app").0, tmp);
    assert!(remove_mount("/data/app").unwrap());
}

#[test]
fn attribute_keys_follow_aliases_and_overmounts() {
    let (_view, dir) = test_view();
    let guest = "/data/data/p";
    assert!(matches!(attr_key(guest), Cow::Borrowed(_)));
    for path in [
        "/data",
        guest,
        "/data/user/0/p",
        "/data_mirror/data_ce/null/0/p",
        "/data_mirror/data_de/null/p",
        "/dev/urandom",
    ] {
        assert_eq!(attr_key(path), mapped_attr_key(path), "{path}");
    }
    let tmp = dir.join("attr-cover");
    std::fs::create_dir_all(&tmp).unwrap();
    add_mount("/data/data", tmp.clone(), Area::Writable, "tmpfs", "tmpfs").unwrap();
    assert_eq!(attr_key(guest), format!("{}/p", tmp.display()));
    assert!(remove_mount("/data/data").unwrap());
    assert_eq!(attr_key(guest), guest);
}

#[test]
fn a_mount_hides_the_older_ones_below_it() {
    let (_view, dir) = test_view();
    let (data, tmp) = (dir.join("data"), dir.join("hide"));
    std::fs::create_dir_all(&tmp).unwrap();
    // The path map's /data/user/0 is /data/data, and so is its mirror.
    assert_eq!(lookup("/data/user/0/p").0, data.join("data/p"));
    assert_eq!(attr_key("/data/user/0/p"), "/data/data/p");
    assert_eq!(attr_key("/data_mirror/data_ce/null/0/p"), "/data/data/p");
    assert_eq!(attr_key("/data_mirror/data_ce/null"), "/data/user");
    assert_eq!(
        guest_path_of_host(&data.join("data/p")).as_deref(),
        Some("/data/user/0/p")
    );

    add_mount("/data/user", tmp.clone(), Area::Writable, "tmpfs", "tmpfs").unwrap();
    assert_eq!(lookup("/data/user/0").0, tmp.join("0"));
    assert_eq!(fstype("/data/user/0").as_deref(), Some("tmpfs"));
    assert_eq!(attr_key("/data/user/0"), format!("{}/0", tmp.display()));
    // A mount made later below the tmpfs is seen again.
    add_mount(
        "/data/user/0",
        data.join("data"),
        Area::Writable,
        "/data/data",
        "bind",
    )
    .unwrap();
    assert_eq!(lookup("/data/user/0/p").0, data.join("data/p"));
    assert!(remove_mount("/data/user/0").unwrap());
    assert!(remove_mount("/data/user").unwrap());
    assert_eq!(lookup("/data/user/0/p").0, data.join("data/p"));
}

/// A bind mount is its source's filesystem, whatever is mounted later.
#[test]
fn a_bind_mount_has_the_type_of_its_source() {
    let (_view, dir) = test_view();
    let tmp = dir.join("tmp");
    std::fs::create_dir_all(tmp.join("sub")).unwrap();
    let bind = |source: &str, target: &str| {
        bind_mount_recursive(source, target, tmp.join("sub"), Area::Writable, false).unwrap()
    };
    add_mount("/data/tmp", tmp.clone(), Area::Writable, "tmpfs", "tmpfs").unwrap();
    bind("/data/tmp/sub", "/data/bound");
    bind("/data/bound", "/data/again");
    bind("/data/again", "/data/again");
    for guest in ["/data/bound", "/data/bound/f", "/data/again/f"] {
        assert_eq!(fstype(guest).as_deref(), Some("tmpfs"), "{guest}");
    }
    add_mount(
        "/data/tmp/sub",
        dir.join("data"),
        Area::Writable,
        "x",
        "ext4",
    )
    .unwrap();
    assert_eq!(fstype("/data/bound/f").as_deref(), Some("tmpfs"));
    for guest in [
        "/data/tmp/sub",
        "/data/again",
        "/data/again",
        "/data/bound",
        "/data/tmp",
    ] {
        remove_mount(guest).unwrap();
    }
}

/// readlink(/proc/self/fd/N) names the mount the file was opened through.
#[test]
fn an_open_file_is_named_through_the_mount_it_was_opened_through() {
    let (_view, dir) = test_view();
    let file = dir.join("data/user_de/0/p");
    let name = || guest_path_of_host(&file).unwrap();
    assert_eq!(name(), "/data_mirror/data_de/null/0/p");
    open_mount("/data/user_de/0/p");
    assert_eq!(name(), "/data/user_de/0/p");
    // A bind below the mount it opened through stays the name.
    assert_eq!(
        guest_path_of_host(&dir.join("data/data/p")).as_deref(),
        Some("/data/user/0/p")
    );
    open_mount("/data_mirror/data_de/null/0/p");
    assert_eq!(name(), "/data_mirror/data_de/null/0/p");
}

#[test]
fn root_search_detects_a_covering_mount_and_its_removal() {
    let map = parse_map("rw\t/data\t/r/data\n", None).unwrap();
    let mounts = MountTable::new(map.mounts);
    assert!(holder(&mounts.read(), "/").is_none());
    let mut cover = mounts.read()[0].clone();
    cover.guest = "/".into();
    mounts.write().push(cover);
    assert!(holder(&mounts.read(), "/").is_some());
    mounts.write().pop();
    assert!(holder(&mounts.read(), "/").is_none());
}

#[test]
fn link_lookup_preserves_full_paths_across_buffer_boundary() {
    let (_view, dir) = test_view();
    let base = dir.join("link-boundary");
    std::fs::create_dir_all(&base).unwrap();
    for len in [240, 255, 256, 257] {
        let path = base.join("x".repeat(len - base.as_os_str().len() - 1));
        std::os::unix::fs::symlink("target", &path).unwrap();
        assert_eq!(
            link_target(&path, Area::Writable).0.as_deref(),
            Some(&b"target"[..])
        );
        let mut invalid = path.into_os_string();
        invalid.push("\0suffix");
        let (link, stat) = link_target(Path::new(&invalid), Area::Writable);
        assert!(link.is_none() && stat.is_none());
    }
    std::fs::remove_dir_all(base).unwrap();
}

#[test]
fn host_name_keeps_the_full_path_and_checks_for_nuls() {
    let mut buf = [0xff; 4];
    let short = host_name(Path::new("/ab"), &mut buf).unwrap();
    assert!(matches!(short, Cow::Borrowed(_)));
    assert_eq!(short.to_bytes_with_nul(), b"/ab\0");
    let long = host_name(Path::new("/abc"), &mut buf).unwrap();
    assert!(matches!(long, Cow::Owned(_)));
    assert_eq!(long.to_bytes_with_nul(), b"/abc\0");
    for path in ["/\0b", "/a\0b"] {
        assert!(host_name(Path::new(path), &mut buf).is_none());
    }
}
