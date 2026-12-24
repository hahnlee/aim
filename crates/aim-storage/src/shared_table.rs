//! Sparse shared records with atomic double-buffered publication.
use std::{
    io,
    sync::atomic::{AtomicU64, Ordering},
};
pub(crate) const PAGE: usize = 16384;
pub(crate) use crate::kernfs::table::{Kind, Records};
pub struct MemoryStripe<const N: usize>(pub(crate) Records);
impl<const N: usize> MemoryStripe<N> {
    // Keep selectors together. A lookup in a newly started process faults
    // in only the index and matching payload, even for multi-page tables.
    const STRIDE: usize = 8 + 2 * N;
    pub(crate) const LIMIT: usize = crate::kernfs::table::CAPACITY / Self::STRIDE;
    const DATA: usize = Self::LIMIT * 8;

    pub fn access<T>(
        &mut self,
        update: Option<&[u8; N]>,
        remove: bool,
        decode: impl FnMut(&[u8; N]) -> io::Result<Option<T>>,
    ) -> io::Result<Option<T>> {
        self.find(None, update, remove, decode)
    }

    /// The position `decode`'s record keeps until it is removed.
    pub(crate) fn position(
        &mut self,
        mut decode: impl FnMut(&[u8; N]) -> io::Result<bool>,
    ) -> io::Result<Option<usize>> {
        let records = self.0.data() as usize + Self::DATA;
        self.find(None, None, false, |bytes| {
            let position = (bytes.as_ptr() as usize - records) / (2 * N);
            Ok(decode(bytes)?.then_some(position))
        })
    }

    /// Removes the records `keep` refuses, by position and bytes.
    pub(crate) fn retain(
        &mut self,
        mut keep: impl FnMut(usize, &[u8; N]) -> bool,
    ) -> io::Result<()> {
        let base = self.0.data();
        for i in 0..self.0.len() / Self::STRIDE {
            // SAFETY: as for `find`.
            let selector = unsafe { &*base.cast::<AtomicU64>().add(i) };
            let bank = match selector.load(Ordering::Acquire) as u32 {
                0 => break,
                3 => continue,
                n @ (1 | 2) => n as usize - 1,
                _ => return Err(io::Error::from_raw_os_error(libc::EIO)),
            };
            let bytes = unsafe { &*base.add(Self::DATA).cast::<[u8; N]>().add(2 * i + bank) };
            if !keep(i, bytes) {
                selector.store(3, Ordering::Release);
            }
        }
        Ok(())
    }

    // The low word is the selector, the high word the record's first four
    // bytes. Publishing them together prevents stale hits after a crash.
    pub(crate) fn find<T>(
        &mut self,
        key: Option<i32>,
        update: Option<&[u8; N]>,
        remove: bool,
        mut decode: impl FnMut(&[u8; N]) -> io::Result<Option<T>>,
    ) -> io::Result<Option<T>> {
        const {
            assert!(N >= 4 && PAGE % Self::STRIDE == 0);
        }
        let used = self.0.len() / Self::STRIDE;
        let base = self.0.data();
        let mut free = None;
        let mut found = None;
        for i in 0..used {
            // Records holds the process lock and pins this aligned arena.
            let word = unsafe { &*base.cast::<AtomicU64>().add(i) }.load(Ordering::Acquire);
            let bank = match word as u32 {
                0 => {
                    free.get_or_insert((i, 0));
                    break;
                }
                3 => {
                    free.get_or_insert((i, 0));
                    continue;
                }
                n @ (1 | 2) => n as usize - 1,
                _ => return Err(io::Error::from_raw_os_error(libc::EIO)),
            };
            if key.is_some_and(|pid| pid != (word >> 32) as i32) {
                continue;
            }
            let bytes = unsafe { &*base.add(Self::DATA).cast::<[u8; N]>().add(2 * i + bank) };
            if let Some(old) = decode(bytes)? {
                found = Some(old);
                free = Some((i, 1 - bank));
                break;
            }
        }
        if update.is_none() && !(remove && found.is_some()) {
            return Ok(found);
        }
        let (i, next) = match free {
            Some(slot) => slot,
            None => {
                self.0.grow(self.0.len() + PAGE)?;
                (used, 0)
            }
        };
        let selector = unsafe { &*base.cast::<AtomicU64>().add(i) };
        if remove && found.is_some() {
            selector.store(3, Ordering::Release);
        } else if let Some(record) = update {
            // Only the inactive bank is written before the release store.
            unsafe {
                base.add(Self::DATA)
                    .cast::<[u8; N]>()
                    .add(2 * i + next)
                    .write(*record)
            };
            let prefix = u32::from_le_bytes(record[..4].try_into().unwrap());
            selector.store(
                (u64::from(prefix) << 32) | (next as u64 + 1),
                Ordering::Release,
            );
        }
        Ok(found)
    }

    #[cfg(test)]
    pub(crate) fn corrupt_inactive(&mut self, index: usize) {
        assert!(index < self.0.len() / Self::STRIDE);
        let base = self.0.data();
        let bank = unsafe { &*base.cast::<AtomicU64>().add(index) }.load(Ordering::Acquire) as u32;
        assert!(matches!(bank, 1 | 2));
        unsafe {
            base.add(Self::DATA + (2 * index + 2 - bank as usize) * N)
                .write_bytes(0xff, N)
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn exchange(dir: &Path, value: u32) -> Option<u32> {
        MemoryStripe::<4>(Records::open(dir, Kind::Sockets, true).unwrap())
            .access(Some(&value.to_le_bytes()), false, |bytes| {
                Ok(Some(u32::from_le_bytes(*bytes)))
            })
            .unwrap()
    }

    #[test]
    fn keyed_lookup_survives_growth_and_slot_reuse() {
        let dir = std::env::temp_dir().join(format!("aim-keys-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let mut stripe = MemoryStripe::<2044>(Records::open(&dir, Kind::Sockets, true).unwrap());
        let mut lookup = |key: i32, insert: bool, remove: bool| {
            let mut record = [0; 2044];
            record[..4].copy_from_slice(&key.to_le_bytes());
            stripe
                .find(Some(key), insert.then_some(&record), remove, |bytes| {
                    assert_eq!(bytes, &record);
                    Ok(Some(key))
                })
                .unwrap()
        };
        for key in 1..=9 {
            assert_eq!(lookup(key, true, false), None);
        }
        assert_eq!(lookup(2, false, true), Some(2));
        assert_eq!(lookup(-1, true, false), None);
        assert_eq!(lookup(2, false, false), None);
        assert_eq!(lookup(-1, false, false), Some(-1));
        assert_eq!(lookup(9, false, false), Some(9));
        drop(stripe);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn independent_process_updates_record() {
        let dir = std::env::temp_dir().join(format!("aim-stripe-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        assert_eq!(exchange(&dir, 1), None);
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .current_dir(&dir)
            .args(["--exact", "shared_table::tests::child_update", "--ignored"])
            .status()
            .unwrap();
        assert!(status.success());
        assert_eq!(exchange(&dir, 3), Some(2));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    #[ignore = "invoked by independent_process_updates_record"]
    fn child_update() {
        let dir = std::env::temp_dir().join(format!("aim-stripe-{}", unsafe { libc::getppid() }));
        assert_eq!(
            std::env::current_dir().unwrap(),
            dir.canonicalize().unwrap()
        );
        assert_eq!(exchange(&dir, 2), Some(1));
        // Leave the shared lock owned by this exiting child.
        std::mem::forget(Records::open(&dir, Kind::Sockets, false).unwrap());
    }
}
