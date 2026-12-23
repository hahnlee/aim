//! Operations on directories and names, and on a node's attributes.

use super::*;

pub fn getdents(fd: i32, buffer: u64, count: usize) -> Option<i64> {
    let file = get(fd)?;
    if !file.directory {
        return Some(-(crate::errno::ENOTDIR as i64));
    }
    let bytes =
        match crate::sys::fuse::description_io_at(fd, false, None, &[], count.min(128 * 1024)) {
            Ok(reply) => reply.body,
            Err(error) => return Some(-(error as i64)),
        };
    let (mut at, mut output) = (0, Vec::new());
    while at < bytes.len() {
        if bytes.len() - at < 24 {
            return Some(-(EIO as i64));
        }
        let ino = u64_at(&bytes, at).unwrap();
        let offset = u64_at(&bytes, at + 8).unwrap();
        let length = u32_at(&bytes, at + 16).unwrap() as usize;
        let kind = u32_at(&bytes, at + 20).unwrap();
        let end = match (at + 24).checked_add(length) {
            Some(end) if end <= bytes.len() => end,
            _ => return Some(-(EIO as i64)),
        };
        let record = (19 + length + 1 + 7) & !7;
        if output.len() + record > count {
            if output.is_empty() {
                return Some(-(EINVAL as i64));
            }
            break;
        }
        put64(&mut output, ino);
        put64(&mut output, offset);
        output.extend((record as u16).to_le_bytes());
        output.push(kind as u8);
        output.extend(&bytes[at + 24..end]);
        output.resize(output.len() + record - (19 + length), 0);
        at = (end + 7) & !7;
    }
    {
        user_try!(unsafe {
            crate::sys::user_memory::copy_bytes(
                output.as_ptr() as *const u8,
                buffer as *mut u8,
                output.len(),
            )
        });
    }
    Some(output.len() as i64)
}

pub(super) fn parent(route: &FuseRoute) -> Result<(u64, Vec<u8>), Errno> {
    let (base, name) = route
        .relative
        .rsplit_once('/')
        .unwrap_or(("", route.relative.as_str()));
    if name.is_empty() {
        return Err(EINVAL);
    }
    let mut parent = route.clone();
    parent.relative = base.into();
    let mut name = name.as_bytes().to_vec();
    name.push(0);
    Ok((lookup(&parent)?, name))
}

pub fn mkdir(route: &FuseRoute, mode: u32) -> Result<(), Errno> {
    // Linux namei checks the existing dentry before calling fuse_mkdir,
    // including a mount root, which has no parent/name inside this session.
    if route.relative.trim_matches('/').is_empty() {
        return Err(crate::errno::EEXIST);
    }
    let (node, name) = parent(route)?;
    let _parent = LookupGuard {
        route: route.clone(),
        node,
        keep: false,
    };
    match request(route, 1, node, &name) {
        Ok(reply) => {
            let existing = u64_at(&reply, 0)?;
            if existing != 0 {
                forget(route, existing, 1)?;
                return Err(crate::errno::EEXIST);
            }
        }
        Err(crate::errno::ENOENT) => {}
        Err(error) => return Err(error),
    }
    let mut data = Vec::new();
    put32(&mut data, mode);
    put32(&mut data, current_umask());
    data.extend(name);
    request(route, 9, node, &data).and_then(|reply| forget(route, u64_at(&reply, 0)?, 1))
}

pub fn unlink(route: &FuseRoute, directory: bool) -> Result<(), Errno> {
    let (node, name) = parent(route)?;
    let _parent = LookupGuard {
        route: route.clone(),
        node,
        keep: false,
    };
    request(route, if directory { 11 } else { 10 }, node, &name).map(|_| ())
}

pub(crate) fn readlink_node(route: &FuseRoute, node: u64) -> Result<Vec<u8>, Errno> {
    request(route, 5, node, &[])
}

pub fn readlink(route: &FuseRoute) -> Result<Vec<u8>, Errno> {
    let node = lookup(route)?;
    let result = request(route, 5, node, &[]);
    let release = forget(route, node, 1);
    match result {
        Ok(bytes) => {
            release?;
            Ok(bytes)
        }
        Err(error) => Err(error),
    }
}

pub fn access(route: &FuseRoute, mask: u32) -> Result<(), Errno> {
    let node = lookup(route)?;
    let mut data = Vec::new();
    put32(&mut data, mask);
    put32(&mut data, 0);
    let result = request(route, 34, node, &data).map(|_| ());
    let release = forget(route, node, 1);
    result.and(release)
}

pub fn rename(old: &FuseRoute, new: &FuseRoute, flags: u32) -> Result<(), Errno> {
    if old.session != new.session {
        return Err(crate::errno::EXDEV);
    }
    let (oldparent, oldname) = parent(old)?;
    let _old = LookupGuard {
        route: old.clone(),
        node: oldparent,
        keep: false,
    };
    let (newparent, newname) = parent(new)?;
    let _new = LookupGuard {
        route: new.clone(),
        node: newparent,
        keep: false,
    };
    let mut data = Vec::new();
    put64(&mut data, newparent);
    if flags != 0 {
        put32(&mut data, flags);
        put32(&mut data, 0);
    }
    data.extend(oldname);
    data.extend(newname);
    request(old, if flags == 0 { 12 } else { 45 }, oldparent, &data).map(|_| ())
}

pub fn set_size(file: &Open, size: u64) -> Result<(), Errno> {
    let mut data = vec![0u8; 88];
    data[0..4].copy_from_slice(&(1u32 << 3 | 1u32 << 6).to_le_bytes());
    data[8..16].copy_from_slice(&file.fh.to_le_bytes());
    data[16..24].copy_from_slice(&size.to_le_bytes());
    request(&file.route, 4, file.node, &data).map(|_| ())
}

pub fn setattr(
    route: &FuseRoute,
    node: Option<u64>,
    fh: Option<u64>,
    mode: Option<u32>,
    uid: Option<u32>,
    gid: Option<u32>,
    size: Option<u64>,
) -> Result<(), Errno> {
    let own_lookup = node.is_none();
    let node = match node {
        Some(node) => node,
        None => lookup(route)?,
    };
    let _lookup = LookupGuard {
        route: route.clone(),
        node,
        keep: !own_lookup,
    };
    let mut data = vec![0u8; 88];
    let mut valid = 0u32;
    if let Some(mode) = mode {
        valid |= 1;
        data[68..72].copy_from_slice(&mode.to_le_bytes());
    }
    if let Some(uid) = uid {
        valid |= 2;
        data[76..80].copy_from_slice(&uid.to_le_bytes());
    }
    if let Some(gid) = gid {
        valid |= 4;
        data[80..84].copy_from_slice(&gid.to_le_bytes());
    }
    if let Some(size) = size {
        valid |= 8;
        data[16..24].copy_from_slice(&size.to_le_bytes());
    }
    if let Some(fh) = fh {
        valid |= 64;
        data[8..16].copy_from_slice(&fh.to_le_bytes());
    }
    data[0..4].copy_from_slice(&valid.to_le_bytes());
    request(route, 4, node, &data).map(|_| ())
}

pub fn statfs(route: &FuseRoute) -> Result<Vec<u8>, Errno> {
    request(route, 17, 1, &[])
}

pub fn symlink(route: &FuseRoute, target: &[u8]) -> Result<(), Errno> {
    if target.contains(&0) {
        return Err(EINVAL);
    }
    let (node, name) = parent(route)?;
    let _parent = LookupGuard {
        route: route.clone(),
        node,
        keep: false,
    };
    let mut data = name;
    data.extend(target);
    data.push(0);
    request(route, 6, node, &data).and_then(|reply| forget(route, u64_at(&reply, 0)?, 1))
}

pub fn xattr(
    route: &FuseRoute,
    node: Option<u64>,
    opcode: u32,
    name: &[u8],
    value: &[u8],
    size: u32,
    flags: u32,
) -> Result<Vec<u8>, Errno> {
    let own_lookup = node.is_none();
    let node = match node {
        Some(node) => node,
        None => lookup(route)?,
    };
    let mut data = Vec::new();
    match opcode {
        21 => {
            put32(&mut data, value.len() as u32);
            put32(&mut data, flags);
            data.extend(name);
            data.push(0);
            data.extend(value);
        }
        22 | 23 => {
            put32(&mut data, size);
            put32(&mut data, 0);
            if opcode == 22 {
                data.extend(name);
                data.push(0);
            }
        }
        24 => {
            data.extend(name);
            data.push(0);
        }
        _ => return Err(EINVAL),
    };
    let result = request(route, opcode, node, &data);
    if own_lookup {
        let release = forget(route, node, 1);
        if result.is_ok() {
            release?;
        }
    }
    result
}

/// An xattr call on a FUSE file: a descriptor's, else the one `path`
/// resolved to.
pub fn xattr_syscall(nr: u64, args: [u64; 6], path: Option<&str>) -> Option<i64> {
    let (route, node) = match path {
        None => {
            let file = get(args[0] as i32)?;
            (file.route.clone(), Some(file.node))
        }
        Some(path) => (crate::vfs::fuse_route(path)?, None),
    };
    let opcode = match nr {
        5..=7 => 21,
        8..=10 => 22,
        11..=13 => 23,
        14..=16 => 24,
        _ => return Some(-(EINVAL as i64)),
    };
    let name = if opcode == 23 {
        Vec::new()
    } else {
        match crate::sys::guest_cstr(args[1]) {
            Ok(bytes) => bytes,
            Err(error) => return Some(-(error as i64)),
        }
    };
    if opcode != 23 && (name.is_empty() || name.len() > 255) {
        return Some(-(crate::errno::ERANGE as i64));
    }
    let (size, buffer) = if opcode == 23 {
        (args[2], args[1])
    } else {
        (args[3], args[2])
    };
    if size > 65536 {
        return Some(-(crate::errno::E2BIG as i64));
    }
    let value = if opcode == 21 && size != 0 {
        user_try!(crate::sys::user_memory::read_exact(buffer, size as usize))
    } else {
        Vec::new()
    };
    match xattr(
        &route,
        node,
        opcode,
        &name,
        &value,
        size as u32,
        args[4] as u32,
    ) {
        Err(error) => Some(-(error as i64)),
        Ok(bytes) => {
            if opcode == 21 || opcode == 24 {
                return Some(0);
            }
            if size == 0 {
                return Some(match u32_at(&bytes, 0) {
                    Ok(size) => size as i64,
                    Err(error) => -(error as i64),
                });
            }
            if bytes.len() > size as usize {
                return Some(-(crate::errno::ERANGE as i64));
            }
            {
                user_try!(unsafe {
                    crate::sys::user_memory::copy_bytes(
                        bytes.as_ptr() as *const u8,
                        buffer as *mut u8,
                        bytes.len(),
                    )
                });
            }
            Some(bytes.len() as i64)
        }
    }
}

pub fn times(
    route: &FuseRoute,
    node: Option<u64>,
    fh: Option<u64>,
    times: &[libc::timespec; 2],
) -> Result<(), Errno> {
    let own_lookup = node.is_none();
    let node = match node {
        Some(node) => node,
        None => lookup(route)?,
    };
    let _lookup = LookupGuard {
        route: route.clone(),
        node,
        keep: !own_lookup,
    };
    let mut data = vec![0u8; 88];
    let mut valid = 0u32;
    for (index, time) in times.iter().enumerate() {
        if time.tv_nsec == libc::UTIME_OMIT {
            continue;
        }
        let (bit, now, sec, nsec) = if index == 0 {
            (16, 128, 32, 56)
        } else {
            (32, 256, 40, 60)
        };
        valid |= bit;
        if time.tv_nsec == libc::UTIME_NOW {
            valid |= now;
        } else {
            data[sec..sec + 8].copy_from_slice(&(time.tv_sec as u64).to_le_bytes());
            data[nsec..nsec + 4].copy_from_slice(&(time.tv_nsec as u32).to_le_bytes());
        }
    }
    if let Some(fh) = fh {
        valid |= 64;
        data[8..16].copy_from_slice(&fh.to_le_bytes());
    }
    data[..4].copy_from_slice(&valid.to_le_bytes());
    request(route, 4, node, &data).map(|_| ())
}

pub fn link(old: &FuseRoute, new: &FuseRoute) -> Result<(), Errno> {
    if old.session != new.session {
        return Err(crate::errno::EXDEV);
    }
    let node = lookup(old)?;
    let _old = LookupGuard {
        route: old.clone(),
        node,
        keep: false,
    };
    let (parent, name) = parent(new)?;
    let _parent = LookupGuard {
        route: new.clone(),
        node: parent,
        keep: false,
    };
    let mut data = Vec::new();
    put64(&mut data, node);
    data.extend(name);
    request(new, 13, parent, &data).and_then(|reply| forget(new, u64_at(&reply, 0)?, 1))
}

pub fn fallocate(file: &Open, offset: u64, length: u64, mode: u32) -> Result<(), Errno> {
    let mut data = Vec::new();
    put64(&mut data, file.fh);
    put64(&mut data, offset);
    put64(&mut data, length);
    put32(&mut data, mode);
    put32(&mut data, 0);
    request(&file.route, 43, file.node, &data).map(|_| ())
}

pub fn ioctl(file: &Open, command: u32, argument: u64) -> Result<i32, Errno> {
    let direction = command >> 30;
    let size = ((command >> 16) & 0x3fff) as usize;
    let (input, output) = (
        if direction & 1 != 0 { size } else { 0 },
        if direction & 2 != 0 { size } else { 0 },
    );
    let mut data = Vec::new();
    put64(&mut data, file.fh);
    put32(&mut data, 0);
    put32(&mut data, command);
    put64(&mut data, argument);
    put32(&mut data, input as u32);
    put32(&mut data, output as u32);
    if input != 0 {
        data.extend(crate::sys::user_memory::read_exact(argument, input)?);
    }
    let reply = request(&file.route, 39, file.node, &data)?;
    if reply.len() < 16 {
        return Err(EIO);
    }
    let flags = u32_at(&reply, 4)?;
    if flags & 4 != 0 {
        return Err(crate::errno::EOPNOTSUPP);
    }
    if u32_at(&reply, 8)? != 0 || u32_at(&reply, 12)? != 0 {
        return Err(EIO);
    }
    if reply.len() - 16 > output {
        return Err(EIO);
    }
    if reply.len() > 16 {
        crate::sys::user_memory::write_exact(argument, &reply[16..])?;
    }
    Ok(u32_at(&reply, 0)? as i32)
}

pub fn mknod(route: &FuseRoute, mode: u32, device: u32) -> Result<(), Errno> {
    let (node, name) = parent(route)?;
    let _parent = LookupGuard {
        route: route.clone(),
        node,
        keep: false,
    };
    let mut data = Vec::new();
    put32(&mut data, mode);
    put32(&mut data, device);
    put32(&mut data, current_umask());
    put32(&mut data, 0);
    data.extend(name);
    request(route, 8, node, &data).and_then(|reply| forget(route, u64_at(&reply, 0)?, 1))
}

pub fn tmpfile(route: FuseRoute, guest: String, flags: u32, mode: u32) -> Result<i32, Errno> {
    let parent = lookup(&route)?;
    let _parent = LookupGuard {
        route: route.clone(),
        node: parent,
        keep: false,
    };
    let mut payload = Vec::new();
    put32(&mut payload, flags);
    put32(&mut payload, mode);
    put32(&mut payload, current_umask());
    put32(&mut payload, 0);
    let reply = request(&route, 51, parent, &payload)?;
    let node = u64_at(&reply, 0)?;
    let fh = u64_at(&reply, 128)?;
    let open_flags = u32_at(&reply, 136)?;
    let mut opened = Open {
        guest,
        route,
        node,
        generation: u64_at(&reply, 8)?,
        fh,
        flags,
        open_flags,
        broker_owned: false,
        directory: false,
        offset: std::sync::Mutex::new(0),
    };
    let identity = crate::sys::cred::current();
    let fd = crate::sys::fuse::open_description(
        &SessionKey::from_transport(opened.route.session.clone()),
        node,
        opened.generation,
        fh,
        flags,
        false,
        &opened.route.relative,
        &opened.guest,
        open_flags,
        &crate::sys::fuse::MountPolicy {
            uid: opened.route.uid,
            gid: opened.route.gid,
            allow_other: opened.route.allow_other,
            default_permissions: opened.route.default_permissions,
            read_only: opened.route.read_only,
        },
        identity.uid[3],
        identity.gid[3],
        crate::sys::process::getpid() as u32,
    )?;
    opened.broker_owned = true;
    let file = std::sync::Arc::new(opened);
    if let Err(error) = crate::sys::fuse_cache::register_file(&file) {
        unsafe {
            libc::close(fd);
        }
        return Err(error);
    }
    FILES.lock().unwrap().insert(fd, file);
    if let Some(slow) = crate::sys::fdtab::SLOW.get(fd as usize) {
        slow.store(1, std::sync::atomic::Ordering::Relaxed);
    }
    if let Err(error) = crate::sys::fdtab::publish_typed_guest(fd) {
        crate::sys::fdtab::on_close(fd);
        unsafe {
            libc::close(fd);
        }
        return Err(error);
    }
    Ok(fd)
}
