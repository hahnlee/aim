//! Boot-local arena for live thread tables and argv pages. A reader holds
//! the index lock through its last copy. A writer privately initializes a
//! different extent before publishing it, so exec cannot expose half a table.
use crate::shared_table::{Kind, MemoryStripe, PAGE, Records};
use std::{
    io,
    path::Path,
    sync::atomic::Ordering::{Acquire, Release},
};
type Index = MemoryStripe<28>;
fn index(dir: &Path, create: bool) -> io::Result<Index> {
    Ok(MemoryStripe(Records::open(dir, Kind::ProcIndex, create)?))
}
fn key(b: &[u8; 28]) -> i32 {
    i32::from_le_bytes(b[..4].try_into().unwrap())
}
fn base(b: &[u8; 28]) -> u64 {
    u64::from_le_bytes(b[4..12].try_into().unwrap())
}
fn length(b: &[u8; 28]) -> u64 {
    u64::from_le_bytes(b[12..20].try_into().unwrap())
}
fn capacity(b: &[u8; 28]) -> u64 {
    u64::from_le_bytes(b[20..].try_into().unwrap())
}
fn dead(pid: i32) -> bool {
    match crate::process_namespace::ProcessIdentity::metadata_strict(pid) {
        Ok(info) => info.pbi_status == libc::SZOMB,
        Err(e) => e.raw_os_error() == Some(libc::ESRCH),
    }
}

unsafe extern "C" {
    static mach_task_self_: libc::mach_port_t;
    fn mach_vm_read_overwrite(task: u32, addr: u64, size: u64, dest: u64, count: *mut u64) -> i32;
    fn mach_vm_write(task: u32, addr: u64, data: usize, size: u32) -> i32;
}
pub struct Record {
    owner: Owner,
    entry: [u8; 28],
}
enum Owner {
    Reader(Index),
    Reserved(crate::kernfs::InodeState, u64),
}
impl Record {
    /// Base of the pinned extent, protected by the read lock or a private reservation.
    pub fn address(&self) -> u64 {
        match &self.owner {
            Owner::Reader(index) => index.0.pages().0 as u64 + self.offset(),
            Owner::Reserved(_, address) => *address,
        }
    }
    fn range(&self, offset: u64, len: usize) -> io::Result<u64> {
        if offset
            .checked_add(len as u64)
            .is_none_or(|end| end > self.length())
        {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        Ok(self.address() + offset)
    }
    // Cross-task aliases may change concurrently. Use the kernel VM copy
    // interface instead of constructing Rust references to live guest pages.
    pub fn read(&self, offset: u64, bytes: &mut [u8]) -> io::Result<()> {
        let src = self.range(offset, bytes.len())?;
        let mut n = 0;
        let ret = unsafe {
            mach_vm_read_overwrite(
                mach_task_self_,
                src,
                bytes.len() as u64,
                bytes.as_mut_ptr() as u64,
                &mut n,
            )
        };
        if ret != 0 || n != bytes.len() as u64 {
            return Err(io::Error::from_raw_os_error(libc::EIO));
        }
        Ok(())
    }
    pub fn write(&self, offset: u64, bytes: &[u8]) -> io::Result<()> {
        if bytes.is_empty() {
            return Ok(());
        }
        let dst = self.range(offset, bytes.len())?;
        if unsafe {
            mach_vm_write(
                mach_task_self_,
                dst,
                bytes.as_ptr() as usize,
                bytes.len() as u32,
            )
        } != 0
        {
            return Err(io::Error::from_raw_os_error(libc::EIO));
        }
        Ok(())
    }
    pub fn offset(&self) -> u64 {
        base(&self.entry)
    }
    pub fn length(&self) -> u64 {
        length(&self.entry)
    }
    pub fn open(dir: &Path, pid: i32) -> io::Result<Self> {
        if pid <= 0 {
            return Err(io::ErrorKind::InvalidInput.into());
        }

        let mut index = index(dir, false)?;
        let entry = index
            .find(
                Some(pid),
                None,
                false,
                |b| Ok((key(b) == pid).then_some(*b)),
            )?
            .ok_or(io::ErrorKind::NotFound)?;
        let size = index.0.pages().1.load(Acquire);
        if length(&entry) > capacity(&entry)
            || base(&entry)
                .checked_add(capacity(&entry))
                .is_none_or(|end| end > size)
        {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(Self {
            owner: Owner::Reader(index),
            entry,
        })
    }
    pub fn reserve(dir: &Path, len: u64) -> io::Result<Self> {
        let mut index = index(dir, true)?;
        let cap = len
            .checked_next_multiple_of(PAGE as u64)
            .ok_or(io::ErrorKind::InvalidInput)?;
        let recycled = index.access(None, true, |b| {
            let pid = key(b);
            Ok((capacity(b) == cap
                && (pid == 0 || (pid < 0 && pid.checked_neg().is_some_and(dead))))
            .then_some(*b))
        })?;
        let mut entry = if let Some(b) = recycled {
            // Clear all formerly mapped bytes before a different process can see them.
            let end = base(&b)
                .checked_add(cap)
                .ok_or(io::ErrorKind::InvalidData)?;
            if end > index.0.pages().1.load(Acquire) {
                return Err(io::ErrorKind::InvalidData.into());
            }
            b
        } else {
            let at = index.0.pages().1.load(Acquire);
            let end = at
                .checked_add(cap)
                .filter(|n| *n <= index.0.pages_capacity())
                .ok_or_else(|| io::Error::from_raw_os_error(libc::ENOSPC))?;
            index.0.pages().1.store(end, Release);
            let mut b = [0; 28];
            b[4..12].copy_from_slice(&at.to_le_bytes());
            b[20..].copy_from_slice(&cap.to_le_bytes());
            b
        };
        entry[..4].copy_from_slice(&(std::process::id() as i32).to_le_bytes());
        entry[12..20].copy_from_slice(&len.to_le_bytes());
        // The slot is retired or newly allocated. No reader can reach it
        // until publication. Keep its mapping alive without holding up other
        // processes during zeroing, stack remapping and thread publication.
        let address = index.0.pages().0 as u64 + base(&entry);
        let pin = index.0.pin();
        drop(index);
        if recycled.is_some() {
            unsafe { (address as *mut u8).write_bytes(0, cap as usize) };
        }
        Ok(Self {
            owner: Owner::Reserved(pin, address),
            entry,
        })
    }
    pub fn publish(self) -> io::Result<()> {
        let pid = key(&self.entry);
        let Owner::Reserved(pin, _) = self.owner else {
            return Err(io::ErrorKind::InvalidInput.into());
        };
        if pid != std::process::id() as i32 {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let mut index = MemoryStripe(pin.process_index()?);
        if let Some(mut old) = index.find(Some(pid), Some(&self.entry), false, |b| {
            Ok((key(b) == pid).then_some(*b))
        })? {
            old[..4].fill(0);
            index.access::<()>(Some(&old), false, |_| Ok(None))?;
        }
        Ok(())
    }
}

/// A process retiring itself can still have live mappings until Darwin
/// tears it down. A negative key postpones reuse until exit is confirmed.
pub fn retire(dir: &Path, pid: i32) -> io::Result<()> {
    if pid <= 0 {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let mut index = match index(dir, false) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        other => other?,
    };
    let Some(mut entry) =
        index.find(
            Some(pid),
            None,
            false,
            |b| Ok((key(b) == pid).then_some(*b)),
        )?
    else {
        return Ok(());
    };
    let next = if pid == std::process::id() as i32 {
        -pid
    } else if dead(pid) {
        0
    } else {
        return Ok(());
    };
    entry[..4].copy_from_slice(&next.to_le_bytes());
    index.find(Some(pid), Some(&entry), false, |b| {
        Ok((key(b) == pid).then_some(()))
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replacing_an_image_keeps_the_active_extent_until_publication() {
        let dir = crate::scratch_dir("process-pages");
        let pid = std::process::id() as i32;
        let len = PAGE as u64;
        let first = Record::reserve(&dir, len).unwrap();
        first.write(0, b"old").unwrap();
        let at = first.offset();
        first.publish().unwrap();
        let next = Record::reserve(&dir, len).unwrap();
        assert_ne!(at, next.offset());
        next.write(0, b"new").unwrap();
        let mut old = [0; 3];
        Record::open(&dir, pid).unwrap().read(0, &mut old).unwrap();
        assert_eq!(&old, b"old");
        next.publish().unwrap();
        let read = Record::open(&dir, pid).unwrap();
        let mut buf = [0; 3];
        read.read(0, &mut buf).unwrap();
        assert_eq!(&buf, b"new");
        drop(read);
        let recycled = Record::reserve(&dir, len).unwrap();
        assert_eq!(recycled.offset(), at);
        recycled.read(0, &mut buf).unwrap();
        assert_eq!(buf, [0; 3]);
        recycled.publish().unwrap();
        retire(&dir, pid).unwrap();
        assert!(Record::open(&dir, pid).is_err());
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
