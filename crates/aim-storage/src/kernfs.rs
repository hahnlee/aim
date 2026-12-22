//! A control belongs to its directory. Its value and guest mode travel
//! with that inode on rename and disappear with it on rmdir. No host
//! directory entry or per-control inode is needed.
use crate::guest_inode::{self, GuestInode};
use std::{
    ffi::{CStr, OsStr},
    io,
    os::unix::ffi::OsStrExt,
    path::Path,
};

mod inode_lock;
pub use inode_lock::{InodeLock, ProcessLock};
pub(crate) mod table;
use table::Directory;
pub use table::{
    Creations, InodeState, KernelMappings, LeaseLock, MemfdLock, Notifications, directory_changed,
    kernel_mappings,
};

pub fn retire(runtime: &Path) -> io::Result<()> {
    let processes = runtime.join("identity/by-pid");
    if processes.try_exists()? {
        table::retire(&processes)?;
    }
    table::retire(runtime)
}

fn parts(path: &Path, create: bool) -> io::Result<(Directory, &OsStr)> {
    let parent = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
    let name = path.file_name().ok_or(io::ErrorKind::InvalidInput)?;
    Ok((
        Directory::open(parent, &table::stat(parent)?, create)?,
        name,
    ))
}

fn at(fd: i32, st: &libc::stat, create: bool) -> io::Result<Directory> {
    let mut buf = [0i8; libc::PATH_MAX as usize];
    if unsafe { libc::fcntl(fd, libc::F_GETPATH, buf.as_mut_ptr()) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Directory::open(
        Path::new(OsStr::from_bytes(
            unsafe { CStr::from_ptr(buf.as_ptr()) }.to_bytes(),
        )),
        st,
        create,
    )
}

pub(crate) fn members(fd: i32, update: Option<&[u8]>) -> io::Result<Vec<u8>> {
    let mut st = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(fd, &mut st) } < 0 {
        return Err(io::Error::last_os_error());
    }
    membership(at(fd, &st, update.is_some()), update)
}

pub(crate) fn members_at(root: &Path) -> io::Result<Vec<u8>> {
    membership(Directory::open(root, &table::stat(root)?, false), None)
}

fn membership(dir: io::Result<Directory>, update: Option<&[u8]>) -> io::Result<Vec<u8>> {
    match dir {
        Err(e) if update.is_none() && e.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
        other => other?.membership(update),
    }
}

pub fn remove_group(path: &Path) -> io::Result<()> {
    let dir = Directory::open(path, &table::stat(path)?, false)?;
    std::fs::remove_dir_all(path)?;
    dir.names(true)?;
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
    let (dir, name) = parts(path, true)?;
    dir.access(name, |old| {
        Ok((old.is_none(), old.is_none().then_some(data)))
    })
}
fn load(path: &Path) -> io::Result<(GuestInode, Vec<u8>)> {
    let (dir, name) = parts(path, false)?;
    get(&dir, name)
}
fn get(dir: &Directory, name: &OsStr) -> io::Result<(GuestInode, Vec<u8>)> {
    dir.access(name, |old| {
        Ok((decode(old.ok_or(io::ErrorKind::NotFound)?.to_vec())?, None))
    })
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
    let (attr, value) = get(&at(fd, &st, false)?, name)?;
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
    let (dir, name) = parts(path.as_ref(), false)?;
    let value = value.as_ref();
    dir.access(name, |old| {
        let mut data = old.ok_or(io::ErrorKind::NotFound)?[..20].to_vec();
        data.extend(value);
        Ok(((), Some(data)))
    })
}
pub fn change(path: &Path, a: GuestInode) -> io::Result<()> {
    let (dir, name) = parts(path, false)?;
    dir.access(name, |bytes| {
        let (old, value) = decode(bytes.ok_or(io::ErrorKind::NotFound)?.to_vec())?;
        let mut data = guest_inode::encode(GuestInode {
            uid: a.uid.or(old.uid),
            gid: a.gid.or(old.gid),
            mode: a.mode.or(old.mode),
        })
        .to_vec();
        data.extend(value);
        Ok(((), Some(data)))
    })
}
pub fn names(fd: i32) -> io::Result<Vec<Vec<u8>>> {
    let mut st = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(fd, &mut st) } < 0 {
        return Err(io::Error::last_os_error());
    }
    match at(fd, &st, false) {
        Ok(dir) => dir.names(false),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(e),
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
    fn independent_process_updates_shared_controls() {
        use std::sync::atomic::Ordering::SeqCst;
        let root = std::env::temp_dir().join(format!("aim-control-ipc-{}", std::process::id()));
        let path = root.join("kernfs/proc/sys/testing");
        if let Some(parent) =
            std::env::args().find_map(|a| a.strip_prefix("owner=").map(str::to_owned))
        {
            let path = std::env::temp_dir()
                .join(format!("aim-control-ipc-{parent}/kernfs/proc/sys/testing"));
            let root = std::env::temp_dir().join(format!("aim-control-ipc-{parent}"));
            let state = InodeState::open(&root).unwrap();
            assert_eq!(state.attrs(), b"first\t-\t-\t-\n");
            state.append_attrs("second", GuestInode::default()).unwrap();
            state.creations(1, 42).begun.fetch_add(1, SeqCst);
            assert_eq!(read(&path).unwrap(), b"initial");
            change(
                &path,
                GuestInode {
                    gid: Some(81),
                    ..Default::default()
                },
            )
            .unwrap();
            write(&path, [9; 65516]).unwrap();
            return;
        }
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        assert!(create(&path, 0o640, b"initial").unwrap());
        let state = InodeState::open(&root).unwrap();
        state.epoch().store(6, SeqCst);
        state.append_attrs("first", GuestInode::default()).unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "kernfs::tests::independent_process_updates_shared_controls",
                "--skip",
            ])
            .arg(format!("owner={}", std::process::id()))
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        assert_eq!(state.epoch().load(SeqCst), 8);
        assert_eq!(state.attrs(), b"first\t-\t-\t-\nsecond\t-\t-\t-\n");
        assert_eq!(state.creations(1, 42).begun.load(SeqCst), 1);
        assert_eq!(state.creations(1, 42).ended.load(SeqCst), 0);
        assert_eq!(attrs(&path).unwrap().gid, Some(81));
        assert_eq!(read(&path).unwrap(), vec![9; 65516]);
        assert_eq!(
            write(&path, [1; 65517]).unwrap_err().raw_os_error(),
            Some(libc::E2BIG)
        );
        assert_eq!(read(&path).unwrap(), vec![9; 65516]);
        write(&path, b"short").unwrap();
        assert_eq!(read(&path).unwrap(), b"short");
        let dir = fs::File::open(path.parent().unwrap()).unwrap();
        assert_eq!(
            stat_at(dir.as_raw_fd(), OsStr::new("testing"))
                .unwrap()
                .st_size,
            5
        );
        assert_eq!(
            unsafe {
                libc::fgetxattr(
                    dir.as_raw_fd(),
                    c"dev.aim.control.testing".as_ptr(),
                    std::ptr::null_mut(),
                    0,
                    0,
                    0,
                )
            },
            -1
        );
        assert_eq!(
            io::Error::last_os_error().raw_os_error(),
            Some(libc::ENOATTR)
        );
        retire(&root).unwrap();
        assert_eq!(read(&path).unwrap_err().kind(), io::ErrorKind::NotFound);
        fs::remove_dir_all(root).unwrap();
    }

    /// The parent that must reap the holder may itself wait for the lock, and
    /// kill(2) succeeds on a zombie.
    #[test]
    fn a_holder_that_exited_unreaped_is_gone() {
        let root = std::env::temp_dir().join(format!("aim-zombie-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        let path = root.join("control");
        create(&path, 0o644, "one").unwrap();
        let log = Notifications::open(&root).unwrap();
        // SAFETY: the child only takes the locks, already mapped, and exits.
        let child = unsafe { libc::fork() };
        if child == 0 {
            let (dir, name) = parts(&path, false).unwrap();
            let _log = log.lock();
            let _memfd = MemfdLock::acquire(&root).unwrap();
            let _ = dir.access(name, |_| -> io::Result<((), _)> {
                unsafe { libc::_exit(0) }
            });
        }
        let mut info = unsafe { std::mem::zeroed() };
        let exited = libc::WEXITED | libc::WNOWAIT;
        assert_eq!(
            unsafe { libc::waitid(libc::P_PID, child as u32, &mut info, exited) },
            0
        );
        let (done, wait) = std::sync::mpsc::channel();
        let (at, control) = (root.clone(), path.clone());
        std::thread::spawn(move || {
            let value = read(&control).unwrap();
            drop(log.lock());
            drop(MemfdLock::acquire(&at).unwrap());
            done.send(value).unwrap();
        });
        let value = wait.recv_timeout(std::time::Duration::from_secs(10));
        assert_eq!(value.unwrap(), b"one");
        assert_eq!(
            unsafe { libc::waitpid(child, std::ptr::null_mut(), 0) },
            child
        );
        retire(&root).unwrap();
        fs::remove_dir_all(root).unwrap();
    }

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
