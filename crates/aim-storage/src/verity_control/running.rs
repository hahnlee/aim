//! The running server: its endpoint and its workers.

use super::channel::await_connection;
use super::*;

/// Boot-owned native endpoint lifetime. Only its captured socket inodes may be
/// unlinked; a replacement endpoint or PID incarnation is never cleaned up.
// Native transport paths are independent of the guest's runtime path length.
pub(super) struct EndpointDirectory {
    pub(super) path: std::path::PathBuf,
    pub(super) identity: Option<(u64, u64)>,
}

impl EndpointDirectory {
    pub(super) fn new() -> io::Result<Self> {
        use std::os::unix::{ffi::OsStrExt, fs::MetadataExt};
        let mut template = b"/tmp/av-XXXXXX\0".to_vec();
        if unsafe { libc::mkdtemp(template.as_mut_ptr().cast()) }.is_null() {
            return Err(io::Error::last_os_error());
        }
        let raw =
            std::path::PathBuf::from(std::ffi::OsStr::from_bytes(&template[..template.len() - 1]));
        let mut owned = Self {
            path: raw,
            identity: None,
        };
        let metadata = std::fs::symlink_metadata(&owned.path)?;
        owned.identity = Some((metadata.dev(), metadata.ino()));
        owned.path = std::fs::canonicalize(&owned.path)?;
        Ok(owned)
    }
    pub(super) fn remove(&self) -> io::Result<()> {
        use std::os::unix::fs::MetadataExt;
        let metadata = match std::fs::symlink_metadata(&self.path) {
            Ok(metadata) => metadata,
            Err(failure) if failure.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(failure) => return Err(failure),
        };
        if !metadata.is_dir()
            || self
                .identity
                .is_some_and(|identity| (metadata.dev(), metadata.ino()) != identity)
        {
            return Err(error(libc::ESTALE));
        }
        std::fs::remove_dir(&self.path)
    }
}

impl Drop for EndpointDirectory {
    fn drop(&mut self) {
        if let Err(failure) = self.remove() {
            eprintln!("verity endpoint directory cleanup: {failure}");
        }
    }
}

pub struct RunningServer {
    pub server: Arc<Server>,
    pub process: ProcessIdentity,
    pub(super) path: std::path::PathBuf,
    pub(super) inodes: [(u64, u64); 2],
    pub(super) enable_inode: Option<(u64, u64)>,
    pub(super) owned_directory: Option<EndpointDirectory>,
    pub(super) cleaned: bool,
    pub(super) stop: Arc<std::sync::atomic::AtomicBool>,
    pub(super) shutdown: Option<UnixStream>,
    pub(super) wake: Arc<UnixStream>,
    pub(super) threads: Vec<std::thread::JoinHandle<io::Result<()>>>,
}

// A fork or mapping can hold an admission while the same client opens
// another. Hand off only to a worker already waiting, never queue behind it.
struct RequestWorker {
    pub(super) ready: Option<std::sync::mpsc::SyncSender<UnixStream>>,
    thread: std::thread::JoinHandle<io::Result<()>>,
}

impl RequestWorker {
    pub(super) fn start(
        stream: UnixStream,
        reuse: bool,
        handle: impl Fn(UnixStream) -> io::Result<()> + Send + 'static,
    ) -> Self {
        let (ready, incoming) = reuse.then(|| std::sync::mpsc::sync_channel(0)).unzip();
        let thread = std::thread::spawn(move || {
            handle(stream)?;
            if let Some(incoming) = incoming {
                for stream in incoming {
                    handle(stream)?;
                }
            }
            Ok(())
        });
        Self { ready, thread }
    }

    pub(super) fn join(self) -> std::thread::Result<io::Result<()>> {
        drop(self.ready);
        self.thread.join()
    }
}

impl RunningServer {
    pub fn start(path: &std::path::Path, timeout: Duration) -> io::Result<Self> {
        use std::os::unix::fs::MetadataExt;
        let process = ProcessIdentity::running(std::process::id() as i32)?;
        let (shutdown, wake) = UnixStream::pair()?;
        let server = Arc::new(Server::bind(path, timeout)?);
        server.listener.set_nonblocking(true)?;
        server.admission_listener.set_nonblocking(true)?;
        let paths = [path.to_path_buf(), path.with_extension("admission")];
        let mut inodes = [(0, 0); 2];
        for (i, p) in paths.iter().enumerate() {
            let stat = std::fs::symlink_metadata(p)?;
            inodes[i] = (stat.dev(), stat.ino());
        }
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut running = Self {
            server: server.clone(),
            process,
            path: path.into(),
            inodes,
            enable_inode: None,
            owned_directory: None,
            cleaned: false,
            stop: stop.clone(),
            shutdown: Some(shutdown),
            wake: Arc::new(wake),
            threads: Vec::new(),
        };
        for admission in [false, true] {
            let owner = server.clone();
            let stopped = stop.clone();
            let wake = running.wake.clone();
            running.threads.push(
                std::thread::Builder::new()
                    .name(
                        if admission {
                            "verity-admission-listener"
                        } else {
                            "verity-control-listener"
                        }
                        .into(),
                    )
                    .spawn(move || {
                        let mut workers: Vec<RequestWorker> = Vec::new();
                        'accept: while !stopped.load(std::sync::atomic::Ordering::Acquire) {
                            for index in (0..workers.len()).rev() {
                                if workers[index].thread.is_finished() {
                                    match workers.swap_remove(index).join() {
                                        Ok(Ok(())) => {}
                                        Ok(Err(failure))
                                            if matches!(
                                                failure.raw_os_error(),
                                                Some(libc::EPIPE) | Some(libc::ECONNRESET)
                                            ) => {}
                                        Ok(Err(failure)) => {
                                            eprintln!("verity admission worker failed: {failure}")
                                        }
                                        Err(_) => return Err(error(libc::EIO)),
                                    }
                                }
                            }
                            let listener = if admission {
                                &owner.admission_listener
                            } else {
                                &owner.listener
                            };
                            match listener.accept() {
                                Ok((mut stream, _)) => {
                                    use std::sync::mpsc::TrySendError::{Disconnected, Full};
                                    for sender in workers.iter().filter_map(|w| w.ready.as_ref()) {
                                        match sender.try_send(stream) {
                                            Ok(()) => continue 'accept,
                                            Err(Full(s) | Disconnected(s)) => stream = s,
                                        }
                                    }
                                    if workers.len() >= 256 {
                                        continue;
                                    }
                                    // Keep only a small hot set between bursts of file mappings.
                                    let reuse = admission && workers.len() < 4;
                                    let current = owner.clone();
                                    workers.push(RequestWorker::start(
                                        stream,
                                        reuse,
                                        move |stream| {
                                            let mut channel =
                                                Channel::new(stream, None, current.timeout)?;
                                            if admission {
                                                return current.admission_request(channel);
                                            }
                                            let member =
                                                current.coordinator.register(channel.peer)?;
                                            channel.send(
                                                &Frame {
                                                    operation: Operation::Register,
                                                    transaction: member,
                                                    identity: [0; 36],
                                                    generation: 0,
                                                    error: 0,
                                                },
                                                None,
                                            )?;
                                            current
                                                .channels
                                                .lock()
                                                .unwrap()
                                                .insert(member, Arc::new(Mutex::new(channel)));
                                            Ok(())
                                        },
                                    ));
                                }
                                Err(failure) if failure.kind() == io::ErrorKind::WouldBlock => {
                                    await_connection(listener, &wake)?
                                }
                                Err(failure) => return Err(failure),
                            }
                        }
                        for worker in workers {
                            match worker.join() {
                                Ok(Ok(())) => {}
                                Ok(Err(failure))
                                    if matches!(
                                        failure.raw_os_error(),
                                        Some(libc::EPIPE) | Some(libc::ECONNRESET)
                                    ) => {}
                                Ok(Err(failure)) => return Err(failure),
                                Err(_) => return Err(error(libc::EIO)),
                            }
                        }
                        Ok(())
                    })?,
            );
        }
        Ok(running)
    }
    pub fn start_with_store(
        path: &std::path::Path,
        timeout: Duration,
        store: Arc<crate::fsverity::Store>,
    ) -> io::Result<Self> {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let mut running = Self::start(path, timeout)?;
        *running.server.store.lock().unwrap() = Some(store);
        let endpoint = path.with_extension("enable");
        let listener = std::os::unix::net::UnixListener::bind(&endpoint)?;
        std::fs::set_permissions(&endpoint, std::fs::Permissions::from_mode(0o600))?;
        listener.set_nonblocking(true)?;
        let stat = std::fs::symlink_metadata(&endpoint)?;
        running.enable_inode = Some((stat.dev(), stat.ino()));
        let owner = running.server.clone();
        let stopped = running.stop.clone();
        let wake = running.wake.clone();
        running.threads.push(
            std::thread::Builder::new()
                .name("verity-enable-listener".into())
                .spawn(move || {
                    let mut workers: Vec<std::thread::JoinHandle<io::Result<()>>> = Vec::new();
                    while !stopped.load(std::sync::atomic::Ordering::Acquire) {
                        for index in (0..workers.len()).rev() {
                            if workers[index].is_finished() {
                                match workers.swap_remove(index).join() {
                                    Ok(Ok(())) => {}
                                    Ok(Err(failure)) => {
                                        eprintln!("verity enable request failed: {failure}")
                                    }
                                    Err(_) => return Err(error(libc::EIO)),
                                }
                            }
                        }
                        match listener.accept() {
                            Ok((stream, _)) => {
                                if workers.len() >= 32 {
                                    drop(stream);
                                    continue;
                                }
                                let current = owner.clone();
                                workers.push(std::thread::spawn(move || {
                                    current.enable_request(Channel::new(
                                        stream,
                                        None,
                                        current.timeout,
                                    )?)
                                }));
                            }
                            Err(failure) if failure.kind() == io::ErrorKind::WouldBlock => {
                                await_connection(&listener, &wake)?
                            }
                            Err(failure) => return Err(failure),
                        }
                    }
                    for worker in workers {
                        match worker.join() {
                            Ok(Ok(())) => {}
                            Ok(Err(failure)) => {
                                eprintln!("verity enable request failed: {failure}")
                            }
                            Err(_) => return Err(error(libc::EIO)),
                        }
                    }
                    Ok(())
                })?,
        );
        Ok(running)
    }
    /// Allocate a real short Unix endpoint, retaining its exclusive native
    /// directory until the server has stopped and all owned sockets are gone.
    pub fn start_private_with_store(
        timeout: Duration,
        store: Arc<crate::fsverity::Store>,
    ) -> io::Result<Self> {
        let directory = EndpointDirectory::new()?;
        let endpoint = directory.path.join("ctl");
        let mut running = Self::start_with_store(&endpoint, timeout, store)?;
        running.owned_directory = Some(directory);
        Ok(running)
    }
    pub fn endpoint(&self) -> &std::path::Path {
        &self.path
    }
    pub fn shutdown(mut self) -> io::Result<()> {
        self.stop_and_join()
    }
    fn stop_and_join(&mut self) -> io::Result<()> {
        use std::os::unix::fs::MetadataExt;
        if self.cleaned {
            return Ok(());
        }
        self.stop.store(true, std::sync::atomic::Ordering::Release);
        drop(self.shutdown.take());
        let mut failure = None;
        for thread in self.threads.drain(..) {
            match thread.join() {
                Ok(Ok(())) => {}
                Ok(Err(error)) => failure = Some(error),
                Err(_) => failure = Some(error(libc::EIO)),
            }
        }
        self.server.channels.lock().unwrap().clear();
        if !self.process.is_live() {
            return Err(error(libc::ESRCH));
        }
        for (index, path) in [self.path.clone(), self.path.with_extension("admission")]
            .iter()
            .enumerate()
        {
            match std::fs::symlink_metadata(path) {
                Ok(stat) if (stat.dev(), stat.ino()) == self.inodes[index] => {
                    std::fs::remove_file(path)?
                }
                Ok(_) => return Err(error(libc::ESTALE)),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
        }
        if let Some(expected) = self.enable_inode {
            let path = self.path.with_extension("enable");
            match std::fs::symlink_metadata(&path) {
                Ok(stat) if (stat.dev(), stat.ino()) == expected => std::fs::remove_file(path)?,
                Ok(_) => return Err(error(libc::ESTALE)),
                Err(failure) if failure.kind() == io::ErrorKind::NotFound => {}
                Err(failure) => return Err(failure),
            }
        }
        if let Some(directory) = self.owned_directory.as_ref() {
            directory.remove()?;
        }
        self.cleaned = true;
        if let Some(error) = failure {
            Err(error)
        } else {
            Ok(())
        }
    }
}

impl Drop for RunningServer {
    fn drop(&mut self) {
        if let Err(failure) = self.stop_and_join() {
            eprintln!("verity coordinator shutdown failed: {failure}");
        }
    }
}

#[derive(Clone, Debug)]
pub struct OwnerConfig {
    pub endpoint: std::path::PathBuf,
    pub process: ProcessIdentity,
}

impl OwnerConfig {
    pub fn write(&self, path: &std::path::Path) -> io::Result<()> {
        use std::os::unix::{ffi::OsStrExt, fs::OpenOptionsExt};
        if !self.process.is_live() {
            return Err(error(libc::ESRCH));
        }
        let endpoint = std::fs::canonicalize(&self.endpoint)?;
        let bytes = endpoint.as_os_str().as_bytes();
        if bytes.len() >= 104 {
            return Err(error(libc::ENAMETOOLONG));
        }
        let hex: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
        let text = format!(
            "AIMVERITY1\t{}\t{}\t{}\t{}\n",
            self.process.host_pid, self.process.start_seconds, self.process.start_microseconds, hex
        );
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(path)?;
        // This locator is valid only while the owning process is live.
        file.write_all(text.as_bytes())
    }
    pub fn read(path: &std::path::Path) -> io::Result<Self> {
        use std::os::unix::{ffi::OsStringExt, fs::MetadataExt};
        let stat = std::fs::symlink_metadata(path)?;
        if !stat.is_file()
            || stat.uid() != unsafe { libc::geteuid() }
            || stat.mode() & 0o777 != 0o600
        {
            return Err(error(libc::EPERM));
        }
        let text = std::fs::read_to_string(path)?;
        if text.len() > 512 || !text.ends_with('\n') {
            return Err(error(libc::EINVAL));
        }
        let fields: Vec<_> = text.trim_end_matches('\n').split('\t').collect();
        if fields.len() != 5 || fields[0] != "AIMVERITY1" {
            return Err(error(libc::EINVAL));
        }
        let process = ProcessIdentity {
            host_pid: fields[1].parse().map_err(|_| error(libc::EINVAL))?,
            start_seconds: fields[2].parse().map_err(|_| error(libc::EINVAL))?,
            start_microseconds: fields[3].parse().map_err(|_| error(libc::EINVAL))?,
        };
        if !process.is_live() {
            return Err(error(libc::ESRCH));
        }
        if fields[4].len() % 2 != 0 || !fields[4].as_bytes().iter().all(u8::is_ascii_hexdigit) {
            return Err(error(libc::EINVAL));
        }
        let bytes = (0..fields[4].len())
            .step_by(2)
            .map(|at| {
                u8::from_str_radix(&fields[4][at..at + 2], 16).map_err(|_| error(libc::EINVAL))
            })
            .collect::<io::Result<Vec<_>>>()?;
        let endpoint = std::path::PathBuf::from(std::ffi::OsString::from_vec(bytes));
        if std::fs::canonicalize(&endpoint)? != endpoint {
            return Err(error(libc::EPERM));
        }
        Ok(Self { endpoint, process })
    }
}
