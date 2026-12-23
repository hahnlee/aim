//! Linux FUSE filesystem requests over the device owner's durable broker.
use super::fuse::{Client, SessionKey};
use crate::{
    errno::{EINVAL, EIO, Errno},
    vfs::FuseRoute,
};

mod nodes;

pub(crate) use nodes::readlink_node;
pub use nodes::{
    access, fallocate, getdents, ioctl, link, mkdir, mknod, readlink, rename, set_size, setattr,
    statfs, symlink, times, tmpfile, unlink, xattr, xattr_syscall,
};

fn request(route: &FuseRoute, opcode: u32, node: u64, data: &[u8]) -> Result<Vec<u8>, Errno> {
    let identity = super::cred::current();
    if !route.allow_other && identity.uid[1] != route.uid && identity.uid[1] != 0 {
        return Err(crate::errno::EACCES);
    }
    if route.read_only
        && matches!(
            opcode,
            4 | 6 | 8 | 9 | 10 | 11 | 12 | 13 | 16 | 21 | 24 | 35 | 43 | 45
        )
    {
        return Err(crate::errno::EROFS);
    }
    Client::new(&SessionKey::from_transport(route.session.clone()))
        .request(
            opcode,
            node,
            data,
            identity.uid[3],
            identity.gid[3],
            super::process::getpid() as u32,
        )
        .map(|reply| reply.body)
}
fn u64_at(data: &[u8], at: usize) -> Result<u64, Errno> {
    Ok(u64::from_le_bytes(
        data.get(at..at + 8).ok_or(EIO)?.try_into().unwrap(),
    ))
}
fn u32_at(data: &[u8], at: usize) -> Result<u32, Errno> {
    Ok(u32::from_le_bytes(
        data.get(at..at + 4).ok_or(EIO)?.try_into().unwrap(),
    ))
}
fn current_umask() -> u32 {
    super::pstate::current_umask()
}
fn put64(data: &mut Vec<u8>, value: u64) {
    data.extend(value.to_le_bytes());
}
fn put32(data: &mut Vec<u8>, value: u32) {
    data.extend(value.to_le_bytes());
}
pub fn forget(route: &FuseRoute, node: u64, count: u64) -> Result<(), Errno> {
    if node == 1 {
        return Ok(());
    }
    let identity = super::cred::current();
    Client::new(&SessionKey::from_transport(route.session.clone())).request_no_reply(
        2,
        node,
        &count.to_le_bytes(),
        identity.uid[3],
        identity.gid[3],
        super::process::getpid() as u32,
    )
}
fn search(route: &FuseRoute, node: u64) -> Result<(), Errno> {
    if route.default_permissions {
        let attributes = getattr(route, node, None)?;
        let mode = u32_at(&attributes, 60)?;
        let identity = super::cred::current();
        if mode & 0o170000 != 0o040000 {
            return Err(crate::errno::ENOTDIR);
        }
        let uid = u32_at(&attributes, 68)?;
        let gid = u32_at(&attributes, 72)?;
        let shift = if identity.uid[3] == uid {
            6
        } else if identity.gid[3] == gid || identity.groups.contains(&gid) {
            3
        } else {
            0
        };
        if identity.uid[3] != 0 && (mode >> shift) & 1 == 0 {
            return Err(crate::errno::EACCES);
        }
    }
    Ok(())
}

/// A namei walk holds its current parent instead of looking up every prefix
/// from the root again. LOOKUP supplies the child's type even at timeout zero;
/// those attributes are used only by this step, never cached locally.
pub(crate) struct Walk {
    lookup: LookupGuard,
    pub mode: u32,
}
impl Walk {
    pub fn node(&self) -> u64 {
        self.lookup.node
    }
    pub fn advance(route: &FuseRoute, previous: Option<&Self>) -> Result<Self, Errno> {
        let (parent, name) = route
            .relative
            .rsplit_once('/')
            .unwrap_or(("", &route.relative));
        let mut parent_route = route.clone();
        parent_route.relative = parent.into();
        if let Some(previous) =
            previous.filter(|p| !name.is_empty() && p.lookup.route == parent_route)
        {
            search(route, previous.node())?;
            let mut name = name.as_bytes().to_vec();
            name.push(0);
            let reply = request(route, 1, previous.node(), &name)?;
            let node = u64_at(&reply, 0)?;
            if node == 0 {
                return Err(crate::errno::ENOENT);
            }
            let lookup = LookupGuard::transient(route, node);
            return Ok(Self {
                lookup,
                mode: u32_at(&reply, 100)?,
            });
        }
        let node = lookup(route)?;
        let lookup = LookupGuard::transient(route, node);
        let attr = getattr(route, node, None)?;
        Ok(Self {
            lookup,
            mode: u32_at(&attr, 60)?,
        })
    }
}

pub fn lookup(route: &FuseRoute) -> Result<u64, Errno> {
    lookup_entry(route).map(|(node, _)| node)
}
fn lookup_entry(route: &FuseRoute) -> Result<(u64, u64), Errno> {
    let mut node = 1;
    let mut generation = 0;
    for component in route.relative.split('/').filter(|name| !name.is_empty()) {
        if component == "." || component == ".." || component.as_bytes().contains(&0) {
            return Err(EINVAL);
        }
        search(route, node)?;
        let mut name = component.as_bytes().to_vec();
        name.push(0);
        let reply = match request(route, 1, node, &name) {
            Ok(reply) => reply,
            Err(error) => {
                eprintln!(
                    "FUSE LOOKUP failed session={} relative={} parent={} component={} uid={} gid={} pid={} errno={}",
                    route.session.display(),
                    route.relative,
                    node,
                    component,
                    super::cred::current().uid[3],
                    super::cred::current().gid[3],
                    super::process::getpid(),
                    error
                );
                if node != 1 {
                    let _ = forget(route, node, 1);
                }
                return Err(error);
            }
        };
        let next = u64_at(&reply, 0)?;
        if next == 0 {
            forget(route, node, 1)?;
            return Err(crate::errno::ENOENT);
        }
        if node != 1 {
            forget(route, node, 1)?;
        }
        node = next;
        generation = u64_at(&reply, 8)?;
    }
    Ok((node, generation))
}
pub fn getattr(route: &FuseRoute, node: u64, fh: Option<u64>) -> Result<Vec<u8>, Errno> {
    let mut data = Vec::new();
    put32(&mut data, u32::from(fh.is_some()));
    put32(&mut data, 0);
    put64(&mut data, fh.unwrap_or(0));
    let reply = request(route, 3, node, &data)?;
    if reply.len() < 104 {
        return Err(EIO);
    }
    Ok(reply[16..104].to_vec())
}
pub(crate) struct LookupGuard {
    route: FuseRoute,
    node: u64,
    keep: bool,
}
impl LookupGuard {
    pub(crate) fn transient(route: &FuseRoute, node: u64) -> Self {
        Self {
            route: route.clone(),
            node,
            keep: false,
        }
    }
}
impl Drop for LookupGuard {
    fn drop(&mut self) {
        if !self.keep {
            if let Err(error) = forget(&self.route, self.node, 1) {
                eprintln!("FUSE transient FORGET failed: {error}");
            }
        }
    }
}
pub struct Open {
    pub guest: String,
    pub route: FuseRoute,
    pub node: u64,
    pub generation: u64,
    pub fh: u64,
    pub flags: u32,
    pub open_flags: u32,
    pub broker_owned: bool,
    pub directory: bool,
    pub offset: std::sync::Mutex<u64>,
}
impl Open {
    pub fn open(route: FuseRoute, flags: u32) -> Result<Self, Errno> {
        let (node, generation) = lookup_entry(&route)?;
        let mut lookup = LookupGuard {
            route: route.clone(),
            node,
            keep: false,
        };
        let attr = getattr(&route, node, None)?;
        let directory = u32_at(&attr, 60)? & 0o170000 == 0o040000;
        if route.default_permissions {
            let mode = u32_at(&attr, 60)?;
            let uid = u32_at(&attr, 68)?;
            let gid = u32_at(&attr, 72)?;
            let identity = super::cred::current();
            let requested = match flags & 3 {
                0 => 4,
                1 => 2,
                _ => 6,
            };
            let shift = if identity.uid[3] == uid {
                6
            } else if identity.gid[3] == gid || identity.groups.contains(&gid) {
                3
            } else {
                0
            };
            if identity.uid[3] != 0 && ((mode >> shift) & requested) != requested {
                return Err(crate::errno::EACCES);
            }
        }
        if flags & 0o200000 != 0 && !directory {
            return Err(crate::errno::ENOTDIR);
        }
        if flags & 0o10000000 != 0 {
            lookup.keep = true;
            return Ok(Self {
                guest: String::new(),
                route,
                node,
                generation,
                fh: 0,
                flags,
                open_flags: 0,
                broker_owned: false,
                directory,
                offset: std::sync::Mutex::new(0),
            });
        }
        let mut data = Vec::new();
        put32(&mut data, flags);
        put32(&mut data, 0);
        let reply = request(&route, if directory { 27 } else { 14 }, node, &data)?;
        let fh = u64_at(&reply, 0)?;
        let open_flags = u32_at(&reply, 8)?;
        lookup.keep = true;
        Ok(Self {
            guest: String::new(),
            route,
            node,
            generation,
            fh,
            flags,
            open_flags,
            broker_owned: false,
            directory,
            offset: std::sync::Mutex::new(0),
        })
    }
    pub fn read(&self, offset: u64, size: u32) -> Result<Vec<u8>, Errno> {
        let mut data = Vec::new();
        put64(&mut data, self.fh);
        put64(&mut data, offset);
        put32(&mut data, size);
        put32(&mut data, 0);
        put64(&mut data, 0);
        put32(&mut data, self.flags);
        put32(&mut data, 0);
        let bytes = request(
            &self.route,
            if self.directory { 28 } else { 15 },
            self.node,
            &data,
        )?;
        if bytes.len() > size as usize {
            return Err(EIO);
        }
        Ok(bytes)
    }
    pub fn write(&self, offset: u64, bytes: &[u8]) -> Result<u32, Errno> {
        let mut data = Vec::new();
        put64(&mut data, self.fh);
        put64(&mut data, offset);
        put32(&mut data, u32::try_from(bytes.len()).map_err(|_| EINVAL)?);
        put32(&mut data, 0);
        put64(&mut data, 0);
        put32(&mut data, self.flags);
        put32(&mut data, 0);
        data.extend(bytes);
        let size = u32_at(&request(&self.route, 16, self.node, &data)?, 0)?;
        if size as usize > bytes.len() {
            return Err(EIO);
        }
        Ok(size)
    }
    pub fn fsync(&self, datasync: bool) -> Result<(), Errno> {
        let mut data = Vec::new();
        put64(&mut data, self.fh);
        put32(&mut data, u32::from(datasync));
        put32(&mut data, 0);
        request(
            &self.route,
            if self.directory { 30 } else { 20 },
            self.node,
            &data,
        )
        .map(|_| ())
    }
}
impl Drop for Open {
    fn drop(&mut self) {
        if self.broker_owned {
            return;
        }
        if self.flags & 0o10000000 != 0 {
            let _ = forget(&self.route, self.node, 1);
            return;
        }
        let mut data = Vec::new();
        put64(&mut data, self.fh);
        put32(&mut data, self.flags);
        put32(&mut data, 0);
        put64(&mut data, 0);
        if let Err(error) = request(
            &self.route,
            if self.directory { 29 } else { 18 },
            self.node,
            &data,
        ) {
            eprintln!("FUSE release failed: {error}");
        }
        let _ = forget(&self.route, self.node, 1);
    }
}

static FILES: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<i32, std::sync::Arc<Open>>>,
> = std::sync::LazyLock::new(Default::default);
pub fn adopt(fd: i32) -> Result<bool, Errno> {
    if super::fuse::marker(fd) != Some(super::fuse::FILE_MARKER) {
        return Ok(false);
    }
    if FILES.lock().unwrap().contains_key(&fd) {
        return Ok(true);
    }
    let description = super::fuse::description(fd)?;
    crate::vfs::refresh_fuse_mounts()?;
    let route = FuseRoute {
        session: description.key.transport().to_path_buf(),
        relative: description.relative,
        uid: description.policy.uid,
        gid: description.policy.gid,
        allow_other: description.policy.allow_other,
        default_permissions: description.policy.default_permissions,
        read_only: description.policy.read_only,
    };
    let file = Open {
        guest: description.guest,
        route,
        node: description.node,
        generation: description.generation,
        fh: description.fh,
        flags: description.flags,
        open_flags: description.open_flags,
        broker_owned: true,
        directory: description.directory,
        offset: std::sync::Mutex::new(0),
    };
    let file = std::sync::Arc::new(file);
    super::fuse_cache::register_file(&file)?;
    FILES.lock().unwrap().insert(fd, file);
    if let Some(slow) = super::fdtab::SLOW.get(fd as usize) {
        slow.store(1, std::sync::atomic::Ordering::Relaxed);
    }
    Ok(true)
}
pub fn get(fd: i32) -> Option<std::sync::Arc<Open>> {
    FILES.lock().unwrap().get(&fd).cloned()
}
/// A central pinned I/O guard retains this owner on its private duplicate.
/// The alias is never a guest-visible publication or a new FUSE open.
pub(super) fn install_private_alias(fd: i32, file: std::sync::Arc<Open>) -> Result<(), Errno> {
    if !super::fdtab::is_hidden(fd) || unsafe { libc::fcntl(fd, libc::F_GETFD) } < 0 {
        return Err(crate::errno::EBADF);
    }
    let mut files = FILES.lock().unwrap();
    if files.contains_key(&fd) {
        return Err(crate::errno::EBUSY);
    }
    files.insert(fd, file);
    Ok(())
}
pub(super) fn remove_private_alias(fd: i32, expected: &std::sync::Arc<Open>) -> bool {
    let mut files = FILES.lock().unwrap();
    if !files
        .get(&fd)
        .is_some_and(|file| std::sync::Arc::ptr_eq(file, expected))
    {
        return false;
    }
    let removed = files.remove(&fd);
    drop(files);
    drop(removed);
    true
}
pub fn inherited_error(fd: i32) -> Option<Errno> {
    if super::fuse::marker(fd) == Some(super::fuse::FILE_MARKER) && get(fd).is_none() {
        return adopt(fd).err();
    }
    None
}
pub fn close(fd: i32) {
    let removed = FILES.lock().unwrap().remove(&fd);
    if removed.is_some() {
        if let Some(slow) = super::fdtab::SLOW.get(fd as usize) {
            slow.store(0, std::sync::atomic::Ordering::Relaxed);
        }
    }
    drop(removed);
}
pub fn dup(old: i32, new: i32) {
    let mut files = FILES.lock().unwrap();
    let removed = files.remove(&new);
    if let Some(file) = files.get(&old).cloned() {
        files.insert(new, file);
        if let Some(slow) = super::fdtab::SLOW.get(new as usize) {
            slow.store(1, std::sync::atomic::Ordering::Relaxed);
        }
    }
    drop(files);
    drop(removed);
}
pub fn open_fd(route: FuseRoute, guest: String, flags: u32, mode: u32) -> Result<i32, Errno> {
    let mut opened = match Open::open(route.clone(), flags) {
        Ok(opened) => {
            if flags & 0o200 != 0 && flags & 0o100 != 0 {
                return Err(crate::errno::EEXIST);
            }
            if flags & 0o400000 != 0
                && stat(&opened.route, Some(opened.node), None)?.st_mode & libc::S_IFMT
                    == libc::S_IFLNK
            {
                return Err(crate::errno::ELOOP);
            }
            opened
        }
        Err(error) if error == crate::errno::ENOENT && flags & 0o100 != 0 => {
            let (parent, name) = route
                .relative
                .rsplit_once('/')
                .unwrap_or(("", route.relative.as_str()));
            let mut parent_route = route.clone();
            parent_route.relative = parent.into();
            let node = lookup(&parent_route)?;
            let mut data = Vec::new();
            put32(&mut data, flags);
            put32(&mut data, mode);
            put32(&mut data, current_umask());
            put32(&mut data, 0);
            data.extend(name.as_bytes());
            data.push(0);
            let reply = request(&route, 35, node, &data)?;
            Open {
                guest: String::new(),
                route,
                node: u64_at(&reply, 0)?,
                generation: u64_at(&reply, 8)?,
                fh: u64_at(&reply, 128)?,
                flags,
                open_flags: u32_at(&reply, 136)?,
                broker_owned: false,
                directory: false,
                offset: std::sync::Mutex::new(0),
            }
        }
        Err(error) => return Err(error),
    };
    opened.guest = guest;
    if flags & 0o1000 != 0 {
        let mut data = vec![0u8; 88];
        data[0..4].copy_from_slice(&(1u32 << 3 | 1u32 << 6).to_le_bytes());
        data[8..16].copy_from_slice(&opened.fh.to_le_bytes());
        request(&opened.route, 4, opened.node, &data)?;
    }
    let identity = super::cred::current();
    let fd = super::fuse::open_description(
        &SessionKey::from_transport(opened.route.session.clone()),
        opened.node,
        opened.generation,
        opened.fh,
        opened.flags,
        opened.directory,
        &opened.route.relative,
        &opened.guest,
        opened.open_flags,
        &super::fuse::MountPolicy {
            uid: opened.route.uid,
            gid: opened.route.gid,
            allow_other: opened.route.allow_other,
            default_permissions: opened.route.default_permissions,
            read_only: opened.route.read_only,
        },
        identity.uid[3],
        identity.gid[3],
        super::process::getpid() as u32,
    )?;
    opened.broker_owned = true;
    let file = std::sync::Arc::new(opened);
    if let Err(error) = super::fuse_cache::register_file(&file) {
        unsafe {
            libc::close(fd);
        }
        return Err(error);
    }
    if fd < 0 {
        return Err(EIO);
    }
    FILES.lock().unwrap().insert(fd, file);
    if let Some(slow) = super::fdtab::SLOW.get(fd as usize) {
        slow.store(1, std::sync::atomic::Ordering::Relaxed);
    }
    if let Err(error) = super::fdtab::publish_typed_guest(fd) {
        super::fdtab::on_close(fd);
        unsafe {
            libc::close(fd);
        }
        return Err(error);
    }
    Ok(fd)
}
pub fn rw(fd: i32, iov: &[libc::iovec], position: Option<i64>, write: bool) -> Option<i64> {
    let file = get(fd)?;
    if file.flags & 0o10000000 != 0 {
        return Some(-(crate::errno::EBADF as i64));
    }
    if file.directory {
        return Some(-(crate::errno::EISDIR as i64));
    }
    if write && file.flags & 3 == 0 || !write && file.flags & 3 == 1 {
        return Some(-(crate::errno::EBADF as i64));
    }
    if position.is_some_and(|offset| offset < 0) {
        return Some(-(EINVAL as i64));
    }
    if let Err(error) = super::fuse_cache::flush_file(&file) {
        return Some(-(error as i64));
    }
    let mut total = 0i64;
    let mut explicit = position.map(|value| value as u64);
    for vector in iov {
        let size = vector.iov_len.min(128 * 1024);
        if size == 0 {
            continue;
        }
        let data = if write {
            user_try!(super::user_memory::read_exact(vector.iov_base as u64, size))
        } else {
            Vec::new()
        };
        match super::fuse::description_io_at(fd, write, explicit, &data, size) {
            Ok(reply) => {
                let bytes = reply.body;
                let count = if write {
                    match u32_at(&bytes, 0) {
                        Ok(count) => count as usize,
                        Err(error) => return Some(-(error as i64)),
                    }
                } else {
                    if bytes.len() > size {
                        return Some(-(EIO as i64));
                    }
                    {
                        user_try!(unsafe {
                            crate::sys::user_memory::copy_bytes(
                                bytes.as_ptr() as *const u8,
                                vector.iov_base.cast::<u8>() as *mut u8,
                                bytes.len(),
                            )
                        });
                    }
                    bytes.len()
                };
                if write {
                    if let Err(error) =
                        super::fuse_cache::invalidate_range(&file, reply.offset, count as u64)
                    {
                        return Some(-(error as i64));
                    }
                }
                total += count as i64;
                if let Some(offset) = &mut explicit {
                    *offset += count as u64;
                }
                if count < size {
                    break;
                }
            }
            Err(error) => return Some(if total > 0 { total } else { -(error as i64) }),
        }
    }
    Some(total)
}

pub fn seek(fd: i32, offset: i64, whence: u32) -> Option<i64> {
    let file = get(fd)?;
    let base = match whence {
        0 => 0,
        1 => match super::fuse::offset(fd, None) {
            Ok(offset) => offset,
            Err(error) => return Some(-(error as i64)),
        },
        2 => match getattr(&file.route, file.node, Some(file.fh)).and_then(|attr| u64_at(&attr, 8))
        {
            Ok(size) => size,
            Err(error) => return Some(-(error as i64)),
        },
        _ => return Some(-(EINVAL as i64)),
    };
    let next = i128::from(base) + i128::from(offset);
    if !(0..=i64::MAX as i128).contains(&next) {
        return Some(-(EINVAL as i64));
    }
    Some(
        super::fuse::offset(fd, Some(next as u64))
            .map(|_| next as i64)
            .unwrap_or_else(|error| -(error as i64)),
    )
}

pub fn stat(route: &FuseRoute, node: Option<u64>, fh: Option<u64>) -> Result<libc::stat, Errno> {
    let own_lookup = node.is_none();
    let node = match node {
        Some(node) => node,
        None => lookup(route)?,
    };
    let attr = getattr(route, node, fh);
    let release = if own_lookup {
        forget(route, node, 1)
    } else {
        Ok(())
    };
    let attr = attr?;
    release?;
    let mut stat: libc::stat = unsafe { std::mem::zeroed() };
    stat.st_dev = 0x00f5;
    stat.st_ino = u64_at(&attr, 0)?;
    stat.st_size = u64_at(&attr, 8)? as i64;
    stat.st_blocks = u64_at(&attr, 16)? as i64;
    stat.st_atime = u64_at(&attr, 24)? as i64;
    stat.st_mtime = u64_at(&attr, 32)? as i64;
    stat.st_ctime = u64_at(&attr, 40)? as i64;
    stat.st_atime_nsec = u32_at(&attr, 48)? as i64;
    stat.st_mtime_nsec = u32_at(&attr, 52)? as i64;
    stat.st_ctime_nsec = u32_at(&attr, 56)? as i64;
    stat.st_mode = u32_at(&attr, 60)? as u16;
    stat.st_nlink = u32_at(&attr, 64)? as u16;
    stat.st_uid = u32_at(&attr, 68)?;
    stat.st_gid = u32_at(&attr, 72)?;
    stat.st_rdev = u32_at(&attr, 76)? as i32;
    stat.st_blksize = u32_at(&attr, 80)? as i32;
    Ok(stat)
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn wire_integer_reads_reject_short_daemon_replies() {
        assert_eq!(u64_at(&[0; 7], 0), Err(EIO));
        assert_eq!(u32_at(&[0; 3], 0), Err(EIO));
        assert_eq!(u64_at(&17u64.to_le_bytes(), 0), Ok(17));
    }
}

pub fn flush(file: &Open) -> Result<(), Errno> {
    if file.flags & 0o10000000 != 0 {
        return Ok(());
    }
    let mut payload = Vec::new();
    put64(&mut payload, file.fh);
    put32(&mut payload, 0);
    put32(&mut payload, 0);
    put64(&mut payload, super::process::getpid() as u64);
    request(&file.route, 25, file.node, &payload).map(|_| ())
}

#[cfg(test)]
mod private_alias_tests;
