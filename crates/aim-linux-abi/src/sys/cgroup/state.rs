//! One shared membership mapping per hierarchy. Implicit births only read
//! the creator. Explicit births and migrations serialize on the base inode.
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

pub(super) fn read(root: &Path) -> Result<Membership, Errno> {
    let mut file = match HostFile::open(cgroup_v1::state_path(root)) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Membership::default()),
        Err(e) => return Err(io_error(e)),
    };
    crate::errno::retry_host(|| unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_SH) })?;
    Ok(Membership::parse(&text(&mut file)?))
}

pub(super) fn commit(file: &mut HostFile, before: &str, after: &str) -> Result<(), Errno> {
    if let Err(error) = replace(file, after.as_bytes()) {
        replace(file, before.as_bytes())?;
        return Err(error);
    }
    Ok(())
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

fn listed_group(base: &HostFile, creator: i32, start: Start) -> Result<Option<String>, Errno> {
    use crate::sys::locked_views::LockedViews;
    static VIEWS: LockedViews<(i32, Start), Option<String>> = LockedViews::new();
    // SAFETY: the base lock excludes truncation through this lookup.
    unsafe {
        VIEWS.read(base, (creator, start), |text| {
            Membership::thread_group(text, creator, start).map(str::to_owned)
        })
    }
    .map_err(io_error)
}

fn inherit_one(root: &Path, creator: i32, tid: i32, start: Start) -> Result<(), Errno> {
    let path = cgroup_v1::state_path(root);
    let mut base = lock_file(&path, libc::LOCK_SH)?;
    if listed_group(&base, creator, start)?.is_none() {
        return Ok(());
    }
    // flock conversion can drop the shared lock. Re-read after the upgrade
    // so another birth cannot be overwritten by a stale snapshot.
    crate::errno::retry_host(|| unsafe { libc::flock(base.as_raw_fd(), libc::LOCK_EX) })?;
    let before = text(&mut base)?;
    let Some(group) = Membership::thread_group(&before, creator, start) else {
        return Ok(());
    };
    let mut child = Membership::default();
    child.threads.push((tid, start, group.to_owned()));
    if before.lines().any(|line| {
        line.strip_prefix("T\t")
            .and_then(|s| s.split_once('\t'))
            .and_then(|(id, _)| id.parse::<i32>().ok())
            == Some(tid)
    }) {
        // A recycled TID may still have an entry from an earlier incarnation.
        let mut m = Membership::parse(&before);
        m.threads.retain(|(id, ..)| *id != tid);
        m.threads.extend(child.threads);
        return commit(&mut base, &before, &m.text());
    }
    // Positional writes are visible to every MAP_SHARED reader on unlock.
    use std::os::unix::fs::FileExt;
    let len = before.len() as u64;
    if let Err(error) = base.write_all_at(child.text().as_bytes(), len) {
        crate::errno::retry_io(|| base.set_len(len)).map_err(io_error)?;
        return Err(io_error(error));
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
    fn inherited_membership_is_independent_across_migrations() {
        let r = Root::new("inherit");
        replace(&mut r.base(), entry(10, "/a").text().as_bytes()).unwrap();
        r.inherit(10, 20);
        r.inherit(20, 30);
        // A move sees every birth. Moving only the creator leaves its children.
        let mut base = r.base();
        let before = text(&mut base).unwrap();
        let mut m = Membership::parse(&before);

        m.threads.iter_mut().find(|(t, ..)| *t == 10).unwrap().2 = "/b".into();
        commit(&mut base, &before, &m.text()).unwrap();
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

                    m.threads.iter_mut().find(|(t, ..)| *t == 10).unwrap().2 =
                        if i % 2 == 0 { "/b" } else { "/a" }.into();
                    commit(&mut base, &before, &m.text()).unwrap();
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
    fn reused_tid_replaces_the_old_incarnation() {
        let r = Root::new("reuse");
        let mut m = entry(10, "/a");
        m.threads.push((20, (1, 1), "/old".into()));
        replace(&mut r.base(), m.text().as_bytes()).unwrap();
        r.inherit(10, 20);
        let m = read(&r.0).unwrap();
        assert_eq!(m.threads.len(), 2);
        assert_eq!(group(&m, 20), "/a");
        assert_eq!(m.threads[1].1, own_start().unwrap());
    }

    #[test]
    fn implicit_process_membership_needs_no_fragment() {
        let r = Root::new("implicit");
        let mut m = Membership::default();
        m.processes.push((me(), own_start().unwrap(), "/a".into()));
        replace(&mut r.base(), m.text().as_bytes()).unwrap();
        r.inherit(me(), 20);
        assert_eq!(
            std::fs::read_to_string(cgroup_v1::state_path(&r.0)).unwrap(),
            m.text()
        );
        assert_eq!(read(&r.0).unwrap(), m);
    }

    #[test]
    fn inherited_records_are_visible_to_native_init_without_consolidation() {
        let r = Root::new("native");
        replace(&mut r.base(), entry(10, "/a").text().as_bytes()).unwrap();
        r.inherit(10, 20);
        let raw = std::fs::read_to_string(cgroup_v1::state_path(&r.0)).unwrap();
        assert_eq!(group(&Membership::parse(&raw), 20), "/a");
        assert!(!r.0.with_extension("tasks.d").exists());
    }
}
