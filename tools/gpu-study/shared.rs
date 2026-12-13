// Private readback and upload mappings per connection. The server unlinks its
// temporary name as soon as the client acknowledges opening it.
use std::{
    ffi::{c_char, c_void},
    io,
    os::fd::{AsRawFd, FromRawFd, OwnedFd},
};
pub const LIMIT: usize = 4096 * 4096 * 4;
unsafe extern "C" {
    pub fn shm_unlink(name: *const c_char) -> i32;
    fn shm_open(name: *const c_char, flags: i32, ...) -> i32;
    fn mmap(
        addr: *mut c_void,
        len: usize,
        prot: i32,
        flags: i32,
        fd: i32,
        offset: i64,
    ) -> *mut c_void;
    fn munmap(addr: *mut c_void, len: usize) -> i32;
}
pub struct Mapping(usize);
impl Mapping {
    pub fn open(name: &[u8; 28], create: bool, upload: bool) -> io::Result<Self> {
        assert_eq!(name[27], 0);
        // SAFETY: the generated name is NUL terminated. Darwin O_RDWR,
        // O_CREAT and O_EXCL for the owner, O_RDONLY for the reader.
        let prot = if create != upload { 3 } else { 1 };
        unsafe {
            let fd = shm_open(
                name.as_ptr().cast(),
                if create {
                    0xa02
                } else if upload {
                    2
                } else {
                    0
                },
                0o600i32,
            );
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            let fd = OwnedFd::from_raw_fd(fd);
            if create {
                let file = std::fs::File::from(fd);
                let result = file
                    .set_len(LIMIT as u64)
                    .and_then(|_| Self::map(file.as_raw_fd(), prot));
                if result.is_err() {
                    shm_unlink(name.as_ptr().cast());
                }
                return result;
            }
            Self::map(fd.as_raw_fd(), prot)
        }
    }
    fn map(fd: i32, prot: i32) -> io::Result<Self> {
        // SAFETY: map the entire shared object while the fd is live.
        let p = unsafe { mmap(std::ptr::null_mut(), LIMIT, prot, 1, fd, 0) };
        if p as isize == -1 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self(p as usize))
    }
    pub fn ptr(&self) -> *mut u8 {
        self.0 as *mut u8
    }
}
impl Drop for Mapping {
    fn drop(&mut self) {
        // SAFETY: this mapping uniquely owns its virtual range.
        unsafe {
            munmap(self.ptr().cast(), LIMIT);
        }
    }
}
