//! Anonymous POSIX shared memory retained by descriptors and mappings.
use crate::errno::{self, Errno};
use std::os::fd::OwnedFd;
pub(super) fn create(len: usize) -> Result<OwnedFd, Errno> {
    aim_storage::shm::create("aimshm", len as u64)
        .map(Into::into)
        .map_err(|e| errno::from_darwin(e.raw_os_error().unwrap_or(libc::EIO)))
}
