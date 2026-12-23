//! `dup`, `pipe2`, record locks, `fcntl`, `ioctl` and `close_range`.

use super::open::{EPERM, O_ASYNC, open_flags_from_host};
use super::stat::put_user_struct;
use super::*;

pub fn dup(a: [u64; 6]) -> i64 {
    let _guard = fdtab::lifecycle();
    let fd = a[0] as i32;
    if let Err(error) = fdtab::require_guest_visible(fd) {
        return -(error as i64);
    }
    let result = unsafe { libc::dup(fd) };
    if result < 0 {
        return -(errno::last() as i64);
    }
    fdtab::on_dup(fd, result);
    if let Err(error) = fdtab::publish_guest(result) {
        fdtab::on_close(result);
        unsafe {
            libc::close(result);
        }
        return -(error as i64);
    }
    result as i64
}

pub fn dup3(a: [u64; 6]) -> i64 {
    crate::sys::close_effects::run(|| dup3_inner(a))
}

pub(in crate::sys) fn check_dup3(old: i32, new: i32, flags: u64) -> Result<(), errno::Errno> {
    if old == new || flags & !O_CLOEXEC != 0 {
        return Err(errno::EINVAL);
    }
    if new < 0 || new as u64 >= crate::sys::cred::fd_limit() {
        return Err(errno::EBADF);
    }
    Ok(())
}

fn dup3_inner(a: [u64; 6]) -> i64 {
    let (old, new, flags) = (a[0] as i32, a[1] as i32, a[2]);
    if let Err(e) = check_dup3(old, new, flags) {
        return -(e as i64);
    }
    let guard = match fdtab::close_admission(new) {
        Ok(guard) => guard,
        Err(error) => return -(error as i64),
    };
    if let Err(error) = fdtab::require_guest_visible(old) {
        return -(error as i64);
    }
    if fdtab::is_hidden(new)
        || (!fdtab::visible(new) && unsafe { libc::fcntl(new, libc::F_GETFD) } >= 0)
    {
        return -(EBADF as i64);
    }
    let retained = fdtab::get(new);
    let retained_fuse = crate::sys::fuse_client::get(new);
    let socket = matches!(retained, Some(Kind::Sock(_)));
    let posix = match fdtab::guest_close_owner(new) {
        Ok(owner) => owner,
        Err(error) => return -(error as i64),
    };
    let was_visible = fdtab::visible(new);
    if was_visible {
        if let Err(error) = fdtab::withdraw_guest(new) {
            return -(error as i64);
        }
    }
    let result = unsafe { libc::dup2(old, new) };
    if result < 0 {
        let error = errno::last();
        let restored = if was_visible {
            fdtab::publish_existing(new)
        } else {
            Ok(())
        };
        drop(guard);
        drop(retained);
        drop(retained_fuse);
        return -(restored.err().unwrap_or(error) as i64);
    }
    fdtab::on_dup(old, new);
    let result = if flags & O_CLOEXEC != 0
        && unsafe { libc::fcntl(new, libc::F_SETFD, libc::FD_CLOEXEC) } < 0
    {
        -(errno::last() as i64)
    } else {
        fdtab::publish_existing(new)
            .map(|_| new as i64)
            .unwrap_or_else(|error| -(error as i64))
    };
    let binder_flush = guard.finish(was_visible);
    drop(retained);
    drop(retained_fuse);
    if socket {
        crate::sys::close_effects::note_socket_close();
    }
    fdtab::report_replaced_flush(binder_flush);
    match fdtab::finish_guest_close(posix) {
        Ok(()) => result,
        Err(error) => -(error as i64),
    }
}

pub fn pipe2(a: [u64; 6]) -> i64 {
    const O_DIRECT: u64 = 0o200000;
    let (out, flags) = (a[0], a[1]);
    if flags & !(O_CLOEXEC | O_NONBLOCK | O_DIRECT) != 0 {
        return -(EINVAL as i64);
    }
    if let Err(error) = crate::sys::user_memory::prepare_write(out, 8) {
        return -(error as i64);
    }
    let mut fds = [0i32; 2];
    let txn = user_try!(crate::sys::shared_files::begin(false));
    // SAFETY: pipe into a local array.
    if unsafe { libc::pipe(fds.as_mut_ptr()) } < 0 {
        return -(errno::last() as i64);
    }
    for fd in fds {
        fdtab::set_flags(fd, flags & O_NONBLOCK != 0, flags & O_CLOEXEC != 0);
    }
    crate::sys::shared_files::pair(txn, fds, out)
}

// Linux fcntl commands.
pub(super) const F_DUPFD: u64 = 0;

pub(super) const F_GETFD: u64 = 1;

pub(super) const F_SETFD: u64 = 2;

pub(super) const F_GETFL: u64 = 3;

const F_SETFL: u64 = 4;

const F_GETLK: u64 = 5;

const F_SETLK: u64 = 6;

const F_SETLKW: u64 = 7;

const F_OFD_GETLK: u64 = 36;

const F_OFD_SETLK: u64 = 37;

const F_OFD_SETLKW: u64 = 38;

pub(super) const F_DUPFD_CLOEXEC: u64 = 1030;

const F_SETPIPE_SZ: u64 = 1031;

const F_GETPIPE_SZ: u64 = 1032;

const F_ADD_SEALS: u64 = 1033;

const F_GET_SEALS: u64 = 1034;

const CAP_SYS_RESOURCE: u32 = 24;

/// What a Darwin pipe holds, `/proc/sys/fs/pipe-max-size`.
pub(in crate::sys) const PIPE_SIZE: i64 = 65536;

/// What the pipe `fd` holds: a named FIFO, a pair of sockets to Darwin,
/// holds less. None: no pipe.
fn pipe_capacity(fd: i32) -> Option<i64> {
    crate::sys::poll::pipe(fd, fdtab::get(fd).as_ref())?;
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: fstat into a local.
    (unsafe { libc::fstat(fd, &mut st) } == 0).then_some(if st.st_nlink == 0 && st.st_dev == 0 {
        PIPE_SIZE
    } else {
        8192
    })
}

// Darwin's open-file-description locks (sys/fcntl.h, private).
const DARWIN_F_OFD_SETLK: i32 = 90;

pub(in crate::sys) const DARWIN_F_OFD_SETLKW: i32 = 91;

const DARWIN_F_OFD_GETLK: i32 = 92;

/// Linux arm64 `struct flock` { short type, whence; off_t start, len;
/// pid_t pid; }.
#[repr(C)]
#[derive(Clone, Copy)]
struct LinuxFlock {
    l_type: i16,
    l_whence: i16,
    _pad: i32,
    l_start: i64,
    l_len: i64,
    l_pid: i32,
    _pad2: i32,
}

fn lock(fd: i32, cmd: u64, arg: u64) -> i64 {
    if matches!(cmd, F_GETLK | F_SETLK | F_SETLKW) {
        let mut bytes = match crate::sys::fsverity_ioctl::read::<32>(arg) {
            Ok(bytes) => bytes,
            Err(error) => return -(error as i64),
        };
        if cmd != F_GETLK
            && i16::from_le_bytes(bytes[..2].try_into().unwrap()) != 2
            && matches!(fdtab::get(fd),Some(Kind::Regular(description))if description.flags&3==3)
        {
            return -(EBADF as i64);
        }
        let result = crate::sys::posix_locks::dispatch(
            unsafe { std::os::fd::BorrowedFd::borrow_raw(fd) },
            cmd,
            bytes.as_mut_ptr() as u64,
        );
        if result == 0 && cmd == F_GETLK {
            return crate::sys::fsverity_ioctl::write(arg, &bytes)
                .map(|_| 0)
                .unwrap_or_else(|error| -(error as i64));
        }
        return result;
    }
    // SAFETY: guest struct flock.
    let bytes = match crate::sys::fsverity_ioctl::read::<32>(arg) {
        Ok(bytes) => bytes,
        Err(error) => return -(error as i64),
    };
    let mut l = unsafe { (bytes.as_ptr() as *const LinuxFlock).read_unaligned() };
    if cmd != F_OFD_GETLK
        && l.l_type != 2
        && matches!(fdtab::get(fd),Some(Kind::Regular(description))if description.flags&3==3)
    {
        return -(EBADF as i64);
    }
    let ty = match l.l_type {
        0 => libc::F_RDLCK,
        1 => libc::F_WRLCK,
        2 => libc::F_UNLCK,
        _ => return -(EINVAL as i64),
    };
    let mut h = libc::flock {
        l_start: l.l_start,
        l_len: l.l_len,
        l_pid: 0,
        l_type: ty,
        l_whence: l.l_whence,
    };
    let hcmd = match cmd {
        F_OFD_GETLK => DARWIN_F_OFD_GETLK,
        F_OFD_SETLK => DARWIN_F_OFD_SETLK,
        _ => DARWIN_F_OFD_SETLKW,
    };
    // SAFETY: fcntl with a local struct flock.
    if unsafe { libc::fcntl(fd, hcmd, &mut h) } < 0 {
        return -(errno::last() as i64);
    }
    if cmd == F_OFD_GETLK {
        l.l_type = match h.l_type as i32 {
            t if t == libc::F_RDLCK as i32 => 0,
            t if t == libc::F_WRLCK as i32 => 1,
            _ => 2,
        };
        l.l_start = h.l_start;
        l.l_len = h.l_len;
        l.l_whence = h.l_whence;
        l.l_pid = -1;
        // SAFETY: guest struct flock.
        return put_user_struct(&l, arg);
    }
    0
}

fn dup_from(fd: i32, min: i32, cloexec: bool) -> i64 {
    let _guard = fdtab::lifecycle();
    if let Err(error) = fdtab::require_guest_visible(fd) {
        return -(error as i64);
    }
    if min < 0 || min as u64 >= crate::sys::cred::fd_limit() {
        return -(EINVAL as i64);
    }
    let cmd = if cloexec {
        libc::F_DUPFD_CLOEXEC
    } else {
        libc::F_DUPFD
    };
    // SAFETY: plain fcntl.
    let r = unsafe { libc::fcntl(fd, cmd, min) };
    if r < 0 {
        return -(errno::last() as i64);
    }
    fdtab::on_dup(fd, r);
    fdtab::publish_guest(r)
        .map(|_| r as i64)
        .unwrap_or_else(|error| {
            fdtab::on_close(r);
            unsafe {
                libc::close(r);
            }
            -(error as i64)
        })
}

pub fn fcntl(a: [u64; 6]) -> i64 {
    let (original, cmd, arg) = (a[0] as i32, a[1], a[2]);
    if matches!(cmd, F_DUPFD | F_DUPFD_CLOEXEC) {
        return dup_from(original, arg as i32, cmd == F_DUPFD_CLOEXEC);
    }
    if matches!(cmd, F_GETFD | F_SETFD) {
        let _guard = fdtab::lifecycle();
        if let Err(error) = fdtab::require_guest_visible(original) {
            return -(error as i64);
        }
        return errno::check(unsafe {
            if cmd == F_GETFD {
                let flags = libc::fcntl(original, libc::F_GETFD);
                if flags < 0 {
                    return -(errno::last() as i64);
                }
                // FD_CLOEXEC is the Linux descriptor state. Darwin also
                // exposes FD_CLOFORK, which must never reach the guest.
                flags & libc::FD_CLOEXEC
            } else {
                libc::fcntl(original, libc::F_SETFD, arg as i32 & libc::FD_CLOEXEC)
            }
        } as i64);
    }
    use std::os::fd::AsRawFd;
    // A regular file's nonblocking lock needs neither a duplicate that
    // outlives a close nor the file's fasync.
    let nonblocking = matches!(cmd, F_GETLK | F_SETLK | F_OFD_GETLK | F_OFD_SETLK);
    let pin = match if nonblocking {
        fdtab::pin_guest_io(original)
    } else {
        fdtab::pin_guest(original)
    } {
        Ok(pin) => pin,
        Err(error) => return -(error as i64),
    };
    let fd = pin.descriptor().as_raw_fd();
    if nonblocking
        && (matches!(pin.kind(), Some(Kind::Regular(_))) || pin.regular_access().is_some())
    {
        return lock(fd, cmd, arg);
    }
    if let Some(Kind::Path(path)) = fdtab::get(fd) {
        if cmd == F_GETFL {
            return path.flags as i64;
        }
        if !matches!(cmd, F_DUPFD | F_DUPFD_CLOEXEC | F_GETFD | F_SETFD) {
            return -(EBADF as i64);
        }
    }
    if (crate::sys::control::shared(pin.kind()) || matches!(pin.kind(), Some(Kind::ProcMem(_))))
        && matches!(cmd, F_GETFL | F_SETFL)
    {
        return crate::sys::control::flags(fd, (cmd == F_SETFL).then(|| open_flags_to_host(arg)))
            .map(|flags| {
                if cmd == F_GETFL {
                    open_flags_from_host(flags) as i64
                } else {
                    0
                }
            })
            .unwrap_or_else(|e| -(e as i64));
    }
    if crate::sys::fuse_client::get(fd).is_some() && matches!(cmd, F_GETFL | F_SETFL) {
        return crate::sys::fuse::description_flags(fd, (cmd == F_SETFL).then_some(arg as u32))
            .map(|flags| if cmd == F_GETFL { flags as i64 } else { 0 })
            .unwrap_or_else(|error| -(error as i64));
    }
    if let Some(Kind::Pty(description)) = pin.kind() {
        if cmd == F_GETFL {
            return description.flags() as i64;
        }
        if cmd == F_SETFL {
            return description
                .set_flags(arg)
                .and_then(|()| crate::sys::fasync::status_changed(fd, original))
                .map_or_else(|error| -(error as i64), |()| 0);
        }
    }
    if let Some(Kind::Inotify(ino)) = pin.kind() {
        if let Some(result) = ino.owner_fcntl(cmd, arg) {
            return result;
        }
        if cmd == F_SETFL
            && let Err(error) = inotify::set_async(ino, fd, original, arg & O_ASYNC != 0)
        {
            return -(error as i64);
        }
    }
    // O_ASYNC that the layer keeps, not the host file: an inotify's, a
    // host tty's.
    let mut kept_async = matches!(pin.kind(), Some(Kind::Inotify(_)));
    if !kept_async {
        let source = match crate::sys::fasync::Source::of(fd, pin.kind()) {
            Ok(source) => source,
            Err(error) => return -(error as i64),
        };
        if let Some(result) = crate::sys::fasync::fcntl(fd, original, source, cmd, arg) {
            return result;
        }
        kept_async = source.keeps_async();
        if cmd == F_SETFL
            && kept_async
            && let Err(error) =
                crate::sys::fasync::set_kept_async(original, source, arg & O_ASYNC != 0)
        {
            return -(error as i64);
        }
    }
    // SAFETY: fcntl with integer arguments.
    unsafe {
        match cmd {
            F_DUPFD => dup_from(fd, arg as i32, false),
            F_DUPFD_CLOEXEC => dup_from(fd, arg as i32, true),
            F_GETFL => {
                if let Some(Kind::Bpf(open)) = fdtab::get(fd) {
                    return open.access as i64;
                }
                let r = libc::fcntl(fd, libc::F_GETFL);
                if r < 0 {
                    -(errno::last() as i64)
                } else {
                    let mut flags = open_flags_from_host(r);
                    if matches!(fdtab::get(fd), Some(Kind::Event(_))) {
                        flags = (flags & !O_ACCMODE) | 2;
                    }
                    if let Some(Kind::Regular(description)) = fdtab::get(fd) {
                        flags = (flags & !O_ACCMODE) | (description.flags & O_ACCMODE);
                    }
                    if let Some(o) = memfd::native::get(fd) {
                        flags = (flags & !O_ACCMODE) | o.access() as u64 | 0x8000;
                    }
                    if let Some(Kind::ProcMem(open)) = fdtab::get(fd) {
                        flags = (flags & !O_ACCMODE) | open.mode as u64;
                    }
                    if matches!(fdtab::get(fd), Some(Kind::TracePipe(_))) {
                        flags &= !O_ACCMODE;
                    }
                    if kept_async {
                        flags &= !O_ASYNC;
                    }
                    let layer = match fdtab::get(fd) {
                        Some(Kind::Inotify(ino)) => ino.is_async(),
                        _ => kept_async && crate::sys::fasync::kept_async(original),
                    };
                    if layer {
                        flags |= O_ASYNC;
                    }
                    flags as i64
                }
            }
            F_SETFL => {
                let mut host = open_flags_to_host(arg) & !libc::O_ACCMODE;
                if kept_async {
                    host &= !libc::O_ASYNC;
                }
                fdtab::set_status_flags(fd, host)
                    .and_then(|()| crate::sys::fasync::status_changed(fd, original))
                    .map_or_else(|error| -(error as i64), |()| 0)
            }
            F_GETLK | F_SETLK | F_SETLKW | F_OFD_GETLK | F_OFD_SETLK | F_OFD_SETLKW => {
                lock(fd, cmd, arg)
            }
            F_SETPIPE_SZ | F_GETPIPE_SZ => match pipe_capacity(fd) {
                None => -(EBADF as i64),
                Some(size) if cmd == F_GETPIPE_SZ || arg as u32 as i64 <= size => size,
                Some(_) if arg as u32 > 1 << 31 => -(EINVAL as i64),
                // Darwin's pipes do not grow: past the most there is.
                Some(_) if crate::sys::cred::capable(CAP_SYS_RESOURCE) => -(errno::ENOMEM as i64),
                Some(_) => -EPERM,
            },
            F_ADD_SEALS => memfd::add_seals(fd, arg as u32),
            F_GET_SEALS => memfd::get_seals(fd),
            _ => {
                if libc::fcntl(fd, libc::F_GETFD) < 0 {
                    -(EBADF as i64)
                } else {
                    -(EINVAL as i64)
                }
            }
        }
    }
}

pub(super) const FIONREAD: u64 = 0x541b;

const FIONBIO: u64 = 0x5421;

const FIONCLEX: u64 = 0x5450;

const FIOCLEX: u64 = 0x5451;

const FIOASYNC: u64 = 0x5452;

pub fn ioctl(a: [u64; 6]) -> i64 {
    if matches!(a[1], FIOCLEX | FIONCLEX) {
        let _guard = fdtab::lifecycle();
        let fd = a[0] as i32;
        if let Err(error) = fdtab::require_guest_visible(fd) {
            return -(error as i64);
        }
        if is_path_fd(fd) {
            return -(EBADF as i64);
        }
        return errno::check(unsafe {
            libc::fcntl(
                fd,
                libc::F_SETFD,
                if a[1] == FIOCLEX { libc::FD_CLOEXEC } else { 0 },
            )
        } as i64);
    }
    let fd = a[0] as i32;
    if a[1] as u32 == aim_binder_driver::uapi::BINDER_WRITE_READ {
        return match fdtab::pin_binder_ioctl(fd) {
            Ok(pin) => ioctl_pinned(a, pin),
            Err(error) => -(error as i64),
        };
    }
    if crate::sys::ashmem::is_request(a[1])
        && let Some(Ok(open)) = fdtab::ashmem(fd)
        && let Some(result) = crate::sys::ashmem::ioctl(&open, fd, a[1], a[2])
    {
        return result;
    }
    match fdtab::pin_guest(fd) {
        Ok(pin) => ioctl_pinned(a, pin),
        Err(error) => -(error as i64),
    }
}

fn ioctl_pinned(a: [u64; 6], owner: impl std::borrow::Borrow<fdtab::Pinned>) -> i64 {
    let pin = owner.borrow();
    use std::os::fd::AsRawFd;
    let fd = pin.descriptor().as_raw_fd();
    if is_path_fd(fd) {
        return -(EBADF as i64);
    }
    let (req, arg) = (a[1], a[2]);
    if req == FIOASYNC {
        let fasync = match pin.kind() {
            Some(Kind::Inotify(_)) => true,
            kind => match crate::sys::fasync::Source::of(fd, kind) {
                Ok(source) => source.has_fasync(),
                Err(error) => return -(error as i64),
            },
        };
        return fioasync(a[0] as i32, arg, fasync);
    }
    if req == FIONBIO {
        if let Some(Kind::Pty(description)) = pin.kind() {
            let on = match crate::sys::user_memory::read_exact(arg, 4) {
                Ok(bytes) => i32::from_le_bytes(bytes.try_into().unwrap()) != 0,
                Err(error) => return -(error as i64),
            };
            let flags = description.flags();
            let flags = if on {
                flags | O_NONBLOCK
            } else {
                flags & !O_NONBLOCK
            };
            return description
                .set_flags(flags)
                .map(|_| 0)
                .unwrap_or_else(|error| -(error as i64));
        }
    }
    if let Some(Kind::Ashmem(open)) = pin.kind()
        && let Some(result) = crate::sys::ashmem::ioctl(open, fd, req, arg)
    {
        return result;
    }
    if let Some(result) = crate::sys::fsverity_ioctl::ioctl(pin, req, arg) {
        return result;
    }
    if crate::sys::fuse_device::is_device(fd) {
        if req != crate::sys::fuse::FUSE_DEV_IOC_CLONE {
            return -(crate::errno::ENOTTY as i64);
        }
        let source = match crate::sys::fsverity_ioctl::read::<4>(arg) {
            Ok(bytes) => i32::from_le_bytes(bytes),
            Err(error) => return -(error as i64),
        };
        let source = match fdtab::pin_guest(source) {
            Ok(source) => source,
            Err(error) => return -(error as i64),
        };
        return crate::sys::fuse::ioctl_clone(fd, source.descriptor().as_raw_fd())
            .map(|_| 0)
            .unwrap_or_else(|error| -(error as i64));
    }
    if let Some(file) = crate::sys::fuse_client::get(fd) {
        return crate::sys::fuse_client::ioctl(&file, req as u32, arg)
            .map(|result| result as i64)
            .unwrap_or_else(|error| -(error as i64));
    }
    if let Some(r) = crate::sys::fscrypt::ioctl(fd, req, arg) {
        return r;
    }
    if let Some(r) = crate::sys::fileattr::ioctl(fd, req, arg) {
        return r;
    }
    if let Some(r) = crate::sys::binder::ioctl(fd, req, arg) {
        if req as u32 == aim_binder_driver::uapi::BINDER_WRITE_READ
            && crate::sys::fork::native::enabled()
            && let Some(th) = crate::sys::thread::current()
        {
            drop(owner);
            th.fork_wait.finish_wait(th);
        }
        return r;
    }
    if let Some(r) = crate::sys::dma_heap::ioctl(fd, req, arg) {
        return r;
    }
    if let Some(r) = crate::sys::evdev::ioctl(fd, req, arg) {
        return r;
    }
    if let Some(r) = crate::sys::netif::ioctl(fd, req, arg) {
        return r;
    }
    if let Some(r) = crate::sys::sync_file::ioctl(fd, req, arg) {
        return r;
    }
    // SAFETY: isatty/ioctl on a guest fd with guest argument buffers.
    unsafe {
        // Linux resolves the fd before the request (`ksys_ioctl`). The
        // device handlers above answer only their own open fds.
        if libc::fcntl(fd, libc::F_GETFD) < 0 {
            return -(EBADF as i64);
        }
        if let Some(r) = crate::sys::tty::ioctl(fd, req, arg) {
            return r;
        }
        match req {
            FIONREAD => {
                let n = match inotify::pending_bytes(fd) {
                    Some(n) => n as i32,
                    None if let Some(r) = crate::sys::net::fionread(fd) => match r {
                        Ok(n) => n,
                        Err(error) => return error,
                    },
                    None => {
                        let mut n = 0i32;
                        if libc::ioctl(fd, libc::FIONREAD, &mut n) < 0 {
                            return -(errno::last() as i64);
                        }
                        n
                    }
                };
                crate::sys::user_memory::write_exact(arg, &n.to_le_bytes())
                    .map(|_| 0)
                    .unwrap_or_else(|error| -(error as i64))
            }
            FIONBIO => {
                let on = match crate::sys::fsverity_ioctl::read::<4>(arg) {
                    Ok(bytes) => i32::from_le_bytes(bytes) != 0,
                    Err(error) => return -(error as i64),
                };
                let fl = libc::fcntl(fd, libc::F_GETFL);
                if fl < 0 {
                    return -(errno::last() as i64);
                }
                let fl = if on {
                    fl | libc::O_NONBLOCK
                } else {
                    fl & !libc::O_NONBLOCK
                };
                fdtab::set_status_flags(fd, fl).map_or_else(|error| -(error as i64), |()| 0)
            }
            _ => -(ENOTTY as i64),
        }
    }
}

/// `ioctl_fioasync`: set O_ASYNC as `*arg` says, as F_SETFL would; a
/// change is ENOTTY on a file without fasync.
fn fioasync(fd: i32, arg: u64, fasync: bool) -> i64 {
    let on = match crate::sys::fsverity_ioctl::read::<4>(arg) {
        Ok(bytes) => i32::from_le_bytes(bytes) != 0,
        Err(error) => return -(error as i64),
    };
    let flags = fcntl([fd as u64, F_GETFL, 0, 0, 0, 0]);
    if flags < 0 || (flags as u64 & O_ASYNC != 0) == on {
        return flags.min(0);
    }
    if !fasync {
        return -(ENOTTY as i64);
    }
    let flags = if on {
        flags as u64 | O_ASYNC
    } else {
        flags as u64 & !O_ASYNC
    };
    fcntl([fd as u64, F_SETFL, flags, 0, 0, 0])
}

/// execve in place: prepare every close-on-exec owner release before any
/// native descriptor close makes the new image observable to a waiter.
pub fn close_on_exec() -> Result<(), errno::Errno> {
    let mut targets = Vec::new();
    for fd in crate::sys::fd_visibility::visible() {
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
        if flags < 0 {
            let error = errno::last();
            if error == EBADF {
                continue;
            }
            return Err(error);
        }
        if flags & libc::FD_CLOEXEC != 0 {
            targets.push(fd);
        }
    }
    fdtab::close_exec_batch(targets)
}

pub fn close_range(a: [u64; 6]) -> i64 {
    let (lo, hi, flags) = (a[0] as u32, a[1] as u32, a[2]);
    if flags & !6 != 0 || lo > hi {
        return -(EINVAL as i64);
    }
    if flags & 2 != 0 && !crate::sys::thread::alone() {
        return -95;
    }
    if flags & 2 != 0
        && let Err(error) = crate::sys::shared_files::unshare()
    {
        return -(error as i64);
    }
    for fd in crate::sys::fd_visibility::visible() {
        let u = fd as u32;
        if u < lo || u > hi {
            continue;
        }
        if flags & 4 != 0 {
            let _guard = fdtab::lifecycle();
            if !fdtab::visible(fd) {
                continue;
            }
            // SAFETY: plain fcntl on a guest fd.
            unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) };
        } else {
            close([fd as u64, 0, 0, 0, 0, 0]);
        }
    }
    0
}
