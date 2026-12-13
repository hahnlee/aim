use super::*;
use std::{
    fs,
    os::fd::{AsFd, AsRawFd},
    sync::Arc,
};
#[test]
fn readonly_truncate_uses_writable_inode_admission_and_verity_preserves_data() {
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
    let data = std::fs::File::open(&path).unwrap();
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
    drop(data);
    fs::remove_file(path).unwrap();
    let _ = root;
}
