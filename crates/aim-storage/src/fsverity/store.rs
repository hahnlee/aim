use super::{Descriptor, EINVAL, EIO, ENODATA, EOVERFLOW, Error, Result, tree};
use crate::inode_lease::{EnableSlot, ExclusiveLease, Identity, Inode, WriterLease};
use crate::private_fd::{PrivateFd, PrivateFile};
use sha2::{Digest, Sha256};
use std::os::fd::{AsFd, BorrowedFd};
use std::{
    fs::{self, File},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
};
const HEADER: u64 = 512;
const MAGIC: &[u8; 8] = b"AIMVRT02";

pub struct Metadata {
    file: PrivateFile,
    identity: Identity,
    descriptor: Descriptor,
    tree_len: u64,
    signature_len: u64,
}
impl Metadata {
    /// Import the actual private proof capability. The binding names the data
    /// inode; the proof blob itself has a different, independently owned inode.
    pub fn from_private_fd(descriptor: PrivateFd, identity: Identity) -> Result<Self> {
        use std::os::fd::AsRawFd;
        let file = PrivateFile::from_private_fd(descriptor);
        if tree::stat(&file)?.st_mode & libc::S_IFMT != libc::S_IFREG {
            return Err(Error::Linux(EINVAL));
        }
        let flags = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETFL) };
        if flags < 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        if flags & libc::O_ACCMODE != libc::O_RDONLY || flags & libc::O_EVTONLY != 0 {
            return Err(Error::Linux(EINVAL));
        }
        Self::from_file(file, &binding(identity))
    }
    fn open(path: &Path, binding: &[u8; 36]) -> Result<Self> {
        let file = PrivateFile::allocate(|| {
            File::options()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
                .open(path)
        })?;
        Self::from_file(file, binding)
    }
    fn from_file(file: PrivateFile, binding: &[u8; 36]) -> Result<Self> {
        let mut header = [0; HEADER as usize];
        tree::read_exact(&file, &mut header, 0)?;
        if &header[..8] != MAGIC
            || &header[8..44] != binding
            || header[44..48].iter().any(|byte| *byte != 0)
            || header[416..].iter().any(|byte| *byte != 0)
            || Sha256::digest(&header[..384]).as_slice() != &header[384..416]
        {
            return Err(Error::Linux(EIO));
        }
        let descriptor = Descriptor::from_bytes(header[48..304].try_into().unwrap())?;
        let tree_len = u64::from_le_bytes(header[304..312].try_into().unwrap());
        let signature_len = u64::from_le_bytes(header[312..320].try_into().unwrap());
        let expected = descriptor
            .levels()?
            .iter()
            .try_fold(0u64, |sum, (_, length)| {
                sum.checked_add(*length).ok_or(Error::Linux(EOVERFLOW))
            })?;
        let digest = descriptor.digest();
        if tree_len != expected
            || signature_len > 16128
            || header[320..320 + digest.len()] != digest
            || header[320 + digest.len()..384]
                .iter()
                .any(|byte| *byte != 0)
            || tree::stat(&file)?.st_size as u64
                != HEADER
                    .checked_add(tree_len)
                    .and_then(|n| n.checked_add(signature_len))
                    .ok_or(Error::Linux(EOVERFLOW))?
        {
            return Err(Error::Linux(EIO));
        }
        Ok(Self {
            file,
            identity: Identity::from_bytes(binding)?,
            descriptor,
            tree_len,
            signature_len,
        })
    }
    pub fn descriptor(&self) -> &Descriptor {
        &self.descriptor
    }
    /// The ABI owner registers this descriptor as hidden for Metadata's lifetime.
    pub fn backing_descriptor(&self) -> std::os::fd::BorrowedFd<'_> {
        self.file.as_fd()
    }
    /// Header parsing and measurement are independent of data/tree length.
    pub fn measure(&self, capacity: usize) -> Result<(u16, Vec<u8>)> {
        let digest = self.descriptor.digest();
        if capacity < digest.len() {
            return Err(Error::Linux(EOVERFLOW));
        }
        Ok((u16::from(self.descriptor.options().algorithm), digest))
    }
    pub fn read_metadata(&self, kind: u64, offset: u64, length: usize) -> Result<Vec<u8>> {
        offset
            .checked_add(length as u64)
            .ok_or(Error::Linux(EINVAL))?;
        let (start, size) = match kind {
            1 => (HEADER, self.tree_len),
            2 => (48, 256),
            3 if self.signature_len > 0 => (HEADER + self.tree_len, self.signature_len),
            3 => return Err(Error::Linux(ENODATA)),
            _ => return Err(Error::Linux(EINVAL)),
        };
        if offset >= size {
            return Ok(Vec::new());
        }
        let length = (size - offset).min(length as u64).min(i32::MAX as u64) as usize;
        let mut output = Vec::new();
        output
            .try_reserve_exact(length)
            .map_err(|_| Error::Linux(12))?;
        output.resize(length, 0);
        tree::read_exact(&self.file, &mut output, start + offset)?;
        Ok(output)
    }
    /// Copy only bytes whose complete Merkle path was authenticated, never reread.
    pub fn verify_range(&self, data: &impl AsFd, offset: u64, length: usize) -> Result<Vec<u8>> {
        if Identity::from_fd(data.as_fd())? != self.identity {
            return Err(Error::Linux(EIO));
        }
        let size = self.descriptor.data_size();
        if tree::stat(data)?.st_size as u64 != size {
            return Err(Error::Linux(EIO));
        }
        let end = offset
            .checked_add(length as u64)
            .ok_or(Error::Linux(EOVERFLOW))?
            .min(size);
        if offset >= end {
            return Ok(Vec::new());
        }
        let options = self.descriptor.options();
        let block = options.block_size as u64;
        let fanout = options.block_size / options.digest_size();
        let layout = self.descriptor.levels()?;
        let mut output = Vec::new();
        output
            .try_reserve_exact((end - offset) as usize)
            .map_err(|_| Error::Linux(12))?;
        let mut bytes = vec![0; options.block_size];
        let mut node = vec![0; options.block_size];
        for index in offset / block..end.div_ceil(block) {
            bytes.fill(0);
            let start = index * block;
            let available = (size - start).min(block) as usize;
            tree::read_exact(data, &mut bytes[..available], start)?;
            let mut digest = options.hash(&bytes);
            let mut at = index;
            for (level_offset, _) in &layout {
                tree::read_exact(
                    &self.file,
                    &mut node,
                    HEADER + level_offset + (at / fanout as u64) * block,
                )?;
                let entry = (at % fanout as u64) as usize * options.digest_size();
                if node[entry..entry + digest.len()] != digest {
                    return Err(Error::Linux(EIO));
                }
                digest = options.hash(&node);
                at /= fanout as u64;
            }
            if digest != self.descriptor.root() {
                return Err(Error::Linux(EIO));
            }
            let lo = offset.saturating_sub(start) as usize;
            let hi = (end - start).min(block) as usize;
            output.extend_from_slice(&bytes[lo..hi]);
        }
        Ok(output)
    }
}

/// A descriptor and its own fstat result, kept together so admission
/// cannot use metadata from a path lookup or another descriptor.
pub struct InspectedFile<'a> {
    fd: BorrowedFd<'a>,
    stat: libc::stat,
}
impl<'a> InspectedFile<'a> {
    pub fn new(fd: BorrowedFd<'a>) -> Result<Self> {
        Ok(Self {
            fd,
            stat: tree::stat(&fd)?,
        })
    }
    pub fn stat(&self) -> &libc::stat {
        &self.stat
    }
}

#[derive(Clone)]
pub struct Store {
    directory: PathBuf,
    runtime: PathBuf,
}
impl Store {
    pub fn new(directory: &Path, runtime: &Path) -> Result<Self> {
        fs::create_dir_all(directory)?;
        if !fs::symlink_metadata(directory)?.is_dir() {
            return Err(Error::Linux(EINVAL));
        }
        Ok(Self {
            directory: directory.into(),
            runtime: runtime.into(),
        })
    }
    pub fn lock_inode(&self, data: &impl AsFd) -> Result<Admission> {
        self.lock_inspected(InspectedFile::new(data.as_fd())?)
    }
    pub fn lock_inspected(&self, file: InspectedFile<'_>) -> Result<Admission> {
        let inode = self.open_inspected(file)?;
        let admission = inode.admission()?;
        Ok(Admission {
            store: self.clone(),
            inode,
            admission,
        })
    }
    /// The handle of the regular file `data`, without admission: what a
    /// read-only open needs, as a Linux open for reading waits for no
    /// enable (only one for writing is refused while an enable runs).
    pub fn open_inode(&self, data: &impl AsFd) -> Result<Inode> {
        self.open_inspected(InspectedFile::new(data.as_fd())?)
    }
    pub fn open_inspected(&self, file: InspectedFile<'_>) -> Result<Inode> {
        let InspectedFile { fd, stat: metadata } = file;
        if metadata.st_mode & libc::S_IFMT == libc::S_IFDIR {
            return Err(Error::Linux(21));
        }
        if metadata.st_mode & libc::S_IFMT != libc::S_IFREG {
            return Err(Error::Linux(EINVAL));
        }
        Ok(Inode::open_regular(&self.runtime, fd, &metadata)?)
    }
    fn path(&self, identity: Identity) -> PathBuf {
        proof_path(&self.directory, &binding(identity))
    }
    pub fn lookup(&self, identity: Identity) -> Result<Option<Metadata>> {
        lookup_in(&self.directory, identity)
    }
    /// Publish the already validated, immutable prepared inode without copying
    /// or reconstructing any descriptor/tree/signature bytes.
    fn publish_with_sync(
        &self,
        identity: Identity,
        prepared: &Prepared,
        sync: impl FnOnce(&Path) -> std::io::Result<()>,
    ) -> Result<Metadata> {
        let view = prepared.metadata_view()?;
        if view.identity != identity {
            return Err(Error::Linux(EIO));
        }
        let blob = Identity::from_fd(prepared.file.as_fd())?;
        let target = self.path(identity);
        let mut published = false;
        let result = (|| {
            match rename_new(&prepared._temporary.0, &target) {
                Ok(()) => published = true,
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    return Err(Error::Linux(17));
                }
                Err(error) => return Err(error.into()),
            }
            let metadata = Metadata::open(&target, &binding(identity))?;
            if Identity::from_fd(metadata.backing_descriptor())? != blob {
                return Err(Error::Linux(EIO));
            }
            sync(&self.directory)?;
            Ok(metadata)
        })();
        if result.is_err() && published {
            rename_new(&target, &prepared._temporary.0)?;
            PrivateFile::allocate(|| File::open(&self.directory))?.sync_all()?;
        }
        result
    }
}
/// Renames `from` to `to`, which must not exist. A hard link and unlink would
/// report a metadata change of the store itself, a directory of the data
/// volume's root; Finder then examines every mounted volume.
fn rename_new(from: &Path, to: &Path) -> std::io::Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let c = |path: &Path| std::ffi::CString::new(path.as_os_str().as_bytes());
    let (from, to) = (c(from)?, c(to)?);
    // SAFETY: NUL-terminated paths.
    if unsafe { libc::renamex_np(from.as_ptr(), to.as_ptr(), libc::RENAME_EXCL) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}
fn nonce() -> Result<String> {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    Ok(format!(
        "{}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_err(|_| Error::Linux(EIO))?
            .as_nanos(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ))
}
/// The proof of `identity` in the store `directory`, read only: what a
/// store there finds (`Store::lookup`), for a reader that takes no leases.
pub fn lookup_in(directory: &Path, identity: Identity) -> Result<Option<Metadata>> {
    let key = binding(identity);
    let path = proof_path(directory, &key);
    // Most files have no proof: an lstat says so without allocating a private
    // descriptor, whose registration serializes with every other one. A
    // proof published after it is one this lookup preceded.
    if !has_proof(&path)? {
        return Ok(None);
    }
    match Metadata::open(&path, &key) {
        Ok(metadata) => Ok(Some(metadata)),
        Err(Error::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}
fn has_proof(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}
fn proof_path(directory: &Path, key: &[u8; 36]) -> PathBuf {
    use std::os::unix::ffi::OsStrExt;
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut name = [0; 72];
    for (&byte, pair) in key.iter().zip(name.chunks_exact_mut(2)) {
        pair[0] = HEX[(byte >> 4) as usize];
        pair[1] = HEX[(byte & 15) as usize];
    }
    directory.join(std::ffi::OsStr::from_bytes(&name))
}
fn binding(identity: Identity) -> [u8; 36] {
    identity.to_bytes()
}

pub struct Admission {
    store: Store,
    inode: Inode,
    admission: crate::inode_lease::Admission,
}
pub struct EnableGuard {
    store: Store,
    inode: Inode,
    _slot: EnableSlot,
    _writers: ExclusiveLease,
}
pub struct WriterExclusion {
    inode: Inode,
    writers: ExclusiveLease,
}
struct Temporary(PathBuf);
impl Drop for Temporary {
    fn drop(&mut self) {
        if let Err(error) = fs::remove_file(&self.0) {
            if error.kind() != std::io::ErrorKind::NotFound {
                eprintln!("fs-verity temporary cleanup: {error}");
            }
        }
    }
}
pub struct Prepared {
    file: PrivateFile,
    _temporary: Temporary,
    descriptor: Descriptor,
    identity: Identity,
}
impl Prepared {
    pub fn descriptor(&self) -> &Descriptor {
        &self.descriptor
    }
    pub fn backing_descriptor(&self) -> std::os::fd::BorrowedFd<'_> {
        self.file.as_fd()
    }
    /// Complete read-only proof before publication, kept alive by its real inode.
    pub fn metadata_view(&self) -> Result<Metadata> {
        Metadata::from_file(self.file.try_clone()?, &binding(self.identity))
    }
}
impl Admission {
    /// The handle of the admitted inode, which an open description keeps.
    pub fn inode(&self) -> &Inode {
        &self.inode
    }
    pub fn identity(&self) -> Identity {
        self.inode.identity()
    }
    pub fn enabled(&self) -> Result<Option<Metadata>> {
        self.store.lookup(self.identity())
    }
    pub fn writer_lease(&self) -> Result<WriterLease> {
        // Whether the proof is valid does not matter to a writer
        // (`__fsverity_file_open`).
        if has_proof(&self.store.path(self.identity()))? {
            return Err(Error::Linux(1));
        }
        self.admission.writer().map_err(|error| {
            if error.raw_os_error() == Some(libc::EBUSY) {
                Error::Linux(26)
            } else {
                error.into()
            }
        })
    }
    pub fn begin_enable(&self) -> Result<EnableGuard> {
        self.begin_enable_excluded(self.exclude_writers()?)
    }
    pub fn exclude_writers(&self) -> Result<WriterExclusion> {
        use std::os::fd::AsRawFd;
        let flags = unsafe { libc::fcntl(self.inode.source().as_raw_fd(), libc::F_GETFL) };
        if flags < 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        if flags & libc::O_ACCMODE != libc::O_RDONLY {
            return Err(Error::Linux(26));
        }
        let writers = self.admission.deny_writers().map_err(|error| {
            if error.raw_os_error() == Some(libc::EBUSY) {
                Error::Linux(26)
            } else {
                error.into()
            }
        })?;
        Ok(WriterExclusion {
            inode: self.inode.clone(),
            writers,
        })
    }
    pub fn begin_enable_excluded(&self, exclusion: WriterExclusion) -> Result<EnableGuard> {
        if exclusion.inode.identity() != self.identity()
            || exclusion.inode.directory() != self.inode.directory()
        {
            return Err(Error::Linux(EINVAL));
        }
        if self.enabled()?.is_some() {
            return Err(Error::Linux(17));
        }
        let slot = self.admission.enable_slot().map_err(|error| {
            if error.raw_os_error() == Some(libc::EBUSY) {
                Error::Linux(16)
            } else {
                error.into()
            }
        })?;
        Ok(EnableGuard {
            store: self.store.clone(),
            inode: self.inode.clone(),
            _slot: slot,
            _writers: exclusion.writers,
        })
    }
}
impl EnableGuard {
    pub fn identity(&self) -> Identity {
        self.inode.identity()
    }
    pub fn build(
        &self,
        options: super::BuildOptions,
        signature: &[u8],
        interrupted: impl FnMut() -> bool,
    ) -> Result<Prepared> {
        if signature.len() > 16128 {
            return Err(Error::Linux(super::EMSGSIZE));
        }
        let path = self.store.directory.join(format!("build-{}.tmp", nonce()?));
        let file = PrivateFile::allocate(|| {
            File::options()
                .create_new(true)
                .read(true)
                .write(true)
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
                .open(&path)
        })?;
        let temporary = Temporary(path);
        let source = self.inode.source();
        let before = tree::stat(&source)?;
        let descriptor = super::build(&source, &file, HEADER, options, interrupted)?;
        let after = tree::stat(&source)?;
        if (
            before.st_size,
            before.st_mtime,
            before.st_mtime_nsec,
            before.st_ctime,
            before.st_ctime_nsec,
        ) != (
            after.st_size,
            after.st_mtime,
            after.st_mtime_nsec,
            after.st_ctime,
            after.st_ctime_nsec,
        ) {
            return Err(Error::Linux(EIO));
        }
        let layout = descriptor.levels()?;
        let tree_len = layout.iter().try_fold(0u64, |sum, (_, length)| {
            sum.checked_add(*length).ok_or(Error::Linux(EOVERFLOW))
        })?;
        let mut header = [0; HEADER as usize];
        header[..8].copy_from_slice(MAGIC);
        header[8..44].copy_from_slice(&binding(self.identity()));
        header[48..304].copy_from_slice(descriptor.bytes());
        header[304..312].copy_from_slice(&tree_len.to_le_bytes());
        header[312..320].copy_from_slice(&(signature.len() as u64).to_le_bytes());
        let digest = descriptor.digest();
        header[320..320 + digest.len()].copy_from_slice(&digest);
        let checksum = Sha256::digest(&header[..384]);
        header[384..416].copy_from_slice(&checksum);
        tree::write_all(&file, &header, 0)?;
        tree::write_all(&file, signature, HEADER + tree_len)?;
        file.sync_all()?;
        let blob = Identity::from_fd(file.as_fd())?;
        drop(file);
        let metadata = Metadata::open(&temporary.0, &binding(self.identity()))?;
        if Identity::from_fd(metadata.backing_descriptor())? != blob {
            return Err(Error::Linux(EIO));
        }
        Ok(Prepared {
            file: metadata.file,
            _temporary: temporary,
            descriptor,
            identity: self.identity(),
        })
    }
    pub fn commit(self, prepared: Prepared) -> Result<Metadata> {
        let _admission = self.inode.admission()?;
        if prepared.identity != self.identity()
            || Identity::from_fd(self.inode.source())? != self.identity()
        {
            return Err(Error::Linux(EIO));
        }
        let source = self.inode.source();
        if tree::stat(&source)?.st_size as u64 != prepared.descriptor.data_size() {
            return Err(Error::Linux(EIO));
        }
        let metadata = self
            .store
            .publish_with_sync(self.identity(), &prepared, |directory| {
                PrivateFile::allocate(|| File::open(directory))?.sync_all()
            })?;
        self.inode.changed()?;
        Ok(metadata)
    }
}

#[cfg(test)]
mod tests;
