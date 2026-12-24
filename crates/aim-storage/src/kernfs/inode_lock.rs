//! Exact inode keys share a short publication lock per bucket. The bucket
//! is never held across filesystem work or while waiting for an inode.
use crate::{posix_control::process_generation, process_namespace::ProcessIdentity};
use std::{
    io,
    sync::atomic::{
        AtomicI32, AtomicU32, AtomicU64,
        Ordering::{Acquire, Relaxed, Release},
    },
};

#[repr(C)]
struct Slot {
    owner: AtomicU64,
    device: AtomicI32,
    inode: AtomicU64,
}

#[repr(C)]
pub(super) struct Bucket {
    gate: ProcessLock,
    used: AtomicU32,
    slots: [Slot; 64],
}

pub struct InodeLock<'a>(&'a AtomicU64);

impl Drop for InodeLock<'_> {
    fn drop(&mut self) {
        self.0.store(0, Release);
    }
}

pub(super) fn current() -> io::Result<u64> {
    static ID: AtomicU64 = AtomicU64::new(0);
    let pid = std::process::id();
    let cached = ID.load(Relaxed);
    if cached as u32 == pid {
        return Ok(cached);
    }
    let id = (u64::from(process_generation(pid as i32)?.1) << 32) | u64::from(pid);
    ID.store(id, Relaxed);
    Ok(id)
}

// Only proven exit or replacement permits takeover. A failed inspection
// (including a permission error) must never revoke a living owner's lock.
pub(super) fn gone(id: u64) -> io::Result<bool> {
    let pid = id as i32;
    let status = ProcessIdentity::metadata_strict(pid).and_then(|info| {
        if info.pbi_status == libc::SZOMB {
            return Ok(true);
        }
        Ok(process_generation(pid)?.1 != (id >> 32) as u32)
    });
    match status {
        Err(e) if e.raw_os_error() == Some(libc::ESRCH) => Ok(true),
        other => other,
    }
}

const WAIT_SHARED: u32 = 3;
const NO_ERRNO: u32 = 0x0100_0000;
const WAKE_ALL: u32 = 0x100;
unsafe extern "C" {
    fn __ulock_wait2(
        op: u32,
        addr: *mut libc::c_void,
        value: u64,
        timeout: u64,
        value2: u64,
    ) -> i32;
    fn __ulock_wake(op: u32, addr: *mut libc::c_void, value: u64) -> i32;
}

/// Waits while the shared `word` is `value` or until a signal; false after
/// `timeout`.
pub(super) fn wait_word(
    word: &AtomicU32,
    value: u32,
    timeout: std::time::Duration,
) -> io::Result<bool> {
    // SAFETY: the word is mapped for the call.
    let result = unsafe {
        __ulock_wait2(
            WAIT_SHARED | NO_ERRNO,
            word.as_ptr().cast(),
            value.into(),
            timeout.as_nanos() as u64,
            0,
        )
    };
    if result < 0 && !matches!(-result, libc::EINTR | libc::EAGAIN | libc::ETIMEDOUT) {
        return Err(io::Error::from_raw_os_error(-result));
    }
    Ok(result != -libc::ETIMEDOUT)
}

/// Wakes every [`wait_word`] on the shared `word`.
pub(super) fn wake_word(word: &AtomicU32) {
    // SAFETY: the word is mapped for the call.
    unsafe {
        __ulock_wake(WAIT_SHARED | NO_ERRNO | WAKE_ALL, word.as_ptr().cast(), 0);
    }
}

/// Zero-initialized process ownership for shared kernel records.
#[derive(Default)]
#[repr(transparent)]
pub struct ProcessLock(AtomicU64);
impl ProcessLock {
    pub fn lock(&self) -> io::Result<InodeLock<'_>> {
        self.enter(current()?)
    }

    /// For a holder that forgot its [`InodeLock`].
    pub fn release(&self) {
        self.0.store(0, Release);
    }

    pub fn owner(&self) -> io::Result<Option<i32>> {
        loop {
            let id = self.0.load(Acquire);
            if id == 0 {
                return Ok(None);
            }
            if id == current()? || !gone(id)? {
                return Ok(Some(id as i32));
            }
            let _ = self.0.compare_exchange(id, 0, Release, Relaxed);
        }
    }

    pub fn elect(&self) -> io::Result<bool> {
        let me = current()?;
        loop {
            let id = self.0.load(Acquire);
            if id == me {
                return Ok(true);
            }
            if id != 0 && !gone(id)? {
                return Ok(false);
            }
            if self.0.compare_exchange(id, me, Acquire, Relaxed).is_ok() {
                return Ok(true);
            }
        }
    }

    pub fn resign(&self) -> io::Result<()> {
        let _ = self.0.compare_exchange(current()?, 0, Release, Relaxed);
        Ok(())
    }

    // A record transaction can span VM operations. Park contenders on a
    // process-shared word, with a bounded wait to recover a dead owner.
    pub(super) fn acquire_record(&self, waiting: &AtomicU32) -> io::Result<()> {
        let me = current()?;
        let mut spins = 0;
        loop {
            let Err(holder) = self.0.compare_exchange(0, me, Acquire, Relaxed) else {
                return Ok(());
            };
            if spins < 8 {
                spins += 1;
                std::hint::spin_loop();
                continue;
            }
            waiting.swap(1, std::sync::atomic::Ordering::SeqCst);
            if self.0.load(std::sync::atomic::Ordering::SeqCst) != holder {
                continue;
            }
            // A release before the syscall changes the comparison word.
            let timeout = std::time::Duration::from_millis(1);
            if !wait_word(waiting, 1, timeout)?
                && holder != me
                && self.0.load(Acquire) == holder
                && gone(holder)?
            {
                let _ = self.0.compare_exchange(holder, 0, Release, Relaxed);
            }
        }
    }
    pub(super) fn release_record(&self, waiting: &AtomicU32) {
        self.0.store(0, Release);
        if waiting.swap(0, std::sync::atomic::Ordering::SeqCst) != 0 {
            // A waiter that has not entered the kernel observes zero.
            wake_word(waiting);
        }
    }

    fn enter(&self, me: u64) -> io::Result<InodeLock<'_>> {
        let mut misses = 0u32;
        loop {
            match self.0.compare_exchange(0, me, Acquire, Relaxed) {
                Ok(_) => return Ok(InodeLock(&self.0)),
                Err(id) if id != me && misses % 64 == 63 && gone(id)? => {
                    let _ = self.0.compare_exchange(id, 0, Release, Relaxed);
                }
                _ => {}
            }
            misses = misses.wrapping_add(1);
            std::thread::yield_now();
        }
    }
}
impl Bucket {
    pub(super) fn lock(&self, device: i32, inode: u64) -> io::Result<InodeLock<'_>> {
        let index = self.claim(device, inode, true)?;
        Ok(InodeLock(&self.slots[index].owner))
    }

    pub(super) fn release(&self, index: usize) {
        self.slots[index].owner.store(0, Release);
    }

    pub(super) fn claim(&self, device: i32, inode: u64, wait: bool) -> io::Result<usize> {
        let me = current()?;
        let mut misses = 0u32;
        'retry: loop {
            let gate = self.gate.enter(me)?;
            let mut free = None;
            let used = self.used.load(Relaxed) as usize;
            for (index, slot) in self.slots[..used].iter().enumerate() {
                let id = slot.owner.load(Acquire);
                if id == 0 {
                    free.get_or_insert(index);
                } else if slot.device.load(Relaxed) == device && slot.inode.load(Relaxed) == inode {
                    if id != me && (!wait || misses % 64 == 63) && gone(id)? {
                        free = Some(index);
                        break;
                    }
                    if !wait {
                        return Err(io::Error::from_raw_os_error(libc::EBUSY));
                    }
                    drop(gate);
                    misses = misses.wrapping_add(1);
                    if misses < 64 {
                        std::thread::yield_now();
                    } else {
                        std::thread::sleep(std::time::Duration::from_micros(50));
                    }
                    continue 'retry;
                }
            }
            if free.is_none() && used < self.slots.len() {
                // Publish the range before the owner. A crash can leave an
                // empty slot, never a live owner outside the scanned range.
                self.used.store((used + 1) as u32, Relaxed);
                free = Some(used);
            }
            if free.is_none() {
                for (index, slot) in self.slots.iter().enumerate() {
                    let id = slot.owner.load(Acquire);
                    if id == 0 || (id != me && gone(id)?) {
                        free = Some(index);
                        break;
                    }
                }
            }
            let index = free.ok_or_else(|| io::Error::from_raw_os_error(libc::ENOLCK))?;
            let slot = &self.slots[index];
            slot.device.store(device, Relaxed);
            slot.inode.store(inode, Relaxed);
            slot.owner.store(me, Release);
            return Ok(index);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kernfs::{InodeState, retire};

    #[test]
    fn recover_after_owner_exits_without_unlocking() {
        let path = |pid: u32| std::env::temp_dir().join(format!("aim-inode-lock-{pid}"));
        if let Some(pid) = std::env::args().find_map(|a| a.strip_prefix("parent=")?.parse().ok()) {
            let state = InodeState::open(&path(pid)).unwrap();
            let _held = state.lock(1, 42).unwrap();
            let _admission = state.admission(1, 42).unwrap();
            let _enable = state.try_enable(1, 42).unwrap();
            assert_eq!(
                state.try_enable(1, 43).err().unwrap().raw_os_error(),
                Some(libc::EBUSY)
            );
            // No Rust destructors or atexit hooks.
            unsafe { libc::_exit(42) }
        }
        let root = path(std::process::id());
        std::fs::create_dir(&root).unwrap();
        let state = InodeState::open(&root).unwrap();
        let live = state.try_enable(1, 43).unwrap();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "kernfs::inode_lock::tests::recover_after_owner_exits_without_unlocking",
                "--skip",
            ])
            .arg(format!("parent={}", std::process::id()))
            .status()
            .unwrap();
        assert_eq!(status.code(), Some(42));
        let held = state.lock(1, 42).unwrap();
        // Device XOR inode is the same, but the full keys are distinct.
        let other = state.lock(2, 41).unwrap();
        let admission = state.admission(1, 42).unwrap();
        let enable = state.try_enable(1, 42).unwrap();
        drop((held, other, admission, enable, live));
        retire(&root).unwrap();
        std::fs::remove_dir(root).unwrap();
    }

    #[test]
    fn old_exec_generation_is_reclaimed() {
        let bucket: Bucket = unsafe { std::mem::zeroed() };
        let stale = current().unwrap() ^ (1 << 32);
        bucket.gate.0.store(stale, Release);
        bucket.used.store(1, Relaxed);
        bucket.slots[0].owner.store(stale, Release);
        let _held = bucket.lock(0, 0).unwrap();
        assert_eq!(bucket.slots[0].owner.load(Acquire), current().unwrap());
    }
}
