//! Keep names alongside coalesced vnode notes. Only trust the batch when
//! the directory generation accounts for every mutation since the last read.
use aim_storage::kernfs::Notifications;
use std::ffi::{CStr, OsStr};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::sync::Mutex;

use super::{IN_CREATE, IN_DELETE, IN_ISDIR};

pub(super) struct Change {
    pub name: Vec<u8>,
    pub mask: u32,
    pub cookie: u32,
}

struct Directory {
    fd: i32,
    key: u64,
    cursor: u64,
    generation: Option<u32>,
}

static DIRS: Mutex<Vec<Directory>> = Mutex::new(Vec::new());

fn journal() -> Option<&'static Notifications> {
    static LOG: std::sync::OnceLock<Option<Notifications>> = std::sync::OnceLock::new();
    let root = crate::vfs::runtime_dir()?;
    LOG.get_or_init(|| Notifications::open(root).ok()).as_ref()
}

fn key(path: &Path) -> u64 {
    use std::hash::{DefaultHasher, Hash, Hasher};
    let mut hash = DefaultHasher::new();
    path.hash(&mut hash);
    hash.finish()
}
const IN_MOVED_FROM: u32 = 0x40;
const IN_MOVED_TO: u32 = 0x80;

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
    let Some(log) = journal() else { return };
    let mut dirs = DIRS.lock().unwrap();
    let key = key(path(host));
    let _lock = log.lock();
    dirs.push(Directory {
        fd,
        key,
        cursor: log.watch(key),
        generation: if restored { None } else { generation(fd) },
    });
}

pub(super) fn unregister(fd: i32) {
    DIRS.lock().unwrap().retain(|d| d.fd != fd);
}

pub(super) fn take(fd: i32) -> Option<Vec<Change>> {
    let mut dirs = DIRS.lock().unwrap();
    let d = dirs.iter_mut().find(|d| d.fd == fd)?;
    let guard = journal()?.lock();
    let now = generation(fd);
    let previous = std::mem::replace(&mut d.generation, now);
    let mut changes = Vec::new();
    let mut count = 0;
    let complete = guard.drain(d.key, &mut d.cursor, |name, mask, cookie| {
        // Both halves of a rename in one directory advance APFS only once.
        if !(mask & IN_MOVED_TO != 0
            && changes
                .last()
                .is_some_and(|c: &Change| c.cookie == cookie && c.mask & IN_MOVED_FROM != 0))
        {
            count += 1;
        }
        changes.push(Change {
            name: name.to_vec(),
            mask,
            cookie,
        });
    });
    (complete
        && count > 0
        && previous
            .zip(now)
            .is_some_and(|(a, b)| b.wrapping_sub(a) == count))
    .then_some(changes)
}

pub(in crate::sys) fn active() -> bool {
    journal().is_some_and(Notifications::active)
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

fn mutate<'a>(
    p: &'a CStr,
    to: Option<&'a CStr>,
    mask: u32,
    dir: bool,
    op: impl FnOnce() -> i32,
) -> i32 {
    let Some(log) = journal().filter(|j| j.active()) else {
        return op();
    };
    let target = |p: &'a Path| {
        let k = key(p.parent()?);
        if !log.watched(k) {
            return None;
        }
        Some((k, p.file_name()?.as_bytes()))
    };
    let src = target(path(p));
    let dst = to.and_then(|p| target(path(p)));
    if src.is_none() && dst.is_none() {
        return op();
    }
    let mut guard = log.lock();
    let dir = dir || (to.is_some() && path(p).symlink_metadata().is_ok_and(|m| m.is_dir()));
    let rc = op();
    if rc >= 0 {
        let cookie = if to.is_some() {
            (guard.sequence() as u32).wrapping_add(1).max(1)
        } else {
            0
        };
        for (item, kind) in [(src, mask), (dst, IN_MOVED_TO)] {
            if let Some((k, name)) = item {
                guard.push(k, name, kind | if dir { IN_ISDIR } else { 0 }, cookie);
            }
        }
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
