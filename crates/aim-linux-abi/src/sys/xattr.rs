//! Extended attributes (`*xattr`). A guest attribute `name` is the host
//! attribute `dev.aim.xattr.<name>`, so the guest neither sees nor
//! changes the host's own (`com.apple.*`) and the layer's private ones.
//!
//! `security.selinux` is special as on Linux, where every inode has a
//! context: bpffs and cgroup2 inodes read as their `genfscon` label
//! (`genfs`), and a file nobody labeled reads as `unlabeled`, which is what
//! the kernel reports for an inode without the attribute. Image files carry
//! their original label (android-image-extract). libselinux's restorecon
//! (installd, for app data) reads the label before it sets one.

use std::{
    ffi::{CStr, CString},
    os::fd::AsRawFd,
};

use super::fs::check_writable;
use super::{genfs, procfs};
use crate::errno::{self, E2BIG, EACCES, EINVAL, ENODATA, EPERM, ERANGE};
use crate::sys::guest_cstr;
use crate::vfs;

const PREFIX: &[u8] = b"dev.aim.xattr.";
const SELINUX: &[u8] = b"security.selinux";
/// What the kernel reports for an inode without a label.
const UNLABELED: &[u8] = b"u:object_r:unlabeled:s0\0";

const XATTR_CREATE: u64 = 1;
const XATTR_REPLACE: u64 = 2;
/// Linux XATTR_NAME_MAX and XATTR_SIZE_MAX.
const NAME_MAX: usize = 255;
const SIZE_MAX: usize = 65536;
const AT_FDCWD: i32 = -100;

/// A file named by path (following symlinks or not) or by descriptor.
enum Target {
    /// The resolved path, whether a final symlink is followed.
    Path(vfs::Resolved, bool),
    Fd(i32),
}

/// `CAP_FOWNER`, `CAP_SYS_ADMIN`.
const CAP_FOWNER: u64 = 1 << 3;
const CAP_SYS_ADMIN: u64 = 1 << 21;

/// The guest's view of the target (a final symlink unfollowed for the
/// l* calls).
fn target_stat(t: &Target) -> Result<libc::stat, i64> {
    match t {
        Target::Fd(fd) => super::fs::stat_fd_kernel(*fd),
        // The resolved host path, not the guest path looked up again: a
        // locked directory's entries are reached by their no-key names.
        Target::Path(r, follow) => super::fs::stat_resolved(r, *follow),
    }
}

/// `xattr_resolve_name`: whether a file system has a handler for `name`.
fn known(name: &[u8]) -> Result<(), i64> {
    if [&b"user."[..], b"trusted.", b"security."].contains(&name) {
        return Err(-(EINVAL as i64));
    }
    let has = [
        &b"user."[..],
        b"trusted.",
        b"security.",
        b"system.posix_acl_",
    ];
    if !has.iter().any(|prefix| name.starts_with(prefix)) {
        return Err(-(errno::EOPNOTSUPP as i64));
    }
    Ok(())
}

/// `xattr_permission` (fs/xattr.c): an immutable or append-only inode's
/// attributes are not written; `trusted.*` needs CAP_SYS_ADMIN;
/// `user.*` is only on regular files and directories, a sticky
/// directory's only for its owner or CAP_FOWNER to write, and then
/// `inode_permission` for reading or writing; the other namespaces are
/// the security modules', which check their own.
fn permission(t: &Target, name: &[u8], write: bool) -> Result<(), i64> {
    let refused = -(if write { EPERM } else { ENODATA } as i64);
    let id = super::cred::current();
    if write && super::fileattr::fixed(&target_stat(t)?) {
        return Err(-(EPERM as i64));
    }
    if name.starts_with(b"trusted.") {
        return if id.cap_eff & CAP_SYS_ADMIN != 0 {
            Ok(())
        } else {
            Err(refused)
        };
    }
    if !name.starts_with(b"user.") {
        return known(name);
    }
    known(name)?;
    let st = target_stat(t)?;
    let kind = st.st_mode & libc::S_IFMT;
    if kind != libc::S_IFREG && kind != libc::S_IFDIR {
        return Err(refused);
    }
    if kind == libc::S_IFDIR
        && write
        && st.st_mode & libc::S_ISVTX != 0
        && st.st_uid != id.uid[super::attrs::FS]
        && id.cap_eff & CAP_FOWNER == 0
    {
        return Err(-(EPERM as i64));
    }
    let want = if write { 2 } else { 4 };
    if !super::attrs::permits(&st, want, &id, super::attrs::FS) {
        return Err(-(EACCES as i64));
    }
    Ok(())
}

fn host_name(name: &[u8]) -> Result<CString, i64> {
    if name.is_empty() || name.len() > NAME_MAX {
        return Err(-(ERANGE as i64));
    }
    let mut n = PREFIX.to_vec();
    n.extend_from_slice(name);
    CString::new(n).map_err(|_| -(EINVAL as i64))
}

/// The target of a call `nr` whose descriptor call is `descriptor_call`:
/// its descriptor, else its path resolved, a final symlink followed by
/// the call `follow`. A file on a FUSE mount is its server's: the call's
/// result is the `Err`.
fn target(
    nr: u64,
    descriptor_call: u64,
    follow: u64,
    a: [u64; 6],
    write: bool,
) -> Result<Target, i64> {
    if nr == descriptor_call {
        if let Some(result) = super::fuse_client::xattr_syscall(nr, a, None) {
            return Err(result);
        }
        return Ok(Target::Fd(a[0] as i32));
    }
    // SAFETY: guest path pointer.
    let path = guest_cstr(a[0]).map_err(|error| -(error as i64))?;
    let r = vfs::resolve(AT_FDCWD, &path, nr == follow).map_err(|e| -(e as i64))?;
    if let Some(result) = super::fuse_client::xattr_syscall(nr, a, Some(&r.guest)) {
        return Err(result);
    }
    if write {
        check_writable(&r)?;
    }
    Ok(Target::Path(r, nr == follow))
}

fn options(t: &Target) -> libc::c_int {
    match t {
        Target::Path(_, false) => libc::XATTR_NOFOLLOW,
        _ => 0,
    }
}

fn host_get(t: &Target, name: &CStr, buf: *mut u8, size: usize) -> i64 {
    let (buf, size) = if size == 0 {
        (std::ptr::null_mut(), 0)
    } else {
        (buf, size)
    };
    // SAFETY: host path or fd, guest buffer of `size` bytes.
    let n = unsafe {
        match t {
            Target::Path(r, _) => libc::getxattr(
                r.host.as_ptr(),
                name.as_ptr(),
                buf.cast(),
                size,
                0,
                options(t),
            ),
            Target::Fd(fd) => libc::fgetxattr(*fd, name.as_ptr(), buf.cast(), size, 0, 0),
        }
    };
    if n < 0 {
        -(errno::last() as i64)
    } else {
        n as i64
    }
}

/// Whether the file exists (so a missing label is `unlabeled`, not ENOENT).
fn exists(t: &Target) -> Result<(), i64> {
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: host path or fd, local buffer.
    let r = unsafe {
        match t {
            Target::Path(r, true) => libc::stat(r.host.as_ptr(), &mut st),
            Target::Path(r, false) => libc::lstat(r.host.as_ptr(), &mut st),
            Target::Fd(fd) => libc::fstat(*fd, &mut st),
        }
    };
    if r < 0 {
        Err(-(errno::last() as i64))
    } else {
        Ok(())
    }
}

fn get(t: Target, name: u64, value: u64, size: u64) -> i64 {
    // SAFETY: guest name pointer.
    let name = match guest_cstr(name) {
        Ok(name) => name,
        Err(error) => return -(error as i64),
    };
    let name = name.as_slice();
    let hname = match host_name(name) {
        Ok(n) => n,
        Err(e) => return e,
    };
    if let Err(error) = permission(&t, name, false) {
        return error;
    }
    let size = size as usize;
    let r = host_get(&t, &hname, value as *mut u8, size);
    // A file without a label, or one the host keeps no attributes on
    // (pipes, sockets), has the default context.
    if name != SELINUX || r >= 0 || r == -(ERANGE as i64) {
        return r;
    }
    if let Err(e) = exists(&t) {
        return e;
    }
    let guest = match &t {
        Target::Path(r, _) => Some(r.guest.clone()),
        Target::Fd(fd) => procfs::fd_guest_path(*fd).ok(),
    };
    let label = match guest.and_then(|g| genfs::label(&g)) {
        Some(l) => {
            let mut v = l.into_bytes();
            v.push(0);
            v
        }
        None => UNLABELED.to_vec(),
    };
    if size == 0 {
        return label.len() as i64;
    }
    if size < label.len() {
        return -(ERANGE as i64);
    }
    // SAFETY: guest buffer of `size` bytes.
    user_try!(unsafe {
        crate::sys::user_memory::copy_bytes(
            label.as_ptr() as *const u8,
            value as *mut u8,
            label.len(),
        )
    });
    label.len() as i64
}

fn set(t: Target, name: u64, value: u64, size: u64, flags: u64) -> i64 {
    // SAFETY: guest name pointer.
    let name = match guest_cstr(name) {
        Ok(name) => name,
        Err(error) => return -(error as i64),
    };
    let name = name.as_slice();
    let hname = match host_name(name) {
        Ok(n) => n,
        Err(e) => return e,
    };
    if flags & !(XATTR_CREATE | XATTR_REPLACE) != 0 {
        return -(EINVAL as i64);
    }
    if size as usize > SIZE_MAX {
        return -(E2BIG as i64);
    }
    if let Err(error) = permission(&t, name, true) {
        return error;
    }
    let mut opts = options(&t);
    if flags & XATTR_CREATE != 0 {
        opts |= libc::XATTR_CREATE;
    }
    if flags & XATTR_REPLACE != 0 {
        opts |= libc::XATTR_REPLACE;
    }
    // SAFETY: host path or fd, guest value of `size` bytes.
    let r = unsafe {
        match &t {
            Target::Path(r, _) => libc::setxattr(
                r.host.as_ptr(),
                hname.as_ptr(),
                value as *const _,
                size as usize,
                0,
                opts,
            ),
            Target::Fd(fd) => libc::fsetxattr(
                *fd,
                hname.as_ptr(),
                value as *const _,
                size as usize,
                0,
                opts,
            ),
        }
    };
    errno::check(r as i64)
}

/// The guest's names in a host name list.
fn guest_names(host: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    for n in host.split(|&b| b == 0) {
        if let Some(g) = n.strip_prefix(PREFIX) {
            out.extend_from_slice(g);
            out.push(0);
        }
    }
    out
}

fn list(t: Target, buf: u64, size: u64) -> i64 {
    // SAFETY: host path or fd; a size query, then a read into a local buffer.
    let query = |b: *mut libc::c_char, n: usize| unsafe {
        match &t {
            Target::Path(r, _) => libc::listxattr(r.host.as_ptr(), b, n, options(&t)),
            Target::Fd(fd) => libc::flistxattr(*fd, b, n, 0),
        }
    };
    let mut host = Vec::new();
    loop {
        let need = query(std::ptr::null_mut(), 0);
        if need < 0 {
            return -(errno::last() as i64);
        }
        host.resize(need as usize, 0);
        let n = query(host.as_mut_ptr().cast(), host.len());
        if n >= 0 {
            host.truncate(n as usize);
            break;
        }
        if errno::last() != ERANGE {
            return -(errno::last() as i64);
        }
    }
    let mut names = guest_names(&host);
    if !names.split(|&b| b == 0).any(|n| n == SELINUX) {
        names.extend_from_slice(SELINUX);
        names.push(0);
    }
    let size = size as usize;
    if size == 0 {
        return names.len() as i64;
    }
    if size < names.len() {
        return -(ERANGE as i64);
    }
    // SAFETY: guest buffer of `size` bytes.
    user_try!(unsafe {
        crate::sys::user_memory::copy_bytes(
            names.as_ptr() as *const u8,
            buf as *mut u8,
            names.len(),
        )
    });
    names.len() as i64
}

fn remove(t: Target, name: u64) -> i64 {
    // SAFETY: guest name pointer.
    let name = match guest_cstr(name) {
        Ok(name) => name,
        Err(error) => return -(error as i64),
    };
    let name = name.as_slice();
    let hname = match host_name(name) {
        Ok(n) => n,
        Err(e) => return e,
    };
    if let Err(error) = permission(&t, name, true) {
        return error;
    }
    // SAFETY: host path or fd.
    let r = unsafe {
        match &t {
            Target::Path(r, _) => libc::removexattr(r.host.as_ptr(), hname.as_ptr(), options(&t)),
            Target::Fd(fd) => libc::fremovexattr(*fd, hname.as_ptr(), 0),
        }
    };
    errno::check(r as i64)
}

fn pin_target(
    nr: u64,
    descriptor_call: u64,
    args: &mut [u64; 6],
) -> Result<Option<super::fdtab::Pinned>, i64> {
    if nr != descriptor_call {
        return Ok(None);
    }
    let pin = super::fdtab::pin_guest(args[0] as i32).map_err(|error| -(error as i64))?;
    // Linux fdget excludes FMODE_PATH before user-memory or filesystem work,
    // including O_PATH descriptions owned by FUSE rather than fdtab.
    if super::fs::is_path_fd(pin.descriptor().as_raw_fd()) {
        return Err(-(errno::EBADF as i64));
    }
    args[0] = pin.descriptor().as_raw_fd() as u64;
    Ok(Some(pin))
}

/// setxattr (5), lsetxattr (6), fsetxattr (7).
pub fn setxattr(nr: u64, mut a: [u64; 6]) -> i64 {
    a[2] = super::user_memory::user_addr(a[2]);
    let _pin = match pin_target(nr, 7, &mut a) {
        Ok(pin) => pin,
        Err(error) => return error,
    };
    let t = match target(nr, 7, 5, a, true) {
        Ok(t) => t,
        Err(result) => return result,
    };
    set(t, a[1], a[2], a[3], a[4])
}

/// getxattr (8), lgetxattr (9), fgetxattr (10).
pub fn getxattr(nr: u64, mut a: [u64; 6]) -> i64 {
    a[2] = super::user_memory::user_addr(a[2]);
    let _pin = match pin_target(nr, 10, &mut a) {
        Ok(pin) => pin,
        Err(error) => return error,
    };
    let t = match target(nr, 10, 8, a, false) {
        Ok(t) => t,
        Err(result) => return result,
    };
    get(t, a[1], a[2], a[3])
}

/// listxattr (11), llistxattr (12), flistxattr (13).
pub fn listxattr(nr: u64, mut a: [u64; 6]) -> i64 {
    a[1] = super::user_memory::user_addr(a[1]);
    let _pin = match pin_target(nr, 13, &mut a) {
        Ok(pin) => pin,
        Err(error) => return error,
    };
    let t = match target(nr, 13, 11, a, false) {
        Ok(t) => t,
        Err(result) => return result,
    };
    list(t, a[1], a[2])
}

/// removexattr (14), lremovexattr (15), fremovexattr (16).
pub fn removexattr(nr: u64, mut a: [u64; 6]) -> i64 {
    let _pin = match pin_target(nr, 16, &mut a) {
        Ok(pin) => pin,
        Err(error) => return error,
    };
    let t = match target(nr, 16, 14, a, true) {
        Ok(t) => t,
        Err(result) => return result,
    };
    remove(t, a[1])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn path_descriptor_xattrs_reject_before_name_or_namespace_checks() {
        if super::super::fdtab::isolated_kernel_test(
            "sys::xattr::tests::path_descriptor_xattrs_reject_before_name_or_namespace_checks",
        ) {
            return;
        }
        let (_view, root) = vfs::test_view();
        std::fs::write(root.join("data/xattr-file"), b"original").unwrap();
        std::fs::create_dir(root.join("data/xattr-dir")).unwrap();
        std::os::unix::fs::symlink("xattr-file", root.join("data/xattr-link")).unwrap();
        for path in [c"/data/xattr-file", c"/data/xattr-dir", c"/data/xattr-link"] {
            let fd = super::super::fs::openat([
                AT_FDCWD as u64,
                path.as_ptr() as u64,
                super::super::fs::O_PATH | 0o400000, // O_NOFOLLOW
                0,
                0,
                0,
            ]);
            assert!(fd >= 0);
            for name in [
                0,
                c"user.test".as_ptr() as u64,
                c"security.selinux".as_ptr() as u64,
            ] {
                let args = [fd as u64, name, 0, 1, u64::MAX, 0];
                assert_eq!(setxattr(7, args), -(errno::EBADF as i64));
                assert_eq!(getxattr(10, args), -(errno::EBADF as i64));
                assert_eq!(listxattr(13, args), -(errno::EBADF as i64));
                assert_eq!(removexattr(16, args), -(errno::EBADF as i64));
            }
            assert_eq!(super::super::fs::close([fd as u64, 0, 0, 0, 0, 0]), 0);
        }
    }

    #[test]
    fn descriptor_xattrs_keep_the_pinned_inode_after_original_slot_reuse() {
        if super::super::fdtab::isolated_kernel_test(
            "sys::xattr::tests::descriptor_xattrs_keep_the_pinned_inode_after_original_slot_reuse",
        ) {
            return;
        }
        use std::{
            fs::OpenOptions,
            os::fd::{AsFd, AsRawFd},
        };
        let (_view, root) = vfs::test_view();
        let original = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(root.join("xattr-original"))
            .unwrap();
        let other = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(root.join("xattr-other"))
            .unwrap();
        let fd = unsafe { libc::dup(original.as_raw_fd()) };
        assert!(fd >= 0);
        super::super::fdtab::publish_guest(fd).unwrap();
        let mut args = [fd as u64, 0, 0, 0, 0, 0];
        let pin = pin_target(7, 7, &mut args).unwrap().unwrap();
        assert_eq!(super::super::fs::close([fd as u64, 0, 0, 0, 0, 0]), 0);
        assert_eq!(unsafe { libc::dup2(other.as_raw_fd(), fd) }, fd);
        let value = b"owned";
        assert_eq!(
            set(
                Target::Fd(args[0] as i32),
                c"user.pin".as_ptr() as u64,
                value.as_ptr() as u64,
                value.len() as u64,
                0
            ),
            0
        );
        let mut read = [0u8; 8];
        assert_eq!(
            get(
                Target::Fd(original.as_fd().as_raw_fd()),
                c"user.pin".as_ptr() as u64,
                read.as_mut_ptr() as u64,
                8
            ),
            5
        );
        assert_eq!(&read[..5], value);
        assert!(
            get(
                Target::Fd(other.as_raw_fd()),
                c"user.pin".as_ptr() as u64,
                read.as_mut_ptr() as u64,
                8
            ) < 0
        );
        drop(pin);
        assert_eq!(unsafe { libc::close(fd) }, 0);
        assert!(pin_target(10, 10, &mut [other.as_raw_fd() as u64, 0, 0, 0, 0, 0]).is_err());
    }

    #[test]
    fn only_guest_names_are_listed() {
        let host = b"com.apple.provenance\0dev.aim.xattr.user.a\0dev.aim.ashmem\0dev.aim.xattr.security.selinux\0";
        assert_eq!(guest_names(host), b"user.a\0security.selinux\0".to_vec());
    }

    #[test]
    fn names_are_bounded() {
        assert!(host_name(b"").is_err());
        assert!(host_name(&[b'a'; 256]).is_err());
        assert_eq!(
            host_name(b"user.x").unwrap().as_bytes(),
            b"dev.aim.xattr.user.x"
        );
    }
}
