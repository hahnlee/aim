//! Membership lives in the shared kernfs table, where each update is one
//! step. Task moves change several hierarchies and host policy together:
//! they exclude each other with a lock on the controllers' parent, and count
//! themselves for the births and exits that run beside them.
use super::*;
use cgroup_v1::Hierarchy;
use std::fs::File as HostFile;
use std::os::unix::fs::OpenOptionsExt;
use std::sync::atomic::{Ordering::SeqCst, fence};

/// The hierarchy at `root`. Its directory stays for the runtime's lifetime,
/// so it is resolved once.
fn hierarchy(root: &Path) -> Result<Arc<Hierarchy>, Errno> {
    static OPENED: Mutex<Vec<(PathBuf, Arc<Hierarchy>)>> = Mutex::new(Vec::new());
    let mut opened = OPENED.lock().unwrap();
    if let Some((_, hierarchy)) = opened.iter().find(|(path, _)| path == root) {
        return Ok(hierarchy.clone());
    }
    let hierarchy = crate::errno::retry_io(|| Hierarchy::open(root)).map_err(io_error)?;
    let hierarchy = Arc::new(hierarchy);
    opened.push((root.to_path_buf(), hierarchy.clone()));
    Ok(hierarchy)
}

/// The hierarchy whose parent directory carries the policy lock of `root`'s.
fn policy_root(root: &Path) -> PathBuf {
    vfs::cgroup_v1_hierarchies()
        .into_iter()
        .next()
        .map_or_else(|| root.to_path_buf(), |(_, first)| first)
}

fn lock_policy(first: &Path, flag: i32) -> Result<HostFile, Errno> {
    let parent = first.parent().ok_or(EINVAL)?;
    crate::errno::retry_io(|| {
        HostFile::options()
            .read(true)
            .custom_flags(flag)
            .open(parent)
    })
    .map_err(io_error)
}

/// The policy lock held for a task move, which keeps the count odd.
pub(super) struct Migration {
    hierarchy: Arc<Hierarchy>,
    _lock: HostFile,
}

impl Migration {
    pub(super) fn begin(root: &Path) -> Result<Self, Errno> {
        let first = policy_root(root);
        let lock = lock_policy(&first, libc::O_EXLOCK)?;
        let hierarchy = hierarchy(&first)?;
        // One that died in a move left the count odd.
        hierarchy.migrations().fetch_or(1, SeqCst);
        fence(SeqCst);
        Ok(Self {
            hierarchy,
            _lock: lock,
        })
    }
}

impl Drop for Migration {
    fn drop(&mut self) {
        self.hierarchy.migrations().fetch_add(1, SeqCst);
    }
}

/// Runs `op`, a birth's or an exit's change, against no task move: again
/// under the lock if one was in progress or began meanwhile, which may have
/// read the membership before the change and written it after. The task is
/// already in, or out of, the thread table, where a later move finds it.
pub(super) fn beside_moves(root: &Path, op: impl Fn() -> Result<(), Errno>) -> Result<(), Errno> {
    let first = policy_root(root);
    let hierarchy = hierarchy(&first)?;
    fence(SeqCst);
    let before = hierarchy.migrations().load(SeqCst);
    if before.is_multiple_of(2) {
        op()?;
        fence(SeqCst);
        if hierarchy.migrations().load(SeqCst) == before {
            return Ok(());
        }
    }
    let _lock = lock_policy(&first, libc::O_SHLOCK)?;
    op()
}

pub(super) fn update(root: &Path, op: impl FnOnce(&str) -> Option<String>) -> Result<(), Errno> {
    hierarchy(root)?.update(op).map_err(io_error)
}

pub(super) fn text(root: &Path) -> Result<String, Errno> {
    hierarchy(root)?.membership().map_err(io_error)
}

pub(super) fn read(root: &Path) -> Result<Membership, Errno> {
    Ok(Membership::parse(&text(root)?))
}

/// The thread has left the task table but still owns its TID. No live
/// task changes groups, so there is no host policy to recompute.
pub(super) fn remove_thread(root: &Path, tid: i32) -> Result<(), Errno> {
    let _own = super::super::fork::spawn::own_fds();
    if !Membership::has_thread(&text(root)?, tid) {
        return Ok(());
    }
    beside_moves(root, || {
        update(root, |text| {
            let mut members = Membership::parse(text);
            members.threads.retain(|(id, ..)| *id != tid);
            Some(members.text())
        })
    })
}

/// No pruning, guest-wide enumeration or host policy update: only this new
/// task's membership changes.
pub(super) fn inherit(root: &Path, creator: i32, tid: i32, start: Start) -> Result<(), Errno> {
    update(root, |text| {
        let group = Membership::thread_group(text, creator, start);
        let child = group.map(|group| Membership {
            processes: Vec::new(),
            threads: vec![(tid, start, group.to_owned())],
        });
        // Even an implicit process group must replace a stale TID override.
        let base = if Membership::has_thread(text, tid) {
            let mut members = Membership::parse(text);
            members.threads.retain(|(id, ..)| *id != tid);
            Some(members.text())
        } else {
            child.is_some().then(|| text.to_owned())
        };
        let child = child.map_or_else(String::new, |child| child.text());
        base.map(|base| base + &child)
    })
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
            let start = own_start().unwrap();
            beside_moves(&self.0, || inherit(&self.0, creator, tid, start)).unwrap();
        }
        fn replace(&self, members: &Membership) {
            update(&self.0, |_| Some(members.text())).unwrap();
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
        let start = own_start().unwrap();
        let group = |start| {
            let text = text(&root.0).unwrap();
            Membership::thread_group(&text, 10, start).map(str::to_owned)
        };
        for name in ["/a", "/a", "/b", "/longer", "/"] {
            root.replace(&entry(10, name));
            assert_eq!(group(start).as_deref(), Some(name));
        }
        assert_eq!(group((start.0 + 1, start.1)), None);
        root.replace(&Membership::default());
        assert_eq!(group(start), None);
    }
    #[test]
    fn birth_inherits_distinct_groups_across_hierarchies() {
        let a = Root::new("first");
        let b = Root::new("second");
        a.replace(&entry(10, "/a"));
        b.replace(&entry(10, "/b"));
        a.inherit(10, 20);
        b.inherit(10, 20);
        assert_eq!(group(&read(&a.0).unwrap(), 20), "/a");
        assert_eq!(group(&read(&b.0).unwrap(), 20), "/b");
    }
    #[test]
    fn inherited_membership_is_independent_across_migrations() {
        let r = Root::new("inherit");
        r.replace(&entry(10, "/a"));
        r.inherit(10, 20);
        r.inherit(20, 30);
        // A move sees every birth. Moving only the creator leaves its children.
        let mut m = read(&r.0).unwrap();
        m.threads.iter_mut().find(|(t, ..)| *t == 10).unwrap().2 = "/b".into();
        r.replace(&m);
        r.inherit(10, 40);
        let m = read(&r.0).unwrap();
        assert_eq!(group(&m, 20), "/a");
        assert_eq!(group(&m, 30), "/a");
        assert_eq!(group(&m, 40), "/b");
        // An explicit root override must survive, too.
        r.replace(&entry(10, "/"));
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
        r.replace(&m);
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
        r.replace(&entry(10, "/a"));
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
        r.replace(&entry(10, "/a"));
        std::thread::scope(|s| {
            s.spawn(|| {
                for i in 0..64 {
                    let _migration = Migration::begin(&r.0).unwrap();
                    let mut m = read(&r.0).unwrap();
                    m.threads.iter_mut().find(|(t, ..)| *t == 10).unwrap().2 =
                        if i % 2 == 0 { "/b" } else { "/a" }.into();
                    // A birth meanwhile is written over, and done again.
                    std::thread::yield_now();
                    r.replace(&m);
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
    fn a_birth_waits_for_a_move_and_ignores_a_dead_ones_count() {
        let r = Root::new("odd");
        r.replace(&entry(10, "/a"));
        let migration = Migration::begin(&r.0).unwrap();
        std::thread::scope(|s| {
            let birth = s.spawn(|| r.inherit(10, 20));
            std::thread::sleep(std::time::Duration::from_millis(20));
            assert!(!birth.is_finished());
            r.replace(&entry(10, "/b"));
            drop(migration);
        });
        assert_eq!(group(&read(&r.0).unwrap(), 20), "/b");
        let count = hierarchy(&r.0).unwrap();
        count.migrations().fetch_or(1, SeqCst);
        r.inherit(10, 30);
        assert_eq!(group(&read(&r.0).unwrap(), 30), "/b");
        drop(Migration::begin(&r.0).unwrap());
        assert!(count.migrations().load(SeqCst).is_multiple_of(2));
    }

    #[test]
    fn reused_tid_replaces_the_old_incarnation() {
        let r = Root::new("reuse");
        let mut m = entry(10, "/a");
        m.threads.push((20, (1, 1), "/old".into()));
        r.replace(&m);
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
        r.replace(&stale);
        r.inherit(me(), 20);
        assert_eq!(read(&r.0).unwrap(), m);
    }

    #[test]
    fn repeated_births_follow_the_current_override() {
        let r = Root::new("override-change");
        r.replace(&entry(10, "/a"));
        r.inherit(10, 20);
        r.replace(&entry(10, "/b"));
        r.inherit(10, 21);
        assert_eq!(group(&read(&r.0).unwrap(), 21), "/b");
        r.replace(&entry(22, "/old"));
        r.inherit(10, 22);
        assert_eq!(read(&r.0).unwrap(), Membership::default());
    }

    #[test]
    fn implicit_process_membership_needs_no_fragment() {
        let r = Root::new("implicit");
        let mut m = Membership::default();
        m.processes.push((me(), own_start().unwrap(), "/a".into()));
        r.replace(&m);
        r.inherit(me(), 20);
        assert_eq!(text(&r.0).unwrap(), m.text());
        assert_eq!(read(&r.0).unwrap(), m);
    }

    #[test]
    fn inherited_records_are_visible_to_native_init_without_consolidation() {
        let r = Root::new("native");
        r.replace(&entry(10, "/a"));
        r.inherit(10, 20);
        let raw = text(&r.0).unwrap();
        assert_eq!(group(&Membership::parse(&raw), 20), "/a");
        assert!(!r.0.with_extension("tasks.d").exists());
    }
}
