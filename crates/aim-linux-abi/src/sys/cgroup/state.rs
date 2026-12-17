//! Membership fragments. Births take shared policy/state locks and change
//! only their process's fragment. An exclusive transaction folds all fragments
//! into the base file while holding its lock, including across rollback.
use super::*;
use std::fs::{File as HostFile, OpenOptions};
use std::io::{Seek as _, Write as _};

pub(super) fn lock_file(path: &Path, operation: i32) -> Result<HostFile, Errno> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
        .map_err(io_error)?;
    crate::errno::retry_host(|| unsafe { libc::flock(file.as_raw_fd(), operation) })?;
    Ok(file)
}

pub(super) fn policy_lock(root: &Path, operation: i32) -> Result<HostFile, Errno> {
    let lock_root = vfs::cgroup_v1_hierarchies()
        .first()
        .map(|(_, p)| p.clone())
        .unwrap_or_else(|| root.to_path_buf());
    lock_policy_at(&lock_root, operation)
}

fn lock_policy_at(root: &Path, operation: i32) -> Result<HostFile, Errno> {
    lock_file(&root.with_extension("policy-lock"), operation)
}

fn directory(root: &Path) -> PathBuf {
    let mut path = cgroup_v1::state_path(root).into_os_string();
    path.push(".d");
    path.into()
}

fn text(file: &mut HostFile) -> Result<String, Errno> {
    let mut out = String::new();
    file.read_to_string(&mut out).map_err(io_error)?;
    Ok(out)
}

fn replace(file: &mut HostFile, bytes: &[u8]) -> Result<(), Errno> {
    crate::errno::retry_io(|| file.rewind()).map_err(io_error)?;
    file.write_all(bytes).map_err(io_error)?;
    crate::errno::retry_io(|| file.set_len(bytes.len() as u64)).map_err(io_error)
}

fn merge(m: &mut Membership, fragment: &Membership) {
    for entry in &fragment.threads {
        m.threads.retain(|(tid, ..)| *tid != entry.0);
        m.threads.push(entry.clone());
    }
}

/// The caller holds the base file lock, excluding consolidation. Fragment
/// locks exclude partial reads from births in that process.
pub(super) fn fragments(root: &Path, m: &mut Membership) -> Result<Vec<(PathBuf, String)>, Errno> {
    let entries = match std::fs::read_dir(directory(root)) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(io_error(e)),
    };
    let mut saved = Vec::new();
    for entry in entries {
        let path = entry.map_err(io_error)?.path();
        let mut file = lock_file(&path, libc::LOCK_SH)?;
        let contents = text(&mut file)?;
        let fragment = Membership::parse(&contents);
        let pid = path
            .file_name()
            .and_then(|n| n.to_str())
            .and_then(|n| n.parse().ok());
        if let Some(pid) = pid
            && fragment
                .threads
                .first()
                .is_some_and(|(_, start, _)| live(pid, *start))
        {
            merge(m, &fragment);
        }
        saved.push((path, contents));
    }
    Ok(saved)
}

pub(super) fn read(root: &Path) -> Result<Membership, Errno> {
    let mut file = match HostFile::open(cgroup_v1::state_path(root)) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Membership::default()),
        Err(e) => return Err(io_error(e)),
    };
    crate::errno::retry_host(|| unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_SH) })?;
    let mut m = Membership::parse(&text(&mut file)?);
    fragments(root, &mut m)?;
    Ok(m)
}

pub(super) fn commit(
    file: &mut HostFile,
    before: &str,
    after: &str,
    fragments: &[(PathBuf, String)],
) -> Result<(), Errno> {
    let result = (|| {
        replace(file, after.as_bytes())?;
        for (path, _) in fragments {
            std::fs::remove_file(path).map_err(io_error)?;
        }
        Ok(())
    })();
    if result.is_err() {
        replace(file, before.as_bytes())?;
        for (path, contents) in fragments {
            std::fs::write(path, contents).map_err(io_error)?;
        }
    }
    result
}

/// No pruning, guest-wide enumeration or host policy update: only this new
/// task's membership changes. Policy is derived at thread start under the
/// same shared policy lock; a migration must wait until inheritance is saved.
pub(super) fn inherit(
    roots: &[(Option<Controller>, PathBuf)],
    creator: i32,
    tid: i32,
) -> Result<(), Errno> {
    let Some((_, first)) = roots.first() else {
        return Ok(());
    };
    let start = own_start().ok_or(ESRCH)?;
    // hierarchies() puts the shared policy lock's v1 root first, or
    // the sole v2 root when no v1 controller is mounted.
    let _policy = lock_policy_at(first, libc::LOCK_SH)?;
    for (_, root) in roots {
        inherit_one(root, creator, tid, start)?;
    }
    Ok(())
}

// Only inspect the mapping under the base file's shared lock. A writer
// can resize it between calls, or move a thread without changing its size.
struct BaseView {
    address: usize,
    len: usize,
    identity: (u64, u64),
    snapshot: Vec<u8>,
    lookup: Option<(i32, Start, Option<String>)>,
}

impl Drop for BaseView {
    fn drop(&mut self) {
        unsafe {
            libc::munmap(self.address as *mut _, self.len);
        }
    }
}

fn listed_group(base: &HostFile, creator: i32, start: Start) -> Result<Option<String>, Errno> {
    use std::os::unix::fs::MetadataExt;
    static VIEWS: Mutex<Vec<BaseView>> = Mutex::new(Vec::new());
    let stat = base.metadata().map_err(io_error)?;
    let len = stat.len() as usize;
    if len == 0 {
        return Ok(None);
    }
    let identity = (stat.dev(), stat.ino());
    let mut views = VIEWS.lock().unwrap();
    let index = match views
        .iter()
        .position(|v| v.identity == identity && v.len == len)
    {
        Some(i) => i,
        None => {
            let ptr = unsafe {
                libc::mmap(
                    std::ptr::null_mut(),
                    len,
                    libc::PROT_READ,
                    libc::MAP_SHARED,
                    base.as_raw_fd(),
                    0,
                )
            };
            if ptr == libc::MAP_FAILED {
                return Err(io_error(std::io::Error::last_os_error()));
            }
            views.retain(|v| v.identity != identity);
            // Bound mappings even when hierarchies are repeatedly remounted.
            if views.len() == 8 {
                views.remove(0);
            }
            views.push(BaseView {
                address: ptr as usize,
                len,
                identity,
                snapshot: Vec::new(),
                lookup: None,
            });
            views.len() - 1
        }
    };
    let view = &mut views[index];
    // SAFETY: the inode is pinned by the mapping. The lock excludes
    // truncation from the size check until this slice is no longer used.
    let bytes = unsafe { std::slice::from_raw_parts(view.address as *const u8, len) };
    if let Some((tid, owner, group)) = &view.lookup
        && (*tid, *owner) == (creator, start)
        && bytes == view.snapshot
    {
        return Ok(group.clone());
    }
    let text = std::str::from_utf8(bytes).map_err(|_| crate::errno::EIO)?;
    let group = Membership::thread_group(text, creator, start).map(str::to_owned);
    view.snapshot.clear();
    view.snapshot.extend_from_slice(bytes);
    view.lookup = Some((creator, start, group.clone()));
    Ok(group)
}

fn inherit_one(root: &Path, creator: i32, tid: i32, start: Start) -> Result<(), Errno> {
    let base = lock_file(&cgroup_v1::state_path(root), libc::LOCK_SH)?;
    let listed = listed_group(&base, creator, start)?;
    let path = directory(root).join(me().to_string());
    match std::fs::metadata(&path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if listed.is_none() {
                return Ok(());
            }
            std::fs::create_dir_all(directory(root)).map_err(io_error)?;
        }
        Err(e) => return Err(io_error(e)),
        Ok(_) => {}
    }
    let mut file = lock_file(&path, libc::LOCK_EX)?;
    let before = text(&mut file)?;
    let mut fragment = Membership::parse(&before);
    fragment.threads.retain(|(_, saved, _)| *saved == start);
    // This process's fragment overrides the base, as `merge` folds it.
    let group = fragment
        .threads
        .iter()
        .find(|(t, ..)| *t == creator)
        .map(|(.., group)| group.clone())
        .or(listed);
    // An implicit process membership needs no per-thread record. Explicit
    // membership must be copied, even '/' (a thread moved out of its process).
    if let Some(group) = group {
        fragment.threads.retain(|(t, ..)| *t != tid);
        fragment.threads.push((tid, start, group));
        if let Err(error) = replace(&mut file, fragment.text().as_bytes()) {
            replace(&mut file, before.as_bytes())?;
            return Err(error);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    struct Root(PathBuf);
    impl Root {
        fn new(name: &str) -> Self {
            let p = std::env::temp_dir().join(format!("aim-2389-{name}-{}", me()));
            std::fs::create_dir_all(&p).unwrap();
            Self(p.join("cpu"))
        }
        fn inherit(&self, creator: i32, tid: i32) {
            inherit(&[(None, self.0.clone())], creator, tid).unwrap();
        }
        fn base(&self) -> HostFile {
            lock_file(&cgroup_v1::state_path(&self.0), libc::LOCK_EX).unwrap()
        }
    }
    impl Drop for Root {
        fn drop(&mut self) {
            std::fs::remove_dir_all(self.0.parent().unwrap()).unwrap();
        }
    }
    fn entry(tid: i32, group: &str) -> Membership {
        Membership {
            processes: Vec::new(),
            threads: vec![(tid, own_start().unwrap(), group.into())],
        }
    }
    fn group(m: &Membership, tid: i32) -> &str {
        &m.threads.iter().find(|(t, ..)| *t == tid).unwrap().2
    }
    #[test]
    fn mapped_lookup_tracks_rewrites_growth_and_pid_reuse() {
        let root = Root::new("mapped");
        let mut file = root.base();
        let start = own_start().unwrap();
        for group in ["/a", "/a", "/b", "/longer", "/"] {
            replace(&mut file, entry(10, group).text().as_bytes()).unwrap();
            assert_eq!(
                listed_group(&file, 10, start).unwrap().as_deref(),
                Some(group)
            );
            assert_eq!(
                listed_group(&file, 10, start).unwrap().as_deref(),
                Some(group)
            );
        }
        assert_eq!(
            listed_group(&file, 10, (start.0 + 1, start.1)).unwrap(),
            None
        );
        replace(&mut file, b"").unwrap();
        assert_eq!(listed_group(&file, 10, start).unwrap(), None);
    }
    #[test]
    fn birth_inherits_distinct_groups_across_hierarchies() {
        let a = Root::new("first");
        let b = Root::new("second");
        replace(&mut a.base(), entry(10, "/a").text().as_bytes()).unwrap();
        replace(&mut b.base(), entry(10, "/b").text().as_bytes()).unwrap();
        inherit(
            &[(Some(Controller::Cpu), a.0.clone()), (None, b.0.clone())],
            10,
            20,
        )
        .unwrap();
        assert_eq!(group(&read(&a.0).unwrap(), 20), "/a");
        assert_eq!(group(&read(&b.0).unwrap(), 20), "/b");
        assert!(a.0.with_extension("policy-lock").exists());
        assert!(!b.0.with_extension("policy-lock").exists());
    }
    #[test]
    fn inherited_membership_is_independent_and_consolidates_on_migration() {
        let r = Root::new("inherit");
        replace(&mut r.base(), entry(10, "/a").text().as_bytes()).unwrap();
        r.inherit(10, 20);
        r.inherit(20, 30);
        // A move sees every birth. Moving only the creator leaves its children.
        let mut base = r.base();
        let before = text(&mut base).unwrap();
        let mut m = Membership::parse(&before);
        let saved = fragments(&r.0, &mut m).unwrap();
        m.threads.iter_mut().find(|(t, ..)| *t == 10).unwrap().2 = "/b".into();
        commit(&mut base, &before, &m.text(), &saved).unwrap();
        drop(base);
        r.inherit(10, 40);
        let m = read(&r.0).unwrap();
        assert_eq!(group(&m, 20), "/a");
        assert_eq!(group(&m, 30), "/a");
        assert_eq!(group(&m, 40), "/b");
        // An explicit root override must survive, too.
        replace(&mut r.base(), entry(10, "/").text().as_bytes()).unwrap();
        r.inherit(10, 50);
        assert_eq!(group(&read(&r.0).unwrap(), 50), "/");
    }
    #[test]
    fn concurrent_births_and_reads_do_not_lose_records() {
        let r = Root::new("parallel");
        replace(&mut r.base(), entry(10, "/a").text().as_bytes()).unwrap();
        std::thread::scope(|s| {
            for worker in 0..8 {
                let r = &r;
                s.spawn(move || {
                    for i in 0..32 {
                        let tid = 100 + worker * 32 + i;
                        r.inherit(10, tid);
                        assert_eq!(group(&read(&r.0).unwrap(), tid), "/a");
                    }
                });
            }
        });
        assert_eq!(read(&r.0).unwrap().threads.len(), 257);
    }
    #[test]
    fn births_racing_migration_remain_independently_attached() {
        let r = Root::new("migrate");
        replace(&mut r.base(), entry(10, "/a").text().as_bytes()).unwrap();
        std::thread::scope(|s| {
            s.spawn(|| {
                for i in 0..64 {
                    let _policy = policy_lock(&r.0, libc::LOCK_EX).unwrap();
                    let mut base = r.base();
                    let before = text(&mut base).unwrap();
                    let mut m = Membership::parse(&before);
                    let saved = fragments(&r.0, &mut m).unwrap();
                    m.threads.iter_mut().find(|(t, ..)| *t == 10).unwrap().2 =
                        if i % 2 == 0 { "/b" } else { "/a" }.into();
                    commit(&mut base, &before, &m.text(), &saved).unwrap();
                }
            });
            for worker in 0..8 {
                let r = &r;
                s.spawn(move || {
                    for i in 0..16 {
                        let tid = 100 + worker * 16 + i;
                        r.inherit(10, tid);
                        let inherited = group(&read(&r.0).unwrap(), tid).to_string();
                        assert!(inherited == "/a" || inherited == "/b");
                        std::thread::yield_now();
                        assert_eq!(group(&read(&r.0).unwrap(), tid), inherited);
                    }
                });
            }
        });
        assert_eq!(read(&r.0).unwrap().threads.len(), 129);
    }

    #[test]
    fn fragments_from_a_previous_process_incarnation_are_not_inherited() {
        let r = Root::new("reuse");
        replace(&mut r.base(), entry(10, "/a").text().as_bytes()).unwrap();
        std::fs::create_dir_all(directory(&r.0)).unwrap();
        let path = directory(&r.0).join(me().to_string());
        let old = Membership {
            processes: Vec::new(),
            threads: vec![(20, (1, 1), "/old".into())],
        };
        std::fs::write(&path, old.text()).unwrap();
        assert_eq!(read(&r.0).unwrap().threads.len(), 1);
        r.inherit(10, 20);
        assert_eq!(group(&read(&r.0).unwrap(), 20), "/a");
    }

    #[test]
    fn implicit_process_membership_needs_no_fragment() {
        let r = Root::new("implicit");
        let mut m = Membership::default();
        m.processes.push((me(), own_start().unwrap(), "/a".into()));
        replace(&mut r.base(), m.text().as_bytes()).unwrap();
        r.inherit(me(), 20);
        assert!(!directory(&r.0).exists());
        assert_eq!(read(&r.0).unwrap(), m);
    }

    #[test]
    fn failed_commit_restores_base_and_fragments() {
        let r = Root::new("rollback");
        let mut base = r.base();
        let before = entry(10, "/a").text();
        replace(&mut base, before.as_bytes()).unwrap();
        std::fs::create_dir_all(directory(&r.0)).unwrap();
        let path = directory(&r.0).join("first");
        let fragment = entry(20, "/a").text();
        std::fs::write(&path, &fragment).unwrap();
        // Force removal failure after the first fragment was removed.
        let bad = directory(&r.0).join("directory");
        std::fs::create_dir(&bad).unwrap();
        let result = commit(
            &mut base,
            &before,
            &entry(10, "/b").text(),
            &[(path.clone(), fragment.clone()), (bad, String::new())],
        );
        assert!(result.is_err());
        base.rewind().unwrap();
        assert_eq!(text(&mut base).unwrap(), before);
        assert_eq!(std::fs::read_to_string(path).unwrap(), fragment);
    }
}
