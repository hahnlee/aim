//! Boot-local arena for live thread tables and argv pages. A reader holds
//! the index lock until its last positional I/O. A writer initializes a
//! different extent before publishing it, so exec cannot expose half a table.
use crate::private_fd::PrivateFile as File;
use crate::shared_table::{PAGE, Stripe};
use std::{io, os::unix::fs::OpenOptionsExt, path::Path};

type Index = Stripe<File, 28>;
fn file(dir: &Path, name: &str, create: bool) -> io::Result<File> {
    File::allocate(|| {
        std::fs::File::options()
            .read(true)
            .write(true)
            .create(create)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(dir.join(name))
    })
}
fn index(dir: &Path, create: bool) -> io::Result<Index> {
    Index::from_file(file(dir, ".proc-index", create)?)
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

pub struct Record {
    index: Index,
    pub file: File,
    entry: [u8; 28],
}
impl Record {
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
        let file = file(dir, ".proc-pages", false)?;
        let mut index = index(dir, false)?;
        let entry = index
            .access(None, false, |b| Ok((key(b) == pid).then_some(*b)))?
            .ok_or(io::ErrorKind::NotFound)?;
        let size = file.metadata()?.len();
        if length(&entry) > capacity(&entry)
            || base(&entry)
                .checked_add(capacity(&entry))
                .is_none_or(|end| end > size)
        {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(Self { index, file, entry })
    }
    pub fn reserve(dir: &Path, len: u64) -> io::Result<Self> {
        let file = file(dir, ".proc-pages", true)?;
        let mut index = index(dir, true)?;
        let cap = len
            .checked_next_multiple_of(PAGE as u64)
            .ok_or(io::ErrorKind::InvalidInput)?;
        let mut entry = if let Some(b) = index.access(None, true, |b| {
            let pid = key(b);
            Ok((capacity(b) == cap
                && (pid == 0 || (pid < 0 && pid.checked_neg().is_some_and(dead))))
            .then_some(*b))
        })? {
            // Clear all formerly mapped bytes before a different process can see them.
            let end = base(&b)
                .checked_add(cap)
                .ok_or(io::ErrorKind::InvalidData)?;
            if end > file.metadata()?.len() {
                return Err(io::ErrorKind::InvalidData.into());
            }
            use std::os::unix::fs::FileExt;
            let zero = [0u8; PAGE];
            for at in (base(&b)..end).step_by(PAGE) {
                file.write_all_at(&zero, at)?;
            }
            b
        } else {
            let at = file.metadata()?.len();
            file.set_len(at.checked_add(cap).ok_or(io::ErrorKind::InvalidInput)?)?;
            let mut b = [0; 28];
            b[4..12].copy_from_slice(&at.to_le_bytes());
            b[20..].copy_from_slice(&cap.to_le_bytes());
            b
        };
        entry[..4].copy_from_slice(&(std::process::id() as i32).to_le_bytes());
        entry[12..20].copy_from_slice(&len.to_le_bytes());
        Ok(Self { index, file, entry })
    }
    pub fn publish(mut self) -> io::Result<()> {
        let pid = key(&self.entry);
        if let Some(mut old) = self.index.access(Some(&self.entry), false, |b| {
            Ok((key(b) == pid).then_some(*b))
        })? {
            old[..4].fill(0);
            self.index.access::<()>(Some(&old), false, |_| Ok(None))?;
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
    let Some(mut entry) = index.access(None, false, |b| Ok((key(b) == pid).then_some(*b)))? else {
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
    index.access(Some(&entry), false, |b| Ok((key(b) == pid).then_some(())))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::FileExt;

    #[test]
    fn replacing_an_image_keeps_the_active_extent_until_publication() {
        let dir = crate::scratch_dir("process-pages");
        let pid = std::process::id() as i32;
        let len = PAGE as u64;
        let first = Record::reserve(&dir, len).unwrap();
        first.file.write_all_at(b"old", first.offset()).unwrap();
        let at = first.offset();
        first.publish().unwrap();
        let next = Record::reserve(&dir, len).unwrap();
        assert_ne!(at, next.offset());
        next.file.write_all_at(b"new", next.offset()).unwrap();
        next.publish().unwrap();
        let read = Record::open(&dir, pid).unwrap();
        let mut buf = [0; 3];
        read.file.read_exact_at(&mut buf, read.offset()).unwrap();
        assert_eq!(&buf, b"new");
        drop(read);
        let recycled = Record::reserve(&dir, len).unwrap();
        assert_eq!(recycled.offset(), at);
        recycled.file.read_exact_at(&mut buf, at).unwrap();
        assert_eq!(buf, [0; 3]);
        recycled.publish().unwrap();
        retire(&dir, pid).unwrap();
        assert!(Record::open(&dir, pid).is_err());
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 2);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
