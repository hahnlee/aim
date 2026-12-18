//! A kernel endpoint identifies an open description, including while queued
//! in SCM_RIGHTS. Descriptions share the data object but not their offsets.
use crate::{
    mach::{self, Received},
    proxy_file::socket_identity,
    regular_scm::FilePort,
    server::ControlReply,
    wire,
};
use aim_binder_driver::{Errno, errno};
use std::{
    collections::HashMap,
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd},
        unix::net::UnixStream,
    },
    rc::Rc,
};

pub const PAGE: u64 = 16384;

pub const MAGIC: u64 = 0x41494d4d46443031;
#[repr(C)]
pub struct Header {
    pub magic: u64,
    pub id: u64,
    pub uid: u32,
    pub gid: u32,
    pub len: std::sync::atomic::AtomicU64,
    pub mode: std::sync::atomic::AtomicU32,
    pub seals: std::sync::atomic::AtomicU32,
    pub name: [u8; 250],

    pub viewers: [Viewer; 256],
}
#[repr(C)]
pub struct Viewer {
    pub pid: std::sync::atomic::AtomicI32,
    pub base: std::sync::atomic::AtomicU64,
    pub len: std::sync::atomic::AtomicU64,
}
#[repr(C)]
pub struct Position {
    pub offset: std::sync::atomic::AtomicI64,
    pub access: u32,
}
const _: () = assert!(size_of::<Header>() <= PAGE as usize);

fn object(length: u64) -> Result<OwnedFd, Errno> {
    let mut random = 0u64;
    unsafe { libc::arc4random_buf((&raw mut random).cast(), 8) };
    let name = std::ffi::CString::new(format!("/aim-mf-{random:016x}")).unwrap();
    let raw = unsafe {
        libc::shm_open(
            name.as_ptr(),
            libc::O_CREAT | libc::O_EXCL | libc::O_RDWR,
            0o600,
        )
    };
    if raw < 0 {
        return Err(errno::ENOMEM);
    }
    let fd = unsafe { OwnedFd::from_raw_fd(raw) };
    if unsafe { libc::shm_unlink(name.as_ptr()) } < 0
        || unsafe { libc::ftruncate(raw, length as i64) } < 0
    {
        return Err(errno::ENOMEM);
    }
    Ok(fd)
}

pub(super) fn init(fd: &OwnedFd, off: u64, f: impl FnOnce(*mut libc::c_void)) -> Result<(), Errno> {
    let p = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            PAGE as usize,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_SHARED,
            fd.as_raw_fd(),
            off as i64,
        )
    };
    if p == libc::MAP_FAILED {
        return Err(errno::ENOMEM);
    }
    f(p);
    unsafe { libc::munmap(p, PAGE as usize) };
    Ok(())
}

pub(super) struct Inode {
    pub header: OwnedFd,
    pub entries: std::cell::RefCell<HashMap<u64, super::Extent>>,
}
struct Description {
    peer: UnixStream,
    data: Rc<Inode>,
    position: OwnedFd,
    access: u8,
}
#[derive(Default)]
pub(crate) struct Registry {
    opens: HashMap<(u64, u64), Description>,
    outgoing: Vec<FilePort>,
}
impl Registry {
    pub(super) fn lookup(&self, fd: i32) -> Option<(Rc<Inode>, i32)> {
        let id = socket_identity(fd).ok()?;
        let d = self.opens.get(&id)?;
        Some((d.data.clone(), d.access as i32))
    }
    fn port(&mut self, fd: i32) -> Result<(mach::Port, u32), Errno> {
        let port = mach::fd_to_port(fd).ok_or(errno::EBADF)?;
        self.outgoing.push(FilePort::new(port));
        Ok((port, mach::COPY_SEND))
    }
    pub(crate) fn handle(&mut self, req: &Received) -> Result<ControlReply, Errno> {
        self.outgoing.clear();
        let input = if let [p] = req.ports.as_slice() {
            Some(unsafe { OwnedFd::from_raw_fd(mach::port_to_fd(*p).ok_or(errno::EBADF)?) })
        } else if req.ports.is_empty() {
            None
        } else {
            return Err(wire::EPROTO);
        };
        let mut ports = Vec::new();
        let existing = if let Some(fd) = input.as_ref() {
            let id = socket_identity(fd.as_raw_fd()).map_err(|_| errno::EBADF)?;
            let desc = self.opens.get(&id).ok_or(errno::EBADF)?;
            Some((id, desc.data.clone()))
        } else {
            None
        };
        let key = if req.id == wire::MEMFD_RESOLVE {
            if !req.data.is_empty() {
                return Err(wire::EPROTO);
            }
            existing.ok_or(errno::EBADF)?.0
        } else {
            let (data, access) = match (req.id, existing) {
                (wire::MEMFD_CREATE, None) if (10..=259).contains(&req.data.len()) => {
                    let data = object(PAGE)?;
                    init(&data, 0, |p| unsafe {
                        let h = &mut *p.cast::<Header>();
                        h.magic = MAGIC;
                        libc::arc4random_buf((&raw mut h.id).cast(), 8);
                        *h.mode.get_mut() = if req.data[0] != 0 { 0o666 } else { 0o777 };
                        *h.seals.get_mut() = req.data[1] as u32;
                        h.uid = u32::from_le_bytes(req.data[2..6].try_into().unwrap());
                        h.gid = u32::from_le_bytes(req.data[6..10].try_into().unwrap());
                        h.name[..req.data.len() - 10].copy_from_slice(&req.data[10..]);
                    })?;
                    (
                        Rc::new(Inode {
                            header: data,
                            entries: Default::default(),
                        }),
                        2,
                    )
                }
                (wire::MEMFD_REOPEN, Some((_, data)))
                    if req.data.len() == 1 && req.data[0] <= 2 =>
                {
                    (data, req.data[0])
                }
                _ => return Err(wire::EPROTO),
            };
            let position = object(PAGE)?;
            init(&position, 0, |p| unsafe {
                (*p.cast::<Position>()).access = access as u32;
            })?;
            let (token, peer) = UnixStream::pair().map_err(|_| errno::ENOMEM)?;
            let key = socket_identity(token.as_raw_fd()).map_err(|_| errno::EBADF)?;
            ports.push(self.port(token.as_raw_fd())?);
            self.opens.insert(
                key,
                Description {
                    peer,
                    data,
                    position,
                    access,
                },
            );
            key
        };
        let desc = &self.opens[&key];
        let (data, pos) = (desc.data.header.as_raw_fd(), desc.position.as_raw_fd());
        ports.push(self.port(data)?);
        ports.push(self.port(pos)?);
        Ok((ports, Vec::new()))
    }
    pub(crate) fn active(&self) -> bool {
        !self.opens.is_empty()
    }
    pub(crate) fn reap(&mut self) {
        self.opens.retain(|_, d| {
            let mut p = libc::pollfd {
                fd: d.peer.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            unsafe { libc::poll(&mut p, 1, 0) <= 0 || p.revents & libc::POLLHUP == 0 }
        });
    }
    pub(crate) fn sent(&mut self) {
        self.outgoing.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn queued_right_keeps_description_until_last_close() {
        let mut registry = Registry::default();
        let mut req = Received {
            id: wire::MEMFD_CREATE,
            reply: 0,
            local: 0,
            ports: vec![],
            data: vec![0; 10],
            pid: std::process::id() as i32,
        };
        let (ports, _) = registry.handle(&req).unwrap();
        let token = unsafe { OwnedFd::from_raw_fd(mach::port_to_fd(ports[0].0).unwrap()) };
        registry.sent();
        let queued = FilePort::new(mach::fd_to_port(token.as_raw_fd()).unwrap());
        drop(token);
        registry.reap();
        assert!(registry.active());
        req.id = wire::MEMFD_RESOLVE;
        req.ports.push(queued.as_port());
        req.data.clear();
        assert_eq!(registry.handle(&req).unwrap().0.len(), 2);
        registry.sent();
        drop(queued);
        registry.reap();
        assert!(!registry.active());
    }
}
