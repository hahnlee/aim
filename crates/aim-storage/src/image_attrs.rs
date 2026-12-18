//! Original Android inode attributes on a sealed derived volume. The index
//! lives outside the guest root. Image attachment can change the device
//! number, so verify the volume at open and match inode and ctime per hit.
use std::ffi::CString;
use std::fs;
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;

pub const NAME: &str = "android-inodes-v1";
const WIDTH: usize = 44;
type Row = [u8; WIDTH];

fn key(ino: u64, sec: i64, nsec: i64) -> [u8; 24] {
    let mut k = [0; 24];
    k[..8].copy_from_slice(&ino.to_be_bytes());
    k[8..16].copy_from_slice(&sec.to_be_bytes());
    k[16..].copy_from_slice(&nsec.to_be_bytes());
    k
}

/// Called on the new private shadow after the overlay is complete.
pub fn build(mount: &Path) -> io::Result<()> {
    let mut pending = vec![crate::system::root(mount)];
    let mut rows = Vec::new();
    while let Some(path) = pending.pop() {
        let meta = path.symlink_metadata()?;
        if meta.is_dir() {
            for entry in path.read_dir()? {
                pending.push(entry?.path());
            }
        } else if !meta.is_file() {
            continue;
        }
        let name = CString::new(path.as_os_str().as_bytes())?;
        let mut row = [0u8; WIDTH];
        row[..24].copy_from_slice(&key(meta.ino(), meta.ctime(), meta.ctime_nsec()));
        // SAFETY: a terminated path and the final 20 bytes of this row.
        let n = unsafe {
            libc::getxattr(
                name.as_ptr(),
                c"dev.aim.android-inode".as_ptr(),
                row[24..].as_mut_ptr().cast(),
                20,
                0,
                libc::XATTR_NOFOLLOW,
            )
        };
        if n == -1 && io::Error::last_os_error().raw_os_error() == Some(libc::ENOATTR) {
            row[24..].fill(0);
        } else if n != 20 {
            // Leave failures and unknown encodings to the normal lookup.
            continue;
        }
        rows.push(row);
    }
    rows.sort_unstable();
    rows.dedup();
    use std::io::Write;
    let mut file = fs::File::create_new(mount.join(NAME))?;
    file.write_all(rows.as_flattened())?;
    file.sync_all()
}

struct Mapping {
    base: usize,
    len: usize,
}
impl Drop for Mapping {
    fn drop(&mut self) {
        // SAFETY: this mapping is owned by the index.
        unsafe { libc::munmap(self.base as *mut _, self.len) };
    }
}

pub struct Index {
    mapping: Mapping,
    dev: i32,
}
impl Index {
    pub fn open(root: &Path, dev: i32) -> Option<Self> {
        if root.file_name()? != "root" {
            return None;
        }
        let path = root.parent()?.join(NAME);
        let file = fs::File::options()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)
            .ok()?;
        let meta = file.metadata().ok()?;
        let len = usize::try_from(meta.len()).ok()?;
        if !meta.is_file()
            || meta.dev() != dev as u64
            || len == 0
            || len > isize::MAX as usize
            || !len.is_multiple_of(WIDTH)
        {
            return None;
        }
        let fd = file.as_raw_fd();
        // SAFETY: local output buffer and a live descriptor. A read-only
        // mount prevents truncation throughout the lifetime of the mapping.
        let mut info = unsafe { std::mem::zeroed::<libc::statfs>() };
        if unsafe { libc::fstatfs(fd, &mut info) } != 0
            || info.f_flags & libc::MNT_RDONLY as u32 == 0
        {
            return None;
        }
        // SAFETY: the sealed file contains exactly len bytes.
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ,
                libc::MAP_SHARED,
                fd,
                0,
            )
        };
        if ptr == libc::MAP_FAILED {
            return None;
        }
        Some(Self {
            mapping: Mapping {
                base: ptr as usize,
                len,
            },
            dev,
        })
    }
    pub fn get(&self, st: &libc::stat) -> Option<&[u8]> {
        if st.st_dev != self.dev {
            return None;
        }
        // SAFETY: whole byte-aligned rows, borrowed for the mapping's lifetime.
        let rows = unsafe {
            std::slice::from_raw_parts(self.mapping.base as *const Row, self.mapping.len / WIDTH)
        };
        lookup(rows, st)
    }
}
fn lookup<'a>(rows: &'a [Row], st: &libc::stat) -> Option<&'a [u8]> {
    let k = key(st.st_ino, st.st_ctime, st.st_ctime_nsec);
    let i = rows.binary_search_by(|row| row[..24].cmp(&k)).ok()?;
    Some(&rows[i][24..])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshot_preserves_attributes_and_rejects_stale_inodes() {
        let mount = std::env::temp_dir().join(format!("aim-image-attrs-{}", std::process::id()));
        fs::create_dir(&mount).unwrap();
        let root = crate::system::root(&mount);
        fs::create_dir(&root).unwrap();
        let p = root.join("file");
        let file = fs::File::create_new(&p).unwrap();
        let value = b"DARI\x01\0\0\0\x05\x04\0\0\xe8\x03\0\0\xe8\x41\0\0";
        // SAFETY: live fd and the entire attribute value.
        assert_eq!(
            unsafe {
                libc::fsetxattr(
                    file.as_raw_fd(),
                    c"dev.aim.android-inode".as_ptr(),
                    value.as_ptr().cast(),
                    value.len(),
                    0,
                    0,
                )
            },
            0
        );
        fs::hard_link(&p, root.join("alias")).unwrap();
        std::os::unix::fs::symlink("file", root.join("link")).unwrap();
        build(&mount).unwrap();
        let bytes = fs::read(mount.join(NAME)).unwrap();
        let (rows, rest) = bytes.as_chunks::<WIDTH>();
        assert!(rest.is_empty());
        assert_eq!(rows.len(), 2);
        // SAFETY: live fd and writable output.
        let mut st = unsafe { std::mem::zeroed::<libc::stat>() };
        assert_eq!(unsafe { libc::fstat(file.as_raw_fd(), &mut st) }, 0);
        assert_eq!(lookup(rows, &st), Some(value.as_slice()));
        st.st_ctime_nsec += 1;
        assert!(lookup(rows, &st).is_none());
        assert!(Index::open(&root, st.st_dev).is_none());
        let dir = fs::File::open(&root).unwrap();
        assert_eq!(unsafe { libc::fstat(dir.as_raw_fd(), &mut st) }, 0);
        assert_eq!(lookup(rows, &st), Some([0u8; 20].as_slice()));
        fs::remove_dir_all(mount).unwrap();
    }
}
