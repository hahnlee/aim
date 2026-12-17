//! Cross-check the sealed volume against the xattrs that define guest DAC.
use aim_storage::{image_attrs::Index, system::ImageLease};
use std::{
    ffi::CString,
    fs,
    os::unix::{ffi::OsStrExt, fs::MetadataExt},
};

#[test]
fn derived_inode_attributes_match_xattrs() {
    let Some(root) = aim_paths::input(aim_paths::derived_image(), "derived-image") else {
        return;
    };
    let _lease = ImageLease::read_root(&root).unwrap().unwrap();
    let dev = root.metadata().unwrap().dev() as i32;
    assert!(Index::open(&root, dev ^ 1).is_none());
    let index = Index::open(&root, dev).unwrap();
    let mut pending = vec![root];
    let mut checked = 0;
    while let Some(path) = pending.pop() {
        let meta = path.symlink_metadata().unwrap();
        if meta.is_dir() {
            for entry in fs::read_dir(&path).unwrap() {
                pending.push(entry.unwrap().path());
            }
        } else if !meta.is_file() {
            continue;
        }
        let name = CString::new(path.as_os_str().as_bytes()).unwrap();
        let mut expected = [0u8; 20];
        // SAFETY: terminated path and local output buffers.
        let mut st = unsafe { std::mem::zeroed::<libc::stat>() };
        assert_eq!(unsafe { libc::lstat(name.as_ptr(), &mut st) }, 0);
        let n = unsafe {
            libc::getxattr(
                name.as_ptr(),
                c"dev.aim.android-inode".as_ptr(),
                expected.as_mut_ptr().cast(),
                expected.len(),
                0,
                libc::XATTR_NOFOLLOW,
            )
        };
        if n < 0 {
            assert_eq!(
                std::io::Error::last_os_error().raw_os_error(),
                Some(libc::ENOATTR)
            );
            expected.fill(0);
        } else {
            assert_eq!(n, 20);
        }
        assert_eq!(
            index.get(&st),
            Some(expected.as_slice()),
            "{}",
            path.display()
        );
        st.st_dev ^= 1;
        assert_eq!(index.get(&st), None);
        checked += 1;
    }
    assert!(checked > 1);
    eprintln!("checked {checked} image paths");
}
