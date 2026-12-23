#[test]
fn maps_hide_kernel_tables_but_keep_guest_aliases() {
    use crate::sys::mem::PAGE;
    let (_view, root) = crate::vfs::test_view();
    let dir = root.join("proc-mapping-table");
    std::fs::create_dir(&dir).unwrap();
    let record = aim_storage::process_record::Record::reserve(&dir, PAGE).unwrap();
    let base = record.address();
    let alias = crate::patch::vm::alias(base, PAGE, None, libc::PROT_READ).unwrap();
    let maps = super::vmas();
    let clipped = super::vmas_in(base, base + PAGE);
    // The walk steps over the table and keeps both its neighbours.
    let kernel = aim_storage::kernfs::kernel_mappings();
    let (lo, hi) = kernel.above(base).unwrap();
    let (lo, hi) = (lo - 4 * PAGE, hi + 4 * PAGE);
    let bounds = |r: super::vmmap::Region| (r.start, r.end);
    let stepped: Vec<_> = super::vmmap::guest_regions(lo, hi, &kernel)
        .map(bounds)
        .collect();
    let filtered: Vec<_> = super::vmmap::regions(lo, hi)
        .filter(|r| !kernel.contain(r.start, r.end))
        .map(bounds)
        .collect();
    drop(kernel);
    // SAFETY: only the test alias is released here.
    unsafe { libc::munmap(alias as *mut _, PAGE as usize) };
    drop(record);
    aim_storage::kernfs::retire(&dir).unwrap();
    std::fs::remove_dir(dir).unwrap();
    let visible = |addr| {
        maps.iter()
            .any(|v| (v.region.start..v.region.end).contains(&addr))
    };
    assert!(!visible(base));
    assert!(visible(alias));
    assert!(clipped.is_empty());
    assert_eq!(stepped, filtered);
}

#[test]
fn full_map_keeps_a_region_crossing_the_arena_probe_whole() {
    use crate::sys::{arena, mem::PAGE};
    let (_view, _) = crate::vfs::test_view();
    let start = arena::map_anon(2 * PAGE, libc::PROT_READ).unwrap();
    let probe = start + PAGE;
    let left = super::whole_regions(start, probe);
    let right = super::whole_regions(probe, start + 2 * PAGE);
    let regions = super::vmas_with_probe(probe);
    // SAFETY: release only our two-page mapping.
    unsafe { libc::munmap(start as *mut _, (2 * PAGE) as usize) };
    assert!(left.is_none() && right.is_none());
    let mut overlapping = regions
        .iter()
        .map(|v| &v.region)
        .filter(|r| r.start < probe + PAGE && start < r.end);
    let region = overlapping.next().unwrap();
    assert!(region.start <= start && region.end >= probe + PAGE);
    assert!(overlapping.next().is_none());
}

#[test]
fn full_map_keeps_host_and_guest_regions_in_address_order() {
    use crate::sys::{arena, mem::PAGE};
    let (_view, _) = crate::vfs::test_view();
    let local = 0u8;
    let host = std::ptr::addr_of!(local) as u64;
    let guest = arena::map_anon(PAGE, libc::PROT_READ).unwrap();
    let regions = super::vmas();
    // SAFETY: release only the test mapping.
    unsafe { libc::munmap(guest as *mut _, PAGE as usize) };
    assert!(
        regions
            .windows(2)
            .all(|w| w[0].region.end <= w[1].region.start)
    );
    for address in [host, guest] {
        assert!(
            regions
                .iter()
                .any(|v| (v.region.start..v.region.end).contains(&address))
        );
    }
}

#[test]
fn mapping_uses_the_captured_path_while_fd_links_follow_renames() {
    use std::os::fd::AsRawFd;
    let (_view, dir) = crate::vfs::test_view();
    let old = dir.join("data/mapping-original");
    let new = dir.join("data/mapping-renamed");
    let file = std::fs::File::create(&old).unwrap();
    let fd = file.as_raw_fd();
    let (key, _) = super::FileStat::of_fd(fd).unwrap();
    let host = crate::xrt::fd_path(fd).unwrap();
    let original = super::fd_guest_path(fd).unwrap();
    std::fs::rename(&old, &new).unwrap();
    assert_eq!(
        super::fd_guest_path_known(fd, Some((&key, &host))).unwrap(),
        original
    );
    assert!(
        super::fd_guest_path(fd)
            .unwrap()
            .ends_with("/mapping-renamed")
    );
    std::fs::remove_file(new).unwrap();
}

/// /proc/sys/fs/inotify/max_queued_events is the limit the queue keeps.
#[test]
fn inotify_max_queued_events_is_the_queue_limit() {
    assert!(matches!(
        super::sys_node("fs/inotify/max_queued_events"),
        Some(super::Node::File(bytes)) if bytes == b"16384\n"
    ));
}

#[test]
fn boot_id_uses_the_authenticated_generation_record() {
    if super::super::fdtab::isolated_kernel_test(
        "sys::procfs::tests::boot_id_uses_the_authenticated_generation_record",
    ) {
        return;
    }
    let (_view, _root) = crate::vfs::test_view();
    let runtime = crate::vfs::runtime_dir().unwrap();
    let table = runtime.join("identity/by-pid");
    std::fs::create_dir_all(&table).unwrap();
    let owner =
        aim_storage::process_namespace::ProcessIdentity::running_strict(std::process::id() as i32)
            .unwrap();
    let registration =
        aim_storage::process_namespace::InitRegistration::register(&table, owner, "boot-id-test")
            .unwrap();
    let boot_id = aim_storage::boot_id::BootId::generate(owner).unwrap();
    boot_id.publish(runtime).unwrap();
    let expected = format!("{}\n", boot_id.uuid).into_bytes();
    assert!(
        matches!(super::sys_node("kernel/random/boot_id"), Some(super::Node::File(bytes)) if bytes == expected)
    );
    assert!(
        matches!(super::sys_node("kernel/random/boot_id"), Some(super::Node::File(bytes)) if bytes == expected)
    );
    std::fs::remove_file(runtime.join("boot-id")).unwrap();
    assert!(super::sys_node("kernel/random/boot_id").is_none());
    registration.remove(&table).unwrap();
    assert!(matches!(
        super::sys_node("kernel/random/boot_id"),
        Some(super::Node::File(_))
    ));
}
#[test]
fn real_registered_process_mountinfo_uses_current_namespace_and_stable_clone_ids() {
    if super::super::fdtab::isolated_kernel_test(
        "sys::procfs::tests::real_registered_process_mountinfo_uses_current_namespace_and_stable_clone_ids",
    ) {
        return;
    }
    let (_view, root) = crate::vfs::test_view();
    let runtime = crate::vfs::runtime_dir().unwrap();
    let table = runtime.join("identity/by-pid");
    std::fs::create_dir_all(&table).unwrap();
    let bootstrap_id = crate::vfs::mount_namespace_id().unwrap();
    let bootstrap = aim_storage::mount_namespace::Namespace::open(runtime, &bootstrap_id).unwrap();
    let default = bootstrap.clone_to("actual-default-render").unwrap();
    let process =
        aim_storage::process_namespace::ProcessIdentity::running(unsafe { libc::getpid() })
            .unwrap();
    aim_storage::process_namespace::InitRegistration::register(&table, process, &bootstrap_id)
        .unwrap();
    aim_storage::process_namespace::register_init_signals(&table, process, 0).unwrap();
    aim_storage::process_namespace::InitRegistration::read(&table)
        .unwrap()
        .activate_pid_mapping(&table)
        .unwrap();
    super::super::cred::init(Default::default(), Some(table.clone()));
    aim_storage::process_namespace::register_mount_namespace(&table, process, default.id())
        .expect("actual current namespace receipt");
    crate::vfs::load_own_mounts(&format!("namespace-owner\t{}\n", default.id()))
        .expect("actual current namespace view");
    let child = std::process::Command::new("/bin/sleep")
        .arg("5")
        .spawn()
        .unwrap();
    struct Child(std::process::Child);
    impl Drop for Child {
        fn drop(&mut self) {
            if self.0.try_wait().ok().flatten().is_none() {
                let _ = self.0.kill();
            }
            let _ = self.0.wait();
        }
    }
    let child = Child(child);
    let child_identity =
        aim_storage::process_namespace::ProcessIdentity::running(child.0.id() as i32).unwrap();
    std::fs::write(
        table.join(child.0.id().to_string()),
        b"service\tactual-child\nuid\t0\ngid\t0\n",
    )
    .unwrap();
    aim_storage::process_namespace::register_mount_namespace(&table, child_identity, &bootstrap_id)
        .unwrap();
    let read_root = |pid: i32| {
        let path = std::ffi::CString::new(format!("/proc/{pid}/mountinfo")).unwrap();
        let fd = super::super::fs::openat([
            crate::vfs::LINUX_AT_FDCWD as u64,
            path.as_ptr() as u64,
            0,
            0,
            0,
            0,
        ]);
        assert!(fd >= 0, "actual mountinfo open {fd}");
        let mut bytes = vec![0u8; 65536];
        let n = super::super::fs::read([
            fd as u64,
            bytes.as_mut_ptr() as u64,
            bytes.len() as u64,
            0,
            0,
            0,
        ]);
        assert!(n > 0);
        assert_eq!(super::super::fs::close([fd as u64, 0, 0, 0, 0, 0]), 0);
        let text = std::str::from_utf8(&bytes[..n as usize]).unwrap();
        let fields = text
            .lines()
            .find_map(|line| {
                let fields: Vec<_> = line.split(' ').collect();
                (fields[4] == "/").then_some(fields)
            })
            .unwrap();
        (
            fields[0].parse::<u64>().unwrap(),
            fields[1].parse::<u64>().unwrap(),
        )
    };
    let init = read_root(1);
    let early = read_root(child.0.id() as i32);
    assert_ne!(init.0, early.0);
    assert_eq!(init.0, init.1);
    assert_eq!(early.0, early.1);
    assert_eq!(init, read_root(1));
    assert!(root.is_dir());
    drop(child);
}
use std::io::Write;
use std::process::{Command, Stdio};

/// A bind of `/data`'s directories (`/data_mirror`) shows `/data`'s
/// filesystem, not a tmpfs (#455); `/data_mirror` itself is a tmpfs.
#[test]
fn binds_of_a_block_area_show_its_filesystem() {
    let (_view, _) = crate::vfs::test_view();
    let table = super::mount_table(crate::vfs::mount_points().unwrap());
    let entry = |target: &str| {
        table
            .iter()
            .find(|(_, t, _, _)| t == target)
            .map(|(source, _, fstype, _)| (source.as_str(), fstype.as_str()))
    };
    assert_eq!(entry("/data"), Some(("/dev/block/by-name/data", "ext4")));
    assert_eq!(
        entry("/data_mirror/data_ce/null/0"),
        Some(("/dev/block/by-name/data", "ext4"))
    );
    assert_eq!(entry("/data_mirror"), Some(("tmpfs", "tmpfs")));
}

#[test]
fn mounts_symlink_opens_the_same_live_namespace_as_self_mounts() {
    let (_view, root) = crate::vfs::test_view();
    let read = |path: &str| {
        let fd = crate::sys::shared_files::opened(super::open(path, 0, libc::O_RDONLY).unwrap());
        assert!(fd >= 0, "{path}: errno {}", -fd);
        let mut bytes = vec![0u8; 65536];
        let length = crate::sys::fs::pread64([
            fd as u64,
            bytes.as_mut_ptr() as u64,
            bytes.len() as u64,
            0,
            0,
            0,
        ]);
        assert!(length >= 0);
        bytes.truncate(length as usize);
        assert_eq!(crate::sys::fs::close([fd as u64, 0, 0, 0, 0, 0]), 0);
        bytes
    };
    let before = read("/proc/mounts");
    assert_eq!(before, read("/proc/self/mounts"));
    let host = root.join("proc-mount-link-test");
    std::fs::create_dir_all(&host).unwrap();
    crate::vfs::add_mount(
        "/mnt/proc-link-test",
        host.clone(),
        crate::vfs::Area::Writable,
        "tmpfs",
        "tmpfs",
    )
    .unwrap();
    let after = read("/proc/mounts");
    assert_eq!(after, read("/proc/self/mounts"));
    assert_ne!(before, after);
    assert!(
        String::from_utf8(after)
            .unwrap()
            .contains(" /mnt/proc-link-test tmpfs ")
    );
    assert_eq!(
        super::readlink(b"/proc/mounts").unwrap().unwrap(),
        b"self/mounts"
    );
    assert_eq!(
        super::open("/proc/mounts", 1, libc::O_WRONLY),
        Some(-(crate::errno::EACCES as i64))
    );
    crate::vfs::remove_mount("/mnt/proc-link-test").unwrap();
    assert_eq!(read("/proc/mounts"), before);
    std::fs::remove_dir(host).unwrap();
}

#[test]
fn recorded_directory_stat_is_local_to_one_walk() {
    let (_guard, root) = crate::vfs::test_view();
    let host = root.join("recorded-directory");
    std::fs::create_dir(&host).unwrap();
    let lookup = |known| super::recorded("/sys/fs", (host.clone(), super::Area::Kernfs), known);
    let (_, stat) = lookup(None).unwrap();
    std::fs::remove_dir(&host).unwrap();
    assert_eq!(lookup(Some(&stat)).unwrap().1.st_ino, stat.st_ino);
    assert!(lookup(None).is_none());
    assert!(super::recorded("/sys/fs", (host, super::Area::Writable), Some(&stat)).is_none());
}

#[test]
fn sysfs_metadata_skips_listings_but_directory_reads_keep_them() {
    for path in [
        "/sys",
        "/sys/fs",
        "/sys/fs/selinux",
        "/sys/devices/system/cpu",
    ] {
        assert!(
            matches!(super::node_listed(path, false), Some(super::Node::Dir(entries)) if entries.is_empty()),
            "{path}"
        );
        assert!(
            matches!(super::node(path), Some(super::Node::Dir(entries)) if !entries.is_empty()),
            "{path}"
        );
    }
    assert!(super::node_listed("/sys/devices/system/cpu/cpu999999", false).is_none());
}

#[test]
fn proc_search_respects_recorded_modes_and_credential_selection() {
    use super::super::{attrs, cred};
    use std::os::unix::fs::PermissionsExt;
    let (_guard, root) = crate::vfs::test_view();
    let host = root.join("proc-search");
    let process = host.join(super::pid().to_string());
    let fds = host.join("self/fd");
    std::fs::create_dir_all(&fds).unwrap();
    std::fs::create_dir(&process).unwrap();
    for dir in [&host, &process, &fds] {
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    crate::vfs::add_mount("/proc", host.clone(), super::Area::Kernfs, "proc", "proc").unwrap();
    let id = cred::Identity {
        uid: [10101; 4],
        gid: [10101; 4],
        cap_eff: 1 << cred::CAP_DAC_READ_SEARCH,
        ..Default::default()
    };
    for path in ["/proc", "/proc/self", "/proc/self/fd"] {
        assert_eq!(
            super::stat(path, true).unwrap().unwrap().st_mode & 0o777,
            0o700
        );
        // No mode closes a process's own directories to it: Linux's
        // `proc_setattr` refuses one, `proc_fd_permission` ignores it.
        assert_eq!(
            attrs::search(path, &id, attrs::REAL, None),
            if path == "/proc" {
                Err(crate::errno::EACCES)
            } else {
                Ok(())
            }
        );
        assert_eq!(attrs::search(path, &id, attrs::FS, None), Ok(()));
    }
    assert_eq!(
        attrs::search("/proc/self/comm", &id, attrs::FS, None),
        Err(crate::errno::ENOTDIR)
    );
    crate::vfs::remove_mount("/proc").unwrap();
    std::fs::remove_dir_all(host).unwrap();
}

#[test]
fn stat_through_proc_fd_builds_no_directory_entries() {
    let (_view, _) = crate::vfs::test_view();
    let file = std::fs::File::open("/dev/null").unwrap();
    let fd = std::os::fd::AsRawFd::as_raw_fd(&file);
    super::super::fd_visibility::publish(fd, false).unwrap();
    let me = super::pid();
    let names = |node: Option<super::Node>| match node {
        Some(super::Node::Dir(entries)) => entries
            .iter()
            .map(|e| String::from_utf8_lossy(&e.name).into_owned())
            .collect::<Vec<_>>(),
        _ => panic!("not a directory"),
    };
    let link = super::stat("/proc/self", false).unwrap().unwrap();
    assert_eq!(link.st_mode & libc::S_IFMT, libc::S_IFLNK);
    let target = super::stat(&format!("/proc/{me}"), true).unwrap().unwrap();
    let followed = super::stat("/proc/self", true).unwrap().unwrap();
    assert_eq!(followed.st_ino, target.st_ino);
    assert_eq!(followed.st_mode, target.st_mode);
    let fds = format!("/proc/{me}/fd");
    assert!(names(super::node(&fds)).contains(&fd.to_string()));
    assert!(names(super::node("/proc")).contains(&me.to_string()));
    let process = format!("/proc/{me}");
    assert!(names(super::node(&process)).contains(&"fd".to_string()));
    for path in ["/proc", process.as_str(), fds.as_str()] {
        assert!(names(super::node_listed(path, false)).is_empty());
        let st = super::stat(path, true).unwrap().unwrap();
        assert_eq!(st.st_mode, libc::S_IFDIR | 0o555, "{path}");
    }
    super::super::fd_visibility::withdraw(fd).unwrap();
}

#[test]
fn guest_argv_skips_linux_run_options() {
    let argv = |s: &str| {
        s.split(' ')
            .map(|a| a.as_bytes().to_vec())
            .collect::<Vec<_>>()
    };
    let run = "/t/linux-run --root /r --path-map /m --inherit-env --binder b --stdio-null \
               --no-cache --trace /system/bin/servicemanager -v";
    assert_eq!(
        super::guest_argv(argv(run)),
        argv("/system/bin/servicemanager -v")
    );
    assert!(super::guest_argv(argv("/t/linux-run --root /r --fork-child 7")).is_empty());
    assert_eq!(
        super::guest_argv(argv("/bin/sh -c x")),
        argv("/bin/sh -c x")
    );
}

/// The host's gzip reads `/proc/config.gz` back verbatim.
#[test]
fn config_gz_is_gzip() {
    let big: String = super::system::KERNEL_CONFIG.repeat(200);
    for data in ["", super::system::KERNEL_CONFIG, big.as_str()] {
        let mut child = Command::new("gzip")
            .arg("-dc")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let gz = super::system::gzip_stored(data.as_bytes());
        child.stdin.take().unwrap().write_all(&gz).unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success());
        assert_eq!(out.stdout, data.as_bytes());
    }
}

/// An O_PATH descriptor keeps its own mount (open(2), d_path), whichever
/// others show the file and the process has used.
#[test]
fn an_o_path_descriptor_is_named_by_its_own_mount() {
    use crate::sys::fs::{O_PATH, close, openat};
    use crate::vfs::{Area, LINUX_AT_FDCWD, add_mount, bind_mount_recursive, remove_mount};
    let (_view, dir) = crate::vfs::test_view();
    let tmp = dir.canonicalize().unwrap().join("tmp");
    std::fs::create_dir_all(tmp.join("sub")).unwrap();
    add_mount("/data/tmp", tmp.clone(), Area::Writable, "tmpfs", "tmpfs").unwrap();
    bind_mount_recursive("/data/tmp", "/data/bound", tmp, Area::Writable, false).unwrap();
    let open = |dirfd: i32, path: &str| {
        let path = std::ffi::CString::new(path).unwrap();
        let fd = openat([dirfd as u64, path.as_ptr() as u64, O_PATH, 0, 0, 0]);
        assert!(fd >= 0, "{path:?}: {fd}");
        fd as i32
    };
    let link = |fd| super::fd_link(fd).unwrap();
    for mount in ["/data/tmp", "/data/bound", "/data/tmp"] {
        let top = open(LINUX_AT_FDCWD, mount);
        let below = open(top, "sub");
        assert_eq!(link(top), mount);
        assert_eq!(link(below), format!("{mount}/sub"));
        for fd in [top, below] {
            assert_eq!(close([fd as u64, 0, 0, 0, 0, 0]), 0);
        }
    }
    // Unmounted, the descriptor stays open.
    let fd = open(LINUX_AT_FDCWD, "/data/bound/sub");
    remove_mount("/data/bound").unwrap();
    assert_eq!(link(fd), "/data/tmp/sub");
    assert_eq!(close([fd as u64, 0, 0, 0, 0, 0]), 0);
    remove_mount("/data/tmp").unwrap();
}
