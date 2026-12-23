//! Native controller for process-owned POSIX locks (#1189).
//! Only native process admission registers owners; Mach request payloads cannot.
use crate::{
    posix_control::{Client, Endpoint, Frame, Operation, Owner, Request},
    process_namespace::ProcessIdentity,
};
use std::{
    collections::BTreeMap,
    io,
    os::fd::{AsRawFd, FromRawFd},
    path::PathBuf,
    process::{Child, Command},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

mod controller;
mod state;

pub use controller::Controller;
use state::State;

fn error(code: i32) -> io::Error {
    io::Error::from_raw_os_error(code)
}
type Key = (i32, u64, u64);
#[derive(Clone, Copy, Debug)]
pub struct Credentials {
    pub uid: u32,
    pub effective_uid: u32,
    pub effective_capabilities: u64,
}
/// Read the kernel-published identity for this exact registered incarnation.
pub fn read_credentials(
    table: &std::path::Path,
    actor: ProcessIdentity,
) -> io::Result<Credentials> {
    let namespace = crate::process_namespace::mount_namespace_of(table, actor)?;
    let text = match crate::process_identity::lookup(table, actor.host_pid)? {
        Some(text) => text,
        None => read_regular(table, actor)?,
    };
    if text.len() > 65536 {
        return Err(error(libc::EPROTO));
    }
    let (mut uid, mut euid, mut capabilities) = (None, None, None);
    for line in text.lines() {
        let Some((name, value)) = line.split_once('\t') else {
            continue;
        };
        match name {
            "uid" => {
                if uid.is_some() {
                    return Err(error(libc::EPROTO));
                }
                uid = Some(value.parse::<u32>().map_err(|_| error(libc::EPROTO))?);
            }
            "euid" => {
                if euid.is_some() {
                    return Err(error(libc::EPROTO));
                }
                euid = Some(value.parse::<u32>().map_err(|_| error(libc::EPROTO))?);
            }
            "cap_effective" => {
                if capabilities.is_some() {
                    return Err(error(libc::EPROTO));
                }
                capabilities = Some(
                    match value.strip_prefix("0x") {
                        Some(value) => u64::from_str_radix(value, 16),
                        None => value.parse(),
                    }
                    .map_err(|_| error(libc::EPROTO))?,
                );
            }
            _ => {}
        }
    }
    let uid = uid.ok_or_else(|| error(libc::EPROTO))?;
    let effective_capabilities = capabilities.ok_or_else(|| error(libc::EPROTO))?;
    if !actor.is_live() || crate::process_namespace::mount_namespace_of(table, actor)? != namespace
    {
        return Err(error(libc::ESRCH));
    }
    // The v1 identity writer omits euid exactly when it equals uid.
    Ok(Credentials {
        uid,
        effective_uid: euid.unwrap_or(uid),
        effective_capabilities,
    })
}
fn read_regular(table: &std::path::Path, actor: ProcessIdentity) -> io::Result<String> {
    use std::{io::Read, os::unix::fs::OpenOptionsExt};
    let mut record = crate::private_fd::PrivateFile::allocate(|| {
        std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(table.join(actor.host_pid.to_string()))
    })?;
    let mut stat: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(record.as_raw_fd(), &mut stat) } < 0 {
        return Err(io::Error::last_os_error());
    }
    if stat.st_mode & libc::S_IFMT != libc::S_IFREG {
        return Err(error(libc::EPROTO));
    }
    loop {
        if unsafe { libc::flock(record.as_raw_fd(), libc::LOCK_SH) } == 0 {
            break;
        }
        let failure = io::Error::last_os_error();
        if failure.kind() != io::ErrorKind::Interrupted {
            return Err(failure);
        }
    }
    let mut text = String::new();
    record.by_ref().take(65537).read_to_string(&mut text)?;
    Ok(text)
}
fn key(p: ProcessIdentity) -> Key {
    (p.host_pid, p.start_seconds, p.start_microseconds)
}
static NEXT: AtomicU64 = AtomicU64::new(1);
fn admission_diagnostic(arguments: std::fmt::Arguments<'_>) {
    use std::io::Write;
    // Diagnostics must not replace the original owner error if stderr is closed.
    let _ = writeln!(io::stderr().lock(), "{arguments}");
}
fn admission_failure(stage: &str, actor: ProcessIdentity, failure: io::Error) -> io::Error {
    admission_diagnostic(format_args!(
        "[posix-owner] stage={stage} controller_pid={} actor={actor:?} host_errno={:?} error={failure}",
        std::process::id(),
        failure.raw_os_error()
    ));
    failure
}
fn spawn_failure(
    config: &Config,
    actor: ProcessIdentity,
    controller: ProcessIdentity,
    failure: io::Error,
) -> io::Error {
    // Snapshot only: closed stdio is legal and these numbers are not ownership proofs.
    // The holder installs null stdin after exec and inherits stdout/stderr. Never reopen or retry here.
    for fd in 0..3 {
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
        let flags_errno = if flags < 0 {
            io::Error::last_os_error().raw_os_error()
        } else {
            None
        };
        let access = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        let access_errno = if access < 0 {
            io::Error::last_os_error().raw_os_error()
        } else {
            None
        };
        admission_diagnostic(format_args!(
            "[posix-owner] stage=holder-command-spawn-stdio controller={controller:?} actor={:?} fd={fd} getfd={flags} getfd_errno={flags_errno:?} getfl={access} getfl_errno={access_errno:?} stdin=inherit stdout=inherit stderr=inherit",
            actor
        ));
    }
    admission_diagnostic(format_args!(
        "[posix-owner] stage=holder-command-spawn-context controller={controller:?} actor={:?} executable={}",
        actor,
        config.holder.display()
    ));
    admission_failure("holder-command-spawn", actor, failure)
}

#[derive(Clone)]
pub struct Config {
    pub endpoint: String,
    pub holder: PathBuf,
    pub startup_timeout: Duration,
}
#[derive(Clone, Debug)]
pub struct OwnerConfig {
    pub endpoint: String,
    pub process: ProcessIdentity,
}
impl OwnerConfig {
    /// Native init publishes this locator. Its authority is the separately
    /// retained init identity and audited Mach peer, not filesystem ownership.
    pub fn write(&self, path: &std::path::Path) -> io::Result<()> {
        use std::{io::Write, os::unix::fs::OpenOptionsExt};
        if !self.process.is_live()
            || self.endpoint.is_empty()
            || self.endpoint.contains(['\t', '\n', '\0'])
        {
            return Err(error(libc::EINVAL));
        }
        let text = format!(
            "AIMPOSIX1\t{}\t{}\t{}\t{}\n",
            self.process.host_pid,
            self.process.start_seconds,
            self.process.start_microseconds,
            self.endpoint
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
    pub fn read(path: &std::path::Path, init: ProcessIdentity) -> io::Result<Self> {
        let config = Self::read_standalone(path)?;
        if config.process != init {
            return Err(error(libc::EPERM));
        }
        Ok(config)
    }
    /// A standalone launch retains its native watcher's private locator.
    /// Every reply must still authenticate that exact controller incarnation.
    pub fn read_standalone(path: &std::path::Path) -> io::Result<Self> {
        use std::{
            io::Read,
            os::unix::fs::{MetadataExt, OpenOptionsExt},
        };
        let mut file = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(path)?;
        let metadata = file.metadata()?;
        if !metadata.is_file()
            || metadata.uid() != unsafe { libc::geteuid() }
            || metadata.mode() & 0o077 != 0
        {
            return Err(error(libc::EPERM));
        }
        let mut text = String::new();
        file.by_ref().take(1025).read_to_string(&mut text)?;
        if text.len() > 1024 || !text.ends_with('\n') {
            return Err(error(libc::EPROTO));
        }
        let fields = text.trim_end_matches('\n').split('\t').collect::<Vec<_>>();
        if fields.len() != 5 || fields[0] != "AIMPOSIX1" || fields[4].is_empty() {
            return Err(error(libc::EPROTO));
        }
        let process = ProcessIdentity {
            host_pid: fields[1].parse().map_err(|_| error(libc::EPROTO))?,
            start_seconds: fields[2].parse().map_err(|_| error(libc::EPROTO))?,
            start_microseconds: fields[3].parse().map_err(|_| error(libc::EPROTO))?,
        };
        if !process.is_live() {
            return Err(error(libc::EPERM));
        }
        Ok(Self {
            endpoint: fields[4].into(),
            process,
        })
    }
}
/// A guest process's lock owner. Its holder process starts with the first
/// request that needs it: most processes never take a POSIX lock, and on
/// Linux a process that holds none costs the kernel nothing.
struct Holder {
    owner: Owner,
    config: Config,
    controller: ProcessIdentity,
    native: Mutex<Option<Arc<Native>>>,
    registered: AtomicBool,
    requests: Mutex<BTreeMap<u64, (Operation, u64)>>,
    next_request: AtomicU64,
    dispatch: Mutex<()>,
    rebinding: AtomicBool,
}
struct Native {
    process: ProcessIdentity,
    client: Client,
    child: Mutex<Option<Child>>,
}
impl Native {
    fn spawn(
        config: &Config,
        actor: ProcessIdentity,
        controller: ProcessIdentity,
    ) -> io::Result<Self> {
        let name = format!(
            "com.aim.posix-holder.{}.{}.{}",
            controller.host_pid,
            controller.start_microseconds,
            NEXT.fetch_add(1, Ordering::Relaxed)
        );
        let endpoint = Endpoint::register(&name)?;
        let mut child = Command::new(&config.holder)
            .args([
                "--service-name",
                &name,
                "--controller-pid",
                &controller.host_pid.to_string(),
                "--controller-seconds",
                &controller.start_seconds.to_string(),
                "--controller-microseconds",
                &controller.start_microseconds.to_string(),
            ])
            .spawn()
            .map_err(|failure| spawn_failure(config, actor, controller, failure))?;
        let result = (|| {
            let process = ProcessIdentity::running(child.id() as i32)
                .map_err(|failure| admission_failure("holder-running-pid", actor, failure))?;
            let deadline = Instant::now() + config.startup_timeout;
            let client = loop {
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    return Err(admission_failure(
                        "holder-ready-timeout",
                        actor,
                        error(libc::ETIMEDOUT),
                    ));
                }
                // A ready message wakes us immediately. Bound the wait to notice early exit.
                match endpoint.accept_holder(process, left.min(Duration::from_millis(25))) {
                    Ok(client) => break client,
                    Err(failure)
                        if matches!(
                            failure.raw_os_error(),
                            Some(libc::ETIMEDOUT) | Some(libc::EINTR)
                        ) =>
                    {
                        if child.try_wait()?.is_some() {
                            return Err(admission_failure(
                                "holder-exited-before-ready",
                                actor,
                                error(libc::ECHILD),
                            ));
                        }
                    }
                    Err(failure) => {
                        return Err(admission_failure("holder-ready", actor, failure));
                    }
                }
            };
            if !actor.is_live() {
                return Err(admission_failure(
                    "holder-actor-live",
                    actor,
                    error(libc::ESRCH),
                ));
            }
            Ok((process, client))
        })();
        match result {
            Ok((process, client)) => Ok(Self {
                process,
                client,
                child: Mutex::new(Some(child)),
            }),
            Err(failure) => {
                if child
                    .try_wait()
                    .map_err(|failure| admission_failure("holder-try-wait", actor, failure))?
                    .is_none()
                {
                    child.kill().map_err(|failure| {
                        admission_failure("holder-failed-start-cleanup-kill", actor, failure)
                    })?;
                }
                child.wait().map_err(|failure| {
                    admission_failure("holder-failed-start-cleanup-wait", actor, failure)
                })?;
                Err(failure)
            }
        }
    }
}
impl Holder {
    fn new(config: &Config, owner: Owner, controller: ProcessIdentity) -> Arc<Self> {
        Arc::new(Self {
            owner,
            config: config.clone(),
            controller,
            native: Mutex::new(None),
            registered: AtomicBool::new(false),
            requests: Mutex::new(BTreeMap::new()),
            next_request: AtomicU64::new(1),
            dispatch: Mutex::new(()),
            rebinding: AtomicBool::new(false),
        })
    }
    /// The holder process, started now if it has not been.
    fn native(&self, state: &State) -> io::Result<Arc<Native>> {
        let mut native = self.native.lock().unwrap();
        if let Some(native) = native.as_ref() {
            return Ok(native.clone());
        }
        let ready = state.take_spare();
        if !self.owner.process.is_live() {
            return Err(error(libc::ESRCH));
        }
        let started = Arc::new(match ready {
            Some(n) if n.process.is_live() => n,
            _ => Native::spawn(&self.config, self.owner.process, self.controller)?,
        });
        *native = Some(started.clone());
        Ok(started)
    }
    fn started(&self) -> Option<Arc<Native>> {
        self.native.lock().unwrap().clone()
    }
    /// Live unless its holder process has died.
    fn alive(&self) -> bool {
        self.started().is_none_or(|native| native.process.is_live())
    }
    fn remap(&self, mut frame: Frame) -> io::Result<Frame> {
        if self.rebinding.load(Ordering::Acquire) {
            return Err(error(libc::EAGAIN));
        }
        let mut requests = self.requests.lock().unwrap();
        if requests.contains_key(&frame.request) {
            return Err(error(libc::EALREADY));
        }
        let native = self
            .next_request
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |next| {
                next.checked_add(1)
            })
            .map_err(|_| error(libc::EOVERFLOW))?;
        if frame.operation == Operation::Cancel {
            let (operation, waiting) = requests
                .get(&frame.ticket)
                .ok_or_else(|| error(libc::ENOENT))?;
            if *operation != Operation::Wait {
                return Err(error(libc::EINVAL));
            }
            frame.ticket = *waiting;
        }
        requests.insert(frame.request, (frame.operation, native));
        frame.request = native;
        frame.host_pid = 0;
        frame.guest_pid = 0;
        Ok(frame)
    }
    fn finished(&self, original: u64, native: u64) {
        let mut requests = self.requests.lock().unwrap();
        if requests
            .get(&original)
            .is_some_and(|(_, request)| *request == native)
        {
            requests.remove(&original);
        }
    }
    fn rebind(&self) -> io::Result<()> {
        let waits = {
            let _dispatch = self.dispatch.lock().unwrap();
            if self.rebinding.swap(true, Ordering::AcqRel) {
                return Err(admission_failure(
                    "rebind-busy",
                    self.owner.process,
                    error(libc::EBUSY),
                ));
            }
            self.requests
                .lock()
                .unwrap()
                .values()
                .filter(|(operation, _)| *operation == Operation::Wait)
                .map(|(_, request)| *request)
                .collect::<Vec<_>>()
        };
        let result = (|| {
            let holder = match self.started() {
                Some(holder) => holder,
                None => {
                    self.requests.lock().unwrap().clear();
                    return Ok(());
                }
            };
            for waiting in waits {
                let native = self
                    .next_request
                    .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |next| {
                        next.checked_add(1)
                    })
                    .map_err(|_| {
                        admission_failure(
                            "rebind-request-overflow",
                            self.owner.process,
                            error(libc::EOVERFLOW),
                        )
                    })?;
                let mut cancel = Frame::new(Operation::Cancel, native);
                cancel.ticket = waiting;
                let response = holder.client.call_right(cancel, None).map_err(|failure| {
                    admission_failure("rebind-cancel-call", self.owner.process, failure)
                })?;
                if response.errno != 0 {
                    return Err(admission_failure(
                        "rebind-cancel-reply",
                        self.owner.process,
                        error(response.errno),
                    ));
                }
            }
            self.requests.lock().unwrap().clear();
            Ok(())
        })();
        self.rebinding.store(false, Ordering::Release);
        result
    }
    fn stop(&self) -> io::Result<()> {
        let Some(native) = self.started() else {
            return Ok(());
        };
        native.stop()
    }
}
impl Native {
    fn stop(&self) -> io::Result<()> {
        let mut child = self.child.lock().unwrap();
        let Some(mut owned) = child.take() else {
            return Ok(());
        };
        let result = (|| {
            if let Some(status) = owned.try_wait()? {
                return if status.success() {
                    Ok(())
                } else {
                    Err(error(libc::ECHILD))
                };
            }
            let reply = self
                .client
                .call_right(Frame::new(Operation::Exit, u64::MAX), None)?;
            if reply.errno != 0 {
                return Err(error(reply.errno));
            }
            let deadline = Instant::now() + Duration::from_secs(2);
            loop {
                if let Some(status) = owned.try_wait()? {
                    return if status.success() {
                        Ok(())
                    } else {
                        Err(error(libc::ECHILD))
                    };
                }
                if Instant::now() >= deadline {
                    return Err(error(libc::ETIMEDOUT));
                }
                thread::sleep(Duration::from_millis(5));
            }
        })();
        if result.is_err() && owned.try_wait()?.is_none() {
            owned.kill()?;
            owned.wait()?;
        }
        result
    }
}
impl Drop for Native {
    fn drop(&mut self) {
        if let Err(failure) = self.stop() {
            eprintln!("POSIX holder cleanup: {failure}");
        }
    }
}
struct Forwarded {
    frame: Frame,
    native_request: u64,
    actor: ProcessIdentity,
    reply: crate::posix_control::Reply,
    holder: Arc<Holder>,
    pending: crate::posix_control::Pending,
}
#[derive(Clone)]
struct Namespace {
    table: PathBuf,
    init: crate::process_namespace::InitRegistration,
    standalone: bool,
}
/// Owner exits, as the kernel reports them, so a request retires the dead
/// without probing every live owner.
struct Exits {
    queue: crate::private_fd::PrivateFd,
    unwatched: AtomicBool,
}
impl Exits {
    fn new() -> io::Result<Self> {
        let queue = crate::private_fd::PrivateFd::allocate(|| {
            let fd = unsafe { libc::kqueue() };
            if fd < 0 {
                Err(io::Error::last_os_error())
            } else {
                Ok(unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) })
            }
        })?;
        Ok(Self {
            queue,
            unwatched: AtomicBool::new(false),
        })
    }
    /// An owner that exited, or was replaced, before its watch began is left to
    /// the next scan.
    fn watch(&self, process: ProcessIdentity) {
        let event = libc::kevent {
            ident: process.host_pid as usize,
            filter: libc::EVFILT_PROC,
            flags: libc::EV_ADD | libc::EV_ONESHOT,
            fflags: libc::NOTE_EXIT,
            data: 0,
            udata: std::ptr::null_mut(),
        };
        if unsafe {
            libc::kevent(
                self.queue.as_raw_fd(),
                &event,
                1,
                std::ptr::null_mut(),
                0,
                std::ptr::null(),
            )
        } < 0
            || !process.is_live()
        {
            self.unwatched.store(true, Ordering::Release);
        }
    }
    /// Whether an owner may have exited since the last call.
    fn any(&self) -> bool {
        let mut exited = self.unwatched.swap(false, Ordering::AcqRel);
        let mut events: [libc::kevent; 64] = unsafe { std::mem::zeroed() };
        let zero = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        loop {
            let count = unsafe {
                libc::kevent(
                    self.queue.as_raw_fd(),
                    std::ptr::null(),
                    0,
                    events.as_mut_ptr(),
                    events.len() as i32,
                    &zero,
                )
            };
            if count != 0 {
                exited = true;
            }
            if count < events.len() as i32 {
                break exited;
            }
        }
    }
}

#[cfg(test)]
mod diagnostics_tests;

#[cfg(test)]
mod standalone_tests;

#[cfg(test)]
mod mount_fixture {
    use crate as aim_storage;
    include!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../aim-storage/tests/support/mount_fixture.rs"
    ));
}
