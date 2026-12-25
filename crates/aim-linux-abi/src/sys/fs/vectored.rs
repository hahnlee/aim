//! Checked user ranges, vectored and positional I/O, and `lseek`.

use super::open::{EISDIR, ESPIPE};
use super::rw::{
    FAULT, appends, check_io_access, special_pio_kernel, special_read, special_read_kernel,
    special_write, special_write_kernel,
};
use super::*;
use crate::sys::blocking;

/// Whether guest `fd` is open for reading, or for writing when `write`.
pub(in crate::sys) fn check_access(fd: i32, write: bool) -> Result<(), errno::Errno> {
    check_io_access(&fdtab::pin_guest_io(fd)?, write)
}

pub(in crate::sys) fn is_directory(fd: i32) -> bool {
    stat_fd(fd).is_ok_and(|st| st.st_mode & libc::S_IFMT == libc::S_IFDIR)
}

/// `generic_file_rw_checks`, before anything is copied: two regular files,
/// the input open for reading and the output for writing, not appending.
pub(in crate::sys) fn check_copy_range(fin: i32, fout: i32) -> Result<(), i64> {
    let kind = |fd| stat_fd(fd).map(|st| st.st_mode & libc::S_IFMT);
    let kinds = [kind(fin)?, kind(fout)?];
    if kinds.contains(&libc::S_IFDIR) {
        return Err(-EISDIR);
    }
    if kinds != [libc::S_IFREG; 2] {
        return Err(-(EINVAL as i64));
    }
    check_access(fin, false)
        .and_then(|()| check_access(fout, true))
        .map_err(|error| -(error as i64))?;
    let pin = fdtab::pin_guest_io(fout).map_err(|error| -(error as i64))?;
    use std::os::fd::AsRawFd;
    if appends(pin.descriptor().as_raw_fd()) {
        return Err(-(EBADF as i64));
    }
    Ok(())
}

/// [`prepare_iov`] for a read: the vectors it is to fill, which end where
/// guest memory stops being writable. Linux's copies fault there and the
/// read returns the bytes before it, or EFAULT when there are none.
pub(super) fn prepare_read_iov<'a>(
    pin: &fdtab::Pinned,
    iov: &'a [libc::iovec],
    positioned: bool,
) -> Result<Cow<'a, [libc::iovec]>, errno::Errno> {
    match prepare_iov(pin, iov, false, positioned) {
        Ok(()) => Ok(Cow::Borrowed(iov)),
        Err(errno::EFAULT) => writable_iov(pin, iov),
        Err(error) => Err(error),
    }
}

/// The vectors up to where `reach` stops short of one's end, and their
/// length.
fn accessible(
    iov: &[libc::iovec],
    reach: impl Fn(u64, usize) -> Result<usize, errno::Errno>,
) -> Result<(Vec<libc::iovec>, usize), errno::Errno> {
    let mut vectors = Vec::new();
    let mut total = 0;
    for vector in iov {
        let length = reach(vector.iov_base as u64, vector.iov_len)?;
        total += length;
        vectors.push(libc::iovec {
            iov_base: vector.iov_base,
            iov_len: length,
        });
        if length < vector.iov_len {
            break;
        }
    }
    Ok((vectors, total))
}

/// [`prepare_iov`] for a write: the vectors it is to write, which end where
/// guest memory stops being readable, as [`prepare_read_iov`]'s do.
pub(super) fn prepare_write_iov<'a>(
    pin: &fdtab::Pinned,
    iov: &'a [libc::iovec],
    positioned: bool,
) -> Result<Cow<'a, [libc::iovec]>, errno::Errno> {
    match prepare_iov(pin, iov, true, positioned) {
        Ok(()) => return Ok(Cow::Borrowed(iov)),
        Err(errno::EFAULT) => {}
        Err(error) => return Err(error),
    }
    use std::os::fd::AsRawFd;
    let stream = match pin.kind() {
        Some(Kind::Regular(_) | Kind::Memory(_)) => false,
        Some(Kind::Sock(s)) if s.stream() => true,
        None => {
            let mut st: libc::stat = unsafe { std::mem::zeroed() };
            // SAFETY: fstat of the pinned descriptor into a local.
            if unsafe { libc::fstat(pin.descriptor().as_raw_fd(), &mut st) } < 0 {
                return Err(errno::last());
            }
            match st.st_mode & libc::S_IFMT {
                libc::S_IFREG => false,
                libc::S_IFIFO => true,
                _ => return Err(errno::EFAULT),
            }
        }
        // Records and commands are taken whole.
        _ => return Err(errno::EFAULT),
    };
    let (vectors, mut total) = accessible(iov, crate::sys::user_memory::readable)?;
    // A pipe or stream socket takes whole buffers, of a page.
    if stream {
        total -= total % crate::sys::mem::PAGE as usize;
    }
    if total == 0 {
        return Err(errno::EFAULT);
    }
    Ok(Cow::Owned(cut(&vectors, total as u64)))
}

/// The first `left` bytes of `v`.
pub(super) fn cut(v: &[libc::iovec], mut left: u64) -> Vec<libc::iovec> {
    let mut out = Vec::new();
    for io in v {
        if left == 0 {
            break;
        }
        let n = (io.iov_len as u64).min(left);
        out.push(libc::iovec {
            iov_base: io.iov_base,
            iov_len: n as usize,
        });
        left -= n;
    }
    out
}

/// `v` without its first `past` bytes.
pub(super) fn skip(v: &[libc::iovec], mut past: usize) -> Cow<'_, [libc::iovec]> {
    if past == 0 {
        return Cow::Borrowed(v);
    }
    let rest = v.iter().filter_map(|io| {
        let n = io.iov_len.min(past);
        past -= n;
        (n < io.iov_len).then(|| libc::iovec {
            iov_base: io.iov_base.wrapping_byte_add(n),
            iov_len: io.iov_len - n,
        })
    });
    Cow::Owned(rest.collect())
}

pub(super) fn writable_iov<'a>(
    pin: &fdtab::Pinned,
    iov: &'a [libc::iovec],
) -> Result<Cow<'a, [libc::iovec]>, errno::Errno> {
    use std::os::fd::AsRawFd;
    let fd = pin.descriptor().as_raw_fd();
    let stream = match pin.kind() {
        // These copy whole records out themselves, or in the host's
        // receive: one that fits is read, one that does not is EFAULT.
        Some(
            Kind::Event(_)
            | Kind::Timer(_)
            | Kind::Signal(_)
            | Kind::Inotify(_)
            | Kind::Evdev(_)
            | Kind::Kmsg(_),
        ) => return Ok(Cow::Borrowed(iov)),
        // A fault inside a frame would lose the ones after it.
        Some(Kind::Sock(s)) if s.framed() => return Err(errno::EFAULT),
        Some(Kind::Sock(s)) if !s.stream() => return Ok(Cow::Borrowed(iov)),
        Some(Kind::Sock(_)) => true,
        _ if pin.pipe().is_some() => true,
        Some(
            Kind::Regular(_)
            | Kind::Memory(_)
            | Kind::Ashmem(_)
            | Kind::Random
            | Kind::Control(_)
            | Kind::Snapshot(_)
            | Kind::Cgroup(_)
            | Kind::Pty(_),
        ) => false,
        None if !crate::sys::fuse_device::is_device(fd) => false,
        _ => return Err(errno::EFAULT),
    };
    let (writable, total) = accessible(iov, crate::sys::user_memory::writable)?;
    // A pipe or stream socket copies buffer by buffer, and one that only
    // partly fits is EFAULT and stays queued. A buffer is at most a page.
    let mut queued = 0i32;
    if total == 0
        || stream
            && total < crate::sys::mem::PAGE as usize
            // SAFETY: FIONREAD into an int of ours.
            && unsafe { libc::ioctl(fd, libc::FIONREAD, &mut queued) } == 0
            && queued as usize > total
    {
        return Err(errno::EFAULT);
    }
    Ok(Cow::Owned(writable))
}

/// `positioned`: the transfer is at a given offset, not the file's.
fn prepare_iov(
    pin: &fdtab::Pinned,
    iov: &[libc::iovec],
    write: bool,
    positioned: bool,
) -> Result<(), errno::Errno> {
    check_io_access(pin, write)?;
    let length = iov
        .iter()
        .try_fold(0usize, |sum, vector| sum.checked_add(vector.iov_len))
        .filter(|length| *length <= isize::MAX as usize)
        .ok_or(EINVAL)?;
    if length == 0 {
        return Ok(());
    }
    // A current-position transfer that faults in a later vector has moved
    // the offset (`prepare_file_write`): only one vector can skip the walk.
    let file = (matches!(pin.kind(), Some(Kind::Regular(_))) || pin.regular_access().is_some())
        && (positioned || iov.iter().filter(|vector| vector.iov_len != 0).count() <= 1);
    for vector in iov {
        let (address, length) = (vector.iov_base as u64, vector.iov_len);
        if write {
            crate::sys::user_memory::prepare_read(address, length)?;
        } else if file {
            crate::sys::user_memory::prepare_file_write(address, length, positioned)?;
        } else {
            crate::sys::user_memory::prepare_write(address, length)?;
        }
    }
    Ok(())
}

pub fn readv(a: [u64; 6]) -> i64 {
    let v = match crate::sys::user_memory::iovs(a[1], a[2]) {
        Ok(v) => v,
        Err(e) => return e,
    };
    let v = v.as_slice();
    if let Some(r) = special_read(a[0] as i32, v, false) {
        return r;
    }
    // SAFETY: guest iovec array.
    errno::check(unsafe { blocking::readv(a[0] as i32, v.as_ptr(), v.len() as i32) } as i64)
}

pub fn writev(a: [u64; 6]) -> i64 {
    let v = match crate::sys::user_memory::iovs(a[1], a[2]) {
        Ok(v) => v,
        Err(e) => return e,
    };
    let v = v.as_slice();
    if let Some(r) = special_write(a[0] as i32, v) {
        return r;
    }
    let v = match charge_iov(a[0] as i32, v) {
        Ok(v) => v,
        Err(e) => return e,
    };
    // SAFETY: guest iovec array.
    errno::check(unsafe { blocking::writev(a[0] as i32, v.as_ptr(), v.len() as i32) } as i64)
}

/// vmsplice(2) as a copy: into a pipe what it has room for, waiting only
/// while it is full, or out of one, as readv. The pages are never shared.
pub fn vmsplice(a: [u64; 6]) -> i64 {
    let fd = a[0] as i32;
    if a[3] & !0xf != 0 {
        return -(EINVAL as i64);
    }
    let pin = match fdtab::pin_guest(fd) {
        Ok(pin) => pin,
        Err(error) => return -(error as i64),
    };
    use std::os::fd::AsRawFd;
    let end = pin.pipe().map(|pipe| pipe.end);
    let v = match crate::sys::user_memory::iovs(a[1], a[2]) {
        Ok(v) => v,
        Err(e) => return e,
    };
    let total: u64 = v.iter().map(|v| v.iov_len as u64).sum();
    match end {
        None => -(EBADF as i64),
        Some(_) if total == 0 => 0,
        Some(crate::sys::poll::PipeEnd::Read) => {
            special_read(fd, &v, false).unwrap_or(-(EBADF as i64))
        }
        Some(_) => match crate::sys::copy::pipe_room(
            pin.descriptor().as_raw_fd(),
            a[3] & crate::sys::copy::SPLICE_F_NONBLOCK != 0,
        ) {
            Some(Err(error)) => error,
            Some(Ok(room)) => special_write(fd, &cut(&v, room as u64)).unwrap_or(-(EBADF as i64)),
            None => -(EBADF as i64),
        },
    }
}

/// `v` cut to what [`space::charge`] lets a write to `fd` put on its volume.
pub(super) fn charge_iov(fd: i32, v: &[libc::iovec]) -> Result<Cow<'_, [libc::iovec]>, i64> {
    let total = v
        .iter()
        .try_fold(0u64, |t, io| t.checked_add(io.iov_len as u64))
        .filter(|&t| t <= isize::MAX as u64);
    // A total past SSIZE_MAX is the host call's EINVAL.
    let Some(total) = total else {
        return Ok(Cow::Borrowed(v));
    };
    let left = space::charge(fd, total)?;
    if left == total {
        return Ok(Cow::Borrowed(v));
    }
    Ok(Cow::Owned(cut(v, left)))
}

/// `RWF_*` (`include/uapi/linux/fs.h`, 6.12): `RWF_SUPPORTED` is every
/// bit through `RWF_ATOMIC`.
const RWF_HIPRI: u32 = 0x01;

const RWF_DSYNC: u32 = 0x02;

const RWF_SYNC: u32 = 0x04;

const RWF_NOWAIT: u32 = 0x08;

const RWF_APPEND: u32 = 0x10;

const RWF_NOAPPEND: u32 = 0x20;

const RWF_ATOMIC: u32 = 0x40;

const RWF_SUPPORTED: u32 =
    RWF_HIPRI | RWF_DSYNC | RWF_SYNC | RWF_NOWAIT | RWF_APPEND | RWF_NOAPPEND | RWF_ATOMIC;

/// `kiocb_set_rw_flags`: unknown flags, and the two no descriptor here
/// offers (FMODE_NOWAIT, FMODE_CAN_ATOMIC_WRITE), are EOPNOTSUPP;
/// RWF_HIPRI only polls direct I/O, which buffered I/O ignores.
fn rw_flags(flags: u32) -> Result<(), errno::Errno> {
    if flags & !RWF_SUPPORTED != 0 || flags & (RWF_NOWAIT | RWF_ATOMIC) != 0 {
        return Err(errno::EOPNOTSUPP);
    }
    Ok(())
}

/// preadv/pwritev (69/70) and preadv2/pwritev2 (286/287), whose offset -1
/// is the current position and whose flags apply to this call.
pub fn preadv(write: bool, v2: bool, a: [u64; 6]) -> i64 {
    let fd = a[0] as i32;
    let mut pos = a[3] as i64;
    // do_preadv: a negative offset is EINVAL, before the descriptor.
    if pos < 0 && !(v2 && pos == -1) {
        return -(EINVAL as i64);
    }
    let flags = if v2 { a[5] as u32 } else { 0 };
    let pin = match fdtab::pin_guest_io(fd) {
        Ok(pin) => pin,
        Err(error) => return -(error as i64),
    };
    let vectors = match crate::sys::user_memory::iovs(a[1], a[2]) {
        Ok(vectors) => vectors,
        Err(error) => return error,
    };
    let vectors = vectors.as_slice();
    let prepared = if write {
        prepare_write_iov(&pin, vectors, pos >= 0)
    } else {
        prepare_read_iov(&pin, vectors, pos >= 0)
    };
    let prepared = match prepared {
        Ok(prepared) => prepared,
        Err(error) => return -(error as i64),
    };
    let vectors = &*prepared;
    if let Err(error) = rw_flags(flags) {
        return -(error as i64);
    }
    if vectors.is_empty()
        && (pos == -1
            || pin.regular_access().is_some()
            || matches!(pin.kind(), Some(Kind::Regular(_))))
    {
        return 0;
    }
    use std::os::fd::AsRawFd;
    let actual = pin.descriptor().as_raw_fd();
    // After the write: the position a current-position write moves to when
    // it was made at an explicit one.
    let mut advance = None;
    // A positioned write on an O_APPEND description appends, unless
    // RWF_NOAPPEND (pwrite(2) BUGS); a regular description appends
    // atomically, as the host's append writes do.
    if write && pos != -1 && flags & RWF_NOAPPEND == 0 && appends(actual) {
        if let Some(Kind::Regular(description)) = pin.kind() {
            if let Err(error) = description.check_writer() {
                return -(error as i64);
            }
            let vectors = match charge_iov(actual, vectors) {
                Ok(vectors) => vectors,
                Err(error) => return error,
            };
            let result = description.append(pin.descriptor(), &vectors);
            return synced(fd, attrs::written(actual, result), flags);
        }
    }
    if write && (flags & (RWF_APPEND | RWF_NOAPPEND) != 0 || pos != -1) {
        // generic_write_checks: IOCB_APPEND (the description's O_APPEND or
        // RWF_APPEND, less RWF_NOAPPEND) writes a regular file at its end.
        let regular = stat_fd(fd)
            .ok()
            .filter(|st| st.st_mode & libc::S_IFMT == libc::S_IFREG);
        let described = appends(actual);
        let append = flags & RWF_APPEND != 0 || described && flags & RWF_NOAPPEND == 0;
        match (regular, append) {
            (Some(st), true) if pos != -1 => pos = st.st_size,
            (Some(st), true) => {
                pos = st.st_size;
                advance = Some(());
            }
            // A current-position write the description would append: at
            // the position instead, which it then moves.
            (Some(_), false) if described && pos == -1 => {
                let current = lseek([fd as u64, 0, libc::SEEK_CUR as u64, 0, 0, 0]);
                if current < 0 {
                    return current;
                }
                pos = current;
                advance = Some(());
            }
            _ => {}
        }
    }
    let result = preadv_at(&pin, vectors, pos, write);
    if result >= 0 && advance.is_some() {
        let moved = lseek([
            fd as u64,
            (pos + result) as u64,
            libc::SEEK_SET as u64,
            0,
            0,
            0,
        ]);
        if moved < 0 {
            return moved;
        }
    }
    if write {
        return synced(fd, attrs::written(actual, result), flags);
    }
    result
}

/// `generic_write_sync`: IOCB_DSYNC syncs the written range, IOCB_SYNC
/// its metadata too.
fn synced(fd: i32, result: i64, flags: u32) -> i64 {
    if result > 0 && flags & (RWF_DSYNC | RWF_SYNC) != 0 {
        let synced = crate::sys::fsops::fsync([fd as u64, 0, 0, 0, 0, 0]);
        if synced < 0 {
            return synced;
        }
    }
    result
}

/// The transfer at `pos`, or the current position for -1.
fn preadv_at(pin: &fdtab::Pinned, vectors: &[libc::iovec], pos: i64, write: bool) -> i64 {
    if let Some(Kind::Regular(description)) = pin.kind() {
        if write {
            if let Err(error) = description.check_writer() {
                return -(error as i64);
            }
        }
        let vectors = if write {
            match charge_iov(pin.descriptor().as_raw_fd(), vectors) {
                Ok(vectors) => vectors,
                Err(error) => return error,
            }
        } else {
            Cow::Borrowed(vectors)
        };
        let position = (pos != -1).then_some(pos);
        let rw = |vectors: &[_]| description.rw(pin.descriptor(), vectors, position, write);
        return match rw(&vectors) {
            // As `special_pio`.
            FAULT if !write && pos != -1 => match writable_iov(pin, &vectors) {
                Ok(vectors) => rw(&vectors),
                Err(error) => -(error as i64),
            },
            result => result,
        };
    }
    use std::os::fd::AsRawFd;
    let actual = pin.descriptor().as_raw_fd();
    let plain = matches!(pin.kind(), None | Some(Kind::Random))
        && crate::sys::fuse_client::get(actual).is_none()
        && !crate::sys::fuse_device::is_device(actual);
    let vectors = if write && plain {
        match charge_iov(actual, vectors) {
            Ok(vectors) => vectors,
            Err(error) => return error,
        }
    } else {
        Cow::Borrowed(vectors)
    };
    let vectors = &*vectors;
    if pos == -1 {
        if write && let Some(pipe) = pin.pipe() {
            return super::pipe_write::write(pipe, actual, vectors);
        }
        return if write {
            special_write_kernel(&pin, vectors).unwrap_or_else(|| {
                errno::check(unsafe {
                    blocking::writev(actual, vectors.as_ptr(), vectors.len() as i32)
                } as i64)
            })
        } else {
            special_read_kernel(&pin, vectors).unwrap_or_else(|| {
                errno::check(unsafe {
                    blocking::readv(actual, vectors.as_ptr(), vectors.len() as i32)
                } as i64)
            })
        };
    }
    let mut total = 0i64;
    for vector in vectors {
        let transfer = |length: usize| {
            special_pio_kernel(actual, vector.iov_base as u64, length, pos + total, write)
                .unwrap_or_else(|| {
                    errno::check(unsafe {
                        if write {
                            libc::pwrite(actual, vector.iov_base, length, pos + total)
                        } else {
                            libc::pread(actual, vector.iov_base, length, pos + total)
                        }
                    } as i64)
                })
        };
        let result = match transfer(vector.iov_len) {
            FAULT if !write => match writable_iov(pin, std::slice::from_ref(vector)) {
                Ok(vector) => transfer(vector[0].iov_len),
                Err(error) => -(error as i64),
            },
            result => result,
        };
        if result < 0 {
            return if total > 0 { total } else { result };
        }
        total += result;
        if (result as usize) < vector.iov_len {
            break;
        }
    }
    total
}

pub fn lseek(a: [u64; 6]) -> i64 {
    if let Some(result) =
        crate::sys::private_offset::seek_held(a[0] as i32, a[1] as i64, a[2] as i32)
    {
        return result;
    }
    let pin = match fdtab::pin_guest_io(a[0] as i32) {
        Ok(pin) => pin,
        Err(error) => return -(error as i64),
    };
    use std::os::fd::AsRawFd;
    if let Some(Kind::Ashmem(open)) = pin.kind() {
        let fd = pin.descriptor().as_raw_fd();
        return crate::sys::ashmem::seek(open, fd, a[1] as i64, a[2] as i32);
    }
    if matches!(pin.kind(), Some(Kind::Snapshot(_))) {
        return crate::sys::control::seek(
            pin.descriptor().as_raw_fd(),
            None,
            a[1] as i64,
            a[2] as i32,
        );
    }
    if let Some(Kind::Control(path)) = pin.kind() {
        return crate::sys::control::seek(
            pin.descriptor().as_raw_fd(),
            Some(path),
            a[1] as i64,
            a[2] as i32,
        );
    }
    if let Some(Kind::Regular(description)) = pin.kind() {
        let whence = match a[2] as i32 {
            3 => 4,
            4 => 3,
            whence => whence,
        };
        return description.seek(pin.descriptor(), a[1] as i64, whence);
    }
    if let Some(access) = pin.regular_access() {
        let whence = match a[2] as i32 {
            3 => libc::SEEK_DATA,
            4 => libc::SEEK_HOLE,
            whence => whence,
        };
        let fd = pin.descriptor().as_raw_fd();
        if access == libc::O_RDONLY
            && let Some(result) = crate::sys::private_offset::seek(fd, a[1] as i64, whence)
        {
            return result;
        }
        return errno::check(unsafe { libc::lseek(fd, a[1] as i64, whence) });
    }
    // A bpf object has no llseek.
    if let Some(Kind::Bpf(_)) = pin.kind() {
        return -ESPIPE;
    }
    if let Some(Kind::Memory(o)) = pin.kind() {
        return o.seek(a[1] as i64, a[2] as i32);
    }
    if let Some(Kind::ProcMem(_)) = pin.kind() {
        return crate::sys::proc_mem::seek(pin.descriptor().as_raw_fd(), a[1] as i64, a[2] as i32);
    }
    if let Some(Kind::Cgroup(open)) = pin.kind() {
        return crate::sys::cgroup::lseek(
            pin.descriptor().as_raw_fd(),
            &open,
            a[1] as i64,
            a[2] as i32,
        );
    }
    if let Some(Kind::Kmsg(open)) = pin.kind() {
        return crate::sys::kmsg::lseek(
            pin.descriptor().as_raw_fd(),
            &open,
            a[1] as i64,
            a[2] as i32,
        );
    }
    let mut a = a;
    a[0] = pin.descriptor().as_raw_fd() as u64;
    lseek_kernel(a)
}

fn lseek_kernel(a: [u64; 6]) -> i64 {
    if is_path_fd(a[0] as i32) {
        return -(EBADF as i64);
    }
    if crate::sys::fuse_device::is_device(a[0] as i32) {
        return -29;
    }
    if let Some(result) = crate::sys::fuse_client::seek(a[0] as i32, a[1] as i64, a[2] as u32) {
        return result;
    }
    if let Some(result) = crate::sys::dma_heap::seek(a[0] as i32, a[1] as i64, a[2] as i32) {
        return result;
    }
    // SEEK_SET/CUR/END agree; Linux SEEK_DATA/HOLE are 3/4, Darwin 4/3.
    let whence = match a[2] {
        3 => libc::SEEK_DATA,
        4 => libc::SEEK_HOLE,
        w => w as i32,
    };
    if let Some(r) = dir::lseek(a[0] as i32, a[1] as i64, whence) {
        return r;
    }
    // SAFETY: plain lseek.
    errno::check(unsafe { libc::lseek(a[0] as i32, a[1] as i64, whence) })
}
