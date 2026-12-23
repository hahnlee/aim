//! The open description of a synthetic file: a shared-memory object that
//! names the file and holds the flags and position. Its last descriptor
//! releases it, including after fork, exec or SCM_RIGHTS, and a runtime
//! that receives one recognizes it by its header.
use super::ProcessLock;
use crate::shm::{self, View};
use std::{
    fs::File,
    io,
    os::{fd::AsRawFd, unix::ffi::OsStrExt},
    path::Path,
    sync::atomic::{AtomicI32, AtomicI64, AtomicU64, Ordering::Relaxed},
};

pub const PAGE: usize = 16384;
/// A control, whose directory holds its value.
pub const CONTROL: u64 = u64::from_le_bytes(*b"AIMctl01");
const _: () = assert!(size_of::<Header>() <= PAGE);

#[repr(C)]
pub struct Header {
    pub magic: u64,
    pub size: u64,
    pub offset: AtomicI64,
    /// The host's open flags.
    pub flags: AtomicI32,
    pub length: u32,
    pub path: [u8; libc::PATH_MAX as usize],
    pub owner_len: u32,
    pub reply: AtomicU64,
    pub reply_kind: AtomicI32,
    pub position: ProcessLock,
}

impl Header {
    /// Where the owner's record and the contents start. Page-sized contents
    /// lie on a page of their own, which can be mapped.
    pub fn payload_start(&self) -> usize {
        if self.size == PAGE as u64 && self.owner_len == 0 {
            PAGE
        } else {
            size_of::<Header>()
        }
    }
}

/// Opens control `host` for a process that is yet to start.
pub fn control(host: &Path, flags: i32) -> io::Result<File> {
    super::attrs(host)?;
    Ok(create(CONTROL, host, flags, &[], &[])?.0)
}

/// An open description of kind `magic`, with the mapping of its object.
pub fn create(
    magic: u64,
    host: &Path,
    flags: i32,
    owner: &[u8],
    data: &[u8],
) -> io::Result<(File, View)> {
    let path = host.as_os_str().as_bytes();
    if path.len() >= libc::PATH_MAX as usize {
        return Err(io::Error::from_raw_os_error(libc::ENAMETOOLONG));
    }
    let owner_len = owner
        .len()
        .try_into()
        .map_err(|_| io::Error::from_raw_os_error(libc::E2BIG))?;
    let len = (size_of::<Header>() + owner.len() + data.len()).next_multiple_of(PAGE);
    let file = shm::create("aimshm", len as u64)?;
    let map = View::map(file.as_raw_fd(), 0, len)?;
    // SAFETY: newly created zeroed memory, not yet published; the payload
    // follows the header in it.
    unsafe {
        let h = &mut *map.ptr().cast::<Header>();
        h.magic = magic;
        h.size = data.len() as u64;
        h.owner_len = owner_len;
        h.flags.store(flags, Relaxed);
        h.length = path.len() as u32;
        h.path[..path.len()].copy_from_slice(path);
        let payload = map.ptr().add(h.payload_start());
        std::ptr::copy_nonoverlapping(owner.as_ptr(), payload, owner.len());
        std::ptr::copy_nonoverlapping(data.as_ptr(), payload.add(owner.len()), data.len());
    }
    Ok((file, map))
}
