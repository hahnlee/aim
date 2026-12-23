mod namespaces;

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
use super::fuse_mounts::Propagation;
use super::resolve::Walk;
use super::setup::{PathMap, parse_map};
use super::*;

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
