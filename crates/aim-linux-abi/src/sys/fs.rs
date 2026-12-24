//! File descriptor syscalls: open, read/write, stat, fcntl, ioctl. Guest
//! fds are host fds; paths go through the guest root (`vfs`); flags and
//! `struct stat` are translated between Linux and Darwin. Fds with Linux
//! state of their own (`fdtab`) dispatch to their owner.

use std::borrow::Cow;
use std::ffi::CString;
use std::os::unix::{ffi::OsStrExt, fs::OpenOptionsExt};

use super::fdtab::{self, Kind};
use super::{attrs, dir, event, inotify, memfd, net, space};
use crate::errno::{self, EACCES, EBADF, EINVAL, ENOENT, ENOTTY, ERANGE};
use crate::sys::{guest_cstr, procfs};
use crate::vfs;

mod descriptor;
mod open;
mod rw;
mod stat;
mod vectored;

#[cfg(test)]
pub(super) use open::O_CREAT;

#[cfg(test)]
use descriptor::F_SETFD;
pub(super) use descriptor::{F_DUPFD_CLOEXEC, PIPE_SIZE, check_dup3};
pub use descriptor::{close_on_exec, close_range, dup, dup3, fcntl, ioctl, pipe2};
pub use open::openat;
use open::{AT_EACCESS, EROFS, image_call, resolve_as};
pub(super) use open::{
    AT_EMPTY_PATH, AT_SYMLINK_NOFOLLOW, O_ACCMODE, O_CLOEXEC, O_NONBLOCK, O_PATH, O_TRUNC,
    check_writable, created_mode, open_flags_to_host, openat_as,
};
#[cfg(test)]
use open::{O_DIRECTORY, O_EXCL, O_NOFOLLOW, open_permissions, openat_host};
pub(super) use rw::{appends, is_path_fd, read_for_copy};
pub use rw::{pread64, pwrite64, read, write};
use stat::attrs_host;
pub use stat::{fstat, fstatfs, newfstatat, statfs, statx};
pub(super) use stat::{kernel_dev, position};
pub(super) use stat::{
    kernel_fs_magic, resolved_parent, stat_at, stat_fd, stat_fd_kernel, stat_resolved,
    stat_resolved_parent,
};
#[cfg(test)]
use stat::{stat_at_as, stat_fd_guest};
pub(super) use vectored::{check_access, check_copy_range, is_directory};
pub use vectored::{lseek, preadv, readv, vmsplice, writev};

pub(crate) static IMAGE: aim_hostcall::HostModule = aim_hostcall::HostModule {
    id: aim_hostcall::module::IMAGE,
    name: "image",
    version: aim_hostcall::image::VERSION,
    call: image_call,
};

pub fn close(a: [u64; 6]) -> i64 {
    let mut inner = 0;
    let mut evidence = None;
    let result = super::close_effects::run(|| {
        inner = close_inner(a, &mut evidence);
        inner
    });
    if result != inner {
        if let Some(evidence) = evidence {
            evidence.failure(
                "close-wrapper",
                result,
                if inner == 0 { 0 } else { i32::MIN },
                0,
            );
        }
    }
    result
}
struct CloseEvidence {
    fd: i32,
    visible: bool,
    hidden: bool,
    fd_flags: i32,
    file_flags: i32,
    mode: u32,
    kind: &'static str,
}
impl CloseEvidence {
    fn capture(fd: i32) -> Self {
        let saved = unsafe { *libc::__error() };
        let mut stat: libc::stat = unsafe { std::mem::zeroed() };
        let mode = if unsafe { libc::fstat(fd, &mut stat) } == 0 {
            stat.st_mode as u32
        } else {
            0
        };
        let kind = match fdtab::get(fd) {
            None => "plain",
            Some(Kind::Sock(_)) => "socket",
            Some(Kind::Regular(_)) => "regular",
            Some(Kind::Dir(_)) => "directory",
            Some(Kind::Event(_)) => "event",
            Some(Kind::Timer(_)) => "timer",
            Some(Kind::Epoll(_)) => "epoll",
            Some(Kind::Inotify(_)) => "inotify",
            Some(Kind::Path(_)) => "path",
            Some(_) => "other-typed",
        };
        let evidence = Self {
            fd,
            kind,
            visible: fdtab::visible(fd),
            hidden: fdtab::is_hidden(fd),
            fd_flags: unsafe { libc::fcntl(fd, libc::F_GETFD) },
            file_flags: unsafe { libc::fcntl(fd, libc::F_GETFL) },
            mode,
        };
        unsafe {
            *libc::__error() = saved;
        }
        evidence
    }
    fn failure(&self, stage: &str, result: i64, native_ret: i32, native_errno: i32) {
        super::close_effects::diagnostic(format_args!(
            "stage={stage} fd={} visible={} hidden={} fd_flags={} file_flags={} mode={:#x} kind={} result={result} native_ret={native_ret} native_errno={native_errno}",
            self.fd,
            self.visible,
            self.hidden,
            self.fd_flags,
            self.file_flags,
            self.mode,
            self.kind
        ));
    }
}
fn close_inner(a: [u64; 6], capture: &mut Option<CloseEvidence>) -> i64 {
    let fd = a[0] as i32;
    let guard = match fdtab::close_admission(fd) {
        Ok(guard) => guard,
        Err(error) => return -(error as i64),
    };
    *capture = Some(CloseEvidence::capture(fd));
    let evidence = capture.as_ref().unwrap();
    if let Err(error) = fdtab::require_guest_visible(fd) {
        // An fd that is not open at all is close(2)'s EBADF, as a process
        // closing every descriptor before exec sees it; one the layer
        // holds hidden is the fault the record is for.
        if evidence.hidden || evidence.fd_flags >= 0 {
            evidence.failure("pre-visibility", -(error as i64), i32::MIN, 0);
        }
        return -(error as i64);
    }
    let retained = fdtab::get(fd);
    let file = super::fuse_client::get(fd);
    let socket = matches!(retained, Some(Kind::Sock(_)));
    let posix = match fdtab::guest_close_owner(fd) {
        Ok(owner) => owner,
        Err(error) => {
            evidence.failure("prepare-posix", -(error as i64), i32::MIN, 0);
            return -(error as i64);
        }
    };
    if let Err(error) = fdtab::withdraw_guest(fd) {
        evidence.failure("withdraw", -(error as i64), i32::MIN, 0);
        return -(error as i64);
    }
    fdtab::on_close(fd);
    let native_ret = unsafe { libc::close(fd) };
    let native_errno = if native_ret < 0 {
        unsafe { *libc::__error() }
    } else {
        0
    };
    let result = if native_ret < 0 {
        -(errno::from_darwin(native_errno) as i64)
    } else {
        native_ret as i64
    };
    if result < 0 {
        evidence.failure("native-close", result, native_ret, native_errno);
    }
    let binder_flush = guard.finish(result == 0);
    let posix = if result == 0 {
        fdtab::finish_guest_close(posix)
    } else {
        Ok(())
    };
    let flush = file.as_ref().map(|file| {
        super::fuse_cache::flush_file(file).and_then(|_| super::fuse_client::flush(file))
    });
    drop(retained);
    drop(file);
    if result == 0 && socket {
        super::close_effects::note_socket_close();
    }
    if let Err(error) = posix {
        evidence.failure("finish-posix", -(error as i64), native_ret, native_errno);
        return -(error as i64);
    }
    if let Err(error) = binder_flush {
        if result == 0 {
            evidence.failure("finish-binder", -(error as i64), native_ret, native_errno);
            return -(error as i64);
        }
    }
    match flush {
        Some(Err(error)) if result == 0 => {
            evidence.failure("finish-fuse", -(error as i64), native_ret, native_errno);
            -(error as i64)
        }
        _ => result,
    }
}

pub fn readlinkat(a: [u64; 6]) -> i64 {
    let (dirfd, buf, size) = (a[0] as i32, a[2], a[3] as usize);
    // SAFETY: guest path pointer.
    let path = match guest_cstr(a[1]) {
        Ok(path) => path,
        Err(error) => return -(error as i64),
    };
    let path = path.as_slice();
    if size == 0 {
        return -(EINVAL as i64);
    }
    let r = match resolve_as(dirfd, path, false, &super::cred::current(), attrs::FS) {
        Ok(r) => r,
        Err(e) => return -(e as i64),
    };
    if let Some(route) = vfs::fuse_route(&r.guest) {
        return match super::fuse_client::readlink(&route) {
            Ok(bytes) => {
                let count = bytes.len().min(a[3] as usize);
                super::user_memory::write_exact(a[2], &bytes[..count])
                    .map(|_| count as i64)
                    .unwrap_or_else(|error| -(error as i64))
            }
            Err(error) => -(error as i64),
        };
    }
    let target: Vec<u8> = if let Some(t) = procfs::readlink(r.guest.as_bytes()) {
        match t {
            Ok(t) => t,
            Err(e) => return -(e as i64),
        }
    } else {
        let mut tmp = vec![0u8; libc::PATH_MAX as usize];
        // SAFETY: host path, local buffer.
        let n = unsafe { libc::readlink(r.host.as_ptr(), tmp.as_mut_ptr().cast(), tmp.len()) };
        if n < 0 {
            return -(errno::last() as i64);
        }
        tmp.truncate(n as usize);
        match super::fscrypt::link_target(&r.host, tmp) {
            Ok(target) => target,
            Err(error) => return -(error as i64),
        }
    };
    let n = target.len().min(size);
    // SAFETY: guest buffer of `size` bytes.
    super::user_memory::write_exact(buf, &target[..n])
        .map(|_| n as i64)
        .unwrap_or_else(|error| -(error as i64))
}

const R_OK: u64 = 4;
const W_OK: u64 = 2;

pub fn faccessat(dirfd: u64, path: u64, mode: u64, flags: u64) -> i64 {
    // SAFETY: guest path pointer.
    let p = match guest_cstr(path) {
        Ok(path) => path,
        Err(error) => return -(error as i64),
    };
    let p = p.as_slice();
    if mode & !7 != 0 {
        return -(EINVAL as i64);
    }
    let follow = flags & AT_SYMLINK_NOFOLLOW == 0;
    let id = super::cred::current();
    let kind = if flags & AT_EACCESS != 0 {
        attrs::EFFECTIVE
    } else {
        attrs::REAL
    };
    let (r, known) = match vfs::resolve_for_stat(dirfd as i32, p, follow, |dir, stat| {
        attrs::search(dir, &id, kind, stat)
    }) {
        Ok(r) => r,
        Err(e) => return -(e as i64),
    };
    if let Some(route) = vfs::fuse_route(&r.guest) {
        return super::fuse_client::access(&route, mode as u32)
            .map(|_| 0)
            .unwrap_or_else(|error| -(error as i64));
    }
    if super::binder::is_device(&r.guest)
        || super::ashmem::stat(&r.guest).is_some()
        || super::dma_heap::stat(&r.guest).is_some()
    {
        return 0;
    }
    if let Some(s) = procfs::stat(&r.guest, follow) {
        return match s {
            Ok(st) if mode & W_OK != 0 && st.st_mode & 0o222 == 0 => -13,
            Ok(_) => 0,
            Err(e) => -(e as i64),
        };
    }
    if let Some(host) = super::control::resolved(&r) {
        return match super::control::stat(host) {
            Ok(st) if attrs::permits(&st, mode as u32, &id, kind) => 0,
            Ok(_) => -(EACCES as i64),
            Err(e) => -(e as i64),
        };
    }
    if mode & W_OK != 0 && r.read_only() {
        return -EROFS;
    }
    if !attrs::recording() {
        // No guest owners: the host's answer.
        let hflags = if flags & AT_EACCESS != 0 {
            libc::AT_EACCESS
        } else {
            0
        };
        // SAFETY: host path.
        let h = unsafe { libc::faccessat(libc::AT_FDCWD, r.host.as_ptr(), mode as i32, hflags) };
        return if h < 0 { -(errno::last() as i64) } else { 0 };
    }
    // The file exists, and the guest identity passes the recorded owner
    // and mode. A host access(2) would only add the host user's view, and
    // costs a security check a stat does not (#446).
    let mut st = if let Some(stat) = known.or_else(|| r.image_stat()) {
        stat
    } else {
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        // SAFETY: host path, local buffer.
        let got = unsafe {
            if follow {
                libc::stat(r.host.as_ptr(), &mut st)
            } else {
                libc::lstat(r.host.as_ptr(), &mut st)
            }
        };
        if got < 0 {
            return -(errno::last() as i64);
        }
        st
    };
    if mode & (R_OK | W_OK | 1) != 0 {
        attrs::apply(attrs_host(&r), || r.guest.clone(), &mut st);
        if !attrs::permits(&st, mode as u32, &id, kind) {
            return -13; // EACCES
        }
    }
    0
}

pub fn getcwd(a: [u64; 6]) -> i64 {
    let cwd = vfs::cwd();
    if cwd.len() + 1 > a[1] as usize {
        return -(ERANGE as i64);
    }
    // SAFETY: guest buffer of a[1] bytes.
    let mut bytes = cwd.into_bytes();
    bytes.push(0);
    super::user_memory::write_exact(a[0], &bytes)
        .map(|_| bytes.len() as i64)
        .unwrap_or_else(|error| -(error as i64))
}

fn set_cwd_checked(r: vfs::Resolved) -> i64 {
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if let Some(s) = procfs::stat(&r.guest, true) {
        match s {
            Ok(s) => st = s,
            Err(e) => return -(e as i64),
        }
    // SAFETY: host path and local buffer.
    } else if unsafe { libc::stat(r.host.as_ptr(), &mut st) } < 0 {
        return -(errno::last() as i64);
    }
    if st.st_mode & libc::S_IFMT != libc::S_IFDIR {
        return -20; // ENOTDIR
    }
    vfs::set_cwd(r.guest);
    0
}

pub fn chdir(a: [u64; 6]) -> i64 {
    // SAFETY: guest path pointer.
    let p = match guest_cstr(a[0]) {
        Ok(path) => path,
        Err(error) => return -(error as i64),
    };
    let p = p.as_slice();
    let id = super::cred::current();
    match resolve_as(vfs::LINUX_AT_FDCWD, p, true, &id, attrs::FS) {
        Ok(r) => match attrs::search_resolved(&r, &id, attrs::FS) {
            Ok(()) => set_cwd_checked(r),
            Err(error) => -(error as i64),
        },
        Err(e) => -(e as i64),
    }
}

pub fn fchdir(a: [u64; 6]) -> i64 {
    let pin = match fdtab::pin_guest(a[0] as i32) {
        Ok(pin) => pin,
        Err(error) => return -(error as i64),
    };
    use std::os::fd::AsRawFd;
    let fd = pin.descriptor().as_raw_fd();
    let stat = match stat_fd_kernel(fd) {
        Ok(stat) => stat,
        Err(error) => return error,
    };
    if stat.st_mode & libc::S_IFMT != libc::S_IFDIR {
        return -(errno::ENOTDIR as i64);
    }
    let guest = dir::synthesized_path(fd)
        .or_else(|| super::fuse_client::get(fd).map(|file| file.guest.clone()))
        .or_else(|| {
            crate::xrt::fd_path(fd)
                .and_then(|path| vfs::guest_path_of_host(std::path::Path::new(&path)))
        });
    let Some(guest) = guest else {
        return -(ENOENT as i64);
    };
    let id = super::cred::current();
    if let Err(error) = attrs::search(&guest, &id, attrs::FS, None) {
        return -(error as i64);
    }
    vfs::set_cwd(guest);
    0
}

#[cfg(test)]
#[path = "fd_flags_tests.rs"]
mod fd_flags_tests;

#[cfg(test)]
mod dac_tests;

#[cfg(test)]
mod regular_admission_tests;

#[cfg(test)]
mod retained_socket_io_tests;

#[cfg(test)]
mod read_only_map_tests;
