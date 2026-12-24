//! File sizes and space, sync, quota and readahead.

use super::metadata::metadata_anchor;
use super::ownership::kill_file_capabilities;
use super::*;

pub fn truncate(a: [u64; 6]) -> i64 {
    truncate_as(a, &crate::sys::cred::current())
}

pub(super) fn truncate_as(a: [u64; 6], id: &crate::sys::cred::Identity) -> i64 {
    if (a[1] as i64) < 0 {
        return -(EINVAL as i64);
    }
    let owned_path = match guest_cstr(a[0]) {
        Ok(bytes) => bytes,
        Err(error) => return -(error as i64),
    };
    let path = owned_path.as_slice();
    let resolved = match resolve_metadata(vfs::LINUX_AT_FDCWD, path, true, id) {
        Ok(value) => value,
        Err(error) => return error,
    };
    if let Some(route) = vfs::fuse_route(&resolved.guest) {
        if route.default_permissions {
            let stat = match crate::sys::fuse_client::stat(&route, None, None) {
                Ok(stat) => stat,
                Err(error) => return -(error as i64),
            };
            if !attrs::permits(&stat, 2, id, attrs::FS) {
                return -(crate::errno::EACCES as i64);
            }
        }
        return crate::sys::fuse_client::setattr(&route, None, None, None, None, None, Some(a[1]))
            .map(|_| 0)
            .unwrap_or_else(|error| -(error as i64));
    }
    let anchor = match metadata_anchor(&resolved, true, true) {
        Ok(fd) => fd,
        Err(error) => return error,
    };
    let host = Host::Fd(anchor.as_raw_fd());
    inode_mutation(host, &resolved.guest, true, |stat| {
        if stat.st_mode & libc::S_IFMT == libc::S_IFDIR {
            return -EISDIR;
        }
        if stat.st_mode & libc::S_IFMT != libc::S_IFREG {
            return -(EINVAL as i64);
        }
        if !attrs::permits(&stat, 2, id, attrs::FS) {
            return -(crate::errno::EACCES as i64);
        }
        if let Err(error) = crate::sys::fscrypt::open(&resolved) {
            return -(error as i64);
        }
        let result =
            errno::check(unsafe { libc::ftruncate(anchor.as_raw_fd(), a[1] as i64) } as i64);
        finish_truncate(result, host, &resolved.guest, stat, id)
    })
}

pub fn ftruncate(a: [u64; 6]) -> i64 {
    ftruncate_as(a, &crate::sys::cred::current())
}

pub(super) fn ftruncate_as(a: [u64; 6], id: &crate::sys::cred::Identity) -> i64 {
    let pinned = match crate::sys::fdtab::pin_guest(a[0] as i32) {
        Ok(fd) => fd,
        Err(error) => return -(error as i64),
    };
    ftruncate_private(&pinned, a[1] as i64, id)
}

pub(super) fn ftruncate_private(
    pinned: &crate::sys::fdtab::Pinned,
    len: i64,
    id: &crate::sys::cred::Identity,
) -> i64 {
    // `do_ftruncate`: a bpf object's anon inode is no regular file.
    if matches!(pinned.kind(), Some(crate::sys::fdtab::Kind::ProcMem(open)) if open.mode == 0)
        || matches!(pinned.kind(), Some(crate::sys::fdtab::Kind::Bpf(_)))
    {
        return -(EINVAL as i64);
    }
    let fd = pinned.descriptor().as_raw_fd();
    if crate::sys::fs::is_path_fd(fd) {
        return -(crate::errno::EBADF as i64);
    }
    if len < 0 {
        return -(EINVAL as i64);
    }
    if let Some(file) = crate::sys::fuse_client::get(fd) {
        if !matches!(file.flags & 3, 1 | 2) {
            return -(EINVAL as i64);
        }
        return crate::sys::fuse_client::set_size(&file, len as u64)
            .map(|_| 0)
            .unwrap_or_else(|error| -(error as i64));
    }
    if let Some(o) = memfd::native::get(fd) {
        return memfd::truncate(fd, len, o.key());
    }
    let guest = fd_guest(fd).unwrap_or_default();
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 {
        return -(errno::last() as i64);
    }
    if flags & libc::O_ACCMODE == libc::O_RDONLY
        || matches!(pinned.kind(),Some(crate::sys::fdtab::Kind::Regular(description))if !matches!(description.flags&3,1|2))
    {
        return -(EINVAL as i64);
    }
    inode_mutation(Host::Fd(fd), &guest, true, |stat| {
        if let Err(error) = writable_fd_metadata(fd, &stat) {
            return error;
        }
        let _admission = match mutation_admission(pinned) {
            Ok(value) => value,
            Err(error) => return -(error as i64),
        };
        let result = errno::check(unsafe { libc::ftruncate(fd, len) } as i64);
        finish_truncate(result, Host::Fd(fd), &guest, stat, id)
    })
}

fn finish_truncate(
    result: i64,
    host: Host,
    guest: &str,
    stat: &libc::stat,
    id: &crate::sys::cred::Identity,
) -> i64 {
    if result != 0 {
        return result;
    }
    if let Err(error) = kill_file_capabilities(host, stat) {
        return error;
    }
    // Without set-id bits there is no mode change to publish. In particular
    // do not invalidate every writer's cached mode for a plain size change.
    if id.cap_eff & (1 << 4) != 0 || stat.st_mode & 0o6000 == 0 {
        return 0;
    }
    let mut mode = stat.st_mode as u32 & 0o7777 & !(libc::S_ISUID as u32);
    if mode & 0o010 != 0 || stat.st_gid != id.gid[attrs::FS] && !id.groups.contains(&stat.st_gid) {
        mode &= !(libc::S_ISGID as u32);
    }
    attrs::record_mutation(
        host,
        stat,
        || guest.to_owned(),
        Attr {
            mode: Some(mode),
            ..Default::default()
        },
    )
    .map_or_else(|error| -(error as i64), |()| 0)
}

fn mutation_admission(
    pinned: &crate::sys::fdtab::Pinned,
) -> Result<Option<aim_storage::inode_lease::WriterLease>, crate::errno::Errno> {
    let Some(crate::sys::fdtab::Kind::Regular(description)) = pinned.kind() else {
        return Ok(None);
    };
    description.check_writer()?;
    description.mutation_lease(pinned.descriptor())
}

const FALLOC_FL_KEEP_SIZE: u64 = 1;

const FALLOC_FL_PUNCH_HOLE: u64 = 2;

/// Deallocates the whole blocks of `off..end`, as Darwin does, and zeroes the
/// parts of blocks at its ends (`ext4_zero_partial_blocks`).
fn punch_hole(fd: i32, off: i64, end: i64, size: i64) -> i64 {
    // SAFETY: plain fstatfs.
    let mut fs: libc::statfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstatfs(fd, &mut fs) } < 0 {
        return -(errno::last() as i64);
    }
    let block = fs.f_bsize as i64;
    let last = end / block * block;
    let first = (off + (-off).rem_euclid(block)).min(end);
    let zeros = vec![0u8; block as usize];
    for (from, to) in [(off, first), (last.max(first), end)] {
        let (mut at, to) = (from, to.min(size));
        while at < to {
            // SAFETY: at most a block of zeros.
            let n = unsafe { libc::pwrite(fd, zeros.as_ptr().cast(), (to - at) as usize, at) };
            if n < 0 {
                return -(errno::last() as i64);
            }
            at += n as i64;
        }
    }
    if first >= last {
        return 0;
    }
    let hole = libc::fpunchhole_t {
        fp_flags: 0,
        reserved: 0,
        fp_offset: first,
        fp_length: last - first,
    };
    // SAFETY: F_PUNCHHOLE with a local struct.
    errno::check(unsafe { libc::fcntl(fd, libc::F_PUNCHHOLE, &hole) } as i64)
}

pub fn fallocate(a: [u64; 6]) -> i64 {
    let pinned = match crate::sys::fdtab::pin_guest(a[0] as i32) {
        Ok(fd) => fd,
        Err(error) => return -(error as i64),
    };
    let (fd, mode, off, len) = (
        pinned.descriptor().as_raw_fd(),
        a[1],
        a[2] as i64,
        a[3] as i64,
    );
    if crate::sys::fs::is_path_fd(fd) {
        return -(crate::errno::EBADF as i64);
    }
    if let Some(file) = crate::sys::fuse_client::get(fd) {
        if off < 0 || len <= 0 {
            return -(EINVAL as i64);
        }
        return crate::sys::fuse_client::fallocate(&file, off as u64, len as u64, mode as u32)
            .map(|_| 0)
            .unwrap_or_else(|error| -(error as i64));
    }
    if off < 0 || len <= 0 {
        return -(EINVAL as i64);
    }
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 {
        return -(errno::last() as i64);
    }
    if flags & libc::O_ACCMODE == libc::O_RDONLY
        || matches!(pinned.kind(),Some(crate::sys::fdtab::Kind::Regular(description))if !matches!(description.flags&3,1|2))
        || matches!(pinned.kind(),Some(crate::sys::fdtab::Kind::ProcMem(open))if !matches!(open.mode,1|2))
    {
        return -(crate::errno::EBADF as i64);
    }
    if let Some(o) = memfd::native::get(fd) {
        if o.access() == 0 {
            return -(crate::errno::EBADF as i64);
        }
        let Some(end) = off.checked_add(len) else {
            return -EFBIG;
        };
        return match mode {
            0 | 1 | 3 => memfd::native::allocate(fd, &o, mode, off as u64, end as u64),
            _ => -EOPNOTSUPP,
        };
    }
    // `vfs_fallocate`: nor does it allocate.
    if matches!(pinned.kind(), Some(crate::sys::fdtab::Kind::Bpf(_))) {
        return -(crate::errno::ENODEV as i64);
    }
    let stat = match metadata_stat(Host::Fd(fd), &fd_guest(fd).unwrap_or_default(), true) {
        Ok(stat) => stat,
        Err(error) => return error,
    };
    if let Err(error) = writable_fd_metadata(fd, &stat) {
        return error;
    }
    let _admission = match mutation_admission(&pinned) {
        Ok(value) => value,
        Err(error) => return -(error as i64),
    };
    if off.checked_add(len).is_none() {
        return -EFBIG;
    }
    if crate::sys::proc_mem::is_mem(fd) {
        return -(crate::errno::EOPNOTSUPP as i64);
    }
    if mode == FALLOC_FL_PUNCH_HOLE | FALLOC_FL_KEEP_SIZE {
        if memfd::write_sealed(fd) {
            return -EPERM;
        }
        // Linux v6.12 ext4_punch_hole skips file_modified at/past EOF.
        if off < stat.st_size {
            let result = attrs::written(fd, 1);
            if result < 0 {
                return result;
            }
        }
        return punch_hole(fd, off, off + len, stat.st_size);
    }
    if mode & !FALLOC_FL_KEEP_SIZE != 0 {
        return -EOPNOTSUPP;
    }
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: plain fstat.
    if unsafe { libc::fstat(fd, &mut st) } < 0 {
        return -(errno::last() as i64);
    }
    let end = off + len;
    if mode & FALLOC_FL_KEEP_SIZE == 0 && end > st.st_size && memfd::resize_sealed(fd, end as u64) {
        return -EPERM;
    }
    // ext4_fallocate calls file_modified even for KEEP_SIZE or an allocated range.
    let result = attrs::written(fd, 1);
    if result < 0 {
        return result;
    }
    // Linux reserves the blocks up to `end` or fails (ENOSPC, EOPNOTSUPP
    // where the filesystem cannot): reserve from the file's physical end,
    // what it has allocated, and report the reservation's failure.
    let allocated = st.st_blocks * 512;
    let mut fs = libc::fstore_t {
        fst_flags: libc::F_ALLOCATEALL,
        fst_posmode: libc::F_PEOFPOSMODE,
        fst_offset: 0,
        fst_length: (end - allocated).max(0),
        fst_bytesalloc: 0,
    };
    if fs.fst_length > 0 {
        match crate::sys::space::charge(fd, fs.fst_length as u64) {
            Ok(n) if n == fs.fst_length as u64 => {}
            Ok(_) => return -(ENOSPC as i64),
            Err(e) => return e,
        }
        // SAFETY: F_PREALLOCATE with a local fstore.
        if unsafe { libc::fcntl(fd, libc::F_PREALLOCATE, &mut fs) } < 0 {
            return -(errno::last() as i64);
        }
    }
    if mode & FALLOC_FL_KEEP_SIZE == 0 && end > st.st_size {
        // SAFETY: plain ftruncate.
        return errno::check(unsafe { libc::ftruncate(fd, end) } as i64);
    }
    0
}

/// fsync (82), fdatasync (83), syncfs (267).
pub fn fsync(a: [u64; 6]) -> i64 {
    let pinned = match crate::sys::fdtab::pin_guest(a[0] as i32) {
        Ok(fd) => fd,
        Err(error) => return -(error as i64),
    };
    fsync_private(&pinned)
}

fn fsync_private(pinned: &crate::sys::fdtab::Pinned) -> i64 {
    if crate::sys::proc_mem::is_mem(pinned.descriptor().as_raw_fd()) {
        return -(EINVAL as i64);
    }
    let fd = pinned.descriptor().as_raw_fd();
    if crate::sys::fs::is_path_fd(fd) {
        return -(crate::errno::EBADF as i64);
    }
    if crate::sys::fuse_device::is_device(fd) {
        return -(EINVAL as i64);
    }
    if let Some(file) = crate::sys::fuse_client::get(fd) {
        if let Err(error) = crate::sys::fuse_cache::flush_file(&file) {
            return -(error as i64);
        }
        return file
            .fsync(false)
            .map(|_| 0)
            .unwrap_or_else(|error| -(error as i64));
    }
    // SAFETY: plain fsync.
    errno::check(unsafe { libc::fsync(fd) } as i64)
}

pub fn sync() -> i64 {
    // SAFETY: trivial.
    unsafe { libc::sync() };
    0
}

/// quotactl(2). Every filesystem here has its quotas turned off.
pub fn quotactl(a: [u64; 6]) -> i64 {
    let (cmd, kind) = (a[0] as u32 >> 8, a[0] as u32 & 0xff);
    if kind > 2 {
        return -(EINVAL as i64);
    }
    if a[1] == 0 {
        let sync = cmd == QUOTA_SYNC;
        return if sync { 0 } else { -(errno::ENODEV as i64) };
    }
    let special = match guest_cstr(a[1]) {
        Ok(path) => path,
        Err(error) => return -(error as i64),
    };
    match crate::sys::fs::stat_at(vfs::LINUX_AT_FDCWD, &special, 0) {
        Ok(st) if st.st_mode & libc::S_IFMT != libc::S_IFBLK => -(errno::ENOTBLK as i64),
        Ok(_) => quotas_off(cmd, kind, a[2] as u32, &crate::sys::cred::current()),
        Err(error) => error,
    }
}

const QUOTA_SYNC: u32 = 0x80_0001;

pub(super) fn quotas_off(cmd: u32, kind: u32, who: u32, id: &crate::sys::cred::Identity) -> i64 {
    const ON: u32 = QUOTA_SYNC + 1;
    const OFF: u32 = QUOTA_SYNC + 2;
    const GET_FORMAT: u32 = QUOTA_SYNC + 3;
    const GET_INFO: u32 = QUOTA_SYNC + 4;
    const GET: u32 = QUOTA_SYNC + 6;
    const GET_NEXT: u32 = QUOTA_SYNC + 8;
    let open = match cmd {
        QUOTA_SYNC | GET_FORMAT | GET_INFO => true,
        GET if kind == 0 => id.uid[1] == who,
        GET if kind == 1 => id.gid[1] == who || id.groups.contains(&who),
        _ => false,
    };
    if !open && !id.capable(crate::sys::cred::CAP_SYS_ADMIN) {
        return -EPERM;
    }
    match cmd {
        QUOTA_SYNC | OFF => 0,
        ON => -(EINVAL as i64),
        GET_FORMAT..=GET_NEXT => -(errno::ESRCH as i64),
        _ => -(EINVAL as i64),
    }
}

/// sync_file_range: write-out of a range; a full fsync covers it.
pub fn sync_file_range(a: [u64; 6]) -> i64 {
    let pinned = match crate::sys::fdtab::pin_guest(a[0] as i32) {
        Ok(fd) => fd,
        Err(error) => return -(error as i64),
    };
    if matches!(pinned.kind(), Some(crate::sys::fdtab::Kind::Path(_))) {
        return -(crate::errno::EBADF as i64);
    }
    if a[3] & !7 != 0 || (a[1] as i64) < 0 || (a[2] as i64) < 0 {
        return -(EINVAL as i64);
    }
    fsync_private(&pinned)
}

const POSIX_FADV_WILLNEED: i32 = 3;

const POSIX_FADV_NOREUSE: i32 = 5;

/// The file type `fd` has for page cache advice. A FUSE file's is known
/// without asking its daemon.
fn advised_type(pinned: &crate::sys::fdtab::Pinned, fd: i32) -> Result<libc::mode_t, i64> {
    if let Some(file) = crate::sys::fuse_client::get(pinned.descriptor().as_raw_fd()) {
        return Ok(if file.directory {
            libc::S_IFDIR
        } else {
            libc::S_IFREG
        });
    }
    crate::sys::fs::stat_fd(fd).map(|stat| stat.st_mode & libc::S_IFMT)
}

/// `generic_fadvise`'s POSIX_FADV_WILLNEED, which does not report what the
/// read does. Only a file with a host file behind it has anything to read.
fn will_need(pinned: &crate::sys::fdtab::Pinned, offset: i64, len: i64) {
    let fd = pinned.descriptor().as_raw_fd();
    if !matches!(
        pinned.kind(),
        None | Some(crate::sys::fdtab::Kind::Regular(_))
    ) || crate::sys::fuse_client::get(fd).is_some()
    {
        return;
    }
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: plain fstat.
    if unsafe { libc::fstat(fd, &mut st) } < 0 || st.st_mode & libc::S_IFMT != libc::S_IFREG {
        return;
    }
    // A length of 0 is up to the end of the file.
    let end = match len {
        0 => st.st_size,
        len => offset.saturating_add(len).min(st.st_size),
    };
    if (0..end).contains(&offset) {
        let _ = crate::sys::mem::advise(fd, offset as u64, (end - offset) as u64);
    }
}

pub fn fadvise64(a: [u64; 6]) -> i64 {
    let (fd, offset, len, advice) = (a[0] as i32, a[1] as i64, a[2] as i64, a[3] as i32);
    let pinned = match crate::sys::fdtab::pin_guest_io(fd) {
        Ok(pinned) => pinned,
        Err(error) => return -(error as i64),
    };
    if crate::sys::fs::is_path_fd(pinned.descriptor().as_raw_fd()) {
        return -(crate::errno::EBADF as i64);
    }
    // Darwin reports a kqueue, which epoll and a pidfd are, as a FIFO too.
    if pinned.kind().is_none() {
        match advised_type(&pinned, fd) {
            Ok(libc::S_IFIFO) => return -ESPIPE,
            Ok(_) => {}
            Err(error) => return error,
        }
    }
    if len < 0 || !(0..=POSIX_FADV_NOREUSE).contains(&advice) {
        return -(EINVAL as i64);
    }
    if advice == POSIX_FADV_WILLNEED {
        will_need(&pinned, offset, len);
    }
    0
}

pub fn readahead(a: [u64; 6]) -> i64 {
    let (fd, offset, len) = (a[0] as i32, a[1] as i64, a[2] as i64);
    let pinned = match crate::sys::fdtab::pin_guest_io(fd) {
        Ok(pinned) => pinned,
        Err(error) => return -(error as i64),
    };
    if crate::sys::fs::is_path_fd(pinned.descriptor().as_raw_fd()) {
        return -(crate::errno::EBADF as i64);
    }
    match crate::sys::fs::check_access(fd, false) {
        // A directory is open for reading, but is no regular file.
        Ok(()) | Err(crate::errno::EISDIR) => {}
        Err(error) => return -(error as i64),
    }
    match advised_type(&pinned, fd) {
        Ok(libc::S_IFREG | libc::S_IFBLK) if len >= 0 => {}
        Ok(_) => return -(EINVAL as i64),
        Err(error) => return error,
    }
    will_need(&pinned, offset, len);
    0
}

pub fn flock(a: [u64; 6]) -> i64 {
    let pinned = match crate::sys::fdtab::pin_guest(a[0] as i32) {
        Ok(fd) => fd,
        Err(error) => return -(error as i64),
    };
    if matches!(pinned.kind(), Some(crate::sys::fdtab::Kind::Path(_))) {
        return -(crate::errno::EBADF as i64);
    }
    errno::check(unsafe {
        crate::sys::blocking::flock(pinned.descriptor().as_raw_fd(), a[1] as i32)
    } as i64)
}

pub(super) const UTIME_NOW: i64 = (1 << 30) - 1;

pub(super) const UTIME_OMIT: i64 = (1 << 30) - 2;
