//! The waiters of futexes in shared memory, which the kernel's hash table
//! holds on Linux: one table for every process of this user, in named
//! shared memory that lasts until the Mac restarts, as the object
//! identifiers in its keys do.
//!
//! Each waiter sleeps on a word of its own in the table, so a wake knows
//! whom it wakes. Darwin's `__ulock_wake` on the futex word itself would
//! not: it succeeds as long as a woken waiter has yet to run.
//!
//! No lock is held. A waiter enters the table before it compares the futex
//! word, and a waker changes the word before it looks in the table, so one
//! of them sees the other.

use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering::SeqCst, fence};

use crate::kernfs::{ProcessLock, current, gone};
use crate::{private_fd::PrivateFd, shm::View};

/// The layout's version is in the name.
const NAME: &std::ffi::CStr = c"/aim-futex-1";
const SLOTS: usize = 16384;

/// Matches every waiter (FUTEX_BITSET_MATCH_ANY).
pub const ANY: u32 = u32::MAX;

// A slot's word: its state, which of its keys counts, and a count of its
// uses and moves, so that a waker cannot take a later waiter for the one it
// read.
const FREE: u32 = 0;
/// Being filled in.
const ENTERING: u32 = 1;
const WAITING: u32 = 2;
const WOKEN: u32 = 3;
const STATE: u32 = 3;
const SECOND: u32 = 4;

/// `word` in its next use, in `state`.
const fn next(word: u32, state: u32) -> u32 {
    (word | SECOND | STATE).wrapping_add(1) | word & SECOND | state
}

const fn with(word: u32, state: u32) -> u32 {
    word & !STATE | state
}

#[repr(C, align(64))]
struct Slot {
    word: AtomicU32,
    bitset: AtomicU32,
    /// Object and offset. A waiter enters with the key its slot had last;
    /// a move writes the other one, under `moves`.
    keys: [[AtomicU64; 2]; 2],
    /// The waiter's process, as [`current`] identifies it.
    owner: AtomicU64,
    /// Waiters are woken in the order of their tickets.
    ticket: AtomicU64,
}

impl Slot {
    fn key(&self, word: u32) -> &[AtomicU64; 2] {
        &self.keys[(word & SECOND != 0) as usize]
    }

    fn change(&self, from: u32, to: u32) -> bool {
        self.word.compare_exchange(from, to, SeqCst, SeqCst).is_ok()
    }
}

#[repr(C, align(64))]
struct Header {
    /// No slot from this one on was ever used.
    used: AtomicU32,
    ticket: AtomicU64,
    /// Held to move waiters.
    moves: ProcessLock,
}

const SIZE: usize = size_of::<Header>() + SLOTS * size_of::<Slot>();

const COMPARE_AND_WAIT_SHARED: u32 = 3;
const NO_ERRNO: u32 = 0x0100_0000;
unsafe extern "C" {
    fn __ulock_wake(op: u32, addr: *mut libc::c_void, value: u64) -> i32;
    fn mach_vm_page_info(
        task: u32,
        address: u64,
        flavor: i32,
        info: *mut PageInfo,
        count: *mut u32,
    ) -> i32;
    static mach_task_self_: u32;
}

/// `struct vm_page_info_basic`.
#[repr(C)]
#[derive(Default)]
struct PageInfo {
    disposition: i32,
    ref_count: i32,
    object: u64,
    offset: u64,
    depth: i32,
    padding: i32,
}

/// A futex word by its backing object and the offset in it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Key {
    object: u64,
    offset: u64,
}

impl Key {
    /// The key of the word at `address`, whose page the caller has touched:
    /// anonymous memory has no object before.
    pub fn of(address: u64) -> Option<Self> {
        const BASIC: i32 = 1;
        let mut info = PageInfo::default();
        let mut count = (size_of::<PageInfo>() / 4) as u32;
        // SAFETY: a query of this task into a buffer of `count` words.
        let kr =
            unsafe { mach_vm_page_info(mach_task_self_, address, BASIC, &mut info, &mut count) };
        (kr == 0 && info.object != 0).then_some(Self {
            object: info.object,
            offset: info.offset,
        })
    }

    fn store(self, to: &[AtomicU64; 2]) {
        to[0].store(self.object, SeqCst);
        to[1].store(self.offset, SeqCst);
    }

    fn matches(self, key: &[AtomicU64; 2]) -> bool {
        key[1].load(SeqCst) == self.offset && key[0].load(SeqCst) == self.object
    }
}

pub struct Table(View);

// SAFETY: the mapping lasts as long as the value and holds only atomics.
unsafe impl Send for Table {}
unsafe impl Sync for Table {}

/// This user's table.
pub fn table() -> io::Result<&'static Table> {
    static TABLE: OnceLock<Table> = OnceLock::new();
    if let Some(table) = TABLE.get() {
        return Ok(table);
    }
    let table = Table::open(NAME)?;
    Ok(TABLE.get_or_init(|| table))
}

impl Table {
    fn open(name: &std::ffi::CStr) -> io::Result<Self> {
        let fd = PrivateFd::allocate(|| {
            // SAFETY: a C string; the result is a new descriptor.
            let fd = unsafe { libc::shm_open(name.as_ptr(), libc::O_RDWR | libc::O_CREAT, 0o600) };
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(unsafe { OwnedFd::from_raw_fd(fd) })
        })?;
        // Darwin sizes shared memory once, and refuses whoever comes later.
        // SAFETY: our descriptor.
        let sized = unsafe { libc::ftruncate(fd.as_raw_fd(), SIZE as i64) } == 0;
        let error = io::Error::last_os_error();
        if !sized && error.raw_os_error() != Some(libc::EINVAL) {
            return Err(error);
        }
        View::map(fd.as_raw_fd(), 0, SIZE).map(Self)
    }

    fn header(&self) -> &Header {
        // SAFETY: the mapping starts with it.
        unsafe { &*self.0.ptr().cast() }
    }

    fn slot(&self, i: usize) -> &Slot {
        assert!(i < SLOTS);
        // SAFETY: the mapping holds SLOTS slots after the header.
        unsafe { &*self.0.ptr().add(size_of::<Header>()).cast::<Slot>().add(i) }
    }

    fn used(&self) -> usize {
        (self.header().used.load(SeqCst) as usize).min(SLOTS)
    }

    fn ticket(&self) -> u64 {
        self.header().ticket.fetch_add(1, SeqCst)
    }

    /// Enters a waiter on `key`. The caller then compares the futex word,
    /// and sleeps while [`Waiter::waits`].
    pub fn enter(&self, key: Key, bitset: u32) -> io::Result<Waiter<'_>> {
        let owner = current()?;
        let (slot, word) = self.claim()?;
        slot.bitset.store(bitset, SeqCst);
        key.store(slot.key(word));
        slot.owner.store(owner, SeqCst);
        slot.ticket.store(self.ticket(), SeqCst);
        slot.word.store(with(word, WAITING), SeqCst);
        fence(SeqCst);
        Ok(Waiter(slot))
    }

    /// A free slot, now ENTERING, and its word.
    fn claim(&self) -> io::Result<(&Slot, u32)> {
        let take = |slot: &Slot| {
            let old = slot.word.load(SeqCst);
            let new = next(old, ENTERING);
            (old & STATE == FREE && slot.change(old, new)).then_some(new)
        };
        let free = |used: usize| {
            (0..used).find_map(|i| {
                let slot = self.slot(i);
                Some((slot, take(slot)?))
            })
        };
        loop {
            let used = self.used();
            if let Some(found) = free(used) {
                return Ok(found);
            }
            // Before the used slots double, look for those of the dead.
            if used == SLOTS || used >= 64 && used.is_power_of_two() {
                self.reclaim(used)?;
                if let Some(found) = free(used) {
                    return Ok(found);
                }
            }
            if used == SLOTS {
                return Err(io::Error::from_raw_os_error(libc::ENOMEM));
            }
            let used = used as u32;
            let _ = self
                .header()
                .used
                .compare_exchange(used, used + 1, SeqCst, SeqCst);
        }
    }

    /// Frees the slots of processes that died in a wait. One that died
    /// ENTERING keeps its slot: that has no owner yet.
    fn reclaim(&self, used: usize) -> io::Result<()> {
        for slot in (0..used).map(|i| self.slot(i)) {
            let word = slot.word.load(SeqCst);
            if matches!(word & STATE, WAITING | WOKEN) && gone(slot.owner.load(SeqCst))? {
                slot.change(word, with(word, FREE));
            }
        }
        Ok(())
    }

    /// The waiters on `key` whose bitsets share a bit with `bitset`, those
    /// that wait longest first, and their words.
    fn waiters(&self, key: Key, bitset: u32) -> Vec<(&Slot, u32)> {
        fence(SeqCst);
        let mut found = Vec::new();
        for slot in (0..self.used()).map(|i| self.slot(i)) {
            let word = slot.word.load(SeqCst);
            // The word changes if the slot does before the waiter is taken.
            if word & STATE == WAITING
                && key.matches(slot.key(word))
                && slot.bitset.load(SeqCst) & bitset != 0
            {
                found.push((slot.ticket.load(SeqCst), slot, word));
            }
        }
        found.sort_unstable_by_key(|(ticket, ..)| *ticket);
        found
            .into_iter()
            .map(|(_, slot, word)| (slot, word))
            .collect()
    }

    /// Wakes up to `n` waiters on `key` whose bitsets share a bit with
    /// `bitset`, those that wait longest first. Returns how many it woke.
    pub fn wake(&self, key: Key, n: u32, bitset: u32) -> io::Result<u32> {
        let mut woken = 0;
        for (slot, word) in self.waiters(key, bitset) {
            if woken == n {
                break;
            }
            woken += wake(slot, word)? as u32;
        }
        Ok(woken)
    }

    /// Wakes up to `n` waiters on `key` and has up to `moves` others wait
    /// on `to`. Returns how many both were.
    pub fn requeue(&self, key: Key, n: u32, to: Key, moves: u32) -> io::Result<u32> {
        let _moves = self.header().moves.lock()?;
        let (mut woken, mut moved) = (0, 0);
        for (slot, word) in self.waiters(key, ANY) {
            if woken < n {
                woken += wake(slot, word)? as u32;
            } else if moved < moves {
                let new = next(word ^ SECOND, WAITING);
                to.store(slot.key(new));
                if slot.change(word, new) {
                    slot.ticket.store(self.ticket(), SeqCst);
                    moved += 1;
                }
            } else {
                break;
            }
        }
        Ok(woken + moved)
    }
}

/// Wakes the waiter in `slot` if its word still is `word` and it lives.
fn wake(slot: &Slot, word: u32) -> io::Result<bool> {
    let owner = slot.owner.load(SeqCst);
    let woken = with(word, WOKEN);
    if !slot.change(word, woken) {
        return Ok(false);
    }
    // SAFETY: the word is in our mapping.
    let r = unsafe {
        __ulock_wake(
            COMPARE_AND_WAIT_SHARED | NO_ERRNO,
            slot.word.as_ptr().cast(),
            0,
        )
    };
    // Nobody sleeps on it: the waiter is awake, or it died.
    if r == -libc::ENOENT && gone(owner)? {
        slot.change(woken, with(woken, FREE));
        return Ok(false);
    }
    Ok(true)
}

/// A waiter in the table, until it leaves.
#[must_use]
pub struct Waiter<'a>(&'a Slot);

impl<'a> Waiter<'a> {
    /// The word to sleep on.
    pub fn word(&self) -> &'a AtomicU32 {
        &self.0.word
    }

    /// The word's value to sleep on, until the waiter is woken.
    pub fn waits(&self) -> Option<u32> {
        let word = self.0.word.load(SeqCst);
        (word & STATE == WAITING).then_some(word)
    }

    /// Leaves the table; true if the waiter was woken before.
    pub fn leave(self) -> bool {
        let old = self.0.word.update(SeqCst, SeqCst, |word| with(word, FREE));
        old & STATE == WOKEN
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A table of its own, removed when dropped.
    struct Own(Table, std::ffi::CString);
    impl Own {
        fn new(test: &str) -> Self {
            let name = std::ffi::CString::new(format!("/aim-fx-{}-{test}", std::process::id()));
            let name = name.unwrap();
            Self(Table::open(&name).unwrap(), name)
        }
    }
    impl Drop for Own {
        fn drop(&mut self) {
            assert_eq!(unsafe { libc::shm_unlink(self.1.as_ptr()) }, 0);
        }
    }
    const fn key(offset: u64) -> Key {
        Key { object: 1, offset }
    }

    #[test]
    fn wakes_the_oldest_matching_waiters_and_counts_them() {
        let own = Own::new("order");
        let t = &own.0;
        assert_eq!(t.wake(key(0), ANY, ANY).unwrap(), 0);
        let waiters = [(0, 1), (0, 2), (4, 1), (0, 3), (0, 1)]
            .map(|(offset, bits)| t.enter(key(offset), bits).unwrap());
        assert_eq!(t.wake(key(0), 1, 2).unwrap(), 1);
        assert_eq!(t.wake(key(0), 2, 1).unwrap(), 2);
        assert_eq!(
            waiters.each_ref().map(|w| w.waits().is_some()),
            [false, false, true, false, true]
        );
        assert_eq!(t.wake(key(0), ANY, ANY).unwrap(), 1);
        assert_eq!(waiters.map(Waiter::leave), [true, true, false, true, true]);
        assert_eq!(t.wake(key(4), ANY, ANY).unwrap(), 0);
        // The slots are used again.
        let _ = t.enter(key(0), ANY).unwrap().leave();
        assert_eq!(t.used(), 5);
    }

    #[test]
    fn requeue_moves_waiters_behind_those_already_there() {
        let own = Own::new("requeue");
        let t = &own.0;
        for _ in 0..3 {
            let on = |offset| t.enter(key(offset), ANY).unwrap();
            let waiters = [on(0), on(0), on(0), on(0), on(4)];
            let waiting = || waiters.each_ref().map(|w| w.waits().is_some());
            assert_eq!(t.requeue(key(0), 1, key(4), 2).unwrap(), 3);
            assert_eq!(waiting(), [false, true, true, true, true]);
            assert_eq!(t.wake(key(4), 1, ANY).unwrap(), 1);
            assert_eq!(waiting(), [false, true, true, true, false]);
            assert_eq!(t.wake(key(0), ANY, ANY).unwrap(), 1);
            assert_eq!(waiting(), [false, true, true, false, false]);
            assert_eq!(t.wake(key(4), ANY, ANY).unwrap(), 2);
            assert!(waiters.into_iter().all(Waiter::leave));
        }
    }

    #[test]
    fn dead_waiters_are_not_counted_and_give_their_slots_back() {
        let own = Own::new("dead");
        let t = &own.0;
        let mut child = std::process::Command::new("/bin/cat")
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let (_, version) = crate::posix_control::process_generation(child.id() as i32).unwrap();
        let owner = u64::from(version) << 32 | u64::from(child.id());
        for _ in 0..64 {
            let waiter = t.enter(key(0), ANY).unwrap();
            waiter.0.owner.store(owner, SeqCst);
        }
        // A live one awake at the moment counts.
        assert_eq!(t.wake(key(0), 1, ANY).unwrap(), 1);
        child.kill().unwrap();
        child.wait().unwrap();
        let alive = t.enter(key(0), ANY).unwrap();
        assert_eq!(t.used(), 64);
        assert_eq!(t.wake(key(0), ANY, ANY).unwrap(), 1);
        assert!(alive.leave());
        for _ in 0..2 {
            let waiter = t.enter(key(0), ANY).unwrap();
            waiter.0.owner.store(owner, SeqCst);
        }
        assert_eq!(t.wake(key(0), ANY, ANY).unwrap(), 0);
    }

    #[test]
    fn no_wake_is_lost_between_threads() {
        let own = Own::new("race");
        let (t, word) = (&own.0, AtomicU32::new(0));
        const ROUNDS: u32 = 20_000;
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| {
                    let mut seen = 0;
                    while seen < ROUNDS {
                        let waiter = t.enter(key(0), ANY).unwrap();
                        while word.load(SeqCst) == seen && waiter.waits().is_some() {
                            std::hint::spin_loop();
                        }
                        let _ = waiter.leave();
                        seen = word.load(SeqCst);
                    }
                });
            }
            for _ in 0..ROUNDS {
                word.fetch_add(1, SeqCst);
                let moved = t.requeue(key(0), 1, key(4), ANY).unwrap();
                assert!(moved <= 4);
                assert!(t.wake(key(4), ANY, ANY).unwrap() < 4);
            }
        });
        assert!(t.used() <= 8);
        assert_eq!(t.wake(key(0), ANY, ANY).unwrap(), 0);
        assert_eq!(t.wake(key(4), ANY, ANY).unwrap(), 0);
    }
}
