//! `stat`, `statx` and `statfs`.

use super::*;

/// Linux arm64 (asm-generic) `struct stat`, 128 bytes.
#[repr(C)]
#[derive(Default)]
struct LinuxStat {
    pub(super) st_dev: u64,
    pub(super) st_ino: u64,
    pub(super) st_mode: u32,
    pub(super) st_nlink: u32,
    pub(super) st_uid: u32,
    pub(super) st_gid: u32,
    st_rdev: u64,
    pad1: u64,
    pub(super) st_size: i64,
    st_blksize: i32,
    pad2: i32,
    st_blocks: i64,
    st_atime: i64,
    st_atime_nsec: u64,
    st_mtime: i64,
    st_mtime_nsec: u64,
    pub(super) st_ctime: i64,
    pub(super) st_ctime_nsec: u64,
    unused: [u32; 2],
}

const _: () = assert!(std::mem::size_of::<LinuxStat>() == 128);

/// Darwin dev_t packs major in the top 8 bits; Linux's new encoding differs.
fn linux_dev(d: i32) -> u64 {
    let d = d as u32 as u64;
    let (major, minor) = (d >> 24, d & 0xff_ffff);
    (minor & 0xff) | ((major & 0xfff) << 8) | ((minor & !0xff) << 12) | ((major & !0xfff) << 32)
}

/// The device as the kernel's own dev_t, which `fdinfo` shows.
pub(in crate::sys) fn kernel_dev(d: i32) -> u32 {
    let d = d as u32;
    (d >> 24) << 20 | d & 0xf_ffff
}

/// The file position of `fd`; 0 for a file without one.
pub(in crate::sys) fn position(fd: i32) -> i64 {
    super::lseek([fd as u64, 0, libc::SEEK_CUR as u64, 0, 0, 0]).max(0)
}

pub(super) fn put_user_struct<T>(value: &T, out: u64) -> i64 {
    let bytes = unsafe {
        std::slice::from_raw_parts((value as *const T).cast::<u8>(), std::mem::size_of::<T>())
    };
    crate::sys::user_memory::write_exact(out, bytes)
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
pub(super) fn attrs_host(r: &vfs::Resolved) -> attrs::Host<'_> {
    if r.read_only() {
        attrs::Host::Image(&r.host)
    } else {
        attrs::Host::Path(&r.host)
    }
}

/// Host stat of an fd, with the guest's ownership view.
/// [`stat_fd`] with the device the guest sees.
pub(super) fn stat_fd_guest(fd: i32) -> Result<libc::stat, i64> {
    let mut st = stat_fd(fd)?;
    // An open regular file of /data is known as one.
    if !matches!(fdtab::get(fd), Some(Kind::Regular(_)))
        && crate::sys::regular_file::verity_capable(st.st_dev).map_err(|error| -(error as i64))?
        && let Some(host) = crate::xrt::fd_path(fd)
    {
        use std::os::unix::ffi::OsStrExt;
        st.st_dev = crate::sys::regular_file::guest_device(st.st_dev, host.as_os_str().as_bytes());
    }
    Ok(st)
}

pub(in crate::sys) fn stat_fd(fd: i32) -> Result<libc::stat, i64> {
    let pin = fdtab::pin_guest_io(fd).map_err(|error| -(error as i64))?;
    use std::os::fd::AsRawFd;
    let fd = pin.descriptor().as_raw_fd();
    if matches!(pin.kind(), Some(Kind::Bpf(_))) {
        let obj = crate::sys::bpf::backing(fd).ok_or(-(EBADF as i64))?;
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

pub(in crate::sys) fn stat_fd_kernel(fd: i32) -> Result<libc::stat, i64> {
    if let Some(o) = memfd::native::get(fd) {
        return Ok(o.stat());
    }
    if matches!(fdtab::get(fd), Some(Kind::Snapshot(_))) {
        return crate::sys::control::snapshot_stat(fd).map_err(|e| -(e as i64));
    }
    if let Some(reference) = fdtab::path_reference(fd).filter(|r| r.is_control()) {
        return reference
            .stat(fd)
            .map_err(|e| -(crate::sys::control::error(e) as i64));
    }
    if let Some(host) = crate::sys::control::path(fd).map_err(|e| -(e as i64))? {
        return crate::sys::control::stat(&host).map_err(|e| -(e as i64));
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
    if let Some(stat) = crate::sys::fuse_device::stat(fd) {
        return Ok(stat);
    }
    if let Some(file) = crate::sys::fuse_client::get(fd) {
        return crate::sys::fuse_client::stat(
            &file.route,
            Some(file.node),
            (file.flags as u64 & O_PATH == 0).then_some(file.fh),
        )
        .map_err(|error| -(error as i64));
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
        crate::sys::ashmem::as_device(&mut st);
        return Ok(st);
    }
    if crate::sys::dma_heap::describe(fd, &mut st) && crate::sys::dma_heap::is_buffer(&st) {
        return Ok(st);
    }
    if crate::sys::dma_heap::as_device(&mut st) {
        return Ok(st);
    }
    if crate::sys::evdev::fstat(fd, &mut st).is_some() {
        return Ok(st);
    }
    if st.st_mode & libc::S_IFMT == libc::S_IFSOCK {
        if let Some(result) = crate::sys::net::socket_inode_stat(fd) {
            return result.map_err(|error| -(error as i64));
        }
        if let Some((inode, uid)) = crate::sys::net::proc_socket_identity(fd) {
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
            // An anonymous inode has no type, whatever backs it here.
            if fdtab::anon_name(fd).is_some_and(|name| name.starts_with("anon_inode:")) {
                st.st_mode = 0o600;
            }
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
pub(in crate::sys) fn stat_at(dirfd: i32, path: &[u8], flags: u64) -> Result<libc::stat, i64> {
    stat_at_as(dirfd, path, flags, &crate::sys::cred::current())
}

pub(super) fn stat_at_as(
    dirfd: i32,
    path: &[u8],
    flags: u64,
    id: &crate::sys::cred::Identity,
) -> Result<libc::stat, i64> {
    if path.is_empty() {
        return if flags & AT_EMPTY_PATH != 0 {
            stat_fd_guest(dirfd)
        } else {
            Err(-(ENOENT as i64))
        };
    }
    let follow = flags & AT_SYMLINK_NOFOLLOW == 0 || vfs::slashed(path);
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
    st.st_dev = crate::sys::regular_file::guest_device(st.st_dev, r.host.as_bytes());
    Ok(st)
}

/// stat of the directory a resolved path is in, with the guest's
/// ownership view: by its host path, as a locked directory's guest path
/// has no-key names, which only a walk maps.
pub(in crate::sys) fn stat_resolved_parent(r: &vfs::Resolved) -> Result<libc::stat, errno::Errno> {
    resolved_parent(r).map(|(_, stat)| stat)
}

pub(in crate::sys) fn resolved_parent(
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
pub(crate) fn stat_resolved(r: &vfs::Resolved, follow: bool) -> Result<libc::stat, i64> {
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
        return crate::sys::fuse_client::stat(&route, None, None).map_err(|error| -(error as i64));
    }
    if let Some(s) = procfs::stat(&r.guest, follow) {
        return s.map_err(|e| -(e as i64));
    }
    if let Some(s) =
        crate::sys::ashmem::stat(&r.guest).or_else(|| crate::sys::dma_heap::stat(&r.guest))
    {
        return Ok(s);
    }
    if let Some(host) = crate::sys::control::resolved(r) {
        return crate::sys::control::stat(host).map_err(|e| -(e as i64));
    }
    let mut st = match known.or_else(|| r.image_stat()) {
        Some(stat) => stat,
        None => attrs::host_stat(attrs_host(r)).map_err(|error| -(error as i64))?,
    };
    attrs::apply(attrs_host(r), || r.guest.clone(), &mut st);
    crate::sys::evdev::stat(r, &mut st);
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
    pub(super) mode: u16,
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
    let verity = match crate::sys::regular_file::verity_stat(&st) {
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
            crate::sys::fsverity_ioctl::VERITY_ATTRIBUTE
        } else {
            0
        } | encrypted.map_or(0, |on| on as u64 * crate::sys::fscrypt::ENCRYPTED as u64),
        attributes_mask: if verity.is_some() {
            crate::sys::fsverity_ioctl::VERITY_ATTRIBUTE
        } else {
            0
        } | encrypted.map_or(0, |_| crate::sys::fscrypt::ENCRYPTED as u64),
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
    crate::sys::fsverity_ioctl::write(out, bytes)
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
    if !crate::sys::fscrypt::active()? {
        return Ok(None);
    }
    use std::os::fd::AsRawFd;
    if path.is_empty() {
        let pin = fdtab::pin_guest(dirfd)?;
        return crate::sys::fscrypt::encrypted(attrs::Host::Fd(pin.descriptor().as_raw_fd()))
            .map(Some);
    }
    let r = vfs::resolve(dirfd, path, flags & AT_SYMLINK_NOFOLLOW == 0)?;
    crate::sys::fscrypt::encrypted(attrs::Host::Path(&r.host)).map(Some)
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
pub(in crate::sys) fn kernel_fs_magic(fstype: &str) -> Option<u64> {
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
    if let Some(magic) = crate::sys::selinuxfs::statfs_magic(guest)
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
    let bytes = match crate::sys::fuse_client::statfs(route) {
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
    let guest = crate::sys::fsops::fd_guest(a[0] as i32);
    let mut a = a;
    a[0] = pin.descriptor().as_raw_fd() as u64;
    if let Some(file) = crate::sys::fuse_client::get(a[0] as i32) {
        return put_fuse_statfs(&file.route, a[1]);
    }
    if let Some(Kind::Snapshot(open)) = pin.kind() {
        let name = &open.name;
        let stat = LinuxStatfs {
            f_type: crate::sys::selinuxfs::statfs_magic(name).unwrap_or(
                if name.starts_with("/sys/") {
                    SYSFS_MAGIC
                } else {
                    PROC_SUPER_MAGIC
                },
            ),
            f_bsize: 4096,
            f_namelen: 255,
            f_frsize: 4096,
            ..Default::default()
        };
        return put_user_struct(&stat, a[1]);
    }
    if crate::sys::control::shared(pin.kind()) {
        let Some(host) = user_try!(crate::sys::control::path(a[0] as i32)) else {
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
    if let Some(magic) = crate::sys::selinuxfs::statfs_magic(&r.guest) {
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
