//! The daemon side: one [`Driver`] for every guest process of a profile.
//!
//! - The **service port** (a bootstrap name) takes `OPEN`. Each open file
//!   gets a **file port** (`MMAP`, `POLL`) and a readiness socket
//!   whose other end is the guest's binder fd.
//! - The service port also answers `FILES`: the files whose pages this
//!   process shares as memory objects ([`Server::share_file`]).
//! - All threads of an open file share its Mach port. A
//!   small pool of daemon threads receives on the set of all file ports
//!   and runs the ioctls; none blocks in the driver ([`Worker`]).
//! - **Release** is the last close of the guest's binder fd, which includes
//!   process death: the daemon's end of the readiness socket reads EOF.

use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock, RwLock};

use aim_binder_driver::{
    Credentials, Device, Driver, Errno, File, GuestProcess, ProcHandle, ReceiveMemory, Tid, errno,
};

use crate::mach::{self, Buffer, Msg, Port, Received};
use crate::wire::{self, Ioctl, IoctlReply, Reader, SharedFile, Writer};

mod retained;
mod worker;

#[cfg(test)]
use retained::regular_file_from_fd;
pub use retained::{RetainedFd, file_class, file_fd};
use worker::Worker;
#[cfg(test)]
use worker::{Call, Gathered};

/// A fileport as the driver's opaque `File`.
struct FilePort(
    Port,
    u32,
    Option<RegularPorts>,
    Option<aim_storage::socket_inode::Receipt>,
);
struct RegularPorts {
    metadata: wire::RegularMetadata,
    writer: Option<Port>,
}
impl Drop for RegularPorts {
    fn drop(&mut self) {
        if let Some(port) = self.writer {
            mach::release_send(port);
        }
    }
}

impl Drop for FilePort {
    fn drop(&mut self) {
        mach::release_send(self.0);
    }
}

/// Retain a host file descriptor as a Binder file without taking the caller's
/// fd. The returned fileport keeps the file alive while it crosses Binder.
pub fn file_from_fd(fd: std::os::fd::BorrowedFd<'_>) -> Option<File> {
    use std::os::fd::AsRawFd;
    let class = registered_descriptor_class(fd.as_raw_fd()).ok()?;
    if class == crate::socket_scm::CLASS {
        let (backing, receipt) = crate::socket_scm::binder_from_carrier(fd).ok()?;
        return mach::fd_to_port(backing.as_raw_fd())
            .map(|port| Arc::new(FilePort(port, class, None, Some(receipt))) as File);
    }
    mach::fd_to_port(fd.as_raw_fd()).map(|port| Arc::new(FilePort(port, class, None, None)) as File)
}

fn path_creation_errno(error: std::io::Error) -> Errno {
    match error.raw_os_error() {
        Some(libc::EPROTO) => wire::EPROTO,
        Some(libc::EAGAIN) => 11,
        Some(libc::ENOTSOCK) => 88,
        Some(libc::ECONNRESET) => 104,
        Some(libc::ESTALE) => 116,
        Some(value)
            if matches!(
                value,
                libc::EPERM
                    | libc::ENOENT
                    | libc::EINTR
                    | libc::EIO
                    | libc::EBADF
                    | libc::ENOMEM
                    | libc::EACCES
                    | libc::EINVAL
                    | libc::ENFILE
                    | libc::EMFILE
                    | libc::EPIPE
            ) =>
        {
            value
        }
        _ => 5,
    }
}

fn create_path_fileport(
    port: Port,
    flags: u32,
    reference: &[u8],
) -> Result<(Vec<(Port, u32)>, Vec<u8>), Errno> {
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    let fd = mach::port_to_fd(port).ok_or(errno::EBADF)?;
    let backing = unsafe { OwnedFd::from_raw_fd(fd) };
    let reference = (!reference.is_empty())
        .then(|| crate::path_file::PathReference::decode(reference))
        .transpose()
        .map_err(path_creation_errno)?;
    let capability = crate::path_file::create_reference(backing, flags, reference)
        .map_err(path_creation_errno)?;
    let port = mach::fd_to_port(capability.carrier.as_raw_fd()).ok_or(errno::EBADF)?;
    let mut out = Writer::default();
    out.u32(crate::path_file::CLASS);
    Ok((vec![(port, mach::MOVE_SEND)], out.0))
}

fn scm_control(req: &mach::Received) -> Result<crate::regular_scm::ReplyGuard, Errno> {
    use std::os::fd::{AsFd, FromRawFd, OwnedFd};
    let convert = |port| {
        mach::port_to_fd(port)
            .map(|fd| unsafe { OwnedFd::from_raw_fd(fd) })
            .ok_or(errno::EBADF)
    };
    match req.id {
        wire::CREATE_REGULAR_SCM => {
            let mut reader = Reader::new(&req.data);
            let metadata = wire::RegularMetadata::decode(&mut reader)?;
            if reader.remaining() != 0 || req.ports.len() != 1 + metadata.writer as usize {
                return Err(wire::EPROTO);
            }
            let backing = convert(req.ports[0])?;
            let writer = if metadata.writer {
                Some(convert(req.ports[1])?)
            } else {
                None
            };
            crate::regular_scm::create(backing, writer, metadata).map_err(path_creation_errno)
        }
        wire::RESOLVE_REGULAR_SCM => {
            if req.ports.len() != 1 || !req.data.is_empty() {
                return Err(wire::EPROTO);
            }
            let carrier = convert(req.ports[0])?;
            crate::regular_scm::resolve(carrier.as_fd()).map_err(path_creation_errno)
        }
        _ => Err(wire::EPROTO),
    }
}

fn serve_regular_control(req: &mach::Received, buffer: &mut Buffer) {
    let mut guard = None;
    let result = if req.id == wire::DRAIN_REGULAR_SCM {
        if !req.ports.is_empty() || req.data.len() != 36 {
            Err(wire::EPROTO)
        } else {
            crate::regular_scm::drain(req.data[..].try_into().unwrap())
                .map(|_| (Vec::new(), Vec::new()))
                .map_err(path_creation_errno)
        }
    } else {
        scm_control(req).map(|reply| {
            let ports = reply.ports();
            let data = reply.data().to_vec();
            guard = Some(reply);
            (ports, data)
        })
    };
    for port in &req.ports {
        mach::release_send(*port);
    }
    let mut data = Writer::default();
    let (ports, extra) = match result {
        Ok(result) => {
            data.i32(0);
            result
        }
        Err(error) => {
            data.i32(error);
            (vec![], vec![])
        }
    };
    data.0.extend_from_slice(&extra);
    let message = Msg {
        id: wire::REPLY,
        ports,
        data: data.0,
    };
    if let Err(error) = mach::reply_bounded(buffer, req.reply, &message, 1000) {
        mach::release_send(req.reply);
        eprintln!("regular SCM reply failed: Mach {error}");
    }
    drop(guard);
}

pub(crate) fn socket_scm_errno(error: std::io::Error) -> i32 {
    path_creation_errno(error)
}
pub(crate) fn socket_scm_darwin_errno(errno: i32) -> i32 {
    match errno {
        71 => libc::EPROTO,
        11 => libc::EAGAIN,
        88 => libc::ENOTSOCK,
        104 => libc::ECONNRESET,
        other => other,
    }
}
pub(crate) fn registered_descriptor_class(fd: i32) -> std::io::Result<u32> {
    let path = crate::path_file::registered_class_result(fd)?;
    if path != 0 {
        return Ok(path);
    }
    let regular = crate::regular_scm::registered_class(fd)?;
    if regular != 0 {
        return Ok(regular);
    }
    let socket = crate::socket_scm::registered_class(fd)?;
    if socket != 0 {
        return Ok(socket);
    }
    crate::pty_file::registered_class(fd)
}

/// A receive buffer: shared memory mapped read-write here and read-only in
/// the guest.
struct SharedReceive {
    addr: u64,
    len: usize,
}

impl ReceiveMemory for SharedReceive {
    fn write(&self, offset: usize, data: &[u8]) {
        assert!(
            offset
                .checked_add(data.len())
                .is_some_and(|e| e <= self.len)
        );
        // SAFETY: bounds checked; the mapping lives as long as `self`.
        unsafe {
            std::ptr::copy_nonoverlapping(
                data.as_ptr(),
                (self.addr as *mut u8).add(offset),
                data.len(),
            )
        };
    }
}

impl Drop for SharedReceive {
    fn drop(&mut self) {
        mach::unmap(self.addr, self.len as u64);
    }
}

/// Level-triggered readiness of a binder fd: one byte in the socket while a
/// read by the polling thread would find work (`binder_poll`).
struct Readiness {
    socket: i32,
    ready: bool,
    poll_tid: Tid,
}

impl Readiness {
    fn raise(&mut self) {
        if !self.ready {
            self.ready = true;
            // SAFETY: writing one byte to our end of the socket.
            unsafe { libc::write(self.socket, [1u8].as_ptr().cast(), 1) };
        }
    }

    /// Returns the number of bytes the guest must drain.
    fn set(&mut self, ready: bool) -> u32 {
        if ready {
            self.raise();
            0
        } else if std::mem::take(&mut self.ready) {
            1
        } else {
            0
        }
    }
}

struct OpenFile {
    handle: ProcHandle,
    socket_identity: (u64, u64),
    socket: i32,
    readiness: OnceLock<Mutex<Readiness>>,
}

impl OpenFile {
    // Install the notifier before sampling the queue. Work arriving during
    // registration is visible to the initial poll even before publication.
    fn poll(self: &Arc<Self>, driver: &Driver, tid: Tid) -> u32 {
        let readiness = self.readiness.get_or_init(|| {
            let weak = Arc::downgrade(self);
            driver.set_notifier(
                self.handle,
                Arc::new(move |_| {
                    if let Some(file) = weak.upgrade()
                        && let Some(r) = file.readiness.get()
                    {
                        r.lock().unwrap().raise();
                    }
                }),
            );
            Mutex::new(Readiness {
                socket: self.socket,
                ready: false,
                poll_tid: tid,
            })
        });
        let mut r = readiness.lock().unwrap();
        r.poll_tid = tid;
        r.set(driver.poll(self.handle, tid).unwrap_or(true))
    }

    fn refresh(&self, driver: &Driver) -> u32 {
        let Some(readiness) = self.readiness.get() else {
            return 0;
        };
        let mut r = readiness.lock().unwrap();
        let ready = driver.poll(self.handle, r.poll_tid).unwrap_or(true);
        r.set(ready)
    }
}

/// Ports to send back, and payload after the status word.
pub(crate) type ControlReply = (Vec<(Port, u32)>, Vec<u8>);

fn control_message(result: Result<ControlReply, Errno>) -> Msg {
    let mut w = Writer::default();
    let (ports, extra) = match result {
        Ok(r) => {
            w.i32(0);
            r
        }
        Err(e) => {
            w.i32(e);
            (Vec::new(), Vec::new())
        }
    };
    w.0.extend_from_slice(&extra);
    Msg {
        id: wire::REPLY,
        ports,
        data: w.0,
    }
}

pub struct Server {
    socket_service: crate::socket_scm::Service,
    driver: Arc<Driver>,
    service: Port,
    set: Port,
    kq: i32,
    shared: Mutex<Vec<SharedFile>>,
    pool: Arc<Pool>,
}

/// The file ports, served by the workers.
struct Pool {
    driver: Arc<Driver>,
    /// The port set of every file port.
    set: Port,
    files: RwLock<HashMap<Port, Arc<OpenFile>>>,
}

impl Pool {
    fn file_request(
        &self,
        file: &Arc<OpenFile>,
        id: i32,
        data: &[u8],
    ) -> Result<ControlReply, Errno> {
        let mut r = Reader::new(data);
        match id {
            wire::FLUSH => {
                if !data.is_empty() {
                    return Err(wire::EPROTO);
                }
                self.driver.flush(file.handle)?;
                Ok((Vec::new(), Vec::new()))
            }
            wire::MMAP => {
                let (vm_start, len) = (r.u64()?, r.u64()?);
                let len = len.min(aim_binder_driver::MAX_MAPPING as u64);
                let (entry, addr) = mach::new_shared_memory(len).map_err(|_| errno::ENOMEM)?;
                // Fault in the first receive page before the driver publishes
                // the buffer. First delivery holds the global Binder lock.
                if len != 0 {
                    // SAFETY: this fresh, writable mapping is still private.
                    unsafe { (addr as *mut u8).write_volatile(0) };
                }
                let memory = Arc::new(SharedReceive {
                    addr,
                    len: len as usize,
                });
                match self
                    .driver
                    .mmap(file.handle, vm_start, len as usize, false, memory)
                {
                    Ok(()) => Ok((vec![(entry, mach::MOVE_SEND)], Vec::new())),
                    Err(e) => {
                        mach::release_send(entry);
                        Err(e)
                    }
                }
            }
            wire::INTERRUPT => {
                self.driver.interrupt(file.handle, r.i32()?);
                Ok((Vec::new(), Vec::new()))
            }
            wire::POLL => {
                let tid = r.i32()?;
                let mut w = Writer::default();
                w.u32(file.poll(&self.driver, tid));
                Ok((Vec::new(), w.0))
            }
            _ => Err(errno::EINVAL),
        }
    }
}

impl Server {
    /// Check in `name` and start serving on background threads.
    pub fn start(name: &str) -> Result<Arc<Self>, String> {
        let service =
            mach::check_in(name).map_err(|kr| format!("bootstrap_check_in {name}: {kr:#x}"))?;
        let set = mach::new_port_set().map_err(|kr| format!("port set: {kr:#x}"))?;
        mach::move_member(service, set).map_err(|kr| format!("port set: {kr:#x}"))?;
        let driver = Driver::new();
        let pool = Arc::new(Pool {
            driver: driver.clone(),
            set: mach::new_port_set().map_err(|kr| format!("port set: {kr:#x}"))?,
            files: RwLock::new(HashMap::new()),
        });
        // SAFETY: plain kqueue.
        let kq = unsafe { libc::kqueue() };
        if kq < 0 {
            return Err("kqueue failed".into());
        }
        let server = Arc::new(Self {
            socket_service: crate::socket_scm::Service::start()
                .map_err(|error| format!("socket SCM listener: {error}"))?,
            driver,
            service,
            set,
            kq,
            shared: Mutex::new(Vec::new()),
            pool: pool.clone(),
        });
        for _ in 0..std::thread::available_parallelism().map_or(4, |n| n.get()) {
            let worker = Worker(pool.clone());
            std::thread::Builder::new()
                .name("binder-worker".into())
                .spawn(move || worker.run())
                .map_err(|e| e.to_string())?;
        }
        let s = server.clone();
        std::thread::Builder::new()
            .name("binder-control".into())
            .spawn(move || s.control_loop())
            .map_err(|e| e.to_string())?;
        let s = server.clone();
        std::thread::Builder::new()
            .name("binder-release".into())
            .spawn(move || s.release_loop())
            .map_err(|e| e.to_string())?;
        Ok(server)
    }

    fn control_loop(self: Arc<Self>) {
        let mut buf = Buffer::default();
        let mut last_reap = std::time::Instant::now();
        let mut descriptions = crate::memfd::open::Registry::default();
        let mut drain: Option<(Port, Msg)> = None;
        loop {
            if descriptions.active() && last_reap.elapsed().as_secs() >= 1 {
                descriptions.reap();
                last_reap = std::time::Instant::now();
            }
            let reply = drain.take();
            let Ok(req) = mach::receive_control(
                &mut buf,
                self.set,
                reply.as_ref().map(|(to, msg)| (*to, msg)),
                if descriptions.active() { 1000 } else { 0 },
            ) else {
                continue;
            };
            if req.local == self.service
                && matches!(
                    req.id,
                    wire::CREATE_REGULAR_SCM | wire::RESOLVE_REGULAR_SCM | wire::DRAIN_REGULAR_SCM
                )
            {
                serve_regular_control(&req, &mut buf);
                continue;
            }
            let result = if req.local == self.service && req.id == wire::DRAIN_SOCKET_SCM {
                if !req.ports.is_empty() || !req.data.is_empty() {
                    Err(wire::EPROTO)
                } else {
                    crate::socket_scm::try_drain()
                        .map(|done| (Vec::new(), vec![u8::from(done)]))
                        .map_err(socket_scm_errno)
                }
            } else if req.local == self.service && req.id == wire::SOCKET_SCM_CHANNEL {
                if !req.ports.is_empty() || !matches!(req.data.as_slice(), [] | [1]) {
                    Err(wire::EPROTO)
                } else {
                    let ports = if req.data.is_empty() {
                        Vec::new()
                    } else {
                        crate::socket_scm::status::rights()
                    };
                    Ok((ports, self.socket_service.endpoint().encode()))
                }
            } else if req.local == self.service && req.id == wire::CREATE_PATH {
                if req.ports.len() != 1 || req.data.len() < 4 {
                    Err(wire::EPROTO)
                } else {
                    create_path_fileport(
                        req.ports[0],
                        u32::from_le_bytes(req.data[..4].try_into().unwrap()),
                        &req.data[4..],
                    )
                }
            } else if req.local == self.service && req.id == wire::FILE_CLASS {
                if req.ports.len() != 1 || !req.data.is_empty() {
                    Err(wire::EPROTO)
                } else if let Some(fd) = mach::port_to_fd(req.ports[0]) {
                    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
                    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
                    let mut out = Writer::default();
                    match registered_descriptor_class(fd.as_raw_fd()) {
                        Ok(class) => {
                            out.u32(class);
                            Ok((Vec::new(), out.0))
                        }
                        Err(_) => Err(5),
                    }
                } else {
                    Err(errno::EBADF)
                }
            } else if req.local == self.service && req.id == wire::INHERIT {
                self.inherit(&req)
            } else if req.local == self.service
                && matches!(req.id, wire::MEMFD_EXTENT | wire::MEMFD_TRUNCATE)
            {
                crate::memfd::executable_extent(&req, &descriptions)
            } else if req.local == self.service
                && matches!(
                    req.id,
                    wire::MEMFD_CREATE | wire::MEMFD_REOPEN | wire::MEMFD_RESOLVE
                )
            {
                descriptions.handle(&req)
            } else if req.local == self.service && req.id == wire::FILES {
                self.shared_files(&req)
            } else {
                self.open(&req)
            };
            for p in &req.ports {
                mach::release_send(*p);
            }
            let msg = control_message(result);
            if req.local == self.service && req.id == wire::DRAIN_SOCKET_SCM {
                // No file rights or registry guards survive this reply.
                drain = Some((req.reply, msg));
            } else {
                mach::reply(&mut buf, req.reply, &msg);
                descriptions.sent();
            }
        }
    }

    /// The driver every guest process of this server opens.
    pub fn driver(&self) -> &Arc<Driver> {
        &self.driver
    }

    /// Share the pages of the file `file.dev`/`file.ino` with every guest:
    /// `file.entry` is a read-only memory entry of this process's shared
    /// mapping of it ([`mach::share_read_only`]), which the server keeps.
    pub fn share_file(&self, file: SharedFile) {
        self.shared.lock().unwrap().push(file);
    }

    fn shared_files(&self, req: &Received) -> Result<ControlReply, Errno> {
        let first = Reader::new(&req.data).u32()? as usize;
        let shared = self.shared.lock().unwrap();
        let mut w = Writer::default();
        w.u32(shared.len() as u32);
        let mut ports = Vec::new();
        for f in shared.iter().skip(first).take(mach::MAX_PORTS) {
            w.u64(f.dev).u64(f.ino).u64(f.size);
            ports.push((f.entry, mach::COPY_SEND));
        }
        Ok((ports, w.0))
    }

    fn inherit(&self, req: &Received) -> Result<ControlReply, Errno> {
        use crate::carrier::socket_identity;
        use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
        if req.ports.len() != 1 || !req.data.is_empty() {
            return Err(wire::EPROTO);
        }
        let fd = mach::port_to_fd(req.ports[0]).ok_or(errno::EBADF)?;
        // SAFETY: port_to_fd hands us a fresh descriptor.
        let guest = unsafe { OwnedFd::from_raw_fd(fd) };
        let (local, peer) = socket_identity(guest.as_raw_fd()).map_err(|_| errno::EBADF)?;
        if local == 0 || peer == 0 {
            return Err(errno::EBADF);
        }
        // The registry pins each daemon endpoint against final close.
        for (&port, file) in self.pool.files.read().unwrap().iter() {
            if file.socket_identity == (peer, local) {
                return Ok((vec![(port, mach::MAKE_SEND)], Vec::new()));
            }
        }
        Err(errno::EBADF)
    }

    fn open(&self, req: &Received) -> Result<ControlReply, Errno> {
        let parse = || -> Result<(Device, bool, u32, Option<String>), Errno> {
            let mut r = Reader::new(&req.data);
            let device = match r.u32()? {
                0 => Device::Binder,
                1 => Device::HwBinder,
                2 => Device::VndBinder,
                _ => return Err(errno::EINVAL),
            };
            let nonblocking = r.u32()? != 0;
            let euid = r.u32()?;
            let ctx = r.bytes()?;
            let ctx = (!ctx.is_empty()).then(|| String::from_utf8_lossy(ctx).into_owned());
            Ok((device, nonblocking, euid, ctx))
        };
        let (device, nonblocking, euid, security_context) = parse()?;
        let socket = req
            .ports
            .first()
            .and_then(|p| mach::port_to_fd(*p))
            .ok_or(errno::EBADF)?;
        let socket_identity = crate::carrier::socket_identity(socket).map_err(|_| {
            // SAFETY: the new socket has not entered the registry yet.
            unsafe { libc::close(socket) };
            errno::EBADF
        })?;
        let Ok(port) = mach::new_port(false) else {
            // SAFETY: closing the fd we just made.
            unsafe { libc::close(socket) };
            return Err(errno::ENOMEM);
        };
        if mach::move_member(port, self.pool.set).is_err() {
            mach::destroy_receive(port);
            // SAFETY: this request still owns the socket.
            unsafe { libc::close(socket) };
            return Err(errno::ENOMEM);
        }
        let creds = Credentials {
            pid: req.pid,
            euid,
            security_context,
        };
        let handle = self.driver.open(device, creds);
        self.driver.set_nonblocking(handle, nonblocking);
        let file = Arc::new(OpenFile {
            handle,
            socket_identity,
            socket,
            readiness: OnceLock::new(),
        });
        self.pool.files.write().unwrap().insert(port, file);
        let ev = libc::kevent {
            ident: socket as usize,
            filter: libc::EVFILT_READ,
            flags: libc::EV_ADD,
            fflags: 0,
            data: 0,
            udata: port as usize as *mut _,
        };
        // SAFETY: registering our socket with our kqueue.
        unsafe { libc::kevent(self.kq, &ev, 1, std::ptr::null_mut(), 0, std::ptr::null()) };
        Ok((vec![(port, mach::MAKE_SEND)], Vec::new()))
    }

    /// Release files whose guest side is closed.
    fn release_loop(self: Arc<Self>) {
        loop {
            // SAFETY: an event buffer on our stack.
            let mut ev: libc::kevent = unsafe { std::mem::zeroed() };
            let n =
                unsafe { libc::kevent(self.kq, std::ptr::null(), 0, &mut ev, 1, std::ptr::null()) };
            if n != 1 {
                continue;
            }
            let fd = ev.ident as i32;
            let mut sink = [0u8; 64];
            // SAFETY: draining our end of the socket (the guest never
            // writes to it; this only notices EOF).
            let got = unsafe { libc::read(fd, sink.as_mut_ptr().cast(), sink.len()) };
            if ev.flags & libc::EV_EOF == 0 && got != 0 {
                continue;
            }
            let port = ev.udata as usize as Port;
            let Some(file) = self.pool.files.write().unwrap().remove(&port) else {
                continue;
            };
            self.driver.release(file.handle);
            mach::destroy_receive(port);
            // SAFETY: closing our end; kqueue drops the registration.
            unsafe { libc::close(fd) };
        }
    }
}

fn valid_exported_files<S>(io: &Ioctl<S>, ports: &[Port]) -> bool {
    if io.validate().is_err() {
        return false;
    }
    let count = io.fds.len()
        + io.regular
            .iter()
            .flatten()
            .filter(|metadata| metadata.writer)
            .count();
    if count != ports.len() {
        return false;
    }
    let mut ports = ports.iter().copied();
    io.file_classes
        .iter()
        .zip(&io.regular)
        .zip(&io.sockets)
        .all(|((class, regular), socket)| {
            use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};
            let Some(backing) = ports.next().and_then(mach::port_to_fd) else {
                return false;
            };
            let backing = unsafe { OwnedFd::from_raw_fd(backing) };
            if let Some(metadata) = regular {
                let writer = if metadata.writer {
                    let Some(fd) = ports.next().and_then(mach::port_to_fd) else {
                        return false;
                    };
                    Some(unsafe { OwnedFd::from_raw_fd(fd) })
                } else {
                    None
                };
                *class == crate::regular_file::CLASS
                    && crate::regular_file::validate(
                        backing.as_fd(),
                        writer.as_ref().map(AsFd::as_fd),
                        metadata,
                    )
                    .is_ok()
            } else if let Some(receipt) = socket {
                *class == crate::socket_scm::CLASS
                    && crate::socket_scm::validate_binder_backing(backing.as_fd(), *receipt).is_ok()
            } else {
                registered_descriptor_class(backing.as_raw_fd())
                    .is_ok_and(|actual| actual == *class)
            }
        })
}

#[test]
fn parked_reads_retain_only_unconsumed_requests() {
    use aim_binder_driver::uapi::WriteRead;
    let mut message = Ioctl {
        segments: vec![(0x1000, vec![1, 2, 3, 4]), (0x2000, vec![5, 6])],
        ..Default::default()
    }
    .encode();
    let park = |consumed| {
        let io = Ioctl::decode_segments(&message).unwrap();
        let guest = Gathered {
            segments: io.segments,
            ..Default::default()
        };
        assert!(
            guest
                .segments
                .iter()
                .all(|(_, bytes)| matches!(bytes, Cow::Borrowed(_)))
        );
        guest.into_parked(
            &WriteRead {
                write_size: 4,
                write_consumed: consumed,
                ..Default::default()
            }
            .encode(),
        )
    };
    assert!(park(4).segments.is_empty());
    let mut pending = park(2);
    message.fill(0);
    let mut bytes = [0; 2];
    pending.copy_from_user(0x1002, &mut bytes).unwrap();
    assert_eq!(bytes, [3, 4]);
    pending.copy_from_user(0x2000, &mut bytes).unwrap();
    assert_eq!(bytes, [5, 6]);
}

#[cfg(test)]
mod path_carrier_tests;

#[cfg(test)]
mod ioctl_only_tests {
    use super::*;
    use std::{
        io::{Read, Write},
        os::fd::AsFd,
    };
    #[test]
    fn ioctl_only_regular_transport_preserves_metadata_and_denies_data_io() {
        let path = std::env::temp_dir().join(format!("aim-ioctl-only-{}", std::process::id()));
        let backing = std::fs::File::options()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&path)
            .unwrap();
        let metadata = wire::RegularMetadata {
            flags: 3,
            uid: 1000,
            gid: 1001,
            identity: crate::regular_file::identity(backing.as_fd()).unwrap(),
            writer: false,
        };
        let message = wire::Ioctl {
            fds: vec![7],
            file_classes: vec![crate::regular_file::CLASS],
            regular: vec![Some(metadata.clone())],
            sockets: vec![None],
            ..Default::default()
        };
        assert!(message.validate().is_ok());
        assert_eq!(wire::Ioctl::decode(&message.encode()).unwrap(), message);
        let owner = regular_file_from_fd(backing.as_fd(), None, metadata).unwrap();
        let mut file = file_fd(&owner).unwrap();
        assert_eq!(
            file.read(&mut [0]).unwrap_err().raw_os_error(),
            Some(libc::EBADF)
        );
        assert_eq!(
            file.write(b"x").unwrap_err().raw_os_error(),
            Some(libc::EBADF)
        );
        assert_eq!(
            file.set_len(1).unwrap_err().raw_os_error(),
            Some(libc::EBADF)
        );
        assert_eq!(file.metadata().unwrap().len(), 0);
        drop(file);
        drop(owner);
        drop(backing);
        std::fs::remove_file(path).unwrap();
    }
}

#[cfg(test)]
mod close_flush_tests;
