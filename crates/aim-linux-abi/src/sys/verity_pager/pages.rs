//! Page contents: a verified source, its rewritten pages and composed
//! mappings.

use super::*;

#[repr(C)]
#[derive(Default)]
struct PageInfo {
    disposition: i32,
    ref_count: i32,
    object_id: u64,
    pub(super) offset: u64,
    depth: i32,
    padding: i32,
}

unsafe extern "C" {
    fn mach_vm_page_info(
        task: u32,
        address: u64,
        flavor: i32,
        info: *mut PageInfo,
        count: *mut u32,
    ) -> i32;
}

pub(super) fn private_page_copied(address: u64) -> io::Result<bool> {
    let mut info = PageInfo::default();
    let mut count = (std::mem::size_of::<PageInfo>() / 4) as u32;
    if unsafe { mach_vm_page_info(crate::patch::vm::task(), address, 1, &mut info, &mut count) }
        != 0
    {
        return Err(io::Error::from_raw_os_error(libc::EIO));
    }
    Ok(info.disposition & 0x20 != 0)
}

pub struct Source {
    pub data: PrivateFd,
    pub proof: Option<Arc<Metadata>>,
    pub description: Option<Arc<crate::sys::regular_file::Description>>,
    pub cache: Arc<MappingCache>,
    pub extent: Option<(u64, u64)>,
    pub derivative: Option<Derivative>,
}

#[derive(Clone)]
pub enum Derivative {
    Artifact(Arc<crate::xrt::VerifiedArtifact>),
    Rewrite(Arc<RewritePages>),
    Composed(Arc<ComposedPages>),
}

impl Derivative {
    pub(super) fn binding(&self) -> &crate::xrt::DerivationBinding {
        match self {
            Self::Artifact(artifact) => &artifact.binding,
            Self::Rewrite(pages) => &pages.plan.binding,
            Self::Composed(pages) => &pages.rewrite.plan.binding,
        }
    }
    pub(super) fn digest(&self) -> &str {
        match self {
            Self::Artifact(artifact) => &artifact.binding.expected_output_sha256,
            Self::Rewrite(pages) => &pages.digest,
            Self::Composed(pages) => &pages.digest,
        }
    }
    pub(super) fn size(&self) -> u64 {
        match self {
            Self::Artifact(artifact) => artifact.bytes().len() as u64,
            Self::Rewrite(pages) => {
                pages.plan.binding.source_offset + pages.plan.binding.source_length
            }
            Self::Composed(pages) => pages.length,
        }
    }
}

pub struct RewritePages {
    pub(super) plan: Arc<crate::xrt::SitesRewritePlan>,
    pub(super) bias: u64,
    pub(super) words: Vec<(u64, u32)>,
    hash: Option<(u64, [u8; 32])>,
    pub(super) digest: String,
}

impl RewritePages {
    fn sites(
        plan: &crate::xrt::SitesRewritePlan,
        bias: u64,
    ) -> io::Result<Vec<(u64, u64, crate::a64::Kind, u32)>> {
        let header = crate::elf::parse_header(plan.original_bytes())
            .map_err(|_| io::Error::from_raw_os_error(libc::ENOEXEC))?;
        let loads = crate::elf::parse_phdrs(plan.original_bytes(), &header)
            .map_err(|_| io::Error::from_raw_os_error(libc::ENOEXEC))?;
        plan.sites
            .sites
            .iter()
            .map(|&(offset, kind, rt)| {
                let segment = loads
                    .iter()
                    .find(|segment| {
                        segment.p_type == crate::elf::PT_LOAD
                            && offset >= segment.p_offset
                            && offset
                                .checked_add(4)
                                .is_some_and(|end| end <= segment.p_offset + segment.p_filesz)
                    })
                    .ok_or_else(|| io::Error::from_raw_os_error(libc::ENOEXEC))?;
                Ok((
                    offset,
                    bias + segment.p_vaddr + offset - segment.p_offset,
                    kind,
                    rt,
                ))
            })
            .collect()
    }
    pub fn prepare(
        plan: Arc<crate::xrt::SitesRewritePlan>,
        bias: u64,
        lo: u64,
        hi: u64,
    ) -> io::Result<(Arc<Self>, crate::patch::PatchStats)> {
        let sites = Self::sites(&plan, bias)?;
        let targets: Vec<_> = sites
            .iter()
            .map(|&(_, address, kind, rt)| (address, kind, rt))
            .collect();
        let (prepared, stats) = crate::patch::prepare_rewrite_sites(&targets, lo, hi, true);
        let prepared: std::collections::BTreeMap<_, _> = prepared.into_iter().collect();
        let words = sites
            .iter()
            .map(|&(offset, address, _, _)| {
                prepared
                    .get(&address)
                    .copied()
                    .map(|word| (offset, word))
                    .ok_or_else(|| io::Error::from_raw_os_error(libc::EIO))
            })
            .collect::<io::Result<Vec<_>>>()?;
        Ok((Arc::new(Self::restore(plan, bias, words)?), stats))
    }
    pub(super) fn restore(
        plan: Arc<crate::xrt::SitesRewritePlan>,
        bias: u64,
        words: Vec<(u64, u32)>,
    ) -> io::Result<Self> {
        let sites = Self::sites(&plan, bias)?;
        if sites.len() != words.len() {
            return Err(io::Error::from_raw_os_error(libc::EIO));
        }
        let mut patched = plan.original_bytes().to_vec();
        for (&(offset, address, kind, rt), &(word_offset, word)) in sites.iter().zip(&words) {
            if offset != word_offset
                || !crate::patch::validate_prepared_word(address, kind, rt, word)
            {
                return Err(io::Error::from_raw_os_error(libc::EIO));
            }
            let start =
                usize::try_from(offset).map_err(|_| io::Error::from_raw_os_error(libc::EIO))?;
            patched
                .get_mut(start..start + 4)
                .ok_or_else(|| io::Error::from_raw_os_error(libc::EIO))?
                .copy_from_slice(&word.to_le_bytes());
        }
        let hash = plan.sites.fips.as_ref().map(|module| {
            let hash = module.digest_of(&patched);
            module.reinject(&mut patched);
            (plan.binding.source_offset + module.hash_offset, hash)
        });
        let digest = crate::xlate::sha256_hex(&patched);
        Ok(Self {
            plan,
            bias,
            words,
            hash,
            digest,
        })
    }
    pub(super) fn apply(&self, offset: u64, bytes: &mut [u8]) -> io::Result<()> {
        for &(at, word) in &self.words {
            let at = self.plan.binding.source_offset + at;
            if at >= offset && at < offset + bytes.len() as u64 {
                let start = (at - offset) as usize;
                bytes
                    .get_mut(start..start + 4)
                    .ok_or_else(|| io::Error::from_raw_os_error(libc::EIO))?
                    .copy_from_slice(&word.to_le_bytes());
            }
        }
        if let Some((at, hash)) = self.hash {
            let lo = at.max(offset);
            let hi = (at + 32).min(offset + bytes.len() as u64);
            if lo < hi {
                bytes[(lo - offset) as usize..(hi - offset) as usize]
                    .copy_from_slice(&hash[(lo - at) as usize..(hi - at) as usize]);
            }
        }
        Ok(())
    }
}

pub struct ComposedPages {
    pub(super) rewrite: Arc<RewritePages>,
    loads: Vec<crate::elf::Phdr>,
    pub(super) lo: u64,
    pub(super) length: u64,
    pub(super) protections: Vec<i32>,
    pub(super) digest: String,
}

impl ComposedPages {
    pub fn new(rewrite: Arc<RewritePages>) -> io::Result<Arc<Self>> {
        let bytes = rewrite.plan.original_bytes();
        let header = crate::elf::parse_header(bytes)
            .map_err(|_| io::Error::from_raw_os_error(libc::ENOEXEC))?;
        let loads: Vec<_> = crate::elf::parse_phdrs(bytes, &header)
            .map_err(|_| io::Error::from_raw_os_error(libc::ENOEXEC))?
            .into_iter()
            .filter(|load| load.p_type == crate::elf::PT_LOAD)
            .collect();
        let lo = loads
            .iter()
            .map(|load| load.p_vaddr & !(PAGE - 1))
            .min()
            .ok_or_else(|| io::Error::from_raw_os_error(libc::ENOEXEC))?;
        let hi = loads
            .iter()
            .map(|load| {
                load.p_vaddr
                    .checked_add(load.p_memsz)
                    .and_then(|end| end.checked_add(PAGE - 1))
                    .map(|end| end & !(PAGE - 1))
            })
            .collect::<Option<Vec<_>>>()
            .ok_or_else(|| io::Error::from_raw_os_error(libc::ENOEXEC))?
            .into_iter()
            .max()
            .unwrap();
        let length = hi
            .checked_sub(lo)
            .ok_or_else(|| io::Error::from_raw_os_error(libc::ENOEXEC))?;
        let mut protections = vec![
            0;
            usize::try_from(length / PAGE)
                .map_err(|_| io::Error::from_raw_os_error(libc::ENOMEM))?
        ];
        let mut recipe = Vec::new();
        recipe.extend_from_slice(rewrite.digest.as_bytes());
        recipe.extend_from_slice(&rewrite.bias.to_le_bytes());
        for load in &loads {
            if load.p_filesz > load.p_memsz
                || load
                    .p_offset
                    .checked_add(load.p_filesz)
                    .is_none_or(|end| end > bytes.len() as u64)
            {
                return Err(io::Error::from_raw_os_error(libc::ENOEXEC));
            }
            for value in [
                load.p_offset,
                load.p_vaddr,
                load.p_filesz,
                load.p_memsz,
                load.p_flags as u64,
            ] {
                recipe.extend_from_slice(&value.to_le_bytes());
            }
            let mut protection = 0;
            if load.p_flags & crate::elf::PF_R != 0 {
                protection |= libc::PROT_READ;
            }
            if load.p_flags & crate::elf::PF_W != 0 {
                protection |= libc::PROT_WRITE;
            }
            if load.p_flags & crate::elf::PF_X != 0 {
                protection |= libc::PROT_EXEC;
            }
            let mut page = load.p_vaddr & !(PAGE - 1);
            while page < load.p_vaddr + load.p_memsz {
                protections[((page - lo) / PAGE) as usize] |= protection;
                page += PAGE;
            }
        }
        Ok(Arc::new(Self {
            rewrite,
            loads,
            lo,
            length,
            protections,
            digest: crate::xlate::sha256_hex(&recipe),
        }))
    }
    pub(super) fn page(
        &self,
        data: &PrivateFd,
        proof: &Metadata,
        offset: u64,
    ) -> io::Result<Vec<u8>> {
        let start = self
            .lo
            .checked_add(offset)
            .ok_or_else(|| io::Error::from_raw_os_error(libc::EIO))?;
        let end = start + PAGE;
        let mut page = vec![0; PAGE as usize];
        for load in &self.loads {
            let lo = start.max(load.p_vaddr);
            let hi = end.min(load.p_vaddr + load.p_filesz);
            if lo >= hi {
                continue;
            }
            let file_offset =
                self.rewrite.plan.binding.source_offset + load.p_offset + lo - load.p_vaddr;
            let mut bytes = proof
                .verify_range(data, file_offset, (hi - lo) as usize)
                .map_err(|_| io::Error::from_raw_os_error(libc::EIO))?;
            if bytes.len() != (hi - lo) as usize {
                return Err(io::Error::from_raw_os_error(libc::EIO));
            }
            self.rewrite.apply(file_offset, &mut bytes)?;
            page[(lo - start) as usize..(hi - start) as usize].copy_from_slice(&bytes);
        }
        Ok(page)
    }
}

pub struct MappingCache {
    directory: std::path::PathBuf,
}

impl MappingCache {
    pub fn new(directory: &std::path::Path) -> io::Result<Self> {
        std::fs::create_dir_all(directory)?;
        Ok(Self {
            directory: std::fs::canonicalize(directory)?,
        })
    }
    pub fn runtime() -> io::Result<Arc<Self>> {
        // The VFS runtime is fixed for this process. Share the directory
        // path only after successful creation. Page verification stays per fault.
        static CACHE: std::sync::OnceLock<Arc<MappingCache>> = std::sync::OnceLock::new();
        if let Some(cache) = CACHE.get() {
            return Ok(cache.clone());
        }
        let runtime =
            crate::vfs::runtime_dir().ok_or_else(|| io::Error::from_raw_os_error(libc::ENODEV))?;
        let cache = Arc::new(Self::new(&runtime.join("fs-verity-page-cache"))?);
        Ok(CACHE.get_or_init(|| cache).clone())
    }
    pub(super) fn path(
        &self,
        source: &Source,
        offset: u64,
        valid: usize,
    ) -> io::Result<std::path::PathBuf> {
        let identity = source.identity()?;
        let digest = source.cache_digest()?;
        let digest: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
        Ok(self.directory.join(format!(
            "{}-{}-{offset:x}-{valid:x}-{digest}",
            identity.name(),
            if source.derivative.is_some() {
                "derived"
            } else {
                "original"
            }
        )))
    }
    pub(super) fn page(&self, source: &Source, offset: u64, bytes: &[u8]) -> io::Result<PrivateFd> {
        use std::io::Write;
        use std::os::fd::{AsRawFd, FromRawFd};
        use std::os::unix::fs::OpenOptionsExt;
        let path = self.path(source, offset, bytes.len())?;
        let mut binding = [0u8; PAGE as usize];
        binding[..8].copy_from_slice(if source.derivative.is_some() {
            b"AIMVPG02"
        } else {
            b"AIMVPG01"
        });
        binding[8..44].copy_from_slice(&source.identity()?.to_bytes());
        binding[44..52].copy_from_slice(&offset.to_le_bytes());
        binding[120..128].copy_from_slice(&(bytes.len() as u64).to_le_bytes());
        let digest = source.cache_digest()?;
        binding[52..56].copy_from_slice(&(digest.len() as u32).to_le_bytes());
        binding[56..56 + digest.len()].copy_from_slice(&digest);
        let lock = aim_storage::private_fd::PrivateFile::allocate(|| {
            std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
                .open(path.with_extension("lock"))
        })?;
        if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX) } != 0 {
            return Err(io::Error::last_os_error());
        }
        if !path.exists() {
            let temporary = path.with_extension(format!("{}.tmp", std::process::id()));
            let mut file = aim_storage::private_fd::PrivateFile::allocate(|| {
                std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .mode(0o600)
                    .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
                    .open(&temporary)
            })?;
            file.write_all(&binding)?;
            file.write_all(bytes)?;
            if bytes.len() < PAGE as usize {
                file.write_all(&vec![0; PAGE as usize - bytes.len()])?;
            }
            file.sync_all()?;
            drop(file);
            std::fs::rename(&temporary, &path)?;
        }
        let mut read = aim_storage::private_fd::PrivateFile::allocate(|| {
            std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
                .open(&path)
        })?;
        let mut actual = Vec::new();
        std::io::Read::read_to_end(&mut read, &mut actual)?;
        if actual.len() != PAGE as usize * 2
            || actual[..PAGE as usize] != binding
            || actual[PAGE as usize..PAGE as usize + bytes.len()] != *bytes
            || actual[PAGE as usize + bytes.len()..]
                .iter()
                .any(|byte| *byte != 0)
        {
            return Err(io::Error::from_raw_os_error(libc::EIO));
        }
        PrivateFd::allocate(|| {
            let path = std::ffi::CString::new(path.as_os_str().as_encoded_bytes())
                .map_err(|_| io::Error::from_raw_os_error(libc::EINVAL))?;
            let fd = unsafe {
                libc::open(
                    path.as_ptr(),
                    libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NOFOLLOW,
                )
            };
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) })
        })
    }
    pub(super) fn evict(&self, source: &Source, offset: u64) -> io::Result<()> {
        use std::os::{fd::AsRawFd, unix::fs::OpenOptionsExt};
        let path = self.path(
            source,
            offset,
            (PAGE as usize).min(
                source
                    .extent
                    .map_or(source.size(), |(_, end)| end)
                    .saturating_sub(offset) as usize,
            ),
        )?;
        let lock = aim_storage::private_fd::PrivateFile::allocate(|| {
            std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
                .open(path.with_extension("lock"))
        })?;
        if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX) } != 0 {
            return Err(io::Error::last_os_error());
        }
        match std::fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error),
        }
    }
}

impl Source {
    pub fn original(
        data: PrivateFd,
        proof: Option<Arc<Metadata>>,
        description: Option<Arc<crate::sys::regular_file::Description>>,
        cache: Arc<MappingCache>,
        extent: Option<(u64, u64)>,
    ) -> Self {
        Self {
            data,
            proof,
            description,
            cache,
            extent,
            derivative: None,
        }
    }
    pub fn with_derivative(
        mut self,
        artifact: Arc<crate::xrt::VerifiedArtifact>,
    ) -> io::Result<Self> {
        if self.identity()? != artifact.binding.original_identity || self.proof.is_none() {
            return Err(io::Error::from_raw_os_error(libc::EINVAL));
        }
        self.derivative = Some(Derivative::Artifact(artifact));
        Ok(self)
    }
    pub fn with_rewrite(mut self, pages: Arc<RewritePages>) -> io::Result<Self> {
        if self.identity()? != pages.plan.binding.original_identity || self.proof.is_none() {
            return Err(io::Error::from_raw_os_error(libc::EINVAL));
        }
        self.derivative = Some(Derivative::Rewrite(pages));
        Ok(self)
    }
    pub fn with_composed(mut self, pages: Arc<ComposedPages>) -> io::Result<Self> {
        if self.identity()? != pages.rewrite.plan.binding.original_identity
            || self.proof.is_none()
            || self.extent != Some((0, pages.length))
        {
            return Err(io::Error::from_raw_os_error(libc::EINVAL));
        }
        self.derivative = Some(Derivative::Composed(pages));
        Ok(self)
    }
    fn cache_digest(&self) -> io::Result<Vec<u8>> {
        if let Some(artifact) = &self.derivative {
            let digest = artifact.digest();
            if digest.len() != 64 {
                return Err(io::Error::from_raw_os_error(libc::EIO));
            }
            return (0..64)
                .step_by(2)
                .map(|at| {
                    u8::from_str_radix(&digest[at..at + 2], 16)
                        .map_err(|_| io::Error::from_raw_os_error(libc::EIO))
                })
                .collect();
        }
        Ok(self
            .proof
            .as_ref()
            .ok_or_else(|| io::Error::from_raw_os_error(libc::ENODATA))?
            .descriptor()
            .digest())
    }
    pub(super) fn size(&self) -> u64 {
        self.derivative.as_ref().map_or_else(
            || {
                self.proof
                    .as_ref()
                    .map_or(0, |proof| proof.descriptor().data_size())
            },
            |artifact| artifact.size(),
        )
    }
    pub fn identity(&self) -> io::Result<Identity> {
        Identity::from_fd(self.data.as_fd())
    }
}
