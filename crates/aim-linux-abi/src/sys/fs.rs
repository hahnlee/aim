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

pub(crate) static IMAGE: aim_hostcall::HostModule = aim_hostcall::HostModule {
    id: aim_hostcall::module::IMAGE,
    name: "image",
    version: aim_hostcall::image::VERSION,
    call: image_call,
};

unsafe fn image_call(func: u32, args: u64, len: u64) -> i64 {
    use aim_hostcall::image::{CheckPath, FN_CHECK_PATH};
    if func != FN_CHECK_PATH {
        return -(errno::ENOSYS as i64);
    }
    if len != size_of::<CheckPath>() as u64 {
        return -(EINVAL as i64);
    }
    let query = user_read!(args, CheckPath);
    let path = user_try!(guest_cstr(query.path));
    let id = super::cred::current();
    let Ok(path) = std::str::from_utf8(&path) else {
        return -(errno::ENOSYS as i64);
    };
    // Preserve O_PATH failure when the guest has exhausted its fd table.
    if fdtab::check_capacity().is_ok()
        && vfs::canonical_image_path(path, |dir, stat| {
            attrs::search(dir, &id, attrs::FS, stat).is_ok()
        })
    {
        0
    } else {
        -(errno::ENOSYS as i64)
    }
}

// Linux arm64 open flags.
pub(super) const O_ACCMODE: u64 = 0o3;
pub(super) const O_CREAT: u64 = 0o100;
const O_EXCL: u64 = 0o200;
const O_NOCTTY: u64 = 0o400;
pub(super) const O_TRUNC: u64 = 0o1000;
const O_APPEND: u64 = 0o2000;
pub(super) const O_NONBLOCK: u64 = 0o4000;
const O_DSYNC: u64 = 0o10000;
const O_ASYNC: u64 = 0o20000;
const O_DIRECTORY: u64 = 0o40000;
const O_NOFOLLOW: u64 = 0o100000;
const O_LARGEFILE: u64 = 0o400000;
pub(super) const O_CLOEXEC: u64 = 0o2000000;
const O_SYNC: u64 = 0o4010000;
pub(super) const O_PATH: u64 = 0o10000000;
const O_TMPFILE: u64 = 0o20000000;

// Linux *at() flags.
pub(super) const AT_SYMLINK_NOFOLLOW: u64 = 0x100;
const AT_EACCESS: u64 = 0x200;
pub(super) const AT_EMPTY_PATH: u64 = 0x1000;

const EISDIR: i64 = 21;
const ESPIPE: i64 = 29;
const EROFS: i64 = 30;
const EPERM: i64 = 1;

pub(super) fn open_flags_to_host(f: u64) -> i32 {
    let mut h = match f & O_ACCMODE {
        0 => libc::O_RDONLY,
        1 => libc::O_WRONLY,
        _ => libc::O_RDWR,
    };
    if f & O_PATH != 0 {
        return libc::O_EVTONLY
            | if f & O_CLOEXEC != 0 {
                libc::O_CLOEXEC
            } else {
                0
            }
            | if f & O_DIRECTORY != 0 {
                libc::O_DIRECTORY
            } else {
                0
            }
            | if f & O_NOFOLLOW != 0 {
                libc::O_SYMLINK
            } else {
                0
            };
    }
    for (l, d) in [
        (O_CREAT, libc::O_CREAT),
        (O_EXCL, libc::O_EXCL),
        (O_NOCTTY, libc::O_NOCTTY),
        (O_TRUNC, libc::O_TRUNC),
        (O_APPEND, libc::O_APPEND),
        (O_NONBLOCK, libc::O_NONBLOCK),
        (O_ASYNC, libc::O_ASYNC),
        (O_DIRECTORY, libc::O_DIRECTORY),
        (O_NOFOLLOW, libc::O_NOFOLLOW),
        (O_CLOEXEC, libc::O_CLOEXEC),
    ] {
        if f & l != 0 {
            h |= d;
        }
    }
    if f & O_SYNC == O_SYNC {
        h |= libc::O_SYNC;
    } else if f & O_DSYNC != 0 {
        h |= libc::O_DSYNC;
    }
    h
}

fn open_flags_from_host(h: i32) -> u64 {
    if h & libc::O_EVTONLY != 0 {
        return O_PATH;
    }
    let mut f = (h & libc::O_ACCMODE) as u64 | O_LARGEFILE;
    for (l, d) in [
        (O_APPEND, libc::O_APPEND),
        (O_NONBLOCK, libc::O_NONBLOCK),
        (O_ASYNC, libc::O_ASYNC),
    ] {
        if h & d != 0 {
            f |= l;
        }
    }
    f
}

/// Refuse modifying the read-only image.
pub(super) fn check_writable(r: &vfs::Resolved) -> Result<(), i64> {
    if r.read_only() { Err(-EROFS) } else { Ok(()) }
}

pub fn openat(a: [u64; 6]) -> i64 {
    openat_as(a, &super::cred::current())
}

fn resolve_as(
    dirfd: i32,
    path: &[u8],
    follow: bool,
    id: &super::cred::Identity,
    kind: usize,
) -> Result<vfs::Resolved, errno::Errno> {
    vfs::resolve_checked(dirfd, path, follow, |directory, known| {
        attrs::search(directory, id, kind, known)
    })
}

pub(super) fn openat_as(a: [u64; 6], id: &super::cred::Identity) -> i64 {
    super::shared_files::opened(openat_owned(a, id))
}
fn openat_owned(a: [u64; 6], id: &super::cred::Identity) -> i64 {
    let (dirfd, mut flags, mode) = (a[0] as i32, a[2], a[3]);
    if flags & O_PATH != 0 {
        flags &= O_PATH | O_CLOEXEC | O_DIRECTORY | O_NOFOLLOW;
    }
    // SAFETY: guest path pointer.
    let path = match guest_cstr(a[1]) {
        Ok(path) => path,
        Err(error) => return -(error as i64),
    };
    if flags & (O_CREAT | O_TRUNC) != 0
        && let Err(error) = fdtab::check_capacity()
    {
        return -(error as i64);
    }
    let path = path.as_slice();
    if flags & O_TMPFILE != 0 {
        // open(2): O_TMPFILE comes with O_DIRECTORY, without O_CREAT, and
        // with write access.
        if flags & (O_TMPFILE | O_DIRECTORY | O_CREAT) != O_TMPFILE | O_DIRECTORY
            || flags & O_ACCMODE == 0
        {
            return -(EINVAL as i64);
        }
        return match resolve_as(dirfd, path, flags & O_NOFOLLOW == 0, id, attrs::FS) {
            Ok(r) => {
                if let Some(route) = vfs::fuse_route(&r.guest) {
                    return super::fuse_client::tmpfile(route, r.guest, flags as u32, mode as u32)
                        .map(|fd| fd as i64)
                        .unwrap_or_else(|error| -(error as i64));
                }
                if attrs::recording() {
                    let stat = match stat_resolved(&r, true) {
                        Ok(stat) => stat,
                        Err(error) => return error,
                    };
                    // O_DIRECTORY's lookup fails before any permission check.
                    if stat.st_mode & libc::S_IFMT != libc::S_IFDIR {
                        return -(errno::ENOTDIR as i64);
                    }
                    if !attrs::permits(&stat, 3, id, attrs::FS) {
                        return -(errno::EACCES as i64);
                    }
                }
                super::tmpfile::open(
                    &r,
                    flags & O_EXCL != 0,
                    open_flags_to_host(flags & !(O_DIRECTORY | O_EXCL)),
                    mode,
                )
            }
            Err(e) => -(e as i64),
        };
    }
    if procfs::is_self_exe(path) {
        return match CString::new(crate::sys::process::exe_host_path()) {
            Ok(p) => {
                errno::check(unsafe { libc::open(p.as_ptr(), open_flags_to_host(flags)) } as i64)
            }
            Err(_) => -(ENOENT as i64),
        };
    }
    let follow = flags & O_NOFOLLOW == 0 && flags & (O_CREAT | O_EXCL) != (O_CREAT | O_EXCL);
    let search = |directory: &str, known: Option<&libc::stat>| {
        attrs::search(directory, id, attrs::FS, known)
    };
    let mut sampled = None;
    let r = if flags & O_CREAT != 0 {
        vfs::resolve_checked_new(dirfd, path, follow, search).map(|r| (r, None))
    } else {
        vfs::resolve_for_open(dirfd, path, follow, search, &mut |directory| {
            sampled = directory
                .filter(|_| flags & (O_TRUNC | O_PATH) == 0 && attrs::recording())
                .and_then(|dir| Some((dir.st_dev, dir.st_ino, attrs::Quiet::of(dir)?)));
        })
    };
    let (r, walked) = match r {
        Ok(r) => r,
        Err(e) => return -(e as i64),
    };
    // An existing file O_CREAT | O_EXCL refuses is EEXIST; the host open
    // says so.
    if flags & O_PATH == 0
        && flags & (O_CREAT | O_EXCL) != O_CREAT | O_EXCL
        && let Err(error) = super::fscrypt::open(&r)
    {
        return -(error as i64);
    }
    if r.guest == "/dev/fuse" {
        return match vfs::runtime_dir() {
            Some(runtime) => super::fuse::open_device(runtime, flags as i32)
                .map(|fd| {
                    super::fuse_device::adopt(fd);
                    fd as i64
                })
                .unwrap_or_else(|error| -(error as i64)),
            None => -(crate::errno::ENODEV as i64),
        };
    }
    let mount = vfs::open_mount(&r.guest);
    if let vfs::OpenMount::Fuse(route) = mount {
        return match super::fuse_client::open_fd(route, r.guest.clone(), flags as u32, mode as u32)
        {
            Ok(fd) => {
                if flags & O_PATH != 0 {
                    fdtab::insert(fd, Kind::Path(fdtab::PathDescription::new(flags)));
                }
                fd as i64
            }
            Err(error) => -(error as i64),
        };
    }
    if let Some(fd) = super::binder::open(&r.guest, flags) {
        return fd;
    }
    if let Some(fd) = super::ashmem::open(&r.guest, flags) {
        return fd;
    }
    if let Some(fd) = super::dma_heap::open(&r.guest, flags) {
        return fd;
    }
    if let Some(fd) = super::evdev::open(&r, flags) {
        return fd;
    }
    if let Some(fd) = super::selinuxfs::open(&r.guest, flags) {
        return fd;
    }
    // The kernel log is a character device on Linux: O_TRUNC leaves it.
    // A cgroup hierarchy's files are the kernel's (kernfs): none can be
    // made, and O_TRUNC leaves a control file.
    let cgroup = matches!(mount, vfs::OpenMount::Cgroup);
    if cgroup && let Some(host) = super::control::resolved(&r) {
        if flags & (O_CREAT | O_EXCL) == O_CREAT | O_EXCL {
            return -(errno::EEXIST as i64);
        }
        if flags & O_DIRECTORY != 0 {
            return -(errno::ENOTDIR as i64);
        }
        let st = match super::control::stat(host) {
            Ok(s) => s,
            Err(e) => return -(e as i64),
        };
        let want = match flags & O_ACCMODE {
            0 => 4,
            1 => 2,
            _ => 6,
        };
        if flags & O_PATH == 0 && !attrs::permits(&st, want, id, attrs::FS) {
            return -(EACCES as i64);
        }
        let Some((controller, root)) = vfs::cgroup(&r.guest) else {
            return -(errno::ENOENT as i64);
        };
        let fd = match super::control::carrier(host, flags) {
            Ok(fd) => fd,
            Err(e) => return -(e as i64),
        };
        if flags & O_PATH == 0 {
            super::cgroup::opened(fd, host, controller, root);
        }
        return fd as i64;
    }
    if cgroup && flags & O_CREAT != 0 && attrs::absent(&r.host) {
        return -(EACCES as i64);
    }
    // bpffs has no `create` (BPF_OBJ_PIN makes its files), and a pin opens
    // as no file (bpffs_obj_open; bpffs_map_open without a printer): EIO,
    // after `may_open`'s checks.
    if matches!(mount, vfs::OpenMount::Bpf) && flags & O_PATH == 0 {
        let mut stat: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::lstat(r.host.as_ptr(), &mut stat) } != 0 {
            if flags & O_CREAT != 0 {
                return -(EACCES as i64);
            }
        } else if stat.st_mode & libc::S_IFMT == libc::S_IFREG {
            if flags & (O_CREAT | O_EXCL) == O_CREAT | O_EXCL {
                return -(errno::EEXIST as i64);
            }
            if flags & O_DIRECTORY != 0 {
                return -(errno::ENOTDIR as i64);
            }
            let want = match flags & O_ACCMODE {
                0 => 4,
                1 => 2,
                _ => 6,
            } | if flags & O_TRUNC != 0 { 2 } else { 0 };
            if attrs::recording() {
                match attrs::path_stat(&r.guest) {
                    Ok(stat) if attrs::permits(&stat, want, id, attrs::FS) => {}
                    Ok(_) => return -(EACCES as i64),
                    Err(error) => return -(error as i64),
                }
            }
            return -(errno::EIO as i64);
        }
    }
    // devpts makes no node (it has no `create`): a name no guest pair
    // holds cannot be created, whatever the name.
    let in_devpts = r
        .guest
        .strip_prefix("/dev/pts/")
        .is_some_and(|name| !name.is_empty() && !name.contains('/'));
    if in_devpts
        && flags & O_CREAT != 0
        && super::tty::pts_host(&r.guest).is_none()
        && attrs::absent(&r.host)
    {
        return -(EACCES as i64);
    }
    let flags = if r.guest == "/dev/kmsg" || cgroup {
        flags & !O_TRUNC
    } else {
        flags
    };
    let hflags = open_flags_to_host(flags);
    if let Some(fd) = procfs::open(&r.guest, flags, hflags) {
        return fd;
    }
    // Linux publishes a new inode with its owner and mode already set. Keep
    // regular-file lookup/open behind the creator's directory lock until our
    // host inode has its guest metadata. Separate opens (including O_RDONLY)
    // and bind aliases must share this lock across processes; an open that
    // neither creates nor truncates goes without it while no creation is in
    // progress there, and again under it if one began meanwhile.
    if attrs::recording() && !r.read_only() {
        // A directory needs no creation lock. Recheck the walk's hint
        // before using the fresh directory stat for access checks.
        if walked.is_some_and(|st| st.st_mode & libc::S_IFMT == libc::S_IFDIR)
            && let Ok(dir) = attrs::host_stat(attrs_host(&r))
            && dir.st_mode & libc::S_IFMT == libc::S_IFDIR
        {
            return openat_host(&r, flags, mode, id, Some(&dir));
        }
        let mut stat: libc::stat = unsafe { std::mem::zeroed() };
        let mut parent_buf = [0; 256];
        let parent = std::path::Path::new(std::ffi::OsStr::from_bytes(r.host.as_bytes()))
            .parent()
            .and_then(|path| vfs::host_name(path, &mut parent_buf));
        let parent = parent.ok_or(EINVAL as i64).and_then(|parent| {
            if unsafe { libc::stat(parent.as_ptr(), &mut stat) } < 0 {
                Err(errno::last() as i64)
            } else {
                Ok(parent)
            }
        });
        // A bind mount may change the host parent at the last component.
        // Reuse the walk only if the same directory stayed quiet through
        // the lookup. Check again after opening before publishing the fd.
        let (quiet, target) = if parent.is_ok()
            && let Some((dev, ino, quiet)) = sampled
            && (dev, ino) == (stat.st_dev, stat.st_ino)
            && walked.is_some_and(|st| st.st_mode & libc::S_IFMT == libc::S_IFREG)
            && quiet.kept()
        {
            (Some(quiet), walked)
        } else {
            let quiet = if parent.is_ok() && flags & (O_CREAT | O_TRUNC) == 0 {
                attrs::Quiet::of(&stat)
            } else {
                None
            };
            (quiet, attrs::host_stat(attrs_host(&r)).ok())
        };
        // Do not hold a directory lock across a blocking FIFO/device open.
        if target
            .as_ref()
            .is_some_and(|st| st.st_mode & libc::S_IFMT != libc::S_IFREG)
        {
            return openat_host(&r, flags, mode, id, None);
        }
        let parent = match parent {
            Ok(parent) => parent,
            Err(error) => return -error,
        };
        if let Some(quiet) = quiet {
            let fd = openat_host(&r, flags, mode, id, target.as_ref());
            if quiet.kept() {
                return fd;
            }
            if fd >= 0 {
                fdtab::on_close(fd as i32);
                // SAFETY: the unpublished fd this open made.
                unsafe { libc::close(fd as i32) };
            }
        }
        let open = || Ok(openat_host(&r, flags, mode, id, None));
        let parent = attrs::Host::Path(&parent);
        return if flags & O_CREAT != 0 {
            attrs::with_creation_lock(parent, &stat, open)
        } else {
            attrs::with_inode_lock(parent, &stat, open)
        }
        .unwrap_or_else(|error| -(error as i64));
    }
    openat_host(&r, flags, mode, id, None)
}

fn openat_host(
    r: &vfs::Resolved,
    flags: u64,
    mode: u64,
    id: &super::cred::Identity,
    permission_stat: Option<&libc::stat>,
) -> i64 {
    let hflags = open_flags_to_host(flags);
    let pts = super::tty::pts_index(&r.guest);
    if flags & (O_CREAT | O_TRUNC) != 0 || flags & O_ACCMODE != 0 {
        // Opening an existing file in the image for reading only is fine;
        // anything that could modify it is not.
        if let Err(e) = check_writable(&r) {
            return e;
        }
    }
    let image_stat = r.image_stat();
    // On a writable mount the permission check looks up the target after
    // taking the creation lock. Only a missing target needs parent access.
    let (creating, path_stat) = if attrs::recording() {
        match open_permissions(r, flags, id, image_stat.as_ref().or(permission_stat)) {
            Ok(stat) => (false, Some(stat)),
            Err(errno::ENOENT) if flags & O_CREAT != 0 => (true, None),
            Err(error) => return -(error as i64),
        }
    } else {
        (false, image_stat)
    };
    let mut creation_parent = None;
    if creating {
        let (host, stat) = match resolved_parent(r) {
            Ok(parent) => parent,
            Err(error) => return -(error as i64),
        };
        if !attrs::permits(&stat, 3, id, attrs::FS) {
            return -(errno::EACCES as i64);
        }
        creation_parent = host.map(|path| (path, stat));
    }
    // O_PATH pins the original inode even when a translated ELF exists.
    if flags & O_PATH == 0
        && let Some(fd) = crate::xrt::open_translated(&r.host, &r.guest, hflags, path_stat.as_ref())
    {
        return fd as i64;
    }
    if flags & O_PATH == 0 && (r.guest == "/dev/ptmx" || pts.is_some()) {
        if flags & O_DIRECTORY != 0 {
            return -(errno::ENOTDIR as i64);
        }
        if flags & (O_CREAT | O_EXCL) == O_CREAT | O_EXCL {
            return -(errno::EEXIST as i64);
        }
    }
    if flags & O_PATH == 0 && r.guest == "/dev/ptmx" {
        let description = match super::pty_owner::allocate(flags) {
            Ok(Some(description)) => description,
            Ok(None) => return -(errno::ENODEV as i64),
            Err(error) => return -(error as i64),
        };
        use std::os::fd::AsRawFd;
        if let Err(error) =
            super::tty::allocated_owned_master(description.descriptor().as_raw_fd(), id)
        {
            return -(error as i64);
        }
        return super::pty_owner::publish(description, flags)
            .map(|fd| fd as i64)
            .unwrap_or_else(|error| -(error as i64));
    }
    // The guest's devpts node: its owner's pair, never the Darwin slave of
    // the same number (the Mac's own terminals are none of the guest's).
    if let (Some(index), 0) = (pts, flags & O_PATH) {
        return super::pty_owner::open_slave(index, flags)
            .and_then(|description| super::pty_owner::publish(description, flags))
            .map(|fd| fd as i64)
            .unwrap_or_else(|error| -(error as i64));
    }
    if pts.is_some() && flags & O_PATH != 0 {
        if flags & O_DIRECTORY != 0 {
            return -(errno::ENOTDIR as i64);
        }
        return fdtab::PathDescription::open_character(&r, flags)
            .map(|fd| fd as i64)
            .unwrap_or_else(|error| -(error as i64));
    }
    // A file the guest creates keeps its owner's access on the host, as
    // mkdirat's does (fsops::host_mode), so its recorded metadata stays
    // readable; the guest's mode is recorded with its owner.
    let host_create_mode = if creating && attrs::recording() {
        mode | 0o600
    } else {
        mode
    };
    // Only an exclusive creation proves this open made the file. A lookup
    // alone can race a rename or another creation, whose owner, mode and
    // data must stay.
    let fresh = creating && hflags & libc::O_CREAT != 0;
    let extra = if fresh { libc::O_EXCL } else { 0 };
    // SAFETY: host path from the resolver.
    let op = || unsafe {
        libc::open(
            r.host.as_ptr(),
            (hflags & !libc::O_TRUNC) | extra,
            host_create_mode as libc::c_uint,
        )
    };
    let fd = if fresh {
        super::inotify::direct::create(&r.host, false, op)
    } else {
        op()
    };
    if fd < 0 && fresh && flags & O_EXCL == 0 && errno::last() == errno::EEXIST {
        // Recheck permissions on the winning file without assigning it
        // creation attributes. Clearing O_CREAT bounds this retry to one.
        return openat_host(r, flags & !O_CREAT, mode, id, None);
    }
    if fd < 0 {
        return -(errno::last() as i64);
    }
    if r.guest == "/dev/ptmx" && flags & O_PATH == 0 {
        if let Err(error) = super::tty::allocated_master(fd, id) {
            unsafe {
                libc::close(fd);
            }
            return -(error as i64);
        }
    }
    if creating {
        let host = attrs::Host::Fd(fd);
        let parent = creation_parent
            .as_ref()
            .map(|(path, stat)| (path.as_c_str(), stat));
        if let Err(error) = attrs::created_with(
            host,
            || r.guest.clone(),
            parent,
            |made| Some(created_mode(made, mode as u32)),
        ) {
            unsafe {
                libc::close(fd);
            }
            return -(error as i64);
        }
    }
    if flags & O_PATH != 0 {
        fdtab::insert(fd, Kind::Path(fdtab::PathDescription::new(flags)));
    } else {
        // SAFETY: this open owns the unpublished descriptor until adoption finishes.
        let source = unsafe { std::os::fd::BorrowedFd::borrow_raw(fd) };
        let (opened, description) = match super::regular_file::adopt_opened(
            source,
            std::path::Path::new(std::ffi::OsStr::from_bytes(r.host.as_bytes())),
            flags,
            image_stat,
        ) {
            Ok(opened) => opened,
            Err(error) => {
                unsafe {
                    libc::close(fd);
                }
                return -(error as i64);
            }
        };
        // Quiet covers creation, not rename or chmod. If the regular
        // file changed since the walk, check the actual open description.
        if let Some(old) = permission_stat
            && old.st_mode & libc::S_IFMT == libc::S_IFREG
            && (old.st_dev, old.st_ino, old.st_ctime, old.st_ctime_nsec)
                != (
                    opened.st_dev,
                    opened.st_ino,
                    opened.st_ctime,
                    opened.st_ctime_nsec,
                )
            && let Err(error) = check_open(attrs::Host::Fd(fd), &r.guest, flags, id, opened)
        {
            // SAFETY: the descriptor is still unpublished.
            unsafe { libc::close(fd) };
            return -(error as i64);
        }
        if flags & O_TRUNC != 0 && !fresh {
            let writable_anchor = if flags & O_ACCMODE == 0 {
                match aim_storage::private_fd::PrivateFile::allocate(|| {
                    std::fs::OpenOptions::new()
                        .write(true)
                        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
                        .open(std::path::Path::new(std::ffi::OsStr::from_bytes(
                            r.host.as_bytes(),
                        )))
                }) {
                    Ok(anchor) => Some(anchor),
                    Err(error) => {
                        unsafe {
                            libc::close(fd);
                        }
                        return -(errno::from_darwin(error.raw_os_error().unwrap_or(libc::EIO))
                            as i64);
                    }
                }
            } else {
                None
            };
            use std::os::fd::{AsFd, AsRawFd};
            let target = writable_anchor
                .as_ref()
                .map(|anchor| anchor.as_raw_fd())
                .unwrap_or(fd);
            if let Some(anchor) = &writable_anchor {
                match (
                    aim_storage::inode_lease::Identity::from_fd(source),
                    aim_storage::inode_lease::Identity::from_fd(anchor.as_fd()),
                ) {
                    (Ok(original), Ok(actual)) if original == actual => {}
                    _ => {
                        unsafe {
                            libc::close(fd);
                        }
                        return -(errno::from_darwin(libc::ESTALE) as i64);
                    }
                }
            }
            let _lease = if let Some(description) = &description {
                match description.mutation_lease(source) {
                    Ok(lease) => lease,
                    Err(error) => {
                        unsafe {
                            libc::close(fd);
                        }
                        return -(error as i64);
                    }
                }
            } else {
                None
            };
            let truncation = errno::check(unsafe { libc::ftruncate(target, 0) } as i64);
            if truncation < 0 {
                unsafe {
                    libc::close(fd);
                }
                return truncation;
            }
        }
        if let Some(description) = description {
            fdtab::insert(fd, Kind::Regular(description));
        }
        // Truncation above changes the size used for the translation key.
        let known = (flags & O_TRUNC == 0).then_some(&opened);
        crate::xrt::on_open_known(fd, &r.host, &r.guest, hflags, known);
    }
    if matches!(r.guest.as_str(), "/dev/random" | "/dev/urandom") {
        super::random::adopt(fd);
    }
    if r.guest == "/dev/kmsg" && super::kmsg::adopt(fd) {
        if let Err(error) = super::kmsg::opened(fd, flags) {
            fdtab::on_close(fd);
            // SAFETY: the fd this open made.
            unsafe { libc::close(fd) };
            return -(error as i64);
        }
    }
    fd as i64
}

/// Restore the guest owner bits hidden by the host access adjustment.
pub(super) fn created_mode(made: u16, want: u32) -> u32 {
    let wanted = want & !super::pstate::current_umask();
    (made as u32 & 0o7077) | (wanted & 0o700)
}

fn open_permissions(
    r: &vfs::Resolved,
    flags: u64,
    id: &super::cred::Identity,
    known: Option<&libc::stat>,
) -> Result<libc::stat, errno::Errno> {
    // Guest attributes apply to a copy. Translation uses the host identity.
    let stat = match known {
        Some(stat) => *stat,
        None => attrs::host_stat(attrs_host(r))?,
    };
    check_open(attrs_host(r), &r.guest, flags, id, stat)
}

fn check_open(
    host: attrs::Host<'_>,
    path: &str,
    flags: u64,
    id: &super::cred::Identity,
    stat: libc::stat,
) -> Result<libc::stat, errno::Errno> {
    if flags & (O_CREAT | O_EXCL) == O_CREAT | O_EXCL {
        return Err(errno::EEXIST);
    }
    if flags & O_PATH != 0 {
        return Ok(stat);
    }
    if stat.st_mode & libc::S_IFMT == libc::S_IFLNK && flags & O_NOFOLLOW != 0 {
        return Err(errno::ELOOP);
    }
    if flags & O_DIRECTORY != 0 && stat.st_mode & libc::S_IFMT != libc::S_IFDIR {
        return Err(errno::ENOTDIR);
    }
    let access = flags & O_ACCMODE;
    let mut want = match access {
        0 => 4,
        1 => 2,
        2 => 6,
        _ => 6,
    };
    if flags & O_TRUNC != 0 {
        want |= 2;
    }
    // File type checks still apply above. Include O_TRUNC in the write
    // request even when the descriptor itself will be read-only.
    if attrs::capability_permits(0, want, id.cap_eff) {
        return Ok(stat);
    }
    let mut guest = stat;
    attrs::apply(host, || path.to_owned(), &mut guest);
    if attrs::permits(&guest, want, id, attrs::FS) {
        Ok(stat)
    } else {
        Err(errno::EACCES)
    }
}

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

/// The first non-empty buffer of an iovec list.
fn first(iov: &[libc::iovec]) -> (u64, usize) {
    iov.iter()
        .find(|v| v.iov_len > 0)
        .map_or((0, 0), |v| (v.iov_base as u64, v.iov_len))
}

pub(super) fn is_path_fd(fd: i32) -> bool {
    matches!(fdtab::get(fd), Some(Kind::Path(_)))
        || super::fuse_client::get(fd).is_some_and(|file| file.flags as u64 & O_PATH != 0)
}

/// A syscall's own scratch buffer needs the same descriptor checks as a
/// guest read, but no guest VM walk. Only the returned prefix is used.
pub(super) fn read_for_copy(fd: i32, buf: &mut [u8]) -> i64 {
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
fn special_read(fd: i32, iov: &[libc::iovec], scalar: bool) -> Option<i64> {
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
        && let Some(result) = super::private_offset::read(actual, iov)
    {
        return Some(result);
    }
    if _scalar
        && matches!(
            pin.kind(),
            Some(Kind::Inotify(_) | Kind::Event(_) | Kind::Timer(_))
        )
        && super::fork::native::enabled()
        && let Some(th) = super::thread::current()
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
                if r == -(crate::errno::EINTR as i64) && !super::signal::interrupted(th) {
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
        && super::fork::native::enabled()
        && let Some(th) = super::thread::current()
        && (super::poll::pipe(actual, pin.kind()).is_some() || net::can_pause_read(&pin))
    {
        let mut held = pin;
        loop {
            th.fork_wait.start_poll();
            let n = read_once(&held, iov);
            if th.fork_wait.end_poll() {
                // The receiver has returned and dropped its local locks.
                // Preserve the pin even if another thread replaces the slot.
                held = th.fork_wait.hold_resources(th, held);
                if n == -(crate::errno::EINTR as i64) && !super::signal::interrupted(th) {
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
        errno::check(unsafe {
            match iov {
                [buf] => libc::read(fd, buf.iov_base, buf.iov_len),
                _ => libc::readv(fd, iov.as_ptr(), iov.len() as i32),
            }
        } as i64)
    })
}
fn special_write(fd: i32, iov: &[libc::iovec]) -> Option<i64> {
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
        let iov = match charge_iov(actual, iov) {
            Ok(iov) => iov,
            Err(error) => return error,
        };
        attrs::written(
            actual,
            errno::check(unsafe {
                match &iov[..] {
                    [buf] => libc::write(actual, buf.iov_base, buf.iov_len),
                    _ => libc::writev(actual, iov.as_ptr(), iov.len() as i32),
                }
            } as i64),
        )
    }))
}
/// Whether the host descriptor is O_APPEND, as F_SETFL leaves it.
fn appends(actual: i32) -> bool {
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

const FAULT: i64 = -(errno::EFAULT as i64);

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
        return super::proc_mem::rw(actual, *open, &one(buf, len), Some(pos as u64), write);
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

fn special_read_kernel(pin: &fdtab::Pinned, iov: &[libc::iovec]) -> Option<i64> {
    if pin.regular_access().is_some() && pin.kind().is_none() {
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
    if let Some(result) = super::fuse_device::rw(fd, iov, false) {
        return Some(result);
    }
    if let Some(error) = super::fuse_client::inherited_error(fd) {
        return Some(-(error as i64));
    }
    if let Some(result) = super::fuse_client::rw(fd, iov, None, false) {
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
        Kind::ProcMem(open) => Some(super::proc_mem::rw(fd, open, iov, None, false)),
        Kind::Pty(description) => Some(description.rw(iov, false)),
        Kind::Path(_) => Some(-(EBADF as i64)),
        Kind::ProxyFile => Some(super::proxy_file::rw(fd, iov, None, false)),
        Kind::Event(_) | Kind::Timer(_) => event::read(fd, buf, len),
        Kind::Signal(description) => Some(super::signalfd::read(fd, &description, iov)),
        Kind::Inotify(_) => inotify::read(fd, buf, len),
        Kind::Evdev(_) => super::evdev::read(fd, buf, len),
        Kind::Kmsg(open) => Some(super::kmsg::read(fd, &open, iov)),
        Kind::Cgroup(_) if !super::control::allowed(fd, false) => Some(-(EBADF as i64)),
        Kind::Cgroup(open) => Some(super::cgroup::read(fd, &open, iov, None)),
        Kind::Sock(_) => net::read_pinned(pin, iov),
        Kind::Dir(_) => Some(-EISDIR),
        // `bpf_dummy_read`; type information has no read.
        Kind::Epoll(_) | Kind::PidFd(_) | Kind::SyncFile | Kind::Binder(_) | Kind::Bpf(_) => {
            Some(-(EINVAL as i64))
        }
        Kind::TracePipe(_) if iov.iter().all(|v| v.iov_len == 0) => Some(0),
        Kind::Control(p) => Some(super::control::io(fd, &p, iov, None, false)),
        Kind::Snapshot(open) => Some(super::control::snapshot_read(&open, fd, iov, None)),
        Kind::TracePipe(_) | Kind::Random => None,
        Kind::Ashmem(open) => Some(super::ashmem::read(&open, fd, iov, None)),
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

fn special_write_kernel(pin: &fdtab::Pinned, iov: &[libc::iovec]) -> Option<i64> {
    if pin.regular_access().is_some() && pin.kind().is_none() {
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
    if let Some(result) = super::fuse_device::rw(fd, iov, true) {
        return Some(result);
    }
    if let Some(error) = super::fuse_client::inherited_error(fd) {
        return Some(-(error as i64));
    }
    if let Some(result) = super::fuse_client::rw(fd, iov, None, true) {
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
        Kind::ProcMem(open) => Some(super::proc_mem::rw(fd, open, iov, None, true)),
        Kind::Pty(description) => Some(description.rw(iov, true)),
        Kind::Path(_) => Some(-(EBADF as i64)),
        Kind::ProxyFile => Some(super::proxy_file::rw(fd, iov, None, true)),
        Kind::Event(_) | Kind::Timer(_) => event::write(fd, buf, len),
        Kind::Signal(_) => Some(-(EINVAL as i64)),
        Kind::Sock(_) => net::write_pinned(pin, iov),
        Kind::Evdev(_) => super::evdev::write(fd, buf, len),
        Kind::Kmsg(open) => Some(super::kmsg::write(&open, iov)),
        Kind::Cgroup(_) if !super::control::allowed(fd, true) => Some(-(EBADF as i64)),
        Kind::Cgroup(open) => Some(super::cgroup::write(fd, &open, iov, None)),
        Kind::Dir(_) => Some(-(EBADF as i64)),
        // `bpf_dummy_write`; type information has no write.
        Kind::Epoll(_)
        | Kind::Inotify(_)
        | Kind::PidFd(_)
        | Kind::SyncFile
        | Kind::Binder(_)
        | Kind::Bpf(_) => Some(-(EINVAL as i64)),
        Kind::TracePipe(_) => Some(-(EBADF as i64)),
        Kind::Snapshot(open) => Some(super::control::snapshot_write(&open, fd, iov)),
        Kind::Control(p) => Some(super::control::io(fd, &p, iov, None, true)),
        Kind::Random => Some(super::random::write(iov)),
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
fn special_pio_kernel(fd: i32, buf: u64, len: usize, pos: i64, write: bool) -> Option<i64> {
    if is_path_fd(fd) {
        return Some(-(EBADF as i64));
    }
    if super::fuse_device::is_device(fd) {
        return Some(-29);
    }
    if let Some(result) = super::fuse_client::rw(fd, &one(buf, len), Some(pos), write) {
        return Some(result);
    }
    match fdtab::get(fd)? {
        Kind::Regular(description) => Some(description.rw(
            unsafe { std::os::fd::BorrowedFd::borrow_raw(fd) },
            &one(buf, len),
            Some(pos),
            write,
        )),
        Kind::ProcMem(open) => Some(super::proc_mem::rw(
            fd,
            open,
            &one(buf, len),
            Some(pos as u64),
            write,
        )),
        Kind::Path(_) => Some(-(EBADF as i64)),
        Kind::ProxyFile => Some(super::proxy_file::rw(fd, &one(buf, len), Some(pos), write)),
        Kind::Memory(_) => {
            if write && memfd::write_sealed(fd) {
                return Some(-EPERM);
            }
            memfd::rw(fd, buf, len, Some(pos), write)
        }
        Kind::Dir(_) if !write => Some(-EISDIR),
        Kind::Binder(_) => Some(-(EINVAL as i64)),
        Kind::Snapshot(open) if write => {
            Some(super::control::snapshot_write(&open, fd, &one(buf, len)))
        }
        Kind::Snapshot(open) => Some(super::control::snapshot_read(
            &open,
            fd,
            &one(buf, len),
            Some(pos as u64),
        )),
        Kind::Control(p) => Some(super::control::io(
            fd,
            &p,
            &one(buf, len),
            Some(pos as u64),
            write,
        )),
        Kind::Random if write => Some(super::random::write(&one(buf, len))),
        Kind::Random => None,
        Kind::Ashmem(_) if write => Some(-(EINVAL as i64)),
        Kind::Ashmem(open) => Some(super::ashmem::read(&open, fd, &one(buf, len), Some(pos))),
        // devkmsg's reads and writes take no position.
        Kind::Kmsg(open) if write => Some(super::kmsg::write(&open, &one(buf, len))),
        Kind::Kmsg(open) => Some(super::kmsg::read(fd, &open, &one(buf, len))),
        Kind::Cgroup(_) if !super::control::allowed(fd, write) => Some(-(EBADF as i64)),
        Kind::Cgroup(open) if write => Some(super::cgroup::write(
            fd,
            &open,
            &one(buf, len),
            Some(pos as u64),
        )),
        Kind::Cgroup(open) => Some(super::cgroup::read(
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
    a[1] = super::user_memory::user_addr(a[1]);
    let (fd, buf, len) = (a[0] as i32, a[1], a[2] as usize);
    if let Some(r) = super::private_offset::read_cached(fd, buf, len) {
        return r;
    }
    if let Some(r) = special_read(fd, &one(buf, len), true) {
        return r;
    }
    // SAFETY: guest buffer.
    errno::check(unsafe { libc::read(fd, buf as *mut _, len) } as i64)
}

pub fn write(mut a: [u64; 6]) -> i64 {
    a[1] = super::user_memory::user_addr(a[1]);
    let (fd, buf, len) = (a[0] as i32, a[1], a[2] as usize);
    if let Some(r) = special_write(fd, &one(buf, len)) {
        return r;
    }
    let len = match space::charge(fd, len as u64) {
        Ok(n) => n as usize,
        Err(e) => return e,
    };
    // SAFETY: guest buffer.
    errno::check(unsafe { libc::write(fd, buf as *const _, len) } as i64)
}

pub fn pread64(mut a: [u64; 6]) -> i64 {
    a[1] = super::user_memory::user_addr(a[1]);
    if let Some(r) = special_pio(a[0] as i32, a[1], a[2] as usize, a[3] as i64, false) {
        return r;
    }
    // SAFETY: guest buffer.
    errno::check(
        unsafe { libc::pread(a[0] as i32, a[1] as *mut _, a[2] as usize, a[3] as i64) } as i64,
    )
}

pub fn pwrite64(mut a: [u64; 6]) -> i64 {
    a[1] = super::user_memory::user_addr(a[1]);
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

fn check_io_access(pin: &fdtab::Pinned, write: bool) -> Result<(), errno::Errno> {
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

/// Whether guest `fd` is open for reading, or for writing when `write`.
pub(super) fn check_access(fd: i32, write: bool) -> Result<(), errno::Errno> {
    check_io_access(&fdtab::pin_guest_io(fd)?, write)
}

/// `generic_file_rw_checks`, before anything is copied: two regular files,
/// the input open for reading and the output for writing, not appending.
pub(super) fn check_copy_range(fin: i32, fout: i32) -> Result<(), i64> {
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
fn prepare_read_iov<'a>(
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
fn prepare_write_iov<'a>(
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
        Some(Kind::Regular(_) | Kind::Memory(_) | Kind::ProxyFile) => false,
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
    let (vectors, mut total) = accessible(iov, super::user_memory::readable)?;
    // A pipe or stream socket takes whole buffers, of a page.
    if stream {
        total -= total % super::mem::PAGE as usize;
    }
    if total == 0 {
        return Err(errno::EFAULT);
    }
    Ok(Cow::Owned(cut(&vectors, total as u64)))
}

/// The first `left` bytes of `v`.
fn cut(v: &[libc::iovec], mut left: u64) -> Vec<libc::iovec> {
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

fn writable_iov<'a>(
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
        kind if super::poll::pipe(fd, kind).is_some() => true,
        Some(
            Kind::Regular(_)
            | Kind::Memory(_)
            | Kind::Ashmem(_)
            | Kind::Random
            | Kind::Control(_)
            | Kind::Snapshot(_)
            | Kind::Cgroup(_)
            | Kind::Pty(_)
            | Kind::ProxyFile,
        ) => false,
        None if !super::fuse_device::is_device(fd) => false,
        _ => return Err(errno::EFAULT),
    };
    let (writable, total) = accessible(iov, super::user_memory::writable)?;
    // A pipe or stream socket copies buffer by buffer, and one that only
    // partly fits is EFAULT and stays queued. A buffer is at most a page.
    let mut queued = 0i32;
    if total == 0
        || stream
            && total < super::mem::PAGE as usize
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
            super::user_memory::prepare_read(address, length)?;
        } else if file {
            super::user_memory::prepare_file_write(address, length, positioned)?;
        } else {
            super::user_memory::prepare_write(address, length)?;
        }
    }
    Ok(())
}

pub fn readv(a: [u64; 6]) -> i64 {
    let v = match super::user_memory::iovs(a[1], a[2]) {
        Ok(v) => v,
        Err(e) => return e,
    };
    let v = v.as_slice();
    if let Some(r) = special_read(a[0] as i32, v, false) {
        return r;
    }
    // SAFETY: guest iovec array.
    errno::check(unsafe { libc::readv(a[0] as i32, v.as_ptr(), v.len() as i32) } as i64)
}

pub fn writev(a: [u64; 6]) -> i64 {
    let v = match super::user_memory::iovs(a[1], a[2]) {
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
    errno::check(unsafe { libc::writev(a[0] as i32, v.as_ptr(), v.len() as i32) } as i64)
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
    let end = super::poll::pipe(pin.descriptor().as_raw_fd(), pin.kind());
    let v = match super::user_memory::iovs(a[1], a[2]) {
        Ok(v) => v,
        Err(e) => return e,
    };
    let total: u64 = v.iter().map(|v| v.iov_len as u64).sum();
    match end {
        None => -(EBADF as i64),
        Some(_) if total == 0 => 0,
        Some(super::poll::PipeEnd::Read) => special_read(fd, &v, false).unwrap_or(-(EBADF as i64)),
        Some(_) => match super::copy::pipe_room(
            pin.descriptor().as_raw_fd(),
            a[3] & super::copy::SPLICE_F_NONBLOCK != 0,
        ) {
            Some(Err(error)) => error,
            Some(Ok(room)) => special_write(fd, &cut(&v, room as u64)).unwrap_or(-(EBADF as i64)),
            None => -(EBADF as i64),
        },
    }
}

/// `v` cut to what [`space::charge`] lets a write to `fd` put on its volume.
fn charge_iov(fd: i32, v: &[libc::iovec]) -> Result<Cow<'_, [libc::iovec]>, i64> {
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
    let vectors = match super::user_memory::iovs(a[1], a[2]) {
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
        let synced = super::fsops::fsync([fd as u64, 0, 0, 0, 0, 0]);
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
        && super::fuse_client::get(actual).is_none()
        && !super::fuse_device::is_device(actual);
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
        return if write {
            special_write_kernel(&pin, vectors).unwrap_or_else(|| {
                errno::check(
                    unsafe { libc::writev(actual, vectors.as_ptr(), vectors.len() as i32) } as i64,
                )
            })
        } else {
            special_read_kernel(&pin, vectors).unwrap_or_else(|| {
                errno::check(
                    unsafe { libc::readv(actual, vectors.as_ptr(), vectors.len() as i32) } as i64,
                )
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
    if let Some(result) = super::private_offset::seek_held(a[0] as i32, a[1] as i64, a[2] as i32) {
        return result;
    }
    let pin = match fdtab::pin_guest_io(a[0] as i32) {
        Ok(pin) => pin,
        Err(error) => return -(error as i64),
    };
    use std::os::fd::AsRawFd;
    if let Some(Kind::Ashmem(open)) = pin.kind() {
        let fd = pin.descriptor().as_raw_fd();
        return super::ashmem::seek(open, fd, a[1] as i64, a[2] as i32);
    }
    if matches!(pin.kind(), Some(Kind::Snapshot(_))) {
        return super::control::seek(pin.descriptor().as_raw_fd(), None, a[1] as i64, a[2] as i32);
    }
    if let Some(Kind::Control(path)) = pin.kind() {
        return super::control::seek(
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
            && let Some(result) = super::private_offset::seek(fd, a[1] as i64, whence)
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
        return super::proc_mem::seek(pin.descriptor().as_raw_fd(), a[1] as i64, a[2] as i32);
    }
    if let Some(Kind::Cgroup(open)) = pin.kind() {
        return super::cgroup::lseek(
            pin.descriptor().as_raw_fd(),
            &open,
            a[1] as i64,
            a[2] as i32,
        );
    }
    if let Some(Kind::Kmsg(open)) = pin.kind() {
        return super::kmsg::lseek(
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
    if super::fuse_device::is_device(a[0] as i32) {
        return -29;
    }
    if let Some(result) = super::fuse_client::seek(a[0] as i32, a[1] as i64, a[2] as u32) {
        return result;
    }
    if super::proxy_file::is_proxy(a[0] as i32) {
        return super::proxy_file::seek(a[0] as i32, a[1] as i64, a[2] as u32);
    }
    if let Some(result) = super::dma_heap::seek(a[0] as i32, a[1] as i64, a[2] as i32) {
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

/// Linux arm64 (asm-generic) `struct stat`, 128 bytes.
#[repr(C)]
#[derive(Default)]
struct LinuxStat {
    st_dev: u64,
    st_ino: u64,
    st_mode: u32,
    st_nlink: u32,
    st_uid: u32,
    st_gid: u32,
    st_rdev: u64,
    pad1: u64,
    st_size: i64,
    st_blksize: i32,
    pad2: i32,
    st_blocks: i64,
    st_atime: i64,
    st_atime_nsec: u64,
    st_mtime: i64,
    st_mtime_nsec: u64,
    st_ctime: i64,
    st_ctime_nsec: u64,
    unused: [u32; 2],
}
const _: () = assert!(std::mem::size_of::<LinuxStat>() == 128);

/// Darwin dev_t packs major in the top 8 bits; Linux's new encoding differs.
fn linux_dev(d: i32) -> u64 {
    let d = d as u32 as u64;
    let (major, minor) = (d >> 24, d & 0xff_ffff);
    (minor & 0xff) | ((major & 0xfff) << 8) | ((minor & !0xff) << 12) | ((major & !0xfff) << 32)
}

fn put_user_struct<T>(value: &T, out: u64) -> i64 {
    let bytes = unsafe {
        std::slice::from_raw_parts((value as *const T).cast::<u8>(), std::mem::size_of::<T>())
    };
    super::user_memory::write_exact(out, bytes)
        .map(|_| 0)
        .unwrap_or_else(|error| -(error as i64))
}

fn put_stat(st: &libc::stat, out: u64) -> i64 {
    let l = LinuxStat {
        st_dev: linux_dev(st.st_dev),
        st_ino: st.st_ino,
        st_mode: st.st_mode as u32,
        st_nlink: st.st_nlink as u32,
        // The guest's view (attrs::apply): the host owner is never the
        // guest's.
        st_uid: st.st_uid,
        st_gid: st.st_gid,
        st_rdev: linux_dev(st.st_rdev),
        st_size: st.st_size,
        st_blksize: st.st_blksize,
        st_blocks: st.st_blocks,
        st_atime: st.st_atime,
        st_atime_nsec: st.st_atime_nsec as u64,
        st_mtime: st.st_mtime,
        st_mtime_nsec: st.st_mtime_nsec as u64,
        st_ctime: st.st_ctime,
        st_ctime_nsec: st.st_ctime_nsec as u64,
        ..Default::default()
    };
    // SAFETY: guest stat buffer.
    put_user_struct(&l, out)
}

/// The host inode of a resolved path, whose attributes `attrs` reads.
fn attrs_host(r: &vfs::Resolved) -> attrs::Host<'_> {
    if r.read_only() {
        attrs::Host::Image(&r.host)
    } else {
        attrs::Host::Path(&r.host)
    }
}

/// Host stat of an fd, with the guest's ownership view.
/// [`stat_fd`] with the device the guest sees.
fn stat_fd_guest(fd: i32) -> Result<libc::stat, i64> {
    let mut st = stat_fd(fd)?;
    // An open regular file of /data is known as one.
    if !matches!(fdtab::get(fd), Some(Kind::Regular(_)))
        && super::regular_file::verity_capable(st.st_dev).map_err(|error| -(error as i64))?
        && let Some(host) = crate::xrt::fd_path(fd)
    {
        use std::os::unix::ffi::OsStrExt;
        st.st_dev = super::regular_file::guest_device(st.st_dev, host.as_os_str().as_bytes());
    }
    Ok(st)
}

pub(super) fn stat_fd(fd: i32) -> Result<libc::stat, i64> {
    let pin = fdtab::pin_guest_io(fd).map_err(|error| -(error as i64))?;
    use std::os::fd::AsRawFd;
    let fd = pin.descriptor().as_raw_fd();
    if matches!(pin.kind(), Some(Kind::Bpf(_))) {
        let obj = super::bpf::backing(fd).ok_or(-(EBADF as i64))?;
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        st.st_ino = obj.id() as u64;
        st.st_mode = 0o600;
        st.st_nlink = 1;
        return Ok(st);
    }
    // A borrowed plain regular file has no typed or FUSE owner. Its
    // backing inode can still carry a DMA heap marker.
    if pin.regular_access().is_some() {
        return stat_host_fd(fd);
    }
    stat_fd_kernel(fd)
}
pub(super) fn stat_fd_kernel(fd: i32) -> Result<libc::stat, i64> {
    if let Some(o) = memfd::native::get(fd) {
        return Ok(o.stat());
    }
    if matches!(fdtab::get(fd), Some(Kind::Snapshot(_))) {
        return super::control::snapshot_stat(fd).map_err(|e| -(e as i64));
    }
    if let Some(reference) = fdtab::path_reference(fd).filter(|r| r.is_control()) {
        return reference
            .stat(fd)
            .map_err(|e| -(super::control::error(e) as i64));
    }
    if let Some(host) = super::control::path(fd).map_err(|e| -(e as i64))? {
        return super::control::stat(&host).map_err(|e| -(e as i64));
    }
    if let Some(reference) = fdtab::character_reference(fd) {
        let failure = |error: std::io::Error| {
            -(errno::from_darwin(error.raw_os_error().unwrap_or(libc::EIO)) as i64)
        };
        let host = reference.host(fd).map_err(failure)?;
        let mut stat = reference.stat(fd).map_err(failure)?;
        attrs::apply(
            attrs::Host::Path(&host),
            || reference.guest.clone(),
            &mut stat,
        );
        return Ok(stat);
    }
    if let Some(Kind::TracePipe(open)) = fdtab::get(fd) {
        return procfs::stat(&open.path, true)
            .unwrap()
            .map_err(|e| -(e as i64));
    }
    if let Some(Kind::ProcMem(open)) = fdtab::get(fd) {
        return Ok(open.stat());
    }
    if let Some(stat) = super::fuse_device::stat(fd) {
        return Ok(stat);
    }
    if let Some(file) = super::fuse_client::get(fd) {
        return super::fuse_client::stat(
            &file.route,
            Some(file.node),
            (file.flags as u64 & O_PATH == 0).then_some(file.fh),
        )
        .map_err(|error| -(error as i64));
    }
    if super::proxy_file::is_proxy(fd) {
        let size = super::proxy_file::size(fd)?;
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        st.st_mode = libc::S_IFREG | 0o777;
        st.st_size = size;
        st.st_blksize = 4096;
        return Ok(st);
    }
    // A synthesized /proc or /sys directory reports what its path does
    // (bionic's realpath compares the two).
    if let Some(guest) = dir::synthesized_path(fd)
        && let Some(s) = procfs::stat(&guest, true)
    {
        return s.map_err(|e| -(e as i64));
    }
    stat_host_fd(fd)
}

fn stat_host_fd(fd: i32) -> Result<libc::stat, i64> {
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: stat buffer on our stack.
    if unsafe { libc::fstat(fd, &mut st) } < 0 {
        return Err(-(errno::last() as i64));
    }
    if let Some(Kind::Ashmem(open)) = fdtab::get(fd) {
        st.st_ino = open.id;
        super::ashmem::as_device(&mut st);
        return Ok(st);
    }
    if super::dma_heap::describe(fd, &mut st) && super::dma_heap::is_buffer(&st) {
        return Ok(st);
    }
    if super::dma_heap::as_device(&mut st) {
        return Ok(st);
    }
    if super::evdev::fstat(fd, &mut st).is_some() {
        return Ok(st);
    }
    if st.st_mode & libc::S_IFMT == libc::S_IFSOCK {
        if let Some(result) = super::net::socket_inode_stat(fd) {
            return result.map_err(|error| -(error as i64));
        }
        if let Some((inode, uid)) = super::net::proc_socket_identity(fd) {
            st.st_ino = inode;
            st.st_uid = uid;
            return Ok(st);
        }
    }
    match st.st_mode & libc::S_IFMT {
        libc::S_IFREG | libc::S_IFDIR | libc::S_IFLNK => {
            let guest = || {
                dir::synthesized_path(fd)
                    .or_else(|| procfs::fd_guest_path(fd).ok())
                    .unwrap_or_default()
            };
            attrs::apply(attrs::Host::Fd(fd), guest, &mut st);
        }
        _ => {
            (st.st_uid, st.st_gid) = attrs::ids(attrs::EFFECTIVE);
        }
    }
    Ok(st)
}

pub fn fstat(a: [u64; 6]) -> i64 {
    match stat_fd_guest(a[0] as i32) {
        Ok(st) => put_stat(&st, a[1]),
        Err(e) => e,
    }
}

/// stat of a path relative to a dirfd, with the guest's ownership view.
pub(super) fn stat_at(dirfd: i32, path: &[u8], flags: u64) -> Result<libc::stat, i64> {
    stat_at_as(dirfd, path, flags, &super::cred::current())
}

fn stat_at_as(
    dirfd: i32,
    path: &[u8],
    flags: u64,
    id: &super::cred::Identity,
) -> Result<libc::stat, i64> {
    if path.is_empty() {
        return if flags & AT_EMPTY_PATH != 0 {
            stat_fd_guest(dirfd)
        } else {
            Err(-(ENOENT as i64))
        };
    }
    let follow = flags & AT_SYMLINK_NOFOLLOW == 0;
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // linker64 finds the program through /proc/self/exe, whatever argv[0] is.
    if procfs::is_self_exe(path) && follow {
        let p = CString::new(crate::sys::process::exe_host_path()).map_err(|_| -(ENOENT as i64))?;
        // SAFETY: host path and local stat buffer.
        if unsafe { libc::stat(p.as_ptr(), &mut st) } < 0 {
            return Err(-(errno::last() as i64));
        }
        attrs::apply(
            attrs::Host::Path(&p),
            crate::sys::process::exe_guest_path,
            &mut st,
        );
        return Ok(st);
    }
    let (r, known) = vfs::resolve_for_stat(dirfd, path, follow, |dir, stat| {
        attrs::search(dir, id, attrs::FS, stat)
    })
    .map_err(|e| -(e as i64))?;
    let mut st = stat_resolved_known(&r, follow, known)?;
    st.st_dev = super::regular_file::guest_device(st.st_dev, r.host.as_bytes());
    Ok(st)
}

/// stat of the directory a resolved path is in, with the guest's
/// ownership view: by its host path, as a locked directory's guest path
/// has no-key names, which only a walk maps.
pub(super) fn stat_resolved_parent(r: &vfs::Resolved) -> Result<libc::stat, errno::Errno> {
    resolved_parent(r).map(|(_, stat)| stat)
}

pub(super) fn resolved_parent(
    r: &vfs::Resolved,
) -> Result<(Option<CString>, libc::stat), errno::Errno> {
    let parent = |path: &[u8]| -> Result<Vec<u8>, errno::Errno> {
        match path.iter().rposition(|&byte| byte == b'/') {
            Some(0) => Ok(b"/".to_vec()),
            Some(end) => Ok(path[..end].to_vec()),
            None => Err(errno::ENOENT),
        }
    };
    let guest = String::from_utf8(parent(r.guest.as_bytes())?).map_err(|_| errno::EINVAL)?;
    if vfs::fuse_route(&guest).is_some() || procfs::stat(&guest, true).is_some() {
        return attrs::path_stat(&guest).map(|stat| (None, stat));
    }
    let host = CString::new(parent(r.host.as_bytes())?).map_err(|_| errno::EINVAL)?;
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: host path and local stat buffer.
    if unsafe { libc::stat(host.as_ptr(), &mut st) } < 0 {
        return Err(errno::last());
    }
    attrs::apply(attrs::Host::Path(&host), || guest.clone(), &mut st);
    Ok((Some(host), st))
}

/// stat of a resolved path (`follow` as it was resolved), with the
/// guest's ownership view.
pub(super) fn stat_resolved(r: &vfs::Resolved, follow: bool) -> Result<libc::stat, i64> {
    stat_resolved_known(r, follow, None)
}

fn stat_resolved_known(
    r: &vfs::Resolved,
    follow: bool,
    known: Option<libc::stat>,
) -> Result<libc::stat, i64> {
    if r.guest == "/dev/fuse" {
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        st.st_mode = libc::S_IFCHR | 0o666;
        st.st_nlink = 1;
        st.st_rdev = (10 << 24) | 229;
        st.st_blksize = 4096;
        return Ok(st);
    }
    if let Some(route) = vfs::fuse_route(&r.guest) {
        return super::fuse_client::stat(&route, None, None).map_err(|error| -(error as i64));
    }
    if let Some(s) = procfs::stat(&r.guest, follow) {
        return s.map_err(|e| -(e as i64));
    }
    if let Some(s) = super::ashmem::stat(&r.guest).or_else(|| super::dma_heap::stat(&r.guest)) {
        return Ok(s);
    }
    if let Some(host) = super::control::resolved(r) {
        return super::control::stat(host).map_err(|e| -(e as i64));
    }
    let mut st = match known.or_else(|| r.image_stat()) {
        Some(stat) => stat,
        None => attrs::host_stat(attrs_host(r)).map_err(|error| -(error as i64))?,
    };
    attrs::apply(attrs_host(r), || r.guest.clone(), &mut st);
    super::evdev::stat(r, &mut st);
    Ok(st)
}

pub fn newfstatat(a: [u64; 6]) -> i64 {
    // SAFETY: guest path pointer.
    let path = match guest_cstr(a[1]) {
        Ok(path) => path,
        Err(error) => return -(error as i64),
    };
    let path = path.as_slice();
    match stat_at(a[0] as i32, path, a[3]) {
        Ok(st) => put_stat(&st, a[2]),
        Err(e) => e,
    }
}

/// Linux `struct statx`, 256 bytes.
#[repr(C)]
#[derive(Default)]
struct Statx {
    mask: u32,
    blksize: u32,
    attributes: u64,
    nlink: u32,
    uid: u32,
    gid: u32,
    mode: u16,
    pad1: u16,
    ino: u64,
    size: u64,
    blocks: u64,
    attributes_mask: u64,
    atime: [i64; 2],
    btime: [i64; 2],
    ctime: [i64; 2],
    mtime: [i64; 2],
    rdev_major: u32,
    rdev_minor: u32,
    dev_major: u32,
    dev_minor: u32,
    mnt_id: u64,
    spare: [u64; 13],
}
const _: () = assert!(std::mem::size_of::<Statx>() == 256);

/// STATX_BASIC_STATS | STATX_BTIME.
const STATX_ALL: u32 = 0x7ff | 0x800;

pub fn statx(a: [u64; 6]) -> i64 {
    let (dirfd, flags, out) = (a[0] as i32, a[2], a[4]);
    // SAFETY: guest path pointer.
    let path = match guest_cstr(a[1]) {
        Ok(path) => path,
        Err(error) => return -(error as i64),
    };
    let path = path.as_slice();
    let st = match stat_at(dirfd, path, flags) {
        Ok(st) => st,
        Err(e) => return e,
    };
    let dev = st.st_dev as u32;
    let rdev = st.st_rdev as u32;
    let verity = match super::regular_file::verity_stat(&st) {
        Ok(verity) => verity,
        Err(error) => return -(error as i64),
    };
    let encrypted = match statx_encrypted(dirfd, path, flags) {
        Ok(encrypted) => encrypted,
        Err(error) => return -(error as i64),
    };
    // Timestamps are { i64 sec; u32 nsec; i32 pad }.
    let ts = |s: i64, ns: i64| [s, ns & 0xffff_ffff];
    let x = Statx {
        mask: STATX_ALL,
        blksize: st.st_blksize as u32,
        nlink: st.st_nlink as u32,
        uid: st.st_uid,
        gid: st.st_gid,
        mode: st.st_mode,
        ino: st.st_ino,
        size: st.st_size as u64,
        blocks: st.st_blocks as u64,
        attributes: if verity == Some(true) {
            super::fsverity_ioctl::VERITY_ATTRIBUTE
        } else {
            0
        } | encrypted.map_or(0, |on| on as u64 * super::fscrypt::ENCRYPTED as u64),
        attributes_mask: if verity.is_some() {
            super::fsverity_ioctl::VERITY_ATTRIBUTE
        } else {
            0
        } | encrypted.map_or(0, |_| super::fscrypt::ENCRYPTED as u64),
        atime: ts(st.st_atime, st.st_atime_nsec),
        btime: ts(st.st_birthtime, st.st_birthtime_nsec),
        ctime: ts(st.st_ctime, st.st_ctime_nsec),
        mtime: ts(st.st_mtime, st.st_mtime_nsec),
        rdev_major: rdev >> 24,
        rdev_minor: rdev & 0xff_ffff,
        dev_major: dev >> 24,
        dev_minor: dev & 0xff_ffff,
        ..Default::default()
    };
    let bytes = unsafe {
        std::slice::from_raw_parts(
            (&x as *const Statx).cast::<u8>(),
            std::mem::size_of::<Statx>(),
        )
    };
    super::fsverity_ioctl::write(out, bytes)
        .map(|_| 0)
        .unwrap_or_else(|error| -(error as i64))
}

/// `STATX_ATTR_ENCRYPTED` of what statx stats, None where no inode can
/// have a policy (`fscrypt`).
fn statx_encrypted(
    dirfd: i32,
    path: &[u8],
    flags: u64,
) -> Result<Option<bool>, crate::errno::Errno> {
    if !super::fscrypt::active()? {
        return Ok(None);
    }
    use std::os::fd::AsRawFd;
    if path.is_empty() {
        let pin = fdtab::pin_guest(dirfd)?;
        return super::fscrypt::encrypted(attrs::Host::Fd(pin.descriptor().as_raw_fd())).map(Some);
    }
    let r = vfs::resolve(dirfd, path, flags & AT_SYMLINK_NOFOLLOW == 0)?;
    super::fscrypt::encrypted(attrs::Host::Path(&r.host)).map(Some)
}

/// Linux arm64 `struct statfs` (asm-generic, 64-bit fields), 120 bytes.
#[repr(C)]
#[derive(Default)]
struct LinuxStatfs {
    f_type: u64,
    f_bsize: u64,
    f_blocks: u64,
    f_bfree: u64,
    f_bavail: u64,
    f_files: u64,
    f_ffree: u64,
    f_fsid: [i32; 2],
    f_namelen: u64,
    f_frsize: u64,
    f_flags: u64,
    f_spare: [u64; 4],
}
const _: () = assert!(std::mem::size_of::<LinuxStatfs>() == 120);

/// The guest image is presented as ext4, the filesystem of Android's
/// system partitions.
const EXT4_SUPER_MAGIC: u64 = 0xef53;
const PROC_SUPER_MAGIC: u64 = 0x9fa0;
const SYSFS_MAGIC: u64 = 0x6265_6572;
const ST_RDONLY: u64 = 1;
const ST_NOSUID: u64 = 2;

/// The statfs type of a kernel filesystem the path map provides.
pub(super) fn kernel_fs_magic(fstype: &str) -> Option<u64> {
    Some(match fstype {
        "bpf" => 0xcafe_4a11,
        "cgroup2" => 0x6367_7270,
        t if t.starts_with("cgroup:") => 0x0027_e0eb,
        "tmpfs" => 0x0102_1994,
        _ => return None,
    })
}

/// The statfs type of the filesystem that holds the guest path.
fn fs_magic(guest: &str) -> u64 {
    if let Some(magic) = super::selinuxfs::statfs_magic(guest)
        .or_else(|| vfs::fstype(guest).and_then(|t| kernel_fs_magic(&t)))
    {
        return magic;
    }
    match vfs::lookup(guest).1 {
        vfs::Area::Kernfs if guest.starts_with("/proc") => PROC_SUPER_MAGIC,
        vfs::Area::Kernfs if guest.starts_with("/sys") => SYSFS_MAGIC,
        _ => EXT4_SUPER_MAGIC,
    }
}

fn put_statfs_as(s: &libc::statfs, f_type: u64, out: u64) -> i64 {
    let mut flags = 0;
    if s.f_flags & libc::MNT_RDONLY as u32 != 0 {
        flags |= ST_RDONLY;
    }
    if s.f_flags & libc::MNT_NOSUID as u32 != 0 {
        flags |= ST_NOSUID;
    }
    let l = LinuxStatfs {
        f_type,
        f_bsize: s.f_bsize as u64,
        f_blocks: s.f_blocks,
        f_bfree: s.f_bfree,
        f_bavail: s.f_bavail,
        f_files: s.f_files,
        f_ffree: s.f_ffree,
        // SAFETY: fsid_t is two i32 values.
        f_fsid: unsafe { std::mem::transmute::<libc::fsid_t, [i32; 2]>(s.f_fsid) },
        f_namelen: 255,
        f_frsize: s.f_bsize as u64,
        f_flags: flags,
        ..Default::default()
    };
    // SAFETY: guest statfs buffer.
    put_user_struct(&l, out)
}

fn put_fuse_statfs(route: &vfs::FuseRoute, out: u64) -> i64 {
    let bytes = match super::fuse_client::statfs(route) {
        Ok(bytes) => bytes,
        Err(error) => return -(error as i64),
    };
    if bytes.len() < 48 {
        return -(crate::errno::EIO as i64);
    }
    let q = |at| u64::from_le_bytes(bytes[at..at + 8].try_into().unwrap());
    let d = |at| u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap()) as u64;
    let stat = LinuxStatfs {
        f_type: 0x65735546,
        f_blocks: q(0),
        f_bfree: q(8),
        f_bavail: q(16),
        f_files: q(24),
        f_ffree: q(32),
        f_bsize: d(40),
        f_namelen: d(44),
        f_frsize: if bytes.len() >= 52 { d(48) } else { d(40) },
        f_flags: u64::from(route.read_only),
        ..Default::default()
    };
    put_user_struct(&stat, out)
}
pub fn fstatfs(a: [u64; 6]) -> i64 {
    let pin = match fdtab::pin_guest(a[0] as i32) {
        Ok(pin) => pin,
        Err(error) => return -(error as i64),
    };
    use std::os::fd::AsRawFd;
    let guest = super::fsops::fd_guest(a[0] as i32);
    let mut a = a;
    a[0] = pin.descriptor().as_raw_fd() as u64;
    if let Some(file) = super::fuse_client::get(a[0] as i32) {
        return put_fuse_statfs(&file.route, a[1]);
    }
    if let Some(Kind::Snapshot(open)) = pin.kind() {
        let name = &open.name;
        let stat = LinuxStatfs {
            f_type: super::selinuxfs::statfs_magic(name).unwrap_or(if name.starts_with("/sys/") {
                SYSFS_MAGIC
            } else {
                PROC_SUPER_MAGIC
            }),
            f_bsize: 4096,
            f_namelen: 255,
            f_frsize: 4096,
            ..Default::default()
        };
        return put_user_struct(&stat, a[1]);
    }
    if super::control::shared(pin.kind()) {
        let Some(host) = user_try!(super::control::path(a[0] as i32)) else {
            return -(errno::ENOENT as i64);
        };
        let Some(parent) = host.parent() else {
            return -(errno::ENOENT as i64);
        };
        let Ok(dir) = std::ffi::CString::new(parent.as_os_str().as_encoded_bytes()) else {
            return -(EINVAL as i64);
        };
        let mut st: libc::statfs = unsafe { std::mem::zeroed() };
        if unsafe { libc::statfs(dir.as_ptr(), &mut st) } < 0 {
            return -(errno::last() as i64);
        }
        space::adjust(&mut st);
        let magic = vfs::guest_path_of_host(&host).map_or(EXT4_SUPER_MAGIC, |p| fs_magic(&p));
        return put_statfs_as(&st, magic, a[1]);
    }
    let mut s: libc::statfs = unsafe { std::mem::zeroed() };
    // SAFETY: local buffer.
    if unsafe { libc::fstatfs(a[0] as i32, &mut s) } < 0 {
        return -(errno::last() as i64);
    }
    space::adjust(&mut s);
    let magic = guest.map_or(EXT4_SUPER_MAGIC, |p| fs_magic(&p));
    put_statfs_as(&s, magic, a[1])
}

pub fn statfs(a: [u64; 6]) -> i64 {
    // SAFETY: guest path pointer.
    let p = match guest_cstr(a[0]) {
        Ok(path) => path,
        Err(error) => return -(error as i64),
    };
    let p = p.as_slice();
    let r = match vfs::resolve(vfs::LINUX_AT_FDCWD, p, true) {
        Ok(r) => r,
        Err(e) => return -(e as i64),
    };
    if let Some(route) = vfs::fuse_route(&r.guest) {
        return put_fuse_statfs(&route, a[1]);
    }
    if let Some(magic) = super::selinuxfs::statfs_magic(&r.guest) {
        let l = LinuxStatfs {
            f_type: magic,
            f_bsize: 4096,
            f_namelen: 255,
            f_frsize: 4096,
            ..Default::default()
        };
        // SAFETY: guest statfs buffer.
        return put_user_struct(&l, a[1]);
    }
    let mut s: libc::statfs = unsafe { std::mem::zeroed() };
    // SAFETY: host path, local buffer.
    if unsafe { libc::statfs(r.host.as_ptr(), &mut s) } < 0 {
        return -(errno::last() as i64);
    }
    if r.read_only() {
        s.f_flags |= libc::MNT_RDONLY as u32;
    }
    space::adjust(&mut s);
    put_statfs_as(&s, fs_magic(&r.guest), a[1])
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
    super::close_effects::run(|| dup3_inner(a))
}
pub(super) fn check_dup3(old: i32, new: i32, flags: u64) -> Result<(), errno::Errno> {
    if old == new || flags & !O_CLOEXEC != 0 {
        return Err(errno::EINVAL);
    }
    if new < 0 || new as u64 >= super::cred::fd_limit() {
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
    let retained_fuse = super::fuse_client::get(new);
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
        super::close_effects::note_socket_close();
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
    if let Err(error) = super::user_memory::prepare_write(out, 8) {
        return -(error as i64);
    }
    let mut fds = [0i32; 2];
    let txn = user_try!(super::shared_files::begin(false));
    // SAFETY: pipe into a local array.
    if unsafe { libc::pipe(fds.as_mut_ptr()) } < 0 {
        return -(errno::last() as i64);
    }
    for fd in fds {
        fdtab::set_flags(fd, flags & O_NONBLOCK != 0, flags & O_CLOEXEC != 0);
    }
    super::shared_files::pair(txn, fds, out)
}

// Linux fcntl commands.
const F_DUPFD: u64 = 0;
const F_GETFD: u64 = 1;
const F_SETFD: u64 = 2;
const F_GETFL: u64 = 3;
const F_SETFL: u64 = 4;
const F_GETLK: u64 = 5;
const F_SETLK: u64 = 6;
const F_SETLKW: u64 = 7;
const F_OFD_GETLK: u64 = 36;
const F_OFD_SETLK: u64 = 37;
const F_OFD_SETLKW: u64 = 38;
const F_DUPFD_CLOEXEC: u64 = 1030;
const F_SETPIPE_SZ: u64 = 1031;
const F_GETPIPE_SZ: u64 = 1032;
const F_ADD_SEALS: u64 = 1033;
const F_GET_SEALS: u64 = 1034;

const CAP_SYS_RESOURCE: u32 = 24;
/// What a Darwin pipe holds, `/proc/sys/fs/pipe-max-size`.
pub(super) const PIPE_SIZE: i64 = 65536;

/// What the pipe `fd` holds: a named FIFO, a pair of sockets to Darwin,
/// holds less. None: no pipe.
fn pipe_capacity(fd: i32) -> Option<i64> {
    super::poll::pipe(fd, fdtab::get(fd).as_ref())?;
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
pub(super) const DARWIN_F_OFD_SETLKW: i32 = 91;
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
        let mut bytes = match super::fsverity_ioctl::read::<32>(arg) {
            Ok(bytes) => bytes,
            Err(error) => return -(error as i64),
        };
        if cmd != F_GETLK
            && i16::from_le_bytes(bytes[..2].try_into().unwrap()) != 2
            && matches!(fdtab::get(fd),Some(Kind::Regular(description))if description.flags&3==3)
        {
            return -(EBADF as i64);
        }
        let result = super::posix_locks::dispatch(
            unsafe { std::os::fd::BorrowedFd::borrow_raw(fd) },
            cmd,
            bytes.as_mut_ptr() as u64,
        );
        if result == 0 && cmd == F_GETLK {
            return super::fsverity_ioctl::write(arg, &bytes)
                .map(|_| 0)
                .unwrap_or_else(|error| -(error as i64));
        }
        return result;
    }
    // SAFETY: guest struct flock.
    let bytes = match super::fsverity_ioctl::read::<32>(arg) {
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
    if min < 0 || min as u64 >= super::cred::fd_limit() {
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
    if (super::control::shared(pin.kind()) || matches!(pin.kind(), Some(Kind::ProcMem(_))))
        && matches!(cmd, F_GETFL | F_SETFL)
    {
        return super::control::flags(fd, (cmd == F_SETFL).then(|| open_flags_to_host(arg)))
            .map(|flags| {
                if cmd == F_GETFL {
                    open_flags_from_host(flags) as i64
                } else {
                    0
                }
            })
            .unwrap_or_else(|e| -(e as i64));
    }
    if super::fuse_client::get(fd).is_some() && matches!(cmd, F_GETFL | F_SETFL) {
        return super::fuse::description_flags(fd, (cmd == F_SETFL).then_some(arg as u32))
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
                .and_then(|()| super::fasync::status_changed(fd, original))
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
        let source = match super::fasync::Source::of(fd, pin.kind()) {
            Ok(source) => source,
            Err(error) => return -(error as i64),
        };
        if let Some(result) = super::fasync::fcntl(fd, original, source, cmd, arg) {
            return result;
        }
        kept_async = source.keeps_async();
        if cmd == F_SETFL
            && kept_async
            && let Err(error) = super::fasync::set_kept_async(original, source, arg & O_ASYNC != 0)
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
                        _ => kept_async && super::fasync::kept_async(original),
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
                    .and_then(|()| super::fasync::status_changed(fd, original))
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
                Some(_) if super::cred::capable(CAP_SYS_RESOURCE) => -(errno::ENOMEM as i64),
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

const FIONREAD: u64 = 0x541b;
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
    if super::ashmem::is_request(a[1])
        && let Some(Ok(open)) = fdtab::ashmem(fd)
        && let Some(result) = super::ashmem::ioctl(&open, fd, a[1], a[2])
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
            kind => match super::fasync::Source::of(fd, kind) {
                Ok(source) => source.has_fasync(),
                Err(error) => return -(error as i64),
            },
        };
        return fioasync(a[0] as i32, arg, fasync);
    }
    if req == FIONBIO {
        if let Some(Kind::Pty(description)) = pin.kind() {
            let on = match super::user_memory::read_exact(arg, 4) {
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
        && let Some(result) = super::ashmem::ioctl(open, fd, req, arg)
    {
        return result;
    }
    if let Some(result) = super::fsverity_ioctl::ioctl(pin, req, arg) {
        return result;
    }
    if super::fuse_device::is_device(fd) {
        if req != super::fuse::FUSE_DEV_IOC_CLONE {
            return -(crate::errno::ENOTTY as i64);
        }
        let source = match super::fsverity_ioctl::read::<4>(arg) {
            Ok(bytes) => i32::from_le_bytes(bytes),
            Err(error) => return -(error as i64),
        };
        let source = match fdtab::pin_guest(source) {
            Ok(source) => source,
            Err(error) => return -(error as i64),
        };
        return super::fuse::ioctl_clone(fd, source.descriptor().as_raw_fd())
            .map(|_| 0)
            .unwrap_or_else(|error| -(error as i64));
    }
    if let Some(file) = super::fuse_client::get(fd) {
        return super::fuse_client::ioctl(&file, req as u32, arg)
            .map(|result| result as i64)
            .unwrap_or_else(|error| -(error as i64));
    }
    if let Some(r) = super::fscrypt::ioctl(fd, req, arg) {
        return r;
    }
    if let Some(r) = super::fileattr::ioctl(fd, req, arg) {
        return r;
    }
    if let Some(r) = super::binder::ioctl(fd, req, arg) {
        if req as u32 == aim_binder_driver::uapi::BINDER_WRITE_READ
            && super::fork::native::enabled()
            && let Some(th) = super::thread::current()
        {
            drop(owner);
            th.fork_wait.finish_wait(th);
        }
        return r;
    }
    if let Some(r) = super::dma_heap::ioctl(fd, req, arg) {
        return r;
    }
    if let Some(r) = super::evdev::ioctl(fd, req, arg) {
        return r;
    }
    if let Some(r) = super::netif::ioctl(fd, req, arg) {
        return r;
    }
    if let Some(r) = super::sync_file::ioctl(fd, req, arg) {
        return r;
    }
    // SAFETY: isatty/ioctl on a guest fd with guest argument buffers.
    unsafe {
        // Linux resolves the fd before the request (`ksys_ioctl`). The
        // device handlers above answer only their own open fds.
        if libc::fcntl(fd, libc::F_GETFD) < 0 {
            return -(EBADF as i64);
        }
        if let Some(r) = super::tty::ioctl(fd, req, arg) {
            return r;
        }
        match req {
            FIONREAD => {
                let n = match inotify::pending_bytes(fd) {
                    Some(n) => n as i32,
                    None if let Some(r) = super::net::fionread(fd) => match r {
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
                super::user_memory::write_exact(arg, &n.to_le_bytes())
                    .map(|_| 0)
                    .unwrap_or_else(|error| -(error as i64))
            }
            FIONBIO => {
                let on = match super::fsverity_ioctl::read::<4>(arg) {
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
    let on = match super::fsverity_ioctl::read::<4>(arg) {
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
    for fd in super::fd_visibility::visible() {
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
    if flags & 2 != 0 && !super::thread::alone() {
        return -95;
    }
    if flags & 2 != 0
        && let Err(error) = super::shared_files::unshare()
    {
        return -(error as i64);
    }
    for fd in super::fd_visibility::visible() {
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
