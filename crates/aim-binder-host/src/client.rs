//! The guest side: what the syscall layer does for `open`, `ioctl`, `mmap`
//! and poll registration on a binder fd.
//!
//! The guest's binder fd is one end of a Unix socket pair; the daemon holds
//! the other end. It is readable while the daemon reports work (epoll and
//! poll work on it unchanged), and its last close is the file's release.
//! Guest fds are host fds.

use std::cell::RefCell;
#[cfg(test)]
use std::collections::HashMap;

use aim_binder_driver::uapi::*;
use aim_binder_driver::{Device, Errno, MAX_MAPPING, errno};

use crate::mach::{self, Buffer, Msg, Port};
use crate::wire::{self, Ioctl, IoctlReply, Reader, SharedFile, Writer};

mod binder_file;

pub use binder_file::BinderFile;
#[cfg(test)]
use binder_file::gather_transaction;
use binder_file::install;

/// Guest memory, as the calling process sees it.
pub trait UserMemory {
    fn read(&mut self, address: u64, len: usize) -> Result<Vec<u8>, Errno>;
    fn write(&mut self, address: u64, data: &[u8]) -> Result<(), Errno>;
    /// A received file now sits at `fd` (for the caller's fd bookkeeping).
    fn installed(&mut self, _fd: i32) {}
    /// Borrow the incoming send right while installing the actual backing.
    /// Guest adapters allocate temporary descriptors under their private-FD guard.
    fn install_fileport(&mut self, fd: i32, port: Port) -> Result<(), Errno> {
        install(fd, port)
    }
    fn install_typed(&mut self, fd: i32, _class: u32) -> Result<(), Errno> {
        self.installed(fd);
        Ok(())
    }
    fn export_fd(&mut self, fd: i32) -> Result<i32, Errno> {
        Ok(fd)
    }
    fn regular_export(&mut self, _fd: i32) -> Result<Option<crate::regular_file::Export>, Errno> {
        Ok(None)
    }
    /// The receiving ABI must validate/adopt the actual writer open description.
    fn install_regular(
        &mut self,
        _fd: i32,
        _metadata: &wire::RegularMetadata,
        _writer: Option<crate::regular_file::WriterPort>,
    ) -> Result<(), Errno> {
        Err(95)
    }
    fn socket_export(
        &mut self,
        _fd: i32,
    ) -> Result<Option<aim_storage::socket_inode::Receipt>, Errno> {
        Ok(None)
    }
    fn install_socket(
        &mut self,
        _fd: i32,
        _receipt: aim_storage::socket_inode::Receipt,
    ) -> Result<(), Errno> {
        Err(95)
    }
    fn file_class(&mut self, _fd: i32) -> u32 {
        0
    }
    /// Close this authenticated installed/reserved receipt. Guest adapters
    /// withdraw visibility and retain its owner through the actual close.
    fn close_file(&mut self, fd: i32) -> Result<(), Errno> {
        self.closed(fd);
        if unsafe { libc::close(fd) } < 0 {
            Err(std::io::Error::last_os_error()
                .raw_os_error()
                .unwrap_or(EIO))
        } else {
            Ok(())
        }
    }
    /// The driver closed `fd`.
    fn closed(&mut self, _fd: i32) {}
}

/// Linux EIO: the daemon is gone.
const EIO: Errno = 5;

/// Placeholder fds kept per thread for files a read may deliver.
const RESERVED_FDS: usize = 8;
/// Placeholders are dup'ed at or above this number, away from the low fds
/// programs reuse.
const RESERVED_FD_BASE: i32 = 64;

struct ThreadState {
    buf: Buffer,
    request: Vec<u8>,
    reply: Port,
    reserved: Placeholders,
}

/// A thread's state ends with it: its placeholders are numbers of the
/// guest's fd table, which nothing would close otherwise (a process that
/// calls binder from many short-lived threads would keep
/// `RESERVED_FDS` sockets per thread), and its ports.
impl Drop for ThreadState {
    fn drop(&mut self) {
        self.reserved.close();
        if self.reply != 0 {
            mach::destroy_receive(self.reply);
        }
    }
}

/// Placeholder fds for files a read may deliver: duplicates of one
/// unconnected socket, whose identity tells them from a file the guest put
/// at a number it closed behind the pool's back.
#[derive(Default)]
struct Placeholders {
    fds: Vec<i32>,
    socket: Option<(libc::dev_t, libc::ino_t)>,
}

/// `fd`'s device and inode, if it is open.
fn identity(fd: i32) -> Option<(libc::dev_t, libc::ino_t)> {
    // SAFETY: fstat into a local buffer.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    (unsafe { libc::fstat(fd, &mut st) } == 0).then_some((st.st_dev, st.st_ino))
}

/// Discard a peer's idle reservation pool before its pthread disappears
/// from the fork child. The next Binder read replenishes it.
pub fn release_placeholders() {
    THREAD.with(|slot| {
        if let Some(thread) = slot.borrow_mut().as_mut() {
            thread.reserved.close();
        }
    });
}

/// Darwin fork copies the descriptor table but not the Mach port namespace.
/// Do not release names that could already belong to the child.
pub fn after_native_fork() {
    THREAD.with(|slot| {
        if let Some(mut old) = slot.borrow_mut().take() {
            old.reply = 0;
        }
    });
}

impl Placeholders {
    /// Whether `fd` still holds this pool's socket.
    fn holds(&self, fd: i32) -> bool {
        self.socket.is_some() && identity(fd) == self.socket
    }

    /// Top the pool up to `count` placeholders. A placeholder only holds
    /// its number, so it is a socket that was never connected: installing
    /// a file over it (dup2) closes a socket, where closing a vnode such as
    /// /dev/null costs microseconds of host kernel time. New ones are
    /// duplicates of one already held.
    fn refill(&mut self, count: usize) {
        while self.fds.len() < count {
            // A number the guest closed, or reused for a file of its own,
            // holds nothing of ours.
            if let Some(&held) = self.fds.first()
                && !self.holds(held)
            {
                self.fds.remove(0);
                continue;
            }
            // SAFETY: duplicating a placeholder, or a new socket, upward.
            let fd = unsafe {
                match self.fds.first() {
                    Some(&held) => libc::fcntl(held, libc::F_DUPFD_CLOEXEC, RESERVED_FD_BASE),
                    None => {
                        let s = libc::socket(libc::AF_UNIX, libc::SOCK_STREAM, 0);
                        if s < 0 {
                            return;
                        }
                        let fd = libc::fcntl(s, libc::F_DUPFD_CLOEXEC, RESERVED_FD_BASE);
                        libc::close(s);
                        fd
                    }
                }
            };
            if fd < 0 {
                return;
            }
            if self.fds.is_empty() {
                self.socket = identity(fd);
            }
            self.fds.push(fd);
        }
    }

    /// `fd` became a delivered file.
    fn take(&mut self, fd: i32) {
        self.fds.retain(|reserved| *reserved != fd);
    }

    /// Close the placeholders that still hold the pool's socket.
    fn close(&mut self) {
        for fd in self.fds.drain(..) {
            if identity(fd) == self.socket {
                // SAFETY: our placeholder, checked by its identity.
                unsafe { libc::close(fd) };
            }
        }
    }
}

thread_local! {
    static THREAD: RefCell<Option<ThreadState>> = const { RefCell::new(None) };
}

fn with_thread<R>(f: impl FnOnce(&mut ThreadState) -> R) -> Result<R, Errno> {
    THREAD.with(|t| {
        let mut t = t.borrow_mut();
        if t.is_none() {
            let reply = mach::new_port(false).map_err(|_| errno::ENOMEM)?;
            *t = Some(ThreadState {
                buf: Buffer::default(),
                request: Vec::new(),
                reply,
                reserved: Placeholders::default(),
            });
        }
        Ok(f(t.as_mut().unwrap()))
    })
}

/// The calling thread after its process replaced its program in place
/// (execve): its placeholder fds went with the old image (close-on-exec),
/// so discard their bookkeeping.
pub fn forget_thread() {
    THREAD.with(|t| {
        if let Some(t) = t.borrow_mut().as_mut() {
            // Close-on-exec closed them with the old image.
            t.reserved = Placeholders::default();
        }
    });
}

fn call(t: &mut ThreadState, dest: Port, msg: &Msg) -> Result<mach::Received, Errno> {
    match mach::call(&mut t.buf, dest, t.reply, msg) {
        Ok(r) if r.id == wire::REPLY => Ok(r),
        // The daemon is gone (a send-once notification, or a dead port).
        _ => Err(EIO),
    }
}

/// A status word first; Ok with the rest.
fn status(r: &mach::Received) -> Result<Reader<'_>, Errno> {
    let mut rd = Reader::new(&r.data);
    match rd.i32()? {
        0 => Ok(rd),
        e => Err(e),
    }
}

/// The daemon's service, looked up by its bootstrap name.
pub struct Client {
    sockets: std::sync::OnceLock<crate::socket_scm::status::View>,
    service: Port,
}

impl Client {
    pub fn release_service(self) {
        mach::release_send(self.service);
    }
    pub(crate) fn from_service_port(service: Port) -> Self {
        Self {
            service,
            sockets: Default::default(),
        }
    }
    /// A retirement barrier carries no rights. Use a private reply port
    /// so a timeout cannot deliver a late reply to a later Binder call.
    pub fn try_drain_sockets(&self, buf: &mut Buffer) -> Result<bool, Errno> {
        // A mapped page outlives a dead daemon. Check its send right too.
        if self.sockets.get().is_some_and(|view| view.empty()) && mach::live_send(self.service) {
            return Ok(true);
        }
        let request = Msg {
            id: wire::DRAIN_SOCKET_SCM,
            ports: vec![],
            data: vec![],
        };
        let port = mach::new_port(false).map_err(|_| errno::ENOMEM)?;
        let reply = mach::call_bounded(buf, self.service, port, &request, 1000);
        mach::destroy_receive(port);
        let reply = reply.map_err(|_| EIO)?;
        if !reply.ports.is_empty() || reply.id != wire::REPLY {
            for port in reply.ports {
                mach::release_send(port);
            }
            return Err(wire::EPROTO);
        }
        status(&reply)?;
        match reply.data.get(4..) {
            Some([0]) => Ok(false),
            Some([1]) => Ok(true),
            _ => Err(wire::EPROTO),
        }
    }

    pub fn socket_scm_endpoint(&self) -> Result<crate::socket_scm::Endpoint, Errno> {
        let request = Msg {
            id: wire::SOCKET_SCM_CHANNEL,
            ports: vec![],
            data: vec![1],
        };
        let reply = with_thread(|thread| call(thread, self.service, &request))??;
        let result = (|| {
            let mut reader = status(&reply)?;
            let endpoint = crate::socket_scm::Endpoint::decode(&mut reader)?;
            if reader.remaining() != 0 || reply.ports.len() > 1 {
                return Err(wire::EPROTO);
            }
            if let [port] = reply.ports.as_slice()
                && let Some(view) = crate::socket_scm::status::View::map(*port)
            {
                let _ = self.sockets.set(view);
            }
            Ok(endpoint)
        })();
        for port in reply.ports {
            mach::release_send(port);
        }
        result
    }
    /// Return an opaque carrier fileport. The ABI materializes it privately.
    pub fn create_regular_scm(
        &self,
        backing: i32,
        writer: Option<i32>,
        metadata: &wire::RegularMetadata,
    ) -> Result<crate::regular_scm::FilePort, Errno> {
        if metadata.writer != writer.is_some() {
            return Err(wire::EPROTO);
        }
        let backing =
            crate::regular_scm::FilePort::new(mach::fd_to_port(backing).ok_or(errno::EBADF)?);
        let writer = writer
            .map(|fd| {
                mach::fd_to_port(fd)
                    .map(crate::regular_scm::FilePort::new)
                    .ok_or(errno::EBADF)
            })
            .transpose()?;
        let mut data = Writer::default();
        metadata.encode(&mut data);
        let mut ports = vec![(backing.as_port(), mach::COPY_SEND)];
        if let Some(writer) = &writer {
            ports.push((writer.as_port(), mach::COPY_SEND));
        }
        let request = Msg {
            id: wire::CREATE_REGULAR_SCM,
            ports,
            data: data.0,
        };
        let reply = with_thread(|thread| call(thread, self.service, &request))??;
        let result = (|| {
            let mut reader = status(&reply)?;
            if reader.u32()? != crate::regular_scm::CLASS
                || reader.remaining() != 0
                || reply.ports.len() != 1
            {
                return Err(wire::EPROTO);
            }
            Ok(())
        })();
        if let Err(error) = result {
            for port in reply.ports {
                mach::release_send(port);
            }
            return Err(error);
        }
        Ok(crate::regular_scm::FilePort::new(reply.ports[0]))
    }
    pub fn resolve_regular_scm(&self, carrier: i32) -> Result<crate::regular_scm::Resolved, Errno> {
        let carrier =
            crate::regular_scm::FilePort::new(mach::fd_to_port(carrier).ok_or(errno::EBADF)?);
        let request = Msg {
            id: wire::RESOLVE_REGULAR_SCM,
            ports: vec![(carrier.as_port(), mach::COPY_SEND)],
            data: vec![],
        };
        let reply = with_thread(|thread| call(thread, self.service, &request))??;
        let result = (|| {
            let mut reader = status(&reply)?;
            let metadata = wire::RegularMetadata::decode(&mut reader)?;
            if reader.remaining() != 0 || reply.ports.len() != 1 + metadata.writer as usize {
                return Err(wire::EPROTO);
            }
            Ok(metadata)
        })();
        let metadata = match result {
            Ok(metadata) => metadata,
            Err(error) => {
                for port in reply.ports {
                    mach::release_send(port);
                }
                return Err(error);
            }
        };
        Ok(crate::regular_scm::Resolved {
            backing: crate::regular_scm::FilePort::new(reply.ports[0]),
            writer: if metadata.writer {
                Some(crate::regular_file::WriterPort::new(reply.ports[1]))
            } else {
                None
            },
            metadata,
        })
    }
    pub fn drain_regular_scm(&self, identity: &[u8; 36]) -> Result<(), Errno> {
        let request = Msg {
            id: wire::DRAIN_REGULAR_SCM,
            ports: vec![],
            data: identity.to_vec(),
        };
        let reply = with_thread(|thread| call(thread, self.service, &request))??;
        let result = (|| {
            if !reply.ports.is_empty() || status(&reply)?.remaining() != 0 {
                return Err(wire::EPROTO);
            }
            Ok(())
        })();
        for port in reply.ports {
            mach::release_send(port);
        }
        result
    }

    /// Register an owned Linux path carrier with the native daemon. Errors are Linux wire errno.
    pub fn create_path(
        &self,
        fd: i32,
        flags: u32,
        reference: Option<&crate::path_file::PathReference>,
    ) -> Result<std::os::fd::OwnedFd, Errno> {
        use std::os::fd::FromRawFd;
        let port = mach::fd_to_port(fd).ok_or(errno::EBADF)?;
        let mut data = flags.to_le_bytes().to_vec();
        if let Some(reference) = reference {
            data.extend_from_slice(&reference.encode());
        }
        let request = Msg {
            id: wire::CREATE_PATH,
            ports: vec![(port, mach::COPY_SEND)],
            data,
        };
        let result = with_thread(|t| call(t, self.service, &request));
        mach::release_send(port);
        let reply = result??;
        let result = (|| {
            let class = status(&reply)?.u32()?;
            if class != crate::path_file::CLASS || reply.ports.len() != 1 {
                return Err(wire::EPROTO);
            }
            let fd = mach::port_to_fd(reply.ports[0]).ok_or(errno::EBADF)?;
            Ok(unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) })
        })();
        for port in &reply.ports {
            mach::release_send(*port);
        }
        result
    }

    /// Ask the native owner's registry about an actual descriptor capability.
    pub fn file_class(&self, fd: i32) -> Result<u32, Errno> {
        let mut ty = 0i32;
        let mut len = std::mem::size_of::<i32>() as u32;
        // Opaque PTY carriers use real pipe identities; endpoint owners
        // classify them without treating other native files as capabilities.
        if unsafe {
            libc::getsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_TYPE,
                (&mut ty as *mut i32).cast(),
                &mut len,
            )
        } < 0
        {
            return if std::io::Error::last_os_error().raw_os_error() == Some(libc::ENOTSOCK) {
                match aim_storage::pipe_identity::key(fd) {
                    Ok(Some(_)) => self.pipe_file_class(fd),
                    Ok(None) => Ok(0),
                    Err(_) => Err(errno::EBADF),
                }
            } else {
                Err(errno::EBADF)
            };
        }
        let port = mach::fd_to_port(fd).ok_or(errno::EBADF)?;
        let msg = Msg {
            id: wire::FILE_CLASS,
            ports: vec![(port, mach::COPY_SEND)],
            data: Vec::new(),
        };
        let result = with_thread(|t| call(t, self.service, &msg));
        mach::release_send(port);
        let reply = result??;
        status(&reply)?.u32()
    }

    fn pipe_file_class(&self, fd: i32) -> Result<u32, Errno> {
        let port = mach::fd_to_port(fd).ok_or(errno::EBADF)?;
        let msg = Msg {
            id: wire::FILE_CLASS,
            ports: vec![(port, mach::COPY_SEND)],
            data: Vec::new(),
        };
        let result = with_thread(|t| call(t, self.service, &msg));
        mach::release_send(port);
        status(&result??)?.u32()
    }

    pub fn memfd_open(
        &self,
        id: i32,
        fd: Option<i32>,
        data: Vec<u8>,
    ) -> Result<Vec<std::os::fd::OwnedFd>, Errno> {
        use std::os::fd::{FromRawFd, OwnedFd};
        let file = fd
            .map(|fd| {
                mach::fd_to_port(fd)
                    .map(crate::regular_scm::FilePort::new)
                    .ok_or(errno::EBADF)
            })
            .transpose()?;
        let msg = Msg {
            id,
            ports: file
                .iter()
                .map(|f| (f.as_port(), mach::COPY_SEND))
                .collect(),
            data,
        };
        let reply = with_thread(|t| call(t, self.service, &msg))??;
        let rights: Vec<_> = reply
            .ports
            .iter()
            .copied()
            .map(crate::regular_scm::FilePort::new)
            .collect();
        status(&reply)?;
        if reply.data.len() != 4 || rights.len() != if id == wire::MEMFD_RESOLVE { 2 } else { 3 } {
            return Err(wire::EPROTO);
        }
        rights
            .iter()
            .map(|p| {
                mach::port_to_fd(p.as_port())
                    .map(|raw| unsafe { OwnedFd::from_raw_fd(raw) })
                    .ok_or(errno::EBADF)
            })
            .collect()
    }

    pub fn truncate_memfd(&self, fd: i32, len: u64) -> Result<(), Errno> {
        let file = crate::regular_scm::FilePort::new(mach::fd_to_port(fd).ok_or(errno::EBADF)?);
        let msg = Msg {
            id: wire::MEMFD_TRUNCATE,
            ports: vec![(file.as_port(), mach::COPY_SEND)],
            data: len.to_le_bytes().to_vec(),
        };
        let reply = with_thread(|t| call(t, self.service, &msg))??;
        for &port in &reply.ports {
            mach::release_send(port);
        }
        status(&reply)?;
        if reply.data.len() != 4 || !reply.ports.is_empty() {
            return Err(wire::EPROTO);
        }
        Ok(())
    }

    /// Request a shared executable extent. A fileport authenticates the
    /// description independently for every request, including cache hits.
    pub fn memfd_extent(&self, fd: i32, offset: u64) -> Result<(mach::Port, bool), Errno> {
        let file = crate::regular_scm::FilePort::new(mach::fd_to_port(fd).ok_or(errno::EBADF)?);
        let msg = Msg {
            id: wire::MEMFD_EXTENT,
            ports: vec![(file.as_port(), mach::COPY_SEND)],
            data: offset.to_le_bytes().to_vec(),
        };
        let reply = with_thread(|t| call(t, self.service, &msg))??;
        let result = status(&reply);
        if result.is_err() || reply.data.len() != 5 || reply.ports.len() != 1 || reply.data[4] > 1 {
            for &port in &reply.ports {
                mach::release_send(port);
            }
            return Err(result.err().unwrap_or(wire::EPROTO));
        }
        Ok((reply.ports[0], reply.data[4] == 1))
    }

    pub fn connect(name: &str) -> Option<Self> {
        mach::look_up(name).ok().map(|service| Self {
            service,
            sockets: Default::default(),
        })
    }

    /// The files whose pages the daemon's process shares; each entry is a
    /// send right the caller now holds.
    pub fn shared_files(&self) -> Result<Vec<SharedFile>, Errno> {
        let mut out = Vec::new();
        loop {
            let mut w = Writer::default();
            w.u32(out.len() as u32);
            let msg = Msg {
                id: wire::FILES,
                ports: Vec::new(),
                data: w.0,
            };
            let r = with_thread(|t| call(t, self.service, &msg))??;
            let mut rd = status(&r)?;
            let total = rd.u32()? as usize;
            for &entry in &r.ports {
                let (dev, ino, size) = (rd.u64()?, rd.u64()?, rd.u64()?);
                out.push(SharedFile {
                    dev,
                    ino,
                    size,
                    entry,
                });
            }
            if r.ports.is_empty() || out.len() >= total {
                return Ok(out);
            }
        }
    }

    /// Recover the file send right from the guest end of its socket after fork.
    pub fn inherit(&self, fd: i32) -> Result<Port, Errno> {
        let port = mach::fd_to_port(fd).ok_or(errno::EBADF)?;
        let msg = Msg {
            id: wire::INHERIT,
            ports: vec![(port, mach::COPY_SEND)],
            data: Vec::new(),
        };
        let result = with_thread(|t| call(t, self.service, &msg));
        mach::release_send(port);
        let reply = result??;
        status(&reply)?;
        reply.ports.first().copied().ok_or(wire::EPROTO)
    }

    /// `open("/dev/binder")`. Returns the file and the guest fd.
    pub fn open(
        &self,
        device: Device,
        nonblocking: bool,
        cloexec: bool,
        euid: u32,
        security_context: &str,
    ) -> Result<BinderFile, Errno> {
        let mut sv = [0i32; 2];
        // SAFETY: socketpair into a local array.
        if unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_STREAM, 0, sv.as_mut_ptr()) } < 0 {
            return Err(errno::ENOMEM);
        }
        let [guest, daemon] = sv;
        let port = mach::fd_to_port(daemon);
        // SAFETY: the daemon end now travels as a fileport.
        unsafe { libc::close(daemon) };
        // SAFETY: closing our own end on failure.
        let close_guest = || unsafe { libc::close(guest) };
        let Some(port) = port else {
            close_guest();
            return Err(errno::ENOMEM);
        };
        let mut w = Writer::default();
        w.u32(match device {
            Device::Binder => 0,
            Device::HwBinder => 1,
            Device::VndBinder => 2,
        })
        .u32(nonblocking as u32)
        .u32(euid)
        .bytes(security_context.as_bytes());
        let msg = Msg {
            id: wire::OPEN,
            ports: vec![(port, mach::MOVE_SEND)],
            data: w.0,
        };
        let r = with_thread(|t| call(t, self.service, &msg)).and_then(|r| r);
        let file = r.and_then(|r| {
            status(&r)?;
            r.ports.first().copied().ok_or(wire::EPROTO)
        });
        match file {
            Ok(port) => {
                if cloexec {
                    // SAFETY: flagging our own fd.
                    unsafe { libc::fcntl(guest, libc::F_SETFD, libc::FD_CLOEXEC) };
                }
                Ok(BinderFile { port, fd: guest })
            }
            Err(e) => {
                close_guest();
                Err(e)
            }
        }
    }
}

#[cfg(test)]
mod tests;
