use super::*;
use crate::kernfs::InodeState;
use std::{
    path::PathBuf,
    process::{Child, Command},
    sync::atomic::AtomicBool,
    thread,
};

struct Fixture {
    root: PathBuf,
    state: InodeState,
    owners: Vec<Child>,
}
impl Fixture {
    fn new(name: &str) -> Self {
        let root =
            std::env::temp_dir().join(format!("aim-record-lock-{name}-{}", std::process::id()));
        std::fs::create_dir(&root).unwrap();
        Self {
            state: InodeState::open(&root).unwrap(),
            root,
            owners: Vec::new(),
        }
    }
    /// A live process to hold locks.
    fn owner(&mut self) -> Owner {
        let child = Command::new("/bin/sleep").arg("60").spawn().unwrap();
        let guest_pid = child.id() as i32;
        self.owners.push(child);
        Owner {
            process: ProcessIdentity::running(guest_pid).unwrap(),
            guest_pid,
        }
    }
    fn end(&mut self, owner: Owner) {
        let child = self
            .owners
            .iter_mut()
            .find(|child| child.id() as i32 == owner.process.host_pid)
            .unwrap();
        child.kill().unwrap();
        child.wait().unwrap();
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        for child in &mut self.owners {
            let _ = child.kill();
            let _ = child.wait();
        }
        crate::kernfs::retire(&self.root).unwrap();
        std::fs::remove_dir(&self.root).unwrap();
    }
}

fn range(kind: i16, start: i64, len: i64) -> Range {
    Range { kind, start, len }
}
fn none() -> io::Result<Option<Range>> {
    Ok(None)
}
fn code(result: io::Result<()>) -> i32 {
    result.map_or_else(|error| error.raw_os_error().unwrap(), |()| 0)
}
fn set(locks: &InodeLocks<'_>, owner: Owner, range: Range) -> i32 {
    code(locks.set(owner, range, none, None))
}
/// The locks of others `owner` meets over the whole file, in order.
fn seen(locks: &InodeLocks<'_>, owner: Owner) -> Vec<Range> {
    let mut all = Vec::new();
    let mut start = 0;
    while let Some(held) = locks
        .test(Some(owner), range(WRITE, start, 0), none)
        .unwrap()
    {
        all.push(held.range);
        if held.range.len == 0 {
            break;
        }
        start = held.range.start + held.range.len;
    }
    all
}

#[test]
fn an_owners_locks_merge_split_and_change_kind() {
    let mut fixture = Fixture::new("ranges");
    let (owner, other) = (fixture.owner(), fixture.owner());
    let locks = fixture.state.record_locks_of(1, 42);
    let set = |kind, start, len| assert_eq!(set(&locks, owner, range(kind, start, len)), 0);
    set(WRITE, 10, 10);
    set(WRITE, 20, 10);
    assert_eq!(seen(&locks, other), [range(WRITE, 10, 20)]);
    set(WRITE, 5, 40);
    assert_eq!(seen(&locks, other), [range(WRITE, 5, 40)]);
    set(READ, 15, 10);
    assert_eq!(
        seen(&locks, other),
        [
            range(WRITE, 5, 10),
            range(READ, 15, 10),
            range(WRITE, 25, 20)
        ]
    );
    set(UNLOCK, 20, 10);
    assert_eq!(
        seen(&locks, other),
        [
            range(WRITE, 5, 10),
            range(READ, 15, 5),
            range(WRITE, 30, 15)
        ]
    );
    set(READ, 0, 0);
    assert_eq!(seen(&locks, other), [range(READ, 0, 0)]);
    set(UNLOCK, 7, 0);
    assert_eq!(seen(&locks, other), [range(READ, 0, 7)]);
    set(UNLOCK, 0, 0);
    assert_eq!(seen(&locks, other), []);
    assert_eq!(locks.bucket().used.load(Relaxed), 0);
}

#[test]
fn conflicts_follow_kind_owner_and_inode() {
    let mut fixture = Fixture::new("conflicts");
    let (a, b) = (fixture.owner(), fixture.owner());
    let locks = fixture.state.record_locks_of(1, 42);
    assert_eq!(set(&locks, a, range(READ, 0, 10)), 0);
    assert_eq!(set(&locks, b, range(READ, 5, 10)), 0);
    assert_eq!(set(&locks, b, range(WRITE, 9, 1)), libc::EAGAIN);
    assert_eq!(set(&locks, b, range(WRITE, 10, 5)), 0);
    let held = locks.test(Some(a), range(READ, 0, 0), none).unwrap();
    assert_eq!(held.unwrap().guest_pid, Some(b.guest_pid));
    assert_eq!(held.unwrap().range, range(WRITE, 10, 5));
    let elsewhere = fixture.state.record_locks_of(2, 42);
    assert_eq!(set(&elsewhere, a, range(WRITE, 0, 0)), 0);
    assert!(fixture.state.holds_record_lock(a));
    locks.remove(a).unwrap();
    assert_eq!(set(&locks, b, range(WRITE, 0, 0)), 0);
    elsewhere.remove(a).unwrap();
    assert!(!fixture.state.holds_record_lock(a));
}

#[test]
fn a_dead_owners_locks_are_gone() {
    let mut fixture = Fixture::new("dead");
    let (a, b) = (fixture.owner(), fixture.owner());
    let state = fixture.state.clone();
    let locks = state.record_locks_of(1, 42);
    assert_eq!(set(&locks, a, range(WRITE, 0, 0)), 0);
    assert_eq!(set(&locks, b, range(WRITE, 0, 0)), libc::EAGAIN);
    fixture.end(a);
    assert_eq!(set(&locks, b, range(WRITE, 0, 0)), 0);
}

#[test]
fn dead_owners_free_a_bucket_and_a_live_one_can_fill_it() {
    let mut fixture = Fixture::new("full");
    let (a, b) = (fixture.owner(), fixture.owner());
    let state = fixture.state.clone();
    let locks = state.record_locks_of(1, 42);
    for index in 0..32 {
        assert_eq!(set(&locks, a, range(WRITE, index * 2, 1)), 0);
    }
    fixture.end(a);
    assert_eq!(set(&locks, b, range(WRITE, 100, 1)), 0);
    assert!(locks.used().len() <= 32);
    for index in 1..RECORDS as i64 {
        assert_eq!(set(&locks, b, range(WRITE, 100 + index * 2, 1)), 0);
    }
    assert_eq!(set(&locks, b, range(WRITE, 0, 1)), libc::ENOLCK);
}

/// Waits for the test's other threads, which a failure would leave stuck.
fn until(met: impl Fn() -> bool) {
    let start = std::time::Instant::now();
    while !met() {
        if start.elapsed() > Duration::from_secs(5) {
            eprintln!("a waiter did not get there");
            std::process::abort();
        }
        thread::yield_now();
    }
}

#[test]
fn a_waiter_gets_the_lock_when_it_goes_and_a_signal_ends_it() {
    let mut fixture = Fixture::new("wait");
    let (a, b) = (fixture.owner(), fixture.owner());
    let locks = fixture.state.record_locks_of(1, 42);
    assert_eq!(set(&locks, a, range(WRITE, 0, 10)), 0);
    let signal = AtomicBool::new(false);
    let wait = || {
        let interrupted = || signal.load(SeqCst);
        code(locks.set(b, range(WRITE, 5, 1), none, Some(&interrupted)))
    };
    let waits = || {
        let waits = &locks.table.waits;
        waits.iter().any(|wait| wait.program.load(Relaxed) != 0)
    };
    thread::scope(|scope| {
        let waiter = scope.spawn(wait);
        until(waits);
        // A read lock is still in the way.
        assert_eq!(set(&locks, a, range(READ, 0, 10)), 0);
        thread::sleep(Duration::from_millis(5));
        assert!(!waiter.is_finished());
        signal.store(true, SeqCst);
        until(|| waiter.is_finished());
        assert_eq!(waiter.join().unwrap(), libc::EINTR);
        assert!(!waits());
        signal.store(false, SeqCst);
        let waiter = scope.spawn(wait);
        until(waits);
        assert_eq!(set(&locks, a, range(UNLOCK, 5, 1)), 0);
        until(|| waiter.is_finished());
        assert_eq!(waiter.join().unwrap(), 0);
    });
}

#[test]
fn a_cycle_of_waiters_is_a_deadlock_but_a_released_lock_is_no_link() {
    let mut fixture = Fixture::new("deadlock");
    let owners = [fixture.owner(), fixture.owner(), fixture.owner()];
    let locks = fixture.state.record_locks_of(1, 42);
    let at = |index: usize| range(WRITE, index as i64, 1);
    for (index, owner) in owners.into_iter().enumerate() {
        assert_eq!(set(&locks, owner, at(index)), 0);
    }
    let waiting = |count| {
        until(|| {
            let waits = locks.table.waits.iter();
            waits.filter(|wait| wait.program.load(Relaxed) != 0).count() == count
        })
    };
    let never = || false;
    // Each waits for the next one's lock.
    let wait =
        |index: usize| code(locks.set(owners[index], at((index + 1) % 3), none, Some(&never)));
    thread::scope(|scope| {
        let first = scope.spawn(|| wait(0));
        waiting(1);
        let second = scope.spawn(|| wait(1));
        waiting(2);
        assert_eq!(wait(2), libc::EDEADLK);
        waiting(2);
        // Without its own lock the last closes no cycle.
        assert_eq!(set(&locks, owners[2], range(UNLOCK, 2, 1)), 0);
        until(|| second.is_finished());
        assert_eq!(second.join().unwrap(), 0);
        let third = scope.spawn(|| wait(2));
        waiting(2);
        assert_eq!(set(&locks, owners[1], range(UNLOCK, 0, 0)), 0);
        until(|| first.is_finished());
        assert_eq!(first.join().unwrap(), 0);
        assert_eq!(set(&locks, owners[0], range(UNLOCK, 0, 0)), 0);
        until(|| third.is_finished());
        assert_eq!(third.join().unwrap(), 0);
    });
}

#[test]
fn a_waiter_that_has_not_looked_again_is_no_link_to_who_let_go() {
    let mut fixture = Fixture::new("stale");
    let (waiter, blocker, other) = (fixture.owner(), fixture.owner(), fixture.owner());
    let locks = fixture.state.record_locks_of(1, 42);
    for (index, owner) in [blocker, waiter, other].into_iter().enumerate() {
        assert_eq!(set(&locks, owner, range(WRITE, index as i64, 1)), 0);
    }
    let (hold, held) = (AtomicBool::new(false), AtomicBool::new(false));
    let look = || {
        while hold.load(SeqCst) {
            held.store(true, SeqCst);
            thread::yield_now();
        }
        false
    };
    thread::scope(|scope| {
        let waiting =
            scope.spawn(|| code(locks.set(waiter, range(WRITE, 0, 1), none, Some(&look))));
        until(|| {
            let waits = &locks.table.waits;
            waits.iter().any(|wait| wait.program.load(Relaxed) != 0)
        });
        hold.store(true, SeqCst);
        until(|| held.load(SeqCst));
        // Another's lock goes first, then the one waited for.
        assert_eq!(set(&locks, other, range(UNLOCK, 2, 1)), 0);
        assert_eq!(set(&locks, blocker, range(UNLOCK, 0, 1)), 0);
        let asked = AtomicBool::new(false);
        let once = || asked.swap(true, SeqCst);
        let result = locks.set(blocker, range(WRITE, 1, 1), none, Some(&once));
        hold.store(false, SeqCst);
        assert_eq!(code(result), libc::EINTR);
        until(|| waiting.is_finished());
        assert_eq!(waiting.join().unwrap(), 0);
    });
}

#[test]
fn locks_of_descriptions_and_processes_conflict() {
    let mut fixture = Fixture::new("description");
    let owner = fixture.owner();
    let locks = fixture.state.record_locks_of(1, 42);
    let asked = AtomicBool::new(false);
    let host = || {
        asked.store(true, Relaxed);
        Ok(Some(range(WRITE, 3, 1)))
    };
    assert_eq!(code(locks.set(owner, range(READ, 0, 5), host, None)), 0);
    // No description had a lock of the inode.
    assert!(!asked.load(Relaxed));
    let take = |range| code(locks.set_description(range, || Ok(true), None));
    assert_eq!(take(range(WRITE, 0, 1)), libc::EAGAIN);
    assert_eq!(take(range(READ, 0, 1)), 0);
    assert_eq!(take(range(WRITE, 5, 1)), 0);
    assert_eq!(
        code(locks.set_description(range(WRITE, 6, 1), || Ok(false), None)),
        libc::EAGAIN
    );
    let held = locks.test(Some(owner), range(WRITE, 0, 0), host).unwrap();
    assert_eq!(held, Some(Held::by_description(range(WRITE, 3, 1))));
    assert_eq!(
        code(locks.set(owner, range(WRITE, 0, 5), host, None)),
        libc::EAGAIN
    );
}

#[test]
fn ranges_normalize_as_linux_does() {
    let at = |whence, start, len| normalize(READ, whence, start, len, 100, 1000);
    assert_eq!(at(1, 5, 10).unwrap(), range(READ, 105, 10));
    assert_eq!(at(2, 0, -10).unwrap(), range(READ, 990, 10));
    assert_eq!(at(0, i64::MAX, 1).unwrap(), range(READ, i64::MAX, 1));
    let code = |result: io::Result<Range>| result.unwrap_err().raw_os_error();
    assert_eq!(code(at(0, 5, -6)), Some(libc::EINVAL));
    assert_eq!(code(at(0, i64::MAX, 2)), Some(libc::EOVERFLOW));
    assert_eq!(code(at(3, 0, 0)), Some(libc::EINVAL));
    assert_eq!(code(normalize(3, 0, 0, 0, 0, 0)), Some(libc::EINVAL));
}
