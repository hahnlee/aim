//! `openat`: flags, permission checks and the host open.

use super::*;

pub(super) unsafe fn image_call(func: u32, args: u64, len: u64) -> i64 {
    use aim_hostcall::image::{CheckPath, FN_CHECK_PATH};
    if func != FN_CHECK_PATH {
        return -(errno::ENOSYS as i64);
    }
    if len != size_of::<CheckPath>() as u64 {
        return -(EINVAL as i64);
    }
    let query = user_read!(args, CheckPath);
    let path = user_try!(guest_cstr(query.path));
    let id = crate::sys::cred::current();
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
pub(in crate::sys) const O_ACCMODE: u64 = 0o3;

pub(in crate::sys) const O_CREAT: u64 = 0o100;

pub(super) const O_EXCL: u64 = 0o200;

const O_NOCTTY: u64 = 0o400;

pub(in crate::sys) const O_TRUNC: u64 = 0o1000;

pub(super) const O_APPEND: u64 = 0o2000;

pub(in crate::sys) const O_NONBLOCK: u64 = 0o4000;

const O_DSYNC: u64 = 0o10000;

pub(super) const O_ASYNC: u64 = 0o20000;

pub(in crate::sys) const O_DIRECTORY: u64 = 0o40000;

pub(in crate::sys) const O_NOFOLLOW: u64 = 0o100000;

pub(super) const O_LARGEFILE: u64 = 0o400000;

pub(in crate::sys) const O_CLOEXEC: u64 = 0o2000000;

const O_SYNC: u64 = 0o4010000;

pub(in crate::sys) const O_PATH: u64 = 0o10000000;

const O_TMPFILE: u64 = 0o20000000;

// Linux *at() flags.
pub(in crate::sys) const AT_SYMLINK_NOFOLLOW: u64 = 0x100;

pub(super) const AT_EACCESS: u64 = 0x200;

pub(in crate::sys) const AT_EMPTY_PATH: u64 = 0x1000;

pub(super) const EISDIR: i64 = 21;

pub(super) const ESPIPE: i64 = 29;

pub(super) const EROFS: i64 = 30;

pub(super) const EPERM: i64 = 1;

pub(in crate::sys) fn open_flags_to_host(f: u64) -> i32 {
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

pub(super) fn open_flags_from_host(h: i32) -> u64 {
    if h & libc::O_EVTONLY != 0 {
        return O_PATH;
    }
    let mut f = (h & libc::O_ACCMODE) as u64;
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
pub(in crate::sys) fn check_writable(r: &vfs::Resolved) -> Result<(), i64> {
    if r.read_only() { Err(-EROFS) } else { Ok(()) }
}

pub fn openat(a: [u64; 6]) -> i64 {
    openat_as(a, &crate::sys::cred::current())
}

pub(super) fn resolve_as(
    dirfd: i32,
    path: &[u8],
    follow: bool,
    id: &crate::sys::cred::Identity,
    kind: usize,
) -> Result<vfs::Resolved, errno::Errno> {
    vfs::resolve_checked(dirfd, path, follow, |directory, known| {
        attrs::search(directory, id, kind, known)
    })
}

pub(in crate::sys) fn openat_as(a: [u64; 6], id: &crate::sys::cred::Identity) -> i64 {
    crate::sys::shared_files::opened(openat_owned(a, id))
}

fn openat_owned(a: [u64; 6], id: &crate::sys::cred::Identity) -> i64 {
    let (dirfd, mut flags, mode) = (a[0] as i32, a[2], a[3]);
    if flags & O_PATH != 0 {
        flags &= O_PATH | O_CLOEXEC | O_DIRECTORY | O_NOFOLLOW;
    }
    if flags & (O_CREAT | O_DIRECTORY) == O_CREAT | O_DIRECTORY {
        return -(EINVAL as i64);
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
    if vfs::slashed(path) {
        flags &= !O_NOFOLLOW;
    }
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
                    return crate::sys::fuse_client::tmpfile(
                        route,
                        r.guest,
                        flags as u32,
                        mode as u32,
                    )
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
                crate::sys::tmpfile::open(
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
    if flags & O_CREAT != 0 && vfs::slashed(path) {
        return -(errno::EISDIR as i64);
    }
    // An existing file O_CREAT | O_EXCL refuses is EEXIST; the host open
    // says so.
    if flags & O_PATH == 0
        && flags & (O_CREAT | O_EXCL) != O_CREAT | O_EXCL
        && let Err(error) = crate::sys::fscrypt::open(&r)
    {
        return -(error as i64);
    }
    if r.guest == "/dev/fuse" {
        return match vfs::runtime_dir() {
            Some(runtime) => crate::sys::fuse::open_device(runtime, flags as i32)
                .map(|fd| {
                    crate::sys::fuse_device::adopt(fd);
                    fd as i64
                })
                .unwrap_or_else(|error| -(error as i64)),
            None => -(crate::errno::ENODEV as i64),
        };
    }
    let mount = vfs::open_mount(&r.guest);
    if let vfs::OpenMount::Fuse(route) = mount {
        return match crate::sys::fuse_client::open_fd(
            route,
            r.guest.clone(),
            flags as u32,
            mode as u32,
        ) {
            Ok(fd) => {
                if flags & O_PATH != 0 {
                    fdtab::insert(fd, Kind::Path(fdtab::PathDescription::new(flags, None)));
                }
                fd as i64
            }
            Err(error) => -(error as i64),
        };
    }
    if let Some(fd) = crate::sys::binder::open(&r.guest, flags) {
        return fd;
    }
    if let Some(fd) = crate::sys::ashmem::open(&r.guest, flags) {
        return fd;
    }
    if let Some(fd) = crate::sys::dma_heap::open(&r.guest, flags) {
        return fd;
    }
    if let Some(fd) = crate::sys::evdev::open(&r, flags) {
        return fd;
    }
    if let Some(fd) = crate::sys::selinuxfs::open(&r.guest, flags) {
        return fd;
    }
    // The kernel log is a character device on Linux: O_TRUNC leaves it.
    // A cgroup hierarchy's files are the kernel's (kernfs): none can be
    // made, and O_TRUNC leaves a control file.
    let cgroup = matches!(mount, vfs::OpenMount::Cgroup);
    if cgroup && let Some(host) = crate::sys::control::resolved(&r) {
        if flags & (O_CREAT | O_EXCL) == O_CREAT | O_EXCL {
            return -(errno::EEXIST as i64);
        }
        if flags & O_DIRECTORY != 0 {
            return -(errno::ENOTDIR as i64);
        }
        let st = match crate::sys::control::stat(host) {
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
        let fd = match crate::sys::control::carrier(host, flags) {
            Ok(fd) => fd,
            Err(e) => return -(e as i64),
        };
        if flags & O_PATH == 0 {
            crate::sys::cgroup::opened(fd, host, controller, root);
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
        && crate::sys::tty::pts_host(&r.guest).is_none()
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

pub(super) fn openat_host(
    r: &vfs::Resolved,
    flags: u64,
    mode: u64,
    id: &crate::sys::cred::Identity,
    permission_stat: Option<&libc::stat>,
) -> i64 {
    let hflags = open_flags_to_host(flags);
    let pts = crate::sys::tty::pts_index(&r.guest);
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
        let description = match crate::sys::pty_owner::allocate(flags) {
            Ok(Some(description)) => description,
            Ok(None) => return -(errno::ENODEV as i64),
            Err(error) => return -(error as i64),
        };
        use std::os::fd::AsRawFd;
        if let Err(error) =
            crate::sys::tty::allocated_owned_master(description.descriptor().as_raw_fd(), id)
        {
            return -(error as i64);
        }
        return crate::sys::pty_owner::publish(description, flags)
            .map(|fd| fd as i64)
            .unwrap_or_else(|error| -(error as i64));
    }
    // The guest's devpts node: its owner's pair, never the Darwin slave of
    // the same number (the Mac's own terminals are none of the guest's).
    if let (Some(index), 0) = (pts, flags & O_PATH) {
        return crate::sys::pty_owner::open_slave(index, flags)
            .and_then(|description| crate::sys::pty_owner::publish(description, flags))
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
        crate::sys::blocking::open(
            r.host.as_ptr(),
            (hflags & !libc::O_TRUNC) | extra,
            host_create_mode as libc::c_uint,
        )
    };
    let fd = if fresh {
        crate::sys::inotify::direct::create(&r.host, false, op)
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
        if let Err(error) = crate::sys::tty::allocated_master(fd, id) {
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
        let description = fdtab::PathDescription::new(flags, vfs::mount_point(&r.guest));
        fdtab::insert(fd, Kind::Path(description));
    } else {
        // SAFETY: this open owns the unpublished descriptor until adoption finishes.
        let source = unsafe { std::os::fd::BorrowedFd::borrow_raw(fd) };
        let (opened, description) = match crate::sys::regular_file::adopt_opened(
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
        crate::sys::random::adopt(fd);
    }
    if r.guest == "/dev/kmsg" && crate::sys::kmsg::adopt(fd) {
        if let Err(error) = crate::sys::kmsg::opened(fd, flags) {
            fdtab::on_close(fd);
            // SAFETY: the fd this open made.
            unsafe { libc::close(fd) };
            return -(error as i64);
        }
    }
    fd as i64
}

/// Restore the guest owner bits hidden by the host access adjustment.
pub(in crate::sys) fn created_mode(made: u16, want: u32) -> u32 {
    let wanted = want & !crate::sys::pstate::current_umask();
    (made as u32 & 0o7077) | (wanted & 0o700)
}

pub(super) fn open_permissions(
    r: &vfs::Resolved,
    flags: u64,
    id: &crate::sys::cred::Identity,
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
    id: &crate::sys::cred::Identity,
    stat: libc::stat,
) -> Result<libc::stat, errno::Errno> {
    if flags & (O_CREAT | O_EXCL) == O_CREAT | O_EXCL {
        return Err(errno::EEXIST);
    }
    if flags & O_PATH != 0 {
        return Ok(stat);
    }
    if flags & O_CREAT != 0 && stat.st_mode & libc::S_IFMT == libc::S_IFDIR {
        return Err(errno::EISDIR);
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
