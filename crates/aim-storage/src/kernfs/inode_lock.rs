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
    gate: AtomicU64,
    used: AtomicU32,
    slots: [Slot; 64],
}

pub struct InodeLock<'a>(&'a AtomicU64);

impl Drop for InodeLock<'_> {
    fn drop(&mut self) {
        self.0.store(0, Release);
    }
}

fn current() -> io::Result<u64> {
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
fn gone(id: u64) -> io::Result<bool> {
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

impl Bucket {
    fn enter(&self, me: u64) -> io::Result<InodeLock<'_>> {
        let mut misses = 0u32;
        loop {
            match self.gate.compare_exchange(0, me, Acquire, Relaxed) {
                Ok(_) => return Ok(InodeLock(&self.gate)),
                Err(id) if id != me && misses % 64 == 63 && gone(id)? => {
                    let _ = self.gate.compare_exchange(id, 0, Release, Relaxed);
                }
                _ => {}
            }
            misses = misses.wrapping_add(1);
            std::thread::yield_now();
        }
    }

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
            let gate = self.enter(me)?;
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
        bucket.gate.store(stale, Release);
        bucket.used.store(1, Relaxed);
        bucket.slots[0].owner.store(stale, Release);
        let _held = bucket.lock(0, 0).unwrap();
        assert_eq!(bucket.slots[0].owner.load(Acquire), current().unwrap());
    }
}
