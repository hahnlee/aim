//! Anonymous POSIX shared memory retained by descriptors and mappings.
use crate::errno::{self, Errno};
use std::{
    ffi::CString,
    os::fd::{FromRawFd, OwnedFd},
};

pub(super) fn create(len: usize) -> Result<OwnedFd, Errno> {
    let nonce = unsafe { libc::arc4random() as u64 | ((libc::arc4random() as u64) << 32) };
    let name = CString::new(format!("/aimshm-{nonce:016x}")).unwrap();
    let fd = unsafe {
        libc::shm_open(
            name.as_ptr(),
            libc::O_RDWR | libc::O_CREAT | libc::O_EXCL,
            0o600,
        )
    };
    if fd < 0 {
        return Err(errno::last());
    }
    let owned = unsafe { OwnedFd::from_raw_fd(fd) };
    if unsafe { libc::shm_unlink(name.as_ptr()) } < 0
        || unsafe { libc::ftruncate(fd, len as i64) } < 0
    {
        return Err(errno::last());
    }
    Ok(owned)
}
