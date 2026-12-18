//! Keep names alongside coalesced vnode notes. Only trust the batch when
//! the directory generation accounts for every mutation since the last read.
use std::ffi::{CStr, OsStr};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use super::{IN_CREATE, IN_DELETE, IN_ISDIR, MAX_QUEUED_EVENTS};

pub(super) struct Change {
    pub name: Vec<u8>,
    pub mask: u32,
    pub cookie: u32,
}

struct Directory {
    fd: i32,
    path: PathBuf,
    generation: Option<u32>,
    count: u32,
    changes: Vec<Change>,
}

static DIRS: Mutex<Vec<Directory>> = Mutex::new(Vec::new());
static ACTIVE: AtomicBool = AtomicBool::new(false);
const IN_MOVED_FROM: u32 = 0x40;
const IN_MOVED_TO: u32 = 0x80;
static COOKIE: AtomicU32 = AtomicU32::new(1);

fn generation(fd: i32) -> Option<u32> {
    let mut attrs: libc::attrlist = unsafe { std::mem::zeroed() };
    attrs.bitmapcount = libc::ATTR_BIT_MAP_COUNT as _;
    attrs.commonattr = libc::ATTR_CMN_GEN_COUNT;
    let mut out = [0u32; 2];
    // SAFETY: one length word and one fixed-size generation attribute.
    let rc = unsafe {
        libc::fgetattrlist(
            fd,
            (&raw mut attrs).cast(),
            out.as_mut_ptr().cast(),
            8,
            libc::FSOPT_ATTR_CMN_EXTENDED as _,
        )
    };
    (rc == 0 && out[0] == 8).then_some(out[1])
}

fn path(p: &CStr) -> &Path {
    Path::new(OsStr::from_bytes(p.to_bytes()))
}

pub(super) fn register(fd: i32, host: &CStr, restored: bool) {
    let mut dirs = DIRS.lock().unwrap();
    dirs.push(Directory {
        fd,
        path: path(host).to_owned(),
        generation: if restored { None } else { generation(fd) },
        count: 0,
        changes: Vec::new(),
    });
    ACTIVE.store(true, Ordering::Release);
}

pub(super) fn unregister(fd: i32) {
    let mut dirs = DIRS.lock().unwrap();
    dirs.retain(|d| d.fd != fd);
    ACTIVE.store(!dirs.is_empty(), Ordering::Release);
}

pub(super) fn take(fd: i32) -> Option<Vec<Change>> {
    let mut dirs = DIRS.lock().unwrap();
    let d = dirs.iter_mut().find(|d| d.fd == fd)?;
    let now = generation(fd);
    let previous = std::mem::replace(&mut d.generation, now);
    let count = std::mem::take(&mut d.count);
    let changes = std::mem::take(&mut d.changes);
    (count > 0
        && changes.len() <= MAX_QUEUED_EVENTS
        && previous
            .zip(now)
            .is_some_and(|(a, b)| b.wrapping_sub(a) == count))
    .then_some(changes)
}

pub(in crate::sys) fn active() -> bool {
    ACTIVE.load(Ordering::Acquire)
}

pub(in crate::sys) fn create(p: &CStr, dir: bool, op: impl FnOnce() -> i32) -> i32 {
    mutate(p, None, IN_CREATE, dir, op)
}

pub(in crate::sys) fn delete(p: &CStr, dir: bool, op: impl FnOnce() -> i32) -> i32 {
    mutate(p, None, IN_DELETE, dir, op)
}

pub(in crate::sys) fn rename(from: &CStr, to: &CStr, op: impl FnOnce() -> i32) -> i32 {
    mutate(from, Some(to), IN_MOVED_FROM, false, op)
}

fn mutate(p: &CStr, to: Option<&CStr>, mask: u32, dir: bool, op: impl FnOnce() -> i32) -> i32 {
    if !active() {
        return op();
    }
    let src = path(p);
    let dst = to.map(path);
    let matches = |d: &Directory, p: &Path| p.parent() == Some(d.path.as_path());
    let mut dirs = DIRS.lock().unwrap();
    if !dirs
        .iter()
        .any(|d| matches(d, src) || dst.is_some_and(|t| matches(d, t)))
    {
        drop(dirs);
        return op();
    }
    let dir = dir || (to.is_some() && src.symlink_metadata().is_ok_and(|m| m.is_dir()));
    // Only the raw mutation is inside the lock. A reader awakened by the
    // syscall must see its name before consuming the vnode note.
    let rc = op();
    if rc < 0 {
        return rc;
    }
    let cookie = if to.is_some() {
        COOKIE.fetch_add(1, Ordering::Relaxed).max(1)
    } else {
        0
    };
    for d in dirs.iter_mut() {
        let mut changed = false;
        for (target, kind) in [(Some(src), mask), (dst, IN_MOVED_TO)] {
            if let Some(t) = target
                && matches(d, t)
                && let Some(name) = t.file_name()
            {
                changed = true;
                if d.changes.len() <= MAX_QUEUED_EVENTS {
                    d.changes.push(Change {
                        name: name.as_bytes().to_vec(),
                        mask: kind | if dir { IN_ISDIR } else { 0 },
                        cookie,
                    });
                }
            }
        }
        d.count = d.count.saturating_add(changed as u32);
    }
    rc
}

#[cfg(test)]
#[test]
fn external_change_requires_reconciliation() {
    use std::ffi::CString;
    use std::os::fd::AsRawFd;
    let (_vfs, view) = crate::vfs::test_view();
    let root = view.join("data/mixed");
    std::fs::create_dir_all(&root).unwrap();
    let dir = std::fs::File::open(&root).unwrap();
    let fd = dir.as_raw_fd();
    let host = CString::new(root.as_os_str().as_bytes()).unwrap();
    register(fd, &host, false);
    let make = |name: &str| {
        let file = CString::new(root.join(name).as_os_str().as_bytes()).unwrap();
        assert_eq!(
            create(&file, true, || unsafe { libc::mkdir(file.as_ptr(), 0o700) }),
            0
        );
    };
    make("local");
    std::fs::create_dir(root.join("external")).unwrap();
    assert!(take(fd).is_none());
    make("next");
    let batch = take(fd);
    unregister(fd);
    assert_eq!(batch.unwrap()[0].name, b"next");
}
