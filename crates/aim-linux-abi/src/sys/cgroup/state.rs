//! Membership and its lock belong to the hierarchy directory. The
//! controller parent serializes policy changes across hierarchies.
use super::*;
use std::fs::File as HostFile;
use std::os::unix::fs::OpenOptionsExt;

pub(super) fn lock_file(path: &Path, operation: i32) -> Result<HostFile, Errno> {
    let flag = match operation {
        libc::LOCK_SH => libc::O_SHLOCK,
        libc::LOCK_EX => libc::O_EXLOCK,
        _ => return Err(EINVAL),
    };
    crate::errno::retry_io(|| HostFile::options().read(true).custom_flags(flag).open(path))
        .map_err(io_error)
}

pub(super) fn policy_lock(root: &Path, operation: i32) -> Result<HostFile, Errno> {
    let lock_root = vfs::cgroup_v1_hierarchies()
        .first()
        .map(|(_, p)| p.clone())
        .unwrap_or_else(|| root.to_path_buf());
    lock_policy_at(&lock_root, operation)
}

fn lock_policy_at(root: &Path, operation: i32) -> Result<HostFile, Errno> {
    lock_file(root.parent().ok_or(EINVAL)?, operation)
}

pub(super) fn text(file: &HostFile) -> Result<String, Errno> {
    crate::errno::retry_io(|| cgroup_v1::membership(file)).map_err(io_error)
}

pub(super) fn replace(file: &HostFile, bytes: &[u8]) -> Result<(), Errno> {
    crate::errno::retry_io(|| cgroup_v1::set_membership(file, bytes)).map_err(io_error)
}

pub(super) fn read(root: &Path) -> Result<Membership, Errno> {
    let file = lock_file(root, libc::LOCK_SH)?;
    Ok(Membership::parse(&text(&file)?))
}

/// The thread has left the task table but still owns its TID. No live
/// task changes groups, so there is no host policy to recompute.
pub(super) fn remove_thread(root: &Path, tid: i32) -> Result<(), Errno> {
    let snapshot = crate::errno::retry_io(|| cgroup_v1::membership_at(root)).map_err(io_error)?;
    if !Membership::has_thread(&snapshot, tid) {
        return Ok(());
    }
    let _own = super::super::fork::spawn::own_fds();
    let _policy = policy_lock(root, libc::LOCK_SH)?;
    let file = lock_file(root, libc::LOCK_EX)?;
    // A migration or another birth may have replaced the snapshot.
    let mut members = Membership::parse(&text(&file)?);
    let before = members.threads.len();
    members.threads.retain(|(id, ..)| *id != tid);
    if members.threads.len() != before {
        replace(&file, members.text().as_bytes())?;
    }
    Ok(())
}

/// No pruning, guest-wide enumeration or host policy update: only this new
/// task's membership changes. Hold the shared policy lock until both the
/// membership and its derived scheduling attributes have been inherited.
pub(super) fn inherit(
    roots: &[(Option<Controller>, PathBuf)],
    creator: i32,
    tid: i32,
) -> Result<Option<HostFile>, Errno> {
    let Some((_, first)) = roots.first() else {
        return Ok(None);
    };
    let start = own_start().ok_or(ESRCH)?;
    // hierarchies() puts the shared policy lock's v1 root first, or
    // the sole v2 root when no v1 controller is mounted.
    let policy = lock_policy_at(first, libc::LOCK_SH)?;
    // A creator often publishes an override in the same hierarchy for
    // every child. Predict only the lock, never the membership: even after
    // migration or a mount change we read the current generation.
    thread_local! {
        static LAST_WRITE: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
    }
    let previous = LAST_WRITE.get();
    let mut written = None;
    for (index, (_, root)) in roots.iter().enumerate() {
        if inherit_one(root, creator, tid, start, previous == Some(index))? {
            written = Some(index);
        }
    }
    LAST_WRITE.set(written);
    Ok(Some(policy))
}

fn inherit_one(
    root: &Path,
    creator: i32,
    tid: i32,
    start: Start,
    likely_write: bool,
) -> Result<bool, Errno> {
    // A stale prediction must not make an implicit birth require an extra fd.
    let base = match likely_write.then(|| lock_file(root, libc::LOCK_EX)) {
        Some(Ok(file)) => file,
        _ => {
            // The policy lock excludes migrations. Other births cannot
            // change this creator's group.
            let snapshot =
                crate::errno::retry_io(|| cgroup_v1::membership_at(root)).map_err(io_error)?;
            if !Membership::needs_inheritance(&snapshot, creator, start, tid) {
                return Ok(false);
            }
            lock_file(root, libc::LOCK_EX)?
        }
    };
    let mut before = text(&base)?;
    let group = Membership::thread_group(&before, creator, start);
    let explicit = group.is_some();
    if Membership::has_thread(&before, tid) {
        // Even an implicit process group must replace a stale TID override.
        let mut m = Membership::parse(&before);
        m.threads.retain(|(id, ..)| *id != tid);
        if let Some(group) = group {
            m.threads.push((tid, start, group.to_owned()));
        }
        replace(&base, m.text().as_bytes())?;
    } else if let Some(group) = group {
        let mut child = Membership::default();
        child.threads.push((tid, start, group.to_owned()));
        before.push_str(&child.text());
        replace(&base, before.as_bytes())?;
    }
    Ok(explicit)
}

#[cfg(test)]
mod tests {
    use super::*;
    struct Root(PathBuf);
    impl Root {
        fn new(name: &str) -> Self {
            let p = std::env::temp_dir().join(format!("aim-2389-{name}-{}", me()));
            std::fs::create_dir_all(p.join("cpu")).unwrap();
            Self(p.join("cpu"))
        }
        fn inherit(&self, creator: i32, tid: i32) {
            inherit(&[(None, self.0.clone())], creator, tid).unwrap();
        }
        fn base(&self) -> HostFile {
            lock_file(&self.0, libc::LOCK_EX).unwrap()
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
    fn lookup_tracks_rewrites_growth_and_pid_reuse() {
        let root = Root::new("mapped");
        let file = root.base();
        let start = own_start().unwrap();
        for group in ["/a", "/a", "/b", "/longer", "/"] {
            replace(&file, entry(10, group).text().as_bytes()).unwrap();
            assert_eq!(
                Membership::thread_group(&cgroup_v1::membership_at(&root.0).unwrap(), 10, start),
                Some(group)
            );
            assert_eq!(
                Membership::thread_group(&text(&file).unwrap(), 10, start),
                Some(group)
            );
        }
        assert_eq!(
            Membership::thread_group(&text(&file).unwrap(), 10, (start.0 + 1, start.1)),
            None
        );
        replace(&file, b"").unwrap();
        assert_eq!(
            Membership::thread_group(&text(&file).unwrap(), 10, start),
            None
        );
    }
    #[test]
    fn birth_inherits_distinct_groups_across_hierarchies() {
        let a = Root::new("first");
        let b = Root::new("second");
        replace(&a.base(), entry(10, "/a").text().as_bytes()).unwrap();
        replace(&b.base(), entry(10, "/b").text().as_bytes()).unwrap();
        inherit(
            &[(Some(Controller::Cpu), a.0.clone()), (None, b.0.clone())],
            10,
            20,
        )
        .unwrap();
        assert_eq!(group(&read(&a.0).unwrap(), 20), "/a");
        assert_eq!(group(&read(&b.0).unwrap(), 20), "/b");
        assert!(!a.0.with_extension("policy-lock").exists());
        assert!(!b.0.with_extension("policy-lock").exists());
    }
    #[test]
    fn inherited_membership_is_independent_across_migrations() {
        let r = Root::new("inherit");
        replace(&r.base(), entry(10, "/a").text().as_bytes()).unwrap();
        r.inherit(10, 20);
        r.inherit(20, 30);
        // A move sees every birth. Moving only the creator leaves its children.
        let base = r.base();
        let before = text(&base).unwrap();
        let mut m = Membership::parse(&before);

        m.threads.iter_mut().find(|(t, ..)| *t == 10).unwrap().2 = "/b".into();
        replace(&base, m.text().as_bytes()).unwrap();
        drop(base);
        r.inherit(10, 40);
        let m = read(&r.0).unwrap();
        assert_eq!(group(&m, 20), "/a");
        assert_eq!(group(&m, 30), "/a");
        assert_eq!(group(&m, 40), "/b");
        // An explicit root override must survive, too.
        replace(&r.base(), entry(10, "/").text().as_bytes()).unwrap();
        r.inherit(10, 50);
        assert_eq!(group(&read(&r.0).unwrap(), 50), "/");
    }
    #[test]
    fn exits_preserve_other_threads_and_process_membership() {
        let r = Root::new("exits");
        let mut m = entry(10, "/creator");
        m.processes
            .push((10, own_start().unwrap(), "/process".into()));
        m.threads.push((20, (1, 1), "/old".into()));
        m.threads.push((20, own_start().unwrap(), "/new".into()));
        replace(&r.base(), m.text().as_bytes()).unwrap();
        std::thread::scope(|scope| {
            scope.spawn(|| remove_thread(&r.0, 20).unwrap());
            scope.spawn(|| r.inherit(10, 30));
        });
        remove_thread(&r.0, 20).unwrap();
        let after = read(&r.0).unwrap();
        assert_eq!(after.processes, m.processes);
        assert_eq!(after.threads.len(), 2);
        assert_eq!(group(&after, 10), "/creator");
        assert_eq!(group(&after, 30), "/creator");
    }

    #[test]
    fn concurrent_births_and_reads_do_not_lose_records() {
        let r = Root::new("parallel");
        replace(&r.base(), entry(10, "/a").text().as_bytes()).unwrap();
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
        replace(&r.base(), entry(10, "/a").text().as_bytes()).unwrap();
        std::thread::scope(|s| {
            s.spawn(|| {
                for i in 0..64 {
                    let _policy = policy_lock(&r.0, libc::LOCK_EX).unwrap();
                    let base = r.base();
                    let before = text(&base).unwrap();
                    let mut m = Membership::parse(&before);

                    m.threads.iter_mut().find(|(t, ..)| *t == 10).unwrap().2 =
                        if i % 2 == 0 { "/b" } else { "/a" }.into();
                    replace(&base, m.text().as_bytes()).unwrap();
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
        replace(&r.base(), m.text().as_bytes()).unwrap();
        r.inherit(10, 20);
        let m = read(&r.0).unwrap();
        assert_eq!(m.threads.len(), 2);
        assert_eq!(group(&m, 20), "/a");
        assert_eq!(m.threads[1].1, own_start().unwrap());
    }

    #[test]
    fn implicit_membership_clears_a_recycled_tid() {
        let r = Root::new("implicit-reuse");
        let mut m = entry(30, "/other");
        m.processes.push((me(), own_start().unwrap(), "/a".into()));
        let mut stale = m.clone();
        stale.threads.push((20, (1, 1), "/old".into()));
        replace(&r.base(), stale.text().as_bytes()).unwrap();
        r.inherit(me(), 20);
        assert_eq!(read(&r.0).unwrap(), m);
    }

    #[test]
    fn repeated_births_follow_the_current_override() {
        let r = Root::new("override-change");
        replace(&r.base(), entry(10, "/a").text().as_bytes()).unwrap();
        r.inherit(10, 20);
        replace(&r.base(), entry(10, "/b").text().as_bytes()).unwrap();
        r.inherit(10, 21);
        assert_eq!(group(&read(&r.0).unwrap(), 21), "/b");
        replace(&r.base(), entry(22, "/old").text().as_bytes()).unwrap();
        r.inherit(10, 22);
        assert_eq!(read(&r.0).unwrap(), Membership::default());
    }

    #[test]
    fn implicit_process_membership_needs_no_fragment() {
        let r = Root::new("implicit");
        let mut m = Membership::default();
        m.processes.push((me(), own_start().unwrap(), "/a".into()));
        replace(&r.base(), m.text().as_bytes()).unwrap();
        r.inherit(me(), 20);
        assert_eq!(text(&r.base()).unwrap(), m.text());
        assert_eq!(read(&r.0).unwrap(), m);
    }

    #[test]
    fn inherited_records_are_visible_to_native_init_without_consolidation() {
        let r = Root::new("native");
        replace(&r.base(), entry(10, "/a").text().as_bytes()).unwrap();
        r.inherit(10, 20);
        let raw = text(&r.base()).unwrap();
        assert_eq!(group(&Membership::parse(&raw), 20), "/a");
        assert!(!r.0.with_extension("tasks.d").exists());
    }
}
