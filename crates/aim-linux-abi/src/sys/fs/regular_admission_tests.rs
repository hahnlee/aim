use super::open::O_CREAT;
use super::*;
use std::{
    ffi::CStr,
    fs,
    os::fd::{AsFd, AsRawFd},
    sync::Arc,
};
/// Enables verity on the host file `path`. Returns its proof's host path.
fn enable_verity(path: &std::path::Path) -> std::path::PathBuf {
    let data = std::fs::File::open(path).unwrap();
    let mut locator = fs::read(vfs::runtime_dir().unwrap().join("fs-verity-root")).unwrap();
    let store_root = std::path::PathBuf::from(std::ffi::OsStr::from_bytes(
        &locator.split_off(b"AIMVRTROOT01\0".len()),
    ));
    let store = Arc::new(
        aim_storage::fsverity::Store::new(
            &store_root,
            &vfs::runtime_dir().unwrap().join("fs-verity-leases"),
        )
        .unwrap(),
    );
    let admission = store.lock_inode(&data).unwrap();
    let enable = admission.begin_enable().unwrap();
    drop(admission);
    let prepared = enable
        .build(
            aim_storage::fsverity::BuildOptions::new(1, 4096, vec![], 16384, 4096).unwrap(),
            &[],
            || false,
        )
        .unwrap();
    enable.commit(prepared).unwrap();
    let identity = aim_storage::inode_lease::Identity::from_fd(data.as_fd()).unwrap();
    let name: String = (identity.to_bytes().iter())
        .map(|byte| format!("{byte:02x}"))
        .collect();
    store_root.join(name)
}

/// `__fsverity_file_open`: an open for reading checks the descriptor, one for writing is refused
/// whatever it holds.
#[test]
fn open_checks_the_verity_descriptor() {
    let (_guard, _) = vfs::test_view();
    fdtab::install_storage_registrar().unwrap();
    let name = c"/data/verity-descriptor";
    let path = vfs::lookup(name.to_str().unwrap()).0;
    fs::write(&path, b"verity data").unwrap();
    let proof = enable_verity(&path);
    let open = |flags| {
        let at = vfs::LINUX_AT_FDCWD as u64;
        let fd = openat([at, name.as_ptr() as u64, flags, 0, 0, 0]);
        if fd < 0 {
            return fd;
        }
        close([fd as u64, 0, 0, 0, 0, 0])
    };
    assert_eq!(open(0), 0);
    let valid = fs::read(&proof).unwrap();
    let mut corrupt = valid.clone();
    corrupt[64] ^= 1;
    fs::remove_file(&proof).unwrap();
    fs::write(&proof, corrupt).unwrap();
    assert_eq!(open(0), -(errno::EIO as i64));
    assert_eq!(open(2), -(errno::EPERM as i64));
    assert_eq!(open(O_PATH), 0);
    // A descriptor of another size than the file's.
    fs::write(&proof, valid).unwrap();
    assert_eq!(open(0), 0);
    fs::write(&path, b"verity").unwrap();
    assert_eq!(open(0), -(errno::EINVAL as i64));
    fs::remove_file(proof).unwrap();
    fs::remove_file(path).unwrap();
}

#[test]
fn readonly_truncate_uses_writable_inode_admission_and_verity_preserves_data() {
    // A child another test starts holds the closed writer until its exec, as on Linux.
    if fdtab::isolated_kernel_test(
        "sys::fs::regular_admission_tests::readonly_truncate_uses_writable_inode_admission_and_verity_preserves_data",
    ) {
        return;
    }
    let (_guard, root) = vfs::test_view();
    fdtab::install_storage_registrar().unwrap();
    let name = std::ffi::CString::new("/data/readonly-truncate-owner").unwrap();
    let path = vfs::lookup(name.to_str().unwrap()).0;
    fs::write(&path, b"truncate this exact inode").unwrap();
    let fd = openat([
        vfs::LINUX_AT_FDCWD as u64,
        name.as_ptr() as u64,
        O_TRUNC,
        0,
        0,
        0,
    ]);
    assert!(fd >= 0, "readonly truncate fd {fd}");
    assert_eq!(fs::metadata(&path).unwrap().len(), 0);
    let byte = b'x';
    assert_eq!(
        write([fd as u64, (&byte as *const u8) as u64, 1, 0, 0, 0]),
        -9
    );
    assert_eq!(close([fd as u64, 0, 0, 0, 0, 0]), 0);
    fs::write(&path, b"unchanged verity data").unwrap();
    let proof = enable_verity(&path);
    assert_eq!(
        openat([
            vfs::LINUX_AT_FDCWD as u64,
            name.as_ptr() as u64,
            O_TRUNC,
            0,
            0,
            0
        ]),
        -(errno::EPERM as i64)
    );
    assert_eq!(fs::read(&path).unwrap(), b"unchanged verity data");
    let fd = openat([vfs::LINUX_AT_FDCWD as u64, name.as_ptr() as u64, 0, 0, 0, 0]);
    assert!(fd >= 0);
    let mut bytes = [0u8; 32];
    let n = read([
        fd as u64,
        bytes.as_mut_ptr() as u64,
        bytes.len() as u64,
        0,
        0,
        0,
    ]);
    assert_eq!(&bytes[..n as usize], b"unchanged verity data");
    assert_eq!(close([fd as u64, 0, 0, 0, 0, 0]), 0);
    fs::remove_file(proof).unwrap();
    fs::remove_file(path).unwrap();
    let _ = root;
}

#[test]
fn mapping_keeps_the_private_pin_after_guest_close_and_replacement() {
    let (_guard, _) = vfs::test_view();
    fdtab::install_storage_registrar().unwrap();
    let name = c"/data/mapping-pin";
    let path = vfs::lookup(name.to_str().unwrap()).0;
    fs::write(&path, b"first").unwrap();
    let fd = openat([vfs::LINUX_AT_FDCWD as u64, name.as_ptr() as u64, 0, 0, 0, 0]);
    assert!(fd >= 0);
    let pin = fdtab::pin_guest(fd as i32).unwrap();
    assert!(matches!(pin.kind(), Some(Kind::Regular(_))));
    let private = pin.descriptor().as_raw_fd();
    let data = pin.into_mapping_file().unwrap();
    assert_eq!(data.as_raw_fd(), private);
    assert!(fdtab::is_hidden(private));
    assert!(!fdtab::visible(private));
    assert!(fdtab::get(private).is_none());
    assert_eq!(close([fd as u64, 0, 0, 0, 0, 0]), 0);
    fs::remove_file(&path).unwrap();
    fs::write(&path, b"later").unwrap();
    let mut bytes = [0u8; 5];
    // SAFETY: the transferred descriptor is live and the buffer is writable.
    assert_eq!(
        unsafe { libc::pread(private, bytes.as_mut_ptr().cast(), bytes.len(), 0) },
        5
    );
    assert_eq!(&bytes, b"first");
    drop(data);
    assert!(!fdtab::is_hidden(private));
    fs::remove_file(path).unwrap();
}

/// The fstab gives `fsverity` and `fileencryption` to /data alone, and /metadata is a filesystem
/// of its own.
#[test]
fn metadata_has_no_verity_or_encryption_and_is_not_the_data_filesystem() {
    use super::super::fsops::{linkat, renameat};
    let (_guard, root) = vfs::test_view();
    fdtab::install_storage_registrar().unwrap();
    let c = |path: &str| std::ffi::CString::new(path).unwrap();
    let at = vfs::LINUX_AT_FDCWD as u64;
    let [data, metadata, moved, absent] = [
        "/data/volume-file",
        "/metadata/volume-file",
        "/metadata/volume-moved",
        "/data/volume-absent",
    ]
    .map(c);
    for (name, verity) in [(&data, true), (&metadata, false)] {
        let fd = openat([at, name.as_ptr() as u64, O_CREAT | 2, 0o600, 0, 0]);
        assert!(fd >= 0, "{name:?}: {fd}");
        assert_eq!(write([fd as u64, name.as_ptr() as u64, 5, 0, 0, 0]), 5);
        let regular = matches!(fdtab::get(fd as i32), Some(Kind::Regular(_)));
        assert_eq!(regular, verity, "{name:?}");
        if !verity {
            let pin = fdtab::pin_guest(fd as i32).unwrap();
            // FS_IOC_ENABLE_VERITY, FS_IOC_MEASURE_VERITY
            for request in [0x4080_6685, 0xc004_6686] {
                assert_eq!(
                    super::super::fsverity_ioctl::ioctl(&pin, request, 0),
                    Some(-(errno::EOPNOTSUPP as i64))
                );
            }
            // FS_IOC_SET_ENCRYPTION_POLICY
            assert_eq!(
                super::super::fscrypt::ioctl(fd as i32, 0x800c_6613, 0),
                Some(-(errno::EOPNOTSUPP as i64))
            );
        }
        assert_eq!(close([fd as u64, 0, 0, 0, 0, 0]), 0);
    }
    // Each filesystem has a device of its own, by name and by descriptor.
    let device = |name: &CStr| {
        let stat = stat_at(vfs::LINUX_AT_FDCWD, name.to_bytes(), 0)
            .unwrap()
            .st_dev;
        let fd = openat([at, name.as_ptr() as u64, 0, 0, 0, 0]);
        assert_eq!(stat_fd_guest(fd as i32).unwrap().st_dev, stat, "{name:?}");
        assert_eq!(close([fd as u64, 0, 0, 0, 0, 0]), 0);
        stat
    };
    assert_ne!(device(&data), device(&metadata));
    assert_eq!(device(&data), device(c"/data"));
    assert_eq!(device(&metadata), device(c"/metadata"));
    let rename =
        |old: &CStr, new: &CStr| renameat([at, old.as_ptr() as u64, at, new.as_ptr() as u64, 0, 0]);
    let link =
        |old: &CStr, new: &CStr| linkat([at, old.as_ptr() as u64, at, new.as_ptr() as u64, 0, 0]);
    for change in [&rename as &dyn Fn(&CStr, &CStr) -> i64, &link] {
        assert_eq!(change(&data, &moved), -18);
        assert_eq!(change(&metadata, &absent), -18);
    }
    assert_eq!(link(&absent, &moved), -(ENOENT as i64));
    assert_eq!(link(&data, &metadata), -(errno::EEXIST as i64));
    assert_eq!(link(&metadata, &moved), 0);
    assert_eq!(rename(&moved, &metadata), 0);
    fs::remove_file(root.join("data/volume-file")).unwrap();
    fs::remove_file(root.join("metadata/volume-file")).unwrap();
    let _ = fs::remove_file(root.join("metadata/volume-moved"));
}
