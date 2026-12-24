use super::*;
use crate::paths::Layout;

/// A layout in a fresh root, removed when the returned root is
/// dropped.
fn temp_layout(tag: &str) -> (aim_paths::Scratch, Layout) {
    let root = aim_paths::Scratch::new(&format!("dgi-fsops-{tag}"));
    let image = root.join("image");
    fs::create_dir_all(image.join("system/bin")).unwrap();
    std::os::unix::fs::symlink("/system/bin", image.join("bin")).unwrap();
    let layout = Layout::new(image, root.join("data"), Some(root.join("run")));
    layout.prepare().unwrap();
    (root, layout)
}

#[test]
fn metadata_updates_are_visible_between_writers() {
    let (_root, layout) = temp_layout("metadata");
    let table = layout.runtime.clone();
    let state = InodeState::open(&layout.runtime).unwrap();
    let mut first = FsOps::new(layout.path_map(), table.clone(), true);
    let mut second = FsOps::new(layout.path_map(), table.clone(), true);
    assert!(!table.join("fs-attrs").exists());
    state.epoch().store(7, Ordering::Release);
    let mut expected = String::new();
    for i in 0..3 {
        let writer = if i == 1 { &mut second } else { &mut first };
        writer.chmod(0o700 + i as u32, "/system/bin").unwrap();
        expected.push_str(&format!("/system/bin\t-\t-\t70{i}\n"));
        assert_eq!(state.attrs(), expected.as_bytes());
        assert_eq!(state.epoch().load(Ordering::Acquire), 8 + i as u64);
    }
}

/// The `/data` and `/cache` of a data volume that booted before.
#[test]
fn a_mode_the_host_has_is_not_written_again() {
    use std::os::unix::fs::MetadataExt;
    let (_root, layout) = temp_layout("same-mode");
    let mut ops = FsOps::new(layout.path_map(), layout.runtime.clone(), true);
    ops.mkdir("/data/again", Some(0o770), None, None).unwrap();
    let host = ops.resolve("/data/again", true).unwrap().host;
    let state = || {
        let m = fs::metadata(&host).unwrap();
        (m.mode() & 0o7777, m.ctime(), m.ctime_nsec())
    };
    let first = state();
    ops.mkdir("/data/again", Some(0o770), None, None).unwrap();
    ops.chmod(0o770, "/data/again").unwrap();
    assert_eq!(state(), first);
    ops.chmod(0o711, "/data/again").unwrap();
    assert_eq!(state().0, 0o711);
}

#[test]
fn init_storage_bind_and_slave_keep_explicit_namespace_relations() {
    let (_root, layout) = temp_layout("storage-propagation");
    let mut ops = FsOps::new(layout.path_map(), layout.runtime.clone(), true);
    ops.set_path_map_file(layout.path_map_file());
    ops.mkdir("/mnt/user", Some(0o755), None, None).unwrap();
    ops.mkdir("/mnt/user/0", Some(0o755), None, None).unwrap();
    ops.mount(
        "none",
        "/mnt/user/0",
        "/storage",
        &["bind".into(), "rec".into()],
    )
    .unwrap();
    let mut snapshot = fs::File::open(layout.path_map_file()).unwrap();
    let before = fs::read_to_string(layout.path_map_file()).unwrap();
    ops.mount("none", "none", "/storage", &["slave".into(), "rec".into()])
        .unwrap();
    let mut retained = String::new();
    std::io::Read::read_to_string(&mut snapshot, &mut retained).unwrap();
    assert_eq!(retained, before);
    // Later original init binds reorder map entries but retain all prior
    // namespace relationships and policies.
    ops.mkdir("/data/user_de", Some(0o755), None, None).unwrap();
    ops.mkdir("/data_mirror/metadata-test", Some(0o755), None, None)
        .unwrap();
    ops.mount(
        "none",
        "/data/user_de",
        "/data_mirror/metadata-test",
        &["bind".into(), "rec".into()],
    )
    .unwrap();
    let text = fs::read_to_string(layout.path_map_file()).unwrap();
    assert!(text.contains("bind-source\t/storage\t/mnt/user/0\n"));
    assert!(text.contains("propagation\t/storage\tslave\n"));
    let parsed = crate::paths::PathMap::parse_file_text(&text).unwrap();
    assert_eq!(parsed.to_file_text(), text);
}
#[test]
fn init_bind_mounts_become_path_map_entries() {
    let (_root, layout) = temp_layout("bind");
    let mut ops = FsOps::new(layout.path_map(), layout.runtime.clone(), true);
    ops.set_path_map_file(layout.path_map_file());
    ops.mkdir("/data/user_de", Some(0o711), None, None).unwrap();
    ops.mkdir("/data/user_de/0", Some(0o771), None, None)
        .unwrap();
    ops.mount("tmpfs", "tmpfs", "/data_mirror", &[]).unwrap();
    ops.mkdir("/data_mirror/data_de", None, None, None).unwrap();
    ops.mkdir("/data_mirror/data_de/null", None, None, None)
        .unwrap();
    let bind = ["bind".to_string(), "rec".to_string()];
    assert!(matches!(
        ops.mount("none", "/data/user_de", "/data_mirror/data_de/null", &bind)
            .unwrap(),
        Effect::Applied(_)
    ));
    let r = ops
        .map
        .resolve("/data_mirror/data_de/null/0", true)
        .unwrap();
    assert_eq!(r.host, layout.data.join("data/user_de/0"));
    // New processes read the entry from the file.
    let text = fs::read_to_string(layout.path_map_file()).unwrap();
    let map = PathMap::parse_file_text(&text).unwrap();
    let r = map.resolve("/data_mirror/data_de/null/0", true).unwrap();
    assert_eq!(r.host, layout.data.join("data/user_de/0"));
    // The mirror of /data/user holds user 0's CE storage, /data/data,
    // as vold's bind propagates to it on Android.
    ops.mkdir("/data/user", Some(0o511), None, None).unwrap();
    ops.mkdir("/data_mirror/data_ce", None, None, None).unwrap();
    ops.mkdir("/data_mirror/data_ce/null", None, None, None)
        .unwrap();
    ops.mount("none", "/data/user", "/data_mirror/data_ce/null", &bind)
        .unwrap();
    let r = ops
        .map
        .resolve("/data_mirror/data_ce/null/0/com.example", true)
        .unwrap();
    assert_eq!(r.host, layout.data.join("data/data/com.example"));
    assert!(layout.data.join("data/user/0").is_dir());
    // Linux permits an image bind while preserving its read-only view.
    assert!(matches!(
        ops.mount("none", "/system/bin", "/data_mirror/data_de/null", &bind)
            .unwrap(),
        Effect::Applied(_)
    ));
    let mounted = ops.map.resolve("/data_mirror/data_de/null", true).unwrap();
    assert_eq!(mounted.host, layout.image.join("system/bin"));
    assert_eq!(mounted.area, Area::ReadOnlyImage);
    assert!(
        ops.write(
            "/data_mirror/data_de/null/forbidden",
            "original image must remain unchanged"
        )
        .is_err()
    );
    assert!(!layout.image.join("system/bin/forbidden").exists());
}

#[test]
fn commands_act_on_mapped_areas() {
    let (_root, layout) = temp_layout("areas");
    let mut ops = FsOps::new(layout.path_map(), layout.runtime.clone(), true);
    assert!(matches!(
        ops.mkdir("/data/misc", Some(0o1771), Some(1000), Some(1000))
            .unwrap(),
        Effect::Applied(_)
    ));
    let meta = fs::metadata(layout.data.join("data/misc")).unwrap();
    assert_eq!(meta.permissions().mode() & 0o7777, 0o1771);
    ops.write("/data/misc/x", "hello").unwrap();
    assert_eq!(
        fs::read_to_string(layout.data.join("data/misc/x")).unwrap(),
        "hello"
    );
    ops.symlink("/proc/self/fd/0", "/dev/stdin").unwrap();
    assert_eq!(
        fs::read_link(layout.runtime.join("dev/stdin")).unwrap(),
        PathBuf::from("/proc/self/fd/0")
    );
    // Symlinks resolve relative to the guest root, through the image.
    assert!(matches!(
        ops.mkdir("/bin", None, None, None).unwrap(),
        Effect::NoOp(_)
    ));
    assert!(ops.mkdir("/system/newdir", None, None, None).is_err());
    assert!(ops.write("/system/x", "1").is_err());
    let recorded = ops.write("/proc/sys/vm/overcommit_memory", "1").unwrap();
    assert!(matches!(recorded, Effect::Recorded(_)));
    assert_eq!(
        aim_storage::kernfs::read_to_string(
            layout.kernfs_dir().join("proc/sys/vm/overcommit_memory")
        )
        .unwrap(),
        "1"
    );
    ops.chown(1036, Some(1036), "/data/misc/x").unwrap();
    // Owners of writable files are on their inodes, those of image
    // paths in the table.
    use crate::guest_inode::{GuestInode, read};
    assert_eq!(
        read(&layout.data.join("data/misc")).unwrap(),
        Some(GuestInode {
            uid: Some(1000),
            gid: Some(1000),
            mode: Some(0o1771)
        })
    );
    assert_eq!(
        read(&layout.data.join("data/misc/x")).unwrap(),
        Some(GuestInode {
            uid: Some(1036),
            gid: Some(1036),
            mode: None
        })
    );
    let journal = InodeState::open(&layout.runtime).unwrap();
    let table = std::str::from_utf8(journal.attrs()).unwrap();
    assert!(!table.contains("/data/"), "{table}");
    assert!(table.contains("\t0\t0\t755\n"), "{table}");
    // Each recording moved the layer's metadata generation.
    let state = InodeState::open(&layout.runtime).unwrap();
    assert!(state.epoch().load(Ordering::Acquire) >= 3);
    assert!(matches!(
        ops.mount("tmpfs", "tmpfs", "/mnt/x", &[]).unwrap(),
        Effect::Applied(_)
    ));
    assert!(layout.runtime.join("mnt/x").is_dir());
    // The cgroup v2 hierarchy and bpffs are areas of the path map.
    for (fs, target) in [("cgroup2", "/sys/fs/cgroup"), ("bpf", "/sys/fs/bpf")] {
        assert!(matches!(
            ops.mount(fs, "none", target, &[]).unwrap(),
            Effect::Applied(_)
        ));
    }
    assert!(matches!(
        ops.mkdir("/sys/fs/bpf/netd_shared", Some(0o755), None, None)
            .unwrap(),
        Effect::Applied(_)
    ));
    assert!(layout.bpf_dir().join("netd_shared").is_dir());
    // Init makes tracefs's instances; the layer has the files in them.
    ops.mount("tracefs", "tracefs", "/sys/kernel/tracing", &[])
        .unwrap();
    for root in ["/sys/kernel/tracing", "/sys/kernel/debug/tracing"] {
        ops.mkdir(
            &format!("{root}/instances/one"),
            Some(0o700),
            Some(1000),
            Some(1000),
        )
        .unwrap();
        ops.chown(1010, None, &format!("{root}/instances/one"))
            .unwrap();
        assert!(matches!(
            ops.write(&format!("{root}/instances/one/tracing_on"), "1"),
            Ok(Effect::NoOp(_))
        ));
        let made = layout.kernfs_dir().join("sys/kernel/tracing/instances/one");
        assert_eq!(fs::read_dir(&made).unwrap().count(), 0);
        assert_eq!(
            read(&made).unwrap(),
            Some(GuestInode {
                uid: Some(1010),
                gid: Some(1000),
                mode: Some(0o700)
            })
        );
        fs::remove_dir(made).unwrap();
    }
    ops.mount("configfs", "none", "/config", &[]).unwrap();
    assert!(matches!(
        ops.mkdir("/config/sdcardfs/extensions/1055", None, None, None)
            .unwrap(),
        Effect::NoOp(_)
    ));
    ops.add_unmounted_root("/dev/cpuctl", CGROUP_REASON);
    assert!(matches!(
        ops.write("/dev/cpuctl/top-app/cpu.shares", "1024").unwrap(),
        Effect::NoOp(_)
    ));
    assert!(!layout.runtime.join("dev/cpuctl").exists());
    assert!(matches!(
        ops.copy("/proc/cmdline", "/dev/urandom").unwrap(),
        Effect::NoOp(_)
    ));
    ops.remove("/data/misc/x", false).unwrap();
    assert!(!layout.data.join("data/misc/x").exists());
}
