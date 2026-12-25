//! Darwin anonymous memory. The kernel retains the generated name in
//! PROC_PIDFDPSHMINFO across dup, fork and descriptor transfer after unlink.
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::{ffi::CString, fs::File, io};

use crate::private_fd::PrivateFd;

pub fn create(prefix: &str, len: u64) -> io::Result<File> {
    let length = i64::try_from(len).map_err(|_| io::ErrorKind::InvalidInput)?;
    let nonce = unsafe { (libc::arc4random() as u64) << 32 | libc::arc4random() as u64 };
    let name = CString::new(format!("/{prefix}-{nonce:016x}"))?;
    let fd = unsafe {
        libc::shm_open(
            name.as_ptr(),
            libc::O_RDWR | libc::O_CREAT | libc::O_EXCL,
            0o600,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let file = unsafe { File::from_raw_fd(fd) };
    if unsafe { libc::shm_unlink(name.as_ptr()) } < 0 || unsafe { libc::ftruncate(fd, length) } < 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(file)
}
#[repr(C)]
struct Info {
    open_flags: u32,
    status: u32,
    offset: i64,
    kind: i32,
    guard_flags: u32,
    stat: libc::vinfo_stat,
    address: u64,
    name: [u8; 1024],
}
fn info(fd: i32) -> Option<Info> {
    let mut info: Info = unsafe { std::mem::zeroed() };
    let size = size_of::<Info>() as i32;
    if unsafe { libc::proc_pidfdinfo(libc::getpid(), fd, 5, (&mut info as *mut Info).cast(), size) }
        != size
    {
        return None;
    }
    Some(info)
}
/// Whether another descriptor, of any process, refers to `fd`'s open file.
pub fn shared(fd: i32) -> Option<bool> {
    const PROC_FP_SHARED: u32 = 1;
    Some(info(fd)?.status & PROC_FP_SHARED != 0)
}
pub fn name(fd: i32) -> Option<String> {
    let info = info(fd)?;
    let name = std::ffi::CStr::from_bytes_until_nul(&info.name)
        .ok()?
        .to_str()
        .ok()?;
    Some(name.to_owned())
}
pub fn identity(fd: i32, prefix: &str) -> Option<u64> {
    let name = name(fd)?;
    let nonce = name
        .strip_prefix('/')?
        .strip_prefix(prefix)?
        .strip_prefix('-')?;
    (nonce.len() == 16)
        .then(|| u64::from_str_radix(nonce, 16).ok())
        .flatten()
}
pub struct View(*mut u8, usize);
impl View {
    /// The `len` bytes of this user's shared memory `name`, zero when new.
    /// It lasts until the Mac restarts.
    pub fn named(name: &std::ffi::CStr, len: usize) -> io::Result<Self> {
        let fd = PrivateFd::allocate(|| {
            // SAFETY: a C string; the result is a new descriptor.
            let fd = unsafe { libc::shm_open(name.as_ptr(), libc::O_RDWR | libc::O_CREAT, 0o600) };
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(unsafe { OwnedFd::from_raw_fd(fd) })
        })?;
        // Darwin sizes shared memory once, and refuses whoever comes later.
        // SAFETY: our descriptor.
        let sized = unsafe { libc::ftruncate(fd.as_raw_fd(), len as i64) } == 0;
        let error = io::Error::last_os_error();
        if !sized && error.raw_os_error() != Some(libc::EINVAL) {
            return Err(error);
        }
        Self::map(fd.as_raw_fd(), 0, len)
    }
    pub fn map(fd: i32, off: u64, len: usize) -> io::Result<Self> {
        let p = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd,
                off as i64,
            )
        };
        if p == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        Ok(Self(p.cast(), len))
    }
    pub fn ptr(&self) -> *mut u8 {
        self.0
    }
}
impl Drop for View {
    fn drop(&mut self) {
        unsafe {
            libc::munmap(self.0.cast(), self.1);
        }
    }
}
