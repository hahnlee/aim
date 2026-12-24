use super::super::cred::Identity;
use super::open::O_CREAT;
use super::open::{ESPIPE, O_APPEND};
use super::*;
use std::{fs, os::unix::ffi::OsStrExt};

#[test]
fn regular_io_preserves_access_offsets_and_reused_descriptor_types() {
    if fdtab::isolated_kernel_test(
        "sys::fs::dac_tests::regular_io_preserves_access_offsets_and_reused_descriptor_types",
    ) {
        return;
    }
    use std::os::fd::IntoRawFd;
    let (_guard, root) = vfs::test_view();
    let path = root.join("regular-io");
    fs::write(&path, b"abcdef").unwrap();
    let publish = |file: fs::File| {
        let fd = file.into_raw_fd();
        fdtab::publish_guest(fd).unwrap();
        fd as u64
    };
    let reader = publish(fs::File::open(&path).unwrap());
    let writer = publish(fs::File::options().write(true).open(&path).unwrap());
    let mut byte = [0u8];
    let read_byte = |fd, byte: &mut [u8; 1]| read([fd, byte.as_mut_ptr() as u64, 1, 0, 0, 0]);
    assert_eq!(read_byte(reader, &mut byte), 1);
    assert_eq!(byte, *b"a");
    assert_eq!(
        write([reader, b"x".as_ptr() as u64, 1, 0, 0, 0]),
        -(EBADF as i64)
    );
    assert_eq!(read_byte(writer, &mut byte), -(EBADF as i64));
    let alias = dup([reader, 0, 0, 0, 0, 0]);
    assert!(alias >= 0);
    assert_eq!(read_byte(alias as u64, &mut byte), 1);
    assert_eq!(byte, *b"b");
    assert_eq!(lseek([reader, 0, 1, 0, 0, 0]), 2);
    assert_eq!(lseek([reader, u64::MAX, 0, 0, 0, 0]), -(EINVAL as i64));
    assert_eq!(lseek([reader, 0, 1, 0, 0, 0]), 2);
    assert_eq!(lseek([reader, 0, 99, 0, 0, 0]), -(EINVAL as i64));
    assert_eq!(lseek([reader, 0, 3, 0, 0, 0]), 0);
    assert_eq!(lseek([reader, 0, 4, 0, 0, 0]), 6);
    assert_eq!(lseek([reader, 10, 0, 0, 0, 0]), 10);
    assert_eq!(read_byte(reader, &mut byte), 0);
    assert_eq!(read([reader, 1, 1, 0, 0, 0]), -(errno::EFAULT as i64));
    assert_eq!(dup3([writer, reader, 0, 0, 0, 0]), reader as i64);
    assert_eq!(read_byte(reader, &mut byte), -(EBADF as i64));
    assert_eq!(fcntl([reader, 4, O_APPEND, 0, 0, 0]), 0);
    assert_eq!(write([reader, b"g".as_ptr() as u64, 1, 0, 0, 0]), 1);
    assert_eq!(fs::read(&path).unwrap(), b"abcdefg");
    let mut pipe = [0i32; 2];
    assert_eq!(pipe2([pipe.as_mut_ptr() as u64, 0, 0, 0, 0, 0]), 0);
    assert_eq!(dup3([pipe[0] as u64, reader, 0, 0, 0, 0]), reader as i64);
    assert_eq!(lseek([reader, 0, 1, 0, 0, 0]), -ESPIPE);
    assert_eq!(write([pipe[1] as u64, b"p".as_ptr() as u64, 1, 0, 0, 0]), 1);
    assert_eq!(read_byte(reader, &mut byte), 1);
    assert_eq!(byte, *b"p");
    closed(reader as i64);
    let reused = publish(fs::File::open(&path).unwrap());
    assert_eq!(reused, reader);
    assert_eq!(read_byte(reused, &mut byte), 1);
    assert_eq!(byte, *b"a");
    assert_eq!(
        write([reused, b"x".as_ptr() as u64, 1, 0, 0, 0]),
        -(EBADF as i64)
    );
    for fd in [
        reused as i64,
        writer as i64,
        alias,
        pipe[0] as i64,
        pipe[1] as i64,
    ] {
        closed(fd);
    }
}

#[test]
fn write_setid() {
    if fdtab::isolated_kernel_test("sys::fs::dac_tests::write_setid") {
        return;
    }
    let (_view, root) = vfs::test_view();
    let path = root.join("data/write-setid");
    fs::write(&path, b"x").unwrap();
    let fd = open("/data/write-setid", 2, 0, &Identity::default()) as u64;
    assert!((fd as i64) >= 0);
    let alias = dup([fd, 0, 0, 0, 0, 0]) as u64;
    let io = [alias, b"x".as_ptr() as u64, 1, 0, 0, 0];
    assert_eq!(write(io), 1); // Prime the no-set-ID cache before chmod.
    assert_eq!(super::super::fsops::fchmod([fd, 0o6777, 0, 0, 0, 0]), 0);
    assert_eq!(write(io), 1);
    assert_eq!(stat_fd(fd as i32).unwrap().st_mode & 0o7777, 0o6777);
    let header = [0x20080522u32, 0];
    let mut caps = [[0u32; 3]; 2];
    let get = [header.as_ptr() as u64, caps.as_mut_ptr() as u64, 0, 0, 0, 0];
    assert_eq!(super::super::cred::capget(get), 0);
    caps[0][0] &= !(1 << 4);
    let set = [header.as_ptr() as u64, caps.as_ptr() as u64, 0, 0, 0, 0];
    assert_eq!(super::super::cred::capset(set), 0);
    let vectors = [libc::iovec {
        iov_base: b"x".as_ptr() as *mut _,
        iov_len: 1,
    }; 2];
    let vectored = [alias, vectors.as_ptr() as u64, 2, 0, 0, 0];
    for mode in [0o6777, 0o6767, 0o2777, 0o2767] {
        for (call, args) in [
            (write as fn([u64; 6]) -> i64, io),
            (pwrite64, io),
            (writev, vectored),
            (|a| preadv(true, false, a), vectored),
            (|a| preadv(true, true, a), vectored),
        ] {
            assert_eq!(super::super::fsops::fchmod([fd, mode, 0, 0, 0, 0]), 0);
            assert_eq!(write([alias, 0, 0, 0, 0, 0]), 0);
            assert_eq!(
                pwrite64([alias, io[1], 1, u64::MAX, 0, 0]),
                -(EINVAL as i64)
            );
            assert_eq!(stat_fd(fd as i32).unwrap().st_mode as u64 & 0o7777, mode);
            assert!(call(args) > 0);
            let expected = mode & !(0o4000 | if mode & 0o010 != 0 { 0o2000 } else { 0 });
            assert_eq!(
                stat_fd(fd as i32).unwrap().st_mode as u64 & 0o7777,
                expected
            );
        }
    }
    closed(alias as i64);
    closed(fd as i64);
    fs::remove_file(path).unwrap();
}

#[test]
fn fallocate_setid() {
    if fdtab::isolated_kernel_test("sys::fs::dac_tests::fallocate_setid") {
        return;
    }
    use super::super::fsops::{fallocate, fchmod, ftruncate};
    let (_view, root) = vfs::test_view();
    let path = root.join("data/fallocate-setid");
    fs::write(&path, vec![b'x'; 65536]).unwrap();
    let fd = open("/data/fallocate-setid", 2, 0, &Identity::default()) as u64;
    let ro = open("/data/fallocate-setid", 0, 0, &Identity::default()) as u64;
    assert!((fd as i64) >= 0);
    assert!((ro as i64) >= 0);
    let alias = dup([fd, 0, 0, 0, 0, 0]) as u64;
    assert!((alias as i64) >= 0);
    assert_eq!(fallocate([alias, 1, 0, 16384, 0, 0]), 0); // Prime mode cache.
    let header = [0x20080522u32, 0];
    let mut caps = [[0u32; 3]; 2];
    let cap_args = [header.as_ptr() as u64, caps.as_mut_ptr() as u64, 0, 0, 0, 0];
    assert_eq!(super::super::cred::capget(cap_args), 0);
    for privileged in [true, false] {
        if !privileged {
            caps[0][0] &= !(1 << 4);
            assert_eq!(super::super::cred::capset(cap_args), 0);
        }
        for mode in [0o6777, 0o6767, 0o2777, 0o2767] {
            let clear = if privileged {
                0
            } else {
                0o4000 | if mode & 0o010 != 0 { 0o2000 } else { 0 }
            };
            let expected = mode & !clear;
            for (flags, off) in [(0, 0), (0, 65536), (1, 0), (1, 65536), (3, 0)] {
                assert_eq!(ftruncate([fd, 65536, 0, 0, 0, 0]), 0);
                assert_eq!(fchmod([fd, mode, 0, 0, 0, 0]), 0);
                assert_eq!(fallocate([ro, flags, off, 16384, 0, 0]), -(EBADF as i64));
                for (flags, off, len, error) in [
                    (0, 0, 0, EINVAL),
                    (0, u64::MAX, 1, EINVAL),
                    (0, i64::MAX as u64, 1, libc::EFBIG),
                    (8, 0, 16384, errno::EOPNOTSUPP),
                    (16, 0, 16384, errno::EOPNOTSUPP),
                    (32, 0, 16384, errno::EOPNOTSUPP),
                ] {
                    assert_eq!(fallocate([alias, flags, off, len, 0, 0]), -(error as i64));
                }
                // ext4 skips file_modified when the punched range starts at EOF.
                assert_eq!(fallocate([alias, 3, 65536, 16384, 0, 0]), 0);
                assert_eq!(stat_fd(fd as i32).unwrap().st_mode as u64 & 0o7777, mode);
                assert_eq!(fallocate([alias, flags, off, 16384, 0, 0]), 0);
                assert_eq!(
                    stat_fd(fd as i32).unwrap().st_mode as u64 & 0o7777,
                    expected
                );
            }
            assert_eq!(fchmod([fd, mode, 0, 0, 0, 0]), 0);
            assert_eq!(
                fallocate([alias, 1, 0, 1 << 40, 0, 0]),
                -(errno::ENOSPC as i64)
            );
            assert_eq!(
                stat_fd(fd as i32).unwrap().st_mode as u64 & 0o7777,
                expected
            );
        }
    }
    closed(ro as i64);
    closed(alias as i64);
    closed(fd as i64);
    fs::remove_file(path).unwrap();
}

#[test]
fn regular_io_borrow_survives_concurrent_replacement() {
    if fdtab::isolated_kernel_test(
        "sys::fs::dac_tests::regular_io_borrow_survives_concurrent_replacement",
    ) {
        return;
    }
    use std::{
        os::fd::{AsRawFd, IntoRawFd},
        sync::mpsc,
        time::Duration,
    };
    let (_guard, root) = vfs::test_view();
    let path = root.join("regular-io-borrow");
    fs::write(&path, b"a").unwrap();
    let fd = fs::File::open(&path).unwrap().into_raw_fd();
    fdtab::publish_guest(fd).unwrap();
    // Prime the retained type before racing replacement with a pipe.
    drop(fdtab::pin_guest_io(fd).unwrap());
    let held = fdtab::pin_guest_io(fd).unwrap();
    let mut pipe = [0i32; 2];
    assert_eq!(pipe2([pipe.as_mut_ptr() as u64, 0, 0, 0, 0, 0]), 0);
    let (ready, started) = mpsc::channel();
    let (done, result) = mpsc::channel();
    let worker = std::thread::spawn(move || {
        ready.send(()).unwrap();
        done.send(dup3([pipe[0] as u64, fd as u64, 0, 0, 0, 0]))
            .unwrap();
    });
    started.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(matches!(
        result.recv_timeout(Duration::from_millis(50)),
        Err(mpsc::RecvTimeoutError::Timeout)
    ));
    let mut byte = [0u8];
    assert_eq!(
        unsafe { libc::read(held.descriptor().as_raw_fd(), byte.as_mut_ptr().cast(), 1) },
        1
    );
    assert_eq!(byte, *b"a");
    drop(held);
    assert_eq!(
        result.recv_timeout(Duration::from_secs(5)).unwrap(),
        fd as i64
    );
    worker.join().unwrap();
    // Blocking descriptions must be duplicated rather than borrowed.
    let held = fdtab::pin_guest_io(fd).unwrap();
    assert_ne!(held.descriptor().as_raw_fd(), fd);
    assert!(held.regular_access().is_none());
    drop(held);
    for fd in [fd, pipe[0], pipe[1]] {
        closed(fd as i64);
    }
}

fn identity(uid: u32, gid: u32) -> Identity {
    Identity {
        uid: [uid; 4],
        gid: [gid; 4],
        cap_eff: 0,
        cap_perm: 0,
        ..Default::default()
    }
}
fn record(guest: &str, uid: u32, gid: u32, mode: u32) {
    let (host, _) = vfs::lookup(guest);
    let host = CString::new(host.as_os_str().as_bytes()).unwrap();
    attrs::record(
        attrs::Host::Path(&host),
        || guest.into(),
        attrs::Attr {
            uid: Some(uid),
            gid: Some(gid),
            mode: Some(mode),
        },
    );
}
fn open(guest: &str, flags: u64, mode: u64, id: &Identity) -> i64 {
    let path = CString::new(guest).unwrap();
    openat_as(
        [
            vfs::LINUX_AT_FDCWD as u64,
            path.as_ptr() as u64,
            flags,
            mode,
            0,
            0,
        ],
        id,
    )
}
#[track_caller]
fn closed(fd: i64) {
    assert!(fd >= 0, "open failed {fd}");
    assert_eq!(close([fd as u64, 0, 0, 0, 0, 0]), 0);
}
#[test]
fn regular_open_rechecks_permissions_after_replacement() {
    if fdtab::isolated_kernel_test(
        "sys::fs::dac_tests::regular_open_rechecks_permissions_after_replacement",
    ) {
        return;
    }
    let (_guard, root) = vfs::test_view();
    let app = identity(1017, 1017);
    super::super::cred::init(app.clone(), None);
    let path = root.join("data/walked");
    let replacement = root.join("data/replacement");
    fs::write(&path, b"one").unwrap();
    fs::write(&replacement, b"two").unwrap();
    record("/data/walked", 1017, 1017, 0o600);
    record("/data/replacement", 1018, 1018, 0o600);
    let r = vfs::resolve(vfs::LINUX_AT_FDCWD, b"/data/walked", true).unwrap();
    let before = open_permissions(&r, 0, &app, None).unwrap();
    fs::rename(replacement, &path).unwrap();
    assert_eq!(
        openat_host(&r, 0, 0, &app, Some(&before)),
        -(errno::EACCES as i64)
    );
    record("/data/walked", 1017, 1017, 0o600);
    let fd = openat_host(&r, 0, 0, &app, Some(&before));
    closed(super::super::shared_files::opened(fd));
    fs::remove_file(path).unwrap();
}

#[test]
fn concurrent_open_waits_for_created_inode_ownership() {
    if fdtab::isolated_kernel_test(
        "sys::fs::dac_tests::concurrent_open_waits_for_created_inode_ownership",
    ) {
        return;
    }
    use std::{os::fd::AsRawFd, sync::mpsc, time::Duration};
    let (_guard, root) = vfs::test_view();
    let directory = root.join("data/create-publication");
    fs::create_dir(&directory).unwrap();
    record("/data/create-publication", 1017, 1017, 0o700);
    let app = identity(1017, 1017);
    super::super::cred::init(app.clone(), None);
    let parent = CString::new(directory.as_os_str().as_bytes()).unwrap();
    let mut stat: libc::stat = unsafe { std::mem::zeroed() };
    assert_eq!(unsafe { libc::stat(parent.as_ptr(), &mut stat) }, 0);
    let (started, ready) = mpsc::channel();
    let (sent, received) = mpsc::channel();
    let mut threads = Vec::new();
    let early = attrs::with_creation_lock(attrs::Host::Path(&parent), &stat, || {
        // Pause the creator after the host inode exists but before its
        // guest metadata is published. Neither kind of open may see root:root.
        let file = fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(directory.join("database"))
            .unwrap();
        let unpublished = attrs::path_stat("/data/create-publication/database").unwrap();
        assert_eq!(
            (unpublished.st_uid, unpublished.st_mode & 0o777),
            (0, 0o600)
        );
        for flags in [0, O_CREAT | 2] {
            let (started, sent, app) = (started.clone(), sent.clone(), app.clone());
            threads.push(std::thread::spawn(move || {
                started.send(()).unwrap();
                sent.send(open(
                    "/data/create-publication/database",
                    flags,
                    0o666,
                    &app,
                ))
                .unwrap();
            }));
        }
        ready.recv_timeout(Duration::from_secs(5)).unwrap();
        ready.recv_timeout(Duration::from_secs(5)).unwrap();
        let early = received.recv_timeout(Duration::from_millis(100)).ok();
        attrs::created(
            attrs::Host::Fd(file.as_raw_fd()),
            || "/data/create-publication/database".into(),
            None,
        )?;
        Ok(early)
    })
    .unwrap();
    for _ in 0..2 - usize::from(early.is_some()) {
        closed(received.recv_timeout(Duration::from_secs(5)).unwrap());
    }
    for thread in threads {
        thread.join().unwrap();
    }
    if let Some(fd) = early {
        closed(fd);
        panic!("open observed an inode before ownership publication");
    }
    let stat = attrs::path_stat("/data/create-publication/database").unwrap();
    assert_eq!(
        (stat.st_uid, stat.st_gid, stat.st_mode & 0o777),
        (1017, 1017, 0o600)
    );
    fs::remove_dir_all(directory).unwrap();
}
/// An open of a published file goes without its directory's lock while
/// no creation is in progress there (#3007): another holder of the
/// lock, a chmod of the directory say, does not hold it up. A creation
/// that began since it looked sends it to the lock.
#[test]
fn an_open_goes_without_the_directory_lock_while_no_creation_is_in_progress() {
    if fdtab::isolated_kernel_test(
        "sys::fs::dac_tests::an_open_goes_without_the_directory_lock_while_no_creation_is_in_progress",
    ) {
        return;
    }
    use std::{sync::mpsc, time::Duration};
    let (_guard, root) = vfs::test_view();
    let directory = root.join("data/open-quiet");
    fs::create_dir(&directory).unwrap();
    fs::write(directory.join("file"), b"").unwrap();
    record("/data/open-quiet", 1017, 1017, 0o700);
    record("/data/open-quiet/file", 1017, 1017, 0o600);
    let app = identity(1017, 1017);
    super::super::cred::init(app.clone(), None);
    let parent = CString::new(directory.as_os_str().as_bytes()).unwrap();
    let mut stat: libc::stat = unsafe { std::mem::zeroed() };
    assert_eq!(unsafe { libc::stat(parent.as_ptr(), &mut stat) }, 0);
    let (sent, received) = mpsc::channel();
    let opener = attrs::with_inode_lock(attrs::Host::Path(&parent), &stat, || {
        let app = app.clone();
        let opener = std::thread::spawn(move || {
            sent.send(open("/data/open-quiet/file", 0, 0, &app))
                .unwrap();
        });
        closed(received.recv_timeout(Duration::from_secs(5)).unwrap());
        Ok(opener)
    })
    .unwrap();
    opener.join().unwrap();
    let quiet = attrs::Quiet::of(&stat).unwrap();
    attrs::with_creation_lock(attrs::Host::Path(&parent), &stat, || {
        assert!(attrs::Quiet::of(&stat).is_none());
        Ok(())
    })
    .unwrap();
    assert!(!quiet.kept());
    assert!(attrs::Quiet::of(&stat).unwrap().kept());
    fs::remove_dir_all(directory).unwrap();
}
#[test]
fn typed_path_fileport_import_preserves_roles_flags_and_duplicate_lifetime() {
    if fdtab::isolated_kernel_test(
        "sys::fs::dac_tests::typed_path_fileport_import_preserves_roles_flags_and_duplicate_lifetime",
    ) {
        return;
    }
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    let (_guard, root) = vfs::test_view();
    let path = root.join("typed-path-import");
    fs::write(&path, b"path-only").unwrap();
    let native = CString::new(path.as_os_str().as_bytes()).unwrap();
    let backing = unsafe {
        OwnedFd::from_raw_fd(libc::open(
            native.as_ptr(),
            libc::O_EVTONLY | libc::O_CLOEXEC,
        ))
    };
    assert!(backing.as_raw_fd() >= 0);
    let before = stat_fd_kernel(backing.as_raw_fd()).unwrap();
    let flags = (O_PATH | O_NOFOLLOW) as u32;
    let capability = aim_binder_host::path_file::create(backing, flags).unwrap();
    assert_eq!(
        aim_binder_host::path_file::registered_class_result(capability.carrier.as_raw_fd())
            .unwrap(),
        aim_binder_host::path_file::CLASS
    );
    let port = aim_binder_host::mach::fd_to_port(capability.carrier.as_raw_fd()).unwrap();
    let incoming = aim_binder_host::mach::port_to_fd(port).unwrap();
    aim_binder_host::mach::release_send(port);
    assert_eq!(
        unsafe { libc::fcntl(incoming, libc::F_SETFD, libc::FD_CLOEXEC) },
        0
    );
    fdtab::install_path(incoming).unwrap();
    fdtab::publish_guest(incoming).unwrap();
    let after = stat_fd(incoming).unwrap();
    assert_eq!(
        (after.st_dev, after.st_ino, after.st_mode),
        (before.st_dev, before.st_ino, before.st_mode)
    );
    assert_eq!(fcntl([incoming as u64, 3, 0, 0, 0, 0]), flags as i64);
    assert_eq!(
        fcntl([incoming as u64, 1, 0, 0, 0, 0]),
        libc::FD_CLOEXEC as i64
    );
    let exported = fdtab::export_fd(incoming).unwrap();
    assert!(fdtab::is_hidden(exported.fd));
    assert_eq!(
        aim_binder_host::path_file::registered_class_result(exported.fd).unwrap(),
        aim_binder_host::path_file::CLASS
    );
    let alias = dup([incoming as u64, 0, 0, 0, 0, 0]);
    assert!(alias >= 0);
    closed(incoming as i64);
    drop(capability);
    drop(exported);
    let mut byte = 0u8;
    assert_eq!(
        read([alias as u64, (&mut byte as *mut u8) as u64, 1, 0, 0, 0]),
        -9
    );
    let mut writer = super::super::fork_state::Writer::default();
    fdtab::fork_save(&mut writer);
    let bytes = writer.into_bytes();
    let mut reader = super::super::fork_state::Reader::new(&bytes);
    fdtab::fork_restore(&mut reader);
    assert!(reader.ok());
    assert_eq!(fcntl([alias as u64, 3, 0, 0, 0, 0]), flags as i64);
    assert_eq!(
        pread64([alias as u64, (&mut byte as *mut u8) as u64, 1, 0, 0, 0]),
        -9
    );
    closed(alias);
    fs::remove_file(path).unwrap();
}

#[test]
fn hidden_kernel_descriptor_is_not_a_guest_io_or_dup_target() {
    use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd};
    let (_guard, root) = vfs::test_view();
    let path = root.join("kernel-private-fd");
    fs::write(&path, b"kernel-private-bytes").unwrap();
    let file = fs::File::open(&path).unwrap();
    let hidden = fdtab::hide(file.into_raw_fd());
    let file = unsafe { std::os::fd::OwnedFd::from_raw_fd(hidden) };
    let mut byte = 0u8;
    assert_eq!(
        read([hidden as u64, (&mut byte as *mut u8) as u64, 1, 0, 0, 0]),
        -9
    );
    assert_eq!(write([hidden as u64, b"x".as_ptr() as u64, 1, 0, 0, 0]), -9);
    assert_eq!(stat_fd(hidden).err(), Some(-9));
    assert_eq!(fcntl([hidden as u64, 3, 0, 0, 0, 0]), -9);
    assert_eq!(ioctl([hidden as u64, 0, 0, 0, 0, 0]), -9);
    assert_eq!(
        super::super::mem::mmap([0, 4096, 1, 2, hidden as u64, 0]),
        -9
    );
    assert_eq!(
        super::super::dir::getdents64([hidden as u64, (&mut byte as *mut u8) as u64, 1, 0, 0, 0]),
        -9
    );
    assert_eq!(fdtab::export_fd(hidden).err().unwrap(), errno::EBADF);
    assert_eq!(dup([hidden as u64, 0, 0, 0, 0, 0]), -9);
    let source = fs::File::open(&path).unwrap();
    assert_eq!(
        dup3([source.as_raw_fd() as u64, hidden as u64, 0, 0, 0, 0]),
        -9
    );
    assert!(super::super::procfs::fd_link(hidden).is_none());
    // The kernel owner retains the same descriptor and bytes after rejected guest operations.
    assert_eq!(
        unsafe { libc::read(hidden, (&mut byte as *mut u8).cast(), 1) },
        1
    );
    assert_eq!(byte, b'k');
    fdtab::unhide(hidden);
    drop(file);
    fs::remove_file(path).unwrap();
}

/// A file created with no permissions, so no one reads it while it
/// is written, then made readable through its descriptor (as
/// FileBlobCache writes a shader cache): its creator owns it, with the
/// group of its set-group-ID directory, and the mode set.
#[test]
fn a_file_created_with_no_permissions_is_its_creators_and_takes_fchmod() {
    if fdtab::isolated_kernel_test(
        "sys::fs::dac_tests::a_file_created_with_no_permissions_is_its_creators_and_takes_fchmod",
    ) {
        return;
    }
    let (_guard, _root) = vfs::test_view();
    let base = "/data/aim-create-mode-zero";
    let (host, _) = vfs::lookup(base);
    if host.exists() {
        fs::remove_dir_all(&host).unwrap();
    }
    fs::create_dir_all(host.join("cache")).unwrap();
    record(base, 1000, 1000, 0o755);
    record(&format!("{base}/cache"), 10154, 20154, 0o2771);
    let mut app = identity(10154, 10154);
    app.groups.push(20154);
    super::super::cred::init(app.clone(), None);
    let file = format!("{base}/cache/shaders");
    let fd = open(&file, O_CREAT | O_EXCL | 2, 0, &app);
    assert!(fd >= 0, "open failed {fd}");
    assert_eq!(write([fd as u64, b"cache".as_ptr() as u64, 5, 0, 0, 0]), 5);
    assert_eq!(
        super::super::fsops::fchmod([fd as u64, 0o400, 0, 0, 0, 0]),
        0
    );
    closed(fd);
    let stat = stat_at_as(vfs::LINUX_AT_FDCWD, file.as_bytes(), 0, &app).unwrap();
    assert_eq!(
        (stat.st_uid, stat.st_gid, stat.st_mode as u32 & 0o7777),
        (10154, 20154, 0o400)
    );
    closed(open(&file, 0, 0, &app));
}

#[test]
fn image_stat_preserves_guest_open_permissions() {
    if fdtab::isolated_kernel_test(
        "sys::fs::dac_tests::image_stat_preserves_guest_open_permissions",
    ) {
        return;
    }
    let (_guard, root) = vfs::test_view();
    let host = root.join("root/private");
    fs::write(&host, b"private").unwrap();
    let host = CString::new(host.as_os_str().as_bytes()).unwrap();
    let mut inode = b"DARI\x01\0\0\0".to_vec();
    for word in [10101_u32, 10101, 0o100400] {
        inode.extend_from_slice(&word.to_le_bytes());
    }
    assert!(attrs::set(attrs::Host::Path(&host), c"dev.aim.android-inode", &inode).unwrap());
    let r = vfs::resolve(vfs::LINUX_AT_FDCWD, b"/private", true).unwrap();
    let stat = attrs::host_stat(attrs_host(&r)).unwrap();
    let owner = identity(10101, 10101);
    let outsider = identity(10102, 10102);
    // The fixture is backed by writable storage. Exercise both paths
    // with the same host stat and guest metadata.
    for known in [None, Some(&stat)] {
        let check = |flags, id: &Identity| {
            open_permissions(&r, flags, id, known).map(|raw| {
                assert_eq!(raw.st_uid, stat.st_uid);
                assert_eq!(raw.st_mode, stat.st_mode);
                assert_eq!(raw.st_ino, stat.st_ino);
            })
        };
        assert_eq!(check(0, &owner), Ok(()));
        assert_eq!(check(0, &outsider), Err(errno::EACCES));
        assert_eq!(check(O_DIRECTORY, &outsider), Err(errno::ENOTDIR));
        assert_eq!(check(O_PATH, &outsider), Ok(()));
        let mut capable = identity(10102, 10102);
        let read = 1 << crate::sys::cred::CAP_DAC_READ_SEARCH;
        let access = 1 << crate::sys::cred::CAP_DAC_OVERRIDE;
        capable.cap_perm = read | access;
        assert_eq!(check(0, &capable), Err(errno::EACCES));
        capable.cap_eff = read;
        assert_eq!(check(0, &capable), Ok(()));
        assert_eq!(check(O_TRUNC, &capable), Err(errno::EACCES));
        assert_eq!(check(2, &capable), Err(errno::EACCES));
        capable.cap_eff = access;
        assert_eq!(check(O_TRUNC, &capable), Ok(()));
        assert_eq!(check(O_DIRECTORY, &capable), Err(errno::ENOTDIR));
        assert_eq!(check(O_CREAT | O_EXCL, &capable), Err(errno::EEXIST));
    }
}

#[test]
fn guest_dac_enforces_search_file_access_and_create_flags() {
    if fdtab::isolated_kernel_test(
        "sys::fs::dac_tests::guest_dac_enforces_search_file_access_and_create_flags",
    ) {
        return;
    }
    let (_guard, _root) = vfs::test_view();
    let base = "/data/aim-dac-regression";
    // /data uses the test view's data root, irrespective of this helper's root return.
    let (host, _) = vfs::lookup(base);
    if host.exists() {
        fs::remove_dir_all(&host).unwrap();
    }
    fs::create_dir_all(host.join("owner")).unwrap();
    for name in ["private", "public", "noaccess", "group"] {
        fs::write(host.join("owner").join(name), b"intact").unwrap();
    }
    record(base, 1000, 1000, 0o755);
    record(&format!("{base}/owner"), 10101, 10101, 0o700);
    for (name, mode) in [
        ("private", 0o600),
        ("public", 0o644),
        ("noaccess", 0),
        ("group", 0o640),
    ] {
        record(&format!("{base}/owner/{name}"), 10101, 10222, mode);
    }
    let owner = identity(10101, 10101);
    let outsider = identity(10102, 10102);
    let private = format!("{base}/owner/private");
    let public = format!("{base}/owner/public");
    closed(open(&private, 0, 0, &owner));
    assert_eq!(open(&private, 0, 0, &outsider), -13);
    assert_eq!(open(&public, 0, 0, &outsider), -13);
    assert_eq!(
        resolve_as(
            vfs::LINUX_AT_FDCWD,
            public.as_bytes(),
            true,
            &outsider,
            attrs::FS
        )
        .err(),
        Some(errno::EACCES)
    );
    // Stat needs only ancestor search: stat of the final private directory is legal.
    assert!(
        stat_at_as(
            vfs::LINUX_AT_FDCWD,
            format!("{base}/owner").as_bytes(),
            0,
            &outsider
        )
        .is_ok()
    );
    assert_eq!(
        stat_at_as(vfs::LINUX_AT_FDCWD, public.as_bytes(), 0, &outsider).err(),
        Some(-13)
    );
    record(&format!("{base}/owner"), 10101, 10101, 0o711);
    closed(open(&public, 0, 0, &outsider));
    assert_eq!(open(&private, 0, 0, &outsider), -13);
    assert_eq!(open(&public, 1 | O_TRUNC, 0, &outsider), -13);
    assert_eq!(fs::read(host.join("owner/public")).unwrap(), b"intact");
    assert_eq!(
        open(&private, O_CREAT | O_EXCL, 0o600, &outsider),
        -(errno::EEXIST as i64)
    );
    assert_eq!(
        open(
            &format!("{base}/owner/missing"),
            O_CREAT | 1,
            0o600,
            &outsider
        ),
        -13
    );
    let created = format!("{base}/owner/new");
    closed(open(&created, O_CREAT | O_EXCL | 2, 0, &owner));
    assert_eq!(open(&created, 0, 0, &owner), -13);
    // An existing O_CREAT target must pass its own permissions even when
    // the caller may create in the directory. Recheck after a mode change.
    assert_eq!(open(&created, O_CREAT | 1, 0o600, &owner), -13);
    record(&created, 10101, 10101, 0o600);
    closed(open(&created, O_CREAT | 1, 0, &owner));
    record(&created, 10101, 10101, 0o400);
    assert_eq!(open(&created, O_CREAT | 1 | O_TRUNC, 0o600, &owner), -13);
    closed(open(&created, O_CREAT, 0, &owner));
    let mut group = outsider.clone();
    group.groups.push(10222);
    closed(open(&format!("{base}/owner/group"), 0, 0, &group));
    assert_eq!(open(&format!("{base}/owner/group"), 1, 0, &group), -13);
    // Owner bits take precedence, even when supplementary group bits grant more.
    record(&format!("{base}/owner/group"), 10102, 10222, 0o040);
    assert_eq!(open(&format!("{base}/owner/group"), 0, 0, &group), -13);
    std::os::unix::fs::symlink("private", host.join("owner/link")).unwrap();
    let link = format!("{base}/owner/link");
    assert_eq!(open(&link, O_NOFOLLOW, 0, &owner), -(errno::ELOOP as i64));
    assert_eq!(
        open(&link, O_CREAT | O_EXCL, 0, &owner),
        -(errno::EEXIST as i64)
    );
    closed(open(&link, 0, 0, &owner));
    let opath = open(
        &format!("{base}/owner/noaccess"),
        O_PATH | O_TRUNC | O_CREAT | 2,
        0,
        &outsider,
    );
    assert!(opath >= 0);
    let mut byte = 0u8;
    assert_eq!(
        read([opath as u64, (&mut byte as *mut u8) as u64, 1, 0, 0, 0]),
        -(errno::EBADF as i64)
    );
    assert_eq!(write([opath as u64, b"x".as_ptr() as u64, 1, 0, 0, 0]), -9);
    assert_eq!(
        pread64([opath as u64, (&mut byte as *mut u8) as u64, 1, 0, 0, 0]),
        -9
    );
    assert_eq!(
        pwrite64([opath as u64, b"x".as_ptr() as u64, 1, 0, 0, 0]),
        -9
    );
    assert_eq!(ioctl([opath as u64, 0, 0, 0, 0, 0]), -9);
    assert_eq!(
        super::super::mem::mmap([0, 4096, 1, 2, opath as u64, 0]),
        -9
    );
    assert!(stat_fd(opath as i32).is_ok());
    assert_eq!(fcntl([opath as u64, 3, 0, 0, 0, 0]), O_PATH as i64);
    let copy = fcntl([opath as u64, 0, 0, 0, 0, 0]);
    assert!(copy >= 0);
    assert_eq!(
        read([copy as u64, (&mut byte as *mut u8) as u64, 1, 0, 0, 0]),
        -9
    );
    closed(copy);
    closed(opath);
    let link_path = open(&link, O_PATH | O_NOFOLLOW, 0, &outsider);
    assert_eq!(
        stat_fd(link_path as i32).unwrap().st_mode & libc::S_IFMT,
        libc::S_IFLNK
    );
    closed(link_path);
    let directory_path = open(&format!("{base}/owner"), O_PATH | O_DIRECTORY, 0, &outsider);
    assert!(directory_path >= 0);
    let mut entries = [0u8; 1024];
    assert_eq!(
        super::super::dir::getdents64([
            directory_path as u64,
            entries.as_mut_ptr() as u64,
            1024,
            0,
            0,
            0
        ]),
        -9
    );
    closed(directory_path);
    assert_eq!(
        open(&private, O_PATH | O_DIRECTORY, 0, &outsider),
        -(errno::ENOTDIR as i64)
    );
    // An already-open dirfd begins the walk there, without checking its ancestors again.
    let dir = open(&format!("{base}/owner"), O_DIRECTORY, 0, &owner);
    assert!(dir >= 0);
    record(base, 1000, 1000, 0o700);
    let relative = CString::new("public").unwrap();
    closed(openat_as(
        [dir as u64, relative.as_ptr() as u64, 0, 0, 0, 0],
        &outsider,
    ));
    closed(dir as i64);
    record(base, 1000, 1000, 0o755);
    fs::remove_dir_all(&host).unwrap();
}
