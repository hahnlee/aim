use super::*;
use crate::paths::Layout;

/// SetupCgroups mounts a v1 hierarchy over its mount point; init.rc's
/// mkdir, copy, write and rmdir on it are the kernel's.
#[test]
fn v1_hierarchies_mount_with_their_groups_and_control_files() {
    use aim_storage::cgroup_v1::Controller;
    let directory =
        std::env::temp_dir().join(format!("aim-cgroup-v1-setup-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&directory);
    std::fs::create_dir_all(directory.join("image")).unwrap();
    let layout = Layout::new(
        directory.join("image"),
        directory.join("data"),
        Some(directory.join("run")),
    );
    layout.prepare().unwrap();
    let mut fs = FsOps::new(layout.path_map(), layout.runtime.clone(), true);
    let hierarchy = crate::fsops::CgroupV1 {
        controller: Controller::Cpuset,
        path: "/dev/cpuset".into(),
        mode: 0o755,
        uid: 1000,
        gid: 1000,
        host: layout.cgroup_v1_dir(Controller::Cpuset),
    };
    fs.mount_cgroup_v1(&hierarchy).unwrap();
    let root = layout.cgroup_v1_dir(Controller::Cpuset);
    // The mount point keeps Mkdir's owner; the new root is root's.
    let point = crate::guest_inode::read(&layout.runtime.join("dev/cpuset"))
        .unwrap()
        .unwrap();
    assert_eq!((point.uid, point.gid), (Some(1000), Some(1000)));
    let mounted = crate::guest_inode::read(&root).unwrap().unwrap();
    assert_eq!(
        (mounted.uid, mounted.gid, mounted.mode),
        (Some(0), Some(0), Some(0o755))
    );
    assert!(
        fs.map
            .to_file_text()
            .contains(&format!("cgroup:cpuset\t/dev/cpuset\t{}\n", root.display()))
    );
    fs.mkdir("/dev/cpuset/background", None, None, None)
        .unwrap();
    let group = root.join("background");
    assert_eq!(
        aim_storage::kernfs::read_to_string(group.join("cpus")).unwrap(),
        "\n"
    );
    let tasks = aim_storage::kernfs::attrs(&group.join("tasks")).unwrap();
    assert_eq!(tasks.mode, Some(0o644));
    fs.copy("/dev/cpuset/cpus", "/dev/cpuset/background/cpus")
        .unwrap();
    assert_eq!(
        aim_storage::kernfs::read_to_string(group.join("cpus")).unwrap(),
        aim_storage::kernfs::read_to_string(root.join("cpus")).unwrap()
    );
    // The root's cpus are the kernel's, and cgroupfs makes no files.
    assert!(fs.write("/dev/cpuset/cpus", "0").is_err());
    assert!(fs.write("/dev/cpuset/background/extra", "1").is_err());
    assert!(!group.join("extra").exists());
    assert!(fs.remove("/dev/cpuset/background/cpus", false).is_err());
    fs.remove("/dev/cpuset/background", true).unwrap();
    assert!(!group.exists());
    assert!(fs.remove("/dev/cpuset", true).is_err());
    std::fs::remove_dir_all(directory).unwrap();
}

#[test]
fn setup_cgroups_applies_configured_owner_to_mounted_root_before_children() {
    use std::os::unix::fs::MetadataExt;
    let directory =
        std::env::temp_dir().join(format!("aim-cgroup-setup-{}", std::process::id()));
    std::fs::create_dir_all(directory.join("image")).unwrap();
    let layout = Layout::new(
        directory.join("image"),
        directory.join("data"),
        Some(directory.join("run")),
    );
    layout.prepare().unwrap();
    let mut fs = FsOps::new(layout.path_map(), layout.runtime.clone(), true);
    fs.mount("cgroup2", "none", "/sys/fs/cgroup", &[]).unwrap();
    let root = layout.cgroup_dir();
    let before = std::fs::metadata(&root).unwrap();
    let mounted = crate::guest_inode::read(&root).unwrap().unwrap();
    assert_eq!(
        (mounted.uid, mounted.gid, mounted.mode),
        (Some(0), Some(0), Some(0o755))
    );
    setup_cgroup_hierarchy(&mut fs, "/sys/fs/cgroup", 0o775, 1000, 1000).unwrap();
    let after = std::fs::metadata(&root).unwrap();
    assert_eq!((before.dev(), before.ino()), (after.dev(), after.ino()));
    for suffix in ["", "apps", "system"] {
        let inode = crate::guest_inode::read(&root.join(suffix))
            .unwrap()
            .unwrap();
        assert_eq!(
            (inode.uid, inode.gid, inode.mode),
            (Some(1000), Some(1000), Some(0o775))
        );
    }
    let records = &fs.attrs()[1..];
    assert_eq!(
        records
            .iter()
            .filter(|record| record.mode == Some(0o775))
            .map(|record| record.guest.as_str())
            .collect::<Vec<_>>(),
        [
            "/sys/fs/cgroup",
            "/sys/fs/cgroup/cgroup.procs",
            "/sys/fs/cgroup/apps",
            "/sys/fs/cgroup/apps/cgroup.procs",
            "/sys/fs/cgroup/system",
            "/sys/fs/cgroup/system/cgroup.procs"
        ]
    );
    for suffix in ["", "apps", "system"] {
        assert!(!root.join(suffix).join("cgroup.procs").exists());
        assert!(aim_storage::kernfs::attrs(&root.join(suffix).join("cgroup.procs")).is_ok());
        assert!(!root.join(suffix).join("cgroup.freeze").exists());
    }
    setup_cgroup_hierarchy(&mut fs, "/sys/fs/cgroup", 0o750, 2100, 2200).unwrap();
    for suffix in ["", "apps", "system"] {
        for entry in [root.join(suffix), root.join(suffix).join("cgroup.procs")] {
            let inode = if entry.is_dir() {
                crate::guest_inode::read(&entry).unwrap().unwrap()
            } else {
                aim_storage::kernfs::attrs(&entry).unwrap()
            };
            assert_eq!(
                (inode.uid, inode.gid, inode.mode),
                (Some(2100), Some(2200), Some(0o750))
            );
        }
    }
    std::fs::remove_dir_all(directory).unwrap();
}
