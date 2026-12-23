//! Cross-process inode admission and open-description writer leases.
//! Admission is always acquired before the writer lock. Only final descriptor
//! close releases a lease: explicitly unlocking would revoke surviving aliases.
//!
//! Runtime claims use owner-issued pipes. Standalone stores use one carrier file per device. Bit 62 separates denials from writers;
//! the low 62 bits select the inode. Darwin owns the locks across dup, fork and SCM_RIGHTS.
//! Only transferable writers carry their slot in the file position.
//! A hash collision shares exclusion for two identities (2^-62 per pair).
use crate::private_fd::PrivateFd;
use crate::verity_control::{Operation, OwnerConfig};
use std::{
    fs::{self, File, OpenOptions},
    io,
    os::{
        fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd},
        unix::ffi::OsStrExt,
    },
    path::{Path, PathBuf},
    sync::{Arc, Mutex, OnceLock},
};
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Identity {
    pub dev: u64,
    pub ino: u64,
    pub generation: u32,
    pub birth_seconds: i64,
    pub birth_nanoseconds: i64,
}
impl Identity {
    pub fn from_fd(fd: BorrowedFd<'_>) -> io::Result<Self> {
        let mut stat: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstat(fd.as_raw_fd(), &mut stat) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self::from_stat(&stat))
    }
    pub fn from_stat(stat: &libc::stat) -> Self {
        Self {
            dev: stat.st_dev as u32 as u64,
            ino: stat.st_ino,
            generation: stat.st_gen,
            birth_seconds: stat.st_birthtime,
            birth_nanoseconds: stat.st_birthtime_nsec,
        }
    }
    /// The lock byte of this identity in its device's lock files: the
    /// first 62 bits of a SHA-256 of all but the device.
    fn slot(self) -> i64 {
        use sha2::Digest;
        let digest = sha2::Sha256::digest(&self.to_bytes()[8..]);
        (u64::from_le_bytes(digest[..8].try_into().unwrap()) >> 2) as i64
    }
    pub fn name(self) -> String {
        format!(
            "{:x}-{:x}-{:x}-{:x}-{:x}",
            self.dev, self.ino, self.generation, self.birth_seconds, self.birth_nanoseconds
        )
    }
    pub fn to_bytes(self) -> [u8; 36] {
        let mut bytes = [0; 36];
        bytes[..8].copy_from_slice(&self.dev.to_le_bytes());
        bytes[8..16].copy_from_slice(&self.ino.to_le_bytes());
        bytes[16..20].copy_from_slice(&self.generation.to_le_bytes());
        bytes[20..28].copy_from_slice(&self.birth_seconds.to_le_bytes());
        bytes[28..36].copy_from_slice(&self.birth_nanoseconds.to_le_bytes());
        bytes
    }
    pub fn from_bytes(bytes: &[u8]) -> io::Result<Self> {
        if bytes.len() != 36 {
            return Err(io::Error::from_raw_os_error(libc::EINVAL));
        }
        let identity = Self {
            dev: u64::from_le_bytes(bytes[..8].try_into().unwrap()),
            ino: u64::from_le_bytes(bytes[8..16].try_into().unwrap()),
            generation: u32::from_le_bytes(bytes[16..20].try_into().unwrap()),
            birth_seconds: i64::from_le_bytes(bytes[20..28].try_into().unwrap()),
            birth_nanoseconds: i64::from_le_bytes(bytes[28..36].try_into().unwrap()),
        };
        if identity.dev > u32::MAX as u64
            || !(0..1_000_000_000).contains(&identity.birth_nanoseconds)
        {
            return Err(io::Error::from_raw_os_error(libc::EINVAL));
        }
        Ok(identity)
    }
}
struct Inner {
    source: PrivateFd,
    directory: Arc<LeaseDirectory>,
    identity: Identity,
    slot: i64,
}
#[derive(Clone)]
pub struct Inode(Arc<Inner>);
/// A lease directory, opened once per process and shared by its inode
/// handles while the path still names it.
struct LeaseDirectory {
    /// As the caller names it.
    given: PathBuf,
    owner: OnceLock<OwnerConfig>,
    state: OnceLock<crate::kernfs::InodeState>,
    /// Canonical.
    path: PathBuf,
    descriptor: PrivateFd,
    node: (libc::dev_t, libc::ino_t),
}
static DIRECTORIES: Mutex<Vec<Arc<LeaseDirectory>>> = Mutex::new(Vec::new());
pub struct Admission {
    inode: Inode,
    _metadata: crate::kernfs::LeaseLock,
}
pub struct WriterLease {
    inode: Inode,
    descriptor: PrivateFd,
}
pub struct ExclusiveLease {
    inode: Inode,
    descriptor: PrivateFd,
}
pub type EnableSlot = crate::kernfs::LeaseLock;
fn duplicate(fd: BorrowedFd<'_>) -> io::Result<PrivateFd> {
    PrivateFd::allocate(|| {
        let result = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0) };
        if result < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(unsafe { OwnedFd::from_raw_fd(result) })
        }
    })
}
/// The lease directory `given` names, reusing this process's open one while
/// `given` still names it: an open of a file then costs one lstat here
/// instead of creating, canonicalizing and opening the directory.
fn lease_directory(given: &Path) -> io::Result<Arc<LeaseDirectory>> {
    let node = match fs::symlink_metadata(given) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            return Err(io::Error::from_raw_os_error(libc::ELOOP));
        }
        Ok(metadata) => {
            use std::os::unix::fs::MetadataExt;
            Some((metadata.dev() as libc::dev_t, metadata.ino() as libc::ino_t))
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(error),
    };
    let mut directories = DIRECTORIES.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(known) = directories
        .iter()
        .find(|known| known.given == given && Some(known.node) == node)
    {
        return Ok(known.clone());
    }
    fs::create_dir_all(given)?;
    if fs::symlink_metadata(given)?.file_type().is_symlink() {
        return Err(io::Error::from_raw_os_error(libc::ELOOP));
    }
    let path = fs::canonicalize(given)?;
    let name = std::ffi::CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::from_raw_os_error(libc::EINVAL))?;
    let descriptor = PrivateFd::allocate(|| {
        let fd = unsafe {
            libc::open(
                name.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(unsafe { OwnedFd::from_raw_fd(fd) })
        }
    })?;
    let mut stat: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(descriptor.as_raw_fd(), &mut stat) } < 0 {
        return Err(io::Error::last_os_error());
    }
    let directory = Arc::new(LeaseDirectory {
        given: given.to_path_buf(),
        owner: OnceLock::new(),
        state: OnceLock::new(),
        path,
        descriptor,
        node: (stat.st_dev, stat.st_ino),
    });
    directories.retain(|known| known.given != given && Arc::strong_count(known) > 1);
    directories.push(directory.clone());
    Ok(directory)
}
/// Darwin's open-file-description locks (sys/fcntl.h, private).
const F_OFD_SETLK: i32 = 90;
const F_OFD_GETLK: i32 = 92;
const DENIAL: i64 = 1 << 62;

// Admission serializes all new claims. A competing last close can only
// remove a conflict, so the probe needs no temporary exclusive lock.
fn range(fd: BorrowedFd<'_>, slot: i64, kind: i16, command: i32) -> io::Result<()> {
    loop {
        let mut range: libc::flock = unsafe { std::mem::zeroed() };
        range.l_type = kind;
        range.l_whence = libc::SEEK_SET as i16;
        range.l_start = slot;
        range.l_len = 1;
        if unsafe { libc::fcntl(fd.as_raw_fd(), command, &mut range) } == 0 {
            if command == F_OFD_GETLK && range.l_type != libc::F_UNLCK {
                return Err(io::Error::from_raw_os_error(libc::EBUSY));
            }
            return Ok(());
        }
        let error = io::Error::last_os_error();
        match error.raw_os_error() {
            Some(libc::EINTR) => continue,
            Some(libc::EAGAIN | libc::EACCES) if command == F_OFD_SETLK => {
                return Err(io::Error::from_raw_os_error(libc::EBUSY));
            }
            _ => return Err(error),
        }
    }
}
impl Inode {
    pub fn open(directory: &Path, source: BorrowedFd<'_>) -> io::Result<Self> {
        let source = duplicate(source)?;
        let mut stat: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstat(source.as_raw_fd(), &mut stat) } < 0 {
            return Err(io::Error::last_os_error());
        }
        if stat.st_mode & libc::S_IFMT != libc::S_IFREG {
            return Err(io::Error::from_raw_os_error(libc::EINVAL));
        }
        Self::from_regular(directory, source, &stat)
    }
    /// The caller has checked the file type on this same borrowed descriptor.
    pub(crate) fn open_regular(
        directory: &Path,
        source: BorrowedFd<'_>,
        stat: &libc::stat,
    ) -> io::Result<Self> {
        Self::from_regular(directory, duplicate(source)?, stat)
    }
    fn from_regular(directory: &Path, source: PrivateFd, stat: &libc::stat) -> io::Result<Self> {
        let identity = Identity::from_stat(stat);
        let directory = lease_directory(directory)?;
        Ok(Self(Arc::new(Inner {
            source,
            directory,
            identity,
            slot: identity.slot(),
        })))
    }
    pub fn identity(&self) -> Identity {
        self.0.identity
    }
    pub fn source(&self) -> BorrowedFd<'_> {
        self.0.source.as_fd()
    }
    pub fn directory(&self) -> &Path {
        &self.0.directory.path
    }
    /// Lock ranges are absolute, independent of file position.
    fn lock_file(&self, access: i32) -> io::Result<PrivateFd> {
        let identity = self.identity();
        let name = std::ffi::CString::new(format!("{:x}.writers", identity.dev)).unwrap();
        let fd = PrivateFd::allocate(|| {
            // Opens racing an O_CREAT of the same new name can fail with
            // ENOENT on Darwin: only one creates it, the others open it.
            let directory = self.0.directory.descriptor.as_raw_fd();
            // Opening a FIFO in one direction must not block before fstat.
            let flags = access | libc::O_NONBLOCK | libc::O_NOFOLLOW | libc::O_CLOEXEC;
            let mut fd = unsafe { libc::openat(directory, name.as_ptr(), flags) };
            if fd < 0 && io::Error::last_os_error().kind() == io::ErrorKind::NotFound {
                fd = unsafe {
                    libc::openat(
                        directory,
                        name.as_ptr(),
                        flags | libc::O_CREAT | libc::O_EXCL,
                        0o600,
                    )
                };
                if fd < 0 && io::Error::last_os_error().kind() == io::ErrorKind::AlreadyExists {
                    fd = unsafe { libc::openat(directory, name.as_ptr(), flags) };
                }
            }
            if fd < 0 {
                Err(io::Error::last_os_error())
            } else {
                Ok(unsafe { OwnedFd::from_raw_fd(fd) })
            }
        })?;
        let mut stat: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstat(fd.as_raw_fd(), &mut stat) } < 0 {
            return Err(io::Error::last_os_error());
        }
        if stat.st_mode & libc::S_IFMT != libc::S_IFREG {
            return Err(io::Error::from_raw_os_error(libc::EINVAL));
        }
        Ok(fd)
    }
    fn owner(&self) -> io::Result<Option<&OwnerConfig>> {
        let cache = &self.0.directory.owner;
        if let Some(owner) = cache.get() {
            return Ok(Some(owner));
        }
        let Some(runtime) = self.directory().parent() else {
            return Ok(None);
        };
        let path = runtime.join("verity-control-owner");
        match fs::symlink_metadata(&path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                return Ok(None);
            }
            Err(e) => return Err(e),
            Ok(_) => {}
        }
        let owner = OwnerConfig::read(&path)?;
        Ok(Some(cache.get_or_init(|| owner)))
    }
    fn shared_claim(&self, denial: bool) -> io::Result<PrivateFd> {
        if let Some(owner) = self.owner()? {
            return owner
                .lease(
                    self.identity(),
                    if denial {
                        Operation::Denial
                    } else {
                        Operation::Writer
                    },
                    None,
                )?
                .ok_or_else(|| io::Error::from_raw_os_error(libc::EPROTO));
        }
        let descriptor = self.lock_file(libc::O_RDONLY)?;
        let slot = if denial {
            self.slot() | DENIAL
        } else {
            self.slot()
        };
        range(
            descriptor.as_fd(),
            slot ^ DENIAL,
            libc::F_WRLCK,
            F_OFD_GETLK,
        )?;
        range(descriptor.as_fd(), slot, libc::F_RDLCK, F_OFD_SETLK)?;
        // The receiver checks this slot in adopt_private_writer.
        if !denial
            && unsafe { libc::lseek(descriptor.as_raw_fd(), self.slot(), libc::SEEK_SET) } < 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(descriptor)
    }
    fn slot(&self) -> i64 {
        self.0.slot
    }
    pub fn admission(&self) -> io::Result<Admission> {
        if Identity::from_fd(self.source())? != self.identity() {
            return Err(io::Error::from_raw_os_error(libc::ESTALE));
        }
        let metadata = self
            .state()?
            .admission(self.identity().dev as i32, self.slot() as u64)?;
        Ok(Admission {
            inode: self.clone(),
            _metadata: metadata,
        })
    }
    // The lease directory lives directly under the runtime root. Attach
    // once before publishing a description so I/O needs no spare host FD.
    fn state(&self) -> io::Result<&crate::kernfs::InodeState> {
        let directory = &self.0.directory;
        if let Some(state) = directory.state.get() {
            return Ok(state);
        }
        let root = directory.path.parent().ok_or(io::ErrorKind::InvalidInput)?;
        let state = crate::kernfs::InodeState::open(root)?;
        Ok(directory.state.get_or_init(|| state))
    }
    pub fn prepare_offsets(&self) -> io::Result<()> {
        self.state().map(|_| ())
    }
    pub fn offset_lock(&self) -> io::Result<crate::kernfs::InodeLock<'_>> {
        self.state()?
            .lock_offset(self.identity().dev as i32, self.slot() as u64)
    }
    /// Adopt the actual carrier under admission and verify that it is an
    /// open file of the writers lock file at this inode's slot.
    pub fn adopt_writer(&self, carrier: OwnedFd) -> io::Result<WriterLease> {
        self.adopt_private_writer(PrivateFd::adopt(carrier)?)
    }
    pub fn adopt_private_writer(&self, carrier: PrivateFd) -> io::Result<WriterLease> {
        let admission = self.admission()?;
        if let Some(owner) = self.owner()? {
            owner.lease(self.identity(), Operation::AdoptWriter, Some(&carrier))?;
            return Ok(WriterLease {
                inode: self.clone(),
                descriptor: carrier,
            });
        }
        let expected = self.lock_file(libc::O_RDONLY)?;
        if Identity::from_fd(carrier.as_fd())? != Identity::from_fd(expected.as_fd())?
            || unsafe { libc::lseek(carrier.as_raw_fd(), 0, libc::SEEK_CUR) } != self.slot()
        {
            return Err(io::Error::from_raw_os_error(libc::EINVAL));
        }
        // Query from an independent description so even a supplied
        // denial carrier cannot hide its own lock from the probe.
        range(
            expected.as_fd(),
            self.slot() | DENIAL,
            libc::F_WRLCK,
            F_OFD_GETLK,
        )?;
        range(carrier.as_fd(), self.slot(), libc::F_RDLCK, F_OFD_SETLK)?;
        Ok(WriterLease {
            inode: admission.inode.clone(),
            descriptor: carrier,
        })
    }
}
impl Admission {
    pub fn identity(&self) -> Identity {
        self.inode.identity()
    }
    pub fn source(&self) -> BorrowedFd<'_> {
        self.inode.source()
    }
    pub fn writer(&self) -> io::Result<WriterLease> {
        let descriptor = self.inode.shared_claim(false)?;
        Ok(WriterLease {
            inode: self.inode.clone(),
            descriptor,
        })
    }
    /// Linux deny_write_access permits concurrent readers while denying writers.
    /// Admission serializes the probe and retained denial with writer admission.
    pub fn deny_writers(&self) -> io::Result<ExclusiveLease> {
        let descriptor = self.inode.shared_claim(true)?;
        Ok(ExclusiveLease {
            inode: self.inode.clone(),
            descriptor,
        })
    }
    pub fn enable_slot(&self) -> io::Result<EnableSlot> {
        self.inode
            .state()?
            .try_enable(self.identity().dev as i32, self.inode.slot() as u64)
    }
    pub fn exclusive(&self) -> io::Result<ExclusiveLease> {
        if let Some(owner) = self.inode.owner()? {
            let descriptor = owner
                .lease(self.identity(), Operation::Exclusive, None)?
                .ok_or_else(|| io::Error::from_raw_os_error(libc::EPROTO))?;
            return Ok(ExclusiveLease {
                inode: self.inode.clone(),
                descriptor,
            });
        }
        let descriptor = self.inode.lock_file(libc::O_WRONLY)?;
        range(
            descriptor.as_fd(),
            self.inode.slot(),
            libc::F_WRLCK,
            F_OFD_SETLK,
        )?;
        Ok(ExclusiveLease {
            inode: self.inode.clone(),
            descriptor,
        })
    }
}
impl WriterLease {
    /// Whether the issuer still holds its end of the lease's pipe. An empty
    /// write fails with EPIPE once it does not, and wakes no reader. It costs
    /// 0.2 µs, where Darwin's poll of one pipe costs 5 µs.
    pub fn check_live(&self) -> io::Result<()> {
        if self.inode.0.directory.owner.get().is_some()
            // SAFETY: an empty write reads no memory.
            && unsafe { libc::write(self.descriptor.as_raw_fd(), std::ptr::null(), 0) } < 0
        {
            let error = io::Error::last_os_error();
            return Err(match error.raw_os_error() {
                Some(libc::EPIPE) => io::Error::from_raw_os_error(libc::EIO),
                _ => error,
            });
        }
        Ok(())
    }
    pub fn identity(&self) -> Identity {
        self.inode.identity()
    }
    pub fn descriptor(&self) -> BorrowedFd<'_> {
        self.descriptor.as_fd()
    }
    pub fn try_clone(&self) -> io::Result<Self> {
        Ok(Self {
            inode: self.inode.clone(),
            descriptor: self.descriptor.try_clone()?,
        })
    }
    pub fn into_private_fd(self) -> PrivateFd {
        self.descriptor
    }
    pub fn into_fd(self) -> io::Result<OwnedFd> {
        self.descriptor.into_fd()
    }
}
impl ExclusiveLease {
    pub fn try_clone(&self) -> io::Result<Self> {
        Ok(Self {
            inode: self.inode.clone(),
            descriptor: self.descriptor.try_clone()?,
        })
    }
    pub fn identity(&self) -> Identity {
        self.inode.identity()
    }
    pub fn descriptor(&self) -> BorrowedFd<'_> {
        self.descriptor.as_fd()
    }
}

#[cfg(test)]
pub(crate) mod tests;
