//! File offsets the layer keeps for the host (#3033).
//!
//! A program that seeks and reads a file in small steps (netbpfload parsing
//! ELF objects through stdio: an `lseek(SEEK_SET)`, an `lseek(SEEK_CUR)` and
//! a 4 KiB `read` per field) pays a Darwin syscall for each. While the
//! process is single-threaded and no other file descriptor anywhere refers
//! to a read-only regular file's open description (Darwin's
//! `PROC_FP_SHARED`), nothing but this thread can see or move its offset, so
//! the layer holds the offset itself: `lseek` sets it, `read` and `readv`
//! read at it and advance it. Only the mounted read-only root can reuse
//! bytes from a previous read.
//!
//! Every other syscall, and every host call, first writes the held offsets
//! back to their descriptions and stops holding them ([`release`]): only
//! the syscalls in [`keeps`] know the held offsets, and none of them shares a
//! description or uses another fd's offset. So a dup, fork, exec, `SCM_RIGHTS`
//! or binder transfer, a new thread, `sendfile` or `/proc/self/fd` reopen
//! finds the host offset exact. The next `lseek` takes the offset again
//! after checking the description is still unshared.

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};

/// Whether any offset is held; read on every syscall.
static HELD: AtomicBool = AtomicBool::new(false);
/// The held offsets, by fd; a few at a time, and none once the process has
/// a second thread.
struct Held {
    fd: i32,
    offset: i64,
    image_size: Option<usize>,
    mapping: Option<Mapping>,
    last_end: i64,
}

static OFFSETS: Mutex<Vec<Held>> = Mutex::new(Vec::new());
/// Nonzero for an fd whose description other descriptors refer to: the
/// host's offset is the one, and the description is not checked again.
static SHARED: [AtomicU8; super::fdtab::SLOW_FDS] =
    [const { AtomicU8::new(0) }; super::fdtab::SLOW_FDS];

fn shared(fd: i32) -> Option<&'static AtomicU8> {
    usize::try_from(fd).ok().and_then(|at| SHARED.get(at))
}

fn remove(offsets: &mut Vec<Held>, fd: i32) {
    offsets.retain(|entry| entry.fd != fd);
    HELD.store(!offsets.is_empty(), Ordering::Relaxed);
}

/// Writes `offset` back to `fd`'s description.
fn restore(fd: i32, offset: i64) {
    // SAFETY: plain lseek of a descriptor this process holds; a nonnegative
    // SEEK_SET of a regular file cannot fail.
    if unsafe { libc::lseek(fd, offset, libc::SEEK_SET) } != offset {
        crate::diag!(
            "[linux-abi] fd {fd}: restoring its held offset {offset} failed: {}",
            std::io::Error::last_os_error()
        );
        std::process::abort();
    }
}

/// Whether syscall `nr` keeps held offsets: lseek, read, write, readv,
/// writev, pread64, pwrite64, preadv, pwritev and fstat share no description
/// and use no offset but through this module (a write of a held offset's
/// read-only description fails first).
pub fn keeps(nr: u64) -> bool {
    matches!(nr, 62..=70 | 80)
}

pub fn held() -> bool {
    HELD.load(Ordering::Relaxed)
}

/// Writes every held offset back to its description and stops holding it.
pub fn release() {
    let mut offsets = OFFSETS.lock().unwrap();
    for entry in offsets.iter() {
        restore(entry.fd, entry.offset);
    }
    offsets.clear();
    HELD.store(false, Ordering::Relaxed);
}

/// `fd` is closed, replaced or no longer a plain regular file; a held
/// offset goes back to its description first.
pub fn forget(fd: i32) {
    if let Some(slot) = shared(fd) {
        slot.store(0, Ordering::Relaxed);
    }
    if !held() {
        return;
    }
    let mut offsets = OFFSETS.lock().unwrap();
    if let Some(entry) = offsets.iter().find(|entry| entry.fd == fd) {
        restore(fd, entry.offset);
        remove(&mut offsets, fd);
    }
}

fn target(current: i64, offset: i64, whence: i32) -> Option<i64> {
    match whence {
        libc::SEEK_SET => Some(offset),
        libc::SEEK_CUR => current.checked_add(offset),
        _ => None,
    }
    .filter(|position| *position >= 0)
}

/// A held position belongs to the sole guest thread. Replacing or closing
/// its fd first removes the entry under the same lock. Updating the number
/// needs no host descriptor, so only the fallback needs to pin one.
pub fn seek_held(fd: i32, offset: i64, whence: i32) -> Option<i64> {
    if !held() {
        return None;
    }
    let mut offsets = OFFSETS.lock().unwrap();
    let current = &mut offsets.iter_mut().find(|entry| entry.fd == fd)?.offset;
    *current = target(*current, offset, whence)?;
    Some(*current)
}

/// `lseek` of `fd`, a plain read-only regular file, when the layer holds or
/// can take its offset; None leaves the seek to the host.
pub fn seek(fd: i32, offset: i64, whence: i32) -> Option<i64> {
    if !super::thread::alone() {
        return None;
    }
    if shared(fd).is_some_and(|slot| slot.load(Ordering::Relaxed) != 0) {
        return None;
    }
    let mut offsets = OFFSETS.lock().unwrap();
    let position = offsets.iter().position(|entry| entry.fd == fd);
    let (current, image) = match position {
        Some(i) => (offsets[i].offset, offsets[i].image_size),
        None => match unshared_offset(fd) {
            Some(current) => current,
            None => {
                if let Some(slot) = shared(fd) {
                    slot.store(1, Ordering::Relaxed);
                }
                return None;
            }
        },
    };
    let Some(target) = target(current, offset, whence) else {
        return Some(host_seek(&mut offsets, fd, current, offset, whence));
    };
    if let Some(i) = position {
        offsets[i].offset = target;
    } else {
        offsets.push(Held {
            fd,
            offset: target,
            image_size: image,
            mapping: None,
            last_end: 0,
        });
        HELD.store(true, Ordering::Relaxed);
    }
    Some(target)
}

/// The host's own answer (SEEK_END, SEEK_DATA, SEEK_HOLE, a bad offset or
/// whence) from the held position, which the host then holds again.
fn host_seek(offsets: &mut Vec<Held>, fd: i32, current: i64, offset: i64, whence: i32) -> i64 {
    // SAFETY: plain lseeks of a descriptor this process holds.
    unsafe {
        if libc::lseek(fd, current, libc::SEEK_SET) != current {
            return -(crate::errno::last() as i64);
        }
        remove(offsets, fd);
        crate::errno::check(libc::lseek(fd, offset, whence))
    }
}

/// Like `seek_held`, a cache hit uses no host descriptor. Prepare guest
/// memory outside the offset lock, then use only the current entry. Misses
/// and faults before the first byte go through the usual pinned read.
pub fn read_cached(fd: i32, address: u64, len: usize) -> Option<i64> {
    if !(1..=BLOCK).contains(&len) || !held() {
        return None;
    }
    super::fdtab::require_guest_visible(fd).ok()?;
    {
        let offsets = OFFSETS.lock().unwrap();
        offsets
            .iter()
            .find(|entry| entry.fd == fd)?
            .mapping
            .as_ref()?;
    }
    // Only this thread can move the held offset. Commit each page
    // separately so a fault in the next page leaves a short read.
    const PAGE: u64 = super::mem::PAGE;
    const { assert!(BLOCK as u64 <= PAGE) };
    let first = (PAGE - address % PAGE) as usize;
    if len <= first {
        return read_page(fd, address, len);
    }
    let n = read_page(fd, address, first)?;
    if n < first as i64 {
        return Some(n);
    }
    Some(n + read_page(fd, address + first as u64, len - first).unwrap_or(0))
}

fn read_page(fd: i32, address: u64, len: usize) -> Option<i64> {
    super::user_memory::prepare_file_write(address, len, false).ok()?;
    let mut offsets = OFFSETS.lock().unwrap();
    let entry = offsets.iter_mut().find(|entry| entry.fd == fd)?;
    let n = entry.mapping.as_ref()?.copy(entry.offset, address, len)?;
    entry.offset += n;
    Some(n)
}

/// `read` or `readv` of `fd` at its held offset; None when the layer holds
/// none for it.
pub fn read(fd: i32, iov: &[libc::iovec]) -> Option<i64> {
    if !held() {
        return None;
    }
    let mut offsets = OFFSETS.lock().unwrap();
    let entry = offsets.iter_mut().find(|entry| entry.fd == fd)?;
    let offset = &mut entry.offset;
    if let [one] = iov
        && one.iov_len == BLOCK
    {
        // Do not pay for a mapping on sequential reads. Try once when
        // stdio seeks back into a range it has already passed.
        if *offset < entry.last_end
            && let Some(size) = entry.image_size.take()
        {
            entry.mapping = Mapping::new(fd, size);
        }
        if let Some(mapping) = &entry.mapping
            && let Some(n) = mapping.copy(*offset, one.iov_base as u64, BLOCK)
        {
            *offset += n;
            return Some(n);
        }
    }
    // SAFETY: guest buffers, as the host read would take them.
    let n = unsafe {
        match iov {
            [one] => libc::pread(fd, one.iov_base, one.iov_len, *offset),
            _ => libc::preadv(fd, iov.as_ptr(), iov.len() as i32, *offset),
        }
    };
    if n < 0 {
        return Some(-(crate::errno::last() as i64));
    }
    *offset += n as i64;
    entry.last_end = *offset;
    Some(n as i64)
}

// Let Darwin page in unaligned stdio reads from small immutable files.
// The mapping belongs to the held description and dies with it.
const BLOCK: usize = 4096;
struct Mapping {
    base: usize,
    size: usize,
}

impl Mapping {
    fn new(fd: i32, size: usize) -> Option<Self> {
        if !(1..=1024 * 1024).contains(&size) {
            return None;
        }
        // SAFETY: Darwin chooses the address. The pinned descriptor refers
        // to an immutable regular file on the read-only image.
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                size,
                libc::PROT_READ,
                libc::MAP_PRIVATE,
                fd,
                0,
            )
        };
        if ptr == libc::MAP_FAILED {
            return None;
        }
        Some(Self {
            base: ptr as usize,
            size,
        })
    }

    fn copy(&self, offset: i64, address: u64, len: usize) -> Option<i64> {
        let start = usize::try_from(offset).ok()?;
        let n = len.min(self.size.saturating_sub(start));
        if n != 0 {
            // SAFETY: the mapping remains live and immutable under OFFSETS.
            // Use fault-contained loads so I/O faults fall back to pread.
            unsafe { super::user_memory::write_mapped(address, (self.base + start) as u64, n) }
                .ok()?;
        }
        Some(n as i64)
    }
}

impl Drop for Mapping {
    fn drop(&mut self) {
        // SAFETY: this is exactly the private region returned by mmap.
        if unsafe { libc::munmap(self.base as *mut _, self.size) } != 0 {
            crate::diag!(
                "[linux-abi] unmapping image read: {}",
                std::io::Error::last_os_error()
            );
        }
    }
}

/// The host offset of `fd` when no other descriptor refers to its open
/// description (`PROC_FP_SHARED`: its fileglob has one reference).
fn unshared_offset(fd: i32) -> Option<(i64, Option<usize>)> {
    let (offset, stat) = unshared_vnode(fd)?;
    let image =
        crate::vfs::on_read_only_root(stat.vst_dev as i32).then_some(stat.vst_size as usize);
    Some((offset, image))
}

/// Darwin reports the open description and vnode identity together.
/// Require a complete snapshot and a single reference to the fileglob.
pub(super) fn unshared_vnode(fd: i32) -> Option<(i64, libc::vinfo_stat)> {
    const PROC_PIDFDVNODEINFO: i32 = 1;
    const PROC_FP_SHARED: u32 = 1;
    // Darwin vnode_fdinfo starts with a proc_fileinfo.
    #[repr(C)]
    struct VnodeFdInfo {
        open_flags: u32,
        status: u32,
        offset: i64,
        kind: i32,
        guard_flags: u32,
        vnode: libc::vnode_info,
    }
    const { assert!(std::mem::size_of::<VnodeFdInfo>() == 176) };
    let mut info = std::mem::MaybeUninit::<VnodeFdInfo>::uninit();
    // SAFETY: a buffer of the flavour's size.
    let n = unsafe {
        libc::proc_pidfdinfo(
            libc::getpid(),
            fd,
            PROC_PIDFDVNODEINFO,
            info.as_mut_ptr().cast(),
            std::mem::size_of_val(&info) as i32,
        )
    };
    if n != std::mem::size_of_val(&info) as i32 {
        return None;
    }
    // SAFETY: proc_pidfdinfo returned the complete vnode_fdinfo.
    let info = unsafe { info.assume_init() };
    if info.status & PROC_FP_SHARED != 0 {
        return None;
    }
    Some((info.offset, info.vnode.vi_stat))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::fd::AsRawFd;

    fn check_page_boundary(fd: i32, content: &[u8]) {
        let page = super::super::mem::PAGE as usize;
        // SAFETY: this test owns both pages and reads only the writable prefix
        // while the second page is protected.
        unsafe {
            let base = libc::mmap(
                std::ptr::null_mut(),
                page * 2,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANON,
                -1,
                0,
            );
            assert_ne!(base, libc::MAP_FAILED);
            let second = base.add(page);
            let addr = second.sub(13) as u64;
            assert_eq!(seek_held(fd, 3, libc::SEEK_SET), Some(3));
            assert_eq!(read_cached(fd, addr, BLOCK), Some(BLOCK as i64));
            assert_eq!(
                std::slice::from_raw_parts(addr as *const u8, BLOCK),
                &content[3..3 + BLOCK]
            );
            assert_eq!(
                seek_held(fd, BLOCK as i64, libc::SEEK_SET),
                Some(BLOCK as i64)
            );
            assert_eq!(read_cached(fd, addr, BLOCK), Some(9));
            for prot in [libc::PROT_READ, libc::PROT_NONE] {
                assert_eq!(libc::mprotect(second, page, prot), 0);
                std::ptr::write_bytes(addr as *mut u8, 0, 13);
                assert_eq!(seek_held(fd, 3, libc::SEEK_SET), Some(3));
                assert_eq!(read_cached(fd, addr, BLOCK), Some(13));
                assert_eq!(
                    std::slice::from_raw_parts(addr as *const u8, 13),
                    &content[3..16]
                );
                assert_eq!(seek_held(fd, 0, libc::SEEK_CUR), Some(16));
                assert_eq!(read_cached(fd, second as u64, BLOCK), None);
                assert_eq!(seek_held(fd, 0, libc::SEEK_CUR), Some(16));
            }
            assert_eq!(libc::munmap(base, page * 2), 0);
        }
    }

    #[test]
    fn image_reads_distinguish_inodes_and_handle_short_reads_and_faults() {
        if super::super::fdtab::isolated_kernel_test(
            "sys::private_offset::tests::image_reads_distinguish_inodes_and_handle_short_reads_and_faults",
        ) {
            return;
        }
        let root = aim_paths::scratch_dir("image-reads");
        let mut buf = [0u8; BLOCK];
        let addr = buf.as_mut_ptr() as u64;
        for byte in [1u8, 2] {
            let path = root.join(byte.to_string());
            let mut content = [byte; BLOCK + 9];
            content[3] = byte + 1;
            std::fs::write(&path, content).unwrap();
            let file = std::fs::File::open(path).unwrap();
            let fd = file.as_raw_fd();
            let meta = file.metadata().unwrap();
            assert!(unshared_offset(fd).unwrap().1.is_none());
            super::super::fd_visibility::publish(fd, false).unwrap();
            OFFSETS.lock().unwrap().push(Held {
                fd,
                offset: 3,
                image_size: Some(meta.len() as usize),
                mapping: None,
                last_end: 0,
            });
            HELD.store(true, Ordering::Relaxed);
            let iov = [libc::iovec {
                iov_base: addr as *mut _,
                iov_len: BLOCK,
            }];
            assert!(Mapping::new(fd, 0).is_none());
            assert!(Mapping::new(fd, 1024 * 1024 + 1).is_none());
            assert!(Mapping::new(-1, BLOCK).is_none());
            for pass in 0..2 {
                assert_eq!(read_cached(fd, addr, BLOCK), None);
                buf.fill(0);
                assert_eq!(read(fd, &iov), Some(BLOCK as i64));
                assert_eq!(buf, content[3..3 + BLOCK]);
                if pass == 0 {
                    assert_eq!(read(fd, &iov), Some(6));
                    assert_eq!(read_cached(fd, addr, BLOCK), None);
                }
                assert_eq!(seek_held(fd, 3, libc::SEEK_SET), Some(3));
            }
            check_page_boundary(fd, &content);
            assert_eq!(
                seek_held(fd, BLOCK as i64, libc::SEEK_SET),
                Some(BLOCK as i64)
            );
            buf.fill(0);
            assert_eq!(read_cached(fd, addr, BLOCK), Some(9));
            assert_eq!(&buf[..9], &[byte; 9]);
            assert_eq!(buf[9], 0);
            assert_eq!(read_cached(fd, addr, BLOCK), Some(0));
            assert_eq!(seek_held(fd, 3, libc::SEEK_SET), Some(3));
            assert_eq!(read_cached(fd, 1, BLOCK), None);
            assert_eq!(read_cached(fd, addr, BLOCK + 1), None);
            assert_eq!(seek_held(fd, 0, libc::SEEK_CUR), Some(3));
            buf.fill(0);
            assert_eq!(read_cached(fd, addr, BLOCK), Some(BLOCK as i64));
            assert_eq!(buf, content[3..3 + BLOCK]);
            assert_eq!(seek_held(fd, 0, libc::SEEK_CUR), Some(3 + BLOCK as i64));
            assert_eq!(read_cached(fd, addr, 2), Some(2));
            assert_eq!(&buf[..2], &[byte; 2]);
            super::super::fdtab::withdraw_guest(fd).unwrap();
            assert_eq!(
                std::io::Seek::stream_position(&mut &file).unwrap(),
                5 + BLOCK as u64
            );
            assert_eq!(read_cached(fd, addr, BLOCK), None);
            assert!(!held());
        }
        std::fs::remove_dir_all(root).unwrap();
    }
}
