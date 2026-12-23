use std::ffi::CString;
use std::os::unix::ffi::OsStrExt;

use super::*;
use crate::sys::fs::{openat, stat_at};
use crate::vfs::LINUX_AT_FDCWD;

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

/// A dropped metadata fd unhides its number before closing it, so a
/// thread that hides the freed number at once keeps it hidden.
#[test]
fn dropping_a_metadata_fd_leaves_a_reused_number_hidden() {
    use super::super::fdtab;
    if fdtab::isolated_kernel_test(
        "sys::fsops::tests::dropping_a_metadata_fd_leaves_a_reused_number_hidden",
    ) {
        return;
    }
    let file = std::fs::File::open("/dev/null").unwrap();
    let source = file.as_raw_fd();
    let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let hiders = (0..4)
        .map(|_| {
            let done = done.clone();
            std::thread::spawn(move || {
                let mut lost = 0;
                while !done.load(std::sync::atomic::Ordering::Relaxed) {
                    // SAFETY: a copy of our own fd, closed here.
                    let fd = fdtab::hide(unsafe { libc::dup(source) });
                    for _ in 0..64 {
                        lost += usize::from(!fdtab::is_hidden(fd));
                    }
                    fdtab::unhide(fd);
                    unsafe { libc::close(fd) };
                }
                lost
            })
        })
        .collect::<Vec<_>>();
    for _ in 0..20_000 {
        // SAFETY: a copy of our own fd, which the MetadataFd owns.
        drop(private_metadata_fd(unsafe { libc::dup(source) }));
    }
    done.store(true, std::sync::atomic::Ordering::Relaxed);
    let lost = hiders
        .into_iter()
        .map(|hider| hider.join().unwrap())
        .sum::<usize>();
    assert_eq!(lost, 0);
}

#[test]
fn character_path_metadata_never_opens_the_device_and_preserves_dac_and_exec() {
    if super::super::fdtab::isolated_kernel_test(
        "sys::fsops::tests::character_path_metadata_never_opens_the_device_and_preserves_dac_and_exec",
    ) {
        return;
    }
    let (_guard, _) = crate::vfs::test_view();
    let master = unsafe { libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC) };
    assert!(master >= 0);
    let master = unsafe { OwnedFd::from_raw_fd(master) };
    assert_eq!(unsafe { libc::grantpt(master.as_raw_fd()) }, 0);
    let mut name = [0u8; 128];
    assert_eq!(
        unsafe { libc::ioctl(master.as_raw_fd(), 0x4080_7453u64, name.as_mut_ptr()) },
        0
    );
    let host = std::ffi::CStr::from_bytes_until_nul(&name)
        .unwrap()
        .to_owned();
    let mut owner = super::super::cred::current();
    owner.uid = [2000; 4];
    owner.gid = [2000; 4];
    owner.cap_eff = 0;
    attrs::allocated_character(
        Host::Path(&host),
        Attr {
            uid: Some(2000),
            gid: Some(2000),
            mode: Some(0o600),
        },
    )
    .unwrap();
    let resolved = Resolved {
        host,
        guest: "/dev/pts/0".into(),
        area: vfs::Area::Writable,
        unlocked: false,
    };
    let fd = super::super::fdtab::PathDescription::open_character(
        &resolved,
        super::super::fs::O_PATH,
    )
    .unwrap();
    super::super::fdtab::publish_guest(fd).unwrap();
    let mut backing: libc::stat = unsafe { std::mem::zeroed() };
    assert_eq!(unsafe { libc::fstat(fd, &mut backing) }, 0);
    assert_eq!(backing.st_mode & libc::S_IFMT, libc::S_IFDIR);
    assert_eq!(
        super::super::fs::stat_fd_kernel(fd).unwrap().st_mode & libc::S_IFMT,
        libc::S_IFCHR
    );
    assert_eq!(chmod_fd(fd, 0o620, &owner, true), 0);
    assert_eq!(
        super::super::fs::stat_fd_kernel(fd).unwrap().st_mode & 0o7777,
        0o620
    );
    assert_eq!(
        fchown_fd_as([fd as u64, 2000, 2000, 0, 0, 0], &owner, true),
        0
    );
    let mut foreign = owner.clone();
    foreign.uid = [2001; 4];
    foreign.gid = [2001; 4];
    foreign.groups.clear();
    assert_eq!(chmod_fd(fd, 0o666, &foreign, true), -EPERM);
    assert_eq!(
        fchown_fd_as([fd as u64, 2001, 2001, 0, 0, 0], &foreign, true),
        -EPERM
    );
    assert_eq!(
        super::super::fs::fchdir([fd as u64, 0, 0, 0, 0, 0]),
        -(crate::errno::ENOTDIR as i64)
    );
    assert_eq!(
        super::super::fs::fcntl([fd as u64, 3, 0, 0, 0, 0]),
        super::super::fs::O_PATH as i64
    );
    // Exercise syscall dispatch without bionic's fchmod wrapper, which
    // retries EBADF by changing the inode through /proc/self/fd.
    let buffer = name.as_mut_ptr() as u64;
    let epfd = super::super::epoll::epoll_create1([0; 6]);
    assert!(epfd >= 0);
    let event = [1u64, 0];
    let reject_fd_ops = |fd: i32| {
        for (nr, args) in [
            (52, [fd as u64, 0o666, 0, 0, 0, 0]),
            (55, [fd as u64, 2001, 2001, 0, 0, 0]),
            (63, [fd as u64, buffer, 1, 0, 0, 0]),
            (64, [fd as u64, buffer, 1, 0, 0, 0]),
            (29, [fd as u64, 0x541b, buffer, 0, 0, 0]),
            (
                7,
                [fd as u64, c"user.test".as_ptr() as u64, buffer, 1, 0, 0],
            ),
            (
                10,
                [fd as u64, c"user.test".as_ptr() as u64, buffer, 1, 0, 0],
            ),
            (13, [fd as u64, buffer, 1, 0, 0, 0]),
            (16, [fd as u64, c"user.test".as_ptr() as u64, 0, 0, 0, 0]),
            (46, [fd as u64, 0, 0, 0, 0, 0]),
            (47, [fd as u64, 0, 0, 1, 0, 0]),
            (61, [fd as u64, buffer, 1, 0, 0, 0]),
            (62, [fd as u64, 0, 0, 0, 0, 0]),
            (82, [fd as u64, 0, 0, 0, 0, 0]),
            (83, [fd as u64, 0, 0, 0, 0, 0]),
            (84, [fd as u64, 0, 1, 0, 0, 0]),
            (267, [fd as u64, 0, 0, 0, 0, 0]),
            (32, [fd as u64, 2, 0, 0, 0, 0]),
            (88, [fd as u64, 0, 0, 0, 0, 0]),
            (21, [epfd as u64, 1, fd as u64, event.as_ptr() as u64, 0, 0]),
            (21, [fd as u64, 1, epfd as u64, event.as_ptr() as u64, 0, 0]),
        ] {
            let mut context: crate::context::GuestContext = unsafe { std::mem::zeroed() };
            context.x[..6].copy_from_slice(&args);
            context.x[8] = nr;
            super::super::dispatch(&mut context);
            assert_eq!(
                context.x[0] as i64,
                -(crate::errno::EBADF as i64),
                "syscall {nr}"
            );
        }
    };
    reject_fd_ops(fd);
    let copy = super::super::fs::dup([fd as u64, 0, 0, 0, 0, 0]);
    assert!(copy >= 0);
    reject_fd_ops(copy as i32);
    assert_eq!(super::super::fs::close([copy as u64, 0, 0, 0, 0, 0]), 0);
    let text = super::super::fdtab::regular_exec_text().unwrap();
    let record = text
        .lines()
        .find(|line| line.starts_with(&format!("path\t{fd}\t")))
        .unwrap();
    super::super::fdtab::insert(
        fd,
        super::super::fdtab::Kind::Path(super::super::fdtab::PathDescription::new(
            super::super::fs::O_PATH,
        )),
    );
    super::super::fdtab::restore_regular_exec(record).unwrap();
    reject_fd_ops(fd);
    assert_eq!(
        super::super::fs::stat_fd_kernel(fd).unwrap().st_mode & 0o7777,
        0o620
    );
    assert_eq!(chmod_fd(fd, 0o600, &owner, true), 0);
    assert_eq!(super::super::fs::close([fd as u64, 0, 0, 0, 0, 0]), 0);
    assert_eq!(super::super::fs::close([epfd as u64, 0, 0, 0, 0, 0]), 0);
}
#[test]
fn fd_metadata_pin_rejects_private_and_preserves_closed_inode() {
    // The test closes its descriptor and gives the number to another
    // file; in its own process no other test can take the vacant slot.
    if super::super::fdtab::isolated_kernel_test(
        "sys::fsops::tests::fd_metadata_pin_rejects_private_and_preserves_closed_inode",
    ) {
        return;
    }
    let (_guard, view) = crate::vfs::test_view();
    let first = view.join("data/pinned-original");
    let replacement = view.join("data/pinned-replacement");
    std::fs::write(&first, b"original").unwrap();
    std::fs::write(&replacement, b"replacement").unwrap();
    let source = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&first)
        .unwrap();
    let raw = source.as_raw_fd();
    assert_eq!(
        ftruncate([raw as u64, 3, 0, 0, 0, 0]),
        -(crate::errno::EBADF as i64)
    );
    super::super::fdtab::publish_guest(raw).unwrap();
    let pinned = super::super::fdtab::pin_guest(raw).unwrap();
    assert_eq!(
        fchmod([pinned.descriptor().as_raw_fd() as u64, 0o777, 0, 0, 0, 0]),
        -(crate::errno::EBADF as i64)
    );
    super::super::fdtab::withdraw_guest(raw).unwrap();
    drop(source);
    let foreign = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&replacement)
        .unwrap();
    if foreign.as_raw_fd() != raw {
        assert_eq!(unsafe { libc::dup2(foreign.as_raw_fd(), raw) }, raw);
    }
    assert_eq!(
        ftruncate_private(&pinned, 3, &super::super::cred::Identity::default()),
        0
    );
    assert_eq!(
        chmod_fd_private(
            &pinned,
            0o640,
            &super::super::cred::Identity::default(),
            false
        ),
        0
    );
    assert_eq!(std::fs::read(&first).unwrap(), b"ori");
    assert_eq!(std::fs::read(&replacement).unwrap(), b"replacement");
    assert_eq!(owner("/data/pinned-original").2, 0o640);
    if foreign.as_raw_fd() != raw {
        assert_eq!(unsafe { libc::close(raw) }, 0);
    }
    drop(foreign);
    drop(pinned);
}

#[test]
fn fd_metadata_enabled_verity_rejects_truncate_and_allocation() {
    use std::os::fd::AsFd;
    let (_guard, view) = crate::vfs::test_view();
    let path = view.join("data/verity-metadata");
    let bytes = vec![0x5a; 8192];
    std::fs::write(&path, &bytes).unwrap();
    let readonly = std::fs::File::open(&path).unwrap();
    let store = std::sync::Arc::new(
        aim_storage::fsverity::Store::new(
            &view.join("verity-records"),
            &view.join("verity-leases"),
        )
        .unwrap(),
    );
    let admission = store.lock_inode(&readonly).unwrap();
    let guard = admission.begin_enable().unwrap();
    drop(admission);
    let prepared = guard
        .build(
            aim_storage::fsverity::BuildOptions::new(1, 4096, vec![], 4096, 4096).unwrap(),
            &[],
            || false,
        )
        .unwrap();
    guard.commit(prepared).unwrap();
    let writable = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&path)
        .unwrap();
    assert_eq!(
        super::super::regular_file::Description::new(writable.as_fd(), 2, store.clone())
            .err()
            .unwrap(),
        crate::errno::EPERM
    );
    drop(writable);
    let raw = readonly.as_raw_fd();
    let description =
        super::super::regular_file::Description::new(readonly.as_fd(), 0, store).unwrap();
    super::super::fdtab::insert(raw, super::super::fdtab::Kind::Regular(description));
    super::super::fdtab::publish_guest(raw).unwrap();
    assert_eq!(ftruncate([raw as u64, 1, 0, 0, 0, 0]), -(EINVAL as i64));
    assert_eq!(
        fallocate([raw as u64, 0, 0, 16384, 0, 0]),
        -(crate::errno::EBADF as i64)
    );
    assert_eq!(std::fs::read(path).unwrap(), bytes);
    super::super::fdtab::withdraw_guest(raw).unwrap();
    super::super::fdtab::on_close(raw);
    drop(readonly);
}

#[test]
fn mapped_metadata_memfd_and_unmapped_fd_resize_real_shared_memory() {
    let (_guard, _view) = crate::vfs::test_view();
    assert!(attrs::recording());
    let fd = memfd::memfd_create([c"metadata-anonymous".as_ptr() as u64, 3, 0, 0, 0, 0]);
    assert!(fd >= 0);
    assert!(memfd::key(fd as i32).is_some());
    assert_eq!(ftruncate([fd as u64, 16384, 0, 0, 0, 0]), 0);
    let address = super::super::mem::mmap([0, 16384, 3, 1, fd as u64, 0]);
    assert!(address > 0, "actual shared mmap: {address}");
    unsafe { (address as *mut u8).write(0x5a) };
    let mut byte = 0u8;
    assert_eq!(
        super::super::fs::pread64([fd as u64, &raw mut byte as u64, 1, 0, 0, 0]),
        1
    );
    assert_eq!(byte, 0x5a);
    let context: crate::context::GuestContext = unsafe { std::mem::zeroed() };
    assert_eq!(
        super::super::mem::munmap(&context, [address as u64, 16384, 0, 0, 0, 0]),
        0
    );
    assert_eq!(super::super::fs::close([fd as u64, 0, 0, 0, 0, 0]), 0);
    let path =
        std::env::temp_dir().join(format!("aim-unmapped-metadata-{}", std::process::id()));
    let ordinary = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(&path)
        .unwrap();
    use std::os::fd::AsRawFd;
    assert!(vfs::guest_path_of_host(&path).is_none());
    super::super::fdtab::publish_guest(ordinary.as_raw_fd()).unwrap();
    assert_eq!(ftruncate([ordinary.as_raw_fd() as u64, 37, 0, 0, 0, 0]), 0);
    assert_eq!(ordinary.metadata().unwrap().len(), 37);
    super::super::fdtab::withdraw_guest(ordinary.as_raw_fd()).unwrap();
    drop(ordinary);
    std::fs::remove_file(path).unwrap();
    let image_path = _view.join("root/system/metadata-readonly-fixture");
    std::fs::create_dir_all(image_path.parent().unwrap()).unwrap();
    let image = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(&image_path)
        .unwrap();
    assert_eq!(
        vfs::lookup(&vfs::guest_path_of_host(&image_path.canonicalize().unwrap()).unwrap()).1,
        vfs::Area::Image
    );
    super::super::fdtab::publish_guest(image.as_raw_fd()).unwrap();
    assert_eq!(
        ftruncate([image.as_raw_fd() as u64, 37, 0, 0, 0, 0]),
        -(crate::errno::EROFS as i64)
    );
    assert_eq!(image.metadata().unwrap().len(), 0);
    // As on a read-only mount (#310): refused before the host file.
    use std::os::unix::fs::PermissionsExt;
    let mode = image.metadata().unwrap().permissions().mode();
    assert_eq!(
        fchmod([image.as_raw_fd() as u64, 0o600, 0, 0, 0, 0]),
        -(crate::errno::EROFS as i64)
    );
    assert_eq!(image.metadata().unwrap().permissions().mode(), mode);
    super::super::fdtab::withdraw_guest(image.as_raw_fd()).unwrap();
    drop(image);
    std::fs::remove_file(image_path).unwrap();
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
    let proc_resolved =
        resolve_metadata(vfs::LINUX_AT_FDCWD, magic.as_bytes(), true, &id).unwrap();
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
fn metadata_dac_checks_real_inode_owner_groups_caps_search_and_open_fd_rights() {
    use std::os::fd::AsRawFd;
    let (_guard, view) = crate::vfs::test_view();
    let base = format!("/data/metadata-dac-{}", std::process::id());
    let host = view.join("data").join(base.trim_start_matches("/data/"));
    std::fs::create_dir_all(host.join("private")).unwrap();
    std::fs::write(host.join("file"), b"0123456789").unwrap();
    std::fs::write(host.join("private/file"), b"private").unwrap();
    let record = |suffix: &str, uid, gid, mode| {
        let path = CString::new(host.join(suffix).as_os_str().as_encoded_bytes()).unwrap();
        attrs::record_checked(
            Host::Path(&path),
            || format!("{base}/{suffix}"),
            Attr {
                uid: Some(uid),
                gid: Some(gid),
                mode: Some(mode),
            },
        )
        .unwrap();
    };
    record("", 0, 0, 0o777);
    record("private", 3000, 3000, 0o700);
    record("private/file", 2000, 2100, 0o666);
    record("file", 2000, 2100, 0o660);
    let mut owner_id = super::super::cred::Identity::default();
    owner_id.uid = [2000; 4];
    owner_id.gid = [2000; 4];
    owner_id.cap_eff = 0;
    let mut foreign = owner_id.clone();
    foreign.uid = [4000; 4];
    foreign.gid = [4000; 4];
    let file = c(&format!("{base}/file"));
    let private = c(&format!("{base}/private/file"));
    let chmod = |path: &CString, mode, id: &super::super::cred::Identity| {
        fchmodat_as([AT, path.as_ptr() as u64, mode, 0, 0, 0], id)
    };
    assert_eq!(chmod(&file, 0o777, &foreign), -EPERM);
    assert_eq!(owner(&format!("{base}/file")), (2000, 2100, 0o660));
    let mut fs_owner = foreign.clone();
    fs_owner.uid[attrs::FS] = 2000;
    assert_eq!(chmod(&file, 0o660, &fs_owner), 0);
    let mut root_without_caps = foreign.clone();
    root_without_caps.uid = [0; 4];
    assert_eq!(chmod(&file, 0o777, &root_without_caps), -EPERM);
    assert_eq!(
        chmod(&private, 0o777, &owner_id),
        -(crate::errno::EACCES as i64)
    );
    assert_eq!(chmod(&file, 0o6760, &owner_id), 0);
    assert_eq!(owner(&format!("{base}/file")).2, 0o4760);
    owner_id.groups = vec![2100];
    assert_eq!(chmod(&file, 0o2760, &owner_id), 0);
    assert_eq!(owner(&format!("{base}/file")).2, 0o2760);
    let mut privileged = foreign.clone();
    privileged.cap_eff = 1 << 3;
    assert_eq!(chmod(&file, 0o660, &privileged), 0);
    let chown = |uid, gid, id: &super::super::cred::Identity| {
        fchownat_as([AT, file.as_ptr() as u64, uid, gid, 0, 0], id)
    };
    assert_eq!(chown(4000, u32::MAX as u64, &owner_id), -EPERM);
    assert_eq!(chown(u32::MAX as u64, 2300, &owner_id), -EPERM);
    owner_id.groups.push(2300);
    assert_eq!(chown(u32::MAX as u64, 2300, &owner_id), 0);
    assert_eq!(owner(&format!("{base}/file")).1, 2300);
    assert_eq!(chown(2000, 2300, &foreign), -EPERM);
    privileged.cap_eff = 1;
    assert_eq!(chown(5000, 5100, &privileged), 0);
    assert_eq!(owner(&format!("{base}/file")).0, 5000);
    assert_eq!(
        truncate_as([file.as_ptr() as u64, 3, 0, 0, 0, 0], &foreign),
        -(crate::errno::EACCES as i64)
    );
    assert_eq!(std::fs::metadata(host.join("file")).unwrap().len(), 10);
    foreign.groups = vec![5100];
    assert_eq!(
        truncate_as([file.as_ptr() as u64, 3, 0, 0, 0, 0], &foreign),
        0
    );
    let rw = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(host.join("file"))
        .unwrap();
    let ro = std::fs::File::open(host.join("file")).unwrap();
    super::super::fdtab::publish_guest(rw.as_raw_fd()).unwrap();
    super::super::fdtab::publish_guest(ro.as_raw_fd()).unwrap();
    record("file", 5000, 5100, 0o000);
    foreign.groups.clear();
    assert_eq!(
        fchmod_as([rw.as_raw_fd() as u64, 0o777, 0, 0, 0, 0], &foreign),
        -EPERM
    );
    assert_eq!(
        fchown_as(
            [rw.as_raw_fd() as u64, 4000, u32::MAX as u64, 0, 0, 0],
            &foreign
        ),
        -EPERM
    );
    assert_eq!(
        truncate_as([file.as_ptr() as u64, 2, 0, 0, 0, 0], &foreign),
        -(crate::errno::EACCES as i64)
    );
    assert_eq!(
        ftruncate_as([rw.as_raw_fd() as u64, 2, 0, 0, 0, 0], &foreign),
        0
    );
    assert_eq!(std::fs::metadata(host.join("file")).unwrap().len(), 2);
    assert_eq!(
        ftruncate_as([ro.as_raw_fd() as u64, 0, 0, 0, 0, 0], &foreign),
        -(EINVAL as i64)
    );
    privileged.cap_eff = 1 << 3;
    assert_eq!(
        fchmod_as([ro.as_raw_fd() as u64, 0o640, 0, 0, 0, 0], &privileged),
        0
    );
    let path_fd = openat([AT, file.as_ptr() as u64, 0o10000000, 0, 0, 0]);
    assert!(path_fd >= 0);
    assert_eq!(
        fchown_as(
            [path_fd as u64, 5000, u32::MAX as u64, 0, 0, 0],
            &privileged
        ),
        -(crate::errno::EBADF as i64)
    );
    let mut current_owner = owner_id.clone();
    current_owner.uid = [5000; 4];
    assert_eq!(
        fchownat_as(
            [
                path_fd as u64,
                c"".as_ptr() as u64,
                5000,
                u32::MAX as u64,
                AT_EMPTY_PATH,
                0
            ],
            &current_owner
        ),
        0
    );
    assert_eq!(super::super::fs::close([path_fd as u64, 0, 0, 0, 0, 0]), 0);
    let cap_name = c"dev.aim.xattr.security.capability";
    let caps = [
        0x01u8, 0, 0, 0x02, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    ];
    assert_eq!(
        unsafe {
            libc::fsetxattr(
                rw.as_raw_fd(),
                cap_name.as_ptr(),
                caps.as_ptr().cast(),
                caps.len(),
                0,
                0,
            )
        },
        0
    );
    assert_eq!(
        fchown_as(
            [rw.as_raw_fd() as u64, 5000, u32::MAX as u64, 0, 0, 0],
            &current_owner
        ),
        0
    );
    assert_eq!(
        unsafe {
            libc::fgetxattr(
                rw.as_raw_fd(),
                cap_name.as_ptr(),
                std::ptr::null_mut(),
                0,
                0,
                0,
            )
        },
        -1
    );
    assert_eq!(errno::last() as i64, ENODATA);
    record("file", 5000, 5100, 0o6750);
    assert_eq!(
        unsafe {
            libc::fsetxattr(
                rw.as_raw_fd(),
                cap_name.as_ptr(),
                caps.as_ptr().cast(),
                caps.len(),
                0,
                0,
            )
        },
        0
    );
    let mut keep_setid = foreign.clone();
    keep_setid.cap_eff = 1 << 4;
    assert_eq!(
        ftruncate_as([rw.as_raw_fd() as u64, 1, 0, 0, 0, 0], &keep_setid),
        0
    );
    assert_eq!(owner(&format!("{base}/file")).2, 0o6750);
    assert_eq!(
        unsafe {
            libc::fgetxattr(
                rw.as_raw_fd(),
                cap_name.as_ptr(),
                std::ptr::null_mut(),
                0,
                0,
                0,
            )
        },
        -1
    );
    assert_eq!(errno::last() as i64, ENODATA);
    assert_eq!(
        fchmod_as([u64::MAX, 0, 0, 0, 0, 0], &foreign),
        -(crate::errno::EBADF as i64)
    );
    assert_eq!(
        fchownat_as([AT, file.as_ptr() as u64, 0, 0, 0x8000, 0], &foreign),
        -(EINVAL as i64)
    );
    let mut root = super::super::cred::Identity::default();
    root.uid = [0; 4];
    assert_eq!(chmod(&file, 0o640, &root), 0);
    super::super::fdtab::withdraw_guest(rw.as_raw_fd()).unwrap();
    super::super::fdtab::on_close(rw.as_raw_fd());
    super::super::fdtab::withdraw_guest(ro.as_raw_fd()).unwrap();
    super::super::fdtab::on_close(ro.as_raw_fd());
    drop(rw);
    drop(ro);
    std::fs::remove_dir_all(host).unwrap();
}

#[test]
fn recorded_setgid_parent_survives_atomic_replacement_and_nested_creation() {
    let (_view, _) = vfs::test_view();
    let base = format!("/data/setgid-creation-{}", std::process::id());
    let parent = c(&base);
    assert_eq!(mkdirat([AT, parent.as_ptr() as u64, 0o750, 0, 0, 0]), 0);
    let (uid, gid) = attrs::ids(attrs::FS);
    let inherited = if gid == 2000 { 2001 } else { 2000 };
    chown(&base, uid, inherited);
    chmod(&base, 0o2750);
    let target = format!("{base}/atomic.state");
    let temporary = format!("{target}.new");
    for _ in 0..3 {
        create(&temporary);
        chmod(&temporary, 0o640);
        let source = c(&temporary);
        let destination = c(&target);
        assert_eq!(
            renameat2([
                AT,
                source.as_ptr() as u64,
                AT,
                destination.as_ptr() as u64,
                0,
                0
            ]),
            0
        );
        assert_eq!(owner(&target), (uid, inherited, 0o640));
    }
    // Reopening an existing inode must not reassign the creator's fs gid.
    chown(&target, uid, 2010);
    let destination = c(&target);
    let fd = openat([AT, destination.as_ptr() as u64, 0o1 | 0o100, 0o600, 0, 0]);
    assert!(fd >= 0);
    assert_eq!(super::super::fs::close([fd as u64, 0, 0, 0, 0, 0]), 0);
    assert_eq!(owner(&target).1, 2010);
    let nested = format!("{base}/nested");
    let child = c(&nested);
    assert_eq!(mkdirat([AT, child.as_ptr() as u64, 0o700, 0, 0, 0]), 0);
    assert_eq!(owner(&nested), (uid, inherited, 0o2700));
    create(&format!("{nested}/file"));
    assert_eq!(owner(&format!("{nested}/file")).1, inherited);
    // A directory fd and a followed symlink select the same real parent.
    let directory = openat([AT, parent.as_ptr() as u64, 0o200000, 0, 0, 0]);
    assert!(directory >= 0);
    let name = c("relative");
    let fd = openat([
        directory as u64,
        name.as_ptr() as u64,
        0o1 | 0o100 | 0o200,
        0o600,
        0,
        0,
    ]);
    assert!(fd >= 0);
    // Closed through the layer, which forgets their descriptions: a raw
    // close would leave them for another test's descriptor of the
    // same number (#2113).
    assert_eq!(super::super::fs::close([fd as u64, 0, 0, 0, 0, 0]), 0);
    assert_eq!(
        super::super::fs::close([directory as u64, 0, 0, 0, 0, 0]),
        0
    );
    assert_eq!(owner(&format!("{base}/relative")).1, inherited);
    let alias = format!("{base}-symlink");
    let alias_name = c(&alias);
    assert_eq!(
        symlinkat([
            parent.as_ptr() as u64,
            AT,
            alias_name.as_ptr() as u64,
            0,
            0,
            0
        ]),
        0
    );
    let linked = c(&format!("{alias}/linked-dir"));
    assert_eq!(mkdirat([AT, linked.as_ptr() as u64, 0o700, 0, 0, 0]), 0);
    assert_eq!(
        owner(&format!("{base}/linked-dir")),
        (uid, inherited, 0o2700)
    );
    create(&format!("{alias}/through-link"));
    assert_eq!(owner(&format!("{base}/through-link")).1, inherited);
    // Non-setgid parent creation continues to use the creator's fs gid.
    chmod(&base, 0o750);
    create(&format!("{base}/ordinary"));
    assert_eq!(owner(&format!("{base}/ordinary")).1, gid);
    let resolved = vfs::resolve(LINUX_AT_FDCWD, base.as_bytes(), true).unwrap();
    let bind_alias = format!("{base}-bind");
    vfs::add_mount(
        &bind_alias,
        std::path::PathBuf::from(std::ffi::OsStr::from_bytes(resolved.host.as_bytes())),
        resolved.area,
        &base,
        "bind",
    )
    .unwrap();
    chmod(&base, 0o2750);
    let bound = c(&format!("{bind_alias}/bound-dir"));
    assert_eq!(mkdirat([AT, bound.as_ptr() as u64, 0o700, 0, 0, 0]), 0);
    assert_eq!(
        owner(&format!("{base}/bound-dir")),
        (uid, inherited, 0o2700)
    );
    create(&format!("{bind_alias}/through-bind"));
    assert_eq!(owner(&format!("{base}/through-bind")).1, inherited);
    assert!(vfs::remove_mount(&bind_alias).unwrap());
    let resolved_alias = vfs::resolve(LINUX_AT_FDCWD, alias.as_bytes(), false).unwrap();
    std::fs::remove_file(std::path::Path::new(std::ffi::OsStr::from_bytes(
        resolved_alias.host.as_bytes(),
    )))
    .unwrap();
    std::fs::remove_dir_all(std::path::Path::new(std::ffi::OsStr::from_bytes(
        resolved.host.as_bytes(),
    )))
    .unwrap();
}

#[test]
fn owners_live_on_the_inode() {
    let (_view, dir) = vfs::test_view();
    let base = format!("/data/attrs-{}", std::process::id());
    let p = c(&base);
    assert_eq!(mkdirat([AT, p.as_ptr() as u64, 0o771, 0, 0, 0]), 0);
    chown(&base, 1000, 1000);
    chmod(&base, 0o771);
    assert_eq!(owner(&base), (1000, 1000, 0o771));

    // Created files belong to the creator (root here) until chowned.
    let (a, b) = (format!("{base}/a"), format!("{base}/b"));
    create(&a);
    assert_eq!(owner(&a).0, 0);
    chown(&a, 10123, 10123);
    chmod(&a, 0o640);
    assert_eq!(owner(&a), (10123, 10123, 0o640));
    create(&b);
    chown(&b, 2000, 2001);

    // A rename, an exchange and a hard link keep each inode's owner.
    let moved = c(&format!("{base}/moved"));
    let pa = c(&a);
    assert_eq!(
        renameat2([AT, pa.as_ptr() as u64, AT, moved.as_ptr() as u64, 0, 0]),
        0
    );
    assert_eq!(owner(&format!("{base}/moved")), (10123, 10123, 0o640));
    let pb = c(&b);
    let swap = [AT, pb.as_ptr() as u64, AT, moved.as_ptr() as u64, 2, 0];
    assert_eq!(renameat2(swap), 0);
    assert_eq!(owner(&b), (10123, 10123, 0o640));
    assert_eq!(owner(&format!("{base}/moved")).0, 2000);
    let link = c(&format!("{base}/link"));
    assert_eq!(
        linkat([AT, pb.as_ptr() as u64, AT, link.as_ptr() as u64, 0, 0]),
        0
    );
    assert_eq!(owner(&format!("{base}/link")), (10123, 10123, 0o640));

    // A file created read-only gets its owner too.
    let ro = c(&format!("{base}/ro"));
    let fd = crate::sys::fs::openat([AT, ro.as_ptr() as u64, 0o100 | 0o200, 0o444, 0, 0]);
    assert!(fd >= 0);
    // SAFETY: the fd just opened.
    assert_eq!(super::super::fs::close([fd as u64, 0, 0, 0, 0, 0]), 0);
    chown(&format!("{base}/ro"), 1013, 1013);
    assert_eq!(owner(&format!("{base}/ro")), (1013, 1013, 0o444));

    // A FIFO and a symlink carry their own owner.
    let fifo = c(&format!("{base}/fifo"));
    assert_eq!(
        mknodat([
            AT,
            fifo.as_ptr() as u64,
            libc::S_IFIFO as u64 | 0o600,
            0,
            0,
            0
        ]),
        0
    );
    chown(&format!("{base}/fifo"), 1036, 1036);
    assert_eq!(owner(&format!("{base}/fifo")).0, 1036);
    let sym = c(&format!("{base}/sym"));
    let target = c("b");
    assert_eq!(
        symlinkat([target.as_ptr() as u64, AT, sym.as_ptr() as u64, 0, 0, 0]),
        0
    );
    chown(&format!("{base}/sym"), 1001, 1001);
    assert_eq!(owner(&format!("{base}/sym")).0, 1001);
    assert_eq!(owner(&b).0, 10123);

    assert!(!dir.join("run/fs-attrs").exists());
    assert_eq!(owner(&b), (10123, 10123, 0o640));
    assert_eq!(owner(&base), (1000, 1000, 0o771));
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
