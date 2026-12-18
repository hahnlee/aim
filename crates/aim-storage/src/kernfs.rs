//! A control belongs to its directory. Its value and guest mode travel
//! with that inode on rename and disappear with it on rmdir. No host
//! directory entry or per-control inode is needed.
use crate::guest_inode::{self, GuestInode};
use std::{
    ffi::{CString, OsStr},
    io,
    os::unix::ffi::OsStrExt,
    path::Path,
};

const PREFIX: &[u8] = b"dev.aim.control.";
fn parts(path: &Path) -> io::Result<(CString, CString)> {
    let dir = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
    let name = path.file_name().ok_or(io::ErrorKind::InvalidInput)?;
    Ok((
        CString::new(dir.as_os_str().as_bytes())?,
        CString::new([PREFIX, name.as_bytes()].concat())?,
    ))
}
fn get(dir: &CString, name: &CString) -> io::Result<Vec<u8>> {
    read_attribute(|buf, size| unsafe {
        libc::getxattr(
            dir.as_ptr(),
            name.as_ptr(),
            buf,
            size,
            0,
            libc::XATTR_NOFOLLOW,
        )
    })
}

fn read_attribute(mut read: impl FnMut(*mut libc::c_void, usize) -> isize) -> io::Result<Vec<u8>> {
    let mut b = vec![0; 256];
    loop {
        let n = read(b.as_mut_ptr().cast(), b.len());
        if n >= 0 {
            b.truncate(n as usize);
            return Ok(b);
        }
        let err = io::Error::last_os_error();
        match err.raw_os_error() {
            Some(libc::ENOATTR) => return Err(io::ErrorKind::NotFound.into()),
            Some(libc::ERANGE) if b.len() < 65536 => b.resize(b.len() * 2, 0),
            _ => return Err(err),
        }
    }
}
fn set(path: &Path, data: &[u8], flags: i32) -> io::Result<()> {
    let (dir, name) = parts(path)?;
    // SAFETY: the attribute and its bytes remain live until return.
    if unsafe {
        libc::setxattr(
            dir.as_ptr(),
            name.as_ptr(),
            data.as_ptr().cast(),
            data.len(),
            0,
            libc::XATTR_NOFOLLOW | flags,
        )
    } != 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}
pub fn create(path: &Path, mode: u32, value: impl AsRef<[u8]>) -> io::Result<bool> {
    let mut data = guest_inode::encode(GuestInode {
        uid: Some(0),
        gid: Some(0),
        mode: Some(mode),
    })
    .to_vec();
    data.extend(value.as_ref());
    match set(path, &data, libc::XATTR_CREATE) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(false),
        Err(e) => Err(e),
    }
}
fn load(path: &Path) -> io::Result<(GuestInode, Vec<u8>)> {
    let (dir, name) = parts(path)?;
    decode(get(&dir, &name)?)
}

fn decode(mut bytes: Vec<u8>) -> io::Result<(GuestInode, Vec<u8>)> {
    let attrs = bytes
        .get(..20)
        .and_then(guest_inode::decode)
        .ok_or(io::ErrorKind::InvalidData)?;
    bytes.drain(..20);
    Ok((attrs, bytes))
}
pub fn read(path: impl AsRef<Path>) -> io::Result<Vec<u8>> {
    Ok(load(path.as_ref())?.1)
}
pub fn read_to_string(path: impl AsRef<Path>) -> io::Result<String> {
    String::from_utf8(read(path)?).map_err(|_| io::ErrorKind::InvalidData.into())
}
/// Stat a virtual control relative to its pinned directory, even after rename.
pub fn stat_at(fd: i32, name: &OsStr) -> io::Result<libc::stat> {
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(fd, &mut st) } < 0 {
        return Err(io::Error::last_os_error());
    }
    if st.st_mode & libc::S_IFMT != libc::S_IFDIR {
        return Err(io::ErrorKind::NotADirectory.into());
    }
    let key = CString::new([PREFIX, name.as_bytes()].concat())?;
    let bytes =
        read_attribute(|buf, size| unsafe { libc::fgetxattr(fd, key.as_ptr(), buf, size, 0, 0) })?;
    let (attr, value) = decode(bytes)?;
    Ok(control_stat(st, name, attr, value.len()))
}

pub fn control_stat(mut st: libc::stat, name: &OsStr, attr: GuestInode, len: usize) -> libc::stat {
    st.st_ino = ino(st.st_ino, name);
    st.st_mode = libc::S_IFREG | attr.mode.unwrap_or(0o644) as u16;
    st.st_uid = attr.uid.unwrap_or(0);
    st.st_gid = attr.gid.unwrap_or(0);
    st.st_nlink = 1;
    st.st_size = len as i64;
    st.st_blocks = 0;
    st
}

pub fn metadata(path: &Path) -> io::Result<(GuestInode, usize)> {
    let (a, b) = load(path)?;
    Ok((a, b.len()))
}
pub fn attrs(path: &Path) -> io::Result<GuestInode> {
    Ok(load(path)?.0)
}
pub fn write(path: impl AsRef<Path>, value: impl AsRef<[u8]>) -> io::Result<()> {
    let p = path.as_ref();
    let mut data = guest_inode::encode(attrs(p)?).to_vec();
    data.extend(value.as_ref());
    set(p, &data, libc::XATTR_REPLACE)
}
pub fn change(path: &Path, a: GuestInode) -> io::Result<()> {
    let (old, value) = load(path)?;
    let mut data = guest_inode::encode(GuestInode {
        uid: a.uid.or(old.uid),
        gid: a.gid.or(old.gid),
        mode: a.mode.or(old.mode),
    })
    .to_vec();
    data.extend(value);
    set(path, &data, libc::XATTR_REPLACE)
}
pub fn names(fd: i32) -> io::Result<Vec<Vec<u8>>> {
    let mut bytes = vec![0u8; 1024];
    loop {
        // SAFETY: the caller keeps the directory open, and the buffer is writable.
        let n = unsafe { libc::flistxattr(fd, bytes.as_mut_ptr().cast(), bytes.len(), 0) };
        if n >= 0 {
            return Ok(bytes[..n as usize]
                .split(|b| *b == 0)
                .filter_map(|s| s.strip_prefix(PREFIX).map(<[u8]>::to_vec))
                .collect());
        }
        let e = io::Error::last_os_error();
        if e.raw_os_error() != Some(libc::ERANGE) {
            return Err(e);
        }
        bytes.resize(bytes.len() * 2, 0);
    }
}
pub fn ino(parent: u64, name: &OsStr) -> u64 {
    name.as_bytes()
        .iter()
        .fold(parent, |h, b| (h ^ *b as u64).wrapping_mul(1099511628211))
        | (1 << 63)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, os::fd::AsRawFd};

    #[test]
    fn controls_follow_the_directory_and_expire_with_it() {
        let root = std::env::temp_dir().join(format!("aim-controls-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        let group = root.join("group");
        fs::create_dir(&group).unwrap();
        let path = group.join("control");
        assert!(create(&path, 0o644, "one").unwrap());
        change(
            &path,
            GuestInode {
                uid: Some(42),
                gid: None,
                mode: Some(0o600),
            },
        )
        .unwrap();
        assert!(!create(&path, 0o444, "two").unwrap());
        assert_eq!(read(&path).unwrap(), b"one");
        assert!(fs::read_dir(&group).unwrap().next().is_none());
        let renamed = root.join("renamed");
        fs::rename(&group, &renamed).unwrap();
        let moved = renamed.join("control");
        write(&moved, [7; 4096]).unwrap();
        let (attr, len) = metadata(&moved).unwrap();
        assert_eq!((attr.uid, attr.mode, len), (Some(42), Some(0o600), 4096));
        let dir = fs::File::open(&renamed).unwrap();
        let data = vec![b'a'; 128 * 1024];
        crate::cgroup_v1::set_membership(&dir, &data).unwrap();
        assert_eq!(crate::cgroup_v1::membership(&dir).unwrap().as_bytes(), data);
        assert_eq!(
            crate::cgroup_v1::membership_at(&renamed)
                .unwrap()
                .as_bytes(),
            data
        );
        assert_eq!(names(dir.as_raw_fd()).unwrap(), [b"control".to_vec()]);
        drop(dir);
        fs::remove_dir(&renamed).unwrap();
        fs::create_dir(&renamed).unwrap();
        assert_eq!(read(moved).unwrap_err().kind(), io::ErrorKind::NotFound);
        fs::remove_dir(&renamed).unwrap();
        fs::remove_dir(root).unwrap();
    }
}
