//! `read` and `write` on every kind of descriptor.

use super::open::{EISDIR, EPERM, ESPIPE};
use super::vectored::{charge_iov, prepare_read_iov, prepare_write_iov, writable_iov};
use super::*;
use crate::sys::blocking;

/// The first non-empty buffer of an iovec list.
fn first(iov: &[libc::iovec]) -> (u64, usize) {
    iov.iter()
        .find(|v| v.iov_len > 0)
        .map_or((0, 0), |v| (v.iov_base as u64, v.iov_len))
}

pub(in crate::sys) fn is_path_fd(fd: i32) -> bool {
    matches!(fdtab::get(fd), Some(Kind::Path(_)))
        || crate::sys::fuse_client::get(fd).is_some_and(|file| file.flags as u64 & O_PATH != 0)
}

/// A syscall's own scratch buffer needs the same descriptor checks as a
/// guest read, but no guest VM walk. Only the returned prefix is used.
pub(in crate::sys) fn read_for_copy(fd: i32, buf: &mut [u8]) -> i64 {
    let pin = match fdtab::pin_guest_io(fd) {
        Ok(pin) => pin,
        Err(error) => return -(error as i64),
    };
    if let Err(error) = check_io_access(&pin, false) {
        return -(error as i64);
    }
    let addr = buf.as_mut_ptr() as u64;
    read_pinned(pin, &one(addr, buf.len()), true).unwrap_or_else(|| {
        // SAFETY: buf is writable for its entire length.
        errno::check(unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) } as i64)
    })
}

/// read/readv on an fd with Linux state. None: a plain host fd.
pub(super) fn special_read(fd: i32, iov: &[libc::iovec], scalar: bool) -> Option<i64> {
    let pin = match fdtab::pin_guest_io(fd) {
        Ok(pin) => pin,
        Err(error) => return Some(-(error as i64)),
    };
    let iov = match prepare_read_iov(&pin, iov, false) {
        Ok(iov) => iov,
        Err(error) => return Some(-(error as i64)),
    };
    if iov.is_empty() {
        return Some(0);
    }
    read_pinned(pin, &iov, scalar)
}

fn read_pinned(pin: fdtab::Pinned, iov: &[libc::iovec], _scalar: bool) -> Option<i64> {
    use std::os::fd::AsRawFd;
    let actual = pin.descriptor().as_raw_fd();
    if pin.regular_access().is_some()
        && let Some(result) = crate::sys::private_offset::read(actual, iov)
    {
        return Some(result);
    }
    if _scalar
        && matches!(
            pin.kind(),
            Some(Kind::Inotify(_) | Kind::Event(_) | Kind::Timer(_))
        )
        && crate::sys::fork::native::enabled()
        && let Some(th) = crate::sys::thread::current()
    {
        let (buf, len) = first(iov);
        let watch = matches!(pin.kind(), Some(Kind::Inotify(_)));
        let mut held = Some(pin);
        // Each reader releases its queue lock and references before waiting.
        let wait = || {
            th.fork_wait.start_poll();
            let r = fdtab::wait_for(actual, libc::POLLIN);
            if th.fork_wait.end_poll() {
                held = Some(th.fork_wait.hold_resources(th, held.take().unwrap()));
                if r == -(crate::errno::EINTR as i64) && !crate::sys::signal::interrupted(th) {
                    return 0;
                }
            }
            r
        };
        return if watch {
            inotify::read_with(actual, buf, len, wait)
        } else {
            event::read_with(actual, buf, len, wait)
        };
    }
    if _scalar
        && pin.regular_access().is_none()
        && crate::sys::fork::native::enabled()
        && let Some(th) = crate::sys::thread::current()
        && (pin.pipe().is_some() || net::can_pause_read(&pin))
    {
        let mut held = pin;
        loop {
            th.fork_wait.start_poll();
            let n = read_once(&held, iov);
            if th.fork_wait.end_poll() {
                // The receiver has returned and dropped its local locks.
                // Preserve the pin even if another thread replaces the slot.
                held = th.fork_wait.hold_resources(th, held);
                if n == -(crate::errno::EINTR as i64) && !crate::sys::signal::interrupted(th) {
                    continue;
                }
            }
            return Some(n);
        }
    }
    Some(read_once(&pin, iov))
}

fn read_once(pin: &fdtab::Pinned, iov: &[libc::iovec]) -> i64 {
    use std::os::fd::AsRawFd;
    special_read_kernel(pin, iov).unwrap_or_else(|| {
        // SAFETY: prepare_iov validated the guest buffers and pin owns the fd.
        let fd = pin.descriptor().as_raw_fd();
        if let Some(pipe) = pin.pipe()
            && let Some(result) = crate::sys::poll::fifo_end(pipe, fd)
        {
            return result;
        }
        let result = errno::check(unsafe {
            match iov {
                [buf] => blocking::read(fd, buf.iov_base, buf.iov_len),
                _ => blocking::readv(fd, iov.as_ptr(), iov.len() as i32),
            }
        } as i64);
        crate::sys::dma_heap::refused(fd, result)
    })
}

pub(super) fn special_write(fd: i32, iov: &[libc::iovec]) -> Option<i64> {
    let pin = match fdtab::pin_guest_write(fd) {
        Ok(pin) => pin,
        Err(error) => return Some(-(error as i64)),
    };
    let iov = match prepare_write_iov(&pin, iov, false) {
        Ok(iov) => iov,
        Err(error) => return Some(-(error as i64)),
    };
    let iov = &*iov;
    if iov.is_empty() {
        return Some(0);
    }
    if pin.borrows_socket() {
        let result = net::write_pinned(&pin, iov);
        if result != Some(-(errno::EAGAIN as i64)) || fdtab::nonblocking(fd) {
            return result;
        }
        // The receiver is full: wait for room without the borrow, which a
        // closer of the fd would wait for.
        drop(pin);
        return match fdtab::pin_guest(fd) {
            Ok(pin) => special_write_kernel(&pin, iov),
            Err(error) => Some(-(error as i64)),
        };
    }
    use std::os::fd::AsRawFd;
    let actual = pin.descriptor().as_raw_fd();
    if let Some(Kind::Regular(description)) = pin.kind() {
        if let Err(error) = description.check_writer() {
            return Some(-(error as i64));
        }
        let iov = match charge_iov(actual, iov) {
            Ok(iov) => iov,
            Err(error) => return Some(error),
        };
        return Some(attrs::written(
            actual,
            description.rw(pin.descriptor(), &iov, None, true),
        ));
    }
    Some(special_write_kernel(&pin, iov).unwrap_or_else(|| {
        let write = |iov: &[libc::iovec]| {
            // SAFETY: prepare_iov validated the guest buffers and pin owns the fd.
            errno::check(unsafe {
                match iov {
                    [buf] => blocking::write(actual, buf.iov_base, buf.iov_len),
                    _ => blocking::writev(actual, iov.as_ptr(), iov.len() as i32),
                }
            } as i64)
        };
        if let Some(pipe) = pin.pipe() {
            let len = iov
                .iter()
                .fold(0, |n: usize, v| n.saturating_add(v.iov_len));
            // Darwin would write a part of it.
            if len > libc::PIPE_BUF
                && len <= crate::sys::poll::PIPE_BUF
                && fdtab::nonblocking(actual)
                && pipe.lacks(actual, len)
            {
                return -(errno::EAGAIN as i64);
            }
            let result = write(iov);
            if result == -(errno::EPIPE as i64) {
                crate::sys::poll::raise_sigpipe(actual);
            }
            return result;
        }
        let iov = match charge_iov(actual, iov) {
            Ok(iov) => iov,
            Err(error) => return error,
        };
        attrs::written(actual, crate::sys::dma_heap::refused(actual, write(&iov)))
    }))
}

/// Whether the host descriptor is O_APPEND, as F_SETFL leaves it.
pub(in crate::sys) fn appends(actual: i32) -> bool {
    (unsafe { libc::fcntl(actual, libc::F_GETFL) }) & libc::O_APPEND != 0
}

/// `generic_write_checks`: a positioned write on an O_APPEND description
/// of a regular file is at its end (pwrite(2) BUGS); none for others.
fn append_end(actual: i32) -> Option<Result<i64, i64>> {
    if !appends(actual) {
        return None;
    }
    match stat_fd_kernel(actual) {
        Ok(st) if st.st_mode & libc::S_IFMT == libc::S_IFREG => Some(Ok(st.st_size)),
        Ok(_) => None,
        Err(error) => Some(Err(error)),
    }
}

fn special_pio(fd: i32, buf: u64, len: usize, pos: i64, write: bool) -> Option<i64> {
    let pin = match fdtab::pin_guest_io(fd) {
        Ok(pin) => pin,
        Err(error) => return Some(-(error as i64)),
    };
    let buffer = one(buf, len);
    let result = if write {
        prepare_write_iov(&pin, &buffer, true)
    } else {
        prepare_read_iov(&pin, &buffer, true)
    }
    .map(|iov| iov[0].iov_len)
    .map_err(|error| -(error as i64))
    .and_then(|len| match pio_pinned(&pin, buf, len, pos, write) {
        // Its preparation left a mapped page's protection to the host.
        FAULT if !write => writable_iov(&pin, &buffer)
            .map(|iov| pio_pinned(&pin, buf, iov[0].iov_len, pos, false))
            .map_err(|error| -(error as i64)),
        result => Ok(result),
    });
    Some(result.unwrap_or_else(|error| error))
}

pub(super) const FAULT: i64 = -(errno::EFAULT as i64);

fn pio_pinned(pin: &fdtab::Pinned, buf: u64, len: usize, pos: i64, write: bool) -> i64 {
    use std::os::fd::AsRawFd;
    let actual = pin.descriptor().as_raw_fd();
    if let Some(Kind::Regular(description)) = pin.kind() {
        if write {
            if let Err(error) = description.check_writer() {
                return -(error as i64);
            }
        }
        let len = if write {
            match space::charge(actual, len as u64) {
                Ok(len) => len as usize,
                Err(error) => return error,
            }
        } else {
            len
        };
        if write && appends(actual) {
            return attrs::written(actual, description.append(pin.descriptor(), &one(buf, len)));
        }
        let result = description.rw(pin.descriptor(), &one(buf, len), Some(pos), write);
        return if write {
            attrs::written(actual, result)
        } else {
            result
        };
    }
    if let Some(Kind::ProcMem(open)) = pin.kind() {
        return crate::sys::proc_mem::rw(actual, *open, &one(buf, len), Some(pos as u64), write);
    }
    let pos = match write.then(|| append_end(actual)).flatten() {
        Some(Ok(end)) => end,
        Some(Err(error)) => return error,
        None => pos,
    };
    special_pio_kernel(actual, buf, len, pos, write).unwrap_or_else(|| {
        let len = if write {
            match space::charge(actual, len as u64) {
                Ok(len) => len as usize,
                Err(error) => return error,
            }
        } else {
            len
        };
        let result = errno::check(unsafe {
            if write {
                libc::pwrite(actual, buf as *const _, len, pos)
            } else {
                libc::pread(actual, buf as *mut _, len, pos)
            }
        } as i64);
        if write {
            attrs::written(actual, result)
        } else {
            result
        }
    })
}

pub(super) fn special_read_kernel(pin: &fdtab::Pinned, iov: &[libc::iovec]) -> Option<i64> {
    if (pin.regular_access().is_some() || pin.pipe().is_some()) && pin.kind().is_none() {
        return None;
    }
    if pin.socket_allowed() && matches!(pin.kind(), Some(Kind::Sock(_))) {
        return net::read_pinned(pin, iov);
    }
    use std::os::fd::AsRawFd;
    let fd = pin.descriptor().as_raw_fd();
    if is_path_fd(fd) {
        return Some(-(EBADF as i64));
    }
    if let Some(result) = crate::sys::fuse_device::rw(fd, iov, false) {
        return Some(result);
    }
    if let Some(error) = crate::sys::fuse_client::inherited_error(fd) {
        return Some(-(error as i64));
    }
    if let Some(result) = crate::sys::fuse_client::rw(fd, iov, None, false) {
        return Some(result);
    }
    let k = fdtab::get(fd)?;
    let (buf, len) = first(iov);
    match k {
        Kind::Regular(description) => Some(description.rw(
            unsafe { std::os::fd::BorrowedFd::borrow_raw(fd) },
            iov,
            None,
            false,
        )),
        Kind::ProcMem(open) => Some(crate::sys::proc_mem::rw(fd, open, iov, None, false)),
        Kind::Pty(description) => Some(description.rw(iov, false)),
        Kind::Path(_) => Some(-(EBADF as i64)),
        Kind::Event(_) | Kind::Timer(_) => event::read(fd, buf, len),
        Kind::Signal(description) => Some(crate::sys::signalfd::read(fd, &description, iov)),
        Kind::Inotify(_) => inotify::read(fd, buf, len),
        Kind::Evdev(_) => crate::sys::evdev::read(fd, buf, len),
        Kind::Kmsg(open) => Some(crate::sys::kmsg::read(fd, &open, iov)),
        Kind::Cgroup(_) if !crate::sys::control::allowed(fd, false) => Some(-(EBADF as i64)),
        Kind::Cgroup(open) => Some(crate::sys::cgroup::read(fd, &open, iov, None)),
        Kind::Sock(_) => net::read_pinned(pin, iov),
        Kind::Dir(_) => Some(-EISDIR),
        // `bpf_dummy_read`; type information has no read.
        Kind::Epoll(_) | Kind::PidFd(_) | Kind::SyncFile | Kind::Binder(_) | Kind::Bpf(_) => {
            Some(-(EINVAL as i64))
        }
        Kind::TracePipe(_) if iov.iter().all(|v| v.iov_len == 0) => Some(0),
        Kind::Control(p) => Some(crate::sys::control::io(fd, &p, iov, None, false)),
        Kind::Snapshot(open) => Some(crate::sys::control::snapshot_read(&open, fd, iov, None)),
        Kind::TracePipe(_) | Kind::Random => None,
        Kind::Ashmem(open) => Some(crate::sys::ashmem::read(&open, fd, iov, None)),
        Kind::Memory(_) => {
            let mut total = 0i64;
            for v in iov {
                match memfd::rw(fd, v.iov_base as u64, v.iov_len, None, false)? {
                    n if n < 0 => return Some(if total > 0 { total } else { n }),
                    n => {
                        total += n;
                        if (n as usize) < v.iov_len {
                            break;
                        }
                    }
                }
            }
            Some(total)
        }
    }
}

pub(super) fn special_write_kernel(pin: &fdtab::Pinned, iov: &[libc::iovec]) -> Option<i64> {
    if (pin.regular_access().is_some() || pin.pipe().is_some()) && pin.kind().is_none() {
        return None;
    }
    if pin.socket_allowed() && matches!(pin.kind(), Some(Kind::Sock(_))) {
        return net::write_pinned(pin, iov);
    }
    use std::os::fd::AsRawFd;
    let fd = pin.descriptor().as_raw_fd();
    if is_path_fd(fd) {
        return Some(-(EBADF as i64));
    }
    if let Some(result) = crate::sys::fuse_device::rw(fd, iov, true) {
        return Some(result);
    }
    if let Some(error) = crate::sys::fuse_client::inherited_error(fd) {
        return Some(-(error as i64));
    }
    if let Some(result) = crate::sys::fuse_client::rw(fd, iov, None, true) {
        return Some(result);
    }
    let k = fdtab::get(fd)?;
    let (buf, len) = first(iov);
    match k {
        Kind::Regular(description) => Some(description.rw(
            unsafe { std::os::fd::BorrowedFd::borrow_raw(fd) },
            iov,
            None,
            true,
        )),
        Kind::ProcMem(open) => Some(crate::sys::proc_mem::rw(fd, open, iov, None, true)),
        Kind::Pty(description) => Some(description.rw(iov, true)),
        Kind::Path(_) => Some(-(EBADF as i64)),
        Kind::Event(_) | Kind::Timer(_) => event::write(fd, buf, len),
        Kind::Signal(_) => Some(-(EINVAL as i64)),
        Kind::Sock(_) => net::write_pinned(pin, iov),
        Kind::Evdev(_) => crate::sys::evdev::write(fd, buf, len),
        Kind::Kmsg(open) => Some(crate::sys::kmsg::write(&open, iov)),
        Kind::Cgroup(_) if !crate::sys::control::allowed(fd, true) => Some(-(EBADF as i64)),
        Kind::Cgroup(open) => Some(crate::sys::cgroup::write(fd, &open, iov, None)),
        Kind::Dir(_) => Some(-(EBADF as i64)),
        // `bpf_dummy_write`; type information has no write.
        Kind::Epoll(_)
        | Kind::Inotify(_)
        | Kind::PidFd(_)
        | Kind::SyncFile
        | Kind::Binder(_)
        | Kind::Bpf(_) => Some(-(EINVAL as i64)),
        Kind::TracePipe(_) => Some(-(EBADF as i64)),
        Kind::Snapshot(open) => Some(crate::sys::control::snapshot_write(&open, fd, iov)),
        Kind::Control(p) => Some(crate::sys::control::io(fd, &p, iov, None, true)),
        Kind::Random => Some(crate::sys::random::write(iov)),
        // `ashmem_fops` has no write.
        Kind::Ashmem(_) => Some(-(EINVAL as i64)),
        Kind::Memory(_) => {
            if memfd::write_sealed(fd) {
                return Some(-EPERM);
            }
            let mut total = 0i64;
            for v in iov {
                let n = memfd::rw(fd, v.iov_base as u64, v.iov_len, None, true)?;
                if n < 0 {
                    return Some(if total > 0 { total } else { n });
                }
                total += n;
            }
            Some(total)
        }
    }
}

/// pread/pwrite on an fd with Linux state. None: a plain host fd.
pub(super) fn special_pio_kernel(
    fd: i32,
    buf: u64,
    len: usize,
    pos: i64,
    write: bool,
) -> Option<i64> {
    if is_path_fd(fd) {
        return Some(-(EBADF as i64));
    }
    if crate::sys::fuse_device::is_device(fd) {
        return Some(-29);
    }
    if let Some(result) = crate::sys::fuse_client::rw(fd, &one(buf, len), Some(pos), write) {
        return Some(result);
    }
    match fdtab::get(fd)? {
        Kind::Regular(description) => Some(description.rw(
            unsafe { std::os::fd::BorrowedFd::borrow_raw(fd) },
            &one(buf, len),
            Some(pos),
            write,
        )),
        Kind::ProcMem(open) => Some(crate::sys::proc_mem::rw(
            fd,
            open,
            &one(buf, len),
            Some(pos as u64),
            write,
        )),
        Kind::Path(_) => Some(-(EBADF as i64)),
        Kind::Memory(_) => {
            if write && memfd::write_sealed(fd) {
                return Some(-EPERM);
            }
            memfd::rw(fd, buf, len, Some(pos), write)
        }
        Kind::Dir(_) if !write => Some(-EISDIR),
        Kind::Binder(_) => Some(-(EINVAL as i64)),
        Kind::Snapshot(open) if write => Some(crate::sys::control::snapshot_write(
            &open,
            fd,
            &one(buf, len),
        )),
        Kind::Snapshot(open) => Some(crate::sys::control::snapshot_read(
            &open,
            fd,
            &one(buf, len),
            Some(pos as u64),
        )),
        Kind::Control(p) => Some(crate::sys::control::io(
            fd,
            &p,
            &one(buf, len),
            Some(pos as u64),
            write,
        )),
        Kind::Random if write => Some(crate::sys::random::write(&one(buf, len))),
        Kind::Random => None,
        Kind::Ashmem(_) if write => Some(-(EINVAL as i64)),
        Kind::Ashmem(open) => Some(crate::sys::ashmem::read(
            &open,
            fd,
            &one(buf, len),
            Some(pos),
        )),
        // devkmsg's reads and writes take no position.
        Kind::Kmsg(open) if write => Some(crate::sys::kmsg::write(&open, &one(buf, len))),
        Kind::Kmsg(open) => Some(crate::sys::kmsg::read(fd, &open, &one(buf, len))),
        Kind::Cgroup(_) if !crate::sys::control::allowed(fd, write) => Some(-(EBADF as i64)),
        Kind::Cgroup(open) if write => Some(crate::sys::cgroup::write(
            fd,
            &open,
            &one(buf, len),
            Some(pos as u64),
        )),
        Kind::Cgroup(open) => Some(crate::sys::cgroup::read(
            fd,
            &open,
            &one(buf, len),
            Some(pos as u64),
        )),
        _ => Some(-ESPIPE),
    }
}

fn one(buf: u64, len: usize) -> [libc::iovec; 1] {
    [libc::iovec {
        iov_base: buf as *mut _,
        iov_len: len,
    }]
}

pub fn read(mut a: [u64; 6]) -> i64 {
    a[1] = crate::sys::user_memory::user_addr(a[1]);
    let (fd, buf, len) = (a[0] as i32, a[1], a[2] as usize);
    if let Some(r) = crate::sys::private_offset::read_cached(fd, buf, len) {
        return r;
    }
    if let Some(r) = special_read(fd, &one(buf, len), true) {
        return r;
    }
    // SAFETY: guest buffer.
    errno::check(unsafe { blocking::read(fd, buf as *mut _, len) } as i64)
}

pub fn write(mut a: [u64; 6]) -> i64 {
    a[1] = crate::sys::user_memory::user_addr(a[1]);
    let (fd, buf, len) = (a[0] as i32, a[1], a[2] as usize);
    if let Some(r) = special_write(fd, &one(buf, len)) {
        return r;
    }
    let len = match space::charge(fd, len as u64) {
        Ok(n) => n as usize,
        Err(e) => return e,
    };
    // SAFETY: guest buffer.
    errno::check(unsafe { blocking::write(fd, buf as *const _, len) } as i64)
}

pub fn pread64(mut a: [u64; 6]) -> i64 {
    a[1] = crate::sys::user_memory::user_addr(a[1]);
    if let Some(r) = special_pio(a[0] as i32, a[1], a[2] as usize, a[3] as i64, false) {
        return r;
    }
    // SAFETY: guest buffer.
    errno::check(
        unsafe { libc::pread(a[0] as i32, a[1] as *mut _, a[2] as usize, a[3] as i64) } as i64,
    )
}

pub fn pwrite64(mut a: [u64; 6]) -> i64 {
    a[1] = crate::sys::user_memory::user_addr(a[1]);
    if let Some(r) = special_pio(a[0] as i32, a[1], a[2] as usize, a[3] as i64, true) {
        return r;
    }
    let len = match space::charge(a[0] as i32, a[2]) {
        Ok(n) => n as usize,
        Err(e) => return e,
    };
    // SAFETY: guest buffer.
    errno::check(unsafe { libc::pwrite(a[0] as i32, a[1] as *const _, len, a[3] as i64) } as i64)
}

pub(super) fn check_io_access(pin: &fdtab::Pinned, write: bool) -> Result<(), errno::Errno> {
    if matches!(pin.kind(), Some(Kind::Path(_))) {
        return Err(EBADF);
    }
    if !write && matches!(pin.kind(), Some(Kind::Dir(_))) {
        return Err(EISDIR as errno::Errno);
    }
    // Always open for both.
    if matches!(pin.kind(), Some(Kind::Event(_) | Kind::Sock(_))) {
        return Ok(());
    }
    if let Some(Kind::Snapshot(open)) = pin.kind() {
        use std::os::fd::AsRawFd;
        return crate::sys::control::snapshot_access(open, pin.descriptor().as_raw_fd(), write);
    }
    if let Some(Kind::ProcMem(open)) = pin.kind() {
        let mode = open.mode;
        if mode == 3 || write && mode == 0 || !write && mode == 1 {
            return Err(EBADF);
        }
    } else if let Some(Kind::Regular(description)) = pin.kind() {
        let mode = description.flags & 3;
        if mode == 3 || write && mode == 0 || !write && mode == 1 {
            return Err(EBADF);
        }
    } else if let Some(pipe) = pin.pipe() {
        use crate::sys::poll::PipeEnd;
        if pipe.end == if write { PipeEnd::Read } else { PipeEnd::Write } {
            return Err(EBADF);
        }
    } else if let Some(mode) = pin.regular_access() {
        if write && mode == libc::O_RDONLY || !write && mode == libc::O_WRONLY {
            return Err(EBADF);
        }
    } else {
        use std::os::fd::AsRawFd;
        let flags = unsafe { libc::fcntl(pin.descriptor().as_raw_fd(), libc::F_GETFL) };
        if flags < 0 {
            return Err(errno::last());
        }
        let mode = flags & libc::O_ACCMODE;
        if write && mode == libc::O_RDONLY || !write && mode == libc::O_WRONLY {
            return Err(EBADF);
        }
    }
    Ok(())
}
