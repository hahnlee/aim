//! Stable kernel file reads retain actual inode and fs-verity owners.
use super::{attrs, cred, fdtab, regular_file};
use crate::errno::{self, Errno};
use aim_storage::{
    fsverity::{Identity, Metadata},
    private_fd::PrivateFd,
};
use std::{
    ffi::CStr,
    os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd},
    sync::Arc,
};

pub struct VerifiedSource {
    data: PrivateFd,
    description: Option<Arc<regular_file::Description>>,
    proof: Option<Arc<Metadata>>,
    identity: Identity,
}
fn io(error: std::io::Error) -> Errno {
    errno::from_darwin(error.raw_os_error().unwrap_or(libc::EIO))
}
impl VerifiedSource {
    pub fn from_descriptor(
        fd: BorrowedFd<'_>,
        description: Option<Arc<regular_file::Description>>,
    ) -> Result<Self, Errno> {
        let data = PrivateFd::allocate(|| fd.try_clone_to_owned()).map_err(io)?;
        let identity = Identity::from_fd(data.as_fd()).map_err(io)?;
        if description
            .as_ref()
            .is_some_and(|description| description.identity != identity)
        {
            return Err(errno::EBADF);
        }
        let proof = description
            .as_ref()
            .map(|description| {
                description
                    .store
                    .lookup(identity)
                    .map(|proof| proof.map(Arc::new))
                    .map_err(|_| errno::EIO)
            })
            .transpose()?
            .flatten();
        Ok(Self {
            data,
            description,
            proof,
            identity,
        })
    }
    pub fn from_proof(data: PrivateFd, proof: Arc<Metadata>) -> Result<Self, Errno> {
        let identity = Identity::from_fd(data.as_fd()).map_err(io)?;
        // An empty range still checks the actual source identity and size.
        proof.verify_range(&data, 0, 0).map_err(|_| errno::EIO)?;
        Ok(Self {
            data,
            description: None,
            proof: Some(proof),
            identity,
        })
    }
    pub fn from_pinned(held: &fdtab::Pinned) -> Result<Self, Errno> {
        let description = match held.kind() {
            Some(fdtab::Kind::Regular(description)) => Some(description.clone()),
            _ => None,
        };
        Self::from_descriptor(held.descriptor(), description)
    }
    /// Native loader path after generic guest resolution. Guest pathname policy
    /// is checked against the pinned descriptor rather than host user rights.
    pub fn open(host: &CStr, execute: bool) -> Result<Self, Errno> {
        let data = PrivateFd::allocate(|| {
            let fd = unsafe { libc::open(host.as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC) };
            if fd < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) })
        })
        .map_err(io)?;
        let guest = crate::vfs::guest_path_of_host(std::path::Path::new(
            std::ffi::OsStr::from_bytes(host.to_bytes()),
        ));
        if let Some(guest) = guest {
            let id = cred::current();
            let mut at = String::from("/");
            for component in guest
                .trim_start_matches('/')
                .split('/')
                .filter(|part| !part.is_empty())
                .collect::<Vec<_>>()
                .split_last()
                .map_or(&[][..], |(_, parents)| parents)
            {
                attrs::search(&at, &id, attrs::FS, None)?;
                if at != "/" {
                    at.push('/');
                }
                at.push_str(component);
            }
            attrs::search(&at, &id, attrs::FS, None)?;
            let mut stat: libc::stat = unsafe { std::mem::zeroed() };
            if unsafe { libc::fstat(data.as_raw_fd(), &mut stat) } < 0 {
                return Err(errno::last());
            }
            attrs::apply(attrs::Host::Fd(data.as_raw_fd()), || guest, &mut stat);
            if stat.st_mode & libc::S_IFMT != libc::S_IFREG {
                return Err(errno::EACCES);
            }
            if attrs::recording()
                && !attrs::permits(&stat, if execute { 1 } else { 4 }, &id, attrs::FS)
            {
                return Err(errno::EACCES);
            }
        }
        let description = regular_file::adopt_kernel(data.as_fd(), 0)?;
        Self::from_descriptor(data.as_fd(), description)
    }
    pub fn descriptor(&self) -> BorrowedFd<'_> {
        self.data.as_fd()
    }
    pub fn identity(&self) -> Identity {
        self.identity
    }
    pub fn len(&self) -> Result<u64, Errno> {
        let mut stat: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstat(self.data.as_raw_fd(), &mut stat) } < 0 {
            return Err(errno::last());
        }
        Ok(stat.st_size as u64)
    }
    fn check_read(&self, offset: u64, len: usize) -> Result<(), Errno> {
        if offset > i64::MAX as u64 || offset.checked_add(len as u64).is_none() {
            return Err(errno::EINVAL);
        }
        if Identity::from_fd(self.data.as_fd()).map_err(io)? != self.identity {
            return Err(errno::EIO);
        }
        Ok(())
    }

    pub fn read_at(&self, buffer: &mut [u8], offset: u64) -> Result<usize, Errno> {
        self.check_read(offset, buffer.len())?;
        if let Some(proof) = &self.proof {
            let bytes = proof
                .verify_range(&self.data, offset, buffer.len())
                .map_err(|_| errno::EIO)?;
            buffer[..bytes.len()].copy_from_slice(&bytes);
            return Ok(bytes.len());
        }
        // SAFETY: the destination is the caller's writable slice.
        unsafe { self.pread(buffer.as_mut_ptr(), buffer.len(), offset) }
    }

    unsafe fn pread(&self, dst: *mut u8, len: usize, offset: u64) -> Result<usize, Errno> {
        let size = unsafe { libc::pread(self.data.as_raw_fd(), dst.cast(), len, offset as i64) };
        if size < 0 {
            Err(errno::last())
        } else {
            Ok(size as usize)
        }
    }

    /// Fill a fresh mapping, authenticating protected bytes before publication.
    ///
    /// # Safety
    /// The caller owns a writable range of `len` bytes at `dst` and must
    /// discard the entire mapping if a read fails.
    pub(super) unsafe fn fill_mapping(
        &self,
        dst: *mut u8,
        len: usize,
        offset: u64,
    ) -> Result<(), Errno> {
        if len == 0 {
            return Ok(());
        }
        if self.proof.is_some() {
            let bytes = self.read_exact_vec(offset, len)?;
            unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), dst, len) };
            return Ok(());
        }
        unsafe { self.pread_exact(dst, len, offset) }
    }

    unsafe fn pread_exact(&self, dst: *mut u8, len: usize, offset: u64) -> Result<(), Errno> {
        debug_assert!(self.proof.is_none());
        let mut done = 0;
        while done < len {
            let at = offset + done as u64;
            self.check_read(at, len - done)?;
            let count = unsafe { self.pread(dst.add(done), len - done, at)? };
            if count == 0 {
                return Err(errno::EIO);
            }
            done += count;
        }
        Ok(())
    }

    pub fn read_exact_at(&self, buffer: &mut [u8], offset: u64) -> Result<(), Errno> {
        buffer.copy_from_slice(&self.read_exact_vec(offset, buffer.len())?);
        Ok(())
    }

    /// Keep authenticated output owned until the entire read succeeds.
    pub(crate) fn read_exact_vec(&self, offset: u64, len: usize) -> Result<Vec<u8>, Errno> {
        if len == 0 {
            return Ok(Vec::new());
        }
        if let Some(proof) = &self.proof {
            self.check_read(offset, len)?;
            let bytes = proof
                .verify_range(&self.data, offset, len)
                .map_err(|_| errno::EIO)?;
            return (bytes.len() == len).then_some(bytes).ok_or(errno::EIO);
        }
        let mut bytes = vec![0; len];
        // SAFETY: only this allocation is written, and it is dropped on error.
        unsafe { self.pread_exact(bytes.as_mut_ptr(), len, offset)? };
        Ok(bytes)
    }

    pub fn protected(&self) -> bool {
        self.proof.is_some()
    }
    pub fn mapping_source(
        &self,
        extent: Option<(u64, u64)>,
    ) -> Result<Option<Arc<super::verity_pager::Source>>, Errno> {
        let Some(proof) = &self.proof else {
            return Ok(None);
        };
        Ok(Some(Arc::new(super::verity_pager::Source {
            data: self.data.try_clone().map_err(io)?,
            proof: Some(proof.clone()),
            description: self.description.clone(),
            cache: super::verity_pager::MappingCache::runtime().map_err(io)?,
            extent,
            derivative: None,
        })))
    }
}
use std::os::unix::ffi::OsStrExt;

impl AsRawFd for VerifiedSource {
    fn as_raw_fd(&self) -> i32 {
        self.data.as_raw_fd()
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs::{self, File},
        os::unix::fs::FileExt,
    };
    #[test]
    fn fresh_mapping_reads_only_the_requested_range_and_rejects_short_reads() {
        let root = aim_paths::scratch_dir("aim-source-mapping");
        let path = root.join("data");
        fs::write(&path, b"0123456789").unwrap();
        let file = File::open(&path).unwrap();
        let source = VerifiedSource::from_descriptor(file.as_fd(), None).unwrap();
        let mut mapping = [0u8; 16];
        // SAFETY: each read fits in this private array, discarded on error.
        unsafe { source.fill_mapping(mapping.as_mut_ptr(), 7, 3) }.unwrap();
        assert_eq!(&mapping[..7], b"3456789");
        assert_eq!(&mapping[7..], &[0; 9]);
        assert_eq!(
            unsafe { source.fill_mapping(mapping.as_mut_ptr(), 8, 3) },
            Err(errno::EIO)
        );
        let mut existing = [91; 8];
        assert_eq!(source.read_exact_at(&mut existing, 3), Err(errno::EIO));
        assert_eq!(existing, [91; 8]);
        assert_eq!(
            source.read_exact_at(&mut existing, u64::MAX),
            Err(errno::EINVAL)
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn protected_kernel_reads_keep_buffer_unchanged_on_actual_corruption() {
        let root = aim_paths::scratch_dir("aim-verified-source");
        fs::write(root.join("data"), vec![37; 8192]).unwrap();
        let file = File::open(root.join("data")).unwrap();
        let store = Arc::new(
            aim_storage::fsverity::Store::new(&root.join("proof"), &root.join("runtime")).unwrap(),
        );
        let admission = store.lock_inode(&file).unwrap();
        let guard = admission.begin_enable().unwrap();
        drop(admission);
        let prepared = guard
            .build(
                aim_storage::fsverity::BuildOptions::new(1, 4096, vec![], 16384, 4096).unwrap(),
                &[],
                || false,
            )
            .unwrap();
        drop(guard.commit(prepared).unwrap());
        let identity = Identity::from_fd(file.as_fd()).unwrap();
        let proof = Arc::new(store.lookup(identity).unwrap().unwrap());
        let source =
            VerifiedSource::from_proof(PrivateFd::adopt(file.into()).unwrap(), proof).unwrap();
        let mut buffer = [0; 64];
        source.read_exact_at(&mut buffer, 4070).unwrap();
        assert_eq!(buffer, [37; 64]);
        File::options()
            .write(true)
            .open(root.join("data"))
            .unwrap()
            .write_all_at(&[99], 4100)
            .unwrap();
        buffer.fill(81);
        assert_eq!(source.read_exact_at(&mut buffer, 4070), Err(errno::EIO));
        assert_eq!(buffer, [81; 64]);
        // The corrupt second block must not expose even the valid prefix.
        assert_eq!(
            unsafe { source.fill_mapping(buffer.as_mut_ptr(), buffer.len(), 4070) },
            Err(errno::EIO)
        );
        assert_eq!(buffer, [81; 64]);
        assert!(source.protected());
        drop(source);
        fs::remove_dir_all(root).unwrap();
    }
}
