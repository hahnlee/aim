use super::create::directory_permits;
use super::links::{RENAME_EXCHANGE, RENAME_NOREPLACE};
use super::*;
#[test]
fn unlink_and_rmdir_preserve_active_mount_backing_nodes() {
    use std::ffi::CString;
    let (_guard, view) = crate::vfs::test_view();
    let base = format!("/data/remove-mount-{}", std::process::id());
    let host = view.join("data").join(base.trim_start_matches("/data/"));
    std::fs::create_dir_all(&host).unwrap();
    let backing = view.join("remove-mount-backing");
    std::fs::create_dir_all(&backing).unwrap();
    std::fs::write(backing.join("keep"), b"owned").unwrap();
    let file = view.join("remove-mount-file");
    std::fs::write(&file, b"owned").unwrap();
    let directory_guest = format!("{base}/directory");
    let file_guest = format!("{base}/file");
    crate::vfs::add_mount(
        &directory_guest,
        backing.clone(),
        crate::vfs::Area::Writable,
        "bind",
        "bind",
    )
    .unwrap();
    crate::vfs::add_mount(
        &file_guest,
        file.clone(),
        crate::vfs::Area::Writable,
        "bind",
        "bind",
    )
    .unwrap();
    let id = super::super::cred::Identity::default();
    let invoke = |path: &str, flags| {
        let path = CString::new(path).unwrap();
        unlinkat_as(
            [
                crate::vfs::LINUX_AT_FDCWD as u64,
                path.as_ptr() as u64,
                flags,
                0,
                0,
                0,
            ],
            &id,
        )
    };
    assert_eq!(
        invoke(&directory_guest, AT_REMOVEDIR),
        -crate::errno::EBUSY as i64
    );
    assert_eq!(invoke(&directory_guest, 0), -EISDIR);
    assert_eq!(invoke(&file_guest, 0), -crate::errno::EBUSY as i64);
    assert_eq!(
        invoke(&file_guest, AT_REMOVEDIR),
        -crate::errno::ENOTDIR as i64
    );
    assert_eq!(
        invoke("/data", AT_REMOVEDIR),
        -30,
        "readonly parent mount precedes busy target"
    );
    std::os::unix::fs::symlink(&directory_guest, host.join("link")).unwrap();
    assert_eq!(invoke(&format!("{base}/link"), 0), 0);
    assert!(backing.join("keep").is_file() && file.is_file());
    crate::vfs::add_mount(
        &file_guest,
        file.clone(),
        crate::vfs::Area::Image,
        "bind",
        "bind",
    )
    .unwrap();
    assert_eq!(invoke(&file_guest, 0), -crate::errno::EBUSY as i64);
    assert!(crate::vfs::remove_mount(&file_guest).unwrap());
    crate::vfs::add_mount(
        &directory_guest,
        file.clone(),
        crate::vfs::Area::Writable,
        "bind",
        "bind",
    )
    .unwrap();
    assert_eq!(invoke(&directory_guest, 0), -crate::errno::EBUSY as i64);
    assert!(crate::vfs::remove_mount(&directory_guest).unwrap());
    assert!(crate::vfs::is_mountpoint(&directory_guest));
    assert!(crate::vfs::remove_mount(&directory_guest).unwrap());
    assert!(!crate::vfs::is_mountpoint(&directory_guest));
    assert!(crate::vfs::remove_mount(&file_guest).unwrap());
    std::fs::remove_dir_all(backing).unwrap();
    std::fs::remove_file(file).unwrap();
    std::fs::remove_dir_all(host).unwrap();
}
#[test]
fn removal_last_components_and_trailing_slashes_keep_linux_errors() {
    use std::ffi::CString;
    let (_guard, view) = crate::vfs::test_view();
    let base = format!("/data/unlink-last-{}", std::process::id());
    let host = view.join("data").join(base.trim_start_matches("/data/"));
    std::fs::create_dir_all(host.join("dir")).unwrap();
    std::fs::write(host.join("file"), b"owned").unwrap();
    std::os::unix::fs::symlink("dir", host.join("dirlink")).unwrap();
    std::os::unix::fs::symlink("file", host.join("filelink")).unwrap();
    let id = super::super::cred::Identity::default();
    let invoke = |path: &str, flags| {
        let path = CString::new(path).unwrap();
        unlinkat_as(
            [
                crate::vfs::LINUX_AT_FDCWD as u64,
                path.as_ptr() as u64,
                flags,
                0,
                0,
                0,
            ],
            &id,
        )
    };
    for root in ["/", "///"] {
        assert_eq!(invoke(root, 0), -EISDIR);
        assert_eq!(invoke(root, AT_REMOVEDIR), -crate::errno::EBUSY as i64);
    }
    for suffix in [".", "../"] {
        assert_eq!(invoke(&format!("{base}/{suffix}"), 0), -EISDIR);
        assert_eq!(
            invoke(&format!("{base}/{suffix}"), AT_REMOVEDIR),
            if suffix == "." {
                -EINVAL as i64
            } else {
                -ENOTEMPTY
            }
        );
    }
    assert_eq!(
        invoke(&format!("{base}/file/"), 0),
        -crate::errno::ENOTDIR as i64
    );
    assert_eq!(invoke(&format!("{base}/dir/"), 0), -EISDIR);
    for link in ["dirlink", "filelink"] {
        assert_eq!(
            invoke(&format!("{base}/{link}/"), 0),
            -crate::errno::ENOTDIR as i64
        );
        assert_eq!(
            invoke(&format!("{base}/{link}/"), AT_REMOVEDIR),
            -crate::errno::ENOTDIR as i64
        );
    }
    assert_eq!(
        invoke(&format!("{base}/missing/"), 0),
        -crate::errno::ENOENT as i64
    );
    assert!(
        host.join("file").is_file()
            && host.join("dir").is_dir()
            && host.join("dirlink").symlink_metadata().is_ok()
    );
    assert_eq!(invoke(&format!("{base}/dir/"), AT_REMOVEDIR), 0);
    std::fs::remove_dir_all(host).unwrap();
}
#[test]
fn unlink_walk_checks_symlink_prefixes_dotdot_and_relative_fd_base() {
    const MARKER: &str = "unlink-dirfd-native-namespace";
    if !std::env::args().any(|arg| arg == MARKER) {
        let output=std::process::Command::new(std::env::current_exe().unwrap()).args(["--exact","sys::fsops::unlink_permission_tests::unlink_walk_checks_symlink_prefixes_dotdot_and_relative_fd_base","--skip",MARKER,"--nocapture"]).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped()).spawn().unwrap();
        let mut child = output;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            if child.try_wait().unwrap().is_some() {
                break;
            }
            if std::time::Instant::now() >= deadline {
                child.kill().unwrap();
                child.wait().unwrap();
                panic!("native fixture namespace timed out");
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let output = child.wait_with_output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            String::from_utf8_lossy(&output.stdout)
                .contains("UNLINK_DIRFD_NATIVE_NAMESPACE_EXECUTED")
        );
        return;
    }

    use std::{ffi::CString, os::fd::AsRawFd};
    let (_guard, view) = crate::vfs::test_view();
    let base = format!("/data/unlink-walk-{}", std::process::id());
    let host = view.join("data").join(base.trim_start_matches("/data/"));
    std::fs::create_dir_all(host.join("denied")).unwrap();
    std::fs::create_dir_all(host.join("allowed")).unwrap();
    let record = |suffix: &str, uid, mode| {
        let path = CString::new(host.join(suffix).as_os_str().as_encoded_bytes()).unwrap();
        super::super::attrs::record(
            super::super::attrs::Host::Path(&path),
            || format!("{base}/{suffix}"),
            super::super::attrs::Attr {
                uid: Some(uid),
                gid: Some(2000),
                mode: Some(mode),
            },
        );
    };
    record("denied", 1000, 0o700);
    record("allowed", 3000, 0o777);
    std::os::unix::fs::symlink(format!("{base}/allowed"), host.join("denied/link")).unwrap();
    std::fs::write(host.join("allowed/victim"), b"owned").unwrap();
    let mut id = super::super::cred::Identity::default();
    id.uid = [3000; 4];
    id.gid = [3000; 4];
    id.cap_eff = 0;
    let invoke = |fd, path: &str, flags| {
        let path = CString::new(path).unwrap();
        unlinkat_as([fd as u64, path.as_ptr() as u64, flags, 0, 0, 0], &id)
    };
    assert_eq!(
        invoke(
            crate::vfs::LINUX_AT_FDCWD,
            &format!("{base}/denied/link/victim"),
            0
        ),
        -crate::errno::EACCES as i64
    );
    assert_eq!(
        invoke(
            crate::vfs::LINUX_AT_FDCWD,
            &format!("{base}/denied/../allowed/victim"),
            0
        ),
        -crate::errno::EACCES as i64
    );
    assert!(host.join("allowed/victim").is_file());
    std::fs::create_dir(host.join("denied/nested")).unwrap();
    record("denied/nested", 3000, 0o777);
    std::fs::write(host.join("denied/nested/victim"), b"owned").unwrap();
    let fd = std::fs::File::open(host.join("denied/nested")).unwrap();
    super::super::fdtab::publish_guest(fd.as_raw_fd()).unwrap();
    assert_eq!(
        invoke(fd.as_raw_fd(), "victim", 0),
        0,
        "dirfd access does not search ancestors above its base"
    );
    use std::os::fd::IntoRawFd;
    assert_eq!(
        super::super::fs::close([fd.into_raw_fd() as u64, 0, 0, 0, 0, 0]),
        0
    );
    record("allowed", 3000, 0o555);
    assert_eq!(
        invoke(
            crate::vfs::LINUX_AT_FDCWD,
            &format!("{base}/allowed/victim"),
            0
        ),
        -crate::errno::EACCES as i64
    );
    assert_eq!(
        invoke(
            crate::vfs::LINUX_AT_FDCWD,
            &format!("{base}/allowed/missing"),
            0
        ),
        -crate::errno::ENOENT as i64
    );
    std::fs::remove_dir_all(&host).unwrap();
    println!("UNLINK_DIRFD_NATIVE_NAMESPACE_EXECUTED");
}
#[test]
fn unlink_sticky_checks_symlink_owner_and_rmdir() {
    use std::ffi::CString;
    let (_guard, view) = crate::vfs::test_view();
    let base = format!("/data/unlink-sticky-{}", std::process::id());
    let host = view.join("data").join(base.trim_start_matches("/data/"));
    std::fs::create_dir_all(&host).unwrap();
    let record = |suffix: &str, uid, mode| {
        let path = CString::new(host.join(suffix).as_os_str().as_encoded_bytes()).unwrap();
        super::super::attrs::record(
            super::super::attrs::Host::Path(&path),
            || {
                if suffix.is_empty() {
                    base.clone()
                } else {
                    format!("{base}/{suffix}")
                }
            },
            super::super::attrs::Attr {
                uid: Some(uid),
                gid: Some(2000),
                mode: Some(mode),
            },
        );
    };
    record("", 1000, 0o1777);
    std::fs::write(host.join("target"), b"owned").unwrap();
    record("target", 3000, 0o600);
    std::os::unix::fs::symlink("target", host.join("link")).unwrap();
    record("link", 2000, 0o777);
    let mut id = super::super::cred::Identity::default();
    id.uid = [3000; 4];
    id.gid = [3000; 4];
    id.cap_eff = 0;
    let link = CString::new(format!("{base}/link")).unwrap();
    let args = [
        crate::vfs::LINUX_AT_FDCWD as u64,
        link.as_ptr() as u64,
        0,
        0,
        0,
        0,
    ];
    assert_eq!(unlinkat_as(args, &id), -EPERM);
    assert!(host.join("link").symlink_metadata().is_ok());
    id.uid[3] = 2000;
    assert_eq!(unlinkat_as(args, &id), 0);
    assert!(host.join("target").is_file());
    std::fs::create_dir(host.join("dir")).unwrap();
    record("dir", 4000, 0o700);
    let dir = CString::new(format!("{base}/dir")).unwrap();
    let args = [
        crate::vfs::LINUX_AT_FDCWD as u64,
        dir.as_ptr() as u64,
        AT_REMOVEDIR,
        0,
        0,
        0,
    ];
    assert_eq!(unlinkat_as(args, &id), -EPERM);
    id.cap_eff = 1 << 3;
    assert_eq!(unlinkat_as(args, &id), 0);
    std::fs::remove_dir_all(&host).unwrap();
}
#[test]
fn quotactl_answers_for_filesystems_without_quotas() {
    use super::quotas_off;
    let _guard = crate::vfs::test_view();
    let call = |cmd: u64, kind: u64, special: Option<&std::ffi::CStr>| {
        let special = special.map_or(0, |s| s.as_ptr() as u64);
        quotactl([(0x80_0000 | cmd) << 8 | kind, special, 0, 0, 0, 0])
    };
    let (sync, get) = (1, 7);
    assert_eq!(call(sync, 0, None), 0);
    assert_eq!(call(get, 0, None), -(errno::ENODEV as i64));
    assert_eq!(call(get, 3, None), -(EINVAL as i64));
    assert_eq!(call(get, 0, Some(c"/data/no-device")), -(ENOENT as i64));
    assert_eq!(call(get, 0, Some(c"/data")), -(errno::ENOTBLK as i64));

    let user = super::super::cred::Identity {
        uid: [10001; 4],
        cap_eff: 0,
        ..super::super::cred::current()
    };
    let root = super::super::cred::Identity {
        cap_eff: u64::MAX,
        ..user.clone()
    };
    let (get, set) = (0x80_0007, 0x80_0008);
    assert_eq!(quotas_off(get, 0, 10001, &user), -(errno::ESRCH as i64));
    assert_eq!(quotas_off(get, 0, 10002, &user), -EPERM);
    assert_eq!(quotas_off(get, 0, 10002, &root), -(errno::ESRCH as i64));
    assert_eq!(quotas_off(set, 0, 10001, &user), -EPERM);
    assert_eq!(quotas_off(0x80_0010, 0, 0, &root), -(EINVAL as i64));
}

/// An open that skips the directory's lock must see the creation begin.
#[test]
fn mknod_creates_under_its_directorys_creation_lock() {
    use std::ffi::CString;
    let (_guard, view) = crate::vfs::test_view();
    let name = format!("mknod-lock-{}", std::process::id());
    let host = view.join("data").join(&name);
    std::fs::create_dir_all(&host).unwrap();
    let stat = {
        let path = CString::new(host.as_os_str().as_encoded_bytes()).unwrap();
        super::super::attrs::host_stat(super::super::attrs::Host::Path(&path)).unwrap()
    };
    let cwd = crate::vfs::LINUX_AT_FDCWD as u64;
    for (name, kind) in [("file", libc::S_IFREG), ("fifo", libc::S_IFIFO)] {
        let quiet = super::super::attrs::Quiet::of(&stat).unwrap();
        let path = CString::new(format!("/data/mknod-lock-{}/{name}", std::process::id()));
        let path = path.unwrap();
        let mode = kind as u64 | 0o640;
        assert_eq!(mknodat([cwd, path.as_ptr() as u64, mode, 0, 0, 0]), 0);
        assert!(!quiet.kept(), "{name}");
        assert!(super::super::attrs::Quiet::of(&stat).is_some(), "{name}");
    }
    std::fs::remove_dir_all(&host).unwrap();
}
#[test]
fn creation_and_rename_check_the_directories_they_change() {
    use std::ffi::CString;
    let (_guard, view) = crate::vfs::test_view();
    let base = format!("/data/create-dac-{}", std::process::id());
    let host = view.join("data").join(base.trim_start_matches("/data/"));
    let make = |suffix: &str, uid, mode| {
        std::fs::create_dir_all(host.join(suffix)).unwrap();
        let path = CString::new(host.join(suffix).as_os_str().as_encoded_bytes()).unwrap();
        super::super::attrs::record(
            super::super::attrs::Host::Path(&path),
            || format!("{base}/{suffix}"),
            super::super::attrs::Attr {
                uid: Some(uid),
                gid: Some(uid),
                mode: Some(mode),
            },
        );
    };
    make("root", 0, 0o755);
    make("shut", 0, 0o700);
    make("shut/open", 0, 0o777);
    make("sticky", 0, 0o1777);
    make("own", 3000, 0o700);
    make("own/theirs", 0, 0o755);
    make("own/sub", 3000, 0o700);
    for file in ["root/f", "shut/open/f", "sticky/f", "own/f"] {
        std::fs::write(host.join(file), b"").unwrap();
    }
    let mut id = super::super::cred::Identity::default();
    id.uid = [3000; 4];
    id.gid = [3000; 4];
    id.cap_eff = 0;
    let c = |name: &str| CString::new(format!("{base}/{name}")).unwrap();
    let cwd = crate::vfs::LINUX_AT_FDCWD as u64;
    let mkdir = |name: &str| mkdirat_as([cwd, c(name).as_ptr() as u64, 0o700, 0, 0, 0], &id);
    let mkfifo = |name: &str| {
        let mode = libc::S_IFIFO as u64 | 0o600;
        mknodat_as([cwd, c(name).as_ptr() as u64, mode, 0, 0, 0], &id)
    };
    let symlink = |name: &str| {
        symlinkat_as(
            [
                c("x").as_ptr() as u64,
                cwd,
                c(name).as_ptr() as u64,
                0,
                0,
                0,
            ],
            &id,
        )
    };
    let link = |old: &str, new: &str| {
        let (old, new) = (c(old), c(new));
        linkat_as(
            [cwd, old.as_ptr() as u64, cwd, new.as_ptr() as u64, 0, 0],
            &id,
        )
    };
    let rename = |old: &str, new: &str, flags| {
        let (old, new) = (c(old), c(new));
        renameat2_as(
            [cwd, old.as_ptr() as u64, cwd, new.as_ptr() as u64, flags, 0],
            &id,
        )
    };
    let (eacces, eexist) = (
        -(crate::errno::EACCES as i64),
        -(crate::errno::EEXIST as i64),
    );
    for directory in ["root", "shut/open"] {
        let new = format!("{directory}/new");
        assert_eq!(mkdir(&new), eacces, "{directory}");
        assert_eq!(mkfifo(&new), eacces, "{directory}");
        assert_eq!(symlink(&new), eacces, "{directory}");
        assert_eq!(link("own/f", &new), eacces, "{directory}");
        assert_eq!(rename("own/f", &new, 0), eacces, "{directory}");
        assert_eq!(
            rename(&format!("{directory}/f"), "own/new", 0),
            eacces,
            "{directory}"
        );
    }
    // An existing name is EEXIST before its directory's permissions.
    assert_eq!(mkdir("root/f"), eexist);
    assert_eq!(symlink("root/f"), eexist);
    assert_eq!(link("own/f", "root/f"), eexist);
    assert_eq!(rename("own/f", "root/f", RENAME_NOREPLACE), eexist);
    assert_eq!(rename("own/f", "root/f", 0), eacces);
    // Another's entry in a sticky directory neither leaves nor is replaced.
    assert_eq!(rename("sticky/f", "sticky/g", 0), -EPERM);
    assert_eq!(rename("own/f", "sticky/f", 0), -EPERM);
    // A directory keeps its parent unless it can be written.
    assert_eq!(rename("own/theirs", "own/sub/theirs", 0), eacces);
    assert_eq!(rename("own/theirs", "own/renamed", 0), 0);
    assert_eq!(rename("own/f", "own/sub", RENAME_EXCHANGE), 0);
    assert_eq!(rename("own/f", "own/sub", RENAME_EXCHANGE), 0);
    for name in ["own/sub/.", "own/sub/.."] {
        assert_eq!(rename(name, "own/new", 0), -(crate::errno::EBUSY as i64));
    }
    assert_eq!(rename("own/missing", "root/new", 0), -(ENOENT as i64));
    assert_eq!(mkdir("own/made"), 0);
    assert_eq!(mkfifo("own/fifo"), 0);
    assert_eq!(symlink("sticky/link"), 0);
    assert_eq!(link("own/f", "own/link"), 0);
    assert_eq!(rename("own/f", "sticky/new", 0), 0);
    std::fs::remove_dir_all(&host).unwrap();
}
/// What a walk remembers of a directory goes with each change of it.
#[test]
fn walks_see_directories_replaced_moved_and_changed() {
    let (_guard, view) = crate::vfs::test_view();
    let name = format!("walks-{}", std::process::id());
    for (guest, host) in [("/data", "data"), ("/dev", "run/dev")] {
        check_walks(&format!("{guest}/{name}"), &view.join(host).join(&name));
    }
}
fn check_walks(base: &str, host: &std::path::Path) {
    use std::ffi::CString;
    let root = super::super::cred::Identity {
        cap_eff: !0,
        ..Default::default()
    };
    let user = super::super::cred::Identity {
        uid: [3000; 4],
        gid: [3000; 4],
        cap_eff: 0,
        ..Default::default()
    };
    let c = |name: &str| CString::new(format!("{base}/{name}")).unwrap();
    let cwd = crate::vfs::LINUX_AT_FDCWD as u64;
    let mkdir = |name: &str| {
        let path = c(name);
        assert_eq!(
            mkdirat_as([cwd, path.as_ptr() as u64, 0o755, 0, 0, 0], &root),
            0
        );
    };
    let chmod = |name: &str, mode| {
        let path = c(name);
        assert_eq!(
            fchmodat_as([cwd, path.as_ptr() as u64, mode, 0, 0, 0], &root),
            0
        );
    };
    let rename = |old: &str, new: &str, flags| {
        let (old, new) = (c(old), c(new));
        let args = [cwd, old.as_ptr() as u64, cwd, new.as_ptr() as u64, flags, 0];
        assert_eq!(renameat2_as(args, &root), 0);
    };
    // Whether the user can make a name in a/b/c, which walks a and a/b.
    let make = || {
        let path = c("a/b/c/new");
        let made = mkdirat_as([cwd, path.as_ptr() as u64, 0o700, 0, 0, 0], &user);
        if made == 0 {
            let args = [cwd, path.as_ptr() as u64, 0x200, 0, 0, 0];
            assert_eq!(unlinkat_as(args, &root), 0);
        }
        made
    };
    let eacces = -(crate::errno::EACCES as i64);
    mkdir("");
    for name in ["a", "a/b", "a/b/c", "shut", "shut/b", "shut/b/c"] {
        mkdir(name);
    }
    chmod("a/b/c", 0o777);
    chmod("shut/b/c", 0o777);
    chmod("shut", 0o700);
    assert_eq!((make(), make()), (0, 0));
    // Its mode, by the guest and by a host process.
    chmod("a", 0o700);
    assert_eq!(make(), eacces);
    chmod("a", 0o711);
    assert_eq!(make(), 0);
    let host_chmod = |mode| {
        aim_storage::guest_inode::change(
            &host.join("a/b"),
            aim_storage::guest_inode::GuestInode {
                mode: Some(mode),
                ..Default::default()
            },
        )
        .unwrap()
    };
    host_chmod(0o700);
    assert_eq!(make(), eacces);
    host_chmod(0o755);
    assert_eq!(make(), 0);
    // Its owner.
    chmod("a/b", 0o700);
    assert_eq!(make(), eacces);
    let path = c("a/b");
    assert_eq!(
        fchownat_as([cwd, path.as_ptr() as u64, 3000, 3000, 0, 0], &root),
        0
    );
    assert_eq!(make(), 0);
    // Another directory at its name.
    rename("a", "shut", RENAME_EXCHANGE);
    assert_eq!(make(), eacces);
    rename("shut", "a", RENAME_EXCHANGE);
    assert_eq!(make(), 0);
    rename("a", "moved", 0);
    assert_eq!(make(), -(ENOENT as i64));
    rename("shut", "a", 0);
    assert_eq!(make(), eacces);
    chmod("a", 0o755);
    assert_eq!(make(), 0);
    // Removed and made again, or a link instead.
    std::fs::remove_dir(host.join("a/b/c")).unwrap();
    let path = c("a/b");
    assert_eq!(
        unlinkat_as([cwd, path.as_ptr() as u64, 0x200, 0, 0, 0], &root),
        0
    );
    assert_eq!(make(), -(ENOENT as i64));
    let (target, link) = (c("moved/b"), c("a/b"));
    assert_eq!(
        symlinkat_as(
            [target.as_ptr() as u64, cwd, link.as_ptr() as u64, 0, 0, 0],
            &root
        ),
        0
    );
    assert_eq!(make(), 0);
    chmod("moved", 0o700);
    assert_eq!(make(), eacces);
    std::fs::remove_dir_all(host).unwrap();
}
/// A chmod to the mode a file has still moves its ctime.
#[test]
fn chmod_to_the_same_mode_moves_the_ctime() {
    use std::ffi::CString;
    let (_guard, _view) = crate::vfs::test_view();
    let path = CString::new(format!("/data/same-mode-{}", std::process::id())).unwrap();
    let cwd = crate::vfs::LINUX_AT_FDCWD as u64;
    assert_eq!(mkdirat([cwd, path.as_ptr() as u64, 0o700, 0, 0, 0]), 0);
    let stat = || super::super::fs::stat_at(cwd as i32, path.to_bytes(), 0).unwrap();
    let time = |st: &libc::stat| (st.st_ctime, st.st_ctime_nsec);
    let mut last = stat();
    for mode in [0o2771, 0o2771, 0o2771] {
        assert_eq!(fchmodat([cwd, path.as_ptr() as u64, mode, 0, 0, 0]), 0);
        let new = stat();
        assert_eq!(new.st_mode as u64 & 0o7777, mode);
        assert!(time(&new) > time(&last));
        last = new;
    }
    let args = [cwd, path.as_ptr() as u64, 0x200, 0, 0, 0];
    assert_eq!(unlinkat(args), 0);
}
#[test]
fn sticky_directory_requires_owner_or_fowner_capability() {
    let mut parent: libc::stat = unsafe { std::mem::zeroed() };
    parent.st_mode = libc::S_IFDIR | 0o1777;
    parent.st_uid = 1000;
    let mut target: libc::stat = unsafe { std::mem::zeroed() };
    target.st_uid = 2000;
    let mut id = super::super::cred::Identity::default();
    id.cap_eff = 0;
    id.uid = [3000; 4];
    assert!(!sticky_permits(&parent, &target, &id));
    id.uid[3] = 1000;
    assert!(sticky_permits(&parent, &target, &id));
    id.uid[3] = 2000;
    assert!(sticky_permits(&parent, &target, &id));
    id.uid[3] = 3000;
    id.cap_eff = 1 << 1;
    assert!(!sticky_permits(&parent, &target, &id));
    id.cap_eff = 1 << 3;
    assert!(sticky_permits(&parent, &target, &id));
}
#[test]
fn directory_dac_uses_fs_ids_groups_and_capabilities() {
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    st.st_mode = libc::S_IFDIR | 0o750;
    st.st_uid = 1000;
    st.st_gid = 2000;
    let mut id = super::super::cred::Identity::default();
    id.uid = [1001; 4];
    id.gid = [2001; 4];
    id.cap_eff = 0;
    assert!(!directory_permits(&st, 3, &id));
    id.groups.push(2000);
    assert!(directory_permits(&st, 1, &id));
    assert!(!directory_permits(&st, 3, &id));
    id.uid[3] = 1000;
    assert!(directory_permits(&st, 3, &id));
    id.uid[3] = 0;
    st.st_mode = libc::S_IFDIR;
    assert!(!directory_permits(&st, 3, &id));
    id.cap_eff = 1 << 2;
    assert!(directory_permits(&st, 1, &id));
    assert!(!directory_permits(&st, 3, &id));
    id.cap_eff = 1 << 1;
    assert!(directory_permits(&st, 3, &id));
}
