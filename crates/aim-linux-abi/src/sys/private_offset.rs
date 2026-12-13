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
    image: Option<ImageFile>,
}

#[derive(Clone, Copy)]
struct ImageFile {
    inode: u64,
    size: i64,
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
        Some(i) => (offsets[i].offset, offsets[i].image),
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
            image,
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
/// and partial copies go through the usual pinned read.
pub fn read_cached(fd: i32, address: u64, len: usize) -> Option<i64> {
    if len != BLOCK || !held() {
        return None;
    }
    super::fdtab::require_guest_visible(fd).ok()?;
    {
        let offsets = OFFSETS.lock().unwrap();
        offsets.iter().find(|entry| entry.fd == fd)?.image?;
    }
    super::user_memory::prepare_file_write(address, len, false).ok()?;
    let mut offsets = OFFSETS.lock().unwrap();
    let entry = offsets.iter_mut().find(|entry| entry.fd == fd)?;
    let n = image_read(None, entry.image?, entry.offset, address)?;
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
    if let ([one], Some(image)) = (iov, entry.image)
        && one.iov_len == BLOCK
        && let Some(n) = image_read(Some(fd), image, *offset, one.iov_base as u64)
    {
        *offset += n.max(0);
        return Some(n);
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
    Some(n as i64)
}

// Stdio can seek back to an arbitrary byte, including EOF. Retain a
// bounded number of such reads only on the immutable root device. The
// inode, not the transient descriptor, identifies the content.
const BLOCK: usize = 4096;
struct Block {
    inode: u64,
    offset: i64,
    bytes: Box<[u8; BLOCK]>,
    len: usize,
}
fn image_read(fd: Option<i32>, image: ImageFile, offset: i64, address: u64) -> Option<i64> {
    use std::collections::VecDeque;
    static CACHE: Mutex<VecDeque<Block>> = Mutex::new(VecDeque::new());
    let mut cache = CACHE.lock().unwrap();
    let block = if let Some(b) = cache
        .iter()
        .find(|b| b.inode == image.inode && b.offset == offset)
    {
        b
    } else {
        let fd = fd?;
        let mut bytes = if cache.len() == 8 {
            cache.pop_front()?.bytes
        } else {
            Box::new([0; BLOCK])
        };
        // SAFETY: the pinned regular file and owned buffer outlive pread.
        let n = unsafe { libc::pread(fd, bytes.as_mut_ptr().cast(), BLOCK, offset) };
        if n < 0 {
            return Some(-(crate::errno::last() as i64));
        }
        // A short transfer before EOF can be transient.
        if n < BLOCK as isize && offset < image.size - n as i64 {
            super::user_memory::write_exact(address, &bytes[..n as usize]).ok()?;
            return Some(n as i64);
        }
        cache.push_back(Block {
            inode: image.inode,
            offset,
            bytes,
            len: n as usize,
        });
        cache.back()?
    };
    // Darwin handles partial transfers when the destination faults.
    if block.len != 0 {
        super::user_memory::write_exact(address, &block.bytes[..block.len]).ok()?;
    }
    Some(block.len as i64)
}

/// The host offset of `fd` when no other descriptor refers to its open
/// description (`PROC_FP_SHARED`: its fileglob has one reference).
fn unshared_offset(fd: i32) -> Option<(i64, Option<ImageFile>)> {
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
    let stat = info.vnode.vi_stat;
    let image = crate::vfs::on_read_only_root(stat.vst_dev as i32).then_some(ImageFile {
        inode: stat.vst_ino,
        size: stat.vst_size,
    });
    Some((info.offset, image))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::MetadataExt;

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
            std::fs::write(&path, [byte; BLOCK + 9]).unwrap();
            let file = std::fs::File::open(path).unwrap();
            let fd = file.as_raw_fd();
            let meta = file.metadata().unwrap();
            assert!(unshared_offset(fd).unwrap().1.is_none());
            let image = ImageFile {
                inode: meta.ino(),
                size: meta.len() as i64,
            };
            super::super::fd_visibility::publish(fd, false).unwrap();
            OFFSETS.lock().unwrap().push(Held {
                fd,
                offset: 3,
                image: Some(image),
            });
            HELD.store(true, Ordering::Relaxed);
            assert_eq!(read_cached(fd, addr, BLOCK), None);
            assert_eq!(seek_held(fd, 0, libc::SEEK_CUR), Some(3));
            for source in [Some(fd), None] {
                buf.fill(0);
                assert_eq!(image_read(source, image, 3, addr), Some(BLOCK as i64));
                assert_eq!(buf, [byte; BLOCK]);
                buf.fill(0);
                assert_eq!(image_read(source, image, BLOCK as i64, addr), Some(9));
                assert_eq!(&buf[..9], &[byte; 9]);
                assert_eq!(buf[9], 0);
                assert_eq!(image_read(source, image, image.size, addr), Some(0));
                assert_eq!(image_read(source, image, 3, 1), None);
            }
            assert_eq!(read_cached(fd, 1, BLOCK), None);
            assert_eq!(read_cached(fd, addr, BLOCK - 1), None);
            assert_eq!(seek_held(fd, 0, libc::SEEK_CUR), Some(3));
            buf.fill(0);
            assert_eq!(read_cached(fd, addr, BLOCK), Some(BLOCK as i64));
            assert_eq!(buf, [byte; BLOCK]);
            assert_eq!(seek_held(fd, 0, libc::SEEK_CUR), Some(3 + BLOCK as i64));
            super::super::fdtab::withdraw_guest(fd).unwrap();
            assert_eq!(read_cached(fd, addr, BLOCK), None);
            assert!(!held());
        }
        std::fs::remove_dir_all(root).unwrap();
    }
}
