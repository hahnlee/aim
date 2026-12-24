//! Socket receipts travel in one opaque pipe writer. The registry reader
//! observes the last actual kernel reference, including unconnected recipients.
use crate::carrier::{receive_flags, send};
use aim_storage::socket_inode::Receipt;
use std::{
    collections::HashMap,
    io,
    os::{
        fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd},
        unix::net::UnixStream,
    },
    sync::{LazyLock, Mutex, MutexGuard},
};
#[path = "socket_scm_pipe_token.rs"]
mod pipe_token;
#[path = "socket_scm_status.rs"]
pub(crate) mod status;
pub const CLASS: u32 = 5;
struct Entry {
    reader: pipe_token::Reader,
    backing: OwnedFd,
    receipt: Receipt,
}
static REGISTRY: LazyLock<Mutex<HashMap<(u64, u64), Entry>>> = LazyLock::new(Default::default);
pub(crate) struct NativeReply {
    pub descriptor: Option<OwnedFd>,
    pub receipt: Option<Receipt>,
    pub class: u32,
    _registry: MutexGuard<'static, HashMap<(u64, u64), Entry>>,
}
pub struct Reply {
    pub descriptor: Option<OwnedFd>,
    pub receipt: Option<Receipt>,
    pub class: u32,
}
const CREATE: u8 = 1;
const RESOLVE: u8 = 2;
const CLASSIFY: u8 = 3;
const DRAIN: u8 = 4;
const REQUEST: usize = 41;
const RESPONSE: usize = 48;
fn carrier_identity(fd: i32) -> io::Result<Option<(u64, u64)>> {
    pipe_token::key(fd)
}
fn create_native(backing: OwnedFd, receipt: Receipt) -> io::Result<NativeReply> {
    receipt.validate(backing.as_raw_fd())?;
    let mut registry = REGISTRY.lock().unwrap();
    prune(&mut registry)?;
    let (reader, carrier) = pipe_token::create()?;
    let identity = reader.key;
    if registry.contains_key(&identity) {
        return Err(error(libc::EPROTO));
    }
    status::active();
    registry.insert(
        identity,
        Entry {
            reader,
            backing,
            receipt,
        },
    );
    Ok(NativeReply {
        descriptor: Some(carrier),
        receipt: Some(receipt),
        class: CLASS,
        _registry: registry,
    })
}
fn resolve_native(carrier: BorrowedFd<'_>) -> io::Result<NativeReply> {
    use std::os::fd::FromRawFd;
    let identity = carrier_identity(carrier.as_raw_fd())?.ok_or_else(|| error(libc::ENOENT))?;
    let registry = REGISTRY.lock().unwrap();
    let entry = registry.get(&identity).ok_or_else(|| error(libc::ENOENT))?;
    if !entry.reader.matches(identity)? {
        return Err(error(libc::ENOENT));
    }
    entry.receipt.validate(entry.backing.as_raw_fd())?;
    let fd = unsafe { libc::fcntl(entry.backing.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(NativeReply {
        descriptor: Some(unsafe { OwnedFd::from_raw_fd(fd) }),
        receipt: Some(entry.receipt),
        class: CLASS,
        _registry: registry,
    })
}
/// The source retains its genuine C while Binder captures B. Receipt bytes
/// alone do not authorize a foreign or no-longer-registered socket allocation.
pub(crate) fn validate_binder_backing(fd: BorrowedFd<'_>, receipt: Receipt) -> io::Result<()> {
    receipt.validate(fd.as_raw_fd())?;
    let registry = REGISTRY.lock().unwrap();
    for entry in registry.values().filter(|entry| entry.receipt == receipt) {
        if !entry.reader.eof()? {
            return entry.receipt.validate(entry.backing.as_raw_fd());
        }
    }
    Err(error(libc::ENOENT))
}
pub(crate) fn binder_from_carrier(carrier: BorrowedFd<'_>) -> io::Result<(OwnedFd, Receipt)> {
    let mut reply = resolve_native(carrier)?;
    Ok((
        reply.descriptor.take().ok_or_else(|| error(libc::EPROTO))?,
        reply.receipt.ok_or_else(|| error(libc::EPROTO))?,
    ))
}
/// The Mach control thread must not wait for a carrier transfer holding
/// the registry across a Unix send. Let the requester use its channel then.
pub(crate) fn try_drain() -> io::Result<bool> {
    pipe_token::healthy()?;
    let Ok(mut registry) = REGISTRY.try_lock() else {
        return Ok(false);
    };
    prune(&mut registry)?;
    Ok(true)
}

fn drain_native() -> io::Result<NativeReply> {
    let mut registry = REGISTRY.lock().unwrap();
    prune(&mut registry)?;
    Ok(NativeReply {
        descriptor: None,
        receipt: None,
        class: 0,
        _registry: registry,
    })
}
/// Mach discovery may include a read-only registry view. Actual socket
/// descriptors travel exclusively through the authenticated Unix channel.
#[derive(Clone, Debug)]
pub struct Endpoint {
    pub path: Vec<u8>,
    pub process: aim_storage::process_namespace::ProcessIdentity,
    pub uid: u32,
    pub nonce: [u8; 16],
}
impl Endpoint {
    pub(crate) fn encode(&self) -> Vec<u8> {
        let mut writer = crate::wire::Writer::default();
        writer
            .bytes(&self.path)
            .i32(self.process.host_pid)
            .u64(self.process.start_seconds)
            .u64(self.process.start_microseconds)
            .u32(self.uid)
            .bytes(&self.nonce);
        writer.0
    }
    pub(crate) fn decode(reader: &mut crate::wire::Reader<'_>) -> Result<Self, i32> {
        let path = reader.bytes()?.to_vec();
        let pid = reader.i32()?;
        let sec = reader.u64()?;
        let us = reader.u64()?;
        let uid = reader.u32()?;
        let nonce = reader
            .bytes()?
            .try_into()
            .map_err(|_| crate::wire::EPROTO)?;
        if path.is_empty()
            || path.len() >= 104
            || path[0] != b'/'
            || path.contains(&0)
            || pid <= 0
            || us >= 1_000_000
        {
            return Err(crate::wire::EPROTO);
        }
        Ok(Self {
            path,
            process: aim_storage::process_namespace::ProcessIdentity {
                host_pid: pid,
                start_seconds: sec,
                start_microseconds: us,
            },
            uid,
            nonce,
        })
    }
}
/// The endpoint directory's name: this, the owner's host pid and a nonce.
const DIRECTORY: &str = "aim-scm-";

/// Removes the endpoint directories of ended processes: most owners live as
/// long as their process and never drop their service.
fn remove_orphans(parent: &std::path::Path) {
    let Ok(entries) = std::fs::read_dir(parent) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let owner = name
            .to_str()
            .and_then(|name| name.strip_prefix(DIRECTORY)?.split_once('-'))
            .and_then(|(pid, _)| pid.parse::<libc::pid_t>().ok());
        let ended = owner.is_some_and(|pid| {
            // SAFETY: signal 0 only probes the pid.
            pid > 0
                && unsafe { libc::kill(pid, 0) } < 0
                && io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
        });
        // Another process may remove the same one.
        if ended
            && let Err(error) = std::fs::remove_dir_all(entry.path())
            && error.kind() != io::ErrorKind::NotFound
        {
            eprintln!("socket SCM orphan {}: {error}", entry.path().display());
        }
    }
}
pub struct Service {
    endpoint: Endpoint,
    directory: std::path::PathBuf,
    identity: (u64, u64),
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
    streams: Streams,
    workers: std::sync::Arc<Mutex<Vec<std::thread::JoinHandle<()>>>>,
}
/// The connected clients', for a stop to end them.
type Streams = std::sync::Arc<Mutex<HashMap<u64, UnixStream>>>;
/// One of [`Streams`], until its worker is done.
struct Retained(Streams, u64);
impl Drop for Retained {
    fn drop(&mut self) {
        self.0.lock().unwrap().remove(&self.1);
    }
}
impl Service {
    pub fn start() -> io::Result<Self> {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let mut nonce = [0; 16];
        unsafe {
            libc::arc4random_buf(nonce.as_mut_ptr().cast(), nonce.len());
        }
        let parent = std::env::temp_dir();
        remove_orphans(&parent);
        let directory = parent.join(format!(
            "{DIRECTORY}{}-{}",
            std::process::id(),
            nonce
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>()
        ));
        std::fs::create_dir(&directory)?;
        std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o700))?;
        let listener = std::os::unix::net::UnixListener::bind(directory.join("s"))?;
        listener.set_nonblocking(true)?;
        use std::os::unix::ffi::OsStrExt;
        let endpoint = Endpoint {
            path: directory.join("s").as_os_str().as_bytes().to_vec(),
            process: aim_storage::process_namespace::ProcessIdentity::running(
                std::process::id() as i32
            )?,
            uid: unsafe { libc::geteuid() },
            nonce,
        };
        let stat = std::fs::metadata(&directory)?;
        let identity = (stat.dev(), stat.ino());
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let streams = Streams::default();
        let workers = std::sync::Arc::new(Mutex::new(Vec::<std::thread::JoinHandle<()>>::new()));
        let worker_stop = stop.clone();
        let worker_streams = streams.clone();
        let worker_handles = workers.clone();
        let uid = endpoint.uid;
        let thread = std::thread::Builder::new()
            .name("socket-scm-listener".into())
            .spawn(move || {
                let mut clients = 0..;
                while !worker_stop.load(std::sync::atomic::Ordering::Acquire) {
                    let mut poll = libc::pollfd {
                        fd: listener.as_raw_fd(),
                        events: libc::POLLIN,
                        revents: 0,
                    };
                    if unsafe { libc::poll(&mut poll, 1, -1) } <= 0 {
                        continue;
                    }
                    let (server, _) = match listener.accept() {
                        Ok(value) => value,
                        Err(_) => continue,
                    };
                    if worker_stop.load(std::sync::atomic::Ordering::Acquire) {
                        break;
                    }
                    let stream = match server.try_clone() {
                        Ok(stream) => stream,
                        Err(_) => continue,
                    };
                    let client = clients.next().unwrap();
                    worker_streams.lock().unwrap().insert(client, stream);
                    let retained = Retained(worker_streams.clone(), client);
                    let mut handles = worker_handles.lock().unwrap();
                    handles.retain(|worker| !worker.is_finished());
                    if let Ok(handle) = std::thread::Builder::new()
                        .name("socket-scm-control".into())
                        .spawn(move || {
                            let _queue_root =
                                match aim_storage::socket_queue_root::SocketQueueRoot::new(
                                    server.as_fd(),
                                ) {
                                    Ok(root) => root,
                                    Err(_) => return,
                                };
                            let mut peer_uid = 0;
                            let mut peer_gid = 0;
                            if unsafe {
                                libc::getpeereid(server.as_raw_fd(), &mut peer_uid, &mut peer_gid)
                            } < 0
                                || peer_uid != uid
                            {
                                return;
                            }
                            // An unconsumed EAGAIN after readiness is XNU's DONTWAIT receive-lock
                            // contention (soreceive's sblock), not a failed hello.
                            loop {
                                if wait_frame(server.as_raw_fd(), 16, 1000).is_err() {
                                    return;
                                }
                                let mut hello = [0; 16];
                                match crate::carrier::receive_flags_phase(
                                    server.as_raw_fd(),
                                    &mut hello,
                                    libc::MSG_DONTWAIT,
                                ) {
                                    Ok((count, descriptor)) => {
                                        if count != 16 || descriptor.is_some() || hello != nonce {
                                            return;
                                        }
                                        break;
                                    }
                                    Err(failure)
                                        if !failure.consumed
                                            && matches!(
                                                failure.error.kind(),
                                                io::ErrorKind::WouldBlock
                                                    | io::ErrorKind::Interrupted
                                            ) =>
                                    {
                                        continue;
                                    }
                                    Err(_) => return,
                                }
                            }
                            // After the hello this endpoint only receives fixed-size requests.
                            if !matches!(
                                set_watermark(server.as_raw_fd(), REQUEST as i32),
                                Ok(true)
                            ) {
                                return;
                            }
                            let ready = [0x52u8];
                            if unsafe {
                                libc::send(server.as_raw_fd(), ready.as_ptr().cast(), 1, 0)
                            } != 1
                            {
                                return;
                            }
                            let timeout = libc::timeval {
                                tv_sec: 1,
                                tv_usec: 0,
                            };
                            if unsafe {
                                libc::setsockopt(
                                    server.as_raw_fd(),
                                    libc::SOL_SOCKET,
                                    libc::SO_SNDTIMEO,
                                    (&timeout as *const libc::timeval).cast(),
                                    std::mem::size_of_val(&timeout) as u32,
                                )
                            } < 0
                            {
                                return;
                            }
                            serve_channel(server, retained, _queue_root);
                        })
                    {
                        handles.push(handle);
                    }
                }
            })?;
        Ok(Self {
            endpoint,
            directory,
            identity,
            stop,
            thread: Some(thread),
            streams,
            workers,
        })
    }
    pub fn endpoint(&self) -> &Endpoint {
        &self.endpoint
    }
}
impl Drop for Service {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Release);
        let _ = UnixStream::connect(std::path::Path::new(std::ffi::OsStr::from_bytes(
            &self.endpoint.path,
        )));
        if let Some(thread) = self.thread.take() {
            if thread.join().is_err() {
                eprintln!("socket SCM listener unwound");
            }
        }
        for stream in self.streams.lock().unwrap().values() {
            let _ = stream.shutdown(std::net::Shutdown::Both);
        }
        for worker in self.workers.lock().unwrap().drain(..) {
            if worker.join().is_err() {
                eprintln!("socket SCM worker unwound");
            }
        }
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::fs::MetadataExt;
        if std::fs::metadata(&self.directory)
            .is_ok_and(|stat| (stat.dev(), stat.ino()) == self.identity)
        {
            if let Err(error) = std::fs::remove_dir_all(&self.directory) {
                eprintln!("socket SCM directory cleanup: {error}");
            }
        }
    }
}
/// Caller creates/connects the actual socket with its private allocation guard.
pub fn authenticate(channel: i32, endpoint: &Endpoint) -> io::Result<()> {
    let mut peer = 0i32;
    let mut length = 4;
    if unsafe { libc::getsockopt(channel, 0, 2, (&mut peer as *mut i32).cast(), &mut length) } < 0 {
        return Err(io::Error::last_os_error());
    }
    let mut uid = 0;
    let mut gid = 0;
    if unsafe { libc::getpeereid(channel, &mut uid, &mut gid) } < 0 {
        return Err(io::Error::last_os_error());
    }
    if peer != endpoint.process.host_pid || uid != endpoint.uid || !endpoint.process.is_live() {
        return Err(error(libc::EPERM));
    }
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(1000);
    let mut sent = 0;
    while sent < endpoint.nonce.len() {
        check_auth_deadline(deadline)?;
        let count = unsafe {
            libc::send(
                channel,
                endpoint.nonce[sent..].as_ptr().cast(),
                endpoint.nonce.len() - sent,
                libc::MSG_DONTWAIT | libc::MSG_NOSIGNAL,
            )
        };
        if count > 0 {
            sent += count as usize;
            continue;
        }
        if count == 0 {
            return Err(error(libc::EIO));
        }
        let failure = io::Error::last_os_error();
        match failure.kind() {
            io::ErrorKind::Interrupted => continue,
            io::ErrorKind::WouldBlock => wait_auth_io(channel, libc::POLLOUT, deadline)?,
            _ => return Err(failure),
        }
    }
    loop {
        check_auth_deadline(deadline)?;
        let mut ready = [0];
        match receive_flags(channel, &mut ready, libc::MSG_DONTWAIT) {
            Ok((count, descriptor)) => {
                if count != 1 || descriptor.is_some() || ready != [0x52] {
                    return Err(error(libc::EPROTO));
                }
                // The channel is dedicated to fixed-size replies from now on.
                if !set_watermark(channel, RESPONSE as i32)? {
                    return Err(error(libc::ECONNRESET));
                }
                return Ok(());
            }
            Err(failure) => match failure.kind() {
                io::ErrorKind::Interrupted => continue,
                io::ErrorKind::WouldBlock => wait_auth_io(channel, libc::POLLIN, deadline)?,
                _ => return Err(failure),
            },
        }
    }
}
fn check_auth_deadline(deadline: std::time::Instant) -> io::Result<()> {
    if std::time::Instant::now() >= deadline {
        Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "socket SCM authentication timeout",
        ))
    } else {
        Ok(())
    }
}
fn wait_auth_io(fd: i32, events: i16, deadline: std::time::Instant) -> io::Result<()> {
    loop {
        check_auth_deadline(deadline)?;
        let remaining = deadline
            .saturating_duration_since(std::time::Instant::now())
            .as_millis()
            .max(1)
            .min(i32::MAX as u128) as i32;
        let mut event = libc::pollfd {
            fd,
            events,
            revents: 0,
        };
        let count = unsafe { libc::poll(&mut event, 1, remaining) };
        if count < 0 {
            let failure = io::Error::last_os_error();
            if failure.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(failure);
        }
        if count == 0 {
            continue;
        }
        if event.revents & libc::POLLNVAL != 0 {
            return Err(error(libc::EBADF));
        }
        if event.revents & events != 0 {
            return Ok(());
        }
        if event.revents & (libc::POLLERR | libc::POLLHUP) != 0 {
            return Err(error(libc::ECONNRESET));
        }
    }
}
fn serve_channel(
    server: UnixStream,
    retained: Retained,
    queue_root: aim_storage::socket_queue_root::SocketQueueRoot,
) {
    // Idle channels have no deadline. A frame or peer EOF wakes poll.
    while wait_queued(server.as_raw_fd(), REQUEST, None).is_ok() {
        let mut bytes = [0; REQUEST];
        let received = match crate::carrier::receive_flags_phase(
            server.as_raw_fd(),
            &mut bytes,
            libc::MSG_DONTWAIT,
        ) {
            Ok(received) => Ok(received),
            Err(failure)
                if !failure.consumed
                    && matches!(
                        failure.error.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                    ) =>
            {
                continue;
            }
            Err(failure) => Err(failure.error),
        };
        let result = received.and_then(|(count, descriptor)| {
            if count != REQUEST {
                return Err(error(libc::EPROTO));
            }
            pipe_token::healthy()?;
            if bytes[0] == DRAIN {
                if descriptor.is_some() || bytes[1..].iter().any(|byte| *byte != 0) {
                    return Err(error(libc::EPROTO));
                }
                return drain_native();
            }
            let descriptor = descriptor.ok_or_else(|| error(libc::EPROTO))?;
            match bytes[0] {
                CREATE => create_native(descriptor, Receipt::from_bytes(&bytes[1..])?),
                RESOLVE => resolve_native(descriptor.as_fd()),
                CLASSIFY => {
                    let class = crate::server::registered_descriptor_class(descriptor.as_raw_fd())?;
                    let registry = REGISTRY.lock().unwrap();
                    let receipt = if class == CLASS {
                        let identity = carrier_identity(descriptor.as_raw_fd())?
                            .ok_or_else(|| error(libc::EPROTO))?;
                        Some(
                            registry
                                .get(&identity)
                                .ok_or_else(|| error(libc::ENOENT))?
                                .receipt,
                        )
                    } else {
                        None
                    };
                    Ok(NativeReply {
                        descriptor: None,
                        receipt,
                        class,
                        _registry: registry,
                    })
                }
                _ => Err(error(libc::EPROTO)),
            }
        });
        let mut output = [0u8; RESPONSE];
        let guard = match result {
            Ok(guard) => {
                output[4..8].copy_from_slice(&guard.class.to_le_bytes());
                if let Some(receipt) = guard.receipt {
                    output[8..].copy_from_slice(&receipt.to_bytes());
                }
                Some(guard)
            }
            Err(failure) => {
                output[..4].copy_from_slice(
                    &(crate::server::socket_scm_errno(failure) as i32).to_le_bytes(),
                );
                None
            }
        };
        let sent = if let Some(fd) = guard.as_ref().and_then(|guard| guard.descriptor.as_ref()) {
            send(server.as_raw_fd(), &output, fd.as_raw_fd())
        } else {
            let count =
                unsafe { libc::send(server.as_raw_fd(), output.as_ptr().cast(), output.len(), 0) };
            if count == output.len() as isize {
                Ok(())
            } else {
                Err(io::Error::last_os_error())
            }
        };
        drop(guard);
        if sent.is_err() {
            break;
        }
    }
    if let Err(failure) = queue_root.prepare_last_close(server.as_fd()) {
        eprintln!("socket SCM terminal receive cleanup: {failure}");
    }
    drop(retained);
    drop(server);
    drop(queue_root);
    let retired = {
        let mut registry = REGISTRY.lock().unwrap();
        prune(&mut registry)
    };
    if let Err(failure) = retired {
        eprintln!("socket token terminal retirement: {failure}");
    }
}
/// Until `length` bytes are queued on stream socket `fd`. The receive low
/// water mark makes poll report it readable only then, or at EOF or an
/// error, so a partial frame blocks instead of spinning; readable with
/// fewer bytes is the peer's EOF.
fn wait_frame(fd: i32, length: usize, timeout_ms: i32) -> io::Result<()> {
    let _watermark = Watermark::set(fd, length)?;
    wait_queued(fd, length, Some(timeout_ms))
}

/// The endpoint's low water mark already matches the next frame.
fn wait_queued(fd: i32, length: usize, timeout_ms: Option<i32>) -> io::Result<()> {
    let start = timeout_ms.map(|ms| (std::time::Instant::now(), ms));
    loop {
        let remaining = if let Some((start, ms)) = start {
            let left = i64::from(ms) - start.elapsed().as_millis() as i64;
            if left <= 0 {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "socket SCM frame timeout",
                ));
            }
            left as i32
        } else {
            -1
        };
        let mut descriptor = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        let ready = unsafe { libc::poll(&mut descriptor, 1, remaining) };
        if ready < 0 {
            let failure = io::Error::last_os_error();
            if failure.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            break Err(failure);
        }
        if ready == 0 {
            continue;
        }
        let mut available = 0i32;
        if unsafe { libc::ioctl(fd, libc::FIONREAD, &mut available) } < 0 {
            break Err(io::Error::last_os_error());
        }
        if available >= length as i32 {
            break Ok(());
        }
        break Err(error(libc::ECONNRESET));
    }
}

/// `SO_RCVLOWAT` raised for a wait and put back after it.
struct Watermark {
    fd: i32,
    previous: i32,
}
impl Watermark {
    fn set(fd: i32, length: usize) -> io::Result<Option<Self>> {
        let mut previous = 0i32;
        let mut size = std::mem::size_of::<i32>() as libc::socklen_t;
        if unsafe {
            libc::getsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_RCVLOWAT,
                (&mut previous as *mut i32).cast(),
                &mut size,
            )
        } < 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(set_watermark(fd, length as i32)?.then_some(Self { fd, previous }))
    }
}
impl Drop for Watermark {
    fn drop(&mut self) {
        if let Err(failure) = set_watermark(self.fd, self.previous) {
            eprintln!("socket SCM: restoring SO_RCVLOWAT: {failure}");
        }
    }
}
/// Whether the socket still accepts a low water mark. XNU's sosetopt
/// refuses every option after both directions shut down, including when
/// the peer closes between raising the mark and restoring it. That socket
/// is at EOF already and its mark no longer needs restoring.
fn set_watermark(fd: i32, value: i32) -> io::Result<bool> {
    if unsafe {
        libc::setsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_RCVLOWAT,
            (&value as *const i32).cast(),
            std::mem::size_of::<i32>() as libc::socklen_t,
        )
    } < 0
    {
        let failure = io::Error::last_os_error();
        return if failure.raw_os_error() == Some(libc::EINVAL) {
            Ok(false)
        } else {
            Err(failure)
        };
    }
    Ok(true)
}
fn request(channel: i32, opcode: u8, descriptor: i32, receipt: Option<Receipt>) -> io::Result<()> {
    let mut bytes = [0; REQUEST];
    bytes[0] = opcode;
    if let Some(receipt) = receipt {
        bytes[1..].copy_from_slice(&receipt.to_bytes());
    }
    send(channel, &bytes, descriptor)
}
pub fn request_create(channel: i32, backing: i32, receipt: Receipt) -> io::Result<()> {
    request(channel, CREATE, backing, Some(receipt))
}
pub fn request_resolve(channel: i32, carrier: i32) -> io::Result<()> {
    request(channel, RESOLVE, carrier, None)
}
pub fn request_classify(channel: i32, descriptor: i32) -> io::Result<()> {
    request(channel, CLASSIFY, descriptor, None)
}
/// Complete this request/reply before observing peer EOF after carrier close.
pub fn request_drain(channel: i32) -> io::Result<()> {
    let mut bytes = [0; REQUEST];
    bytes[0] = DRAIN;
    let count = unsafe { libc::send(channel, bytes.as_ptr().cast(), bytes.len(), 0) };
    if count < 0 {
        return Err(io::Error::last_os_error());
    }
    if count != REQUEST as isize {
        return Err(error(libc::EIO));
    }
    Ok(())
}
/// Wait on an authenticated channel without holding the ABI allocation gate.
/// The single channel owner serializes requests and the following private receive allocation.
pub fn wait_reply(channel: i32) -> io::Result<()> {
    wait_queued(channel, RESPONSE, Some(1000))
}
/// Call inside the ABI's receive/private allocation guard. No blocking I/O.
pub fn receive_reply(channel: i32) -> io::Result<Reply> {
    let mut bytes = [0; RESPONSE];
    let (count, descriptor) = receive_flags(channel, &mut bytes, libc::MSG_DONTWAIT)?;
    decode_reply(&bytes, count, descriptor)
}
fn decode_reply(
    bytes: &[u8; RESPONSE],
    count: usize,
    descriptor: Option<OwnedFd>,
) -> io::Result<Reply> {
    if count != RESPONSE {
        return Err(error(libc::EPROTO));
    }
    let status = i32::from_le_bytes(bytes[..4].try_into().unwrap());
    if status != 0 {
        return Err(error(crate::server::socket_scm_darwin_errno(status)));
    }
    let class = u32::from_le_bytes(bytes[4..8].try_into().unwrap());
    if !matches!(
        class,
        0 | crate::path_file::CLASS | crate::regular_scm::CLASS | CLASS
    ) {
        return Err(error(libc::EPROTO));
    }
    let receipt = if class == CLASS {
        Some(Receipt::from_bytes(&bytes[8..])?)
    } else {
        if bytes[8..].iter().any(|byte| *byte != 0) {
            return Err(error(libc::EPROTO));
        }
        None
    };
    Ok(Reply {
        descriptor,
        receipt,
        class,
    })
}
fn error(value: i32) -> io::Error {
    io::Error::from_raw_os_error(value)
}
fn prune(registry: &mut HashMap<(u64, u64), Entry>) -> io::Result<()> {
    let mut dead = vec![];
    for (key, entry) in registry.iter() {
        if entry.reader.eof()? {
            dead.push(*key);
        }
    }
    for key in dead {
        retire(registry, key);
    }
    Ok(())
}
fn retire(registry: &mut HashMap<(u64, u64), Entry>, key: (u64, u64)) {
    registry.remove(&key);
    if registry.is_empty() {
        status::empty();
    }
}
fn token_event(fd: i32, tag: usize, eof: bool) -> io::Result<()> {
    let mut registry = REGISTRY.lock().unwrap();
    let key = registry.iter().find_map(|(key, entry)| {
        (entry.reader.fd() == fd && entry.reader.tag == tag).then_some(*key)
    });
    if let Some(key) = key {
        let entry = registry.get(&key).unwrap();
        if entry.reader.eof()? {
            if !eof {
                return Err(error(libc::EPROTO));
            }
            retire(&mut registry, key);
        }
    }
    Ok(())
}
pub(crate) fn registered_class(fd: i32) -> io::Result<u32> {
    let Some(identity) = carrier_identity(fd)? else {
        return Ok(0);
    };
    let registry = REGISTRY.lock().unwrap();
    match registry.get(&identity) {
        Some(entry) if entry.reader.matches(identity)? => Ok(CLASS),
        _ => Ok(0),
    }
}

#[cfg(test)]
pub(crate) mod tests;
