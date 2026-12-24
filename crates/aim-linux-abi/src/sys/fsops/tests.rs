use std::ffi::CString;
use std::os::unix::ffi::OsStrExt;

use super::metadata::metadata_anchor;
use super::mode::fchmod_as;
use super::ownership::fchown_as;
use super::*;
use crate::sys::fs::{openat, stat_at};
use crate::vfs::LINUX_AT_FDCWD;

mod fd_metadata;
mod owners;

const AT: u64 = LINUX_AT_FDCWD as u64;

fn c(path: &str) -> CString {
    CString::new(path).unwrap()
}

/// (uid, gid, mode) the guest's stat shows.
fn owner(path: &str) -> (u32, u32, u32) {
    let st = stat_at(LINUX_AT_FDCWD, path.as_bytes(), AT_SYMLINK_NOFOLLOW).unwrap();
    (st.st_uid, st.st_gid, st.st_mode as u32 & 0o7777)
}

fn chown(path: &str, uid: u32, gid: u32) {
    let p = c(path);
    let flags = AT_SYMLINK_NOFOLLOW;
    let r = fchownat([AT, p.as_ptr() as u64, uid as u64, gid as u64, flags, 0]);
    assert_eq!(r, 0, "chown {path}");
}

fn chmod(path: &str, mode: u32) {
    let p = c(path);
    assert_eq!(fchmodat([AT, p.as_ptr() as u64, mode as u64, 0, 0, 0]), 0);
}

fn create(path: &str) {
    let p = c(path);
    let flags = 0o1 | 0o100 | 0o200 | 0o2000000; // O_WRONLY|O_CREAT|O_EXCL|O_CLOEXEC
    let fd = openat([AT, p.as_ptr() as u64, flags, 0o600, 0, 0]);
    assert!(fd >= 0, "create {path}: {fd}");
    // SAFETY: the fd just opened.
    assert_eq!(super::super::fs::close([fd as u64, 0, 0, 0, 0, 0]), 0);
}

#[test]
fn directory_nofollow_chown_preserves_current_owner_without_capabilities() {
    let (_guard, view) = crate::vfs::test_view();
    let host = view.join("data/nofollow-chown");
    std::fs::create_dir_all(&host).unwrap();
    let path = c("/data/nofollow-chown/.");
    let inode = CString::new(host.as_os_str().as_encoded_bytes()).unwrap();
    attrs::record_checked(
        Host::Path(&inode),
        || "/data/nofollow-chown".into(),
        Attr {
            uid: Some(1000),
            gid: Some(1000),
            mode: Some(0o775),
        },
    )
    .unwrap();
    let mut system = super::super::cred::Identity::default();
    system.uid = [1000; 4];
    system.gid = [1000; 4];
    system.cap_eff = 0;
    assert_eq!(
        fchownat_as(
            [AT, path.as_ptr() as u64, 1000, 1000, AT_SYMLINK_NOFOLLOW, 0],
            &system
        ),
        0
    );
    assert_eq!(owner("/data/nofollow-chown"), (1000, 1000, 0o775));
    std::fs::remove_dir_all(host).unwrap();
}

#[test]
fn mapped_cgroup_directory_dot_metadata_preserves_real_inode() {
    // A closed descriptor's /proc/self/fd entry is asserted gone, which
    // a test opening descriptors on another thread can refill at once.
    if super::super::fdtab::isolated_kernel_test(
        "sys::fsops::tests::mapped_cgroup_directory_dot_metadata_preserves_real_inode",
    ) {
        return;
    }
    let (_guard, view) = crate::vfs::test_view();
    let host = view.join("run/cgroup-dot");
    std::fs::create_dir_all(host.join("system/uid_1000")).unwrap();
    let host = host.canonicalize().unwrap();
    vfs::add_mount(
        "/sys/fs/cgroup",
        host.clone(),
        vfs::Area::Writable,
        "none",
        "cgroup2",
    )
    .unwrap();
    let proc_host = view.join("run/proc-dot");
    std::fs::create_dir_all(&proc_host).unwrap();
    vfs::add_mount(
        "/proc",
        proc_host.canonicalize().unwrap(),
        vfs::Area::Kernfs,
        "proc",
        "proc",
    )
    .unwrap();
    let path = c("/sys/fs/cgroup/system/uid_1000/.");
    let id = super::super::cred::Identity::default();
    let resolved = resolve_metadata(vfs::LINUX_AT_FDCWD, path.as_bytes(), true, &id).unwrap();
    let anchor = metadata_anchor(&resolved, true, false).unwrap();
    assert_eq!(
        fchmodat_as([AT, path.as_ptr() as u64, 0o750, 0, 0, 0], &id),
        0
    );
    let directory =
        CString::new(host.join("system/uid_1000").as_os_str().as_encoded_bytes()).unwrap();
    let fd = unsafe { libc::open(directory.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY) };
    assert!(fd >= 0);
    super::super::fdtab::publish_guest(fd).unwrap();
    assert_eq!(
        fchmodat_as([fd as u64, c".".as_ptr() as u64, 0o755, 0, 0, 0], &id),
        0
    );
    assert_eq!(super::super::fs::close([fd as u64, 0, 0, 0, 0, 0]), 0);
    let path_fd =
        super::super::fs::openat([AT, path.as_ptr() as u64, 0o10000000 | 0o100000, 0, 0, 0]);
    assert!(path_fd >= 0);
    assert_eq!(
        fchmod_as([path_fd as u64, 0o750, 0, 0, 0, 0], &id),
        -(crate::errno::EBADF as i64)
    );
    let magic = c(&format!("/proc/self/fd/{path_fd}"));
    let proc_resolved = resolve_metadata(vfs::LINUX_AT_FDCWD, magic.as_bytes(), true, &id).unwrap();
    assert!(
        matches!(metadata_anchor(&proc_resolved, true, false), Err(error) if error == -(ENOENT as i64))
    );
    assert_eq!(
        fchmodat_as([AT, magic.as_ptr() as u64, 0o750, 0, 0, 0], &id),
        0
    );
    attrs::record_checked(
        Host::Fd(path_fd as i32),
        || path.to_str().unwrap().into(),
        Attr {
            uid: Some(1000),
            gid: Some(1000),
            mode: Some(0o750),
        },
    )
    .unwrap();
    let mut system = id.clone();
    system.uid = [1000; 4];
    system.gid = [1000; 4];
    system.cap_eff = 0;
    let mut foreign = system.clone();
    foreign.uid = [2000; 4];
    assert_eq!(
        fchmodat_as([AT, magic.as_ptr() as u64, 0o777, 0, 0, 0], &foreign),
        -EPERM
    );
    std::fs::rename(host.join("system/uid_1000"), host.join("system/retained")).unwrap();
    std::fs::create_dir(host.join("system/uid_1000")).unwrap();
    assert_eq!(
        fchmodat_as([AT, magic.as_ptr() as u64, 0o711, 0, 0, 0], &system),
        0
    );
    let mut stat: libc::stat = unsafe { std::mem::zeroed() };
    assert_eq!(unsafe { libc::fstat(path_fd as i32, &mut stat) }, 0);
    attrs::apply(
        Host::Fd(path_fd as i32),
        || path.to_str().unwrap().into(),
        &mut stat,
    );
    assert_eq!(stat.st_mode & 0o7777, 0o711);
    let hidden = c(&format!("/proc/self/fd/{}", anchor.as_raw_fd()));
    assert_eq!(
        fchmodat_as([AT, hidden.as_ptr() as u64, 0o777, 0, 0, 0], &id),
        -(ENOENT as i64)
    );
    assert_eq!(super::super::fs::close([path_fd as u64, 0, 0, 0, 0, 0]), 0);
    assert_eq!(
        fchmodat_as([AT, magic.as_ptr() as u64, 0o777, 0, 0, 0], &id),
        -(ENOENT as i64)
    );
    std::os::unix::fs::symlink("retained", host.join("system/link")).unwrap();
    let link = c("/sys/fs/cgroup/system/link");
    let link_fd =
        super::super::fs::openat([AT, link.as_ptr() as u64, 0o10000000 | 0o100000, 0, 0, 0]);
    assert!(link_fd >= 0);
    let magic = c(&format!("/proc/self/fd/{link_fd}"));
    assert_eq!(
        fchmodat_as([AT, magic.as_ptr() as u64, 0o777, 0, 0, 0], &id),
        -(crate::errno::ELOOP as i64)
    );
    assert_eq!(super::super::fs::close([link_fd as u64, 0, 0, 0, 0, 0]), 0);
    drop(anchor);
    assert!(vfs::remove_mount("/sys/fs/cgroup").unwrap());
    assert!(vfs::remove_mount("/proc").unwrap());
    std::fs::remove_dir_all(proc_host).unwrap();
    std::fs::remove_dir_all(host).unwrap();
}

#[test]
fn metadata_anchor_preserves_inode_after_path_swap_and_hides_internal_fds() {
    let (_guard, view) = crate::vfs::test_view();
    let base = format!("/data/metadata-anchor-{}", std::process::id());
    let directory = view.join("data").join(base.trim_start_matches("/data/"));
    std::fs::create_dir_all(&directory).unwrap();
    std::fs::write(directory.join("owned"), b"owned").unwrap();
    std::fs::write(directory.join("foreign"), b"foreign").unwrap();
    let record = |name: &str, uid| {
        let path = c(directory.join(name).to_str().unwrap());
        attrs::record_checked(
            Host::Path(&path),
            || format!("{base}/{name}"),
            Attr {
                uid: Some(uid),
                gid: Some(uid),
                mode: Some(0o600),
            },
        )
        .unwrap();
    };
    record("", 0);
    let path = c(directory.to_str().unwrap());
    attrs::record_checked(
        Host::Path(&path),
        || base.clone(),
        Attr {
            mode: Some(0o777),
            ..Default::default()
        },
    )
    .unwrap();
    record("owned", 2000);
    record("foreign", 5000);
    let mut id = super::super::cred::Identity::default();
    id.uid = [2000; 4];
    id.gid = [2000; 4];
    id.cap_eff = 0;
    let resolved = resolve_metadata(
        LINUX_AT_FDCWD,
        format!("{base}/owned").as_bytes(),
        true,
        &id,
    )
    .unwrap();
    let anchor = metadata_anchor(&resolved, true, false).unwrap();
    let raw = anchor.as_raw_fd();
    assert!(super::super::fdtab::is_hidden(raw));
    std::fs::rename(directory.join("owned"), directory.join("old-inode")).unwrap();
    std::fs::rename(directory.join("foreign"), directory.join("owned")).unwrap();
    let root = super::super::cred::Identity::default();
    assert_eq!(
        fchmod_as([raw as u64, 0o777, 0, 0, 0, 0], &root),
        -(crate::errno::EBADF as i64)
    );
    assert_eq!(
        fchown_as([raw as u64, 0, 0, 0, 0, 0], &root),
        -(crate::errno::EBADF as i64)
    );
    assert_eq!(
        ftruncate_as([raw as u64, 0, 0, 0, 0, 0], &root),
        -(crate::errno::EBADF as i64)
    );
    assert_eq!(
        fsync([raw as u64, 0, 0, 0, 0, 0]),
        -(crate::errno::EBADF as i64)
    );
    assert_eq!(
        fallocate([raw as u64, 0, 0, 1, 0, 0]),
        -(crate::errno::EBADF as i64)
    );
    assert_eq!(
        fchownat_as(
            [raw as u64, c"".as_ptr() as u64, 0, 0, AT_EMPTY_PATH, 0],
            &root
        ),
        -(crate::errno::EBADF as i64)
    );
    assert_eq!(
        fchmodat_as(
            [raw as u64, c"entry".as_ptr() as u64, 0o777, 0, 0, 0],
            &root
        ),
        -(crate::errno::EBADF as i64)
    );
    let host = Host::Fd(raw);
    assert_eq!(
        inode_mutation(host, &resolved.guest, true, |stat| {
            let mode = match chmod_mode(stat, 0o640, &id) {
                Ok(mode) => mode,
                Err(error) => return error,
            };
            if unsafe { libc::fchmod(raw, host_mode(mode, stat.st_mode)) } < 0 {
                return -(errno::last() as i64);
            }
            attrs::record_mutation(
                host,
                stat,
                || resolved.guest.clone(),
                Attr {
                    mode: Some(mode),
                    ..Default::default()
                },
            )
            .map(|_| 0)
            .unwrap_or_else(|error| -(error as i64))
        }),
        0
    );
    assert_eq!(owner(&format!("{base}/old-inode")), (2000, 2000, 0o640));
    assert_eq!(owner(&format!("{base}/owned")), (5000, 5000, 0o600));
    drop(anchor);
    assert!(!super::super::fdtab::is_hidden(raw));
    std::fs::remove_dir_all(directory).unwrap();
}

#[test]
fn image_paths_use_the_table() {
    let (_view, dir) = vfs::test_view();
    let name = format!("image-{}", std::process::id());
    let host = dir.join("root").join(&name);
    std::fs::create_dir_all(&host).unwrap();
    let guest = format!("/{name}");
    // The guest cannot change the read-only image.
    let p = c(&guest);
    assert_eq!(fchownat([AT, p.as_ptr() as u64, 1000, 1000, 0, 0]), -30);
    // init's chown of an image directory goes to the table.
    let h = CString::new(host.as_os_str().as_bytes()).unwrap();
    let a = Attr {
        uid: Some(1000),
        gid: Some(1001),
        mode: Some(0o751),
    };
    attrs::record(attrs::Host::Image(&h), || guest.clone(), a);
    assert!(!dir.join("run/fs-attrs").exists());
    assert_eq!(owner(&guest), (1000, 1001, 0o751));
}

/// The cost of a guest stat (#273): `cargo test -p aim-linux-abi --lib
/// --release stat_cost -- --ignored --nocapture`.
#[test]
#[ignore]
fn stat_cost() {
    let (_view, dir) = vfs::test_view();
    let base = format!("/data/bench-{}", std::process::id());
    let p = c(&base);
    assert_eq!(mkdirat([AT, p.as_ptr() as u64, 0o771, 0, 0, 0]), 0);
    let files: Vec<String> = (0..1000).map(|i| format!("{base}/f{i}")).collect();
    for f in &files {
        create(f);
        chown(f, 10123, 10123);
    }
    let image = dir.join("root/bench");
    std::fs::create_dir_all(&image).unwrap();
    let time = |what: &str, paths: &[String]| {
        let rounds = 20;
        let start = std::time::Instant::now();
        for _ in 0..rounds {
            for f in paths {
                std::hint::black_box(owner(f));
            }
        }
        let ns = start.elapsed().as_nanos() / (rounds * paths.len()) as u128;
        eprintln!("{what}: {ns} ns/stat");
    };
    time("writable file (guest attribute)", &files);
    time(
        "image file (table, original attribute)",
        &["/bench".to_string()],
    );
    // What every stat paid before, after any process appended to the
    // table: rereading and parsing it whole (a boot's 51,800 lines).
    let table: String = (0..51_800)
        .map(|i| format!("/data/data/com.example.app{i}/cache\t10123\t10123\t771\n"))
        .collect();
    let start = std::time::Instant::now();
    std::hint::black_box(attrs::tests_parse(&table));
    eprintln!(
        "table reparse ({} bytes): {} us",
        table.len(),
        start.elapsed().as_micros()
    );
}

/// A link or rename stays in one mount, though two are of one filesystem
/// (`do_linkat`, `do_renameat2`).
#[test]
fn links_and_renames_do_not_cross_mounts() {
    let (_view, root) = vfs::test_view();
    let host = root.join("data/cross");
    std::fs::create_dir_all(host.join("bound")).unwrap();
    std::fs::write(host.join("file"), b"").unwrap();
    crate::vfs::add_mount(
        "/data/cross-view",
        host.join("bound"),
        vfs::Area::Writable,
        "none",
        "ext4",
    )
    .unwrap();
    let at = vfs::LINUX_AT_FDCWD as u64;
    let id = crate::sys::cred::current();
    let two = |old: &str, new: &str, call: fn([u64; 6], &crate::sys::cred::Identity) -> i64| {
        let [old, new] = [old, new].map(|path| CString::new(path).unwrap());
        call(
            [at, old.as_ptr() as u64, at, new.as_ptr() as u64, 0, 0],
            &id,
        )
    };
    let exdev = -(crate::errno::EXDEV as i64);
    let enoent = -(ENOENT as i64);
    let (file, out, inside) = (
        "/data/cross/file",
        "/data/cross-view/x",
        "/data/cross/bound/x",
    );
    assert_eq!(two(file, out, linkat_as), exdev);
    assert_eq!(two(file, out, renameat2_as), exdev);
    // A rename compares the mounts before it looks the old name up.
    assert_eq!(two("/data/cross/none", out, linkat_as), enoent);
    assert_eq!(two("/data/cross/none", out, renameat2_as), exdev);
    assert_eq!(two(file, inside, linkat_as), 0);
    assert_eq!(two(file, out, linkat_as), -(crate::errno::EEXIST as i64));
    assert_eq!(two(out, "/data/cross-view/y", renameat2_as), 0);
    assert!(host.join("bound/y").exists());
    assert!(vfs::remove_mount("/data/cross-view").unwrap());
    std::fs::remove_dir_all(host).unwrap();
}
