//! Metadata changes through descriptors.

use super::*;

/// A dropped metadata fd unhides its number before closing it, so a
/// thread that hides the freed number at once keeps it hidden.
#[test]
fn dropping_a_metadata_fd_leaves_a_reused_number_hidden() {
    use crate::sys::fdtab;
    if fdtab::isolated_kernel_test(
        "sys::fsops::tests::fd_metadata::dropping_a_metadata_fd_leaves_a_reused_number_hidden",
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
    if crate::sys::fdtab::isolated_kernel_test(
        "sys::fsops::tests::fd_metadata::character_path_metadata_never_opens_the_device_and_preserves_dac_and_exec",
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
    let mut owner = crate::sys::cred::current();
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
    let fd = crate::sys::fdtab::PathDescription::open_character(&resolved, crate::sys::fs::O_PATH)
        .unwrap();
    crate::sys::fdtab::publish_guest(fd).unwrap();
    let mut backing: libc::stat = unsafe { std::mem::zeroed() };
    assert_eq!(unsafe { libc::fstat(fd, &mut backing) }, 0);
    assert_eq!(backing.st_mode & libc::S_IFMT, libc::S_IFDIR);
    assert_eq!(
        crate::sys::fs::stat_fd_kernel(fd).unwrap().st_mode & libc::S_IFMT,
        libc::S_IFCHR
    );
    assert_eq!(chmod_fd(fd, 0o620, &owner, true), 0);
    assert_eq!(
        crate::sys::fs::stat_fd_kernel(fd).unwrap().st_mode & 0o7777,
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
        crate::sys::fs::fchdir([fd as u64, 0, 0, 0, 0, 0]),
        -(crate::errno::ENOTDIR as i64)
    );
    assert_eq!(
        crate::sys::fs::fcntl([fd as u64, 3, 0, 0, 0, 0]),
        crate::sys::fs::O_PATH as i64
    );
    // Exercise syscall dispatch without bionic's fchmod wrapper, which
    // retries EBADF by changing the inode through /proc/self/fd.
    let buffer = name.as_mut_ptr() as u64;
    let epfd = crate::sys::epoll::epoll_create1([0; 6]);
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
            crate::sys::dispatch(&mut context);
            assert_eq!(
                context.x[0] as i64,
                -(crate::errno::EBADF as i64),
                "syscall {nr}"
            );
        }
    };
    reject_fd_ops(fd);
    let copy = crate::sys::fs::dup([fd as u64, 0, 0, 0, 0, 0]);
    assert!(copy >= 0);
    reject_fd_ops(copy as i32);
    assert_eq!(crate::sys::fs::close([copy as u64, 0, 0, 0, 0, 0]), 0);
    let text = crate::sys::fdtab::regular_exec_text().unwrap();
    let record = text
        .lines()
        .find(|line| line.starts_with(&format!("path\t{fd}\t")))
        .unwrap();
    crate::sys::fdtab::insert(
        fd,
        crate::sys::fdtab::Kind::Path(crate::sys::fdtab::PathDescription::new(
            crate::sys::fs::O_PATH,
            None,
        )),
    );
    crate::sys::fdtab::restore_regular_exec(record).unwrap();
    reject_fd_ops(fd);
    assert_eq!(
        crate::sys::fs::stat_fd_kernel(fd).unwrap().st_mode & 0o7777,
        0o620
    );
    assert_eq!(chmod_fd(fd, 0o600, &owner, true), 0);
    assert_eq!(crate::sys::fs::close([fd as u64, 0, 0, 0, 0, 0]), 0);
    assert_eq!(crate::sys::fs::close([epfd as u64, 0, 0, 0, 0, 0]), 0);
}

#[test]
fn fd_metadata_pin_rejects_private_and_preserves_closed_inode() {
    // The test closes its descriptor and gives the number to another
    // file; in its own process no other test can take the vacant slot.
    if crate::sys::fdtab::isolated_kernel_test(
        "sys::fsops::tests::fd_metadata::fd_metadata_pin_rejects_private_and_preserves_closed_inode",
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
    crate::sys::fdtab::publish_guest(raw).unwrap();
    let pinned = crate::sys::fdtab::pin_guest(raw).unwrap();
    assert_eq!(
        fchmod([pinned.descriptor().as_raw_fd() as u64, 0o777, 0, 0, 0, 0]),
        -(crate::errno::EBADF as i64)
    );
    crate::sys::fdtab::withdraw_guest(raw).unwrap();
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
        ftruncate_private(&pinned, 3, &crate::sys::cred::Identity::default()),
        0
    );
    assert_eq!(
        chmod_fd_private(
            &pinned,
            0o640,
            &crate::sys::cred::Identity::default(),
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
        crate::sys::regular_file::Description::new(writable.as_fd(), 2, store.clone())
            .err()
            .unwrap(),
        crate::errno::EPERM
    );
    drop(writable);
    let raw = readonly.as_raw_fd();
    let description =
        crate::sys::regular_file::Description::new(readonly.as_fd(), 0, store).unwrap();
    crate::sys::fdtab::insert(raw, crate::sys::fdtab::Kind::Regular(description));
    crate::sys::fdtab::publish_guest(raw).unwrap();
    assert_eq!(ftruncate([raw as u64, 1, 0, 0, 0, 0]), -(EINVAL as i64));
    assert_eq!(
        fallocate([raw as u64, 0, 0, 16384, 0, 0]),
        -(crate::errno::EBADF as i64)
    );
    assert_eq!(std::fs::read(path).unwrap(), bytes);
    crate::sys::fdtab::withdraw_guest(raw).unwrap();
    crate::sys::fdtab::on_close(raw);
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
    let address = crate::sys::mem::mmap([0, 16384, 3, 1, fd as u64, 0]);
    assert!(address > 0, "actual shared mmap: {address}");
    unsafe { (address as *mut u8).write(0x5a) };
    let mut byte = 0u8;
    assert_eq!(
        crate::sys::fs::pread64([fd as u64, &raw mut byte as u64, 1, 0, 0, 0]),
        1
    );
    assert_eq!(byte, 0x5a);
    let context: crate::context::GuestContext = unsafe { std::mem::zeroed() };
    assert_eq!(
        crate::sys::mem::munmap(&context, [address as u64, 16384, 0, 0, 0, 0]),
        0
    );
    assert_eq!(crate::sys::fs::close([fd as u64, 0, 0, 0, 0, 0]), 0);
    let path = std::env::temp_dir().join(format!("aim-unmapped-metadata-{}", std::process::id()));
    let ordinary = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(&path)
        .unwrap();
    use std::os::fd::AsRawFd;
    assert!(vfs::guest_path_of_host(&path).is_none());
    crate::sys::fdtab::publish_guest(ordinary.as_raw_fd()).unwrap();
    assert_eq!(ftruncate([ordinary.as_raw_fd() as u64, 37, 0, 0, 0, 0]), 0);
    assert_eq!(ordinary.metadata().unwrap().len(), 37);
    crate::sys::fdtab::withdraw_guest(ordinary.as_raw_fd()).unwrap();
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
    crate::sys::fdtab::publish_guest(image.as_raw_fd()).unwrap();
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
    crate::sys::fdtab::withdraw_guest(image.as_raw_fd()).unwrap();
    drop(image);
    std::fs::remove_file(image_path).unwrap();
}
