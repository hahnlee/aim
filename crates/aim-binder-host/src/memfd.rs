//! Daemon-owned executable memfd extents shared by independent clients.
pub mod open;
use crate::{
    mach::{self, Received},
    server::ControlReply,
    wire,
};
use aim_binder_driver::{Errno, errno};
struct Extent {
    writer: crate::regular_scm::FilePort,
    reader: crate::regular_scm::FilePort,
    base: u64,
}
impl Drop for Extent {
    fn drop(&mut self) {
        mach::unmap(self.base, wire::MEMFD_EXTENT_SIZE);
    }
}

pub(crate) fn executable_extent(
    req: &Received,
    registry: &open::Registry,
) -> Result<ControlReply, Errno> {
    use std::os::fd::{FromRawFd, OwnedFd};
    let offset = u64::from_le_bytes(req.data.as_slice().try_into().map_err(|_| wire::EPROTO)?);
    let len = wire::MEMFD_EXTENT_SIZE;
    if req.ports.len() != 1
        || offset > i64::MAX as u64
        || (req.id == wire::MEMFD_EXTENT && (offset % len != 0 || offset > i64::MAX as u64 - len))
    {
        return Err(errno::EINVAL);
    }
    let raw = mach::port_to_fd(req.ports[0]).ok_or(errno::EBADF)?;
    let _owner = unsafe { OwnedFd::from_raw_fd(raw) };
    let (inode, access) = registry.lookup(raw).ok_or(errno::EBADF)?;
    let mut size = 0;
    let mut seals = 0;
    open::init(&inode.header, 0, |p| {
        use std::sync::atomic::Ordering::Acquire;
        let h = unsafe { &*p.cast::<open::Header>() };
        size = h.len.load(Acquire);
        seals = h.seals.load(Acquire);
    })?;
    let mut entries = inode.entries.borrow_mut();
    if req.id == wire::MEMFD_TRUNCATE {
        if access == libc::O_RDONLY || offset > size {
            return Err(errno::EBADF);
        }
        if seals & 2 != 0 {
            return Err(errno::EPERM);
        }
        // Clear every distributed alias, even segments the caller never mapped.
        for (&start, extent) in entries.iter() {
            let from = offset.saturating_sub(start);
            let to = size.saturating_sub(start).min(len);
            if from < to {
                unsafe {
                    std::ptr::write_bytes((extent.base + from) as *mut u8, 0, (to - from) as usize)
                };
            }
        }
        return Ok((vec![], vec![]));
    }
    let writable = access != libc::O_RDONLY && seals & 0x18 == 0;
    if let std::collections::hash_map::Entry::Vacant(slot) = entries.entry(offset) {
        let (port, base) = mach::executable_entry(len).map_err(|_| errno::ENOMEM)?;
        let right = crate::regular_scm::FilePort::new(port);
        let rx = libc::PROT_READ | libc::PROT_EXEC;
        if unsafe { libc::mprotect(base as *mut _, len as usize, rx) } != 0 {
            mach::unmap(base, len);
            return Err(errno::EPERM);
        }
        let reader = mach::share_pages(base, len, rx);
        let Ok(reader) = reader else {
            mach::unmap(base, len);
            return Err(errno::ENOMEM);
        };
        let reader = crate::regular_scm::FilePort::new(reader);
        if unsafe {
            libc::mprotect(
                base as *mut _,
                len as usize,
                libc::PROT_READ | libc::PROT_WRITE,
            )
        } != 0
        {
            mach::unmap(base, len);
            return Err(errno::EPERM);
        }
        slot.insert(Extent {
            writer: right,
            reader,
            base,
        });
    }
    let Extent { writer, reader, .. } = &entries[&offset];
    let port = if writable { writer } else { reader };
    Ok((
        vec![(port.as_port(), mach::COPY_SEND)],
        vec![writable as u8],
    ))
}

/// Map a guest memfd, or a file, in native code. The endpoint's kernel
/// peer identifies the memfd server, guest-init or a standalone runner,
/// even when Binder and SCM_RIGHTS relayed it.
/// The caller owns the resulting mapping and releases it with munmap.
pub fn map_shared(
    fd: std::os::fd::BorrowedFd<'_>,
    length: usize,
    write: bool,
) -> Result<*mut libc::c_void, Errno> {
    use std::os::fd::AsRawFd;
    let raw = fd.as_raw_fd();
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if length == 0 || unsafe { libc::fstat(raw, &mut st) } < 0 {
        return Err(errno::EINVAL);
    }
    if st.st_mode & libc::S_IFMT != libc::S_IFSOCK {
        if st.st_size < 0 || (st.st_size as usize) < length {
            return Err(errno::EINVAL);
        }
        let prot = libc::PROT_READ | if write { libc::PROT_WRITE } else { 0 };
        let p = unsafe { libc::mmap(std::ptr::null_mut(), length, prot, libc::MAP_SHARED, raw, 0) };
        return if p == libc::MAP_FAILED {
            Err(errno::ENOMEM)
        } else {
            Ok(p)
        };
    }
    let mut pid = 0i32;
    let mut n = size_of::<i32>() as libc::socklen_t;
    if unsafe {
        libc::getsockopt(
            raw,
            libc::SOL_LOCAL,
            libc::LOCAL_PEERPID,
            (&raw mut pid).cast(),
            &mut n,
        )
    } != 0
        || pid <= 0
    {
        return Err(errno::EBADF);
    }
    let service = crate::regular_scm::FilePort::new(
        mach::look_up(&format!("dev.aim.guest-init.{pid}.binder"))
            .or_else(|_| mach::look_up(&format!("dev.aim.memfd.{pid}")))
            .map_err(|_| errno::EBADF)?,
    );
    let client = crate::client::Client::from_service_port(service.as_port());
    let fds = client.memfd_open(wire::MEMFD_RESOLVE, Some(raw), vec![])?;
    let mut access = 0;
    open::init(&fds[1], 0, |p| {
        access = unsafe { &*p.cast::<open::Position>() }.access
    })?;
    if access == 1 || write && access != 2 {
        return Err(errno::EBADF);
    }
    let mut size = 0;
    open::init(&fds[0], 0, |p| {
        size = unsafe { &*p.cast::<open::Header>() }
            .len
            .load(std::sync::atomic::Ordering::Acquire)
    })?;
    if size < length as u64 {
        return Err(errno::EINVAL);
    }
    let p = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            length,
            libc::PROT_NONE,
            libc::MAP_PRIVATE | libc::MAP_ANON,
            -1,
            0,
        )
    };
    if p == libc::MAP_FAILED {
        return Err(errno::ENOMEM);
    }
    let result = (|| {
        let mut off = 0;
        while off < length as u64 {
            let (port, writable) = client.memfd_extent(raw, off)?;
            let _right = crate::regular_scm::FilePort::new(port);
            if write && !writable {
                return Err(errno::EPERM);
            }
            let len = wire::MEMFD_EXTENT_SIZE.min(length as u64 - off);
            mach::map_buffer(port, p as u64 + off, len, write).map_err(|_| errno::ENOMEM)?;
            off += len;
        }
        Ok(p)
    })();
    if result.is_err() {
        mach::unmap(p as u64, length as u64);
    }
    result
}

#[cfg(test)]
#[test]
fn renderer_and_display_share_multiple_extents() {
    use std::os::fd::AsFd;
    let name = format!("dev.aim.guest-init.{}.binder", std::process::id());
    let _server = crate::server::Server::start(&name).unwrap();
    let client = crate::client::Client::connect(&name).unwrap();
    let fds = client
        .memfd_open(wire::MEMFD_CREATE, None, vec![0; 10])
        .unwrap();
    let len = wire::MEMFD_EXTENT_SIZE + open::PAGE;
    open::init(&fds[1], 0, |p| {
        unsafe { &*p.cast::<open::Header>() }
            .len
            .store(len, std::sync::atomic::Ordering::Release)
    })
    .unwrap();
    let fd = fds[0].as_fd();
    assert!(map_shared(fd, (len + 1) as usize, true).is_err());
    let rw = map_shared(fd, len as usize, true).unwrap();
    let ro = map_shared(fd, len as usize, false).unwrap();
    drop(fds);
    for i in [0, len as usize - 1] {
        unsafe {
            rw.cast::<u8>().add(i).write(42);
            assert_eq!(ro.cast::<u8>().add(i).read(), 42);
        }
    }
    mach::unmap(rw as u64, len);
    mach::unmap(ro as u64, len);
}

/// A standalone runner has no Binder devices. Serve only the memfd
/// protocol until the launcher and every transferable endpoint are gone.
pub fn serve_standalone() -> Result<(), i32> {
    let port = mach::check_in(&format!("dev.aim.memfd.{}", std::process::id()))?;
    let mut registry = open::Registry::default();
    let mut buf = mach::Buffer::default();
    let mut last = std::time::Instant::now();
    loop {
        if last.elapsed().as_millis() >= 250 {
            registry.reap();
            if !registry.active() && unsafe { libc::getppid() } == 1 {
                return Ok(());
            }
            last = std::time::Instant::now();
        }
        let req = match mach::receive_control(&mut buf, port, None, 250) {
            Ok(req) => req,
            Err(0x10004003) => continue,
            Err(e) => return Err(e),
        };
        let result = match req.id {
            wire::MEMFD_EXTENT | wire::MEMFD_TRUNCATE => executable_extent(&req, &registry),
            wire::MEMFD_CREATE | wire::MEMFD_REOPEN | wire::MEMFD_RESOLVE => registry.handle(&req),
            _ => Err(wire::EPROTO),
        };
        for p in req.ports {
            mach::release_send(p);
        }
        let (status, ports, extra) = match result {
            Ok((ports, extra)) => (0, ports, extra),
            Err(e) => (e, vec![], vec![]),
        };
        let mut data = status.to_le_bytes().to_vec();
        data.extend(extra);
        mach::reply(
            &mut buf,
            req.reply,
            &mach::Msg {
                id: wire::REPLY,
                ports,
                data,
            },
        );
        registry.sent();
    }
}
