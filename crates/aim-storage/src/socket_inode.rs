//! Socket inode allocation shared by native init and the Linux syscall owner.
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
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Identity {
    pub inode: u64,
    pub cookie: u64,
}
pub fn identity(fd: RawFd) -> io::Result<Identity> {
    socket_info(fd).map(|(identity, _)| identity)
}
/// Call under descriptor lifecycle exclusion before withdrawing the last fd.
pub fn sole_reference(fd: RawFd, receipt: Receipt) -> bool {
    socket_info(fd).is_ok_and(|(identity, shared)| identity == receipt.identity && !shared)
}
fn socket_info(fd: RawFd) -> io::Result<(Identity, bool)> {
    let mut bytes = [0u8; 792];
    let size =
        unsafe { libc::proc_pidfdinfo(libc::getpid(), fd, 3, bytes.as_mut_ptr().cast(), 792) };
    if size < 0 {
        return Err(io::Error::last_os_error());
    }
    if size != 792 {
        return Err(io::Error::from_raw_os_error(libc::EIO));
    }
    let cookie = u64::from_ne_bytes(bytes[160..168].try_into().unwrap());
    if cookie == 0 {
        return Err(io::Error::from_raw_os_error(libc::EIO));
    }
    // proc_fileinfo.fi_status in Darwin's socket_fdinfo.
    const PROC_FP_SHARED: u32 = 1;
    let shared = u32::from_ne_bytes(bytes[4..8].try_into().unwrap()) & PROC_FP_SHARED != 0;
    Ok((
        Identity {
            inode: cookie.wrapping_mul(0x9e3779b97f4a7c15).rotate_left(23),
            cookie,
        },
        shared,
    ))
}
/// A trusted allocation receipt travels with the actual socket capability.
/// The opaque Darwin address cookie alone is never an adoption credential.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Receipt {
    pub identity: Identity,
    pub generation: [u8; 16],
}
impl Receipt {
    pub fn mint(fd: RawFd) -> io::Result<Self> {
        let identity = identity(fd)?;
        let mut generation = [0u8; 16];
        loop {
            unsafe {
                libc::arc4random_buf(generation.as_mut_ptr().cast(), generation.len());
            }
            if generation != [0; 16] {
                break;
            }
        }
        Ok(Self {
            identity,
            generation,
        })
    }
    pub fn name(self) -> String {
        self.generation
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect()
    }
    pub fn validate(self, fd: RawFd) -> io::Result<()> {
        if identity(fd)? != self.identity {
            return Err(io::Error::from_raw_os_error(libc::EINVAL));
        }
        Ok(())
    }
    pub fn to_bytes(self) -> [u8; 40] {
        let mut bytes = [0; 40];
        bytes[..8].copy_from_slice(b"SOCKRC02");
        bytes[8..24].copy_from_slice(&self.generation);
        bytes[24..32].copy_from_slice(&self.identity.cookie.to_le_bytes());
        bytes[32..40].copy_from_slice(&self.identity.inode.to_le_bytes());
        bytes
    }
    pub fn from_bytes(bytes: &[u8]) -> io::Result<Self> {
        if bytes.len() != 40 || &bytes[..8] != b"SOCKRC02" {
            return Err(io::Error::from_raw_os_error(libc::EINVAL));
        }
        let generation = bytes[8..24].try_into().unwrap();
        let cookie = u64::from_le_bytes(bytes[24..32].try_into().unwrap());
        let inode = u64::from_le_bytes(bytes[32..40].try_into().unwrap());
        if generation == [0; 16]
            || cookie == 0
            || inode != cookie.wrapping_mul(0x9e3779b97f4a7c15).rotate_left(23)
        {
            return Err(io::Error::from_raw_os_error(libc::EINVAL));
        }
        Ok(Self {
            identity: Identity { inode, cookie },
            generation,
        })
    }
}
#[derive(Clone, Copy)]
pub struct Record {
    pub uid: u32,
    pub gid: u32,
    pub mode: u32,
}
fn encode(receipt: Receipt, record: Record) -> Vec<u8> {
    let mut bytes = b"SOCKIN02".to_vec();
    bytes.extend(receipt.to_bytes());
    bytes.extend(record.uid.to_le_bytes());
    bytes.extend(record.gid.to_le_bytes());
    bytes.extend(record.mode.to_le_bytes());
    bytes
}
fn decode(bytes: &[u8], receipt: Receipt) -> io::Result<Record> {
    if bytes.len() != 60
        || &bytes[..8] != b"SOCKIN02"
        || Receipt::from_bytes(&bytes[8..48])? != receipt
    {
        return Err(io::Error::from_raw_os_error(libc::EIO));
    }
    let mode = u32::from_le_bytes(bytes[56..60].try_into().unwrap());
    if mode & !0o7777 != 0 {
        return Err(io::Error::from_raw_os_error(libc::EIO));
    }
    Ok(Record {
        uid: u32::from_le_bytes(bytes[48..52].try_into().unwrap()),
        gid: u32::from_le_bytes(bytes[52..56].try_into().unwrap()),
        mode,
    })
}
/// A runtime owns 256 growable shared mappings. Hold one stripe at a time.
/// flock releases on process death. The active word commits a complete copy
/// so an interrupted writer never exposes a partially updated owner.
pub struct Table<H: AsRawFd> {
    file: H,
    receipt: Receipt,
}
impl<H: AsRawFd> AsRawFd for Table<H> {
    fn as_raw_fd(&self) -> RawFd {
        self.file.as_raw_fd()
    }
}
impl<H: AsRawFd> Drop for Table<H> {
    fn drop(&mut self) {
        unsafe {
            libc::flock(self.as_raw_fd(), libc::LOCK_UN);
        }
    }
}
const PAGE: usize = 16384;
#[repr(C)]
struct Slot {
    active: AtomicU64,
    copies: [[u8; 60]; 2],
}
impl Slot {
    fn publish(&mut self, receipt: Receipt, record: Record, next: usize) {
        self.copies[next].copy_from_slice(&encode(receipt, record));
        self.active.store(next as u64 + 1, Ordering::Release);
    }
}
const _: () = assert!(size_of::<Slot>() == 128);

struct Mapping(*mut libc::c_void, usize);
impl Drop for Mapping {
    fn drop(&mut self) {
        unsafe {
            libc::munmap(self.0, self.1);
        }
    }
}
impl<H: AsRawFd> Table<H> {
    pub fn lock(dir: &Path, receipt: Receipt, wrap: impl FnOnce(File) -> H) -> io::Result<Self> {
        std::fs::create_dir_all(dir)?;
        let file = wrap(
            OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW)
                .mode(0o600)
                .open(dir.join(format!("{:02x}.map", receipt.generation[0])))?,
        );
        loop {
            if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } == 0 {
                return Ok(Self { file, receipt });
            }
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::Interrupted {
                return Err(error);
            }
        }
    }
    pub fn read(&mut self) -> io::Result<Option<Record>> {
        self.access(None, false)
    }
    pub fn write(&mut self, record: Record) -> io::Result<()> {
        if record.mode & !0o7777 != 0 {
            return Err(io::Error::from_raw_os_error(libc::EINVAL));
        }
        self.access(Some(record), false).map(drop)
    }
    pub fn remove(&mut self) -> io::Result<()> {
        self.access(None, true).map(drop)
    }
    fn access(&mut self, update: Option<Record>, remove: bool) -> io::Result<Option<Record>> {
        let fd = self.as_raw_fd();
        let mut stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstat(fd, &mut stat) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let mut len = stat.st_size as usize;
        if len % PAGE != 0 {
            return Err(io::Error::from_raw_os_error(libc::EIO));
        }
        let key = self.receipt.to_bytes();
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
                std::slice::from_raw_parts_mut(ptr.cast::<Slot>(), size / size_of::<Slot>())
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
                        if bytes[8..48] != key {
                            continue;
                        }
                        let old = decode(bytes, self.receipt)?;
                        if remove {
                            slot.active.store(RETIRED, Ordering::Release);
                            return Ok(Some(old));
                        }
                        if let Some(record) = update {
                            slot.publish(self.receipt, record, if active == 1 { 1 } else { 0 });
                        }
                        return Ok(Some(old));
                    }
                    _ => return Err(io::Error::from_raw_os_error(libc::EIO)),
                }
            }
            if let Some(slot) = free {
                if let Some(record) = update {
                    slot.publish(self.receipt, record, 0);
                }
                return Ok(None);
            }
            start = len;
        }
    }
}
/// Register only at actual allocation, with its Linux filesystem identity.
/// Binding a pathname with another owner does not change this sockfs inode.
pub fn allocated(runtime: &Path, fd: RawFd, fsuid: u32, fsgid: u32) -> io::Result<Receipt> {
    let receipt = Receipt::mint(fd)?;
    let dir = runtime.join("socket-inodes");
    Table::lock(&dir, receipt, |f| f)?.write(Record {
        uid: fsuid,
        gid: fsgid,
        mode: 0o777,
    })?;
    Ok(receipt)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::fd::{FromRawFd, OwnedFd};
    #[test]
    fn shared_stripe_grows_and_ignores_uncommitted_copy() {
        use std::os::unix::fs::FileExt;
        let root = std::env::temp_dir().join(format!("aim-socket-growth-{}", std::process::id()));
        std::fs::create_dir(&root).unwrap();
        let (socket, _peer) = std::os::unix::net::UnixStream::pair().unwrap();
        let mut receipt = Receipt::mint(socket.as_raw_fd()).unwrap();
        receipt.generation[0] = 1;
        for n in 0..=128u8 {
            receipt.generation[1] = n;
            Table::lock(&root, receipt, |f| f)
                .unwrap()
                .write(Record {
                    uid: n.into(),
                    gid: 1,
                    mode: 0o600,
                })
                .unwrap();
        }
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), 1);
        receipt.generation[1] = 0;
        let mut table = Table::lock(&root, receipt, |f| f).unwrap();
        // Simulate death after partially filling the inactive copy.
        table.file.write_all_at(&[0xff; 32], 68).unwrap();
        drop(table);
        let mut table = Table::lock(&root, receipt, |f| f).unwrap();
        assert_eq!(table.read().unwrap().unwrap().uid, 0);
        table
            .write(Record {
                uid: 999,
                gid: 2,
                mode: 0o640,
            })
            .unwrap();
        drop(table);
        for n in 0..=128u8 {
            receipt.generation[1] = n;
            let record = Table::lock(&root, receipt, |f| f)
                .unwrap()
                .read()
                .unwrap()
                .unwrap();
            assert_eq!(record.uid, if n == 0 { 999 } else { n.into() });
        }
        receipt.generation[1] = 0;
        let mut first = Table::lock(&root, receipt, |f| f).unwrap();
        first.remove().unwrap();
        assert!(first.read().unwrap().is_none());
        drop(first);
        receipt.generation[1] = 128;
        assert_eq!(
            Table::lock(&root, receipt, |f| f)
                .unwrap()
                .read()
                .unwrap()
                .unwrap()
                .uid,
            128
        );
        receipt.generation[3] ^= 1;
        for n in 129..=512u16 {
            receipt.generation[1..3].copy_from_slice(&n.to_le_bytes());
            let mut table = Table::lock(&root, receipt, |f| f).unwrap();
            table
                .write(Record {
                    uid: 123,
                    gid: 2,
                    mode: 0o600,
                })
                .unwrap();
            assert_eq!(table.file.metadata().unwrap().len(), 2 * PAGE as u64);
            table.remove().unwrap();
        }
        std::fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn actual_allocation_receipt_records_do_not_retain_socket_or_accept_foreign_generation() {
        let mut sockets = [0; 2];
        assert_eq!(
            unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_STREAM, 0, sockets.as_mut_ptr()) },
            0
        );
        let source = unsafe { OwnedFd::from_raw_fd(sockets[0]) };
        let peer = unsafe { OwnedFd::from_raw_fd(sockets[1]) };
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!(
            "aim-socket-receipt-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&root).unwrap();
        let receipt = allocated(
            &root,
            source.as_raw_fd(),
            unsafe { libc::getuid() },
            unsafe { libc::getgid() },
        )
        .unwrap();
        assert_eq!(Receipt::from_bytes(&receipt.to_bytes()).unwrap(), receipt);
        receipt.validate(source.as_raw_fd()).unwrap();
        assert!(receipt.validate(peer.as_raw_fd()).is_err());
        let dir = root.join("socket-inodes");
        let mut collision = receipt;
        collision.generation[15] ^= 1;
        let mut table = Table::lock(&dir, collision, |f| f).unwrap();
        assert!(table.read().unwrap().is_none());
        table
            .write(Record {
                uid: 42,
                gid: 43,
                mode: 0o600,
            })
            .unwrap();
        drop(table);
        let record = Table::lock(&dir, receipt, |f| f)
            .unwrap()
            .read()
            .unwrap()
            .unwrap();
        let bytes = encode(receipt, record);
        assert_eq!(record.uid, unsafe { libc::getuid() });
        let other = Receipt::mint(peer.as_raw_fd()).unwrap();
        assert_ne!(receipt.generation, other.generation);
        assert!(decode(&bytes, other).is_err());
        let mut invalid = receipt.to_bytes();
        invalid[8..24].fill(0);
        assert!(Receipt::from_bytes(&invalid).is_err());
        assert!(decode(&[0; 36], receipt).is_err());
        drop(source);
        let mut ready = libc::pollfd {
            fd: peer.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        assert_eq!(unsafe { libc::poll(&mut ready, 1, 1000) }, 1);
        let mut byte = 0u8;
        assert_eq!(
            unsafe { libc::read(peer.as_raw_fd(), (&mut byte as *mut u8).cast(), 1) },
            0,
            "allocation metadata must not retain the socket and suppress EOF"
        );
        drop(peer);
        std::fs::remove_dir_all(root).unwrap();
    }
}
