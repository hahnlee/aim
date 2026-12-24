//! Socket inode allocation shared by native init and the Linux syscall owner.
use crate::shared_table::{Kind, MemoryStripe, Records};
use crate::socket_state::{Slot, SocketState};
use std::{io, os::fd::RawFd, path::Path, sync::atomic::Ordering::Relaxed};

mod others;
mod sweep;
pub use others::{connected_to, file, find, full, holders, queued};
pub(crate) use sweep::Sweep;

/// sizeof(struct socket_fdinfo).
const INFO: usize = 792;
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
    let mut bytes = [0u8; INFO];
    let size = unsafe {
        libc::proc_pidfdinfo(
            libc::getpid(),
            fd,
            3,
            bytes.as_mut_ptr().cast(),
            INFO as i32,
        )
    };
    if size < 0 {
        return Err(io::Error::last_os_error());
    }
    if size != INFO as i32 {
        return Err(io::Error::from_raw_os_error(libc::EIO));
    }
    let cookie = cookie(&bytes);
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
/// Nanoseconds, for every process.
fn now() -> u64 {
    // SAFETY: an all-zero timespec is valid.
    let mut now: libc::timespec = unsafe { std::mem::zeroed() };
    // SAFETY: the clock into a local.
    unsafe { libc::clock_gettime(libc::CLOCK_UPTIME_RAW, &mut now) };
    now.tv_sec as u64 * 1_000_000_000 + now.tv_nsec as u64
}
/// `soi_so`.
fn cookie(info: &[u8; INFO]) -> u64 {
    u64::from_ne_bytes(info[160..168].try_into().unwrap())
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
fn encode(receipt: Receipt, record: Record) -> [u8; 60] {
    let mut bytes = [0; 60];
    bytes[..8].copy_from_slice(b"SOCKIN02");
    bytes[8..48].copy_from_slice(&receipt.to_bytes());
    bytes[48..52].copy_from_slice(&record.uid.to_le_bytes());
    bytes[52..56].copy_from_slice(&record.gid.to_le_bytes());
    bytes[56..].copy_from_slice(&record.mode.to_le_bytes());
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
const BLOCK: usize = 252;
const PAYLOAD: usize = BLOCK - 56;
pub(crate) const LIMIT: usize = MemoryStripe::<BLOCK>::LIMIT;

/// Each receipt selects one allocation, even when Darwin reuses a socket address.
pub struct Table {
    stripe: MemoryStripe<BLOCK>,
    receipt: Receipt,
}
impl Table {
    /// Records a new socket, an INET one with its cgroups, and the state it
    /// starts with, if known.
    pub fn allocate(
        dir: &Path,
        receipt: Receipt,
        record: Record,
        groups: Option<&str>,
        state: Option<&SocketState>,
    ) -> io::Result<Slot> {
        let mut table = Self::lock(dir, receipt)?;
        table.write(record)?;
        if let Some(groups) = groups
            && let Err(error) = table.publish_groups(groups)
        {
            table.remove()?;
            return Err(error);
        }
        let slot = table.slot()?;
        if let Some(state) = state {
            slot.fill(state);
        }
        drop(table);
        let slot = slot.hold();
        // The socket is allocated even if the others' records stay.
        if sweep::due(&slot)
            && let Err(error) = sweep::sweep(dir)
        {
            eprintln!("socket inode sweep failed: {error}");
        }
        Ok(slot)
    }
    /// When the record was last written.
    fn written(bytes: &[u8; BLOCK]) -> u64 {
        u64::from_le_bytes(bytes[60..68].try_into().unwrap())
    }
    pub fn lock(dir: &Path, receipt: Receipt) -> io::Result<Self> {
        let records = match Records::open(dir, Kind::Sockets, true) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                std::fs::create_dir_all(dir)?;
                Records::open(dir, Kind::Sockets, true)?
            }
            result => result?,
        };
        Ok(Self {
            stripe: MemoryStripe(records),
            receipt,
        })
    }
    pub fn read(&mut self) -> io::Result<Option<Record>> {
        self.access(None, false)
    }
    pub fn write(&mut self, record: Record) -> io::Result<()> {
        if record.mode & !0o7777 != 0 {
            return Err(io::Error::from_raw_os_error(libc::EINVAL));
        }
        if self.access(Some(record), false)?.is_none() {
            let tag = self.receipt.generation[..4].try_into().unwrap();
            self.slot()?.clear(u32::from_ne_bytes(tag));
        }
        Ok(())
    }
    /// The Linux state of the recorded socket, which this process holds: it
    /// is `state` if no holder has filled it yet.
    pub fn state(&mut self, state: &SocketState) -> io::Result<Slot> {
        let slot = self.slot()?;
        slot.suspect.store(false, Relaxed);
        slot.fill(state);
        Ok(slot.hold())
    }
    fn slot(&mut self) -> io::Result<Slot> {
        let key = self.receipt.to_bytes();
        let position = self
            .stripe
            .position(|b| Ok(b[8..48] == key && &b[..8] != b"SOCKCG01"))?;
        Slot::of(
            self.stripe.0.pin(),
            position.ok_or_else(|| io::Error::from_raw_os_error(libc::ENOENT))?,
        )
    }
    /// Immutable INET cgroup ancestry. Publish block zero last so a failed
    /// allocation cannot expose an incomplete list to a receiving process.
    pub fn publish_groups(&mut self, groups: &str) -> io::Result<()> {
        let len =
            u32::try_from(groups.len()).map_err(|_| io::Error::from_raw_os_error(libc::EFBIG))?;
        let key = self.receipt.to_bytes();
        if groups.len() > PAYLOAD
            && self
                .stripe
                .access(None, false, |b| {
                    Ok((&b[..8] == b"SOCKCG01" && b[8..48] == key).then_some(()))
                })?
                .is_some()
        {
            return Err(io::Error::from_raw_os_error(libc::EEXIST));
        }
        for index in (0..groups.len().div_ceil(PAYLOAD).max(1)).rev() {
            let mut b = [0; BLOCK];
            b[..8].copy_from_slice(b"SOCKCG01");
            b[8..48].copy_from_slice(&key);
            b[48..52].copy_from_slice(&(index as u32).to_le_bytes());
            b[52..56].copy_from_slice(&len.to_le_bytes());
            let part = &groups.as_bytes()[index * PAYLOAD..];
            let n = part.len().min(PAYLOAD);
            b[56..56 + n].copy_from_slice(&part[..n]);
            self.stripe.access::<()>(Some(&b), false, |old| {
                if old[..52] == b[..52] {
                    return Err(io::Error::from_raw_os_error(libc::EEXIST));
                }
                Ok(None)
            })?;
        }
        Ok(())
    }
    pub fn groups(&mut self) -> io::Result<String> {
        let key = self.receipt.to_bytes();
        let mut bytes = Vec::new();
        let mut length = None;
        loop {
            let index = (bytes.len() / PAYLOAD) as u32;
            let block = self
                .stripe
                .access(None, false, |b| {
                    Ok((&b[..8] == b"SOCKCG01"
                        && b[8..48] == key
                        && b[48..52] == index.to_le_bytes())
                    .then(|| *b))
                })?
                .ok_or_else(|| {
                    io::Error::from_raw_os_error(if index == 0 { libc::ENOENT } else { libc::EIO })
                })?;
            let len = u32::from_le_bytes(block[52..56].try_into().unwrap()) as usize;
            if *length.get_or_insert(len) != len {
                return Err(io::Error::from_raw_os_error(libc::EIO));
            }
            bytes.extend_from_slice(&block[56..56 + (len - bytes.len()).min(PAYLOAD)]);
            if bytes.len() == len {
                return String::from_utf8(bytes)
                    .map_err(|_| io::Error::from_raw_os_error(libc::EIO));
            }
        }
    }
    pub fn remove(&mut self) -> io::Result<()> {
        let key = self.receipt.to_bytes();
        while self
            .stripe
            .access(None, true, |b| {
                Ok((&b[..8] == b"SOCKCG01" && b[8..48] == key).then_some(()))
            })?
            .is_some()
        {}
        self.access(None, true).map(drop)
    }
    fn access(&mut self, update: Option<Record>, remove: bool) -> io::Result<Option<Record>> {
        let receipt = self.receipt;
        let key = receipt.to_bytes();
        let bytes = update.map(|record| {
            let mut bytes = [0; BLOCK];
            bytes[..60].copy_from_slice(&encode(receipt, record));
            bytes[60..68].copy_from_slice(&now().to_le_bytes());
            bytes
        });
        self.stripe.access(bytes.as_ref(), remove, |bytes| {
            if bytes[8..48] != key || &bytes[..8] == b"SOCKCG01" {
                return Ok(None);
            }
            decode(&bytes[..60], receipt).map(Some)
        })
    }
}
/// Register only at actual allocation, with its Linux filesystem identity.
/// Binding a pathname with another owner does not change this sockfs inode.
pub fn allocated(runtime: &Path, fd: RawFd, fsuid: u32, fsgid: u32) -> io::Result<Receipt> {
    let receipt = Receipt::mint(fd)?;
    let record = Record {
        uid: fsuid,
        gid: fsgid,
        mode: 0o777,
    };
    Table::allocate(runtime, receipt, record, None, None)?;
    Ok(receipt)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::fd::AsRawFd;
    use std::sync::atomic::{AtomicU64, Ordering};
    #[test]
    fn shared_stripe_grows_and_ignores_uncommitted_copy() {
        let root = std::env::temp_dir().join(format!("aim-socket-growth-{}", std::process::id()));
        std::fs::create_dir(&root).unwrap();
        let (socket, _peer) = std::os::unix::net::UnixStream::pair().unwrap();
        let mut receipt = Receipt::mint(socket.as_raw_fd()).unwrap();
        for n in 0..=128u8 {
            receipt.generation[0] = n;
            Table::lock(&root, receipt)
                .unwrap()
                .write(Record {
                    uid: n.into(),
                    gid: 1,
                    mode: 0o600,
                })
                .unwrap();
        }
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), 0);
        receipt.generation[0] = 0;
        let mut table = Table::lock(&root, receipt).unwrap();
        // Simulate death after partially filling the inactive copy.
        table.stripe.corrupt_inactive(0);
        drop(table);
        let mut table = Table::lock(&root, receipt).unwrap();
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
            receipt.generation[0] = n;
            let record = Table::lock(&root, receipt)
                .unwrap()
                .read()
                .unwrap()
                .unwrap();
            assert_eq!(record.uid, if n == 0 { 999 } else { n.into() });
        }
        receipt.generation[0] = 0;
        let mut first = Table::lock(&root, receipt).unwrap();
        let groups = "group/한글\n".repeat(90);
        first.publish_groups(&groups).unwrap();
        assert_eq!(first.groups().unwrap(), groups);
        assert_eq!(
            first.publish_groups(&groups).unwrap_err().kind(),
            io::ErrorKind::AlreadyExists
        );
        assert_eq!(first.read().unwrap().unwrap().uid, 999);
        first.remove().unwrap();
        assert_eq!(first.groups().unwrap_err().kind(), io::ErrorKind::NotFound);
        assert!(first.read().unwrap().is_none());
        drop(first);
        receipt.generation[0] = 128;
        assert_eq!(
            Table::lock(&root, receipt)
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
            let mut table = Table::lock(&root, receipt).unwrap();
            table
                .write(Record {
                    uid: 123,
                    gid: 2,
                    mode: 0o600,
                })
                .unwrap();
            assert_eq!(table.stripe.0.len(), 5 * crate::shared_table::PAGE);
            table.remove().unwrap();
        }
        std::fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn actual_allocation_receipt_records_do_not_retain_socket_or_accept_foreign_generation() {
        // Close-on-exec: a child of another test would keep the source open.
        let (source, peer) = std::os::unix::net::UnixStream::pair().unwrap();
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
        let dir = root.clone();
        let mut collision = receipt;
        collision.generation[15] ^= 1;
        let mut table = Table::lock(&dir, collision).unwrap();
        assert!(table.read().unwrap().is_none());
        table
            .write(Record {
                uid: 42,
                gid: 43,
                mode: 0o600,
            })
            .unwrap();
        drop(table);
        let record = Table::lock(&dir, receipt).unwrap().read().unwrap().unwrap();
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
