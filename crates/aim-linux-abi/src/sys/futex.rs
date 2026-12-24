//! futex (ADR 0012, "Platform probes").
//!
//! - Private futexes (FUTEX_PRIVATE_FLAG, or a non-private op on private
//!   memory) use an in-process waiter table: exact wake counts, bitsets,
//!   requeue, wake-op and priority-inheritance locks. Waiters block on their
//!   thread's parker, so guest signals and precise deadlines interrupt them.
//! - A non-private op on MAP_SHARED memory uses a table in memory shared by
//!   all processes (`aim_storage::futex`), which the host property service
//!   wakes too. The table follows the mapping, as Linux keys a non-private
//!   futex by its backing object.
//!
//! PI futexes hand ownership to the first waiter on unlock, as Linux does;
//! there is no priority boosting (Darwin schedules the host threads).

use std::cell::UnsafeCell;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::SeqCst};

use aim_storage::futex as shared;

use super::clock::{Base, Deadline};
use super::park;
use super::signal;
use super::thread::{self, Thread};
use crate::errno::{EAGAIN, EFAULT, EINTR, EINVAL, ENOSYS, EPERM};

const FUTEX_WAIT: u64 = 0;
const FUTEX_WAKE: u64 = 1;
const FUTEX_REQUEUE: u64 = 3;
const FUTEX_CMP_REQUEUE: u64 = 4;
const FUTEX_WAKE_OP: u64 = 5;
const FUTEX_LOCK_PI: u64 = 6;
const FUTEX_UNLOCK_PI: u64 = 7;
const FUTEX_TRYLOCK_PI: u64 = 8;
const FUTEX_WAIT_BITSET: u64 = 9;
const FUTEX_WAKE_BITSET: u64 = 10;
const FUTEX_LOCK_PI2: u64 = 13;
const FUTEX_PRIVATE_FLAG: u64 = 128;
const FUTEX_CLOCK_REALTIME: u64 = 256;
const BITSET_ANY: u32 = u32::MAX;

const FUTEX_WAITERS: u32 = 0x8000_0000;
const FUTEX_OWNER_DIED: u32 = 0x4000_0000;
const FUTEX_TID_MASK: u32 = 0x3fff_ffff;

const ETIMEDOUT: i64 = 110;
const EDEADLK: i64 = 35;

const UL_COMPARE_AND_WAIT_SHARED: u32 = 3;
const ULF_WAKE_THREAD: u32 = 0x200;
const ULF_NO_ERRNO: u32 = 0x0100_0000;

unsafe extern "C" {
    fn __ulock_wait2(
        op: u32,
        addr: *mut libc::c_void,
        value: u64,
        timeout_ns: u64,
        value2: u64,
    ) -> i32;
    fn __ulock_wake(op: u32, addr: *mut libc::c_void, wake_value: u64) -> i32;
}

fn word(addr: u64) -> super::user_memory::UserWord {
    super::user_memory::UserWord(addr)
}

// ---- waiter table ---------------------------------------------------------------

/// A blocked thread, on its own stack, linked into its bucket.
struct Waiter {
    next: *mut Waiter,
    /// Changed by requeue under both bucket locks.
    addr: AtomicU64,
    bitset: u32,
    pi: bool,
    thread: *const Thread,
    woken: AtomicU32,
}

struct Bucket {
    lock: UnsafeCell<libc::os_unfair_lock>,
    head: UnsafeCell<*mut Waiter>,
}

// SAFETY: `head` is only touched under `lock`.
unsafe impl Sync for Bucket {}

const NBUCKETS: usize = 256;
static BUCKETS: [Bucket; NBUCKETS] = [const {
    Bucket {
        lock: UnsafeCell::new(libc::OS_UNFAIR_LOCK_INIT),
        head: UnsafeCell::new(std::ptr::null_mut()),
    }
}; NBUCKETS];

pub(super) fn discard_parent_waiters() {
    for bucket in &BUCKETS {
        // SAFETY: the fork child is single-threaded. The links point into
        // parent pthread stacks, which may already be unmapped.
        unsafe { *bucket.head.get() = std::ptr::null_mut() };
    }
}

fn bucket(addr: u64) -> &'static Bucket {
    &BUCKETS[((addr >> 2).wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 56) as usize % NBUCKETS]
}

/// Holds one or two bucket locks (two in address order, for requeue).
struct Locked(&'static Bucket, Option<&'static Bucket>);

impl Locked {
    fn one(b: &'static Bucket) -> Self {
        // SAFETY: a static lock.
        unsafe { libc::os_unfair_lock_lock(b.lock.get()) };
        Locked(b, None)
    }

    fn two(a: &'static Bucket, b: &'static Bucket) -> Self {
        if std::ptr::eq(a, b) {
            return Locked::one(a);
        }
        let (lo, hi) = if (a as *const Bucket) < (b as *const Bucket) {
            (a, b)
        } else {
            (b, a)
        };
        // SAFETY: static locks, taken in address order.
        unsafe {
            libc::os_unfair_lock_lock(lo.lock.get());
            libc::os_unfair_lock_lock(hi.lock.get());
        }
        Locked(lo, Some(hi))
    }
}

impl Drop for Locked {
    fn drop(&mut self) {
        // SAFETY: locks taken in `one`/`two`.
        unsafe {
            if let Some(h) = self.1 {
                libc::os_unfair_lock_unlock(h.lock.get());
            }
            libc::os_unfair_lock_unlock(self.0.lock.get());
        }
    }
}

/// Unlinks and returns the waiters `pick` selects from `b` (under its lock).
///
/// # Safety
/// The caller holds `b`'s lock.
unsafe fn drain(b: &Bucket, mut pick: impl FnMut(&Waiter) -> bool) -> Vec<*mut Waiter> {
    let mut out = Vec::new();
    // SAFETY: caller holds the lock; waiters stay alive while linked.
    unsafe {
        let mut p = b.head.get();
        while !(*p).is_null() {
            let w = *p;
            if pick(&*w) {
                *p = (*w).next;
                out.push(w);
            } else {
                p = &mut (*w).next;
            }
        }
    }
    out
}

/// Push `w` onto `b` (under its lock).
///
/// # Safety
/// The caller holds `b`'s lock and `w` stays alive while linked.
unsafe fn link(b: &Bucket, w: *mut Waiter) {
    // SAFETY: caller contract.
    unsafe {
        (*w).next = *b.head.get();
        *b.head.get() = w;
    }
}

/// # Safety
/// The waiter is unlinked and alive under its bucket lock. Retain the
/// thread before publishing the wake, after which the waiter may be gone.
unsafe fn claim_waiter(w: *mut Waiter) -> Arc<Thread> {
    // SAFETY: caller contract; `thread` came from Arc::into_raw.
    unsafe {
        Arc::increment_strong_count((*w).thread);
        let thread = Arc::from_raw((*w).thread);
        (*w).woken.store(1, SeqCst);
        thread
    }
}

/// Wake unlinked waiters. Claim under the lock, unpark after: a claimed
/// waiter may return (and its stack frame die) at once, so only its
/// thread (kept alive by a reference taken under the lock) is touched.
struct Wakes(Vec<Arc<Thread>>);

impl Wakes {
    /// # Safety
    /// `w` is unlinked and alive; the caller holds its bucket's lock.
    unsafe fn claim(&mut self, w: *mut Waiter) {
        // SAFETY: caller contract.
        self.0.push(unsafe { claim_waiter(w) });
    }

    fn run(self) {
        for t in self.0 {
            t.park.unpark();
        }
    }
}

/// Block on the table until woken, the deadline, or a guest signal.
/// `check` runs under the bucket lock first: Some(r) returns r at once.
fn table_wait(
    addr: u64,
    bitset: u32,
    pi: bool,
    deadline: Option<Deadline>,
    check: impl FnOnce() -> Option<i64>,
) -> i64 {
    let Some(th) = thread::current() else {
        return -(EINVAL as i64);
    };
    let mut w = Waiter {
        next: std::ptr::null_mut(),
        addr: AtomicU64::new(addr),
        bitset,
        pi,
        thread: th as *const Thread,
        woken: AtomicU32::new(0),
    };
    {
        let b = bucket(addr);
        let _l = Locked::one(b);
        if let Some(r) = check() {
            return r;
        }
        // SAFETY: under the lock; `w` outlives its time in the list (it is
        // unlinked by a waker or below before this frame returns).
        unsafe { link(b, &mut w) };
    }
    let r = loop {
        if w.woken.load(SeqCst) != 0 {
            break 0;
        }
        if deadline.is_some_and(Deadline::passed) {
            break -ETIMEDOUT;
        }
        if signal::interrupted(th) {
            break -(EINTR as i64);
        }
        if pi {
            th.park.park(th.tid, deadline);
        } else {
            th.park_for_fork(deadline);
        }
    };
    if r == 0 {
        return 0;
    }
    // Requeue may have moved us: lock whichever bucket we are in now.
    loop {
        let b = bucket(w.addr.load(SeqCst));
        let _l = Locked::one(b);
        if !std::ptr::eq(b, bucket(w.addr.load(SeqCst))) {
            continue;
        }
        if w.woken.load(SeqCst) != 0 {
            // Claimed while leaving: the wake (or PI handoff) counts.
            return 0;
        }
        let me = &mut w as *mut Waiter;
        // SAFETY: under the lock.
        unsafe { drain(b, |x| std::ptr::eq(x, me)) };
        return r;
    }
}

fn table_wake(addr: u64, n: u32, bitset: u32) -> i64 {
    let b = bucket(addr);
    let matches = |w: &Waiter| !w.pi && w.addr.load(SeqCst) == addr && w.bitset & bitset != 0;
    if n == 1 {
        // Stop at the first match without allocating either wake list.
        let lock = Locked::one(b);
        // SAFETY: the bucket lock protects the links through removal.
        let thread = unsafe {
            let mut link = b.head.get();
            loop {
                let w = *link;
                if w.is_null() {
                    return 0;
                }
                if matches(&*w) {
                    *link = (*w).next;
                    break claim_waiter(w);
                }
                link = &mut (*w).next;
            }
        };
        drop(lock);
        thread.park.unpark();
        return 1;
    }
    let mut wakes = Wakes(Vec::new());
    {
        let _l = Locked::one(b);
        let mut left = n;
        // SAFETY: under the lock.
        for w in unsafe {
            drain(b, |w| {
                let hit = left > 0 && matches(w);
                left -= hit as u32;
                hit
            })
        } {
            // SAFETY: just unlinked under the lock.
            unsafe { wakes.claim(w) };
        }
    }
    let n = wakes.0.len() as i64;
    wakes.run();
    n
}

fn table_requeue(addr: u64, nwake: u32, nreq: u32, addr2: u64, cmp: Option<u32>) -> i64 {
    let (b1, b2) = (bucket(addr), bucket(addr2));
    let mut wakes = Wakes(Vec::new());
    let moved = {
        let _l = Locked::two(b1, b2);
        if cmp.is_some() && Some(user_try!(word(addr).load(SeqCst))) != cmp {
            return -(EAGAIN as i64);
        }
        let mut left = nwake as u64 + nreq as u64;
        // SAFETY: under both locks.
        let ws = unsafe {
            drain(b1, |w| {
                let hit = left > 0 && !w.pi && w.addr.load(SeqCst) == addr;
                left -= hit as u64;
                hit
            })
        };
        // drain collects in list order; the first `nwake` wake.
        let mut moved = 0;
        for (i, w) in ws.into_iter().enumerate() {
            if (i as u32) < nwake {
                // SAFETY: unlinked under the lock.
                unsafe { wakes.claim(w) };
            } else {
                // SAFETY: under both locks.
                unsafe {
                    (*w).addr.store(addr2, SeqCst);
                    link(b2, w);
                }
                moved += 1;
            }
        }
        moved
    };
    let n = wakes.0.len() as i64 + moved;
    wakes.run();
    n
}

/// FUTEX_WAKE_OP's encoded operation on `*addr2`; returns the old value.
fn wake_op_apply(addr2: u64, enc: u32) -> Result<u32, i64> {
    let op = (enc >> 28) & 7;
    let sext = |v: u32| ((v << 20) as i32 >> 20) as u32;
    let mut arg = sext((enc >> 12) & 0xfff);
    if enc & (8 << 28) != 0 {
        arg = 1 << (arg & 31);
    }
    let w = word(addr2);
    let f = |old: u32| match op {
        0 => Some(arg),
        1 => Some(old.wrapping_add(arg)),
        2 => Some(old | arg),
        3 => Some(old & !arg),
        4 => Some(old ^ arg),
        _ => None,
    };
    if op > 4 {
        return Err(-(ENOSYS as i64));
    }
    Ok(user_try!(w.fetch_update(SeqCst, SeqCst, f)).unwrap_or(0))
}

fn wake_op_cmp(old: u32, enc: u32) -> bool {
    let (old, arg) = (old as i32, ((enc & 0xfff) << 20) as i32 >> 20);
    match (enc >> 24) & 15 {
        0 => old == arg,
        1 => old != arg,
        2 => old < arg,
        3 => old <= arg,
        4 => old > arg,
        5 => old >= arg,
        _ => false,
    }
}

// ---- priority inheritance ---------------------------------------------------------

/// Hand a PI futex whose owner released (or died holding) it to the first
/// PI waiter; with none, store `none`. Caller holds the bucket lock.
///
/// # Safety
/// As `drain`.
unsafe fn pi_handoff(
    b: &Bucket,
    addr: u64,
    keep: u32,
    none: u32,
    wakes: &mut Wakes,
) -> Result<(), i32> {
    let mut first: *mut Waiter = std::ptr::null_mut();
    let mut more = false;
    // SAFETY: caller holds the bucket lock; this pass leaves the list intact.
    unsafe {
        drain(b, |w| {
            if w.pi && w.addr.load(SeqCst) == addr {
                if first.is_null() {
                    first = w as *const Waiter as *mut Waiter;
                } else {
                    more = true;
                }
            }
            false
        })
    };
    if first.is_null() {
        return word(addr).store(none, SeqCst);
    }
    // SAFETY: the waiter is live and still linked under the lock.
    let tid = unsafe { (*(*first).thread).tid } as u32;
    word(addr).store(tid | keep | if more { FUTEX_WAITERS } else { 0 }, SeqCst)?;
    // SAFETY: detach only after successful ownership transfer.
    unsafe {
        drain(b, |w| std::ptr::eq(w, first));
        wakes.claim(first);
    }
    Ok(())
}

fn lock_pi(addr: u64, deadline: Option<Deadline>, try_only: bool) -> i64 {
    let Some(th) = thread::current() else {
        return -(EINVAL as i64);
    };
    let tid = th.tid as u32;
    let w = word(addr);
    // Runs under the bucket lock, so an unlock cannot slip between setting
    // FUTEX_WAITERS and queueing.
    let acquire = || loop {
        let v = user_try!(w.load(SeqCst));
        if v & FUTEX_TID_MASK == 0 {
            let nv = tid | v & (FUTEX_OWNER_DIED | FUTEX_WAITERS);
            if user_try!(w.compare_exchange(v, nv, SeqCst, SeqCst)).is_ok() {
                return Some(0);
            }
            continue;
        }
        if v & FUTEX_TID_MASK == tid {
            return Some(-EDEADLK);
        }
        if try_only {
            return Some(-(EAGAIN as i64));
        }
        if v & FUTEX_WAITERS != 0
            || user_try!(w.compare_exchange(v, v | FUTEX_WAITERS, SeqCst, SeqCst)).is_ok()
        {
            return None;
        }
    };
    if try_only {
        let _l = Locked::one(bucket(addr));
        return acquire().unwrap_or(-(EAGAIN as i64));
    }
    // Woken means the unlocker handed us ownership.
    table_wait(addr, BITSET_ANY, true, deadline, acquire)
}

fn unlock_pi(addr: u64) -> i64 {
    let Some(th) = thread::current() else {
        return -(EINVAL as i64);
    };
    let b = bucket(addr);
    let mut wakes = Wakes(Vec::new());
    {
        let _l = Locked::one(b);
        if user_try!(word(addr).load(SeqCst)) & FUTEX_TID_MASK != th.tid as u32 {
            return -(EPERM as i64);
        }
        // SAFETY: under the lock.
        user_try!(unsafe { pi_handoff(b, addr, 0, 0, &mut wakes) });
    }
    wakes.run();
    0
}

// ---- shared (cross-process) futexes ------------------------------------------------

/// Whether a non-private futex at `addr` lives in a MAP_SHARED mapping
/// (inheritance VM_INHERIT_SHARE).
fn mapping_is_shared(addr: u64) -> bool {
    use crate::patch::vm;
    let (mut a, mut size, mut obj) = (addr, 0u64, 0);
    let mut info = [0i32; 9];
    let mut count = 9u32;
    // SAFETY: VM_REGION_BASIC_INFO_64 into a 9-int buffer.
    let kr = unsafe {
        vm::mach_vm_region(
            vm::task(),
            &mut a,
            &mut size,
            vm::VM_REGION_BASIC_INFO_64,
            info.as_mut_ptr(),
            &mut count,
            &mut obj,
        )
    };
    const VM_INHERIT_SHARE: i32 = 0;
    // The main stack's string pages are shared only with readers of argv.
    kr == 0 && a <= addr && info[2] == VM_INHERIT_SHARE && !super::procrec::is_strings(addr)
}

/// Wait on a word in shared memory, in the table of all processes.
fn shared_wait(addr: u64, val: u32, bitset: u32, deadline: Option<Deadline>) -> i64 {
    let (table, key) = match shared_key(addr) {
        Ok(found) => found,
        Err(e) => return e,
    };
    let waiter = match table.enter(key, bitset) {
        Ok(waiter) => waiter,
        Err(e) => return table_error(e),
    };
    let r = match word(addr).load(SeqCst) {
        Ok(v) if v == val => sleep(&waiter, deadline),
        Ok(_) => -(EAGAIN as i64),
        Err(e) => -(e as i64),
    };
    // Woken while leaving: the wake counts.
    if waiter.leave() { 0 } else { r }
}

/// The table of waiters in shared memory and the key of `addr` in it.
fn shared_key(addr: u64) -> Result<(&'static shared::Table, shared::Key), i64> {
    // The page needs an object to be known by.
    word(addr).load(SeqCst).map_err(|e| -(e as i64))?;
    let key = shared::Key::of(addr).ok_or(-(EFAULT as i64))?;
    Ok((shared::table().map_err(table_error)?, key))
}

fn table_error(e: std::io::Error) -> i64 {
    -(crate::errno::from_darwin(e.raw_os_error().unwrap_or(libc::EIO)) as i64)
}

/// Wait in the kernel until woken, the deadline, or a guest signal. A
/// guest signal wakes this thread's wait (ULF_WAKE_THREAD) while `armed`;
/// the waiter checks the attention flag after arming, so a signal that
/// comes before the kernel wait is seen there or reaches it. The wait is
/// one kernel wait, so no wake is lost to a gap between waits.
fn sleep(waiter: &shared::Waiter<'static>, deadline: Option<Deadline>) -> i64 {
    let word = waiter.word();
    let th = thread::current();
    // SAFETY: this thread's own port.
    let port = unsafe { libc::pthread_mach_thread_np(libc::pthread_self()) };
    let armed = AtomicBool::new(false);
    // The window between arming and entering the kernel wait takes no
    // lock, so this ends as soon as the waiter runs on.
    let wake = || {
        while armed.load(SeqCst) {
            // SAFETY: waking this waiter's thread on its word.
            let r = unsafe {
                __ulock_wake(
                    UL_COMPARE_AND_WAIT_SHARED | ULF_WAKE_THREAD | ULF_NO_ERRNO,
                    word.as_ptr().cast(),
                    port as u64,
                )
            };
            // Not in the kernel wait yet (or no longer).
            if !matches!(-r, libc::ENOENT | libc::EALREADY) {
                break;
            }
            std::thread::yield_now();
        }
    };
    // On time, which the kernel wait's own timeout below may not be.
    let timer = deadline.and_then(|d| park::arm_word(word, d));
    let wait = || loop {
        let Some(waiting) = waiter.waits() else {
            return 0;
        };
        let timeout = match deadline {
            Some(d) => match d.left() {
                0 => return -ETIMEDOUT,
                t => t,
            },
            None => 0,
        };
        let peer = th.filter(|_| super::fork::native::enabled());
        if let Some(th) = peer {
            th.fork_wait.start_poll();
        }
        armed.store(true, SeqCst);
        let r = if th.is_some_and(|t| t.sig.attn.load(SeqCst) != 0) {
            -libc::EINTR
        } else {
            // SAFETY: waiting on the waiter's word in the shared table.
            unsafe {
                __ulock_wait2(
                    UL_COMPARE_AND_WAIT_SHARED | ULF_NO_ERRNO,
                    word.as_ptr().cast(),
                    waiting as u64,
                    timeout,
                    0,
                )
            }
        };
        armed.store(false, SeqCst);
        // A fork carrier interrupts the kernel wait without consuming a
        // futex wake. Disarm before pausing, then reuse the same deadline.
        if let Some(th) = peer {
            th.fork_wait.finish_wait(th);
        }
        match -r {
            // EFAULT: the word's page was paged out, and `waits` reads it.
            _ if r >= 0 => {}
            libc::ETIMEDOUT | libc::EFAULT => {}
            libc::EINTR => {
                if th.is_some_and(signal::interrupted) {
                    return -(EINTR as i64);
                }
            }
            e => return -(crate::errno::from_darwin(e) as i64),
        }
    };
    let r = signal::interruptible(&wake, wait).unwrap_or(-(EINTR as i64));
    if let Some(timer) = timer {
        park::disarm(timer);
    }
    r
}

/// The deadline of a waiter on `word` in the shared table passed. A wake of
/// a later waiter there is spurious, and it sleeps on.
pub(super) fn word_expired(word: u64) {
    // SAFETY: the table stays mapped.
    unsafe { __ulock_wake(UL_COMPARE_AND_WAIT_SHARED | ULF_NO_ERRNO, word as *mut _, 0) };
}

/// Wake up to `n` waiters whose bitsets match; returns how many were.
fn shared_wake(addr: u64, n: u32, bitset: u32) -> i64 {
    let (table, key) = match shared_key(addr) {
        Ok(found) => found,
        Err(e) => return e,
    };
    match table.wake(key, n, bitset) {
        Ok(woken) => woken as i64,
        Err(e) => table_error(e),
    }
}

fn shared_requeue(addr: u64, nwake: u32, nreq: u32, addr2: u64, cmp: Option<u32>) -> i64 {
    let ((table, key), (_, to)) = match (shared_key(addr), shared_key(addr2)) {
        (Ok(from), Ok(to)) => (from, to),
        (Err(e), _) | (_, Err(e)) => return e,
    };
    if cmp.is_some() && Some(user_try!(word(addr).load(SeqCst))) != cmp {
        return -(EAGAIN as i64);
    }
    match table.requeue(key, nwake, to, nreq) {
        Ok(n) => n as i64,
        Err(e) => table_error(e),
    }
}

/// A non-private wake of one waiter (CLONE_CHILD_CLEARTID and robust lists).
pub fn wake_one(addr: u64) {
    if mapping_is_shared(addr) {
        shared_wake(addr, 1, BITSET_ANY);
    } else {
        table_wake(addr, 1, BITSET_ANY);
    }
}

// ---- robust lists -----------------------------------------------------------------

const ROBUST_LIST_LIMIT: usize = 2048;

/// Linux `handle_futex_death`: a lock the dying thread held gets
/// FUTEX_OWNER_DIED and a waiter is woken (a PI waiter gets ownership).
fn owner_died(uaddr: u64, tid: i32, pi: bool) {
    if uaddr & 3 != 0 {
        return;
    }
    let w = word(uaddr);
    let Ok(Ok(old)) = w.fetch_update(SeqCst, SeqCst, |v| {
        (v & FUTEX_TID_MASK == tid as u32).then_some(v & FUTEX_WAITERS | FUTEX_OWNER_DIED)
    }) else {
        return;
    };
    if old & FUTEX_WAITERS == 0 {
        return;
    }
    if pi {
        let b = bucket(uaddr);
        let mut wakes = Wakes(Vec::new());
        {
            let _l = Locked::one(b);
            // SAFETY: under the lock.
            let _ = unsafe { pi_handoff(b, uaddr, FUTEX_OWNER_DIED, FUTEX_OWNER_DIED, &mut wakes) };
        }
        wakes.run();
    } else {
        wake_one(uaddr);
    }
}

/// Walk the exiting thread's robust list (struct robust_list_head { list,
/// futex_offset, list_op_pending }). Bit 0 of an entry marks a PI futex.
pub fn exit_robust_list(head: u64, tid: i32) {
    if head == 0 {
        return;
    }
    // SAFETY: the guest-registered robust list head and its entries.
    unsafe {
        let Ok([list, off, pending]) = super::user_memory::read_value::<[u64; 3]>(head) else {
            return;
        };
        let futex = |e: u64| (e & !1).wrapping_add(off);
        let mut e = list;
        for _ in 0..ROBUST_LIST_LIMIT {
            if e == head || e & !1 == 0 {
                break;
            }
            let Ok(next) = super::user_memory::read_value::<u64>(e & !1) else {
                return;
            };
            if e != pending {
                owner_died(futex(e), tid, e & 1 != 0);
            }
            e = next;
        }
        if pending != 0 {
            owner_died(futex(pending), tid, pending & 1 != 0);
        }
    }
}

// ---- the syscall -------------------------------------------------------------------

fn deadline(ts: u64, relative: bool, realtime: bool) -> Result<Option<Deadline>, i64> {
    if ts == 0 {
        return Ok(None);
    }
    let ns = park::read_timespec(ts)?;
    Ok(Some(if relative {
        park::after(ns)
    } else {
        let base = if realtime {
            Base::Realtime
        } else {
            Base::Monotonic
        };
        Deadline { base, ns }
    }))
}

/// futex(uaddr, op, val, timeout | val2, uaddr2, val3).
pub fn futex(a: [u64; 6]) -> i64 {
    let (uaddr, op_full, val, ts, uaddr2, val3) =
        (a[0], a[1], a[2] as u32, a[3], a[4], a[5] as u32);
    let op = op_full & !(FUTEX_PRIVATE_FLAG | FUTEX_CLOCK_REALTIME);
    let realtime = op_full & FUTEX_CLOCK_REALTIME != 0;
    if uaddr & 3 != 0 {
        return -(EINVAL as i64);
    }
    // A non-private op looks up the page, so it must be accessible.
    let shared = |addr: u64| {
        if op_full & FUTEX_PRIVATE_FLAG != 0 {
            return Ok(false);
        }
        word(addr).load(SeqCst).map(|_| mapping_is_shared(addr))
    };
    match op {
        FUTEX_WAIT | FUTEX_WAIT_BITSET => {
            let bitset = if op == FUTEX_WAIT { BITSET_ANY } else { val3 };
            if bitset == 0 {
                return -(EINVAL as i64);
            }
            let d = match deadline(ts, op == FUTEX_WAIT, realtime) {
                Ok(d) => d,
                Err(e) => return e,
            };
            if user_try!(shared(uaddr)) {
                shared_wait(uaddr, val, bitset, d)
            } else {
                let check = || {
                    let current = user_try!(word(uaddr).load(SeqCst));
                    (current != val).then_some(-(EAGAIN as i64))
                };
                table_wait(uaddr, bitset, false, d, check)
            }
        }
        FUTEX_WAKE | FUTEX_WAKE_BITSET => {
            let bitset = if op == FUTEX_WAKE { BITSET_ANY } else { val3 };
            if bitset == 0 {
                return -(EINVAL as i64);
            }
            if user_try!(shared(uaddr)) {
                shared_wake(uaddr, val, bitset)
            } else {
                table_wake(uaddr, val, bitset)
            }
        }
        FUTEX_REQUEUE | FUTEX_CMP_REQUEUE => {
            let (nwake, nreq) = (val as i32, ts as i32);
            if nwake < 0 || nreq < 0 || uaddr2 & 3 != 0 {
                return -(EINVAL as i64);
            }
            let (nwake, nreq) = (nwake as u32, nreq as u32);
            let cmp = (op == FUTEX_CMP_REQUEUE).then_some(val3);
            match (user_try!(shared(uaddr)), user_try!(shared(uaddr2))) {
                (true, true) => shared_requeue(uaddr, nwake, nreq, uaddr2, cmp),
                (false, false) => table_requeue(uaddr, nwake, nreq, uaddr2, cmp),
                // Between the tables: the waiters to move wake (spuriously).
                (from, _) => {
                    if cmp.is_some() && Some(user_try!(word(uaddr).load(SeqCst))) != cmp {
                        return -(EAGAIN as i64);
                    }
                    if from {
                        shared_wake(uaddr, nwake + nreq, BITSET_ANY)
                    } else {
                        table_wake(uaddr, nwake + nreq, BITSET_ANY)
                    }
                }
            }
        }
        FUTEX_WAKE_OP => {
            if uaddr2 & 3 != 0 {
                return -(EINVAL as i64);
            }
            let (first, second) = (user_try!(shared(uaddr)), user_try!(shared(uaddr2)));
            let old = match wake_op_apply(uaddr2, val3) {
                Ok(o) => o,
                Err(e) => return e,
            };
            let wake = |addr: u64, shared: bool, n: u32| {
                if shared {
                    shared_wake(addr, n, BITSET_ANY)
                } else {
                    table_wake(addr, n, BITSET_ANY)
                }
            };
            let mut n = wake(uaddr, first, val);
            if wake_op_cmp(old, val3) {
                n += wake(uaddr2, second, ts as u32);
            }
            n
        }
        FUTEX_LOCK_PI | FUTEX_LOCK_PI2 => {
            // LOCK_PI's timeout is absolute CLOCK_REALTIME; LOCK_PI2's
            // follows FUTEX_CLOCK_REALTIME.
            let rt = op == FUTEX_LOCK_PI || realtime;
            match deadline(ts, false, rt) {
                Ok(d) => lock_pi(uaddr, d, false),
                Err(e) => e,
            }
        }
        FUTEX_TRYLOCK_PI => lock_pi(uaddr, None, true),
        FUTEX_UNLOCK_PI => unlock_pi(uaddr),
        _ => {
            crate::diag!("[linux-abi] futex op {op_full:#x} not implemented");
            -(ENOSYS as i64)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wake_op_encoding_follows_linux() {
        // FUTEX_OP(FUTEX_OP_ADD, 1, FUTEX_OP_CMP_GT, 0), as glibc encodes it.
        let enc = (1 << 28) | (4 << 24) | (1 << 12);
        let mut w = 5u32;
        let old = wake_op_apply(&mut w as *mut u32 as u64, enc).unwrap();
        assert_eq!((old, w), (5, 6));
        assert!(wake_op_cmp(old, enc));
        // OPARG_SHIFT: OR in 1 << 3.
        let enc = (8 << 28) | (2 << 28) | (3 << 12);
        wake_op_apply(&mut w as *mut u32 as u64, enc).unwrap();
        assert_eq!(w, 6 | 8);
        // Sign-extended cmparg: -1 < 0.
        assert!(wake_op_cmp(u32::MAX, 2 << 24));
    }

    /// Whether the thread `port` has trapped into `__ulock_wait2`: its pc is
    /// just past the stub's `svc`. It may not be queued on the word yet.
    fn in_ulock_wait(port: u32) -> bool {
        unsafe extern "C" {
            fn thread_get_state(t: u32, flavor: i32, state: *mut u64, count: *mut u32) -> i32;
        }
        const ARM_THREAD_STATE64: i32 = 6;
        const SVC_0X80: u32 = 0xd400_1001;
        let stub = __ulock_wait2 as *const () as usize as *const u32;
        // SAFETY: the stub's first instructions.
        let svc = (0..8)
            .find(|&i| unsafe { *stub.add(i) } == SVC_0X80)
            .unwrap();
        let (mut state, mut count) = ([0u64; 34], 68u32);
        // SAFETY: arm_thread_state64 (x0-x28, fp, lr, sp, pc, cpsr) of our thread.
        let kr =
            unsafe { thread_get_state(port, ARM_THREAD_STATE64, state.as_mut_ptr(), &mut count) };
        kr == 0 && state[32] == stub as u64 + 4 * (svc as u64 + 1)
    }

    #[test]
    fn a_shared_bitset_wake_reaches_the_matching_waiter() {
        // libfmq's EventFlag: FUTEX_WAIT_BITSET / FUTEX_WAKE_BITSET on a
        // word in MAP_SHARED memory, with waiters on different bits. A wake
        // of one waiter on bit 2 must reach the waiter on bit 2.
        // SAFETY: a fresh anonymous shared mapping, unmapped after the joins.
        let word_addr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                16384,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED | libc::MAP_ANON,
                -1,
                0,
            )
        } as u64;
        let deadline = Box::leak(Box::new([0i64; 2])).as_mut_ptr() as u64;
        park::write_timespec(deadline, park::after(10_000_000_000).ns).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let wait = move |bits: u64| {
            let tx = tx.clone();
            std::thread::spawn(move || {
                // SAFETY: this thread's own port.
                tx.send(unsafe { libc::pthread_mach_thread_np(libc::pthread_self()) })
                    .unwrap();
                futex([word_addr, FUTEX_WAIT_BITSET, 0, deadline, 0, bits])
            })
        };
        let (on_1, on_2) = (wait(1), wait(2));
        // Wake once both have passed the value check, as EventFlag does:
        // set the bits in the word, then wake.
        let ports = [rx.recv().unwrap(), rx.recv().unwrap()];
        while !ports.iter().all(|&p| in_ulock_wait(p)) {
            assert!(!on_1.is_finished() && !on_2.is_finished());
            std::thread::yield_now();
        }
        word(word_addr).store(2, SeqCst).unwrap();
        assert_eq!(futex([word_addr, FUTEX_WAKE_BITSET, 1, 0, 0, 2]), 1);
        assert_eq!(on_2.join().unwrap(), 0, "the waiter on bit 2 timed out");
        assert_eq!(futex([word_addr, FUTEX_WAKE_BITSET, 1, 0, 0, 1]), 1);
        assert_eq!(on_1.join().unwrap(), 0);
        // SAFETY: our mapping.
        unsafe { libc::munmap(word_addr as *mut _, 16384) };
    }

    #[test]
    fn mapping_flavour_follows_map_shared() {
        // SAFETY: fresh anonymous mappings.
        unsafe {
            let sh = libc::mmap(
                std::ptr::null_mut(),
                16384,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED | libc::MAP_ANON,
                -1,
                0,
            ) as u64;
            let pr = libc::mmap(
                std::ptr::null_mut(),
                16384,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANON,
                -1,
                0,
            ) as u64;
            assert!(mapping_is_shared(sh + 64));
            assert!(!mapping_is_shared(pr + 64));
            libc::munmap(sh as *mut _, 16384);
            libc::munmap(pr as *mut _, 16384);
        }
    }
}
