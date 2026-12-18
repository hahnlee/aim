//! Daemon-owned executable memfd extents shared by independent clients.
pub mod open;
use crate::{
    mach::{self, Received},
    server::ControlReply,
    wire,
};
use aim_binder_driver::{Errno, errno};
use std::collections::HashMap;

/// A sparse vnode can still have dirty pages in the unified buffer cache.
/// Query residency without faulting them in or forcing writeback. Check
/// allocation last to catch pages written back and evicted during the scan.
/// On any uncertainty, seed the Mach object through the normal read path.
pub fn holds_data(fd: i32, len: u64) -> bool {
    const PAGE: u64 = 16384;
    if len == 0 {
        return false;
    }
    let allocated = || {
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        unsafe { libc::fstat(fd, &mut st) != 0 || st.st_blocks != 0 || st.st_size as u64 != len }
    };
    if allocated() {
        return true;
    }
    // SAFETY: a temporary read-only view of the pinned source descriptor.
    let base = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            len as usize,
            libc::PROT_READ,
            libc::MAP_SHARED,
            fd,
            0,
        )
    };
    if base == libc::MAP_FAILED {
        return true;
    }
    let mut pages = [0 as libc::c_char; 512];
    let mut offset = 0;
    let mut resident = false;
    while offset < len {
        let bytes = (len - offset).min(PAGE * pages.len() as u64);
        // SAFETY: page-aligned range within the view, one byte per page.
        if unsafe {
            libc::mincore(
                base.add(offset as usize),
                bytes as usize,
                pages.as_mut_ptr(),
            )
        } != 0
            || pages[..bytes.div_ceil(PAGE) as usize]
                .iter()
                .any(|&v| v != 0)
        {
            resident = true;
            break;
        }
        offset += bytes;
    }
    unsafe { libc::munmap(base, len as usize) };
    resident || allocated()
}

// These entries own mutable data. Unlike the fixed-size file cache they
// must never be evicted while the open descriptions can still be passed.
pub(crate) struct Executable {
    path: std::ffi::CString,
    owner: Option<std::sync::Weak<std::os::fd::OwnedFd>>,
    entries: HashMap<u64, Extent>,
    seed_len: u64,
}
impl Executable {
    pub(crate) fn live(&self) -> bool {
        self.owner
            .as_ref()
            .is_none_or(|owner| owner.strong_count() != 0)
    }
}
struct Extent {
    writer: crate::regular_scm::FilePort,
    reader: crate::regular_scm::FilePort,
    base: u64,
}
impl Drop for Extent {
    fn drop(&mut self) {
        mach::unmap(self.base, wire::MEMFD_EXTENT_SIZE);
    }
}

pub(crate) fn executable_extent(
    req: &Received,
    registry: &open::Registry,
    live: &mut HashMap<[u8; 36], Executable>,
) -> Result<ControlReply, Errno> {
    use std::os::fd::{FromRawFd, OwnedFd};
    let offset = u64::from_le_bytes(req.data.as_slice().try_into().map_err(|_| wire::EPROTO)?);
    let len = wire::MEMFD_EXTENT_SIZE;
    if req.ports.len() != 1
        || offset > i64::MAX as u64
        || (req.id == wire::MEMFD_EXTENT && (offset % len != 0 || offset > i64::MAX as u64 - len))
    {
        return Err(errno::EINVAL);
    }
    let raw = mach::port_to_fd(req.ports[0]).ok_or(errno::EBADF)?;
    let _owner = unsafe { OwnedFd::from_raw_fd(raw) };
    let native = registry.lookup(raw);
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    let mut seals = 0;
    let (key, flags, writable) = if let Some((data, access)) = &native {
        use std::sync::atomic::Ordering::Acquire;
        let mut key = [0; 36];
        key[..8].copy_from_slice(b"AIMMEMFD");
        open::init(data, 0, |p| {
            let h = unsafe { &*p.cast::<open::Header>() };
            // The retained weak reference prevents reuse of this allocation.
            key[8..16].copy_from_slice(&(std::sync::Arc::as_ptr(data) as u64).to_le_bytes());
            st.st_size = h.len.load(Acquire) as i64;
            seals = h.seals.load(Acquire);
        })?;
        (key, *access, *access != 0 && seals & 24 == 0)
    } else {
        let flags = unsafe { libc::fcntl(raw, libc::F_GETFL) };
        let mut writable = flags & libc::O_ACCMODE == libc::O_RDWR;

        if unsafe { libc::fstat(raw, &mut st) } != 0
            || st.st_nlink != 1
            || st.st_flags & (libc::UF_NODUMP | libc::UF_HIDDEN | libc::UF_OPAQUE)
                != libc::UF_NODUMP | libc::UF_HIDDEN
            || st.st_mode & 0o111 == 0
            || flags < 0
            || flags & libc::O_ACCMODE == libc::O_WRONLY
        {
            return Err(errno::EBADF);
        }
        for name in [c"dev.aim.memfd.seal.8", c"dev.aim.memfd.seal.10"] {
            if unsafe { libc::fgetxattr(raw, name.as_ptr(), std::ptr::null_mut(), 0, 0, 0) } >= 0 {
                writable = false;
            } else if std::io::Error::last_os_error().raw_os_error() != Some(libc::ENOATTR) {
                return Err(errno::EPERM);
            }
        }
        let key = crate::regular_file::identity_from_stat(&st).map_err(|_| errno::EINVAL)?;
        (key, flags, writable)
    };
    if req.id == wire::MEMFD_TRUNCATE {
        if flags & libc::O_ACCMODE == libc::O_RDONLY || offset > st.st_size as u64 {
            return Err(errno::EBADF);
        }
        if seals & 2 != 0
            || (native.is_none()
                && (unsafe {
                    libc::fgetxattr(
                        raw,
                        c"dev.aim.memfd.seal.2".as_ptr(),
                        std::ptr::null_mut(),
                        0,
                        0,
                        0,
                    )
                } >= 0
                    || std::io::Error::last_os_error().raw_os_error() != Some(libc::ENOATTR)))
        {
            return Err(errno::EPERM);
        }
        let Some(item) = live.get_mut(&key) else {
            return if native.is_some() {
                Ok((vec![], vec![]))
            } else {
                Err(errno::EBADF)
            };
        };
        if native.is_none() && unsafe { libc::ftruncate(raw, offset as i64) } < 0 {
            return Err(5);
        }
        item.seed_len = item.seed_len.min(offset);
        // Clear every distributed alias, even segments the caller never mapped.
        for (&start, extent) in &item.entries {
            let from = offset.saturating_sub(start);
            let to = (st.st_size as u64).saturating_sub(start).min(len);
            if from < to {
                unsafe {
                    std::ptr::write_bytes((extent.base + from) as *mut u8, 0, (to - from) as usize)
                };
            }
        }
        return Ok((vec![], vec![]));
    }
    if !live.contains_key(&key) {
        // Do not retain a duplicate descriptor: its flock would prevent
        // the last-close sweep from ever reclaiming the object.
        live.retain(|id, item| {
            if let Some(owner) = &item.owner {
                return owner.strong_count() != 0;
            }
            let mut stat: libc::stat = unsafe { std::mem::zeroed() };
            if unsafe { libc::lstat(item.path.as_ptr(), &mut stat) } != 0 {
                return std::io::Error::last_os_error().raw_os_error() != Some(libc::ENOENT);
            }
            crate::regular_file::identity_from_stat(&stat).ok().as_ref() == Some(id)
        });
        let mut path = [0u8; libc::PATH_MAX as usize];
        if native.is_none() && unsafe { libc::fcntl(raw, libc::F_GETPATH, path.as_mut_ptr()) } < 0 {
            return Err(errno::EBADF);
        }
        let path = std::ffi::CStr::from_bytes_until_nul(&path)
            .map_err(|_| errno::EINVAL)?
            .to_owned();
        let seed_len = if native.is_none() && holds_data(raw, st.st_size as u64) {
            st.st_size as u64
        } else {
            0
        };
        live.insert(
            key,
            Executable {
                path,
                owner: native
                    .as_ref()
                    .map(|(data, _)| std::sync::Arc::downgrade(data)),
                entries: HashMap::new(),
                seed_len,
            },
        );
    }
    let item = live.get_mut(&key).unwrap();
    if let std::collections::hash_map::Entry::Vacant(slot) = item.entries.entry(offset) {
        let (port, base) = mach::executable_entry(len).map_err(|_| errno::ENOMEM)?;
        let right = crate::regular_scm::FilePort::new(port);
        let bytes = item
            .seed_len
            .min(st.st_size as u64)
            .saturating_sub(offset)
            .min(len);
        let mut done = 0;
        while done < bytes {
            // SAFETY: the new extent has not yet been published.
            let n = unsafe {
                libc::pread(
                    raw,
                    (base + done) as *mut _,
                    (bytes - done) as usize,
                    (offset + done) as i64,
                )
            };
            if n < 0 && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            if n <= 0 {
                mach::unmap(base, len);
                return Err(5);
            }
            done += n as u64;
        }
        let rx = libc::PROT_READ | libc::PROT_EXEC;
        if unsafe { libc::mprotect(base as *mut _, len as usize, rx) } != 0 {
            mach::unmap(base, len);
            return Err(errno::EPERM);
        }
        let reader = mach::share_pages(base, len, rx);
        let Ok(reader) = reader else {
            mach::unmap(base, len);
            return Err(errno::ENOMEM);
        };
        let reader = crate::regular_scm::FilePort::new(reader);
        if unsafe {
            libc::mprotect(
                base as *mut _,
                len as usize,
                libc::PROT_READ | libc::PROT_WRITE,
            )
        } != 0
        {
            mach::unmap(base, len);
            return Err(errno::EPERM);
        }
        slot.insert(Extent {
            writer: right,
            reader,
            base,
        });
    }
    let Extent { writer, reader, .. } = &item.entries[&offset];
    let port = if writable { writer } else { reader };
    Ok((
        vec![(port.as_port(), mach::COPY_SEND)],
        vec![writable as u8],
    ))
}
