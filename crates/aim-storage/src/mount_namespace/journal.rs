//! Each namespace owns a stable index slot. Readers map just its generation.
//! Writers hold the index lock and fill the inactive extent before publishing
//! the generation. Growth leaves the active extent intact even on interruption.
use super::*;

use std::sync::atomic::{AtomicU64, Ordering};

const PAGE: usize = crate::shared_table::PAGE;
#[repr(C)]
struct Extent {
    start: AtomicU64,
    capacity: AtomicU64,
    length: AtomicU64,
}
#[repr(C)]
struct Slot {
    generation: AtomicU64,
    banks: [Extent; 2],
    ready: AtomicU64,
    name: [u8; 448],
}
const _: () = assert!(size_of::<Slot>() == 512);

pub(super) struct Journal {
    _lock: Records,
    data: Records,
    pub page: Generation,
}

impl Journal {
    pub fn lock(owner: &Namespace) -> io::Result<Self> {
        let index = match Records::open(owner.runtime(), Kind::NamespaceIndex, true) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                fs::create_dir_all(owner.runtime())?;
                Records::open(owner.runtime(), Kind::NamespaceIndex, true)?
            }
            result => result?,
        };
        let data = index.sibling(Kind::Journal)?;
        let len = index.len();
        let name = owner.id.as_bytes();
        if name.len() > 448 {
            return Err(io::Error::from_raw_os_error(libc::ENAMETOOLONG));
        }
        for offset in (0..=len).step_by(PAGE) {
            if offset == len {
                index.grow(len + PAGE)?;
            }
            let mut page = Generation {
                address: unsafe { index.data().add(offset).cast() },
                offset: 0,
                _region: index.pin(),
            };
            for i in 0..PAGE / size_of::<Slot>() {
                // SAFETY: aligned, zero-filled page. Only the index lock holder
                // initializes names. Concurrent readers access generation only.
                let ptr = unsafe { page.address.cast_mut().cast::<Slot>().add(i) };
                let slot = unsafe { &*ptr };
                let n = slot.ready.load(Ordering::Acquire) as usize;
                if n == 0 {
                    unsafe {
                        std::ptr::copy_nonoverlapping(
                            name.as_ptr(),
                            std::ptr::addr_of_mut!((*ptr).name).cast(),
                            name.len(),
                        );
                    }
                    unsafe { &(*ptr).ready }.store(name.len() as u64, Ordering::Release);
                } else if slot.name.get(..n).ok_or_else(protocol)? != name {
                    continue;
                }
                page.offset = i * size_of::<Slot>() / size_of::<AtomicU64>();
                return Ok(Self {
                    _lock: index,
                    data,
                    page,
                });
            }
        }
        Err(protocol())
    }

    fn bank(&self, generation: u64) -> &Extent {
        // SAFETY: lock selected a complete slot in this page.
        let slot = unsafe { &*self.page.address.add(self.page.offset).cast::<Slot>() };
        &slot.banks[(generation & 1) as usize]
    }

    pub fn read(&self) -> io::Result<Vec<u8>> {
        let generation = self.page.current();
        if generation == 0 {
            return Err(io::ErrorKind::NotFound.into());
        }
        let bank = self.bank(generation);
        let len = bank.length.load(Ordering::Relaxed);
        let at = bank.start.load(Ordering::Relaxed);
        if len > bank.capacity.load(Ordering::Relaxed)
            || at.checked_add(len).ok_or_else(protocol)? > self.data.len() as u64
        {
            return Err(protocol());
        }
        let mut bytes = vec![0; len as usize];
        // The journal lock protects this extent until the copy finishes.
        unsafe {
            self.data
                .data()
                .add(at as usize)
                .copy_to_nonoverlapping(bytes.as_mut_ptr(), len as usize);
        }
        Ok(bytes)
    }

    pub fn publish(&self, generation: u64, bytes: &[u8]) -> io::Result<()> {
        let old = self.page.current();
        if generation == 0 || (old != 0 && old.checked_add(1) != Some(generation)) {
            return Err(protocol());
        }
        let bank = self.bank(generation);
        let len = bytes.len() as u64;
        if bank.capacity.load(Ordering::Acquire) < len {
            let at = self.data.len() as u64;
            let cap = len.checked_next_power_of_two().ok_or_else(protocol)?;
            self.data
                .grow(at.checked_add(cap).ok_or_else(protocol)? as usize)?;
            bank.start.store(at, Ordering::Relaxed);
            bank.capacity.store(cap, Ordering::Release);
        }
        let start = bank.start.load(Ordering::Relaxed) as usize;
        if start
            .checked_add(bytes.len())
            .is_none_or(|end| end > self.data.len())
        {
            return Err(protocol());
        }
        // Only the inactive extent is overwritten before publication.
        unsafe {
            self.data
                .data()
                .add(start)
                .copy_from_nonoverlapping(bytes.as_ptr(), bytes.len());
        }
        bank.length.store(len, Ordering::Relaxed);
        self.page.counter().store(generation, Ordering::Release);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn growth_keeps_old_views_and_reuses_inactive_extents() {
        let root = crate::scratch_dir("mount-journal");
        let owner = Namespace::open(&root, "first").unwrap();
        let page = owner.generation().unwrap();
        let group = owner.propagated_group(1, 2).unwrap();
        for i in 0..70 {
            let other = Namespace::open(&root, &format!("peer-{i}")).unwrap();
            other.initialize("root\t/\t/image\n").unwrap();
            assert_eq!(other.propagated_group(1, 2).unwrap(), group);
        }
        assert_ne!(owner.propagated_group(2, 1).unwrap(), group);
        let journal = Journal::lock(&owner).unwrap();
        assert_eq!(page.current(), 0);
        journal.publish(1, b"old").unwrap();
        journal.publish(2, &[1; 40000]).unwrap();
        journal.publish(3, &[2; 60000]).unwrap();
        let size = journal.data.len();
        journal.publish(4, &[3; 50000]).unwrap();
        assert_eq!(journal.data.len(), size);
        assert_eq!(page.current(), 4);
        assert_eq!(journal.read().unwrap(), vec![3; 50000]);
        assert!(journal.publish(4, b"stale").is_err());
        drop(journal);
        drop(page);
        fs::remove_dir_all(root).unwrap();
    }
}
