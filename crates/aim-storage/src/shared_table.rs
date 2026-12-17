//! Growable file-backed shared records with atomic double-buffered publication.
use std::{
    fs::{File, OpenOptions},
    io,
    os::{
        fd::{AsRawFd, RawFd},
        unix::fs::OpenOptionsExt,
    },
    path::Path,
    sync::atomic::{AtomicU64, Ordering},
};
/// A stripe owns one exclusive lock. Each namespace must use a single
/// slot layout, and writers must open independent file descriptions.
pub(crate) struct Stripe<H: AsRawFd, const N: usize> {
    pub(crate) file: H,
}
impl<H: AsRawFd, const N: usize> AsRawFd for Stripe<H, N> {
    fn as_raw_fd(&self) -> RawFd {
        self.file.as_raw_fd()
    }
}
impl<H: AsRawFd, const N: usize> Drop for Stripe<H, N> {
    fn drop(&mut self) {
        unsafe {
            libc::flock(self.as_raw_fd(), libc::LOCK_UN);
        }
    }
}
pub(crate) const PAGE: usize = 16384;
#[repr(C)]
struct Slot<const N: usize> {
    active: AtomicU64,
    copies: [[u8; N]; 2],
}
impl<const N: usize> Slot<N> {
    fn publish(&mut self, record: &[u8; N], next: usize) {
        self.copies[next].copy_from_slice(record);
        self.active.store(next as u64 + 1, Ordering::Release);
    }
}

struct Mapping(*mut libc::c_void, usize);
impl Drop for Mapping {
    fn drop(&mut self) {
        unsafe {
            libc::munmap(self.0, self.1);
        }
    }
}
impl<H: AsRawFd, const N: usize> Stripe<H, N> {
    pub fn lock(dir: &Path, index: u8, wrap: impl FnOnce(File) -> H) -> io::Result<Self> {
        std::fs::create_dir_all(dir)?;
        let file = wrap(
            OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW)
                .mode(0o600)
                .open(dir.join(format!("{:02x}.map", index)))?,
        );
        Self::from_file(file)
    }
    pub(crate) fn from_file(file: H) -> io::Result<Self> {
        loop {
            if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } == 0 {
                return Ok(Self { file });
            }
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::Interrupted {
                return Err(error);
            }
        }
    }
    /// The decoder skips unrelated keys and validates a match before mutation.
    pub(crate) fn access<T>(
        &mut self,
        update: Option<&[u8; N]>,
        remove: bool,
        mut decode: impl FnMut(&[u8; N]) -> io::Result<Option<T>>,
    ) -> io::Result<Option<T>> {
        const {
            assert!(N > 0 && PAGE % size_of::<Slot<N>>() == 0);
        }

        let fd = self.as_raw_fd();
        let mut stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstat(fd, &mut stat) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let mut len = stat.st_size as usize;
        if len % PAGE != 0 {
            return Err(io::Error::from_raw_os_error(libc::EIO));
        }

        let mut start = 0;
        loop {
            if start == len {
                if update.is_none() {
                    return Ok(None);
                }
                len = len
                    .checked_add(PAGE)
                    .filter(|n| *n <= isize::MAX as usize)
                    .ok_or_else(|| io::Error::from_raw_os_error(libc::EFBIG))?;
                if unsafe { libc::ftruncate(fd, len as i64) } != 0 {
                    return Err(io::Error::last_os_error());
                }
            }
            let size = len - start;
            let ptr = unsafe {
                libc::mmap(
                    std::ptr::null_mut(),
                    size,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_SHARED,
                    fd,
                    start as i64,
                )
            };
            if ptr == libc::MAP_FAILED {
                return Err(io::Error::last_os_error());
            }
            let _mapping = Mapping(ptr, size);
            // Page-aligned, zero-initialized storage. The exclusive file lock
            // covers every mapping and no reference escapes this scope.
            let slots = unsafe {
                std::slice::from_raw_parts_mut(ptr.cast::<Slot<N>>(), size / size_of::<Slot<N>>())
            };
            // A retired slot must not end the search for a later live record.
            const RETIRED: u64 = 3;
            let mut free = None;
            for slot in slots {
                let active = slot.active.load(Ordering::Acquire);
                match active {
                    0 => {
                        free.get_or_insert(slot);
                        break;
                    }
                    RETIRED => {
                        free.get_or_insert(slot);
                        continue;
                    }
                    1 | 2 => {
                        let bytes = &slot.copies[active as usize - 1];
                        let Some(old) = decode(bytes)? else {
                            continue;
                        };
                        if remove {
                            slot.active.store(RETIRED, Ordering::Release);
                            return Ok(Some(old));
                        }
                        if let Some(record) = update {
                            slot.publish(record, if active == 1 { 1 } else { 0 });
                        }
                        return Ok(Some(old));
                    }
                    _ => return Err(io::Error::from_raw_os_error(libc::EIO)),
                }
            }
            if let Some(slot) = free {
                if let Some(record) = update {
                    slot.publish(record, 0);
                }
                return Ok(None);
            }
            start = len;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn exchange(dir: &Path, value: u32) -> Option<u32> {
        Stripe::<File, 4>::lock(dir, 0, |f| f)
            .unwrap()
            .access(Some(&value.to_le_bytes()), false, |bytes| {
                Ok(Some(u32::from_le_bytes(*bytes)))
            })
            .unwrap()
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
    }
}
