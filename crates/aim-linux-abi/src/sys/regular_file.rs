//! Regular open descriptions retain inode writer admission across aliases (#226).
use crate::{
    errno::{self, Errno},
    vfs,
};
use aim_storage::{
    fsverity::{Error, InspectedFile, Metadata, Store},
    inode_lease::{Identity, Inode, WriterLease},
    private_fd::{PrivateFd, PrivateFile},
};
use std::{
    fs::File,
    io::Read,
    os::{
        fd::{AsRawFd, BorrowedFd, FromRawFd},
        unix::{ffi::OsStrExt, fs::OpenOptionsExt},
    },
    path::{Path, PathBuf},
    sync::{
        Arc, OnceLock,
        atomic::{AtomicU64, Ordering::Relaxed},
    },
};
fn io(error: std::io::Error) -> Errno {
    errno::from_darwin(error.raw_os_error().unwrap_or(libc::EIO))
}
fn core(error: Error) -> Errno {
    match error {
        Error::Linux(error) => error,
        Error::Io(error) => io(error),
    }
}
struct Configuration {
    store: Arc<Store>,
    leases: PathBuf,
    dev: i32,
    /// Host directories of the guest filesystems beside /data.
    siblings: [PathBuf; 2],
}
static CONFIGURATION: OnceLock<Result<Option<Configuration>, Errno>> = OnceLock::new();
fn configuration() -> Result<Option<&'static Configuration>, Errno> {
    if crate::vfs::data_pending() {
        return Ok(None);
    }
    match CONFIGURATION.get_or_init(|| {
        let Some(runtime) = vfs::runtime_dir() else {
            return Ok(None);
        };
        load_configuration(runtime)
    }) {
        Ok(configuration) => Ok(configuration.as_ref()),
        Err(error) => Err(*error),
    }
}
fn load_configuration(runtime: &Path) -> Result<Option<Configuration>, Errno> {
    let locator = runtime.join("fs-verity-root");
    match std::fs::symlink_metadata(&locator) {
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return match std::fs::symlink_metadata(runtime.join("verity-control-owner")) {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
                Err(error) => Err(io(error)),
                Ok(_) => Err(errno::ENOENT),
            };
        }
        Err(error) => return Err(io(error)),
    }
    let mut file = PrivateFile::allocate(|| {
        File::options()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(locator)
    })
    .map_err(io)?;
    let mut bytes = Vec::new();
    file.by_ref()
        .take(4110)
        .read_to_end(&mut bytes)
        .map_err(io)?;
    let path = bytes.strip_prefix(b"AIMVRTROOT01\0").ok_or(errno::EINVAL)?;
    if path.is_empty() || path.contains(&0) || path.len() > 4096 {
        return Err(errno::EINVAL);
    }
    let path = PathBuf::from(std::ffi::OsStr::from_bytes(path));
    if !path.is_absolute()
        || !std::fs::symlink_metadata(&path).map_err(io)?.is_dir()
        || std::fs::canonicalize(&path).map_err(io)? != path
    {
        return Err(errno::EINVAL);
    }
    // Verity lives on the filesystem of its proofs, the data volume; like
    // Linux's tmpfs, the runtime directory's files cannot have it.
    let dev = {
        use std::os::unix::fs::MetadataExt;
        std::fs::metadata(&path).map_err(io)?.dev() as i32
    };
    let siblings = ["metadata", "cache"].map(|name| path.with_file_name(name));
    let leases = runtime.join("fs-verity-leases");
    let store = Arc::new(Store::new(&path, &leases).map_err(core)?);
    Ok(Some(Configuration {
        store,
        leases,
        dev,
        siblings,
    }))
}
pub struct Description {
    pub flags: u64,
    pub identity: Identity,
    pub writer: Option<WriterLease>,
    pub store: Arc<Store>,
    inode: Inode,
    /// The file's generation, plus one, at which it had no verity.
    plain: AtomicU64,
}
impl Description {
    #[cfg(test)]
    pub fn new(fd: BorrowedFd<'_>, flags: u64, store: Arc<Store>) -> Result<Arc<Self>, Errno> {
        Self::from_inspected(InspectedFile::new(fd).map_err(core)?, flags, store)
    }
    fn from_inspected(
        file: InspectedFile<'_>,
        flags: u64,
        store: Arc<Store>,
    ) -> Result<Arc<Self>, Errno> {
        // Only a writer needs admission, to take its lease consistently
        // with an enable; a reader waits for none, as on Linux.
        let (inode, writer) = if matches!(flags & 3, 1 | 2) {
            let admission = store.lock_inspected(file).map_err(core)?;
            let writer = admission.writer_lease().map_err(core)?;
            (admission.inode().clone(), Some(writer))
        } else {
            (store.open_inspected(file).map_err(core)?, None)
        };
        let identity = inode.identity();
        inode.prepare_offsets().map_err(io)?;
        Ok(Arc::new(Self {
            flags: flags & !super::fs::O_CLOEXEC,
            identity,
            writer,
            store,
            inode,
            plain: AtomicU64::new(0),
        }))
    }
    /// Writable opens already hold a writer lease until final close. A
    /// read-only O_TRUNC needs a temporary lease on the same inode.
    pub(super) fn mutation_lease(&self, fd: BorrowedFd<'_>) -> Result<Option<WriterLease>, Errno> {
        if self.writer.is_some() {
            if Identity::from_fd(fd).map_err(io)? != self.identity {
                return Err(errno::EBADF);
            }
            return Ok(None);
        }
        let admission = self.store.lock_inode(&fd).map_err(core)?;
        if admission.identity() != self.identity {
            return Err(errno::EBADF);
        }
        admission.writer_lease().map(Some).map_err(core)
    }

    // Reject invalid modes before reserving space. The lease also means
    // that the file has no verity.
    pub(super) fn check_writer(&self) -> Result<(), Errno> {
        self.writer.as_ref().map(|_| ()).ok_or(errno::EBADF)
    }
}
/// The filesystem beside /data that holds `host`: /metadata or /cache. They
/// share the data volume's host device, but only /data has the fstab's
/// `fsverity` and `fileencryption`, and a name cannot move between them.
pub(super) fn sibling(host: &Path) -> Result<Option<&'static Path>, Errno> {
    Ok(configuration()?.and_then(|configuration| {
        let mut siblings = configuration.siblings.iter().map(PathBuf::as_path);
        siblings.find(|root| host.starts_with(root))
    }))
}
/// The device the guest sees of a file at `host` on host device `dev`: a
/// [`sibling`] is mounted from a block device of its own.
pub(super) fn guest_device(dev: i32, host: &[u8]) -> i32 {
    use std::os::unix::ffi::OsStrExt;
    let Ok(Some(configuration)) = configuration() else {
        return dev;
    };
    if configuration.dev != dev {
        return dev;
    }
    let below = |root: &PathBuf| {
        let rest = host.strip_prefix(root.as_os_str().as_bytes());
        rest.is_some_and(|rest| matches!(rest.first(), None | Some(b'/')))
    };
    let at = configuration.siblings.iter().position(below);
    // Past the minors Darwin gives volumes.
    at.map_or(dev, |at| dev + ((at as i32 + 1) << 20))
}
/// [`sibling`] of an open file.
pub(super) fn fd_sibling(fd: i32) -> Result<Option<&'static Path>, Errno> {
    crate::xrt::fd_path(fd).map_or(Ok(None), |host| sibling(&host))
}
/// `host` names the opened file. A reader's open fails if the file's verity
/// is invalid, before any read (`__fsverity_file_open`).
pub(super) fn adopt_opened(
    fd: BorrowedFd<'_>,
    host: &Path,
    flags: u64,
    image: Option<libc::stat>,
) -> Result<(libc::stat, Option<Arc<Description>>), Errno> {
    let (stat, description) = adopt(fd, Some(host), flags, image)?;
    if let Some(description) = &description
        && description.writer.is_none()
        && let Some(verity) = description.verity()?
        && verity.descriptor().data_size() != stat.st_size as u64
    {
        return Err(errno::EINVAL);
    }
    Ok((stat, description))
}
fn adopt(
    fd: BorrowedFd<'_>,
    host: Option<&Path>,
    flags: u64,
    image: Option<libc::stat>,
) -> Result<(libc::stat, Option<Arc<Description>>), Errno> {
    // Only an immutable image can supply metadata without inspecting
    // the opened descriptor. Never pass a path stat into verity admission.
    if let Some(stat) = image
        && (stat.st_mode & libc::S_IFMT != libc::S_IFREG || !verity_capable(stat.st_dev)?)
    {
        return Ok((stat, None));
    }
    let file = InspectedFile::new(fd).map_err(core)?;
    let stat = *file.stat();
    if stat.st_mode & libc::S_IFMT != libc::S_IFREG {
        return Ok((stat, None));
    }
    let Some(configuration) = configuration()?.filter(|c| c.dev == stat.st_dev) else {
        return Ok((stat, None));
    };
    if let Some(host) = host
        && sibling(host)?.is_some()
    {
        return Ok((stat, None));
    }
    // Let Darwin page in a small DATA file while the open description
    // is built. Advice is optional. The actual read still checks verity.
    if flags & (super::fs::O_ACCMODE | super::fs::O_TRUNC | super::fs::O_PATH) == 0
        && (1..=super::mem::PAGE as i64).contains(&stat.st_size)
    {
        let advice = libc::radvisory {
            ra_offset: 0,
            ra_count: stat.st_size as i32,
        };
        // SAFETY: fd is live and Darwin copies the range during fcntl.
        unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_RDADVISE, &advice) };
    }
    let description = Description::from_inspected(file, flags, configuration.store.clone())?;
    Ok((stat, Some(description)))
}
pub(crate) fn adopt_kernel(
    fd: BorrowedFd<'_>,
    flags: u64,
) -> Result<Option<Arc<Description>>, Errno> {
    adopt(fd, None, flags, None).map(|(_, description)| description)
}
pub(crate) fn configured_store() -> Result<Option<Arc<Store>>, Errno> {
    configuration()
        .map(|configuration| configuration.map(|configuration| configuration.store.clone()))
}
/// Whether files on host device `dev` can have verity.
pub(super) fn verity_capable(dev: i32) -> Result<bool, Errno> {
    Ok(configuration()?.is_some_and(|configuration| configuration.dev == dev))
}
pub(super) fn verity_stat(stat: &libc::stat) -> Result<Option<bool>, Errno> {
    if stat.st_mode & libc::S_IFMT != libc::S_IFREG {
        return Ok(None);
    }
    let Some(configuration) = configuration()? else {
        return Ok(None);
    };
    if stat.st_dev != configuration.dev {
        return Ok(Some(false));
    }
    let identity = Identity {
        dev: stat.st_dev as u32 as u64,
        ino: stat.st_ino,
        generation: stat.st_gen,
        birth_seconds: stat.st_birthtime,
        birth_nanoseconds: stat.st_birthtime_nsec,
    };
    configuration
        .store
        .lookup(identity)
        .map(|metadata| Some(metadata.is_some()))
        .map_err(core)
}
pub struct Export {
    pub transport: aim_binder_host::regular_file::Export,
    pub backing_fd: i32,
    _backing: super::fdtab::Pinned,
    _description: Arc<Description>,
}
pub fn export(
    backing: super::fdtab::Pinned,
    description: Arc<Description>,
) -> Result<Export, Errno> {
    let fd = backing.descriptor().as_raw_fd();
    let identity = Identity::from_fd(backing.descriptor()).map_err(io)?;
    if identity != description.identity {
        return Err(errno::EBADF);
    }
    let mut stat: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(fd, &mut stat) } < 0 {
        return Err(errno::last());
    }
    super::attrs::apply(
        super::attrs::Host::Fd(fd),
        || {
            crate::xrt::fd_path(fd)
                .and_then(|path| vfs::guest_path_of_host(std::path::Path::new(&path)))
                .unwrap_or_default()
        },
        &mut stat,
    );
    let metadata = aim_binder_host::wire::RegularMetadata {
        flags: description.flags,
        uid: stat.st_uid,
        gid: stat.st_gid,
        identity: identity.to_bytes(),
        writer: description.writer.is_some(),
    };
    let writer_fd = description
        .writer
        .as_ref()
        .map(|writer| writer.descriptor().as_raw_fd());
    Ok(Export {
        transport: aim_binder_host::regular_file::Export {
            metadata,
            writer_fd,
        },
        backing_fd: fd,
        _backing: backing,
        _description: description,
    })
}
pub fn restore(fd: i32, flags: u64, writer_fd: Option<i32>) -> Result<Arc<Description>, Errno> {
    let Some(configuration) = configuration()? else {
        return Err(errno::EOPNOTSUPP);
    };
    let source = unsafe { BorrowedFd::borrow_raw(fd) };
    let identity = Identity::from_fd(source).map_err(io)?;
    let inode = Inode::open(&configuration.leases, source).map_err(io)?;
    inode.prepare_offsets().map_err(io)?;
    let writer = if let Some(writer_fd) = writer_fd {
        let carrier = PrivateFd::allocate(|| {
            let copy = unsafe { libc::fcntl(writer_fd, libc::F_DUPFD_CLOEXEC, 0) };
            if copy < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(unsafe { std::os::fd::OwnedFd::from_raw_fd(copy) })
        })
        .map_err(io)?;
        Some(inode.adopt_private_writer(carrier).map_err(io)?)
    } else {
        None
    };
    Ok(Arc::new(Description {
        flags,
        identity,
        writer,
        store: configuration.store.clone(),
        inode,
        plain: AtomicU64::new(0),
    }))
}
pub fn import(
    fd: i32,
    metadata: &aim_binder_host::wire::RegularMetadata,
    writer: Option<aim_binder_host::regular_file::WriterPort>,
) -> Result<Arc<Description>, Errno> {
    let Some(configuration) = configuration()? else {
        return Err(errno::EOPNOTSUPP);
    };
    let source = unsafe { BorrowedFd::borrow_raw(fd) };
    let identity = Identity::from_fd(source).map_err(io)?;
    if identity.to_bytes() != metadata.identity
        || metadata.flags & super::fs::O_PATH != 0
        || metadata.writer != matches!(metadata.flags & 3, 1 | 2)
        || metadata.writer != writer.is_some()
    {
        return Err(71);
    }
    let actual = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if actual < 0 {
        return Err(errno::last());
    }
    let physical = if metadata.flags & 3 == 3 {
        libc::O_RDWR
    } else {
        (metadata.flags & 3) as i32
    };
    if actual & libc::O_ACCMODE != physical {
        return Err(71);
    }
    let inode = Inode::open(&configuration.leases, source).map_err(io)?;
    inode.prepare_offsets().map_err(io)?;
    let writer = if let Some(writer) = writer {
        let carrier = PrivateFd::allocate(|| {
            let fd = aim_binder_host::mach::port_to_fd(writer.as_port())
                .ok_or_else(|| std::io::Error::from_raw_os_error(libc::EIO))?;
            Ok(unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) })
        })
        .map_err(io)?;
        let lease = inode.adopt_private_writer(carrier).map_err(io)?;
        if configuration
            .store
            .lookup(identity)
            .map_err(core)?
            .is_some()
        {
            return Err(errno::EPERM);
        }
        Some(lease)
    } else {
        None
    };
    Ok(Arc::new(Description {
        flags: metadata.flags,
        identity,
        writer,
        store: configuration.store.clone(),
        inode,
        plain: AtomicU64::new(0),
    }))
}

unsafe extern "C" {
    static mach_task_self_: u32;
    fn mach_vm_write(task: u32, address: u64, data: usize, length: u32) -> i32;
}
impl Description {
    pub fn seek(&self, fd: BorrowedFd<'_>, offset: i64, whence: i32) -> i64 {
        let guard = match self.inode.offset_lock() {
            Ok(guard) => guard,
            Err(error) => return -(io(error) as i64),
        };
        let result = errno::check(unsafe { libc::lseek(fd.as_raw_fd(), offset, whence) } as i64);
        drop(guard);
        result
    }
    pub fn rw(
        &self,
        fd: BorrowedFd<'_>,
        iov: &[libc::iovec],
        position: Option<i64>,
        write: bool,
    ) -> i64 {
        let result = match position {
            Some(_) => self.transfer(fd, iov, position, write),
            None => self
                .inode
                .offset_lock()
                .map_err(io)
                .and_then(|_offset| self.transfer(fd, iov, None, write)),
        };
        match result {
            Ok(result) => result,
            Err(error) => -(error as i64),
        }
    }
    /// A positioned write on an O_APPEND description (`generic_write_checks`'
    /// IOCB_APPEND): appended at the file's end, as the host's append
    /// writes are, leaving the description's offset where it was.
    pub fn append(&self, fd: BorrowedFd<'_>, iov: &[libc::iovec]) -> i64 {
        let result = self.inode.offset_lock().map_err(io).and_then(|_offset| {
            let current = unsafe { libc::lseek(fd.as_raw_fd(), 0, libc::SEEK_CUR) };
            if current < 0 {
                return Err(errno::last());
            }
            let written = self.transfer(fd, iov, None, true);
            if unsafe { libc::lseek(fd.as_raw_fd(), current, libc::SEEK_SET) } < 0 {
                return Err(errno::last());
            }
            written
        });
        match result {
            Ok(result) => result,
            Err(error) => -(error as i64),
        }
    }
    /// The file's verity. An enable moves its generation before the caller
    /// learns of it, so that a file without is looked up once for each.
    fn verity(&self) -> Result<Option<Metadata>, Errno> {
        let generation = u64::from(self.inode.generation().map_err(io)?) + 1;
        if self.plain.load(Relaxed) == generation {
            return Ok(None);
        }
        let metadata = self.store.lookup(self.identity).map_err(core)?;
        if metadata.is_none() {
            self.plain.store(generation, Relaxed);
        }
        Ok(metadata)
    }
    /// The transfer, with the offset lock held for a current-position one.
    fn transfer(
        &self,
        fd: BorrowedFd<'_>,
        iov: &[libc::iovec],
        position: Option<i64>,
        write: bool,
    ) -> Result<i64, Errno> {
        if position.is_some_and(|position| position < 0) {
            return Err(errno::EINVAL);
        }
        if self.flags & 3 == 3 || write && self.flags & 3 == 0 || !write && self.flags & 3 == 1 {
            return Err(errno::EBADF);
        }
        // The caller's pin holds this description and its descriptor
        // together: neither is replaced before the transfer returns.
        debug_assert_eq!(Identity::from_fd(fd).ok(), Some(self.identity));
        // No admission, as a Linux read or write takes no lock against an
        // open or an enable: an enable excludes writers, so this file's
        // bytes are the same on either side of one, and verity once
        // enabled stays. While this description holds a writer lease, which
        // is only granted without verity, there is none to look up.
        let enabled = match self.writer {
            Some(_) => None,
            None => self.verity()?,
        };
        if write && enabled.is_some() {
            return Err(errno::EPERM);
        }
        let Some(metadata) = enabled else {
            let result = unsafe {
                match (position, write, iov) {
                    (Some(at), false, [buf]) => {
                        libc::pread(fd.as_raw_fd(), buf.iov_base, buf.iov_len, at)
                    }
                    (None, false, [buf]) => libc::read(fd.as_raw_fd(), buf.iov_base, buf.iov_len),
                    (Some(at), true, [buf]) => {
                        libc::pwrite(fd.as_raw_fd(), buf.iov_base, buf.iov_len, at)
                    }
                    (None, true, [buf]) => libc::write(fd.as_raw_fd(), buf.iov_base, buf.iov_len),
                    (Some(position), true, _) => {
                        libc::pwritev(fd.as_raw_fd(), iov.as_ptr(), iov.len() as i32, position)
                    }
                    (Some(position), false, _) => {
                        libc::preadv(fd.as_raw_fd(), iov.as_ptr(), iov.len() as i32, position)
                    }
                    (None, true, _) => libc::writev(fd.as_raw_fd(), iov.as_ptr(), iov.len() as i32),
                    (None, false, _) => libc::readv(fd.as_raw_fd(), iov.as_ptr(), iov.len() as i32),
                }
            };
            return if result < 0 {
                Err(errno::last())
            } else {
                Ok(result as i64)
            };
        };
        let original = if let Some(position) = position {
            position
        } else {
            let position = unsafe { libc::lseek(fd.as_raw_fd(), 0, libc::SEEK_CUR) };
            if position < 0 {
                return Err(errno::last());
            }
            position
        };
        let mut offset = original as u64;
        let mut total = 0i64;
        let block = metadata.descriptor().options().block_size as u64;
        for target in iov {
            let mut copied = 0usize;
            while copied < target.iov_len {
                let length = (target.iov_len - copied).min((block - offset % block) as usize);
                let bytes = match metadata.verify_range(&fd, offset, length).map_err(core) {
                    Ok(bytes) => bytes,
                    Err(error) => return if total > 0 { Ok(total) } else { Err(error) },
                };
                if bytes.is_empty() {
                    return Ok(total);
                }
                let result = unsafe {
                    mach_vm_write(
                        mach_task_self_,
                        (target.iov_base as u64) + copied as u64,
                        bytes.as_ptr() as usize,
                        bytes.len() as u32,
                    )
                };
                if result != 0 {
                    return if total > 0 { Ok(total) } else { Err(14) };
                };
                total += bytes.len() as i64;
                copied += bytes.len();
                offset += bytes.len() as u64;
                if position.is_none()
                    && unsafe { libc::lseek(fd.as_raw_fd(), offset as i64, libc::SEEK_SET) } < 0
                {
                    return Err(errno::last());
                }
            }
        }
        Ok(total)
    }
}

#[cfg(test)]
mod offset_tests {
    use super::*;
    use std::os::fd::AsFd;

    #[test]
    fn scratch_without_verity_owner_is_optional_but_declared_stores_are_strict() {
        let root = aim_paths::scratch_dir("aim-verity-config");
        struct Directory(PathBuf);
        impl Drop for Directory {
            fn drop(&mut self) {
                std::fs::remove_dir_all(&self.0).unwrap();
            }
        }
        let _directory = Directory(root.clone());
        assert!(load_configuration(&root).unwrap().is_none());
        let owner = root.join("verity-control-owner");
        std::fs::write(&owner, b"declared owner").unwrap();
        assert!(matches!(load_configuration(&root), Err(errno::ENOENT)));
        std::fs::remove_file(owner).unwrap();
        let locator = root.join("fs-verity-root");
        std::os::unix::fs::symlink(root.join("missing"), &locator).unwrap();
        assert!(load_configuration(&root).is_err());
        std::fs::remove_file(&locator).unwrap();
        std::fs::write(&locator, b"corrupt").unwrap();
        assert!(matches!(load_configuration(&root), Err(errno::EINVAL)));
        let proof = root.join("proof");
        std::fs::create_dir(&proof).unwrap();
        let proof = std::fs::canonicalize(proof).unwrap();
        let mut bytes = b"AIMVRTROOT01\0".to_vec();
        bytes.extend_from_slice(proof.as_os_str().as_bytes());
        std::fs::write(&locator, bytes).unwrap();
        assert!(load_configuration(&root).unwrap().is_some());
    }

    #[test]
    fn verified_duplicate_reads_are_disjoint_and_pread_does_not_move_position() {
        let (_view, root) = vfs::test_view();
        let path = root.join("data/verified-offsets");
        let expected = (0..128u64).flat_map(u64::to_le_bytes).collect::<Vec<_>>();
        std::fs::write(&path, &expected).unwrap();
        let source = File::open(&path).unwrap();
        let store =
            Arc::new(Store::new(&root.join("offset-proofs"), &root.join("offset-locks")).unwrap());
        let admission = store.lock_inode(&source).unwrap();
        let enable = admission.begin_enable().unwrap();
        drop(admission);
        let prepared = enable
            .build(
                aim_storage::fsverity::BuildOptions::new(1, 4096, vec![], 4096, 4096).unwrap(),
                &[],
                || false,
            )
            .unwrap();
        enable.commit(prepared).unwrap();
        let description = Description::new(source.as_fd(), 0, store).unwrap();
        let mut workers = Vec::new();
        for _ in 0..4 {
            let fd = source.try_clone().unwrap();
            let description = description.clone();
            workers.push(std::thread::spawn(move || {
                let mut values = Vec::new();
                loop {
                    let mut bytes = [0u8; 8];
                    let iov = libc::iovec {
                        iov_base: bytes.as_mut_ptr().cast(),
                        iov_len: bytes.len(),
                    };
                    let count = description.rw(fd.as_fd(), &[iov], None, false);
                    if count == 0 {
                        break;
                    }
                    assert_eq!(count, 8);
                    values.push(u64::from_le_bytes(bytes));
                }
                values
            }));
        }
        let results = workers
            .into_iter()
            .map(|worker| worker.join())
            .collect::<Vec<_>>();
        let mut values = results
            .into_iter()
            .flat_map(Result::unwrap)
            .collect::<Vec<_>>();
        values.sort_unstable();
        assert_eq!(values, (0..128).collect::<Vec<_>>());
        assert_eq!(description.seek(source.as_fd(), 16, libc::SEEK_SET), 16);
        let mut bytes = [0u8; 8];
        let iov = libc::iovec {
            iov_base: bytes.as_mut_ptr().cast(),
            iov_len: 8,
        };
        assert_eq!(description.rw(source.as_fd(), &[iov], Some(0), false), 8);
        assert_eq!(u64::from_le_bytes(bytes), 0);
        assert_eq!(description.seek(source.as_fd(), 0, libc::SEEK_CUR), 16);
        assert_eq!(description.rw(source.as_fd(), &[iov], None, false), 8);
        assert_eq!(u64::from_le_bytes(bytes), 2);
    }

    fn verified(root: &Path, name: &str) -> (File, Arc<Store>) {
        let path = root.join("data").join(name);
        std::fs::write(&path, vec![7u8; 8192]).unwrap();
        let source = File::open(&path).unwrap();
        let store = Arc::new(
            Store::new(
                &root.join(format!("{name}-proofs")),
                &root.join(format!("{name}-locks")),
            )
            .unwrap(),
        );
        let admission = store.lock_inode(&source).unwrap();
        let enable = admission.begin_enable().unwrap();
        drop(admission);
        let prepared = enable
            .build(
                aim_storage::fsverity::BuildOptions::new(1, 4096, vec![], 4096, 4096).unwrap(),
                &[],
                || false,
            )
            .unwrap();
        enable.commit(prepared).unwrap();
        (source, store)
    }

    /// A read waits for no open or enable of its file (which hold
    /// admission), as on Linux, so overlapping reads cannot starve them.
    #[test]
    fn verified_read_does_not_wait_for_admission() {
        let (_view, root) = vfs::test_view();
        let (source, store) = verified(root, "verified-admission");
        let description = Description::new(source.as_fd(), 0, store.clone()).unwrap();
        let other = source.try_clone().unwrap();
        let opening = store.lock_inode(&other).unwrap();
        let (sender, receiver) = std::sync::mpsc::channel();
        let reader = std::thread::spawn(move || {
            let mut bytes = [0u8; 16];
            let iov = libc::iovec {
                iov_base: bytes.as_mut_ptr().cast(),
                iov_len: bytes.len(),
            };
            let count = description.rw(source.as_fd(), &[iov], Some(4090), false);
            sender.send((count, bytes)).unwrap();
        });
        let read = receiver.recv_timeout(std::time::Duration::from_secs(2));
        drop(opening);
        reader.join().unwrap();
        assert_eq!(read.unwrap(), (16, [7u8; 16]));
    }

    /// A read-only open waits for no admission (an enable or a writer's
    /// open in progress); a writer's open does.
    #[test]
    fn only_a_writers_open_waits_for_admission() {
        let (_view, root) = vfs::test_view();
        let path = root.join("data/open-admission");
        std::fs::write(&path, b"data").unwrap();
        let store = Arc::new(
            Store::new(
                &root.join("open-admission-proofs"),
                &root.join("open-admission-locks"),
            )
            .unwrap(),
        );
        let held = File::open(&path).unwrap();
        let admission = store.lock_inode(&held).unwrap();
        let open = |write: bool| {
            let (path, store) = (path.clone(), store.clone());
            let (sender, receiver) = std::sync::mpsc::channel();
            let opener = std::thread::spawn(move || {
                let file = File::options().read(true).write(write).open(path).unwrap();
                let flags = if write { 2 } else { 0 };
                sender
                    .send(Description::new(file.as_fd(), flags, store).is_ok())
                    .unwrap();
            });
            (opener, receiver)
        };
        let (reader, read) = open(false);
        assert_eq!(
            read.recv_timeout(std::time::Duration::from_secs(2)),
            Ok(true)
        );
        reader.join().unwrap();
        let (writer, written) = open(true);
        assert!(
            written
                .recv_timeout(std::time::Duration::from_millis(200))
                .is_err()
        );
        drop(admission);
        assert_eq!(
            written.recv_timeout(std::time::Duration::from_secs(2)),
            Ok(true)
        );
        writer.join().unwrap();
    }

    #[test]
    fn truncation_reuses_a_writer_and_readonly_truncation_excludes_enable() {
        if super::super::fdtab::isolated_kernel_test(
            "sys::regular_file::offset_tests::truncation_reuses_a_writer_and_readonly_truncation_excludes_enable",
        ) {
            return;
        }
        let (_view, root) = vfs::test_view();
        let path = root.join("data/truncate-lease");
        std::fs::write(&path, b"data").unwrap();
        let store = configured_store().unwrap().unwrap();
        let reader = File::open(&path).unwrap();
        let writer = File::options().write(true).open(&path).unwrap();
        let writable = Description::new(writer.as_fd(), 1, store.clone()).unwrap();
        assert!(writable.mutation_lease(writer.as_fd()).unwrap().is_none());
        let other = File::open(&root).unwrap();
        assert!(matches!(
            writable.mutation_lease(other.as_fd()),
            Err(errno::EBADF)
        ));
        let admission = store.lock_inode(&reader).unwrap();
        assert!(matches!(admission.begin_enable(), Err(Error::Linux(26))));
        drop((admission, writable));
        let readonly = Description::new(reader.as_fd(), 0, store.clone()).unwrap();
        let lease = readonly.mutation_lease(reader.as_fd()).unwrap().unwrap();
        let admission = store.lock_inode(&reader).unwrap();
        assert!(matches!(admission.begin_enable(), Err(Error::Linux(26))));
        drop(lease);
        let _enable = admission.begin_enable().unwrap();
    }

    #[test]
    fn single_buffer_reads_share_position_except_for_pread() {
        let (_view, root) = vfs::test_view();
        let path = root.join("data/single-buffer");
        std::fs::write(&path, b"abcde").unwrap();
        let file = File::open(path).unwrap();
        let duplicate = file.try_clone().unwrap();
        let store = Store::new(&root.join("single-proofs"), &root.join("single-locks")).unwrap();
        let desc = Description::new(file.as_fd(), 0, Arc::new(store)).unwrap();
        let read = |file: &File, at| {
            let mut buf = [0u8; 3];
            let iov = libc::iovec {
                iov_base: buf.as_mut_ptr().cast(),
                iov_len: buf.len(),
            };
            let n = desc.rw(file.as_fd(), &[iov], at, false);
            (n, buf)
        };
        assert_eq!(read(&file, None), (3, *b"abc"));
        assert_eq!(read(&duplicate, Some(1)), (3, *b"bcd"));
        assert_eq!(read(&duplicate, None), (2, *b"de\0"));
        assert_eq!(read(&file, None), (0, [0; 3]));
    }

    #[test]
    fn description_keeps_only_source_and_shared_lease_directory() {
        let (_view, root) = vfs::test_view();
        let path = root.join("data/description-budget");
        std::fs::write(&path, b"budget").unwrap();
        let source = File::open(&path).unwrap();
        let locks = root.join("description-budget-locks");
        let store = Arc::new(Store::new(&root.join("description-budget-proofs"), &locks).unwrap());
        let description = Description::new(source.as_fd(), 0, store).unwrap();
        let (path, locks) = (
            std::fs::canonicalize(&path).unwrap(),
            std::fs::canonicalize(&locks).unwrap(),
        );
        let kept = (0..unsafe { libc::getdtablesize() })
            .filter(|&fd| fd != source.as_raw_fd())
            .filter_map(|fd| {
                let mut buffer = [0u8; libc::PATH_MAX as usize];
                if unsafe { libc::fcntl(fd, libc::F_GETPATH, buffer.as_mut_ptr()) } < 0 {
                    return None;
                }
                let end = buffer.iter().position(|&byte| byte == 0).unwrap();
                Some(PathBuf::from(std::ffi::OsStr::from_bytes(&buffer[..end])))
            })
            .filter(|kept| *kept == path || kept.starts_with(&locks))
            .collect::<Vec<_>>();
        assert_eq!(kept.len(), 2, "{kept:?}");
        let offset = locks.join(format!("{:x}.offset", description.identity.dev));
        assert!(!offset.exists());
        for expected in [path, locks] {
            assert!(kept.contains(&expected), "missing {expected:?} in {kept:?}");
        }
        drop(description);
    }
}

#[cfg(test)]
#[path = "regular_io_probe_tests.rs"]
mod owner_cost_tests;
