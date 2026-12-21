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
struct State {
    spare: Mutex<Option<thread::JoinHandle<io::Result<Native>>>>,
    config: Config,
    controller: ProcessIdentity,
    namespace: Mutex<Option<Namespace>>,
    owners: Mutex<BTreeMap<Key, Arc<Holder>>>,
    exits: Exits,
    failures: Mutex<Vec<String>>,
}
impl State {
    fn take_spare(&self) -> Option<Native> {
        let worker = self.spare.lock().unwrap().take()?;
        match worker.join().unwrap_or_else(|_| Err(error(libc::EIO))) {
            Ok(holder) => Some(holder),
            Err(e) => {
                eprintln!("POSIX holder prelaunch failed: {e}");
                None
            }
        }
    }

    fn record(&self, failure: io::Error) {
        self.failures.lock().unwrap().push(failure.to_string());
    }
    fn retire_dead(&self) -> io::Result<()> {
        let dead = {
            let mut owners = self.owners.lock().unwrap();
            if !self.exits.any() {
                return Ok(());
            }
            let keys = owners
                .iter()
                .filter(|(_, holder)| !holder.owner.process.is_live())
                .map(|(key, _)| *key)
                .collect::<Vec<_>>();
            keys.into_iter()
                .filter_map(|key| owners.remove(&key))
                .collect::<Vec<_>>()
        };
        for holder in dead {
            if let Err(failure) = holder.stop() {
                eprintln!(
                    "[posix-owner] stage=retire-dead controller={:?} actor={:?} error={failure}",
                    self.controller, holder.owner.process
                );
                return Err(failure);
            }
        }
        Ok(())
    }
    fn retire_all(&self) -> io::Result<()> {
        let owners = std::mem::take(&mut *self.owners.lock().unwrap());
        let mut failure = self.take_spare().and_then(|n| n.stop().err());
        for holder in owners.into_values() {
            if let Err(error) = holder.stop() {
                failure = Some(error);
            }
        }
        match failure {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }
    fn admit_fork(&self, actor: ProcessIdentity) -> io::Result<Arc<Holder>> {
        let failed = |stage: &str, failure: io::Error| admission_failure(stage, actor, failure);
        let namespace = self
            .namespace
            .lock()
            .unwrap()
            .clone()
            .ok_or_else(|| failed("fork-bound-namespace", error(libc::EPERM)))?;
        // This root was supplied by the native watcher launcher, never by a
        // request payload. Descendants still need a live admitted XNU parent.
        if namespace.standalone && actor == namespace.init.process {
            crate::process_namespace::mount_namespace_of(&namespace.table, actor)?;
            let holder = Holder::new(
                &self.config,
                Owner {
                    process: actor,
                    guest_pid: actor.host_pid,
                },
                self.controller,
            );
            let mut owners = self.owners.lock().unwrap();
            let holder = owners.entry(key(actor)).or_insert(holder).clone();
            self.exits.watch(actor);
            return Ok(holder);
        }
        let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
        let size = std::mem::size_of_val(&info) as i32;
        if unsafe {
            libc::proc_pidinfo(
                actor.host_pid,
                libc::PROC_PIDTBSDINFO,
                1,
                (&mut info as *mut libc::proc_bsdinfo).cast(),
                size,
            )
        } != size
        {
            return Err(failed("fork-actor-metadata", error(libc::ESRCH)));
        }
        let parent=self.owners.lock().unwrap().values().find(|holder|holder.owner.process.host_pid==info.pbi_ppid as i32&&holder.owner.process.is_live()).cloned().ok_or_else(||{admission_diagnostic(format_args!("[posix-owner] stage=fork-parent-lookup controller={:?} actor={actor:?} parent_host_pid={}",self.controller,info.pbi_ppid));failed("fork-parent-lookup",error(libc::EPERM))})?;
        let init = if namespace.standalone {
            if !namespace.init.process.is_live() {
                return Err(error(libc::ESRCH));
            }
            namespace.init.clone()
        } else {
            crate::process_namespace::InitRegistration::read(&namespace.table)
                .map_err(|failure| failed("fork-init-record", failure))?
        };
        let parent_namespace =
            crate::process_namespace::mount_namespace_of(&namespace.table, parent.owner.process)
                .map_err(|failure| failed("fork-parent-namespace", failure))?;
        let child_namespace = crate::process_namespace::mount_namespace_of(&namespace.table, actor)
            .map_err(|failure| {
                failed(
                    "fork-child-namespace",
                    if failure.kind() == io::ErrorKind::NotFound {
                        error(libc::EPERM)
                    } else {
                        failure
                    },
                )
            })?;
        // CLONE_NEWNS/unshare may change the child's filesystem view. Both
        // native receipts must still attest their exact live process births;
        // neither a namespace name from a request nor ppid alone admits it.
        if init.process != namespace.init.process
            || init.mount_namespace != namespace.init.mount_namespace
        {
            return Err(failed("fork-namespace-match", error(libc::EPERM)));
        }
        if !actor.is_live() || !parent.owner.process.is_live() {
            return Err(failed("fork-parent-child-live", error(libc::ESRCH)));
        }
        let owner = Owner {
            process: actor,
            guest_pid: if !namespace.standalone && actor == namespace.init.process {
                1
            } else {
                actor.host_pid
            },
        };
        let holder = Holder::new(&self.config, owner, self.controller);
        if !actor.is_live() || !parent.owner.process.is_live() {
            holder
                .stop()
                .map_err(|failure| failed("fork-holder-stop", failure))?;
            return Err(failed("fork-post-spawn-live", error(libc::ESRCH)));
        }
        if crate::process_namespace::mount_namespace_of(&namespace.table, actor)
            .map_err(|failure| failed("fork-post-child-namespace", failure))?
            != child_namespace
            || crate::process_namespace::mount_namespace_of(&namespace.table, parent.owner.process)
                .map_err(|failure| failed("fork-post-parent-namespace", failure))?
                != parent_namespace
        {
            holder
                .stop()
                .map_err(|failure| failed("fork-holder-stop", failure))?;
            return Err(failed("fork-post-namespace-match", error(libc::EPERM)));
        }
        let mut owners = self.owners.lock().unwrap();
        if let Some(existing) = owners.get(&key(actor)).cloned() {
            drop(owners);
            holder
                .stop()
                .map_err(|failure| failed("fork-duplicate-holder-stop", failure))?;
            return Ok(existing);
        }
        owners.insert(key(actor), holder.clone());
        self.exits.watch(actor);
        Ok(holder)
    }
    fn external_namespace(&self, actor: ProcessIdentity) -> io::Result<String> {
        let namespace = self
            .namespace
            .lock()
            .unwrap()
            .clone()
            .ok_or_else(|| error(libc::EPERM))?;
        if namespace.standalone {
            return Err(error(libc::EPERM));
        }
        let init = crate::process_namespace::InitRegistration::read(&namespace.table)?;
        if init.process != self.controller
            || init.process != namespace.init.process
            || init.mount_namespace != namespace.init.mount_namespace
        {
            return Err(error(libc::EPERM));
        }
        let entry = crate::process_namespace::InitNamespaceEntry::read(
            &namespace.table,
            actor,
            init.process,
        )?;
        let current = entry.namespace;
        if crate::process_namespace::mount_namespace_of(&namespace.table, actor)? != current {
            return Err(error(libc::EPERM));
        }
        crate::mount_namespace::Namespace::open(
            namespace
                .table
                .parent()
                .and_then(std::path::Path::parent)
                .ok_or_else(|| error(libc::EPROTO))?,
            &current,
        )?
        .read()?;
        // Namespace entry is a privileged operation; the native owner reads the
        // retained guest identity, never UID or guest PID claims in a Mach frame.
        let credentials = read_credentials(&namespace.table, actor)?;
        if credentials.effective_capabilities & ((1 << 21) | (1 << 18)) != ((1 << 21) | (1 << 18)) {
            return Err(error(libc::EPERM));
        }
        if !actor.is_live() {
            return Err(error(libc::ESRCH));
        }
        Ok(current)
    }
    fn admit_external(&self, actor: ProcessIdentity) -> io::Result<Arc<Holder>> {
        // Entries exist only for external actors, so they are retired as one
        // joins or exits, not on every request.
        if let Some(namespace) = self.namespace.lock().unwrap().clone() {
            crate::process_namespace::InitNamespaceEntry::retire_dead(
                &namespace.table,
                self.controller,
            )?;
        }
        let namespace = self.external_namespace(actor)?;
        let init = self
            .namespace
            .lock()
            .unwrap()
            .clone()
            .ok_or_else(|| error(libc::EPERM))?
            .init;
        let guest_pid = if actor == init.process {
            1
        } else {
            actor.host_pid
        };
        let holder = Holder::new(
            &self.config,
            Owner {
                process: actor,
                guest_pid,
            },
            self.controller,
        );
        let validation = self.external_namespace(actor);
        if !matches!(validation,Ok(ref current)if *current==namespace) {
            holder.stop()?;
            return Err(validation.err().unwrap_or_else(|| error(libc::EPERM)));
        }
        let mut owners = self.owners.lock().unwrap();
        if let Some(existing) = owners.get(&key(actor)).cloned() {
            drop(owners);
            holder.stop()?;
            return Ok(existing);
        }
        // This native-created Holder is the revocable process capability. Its key
        // includes the audited actor birth; retire_dead destroys its final lock owner.
        owners.insert(key(actor), holder.clone());
        self.exits.watch(actor);
        Ok(holder)
    }
    fn begin(&self, request: Request) -> io::Result<Option<Forwarded>> {
        let Request {
            frame,
            proof,
            actor,
            reply,
        } = request;
        let holder = self.owners.lock().unwrap().get(&key(actor)).cloned();
        let holder = if holder.is_none()
            && matches!(
                frame.operation,
                Operation::Attach | Operation::ExternalAttach
            ) {
            match if frame.operation == Operation::ExternalAttach {
                self.admit_external(actor)
            } else {
                self.admit_fork(actor)
            } {
                Ok(holder) => Some(holder),
                Err(failure) => {
                    let mut response = frame;
                    response.host_pid = 0;
                    response.guest_pid = 0;
                    response.errno = failure.raw_os_error().unwrap_or(libc::EPERM);
                    reply.send(response)?;
                    return Ok(None);
                }
            }
        } else {
            holder
        };
        if matches!(
            frame.operation,
            Operation::Attach | Operation::ExternalAttach
        ) {
            let mut response = frame;
            response.host_pid = 0;
            response.guest_pid = 0;
            response.errno = match holder.as_ref() {
                Some(holder)
                    if holder.owner.process == actor && actor.is_live() && holder.alive() =>
                {
                    match holder.rebind() {
                        Ok(()) => {
                            response.guest_pid = holder.owner.guest_pid;
                            response.ticket = u64::from(holder.registered.load(Ordering::Acquire));
                            0
                        }
                        Err(failure) => failure.raw_os_error().unwrap_or(libc::EIO),
                    }
                }
                _ => libc::EPERM,
            };
            reply.send(response)?;
            return Ok(None);
        }
        // Without a holder process nothing is registered, so a close releases
        // nothing.
        if frame.operation == Operation::Close
            && holder
                .as_ref()
                .is_some_and(|holder| holder.owner.process == actor && holder.started().is_none())
        {
            reply.send(frame)?;
            return Ok(None);
        }
        let prepared = (|| {
            let holder = holder.ok_or_else(|| error(libc::EPERM))?;
            if !actor.is_live() || holder.owner.process != actor || !holder.alive() {
                return Err(error(libc::ESRCH));
            }
            if frame.operation == Operation::Exit {
                return Err(error(libc::EPERM));
            }
            if holder.started().is_none() && frame.operation == Operation::Cancel {
                return Err(error(libc::ENOENT));
            }
            // The Mach send copies the right. Pin its owner through the
            // send instead of acquiring another send reference per request.
            let endpoint = holder.native(self)?;
            // An attach to this holder (an exec of the same process) may find files
            // registered before it; the attach reply says so.
            if frame.operation == Operation::Register {
                holder.registered.store(true, Ordering::Release);
            }
            // Forward in endpoint receive order, before starting a reply waiter.
            // Cancel must not overtake the corresponding Wait reservation.
            let dispatch = holder.dispatch.lock().unwrap();
            let native = holder.remap(frame)?;
            let pending = match endpoint.client.begin_right(native, proof.as_ref()) {
                Ok(value) => value,
                Err(failure) => {
                    holder.finished(frame.request, native.request);
                    return Err(failure);
                }
            };
            drop(dispatch);
            Ok((holder, pending, native.request))
        })();
        match prepared {
            Ok((holder, pending, native_request)) => Ok(Some(Forwarded {
                frame,
                native_request,
                actor,
                reply,
                holder,
                pending,
            })),
            Err(failure) => {
                let mut response = frame;
                response.errno = failure.raw_os_error().unwrap_or(libc::EIO);
                reply.send(response)?;
                Ok(None)
            }
        }
    }
    fn handle(&self, forwarded: Forwarded) -> io::Result<()> {
        let Forwarded {
            frame,
            native_request,
            actor,
            reply,
            holder,
            pending,
        } = forwarded;
        let mut response = frame;
        let result = (|| {
            response = loop {
                match pending.wait(Duration::from_millis(100)) {
                    Ok(value) => break value,
                    Err(failure)
                        if matches!(
                            failure.raw_os_error(),
                            Some(libc::ETIMEDOUT) | Some(libc::EINTR)
                        ) =>
                    {
                        if !actor.is_live() || !holder.alive() {
                            return Err(error(libc::ESRCH));
                        }
                    }
                    Err(failure) => return Err(failure),
                }
            };
            if frame.operation == Operation::Get && response.errno == 0 && response.range.kind != 2
            {
                // The controller's exact live holder registry is authoritative. Host
                // processes outside this guest namespace have no guest PID.
                let owners = self.owners.lock().unwrap();
                response.guest_pid = owners
                    .values()
                    .find(|entry| {
                        entry.started().is_some_and(|native| {
                            native.process.host_pid == response.host_pid && native.process.is_live()
                        }) && entry.owner.process.is_live()
                    })
                    .map_or(0, |entry| entry.owner.guest_pid);
                response.host_pid = 0;
            }
            Ok(())
        })();
        if let Err(failure) = result {
            response.errno = failure.raw_os_error().unwrap_or(libc::EIO);
        }
        holder.finished(frame.request, native_request);
        response.request = frame.request;
        reply.send(response)
    }
}
pub struct Controller {
    config: Config,
    process: ProcessIdentity,
    state: Arc<State>,
    stop: Arc<AtomicBool>,
    thread: Mutex<Option<thread::JoinHandle<io::Result<()>>>>,
}
impl Controller {
    pub fn start(config: Config) -> io::Result<Self> {
        Self::start_inner(config, false)
    }

    /// During DATA attachment, prepare one authenticated process with no
    /// guest identity or descriptors. Only an admitted owner can claim it.
    pub fn start_for_boot(config: Config) -> io::Result<Self> {
        Self::start_inner(config, true)
    }

    fn start_inner(config: Config, prelaunch: bool) -> io::Result<Self> {
        if config.startup_timeout.is_zero()
            || !config.holder.is_absolute()
            || !config.holder.is_file()
        {
            return Err(error(libc::EINVAL));
        }
        let endpoint = Endpoint::register(&config.endpoint)?;
        let process = ProcessIdentity::running(std::process::id() as i32)?;
        let state = Arc::new(State {
            config: config.clone(),
            controller: process,
            spare: Mutex::new(None),
            namespace: Mutex::new(None),
            owners: Mutex::new(BTreeMap::new()),
            exits: Exits::new()?,
            failures: Mutex::new(Vec::new()),
        });
        let stop = Arc::new(AtomicBool::new(false));
        let serving = state.clone();
        let stopped = stop.clone();
        let thread = thread::Builder::new()
            .name("posix-controller".into())
            .spawn(move || {
                if prelaunch {
                    let config = serving.config.clone();
                    match thread::Builder::new()
                        .name("posix-spare".into())
                        .spawn(move || Native::spawn(&config, process, process))
                    {
                        Ok(worker) => *serving.spare.lock().unwrap() = Some(worker),
                        Err(e) => eprintln!("POSIX holder prelaunch thread: {e}"),
                    }
                }
                let mut requests: Vec<thread::JoinHandle<io::Result<()>>> = Vec::new();
                let result = (|| {
                    while !stopped.load(Ordering::Acquire) {
                        for index in (0..requests.len()).rev() {
                            if requests[index].is_finished() {
                                match requests.swap_remove(index).join() {
                                    Ok(Ok(())) => {}
                                    Ok(Err(failure)) => serving.record(failure),
                                    Err(_) => return Err(error(libc::EIO)),
                                }
                            }
                        }
                        let received = endpoint.receive(Duration::from_millis(50));
                        // Reap once after each receive, including idle timeouts,
                        // before a new request can observe a dead owner.
                        serving.retire_dead()?;
                        match received {
                            Ok(request) => {
                                match serving.begin(request) {
                                    Ok(Some(forwarded)) => {
                                        // Only F_SETLKW can sleep on a lock conflict.
                                        // Drain the other replies here instead of
                                        // imposing a timing-dependent EAGAIN limit
                                        // on unrelated operations and sleepers.
                                        if forwarded.frame.operation == Operation::Wait {
                                            let state = serving.clone();
                                            requests.push(thread::spawn(move || {
                                                state.handle(forwarded)
                                            }));
                                        } else if let Err(failure) = serving.handle(forwarded) {
                                            serving.record(failure);
                                        }
                                    }
                                    Ok(None) => {}
                                    Err(failure) => serving.record(failure),
                                }
                            }
                            Err(failure)
                                if matches!(
                                    failure.raw_os_error(),
                                    Some(libc::ETIMEDOUT) | Some(libc::EINTR)
                                ) => {}
                            Err(failure)
                                if matches!(
                                    failure.raw_os_error(),
                                    Some(libc::ESRCH) | Some(libc::EPERM) | Some(libc::EPROTO)
                                ) =>
                            {
                                serving.record(failure)
                            }
                            Err(failure) => return Err(failure),
                        }
                    }
                    Ok(())
                })();
                if let Err(failure) = &result {
                    eprintln!(
                        "[posix-owner] stage=controller-terminal controller={:?} error={failure}",
                        serving.controller
                    );
                }
                let cleanup = serving.retire_all();
                for request in requests {
                    match request.join() {
                        Ok(Ok(())) => {}
                        Ok(Err(failure)) => serving.record(failure),
                        Err(_) => serving.record(error(libc::EIO)),
                    }
                }
                result.and(cleanup)
            })?;
        Ok(Self {
            config,
            process,
            state,
            stop,
            thread: Mutex::new(Some(thread)),
        })
    }
    /// Bind the native namespace receipt directory, already verified by boot
    /// to be outside all guest-visible mounts.
    pub fn bind_namespace(
        &self,
        table: &std::path::Path,
        init: &crate::process_namespace::InitRegistration,
    ) -> io::Result<()> {
        let table = std::fs::canonicalize(table)?;
        let current = crate::process_namespace::InitRegistration::read(&table)?;
        if current.process != init.process
            || current.mount_namespace != init.mount_namespace
            || init.process != self.process
        {
            return Err(error(libc::EPERM));
        }
        let mut namespace = self.state.namespace.lock().unwrap();
        if let Some(prior) = namespace.as_ref() {
            if prior.table == table
                && prior.init.process == init.process
                && prior.init.mount_namespace == init.mount_namespace
            {
                return Ok(());
            }
            return Err(error(libc::EBUSY));
        }
        *namespace = Some(Namespace {
            table,
            init: init.clone(),
            standalone: false,
        });
        Ok(())
    }
    /// The detached private-PID-namespace watcher admits its initial guest by
    /// the launcher's actual incarnation; no Android init/PID-1 is invented.
    pub fn bind_standalone(
        &self,
        table: &std::path::Path,
        root: ProcessIdentity,
    ) -> io::Result<()> {
        if !root.is_live() {
            return Err(error(libc::ESRCH));
        }
        let mut namespace = self.state.namespace.lock().unwrap();
        if namespace.is_some() {
            return Err(error(libc::EBUSY));
        }
        *namespace = Some(Namespace {
            table: std::fs::canonicalize(table)?,
            init: crate::process_namespace::InitRegistration {
                process: root,
                mount_namespace: String::new(),
            },
            standalone: true,
        });
        Ok(())
    }
    /// Native admission passes the actual launched child/namespace receipt.
    /// No Mach frame, Darwin UID, or guest-supplied PID can create this entry.
    /// Its holder process starts at its first lock, as a fork child's does.
    pub fn register_guest(&self, owner: Owner) -> io::Result<()> {
        if self.stop.load(Ordering::Acquire)
            || !self.process.is_live()
            || !owner.process.is_live()
            || owner.guest_pid <= 0
        {
            return Err(error(libc::ESRCH));
        }
        self.state.retire_dead()?;
        let mut owners = self.state.owners.lock().unwrap();
        if let Some(holder) = owners.get(&key(owner.process)) {
            if holder.owner != owner {
                return Err(error(libc::EINVAL));
            }
            if !holder.alive() {
                return Err(error(libc::ECHILD));
            }
            return Ok(());
        }
        if owners
            .values()
            .any(|entry| entry.owner.guest_pid == owner.guest_pid && entry.owner.process.is_live())
        {
            return Err(error(libc::EEXIST));
        }
        owners.insert(
            key(owner.process),
            Holder::new(&self.config, owner, self.process),
        );
        self.state.exits.watch(owner.process);
        Ok(())
    }
    /// The holder process of the registered `owner`, once its first lock
    /// has claimed it.
    pub fn holder_process(&self, owner: ProcessIdentity) -> Option<ProcessIdentity> {
        let owners = self.state.owners.lock().unwrap();
        Some(owners.get(&key(owner))?.started()?.process)
    }
    /// Native exec handoff retires old blocking requests, while keeping the
    /// same process's file-backed locks and cached holder descriptors.
    pub fn rebind_guest(&self, owner: Owner) -> io::Result<()> {
        let holder = self
            .state
            .owners
            .lock()
            .unwrap()
            .get(&key(owner.process))
            .cloned()
            .ok_or_else(|| error(libc::ESRCH))?;
        if holder.owner != owner || !owner.process.is_live() {
            return Err(error(libc::ESRCH));
        }
        holder.rebind()
    }
    /// Native wait/reap retains the birth receipt even after the PID is gone.
    pub fn guest_exited(&self, owner: Owner) -> io::Result<()> {
        if owner.process.is_live() {
            return Err(error(libc::EBUSY));
        }
        let holder = {
            let mut owners = self.state.owners.lock().unwrap();
            if let Some(holder) = owners.get(&key(owner.process)) {
                if holder.owner != owner {
                    return Err(error(libc::EPERM));
                }
            }
            owners.remove(&key(owner.process))
        };
        if let Some(holder) = holder {
            holder.stop()?;
        }
        if let Some(namespace) = self
            .state
            .namespace
            .lock()
            .unwrap()
            .clone()
            .filter(|namespace| !namespace.standalone)
        {
            crate::process_namespace::InitNamespaceEntry::retire_dead(
                &namespace.table,
                self.process,
            )?;
        }
        Ok(())
    }
    pub fn owner_config(&self) -> io::Result<OwnerConfig> {
        if self.stop.load(Ordering::Acquire) || !self.process.is_live() {
            return Err(error(libc::ESRCH));
        }
        Ok(OwnerConfig {
            endpoint: self.config.endpoint.clone(),
            process: self.process,
        })
    }
    pub fn failures(&self) -> Vec<String> {
        self.state.failures.lock().unwrap().clone()
    }
    pub fn shutdown(&self) -> io::Result<()> {
        self.join()
    }
    fn join(&self) -> io::Result<()> {
        self.stop.store(true, Ordering::Release);
        let thread = self.thread.lock().map_err(|_| error(libc::EIO))?.take();
        match thread {
            Some(thread) => thread.join().map_err(|_| error(libc::EIO))?,
            None => Ok(()),
        }
    }
}
impl Drop for Controller {
    fn drop(&mut self) {
        if let Err(failure) = self.join() {
            eprintln!("POSIX controller shutdown: {failure}");
        }
    }
}

#[cfg(test)]
mod diagnostics_tests {
    use super::*;
    use std::{
        ffi::CString,
        fs::File,
        os::fd::{AsRawFd, FromRawFd, OwnedFd},
    };
    struct Stderr {
        saved: OwnedFd,
        capture: File,
    }
    impl Stderr {
        fn capture(path: &std::path::Path) -> Self {
            let capture = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create_new(true)
                .open(path)
                .unwrap();
            let saved = unsafe { libc::fcntl(2, libc::F_DUPFD_CLOEXEC, 3) };
            assert!(saved >= 0);
            assert_eq!(unsafe { libc::dup2(capture.as_raw_fd(), 2) }, 2);
            Self {
                saved: unsafe { OwnedFd::from_raw_fd(saved) },
                capture,
            }
        }
        fn text(&self) -> String {
            use std::os::unix::fs::FileExt;
            let mut bytes = vec![0; self.capture.metadata().unwrap().len() as usize];
            self.capture.read_exact_at(&mut bytes, 0).unwrap();
            String::from_utf8(bytes).unwrap()
        }
    }
    impl Drop for Stderr {
        fn drop(&mut self) {
            assert_eq!(unsafe { libc::dup2(self.saved.as_raw_fd(), 2) }, 2);
        }
    }
    struct Actions(libc::posix_spawn_file_actions_t);
    impl Drop for Actions {
        fn drop(&mut self) {
            assert_eq!(
                unsafe { libc::posix_spawn_file_actions_destroy(&mut self.0) },
                0
            );
        }
    }
    #[test]
    fn native_spawn_file_action_failure_preserves_errno_and_stage() {
        const MARKER: &str = "posix-native-spawn-diagnostics-fixture";
        if !std::env::args().any(|arg| arg == MARKER) {
            let output=Command::new(std::env::current_exe().unwrap()).args(["--exact","posix_broker::diagnostics_tests::native_spawn_file_action_failure_preserves_errno_and_stage","--skip",MARKER,"--nocapture"]).output().unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(
                String::from_utf8_lossy(&output.stdout)
                    .contains("NATIVE_SPAWN_DIAGNOSTICS_EXECUTED")
            );
            return;
        }
        let actual = ProcessIdentity::running(std::process::id() as i32).unwrap();
        let root = std::env::temp_dir().join(format!(
            "aim-posix-spawn-diag-{}-{}",
            actual.host_pid, actual.start_microseconds
        ));
        std::fs::create_dir(&root).unwrap();
        let capture = Stderr::capture(&root.join("stderr"));
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(root.join("source"))
            .unwrap();
        let raw = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 128) };
        assert!(raw >= 128);
        let source = unsafe { OwnedFd::from_raw_fd(raw) };
        let mut actions = Actions(unsafe { std::mem::zeroed() });
        assert_eq!(
            unsafe { libc::posix_spawn_file_actions_init(&mut actions.0) },
            0
        );
        assert_eq!(
            unsafe { libc::posix_spawn_file_actions_adddup2(&mut actions.0, raw, 2) },
            0
        );
        drop(source);
        assert_eq!(unsafe { libc::fcntl(raw, libc::F_GETFD) }, -1);
        assert_eq!(io::Error::last_os_error().raw_os_error(), Some(libc::EBADF));
        let executable = CString::new("/usr/bin/true").unwrap();
        let arguments = [
            executable.as_ptr() as *mut libc::c_char,
            std::ptr::null_mut(),
        ];
        let environment = [std::ptr::null_mut()];
        let mut pid = 0;
        let returned = unsafe {
            libc::posix_spawn(
                &mut pid,
                executable.as_ptr(),
                &actions.0,
                std::ptr::null(),
                arguments.as_ptr(),
                environment.as_ptr(),
            )
        };
        if returned == 0 {
            assert_eq!(unsafe { libc::waitpid(pid, std::ptr::null_mut(), 0) }, pid);
        }
        assert_eq!(
            returned,
            libc::EBADF,
            "actual invalid owned file action must fail before execution"
        );
        drop(actions);
        let config = Config {
            endpoint: "unused-native-spawn-diagnostics".into(),
            holder: PathBuf::from("/usr/bin/true"),
            startup_timeout: Duration::from_secs(1),
        };
        let owner = Owner {
            process: actual,
            guest_pid: 1,
        };
        let failure = error(returned);
        let kind = failure.kind();
        let message = failure.to_string();
        let preserved = spawn_failure(&config, owner.process, actual, failure);
        assert_eq!(preserved.raw_os_error(), Some(libc::EBADF));
        assert_eq!(preserved.kind(), kind);
        assert_eq!(preserved.to_string(), message);
        let text = capture.text();
        let prefix = format!(
            "[posix-owner] stage=holder-command-spawn controller_pid={} ",
            actual.host_pid
        );
        assert_eq!(
            text.lines()
                .filter(|line| line.starts_with(&prefix))
                .count(),
            1,
            "{text}"
        );
        assert!(text.contains("host_errno=Some(9)"), "{text}");
        assert!(text.contains(&format!("actor={actual:?}")), "{text}");
        for fd in 0..3 {
            assert_eq!(
                text.lines()
                    .filter(|line| line.contains("stage=holder-command-spawn-stdio ")
                        && line.contains(&format!(" fd={fd} ")))
                    .count(),
                1,
                "{text}"
            );
        }
        assert!(
            text.contains("stdin=inherit stdout=inherit stderr=inherit"),
            "{text}"
        );
        // fd2 is our capture alias here, not an unowned inherited descriptor.
        assert_eq!(unsafe { libc::close(2) }, 0);
        let closed = std::panic::catch_unwind(|| {
            spawn_failure(&config, owner.process, actual, error(returned))
        })
        .unwrap();
        assert_eq!(closed.raw_os_error(), Some(libc::EBADF));
        assert_eq!(closed.to_string(), message);
        drop(capture);
        drop(file);
        std::fs::remove_dir_all(root).unwrap();
        println!("NATIVE_SPAWN_DIAGNOSTICS_EXECUTED");
    }
}

#[cfg(test)]
mod standalone_tests {
    use super::*;
    use crate::process_namespace::register_mount_namespace;
    use std::os::unix::fs::PermissionsExt;

    struct Fixture(PathBuf, Child);
    impl Drop for Fixture {
        fn drop(&mut self) {
            if self.1.try_wait().unwrap().is_none() {
                self.1.kill().unwrap();
            }
            self.1.wait().unwrap();
            std::fs::remove_dir_all(&self.0).unwrap();
        }
    }
    #[test]
    fn standalone_admits_only_root_and_authenticated_descendants_across_mount_namespaces() {
        for child_namespace in ["parent", "other"] {
            standalone_fork_admission(child_namespace);
        }
    }
    fn standalone_fork_admission(child_namespace: &str) {
        let root = ProcessIdentity::running(std::process::id() as i32).unwrap();
        let child = Command::new("/bin/sleep").arg("60").spawn().unwrap();
        let actor = ProcessIdentity::running(child.id() as i32).unwrap();
        let table = std::env::temp_dir().join(format!("aim-posix-admit-{}", actor.host_pid));
        std::fs::create_dir(&table).unwrap();
        let fixture = Fixture(table.clone(), child);
        register_mount_namespace(&table, root, "parent").unwrap();
        register_mount_namespace(&table, actor, "parent").unwrap();
        let controller = Controller {
            config: Config {
                endpoint: "unused-admission".into(),
                holder: PathBuf::new(),
                startup_timeout: Duration::from_secs(1),
            },
            process: root,
            state: Arc::new(State {
                config: Config {
                    endpoint: "unused-admission".into(),
                    holder: PathBuf::new(),
                    startup_timeout: Duration::from_secs(1),
                },
                controller: root,
                spare: Mutex::new(None),
                namespace: Mutex::new(None),
                owners: Mutex::new(BTreeMap::new()),
                exits: Exits::new().unwrap(),
                failures: Mutex::new(Vec::new()),
            }),
            stop: Arc::new(AtomicBool::new(false)),
            thread: Mutex::new(None),
        };
        controller.bind_standalone(&table, root).unwrap();
        assert_eq!(
            controller
                .state
                .external_namespace(actor)
                .unwrap_err()
                .raw_os_error(),
            Some(libc::EPERM)
        );
        assert_eq!(
            controller
                .state
                .admit_fork(actor)
                .err()
                .unwrap()
                .raw_os_error(),
            Some(libc::EPERM)
        );
        let initial = controller.state.admit_fork(root).unwrap();
        assert_eq!(initial.owner.guest_pid, root.host_pid);
        assert!(initial.started().is_none());
        let foreign = ProcessIdentity::running(unsafe { libc::getppid() }).unwrap();
        register_mount_namespace(&table, foreign, "parent").unwrap();
        assert_eq!(
            controller
                .state
                .admit_fork(foreign)
                .err()
                .unwrap()
                .raw_os_error(),
            Some(libc::EPERM)
        );
        let forged = ProcessIdentity {
            start_seconds: actor.start_seconds + 1,
            ..actor
        };
        assert_eq!(
            controller
                .state
                .admit_fork(forged)
                .err()
                .unwrap()
                .raw_os_error(),
            Some(libc::ESRCH)
        );
        super::mount_fixture::overwrite(
            &table,
            actor.host_pid,
            format!(
                "AIMPROCNS1\t{}\t{}\t{}\tother\n",
                forged.host_pid, forged.start_seconds, forged.start_microseconds
            ),
        )
        .unwrap();
        assert_eq!(
            controller
                .state
                .admit_fork(actor)
                .err()
                .unwrap()
                .raw_os_error(),
            Some(libc::ESRCH)
        );
        assert_eq!(controller.state.owners.lock().unwrap().len(), 1);
        for invalid in ["", "../foreign", "bad\0namespace", "bad\nnamespace"] {
            super::mount_fixture::overwrite(
                &table,
                actor.host_pid,
                format!(
                    "AIMPROCNS1\t{}\t{}\t{}\t{invalid}\n",
                    actor.host_pid, actor.start_seconds, actor.start_microseconds
                ),
            )
            .unwrap();
            assert_eq!(
                controller
                    .state
                    .admit_fork(actor)
                    .err()
                    .unwrap()
                    .raw_os_error(),
                Some(libc::EPROTO)
            );
        }
        assert_eq!(controller.state.owners.lock().unwrap().len(), 1);
        register_mount_namespace(&table, actor, child_namespace).unwrap();
        let admitted = controller.state.admit_fork(actor).unwrap();
        assert_eq!(
            admitted.owner,
            Owner {
                process: actor,
                guest_pid: actor.host_pid
            }
        );
        assert!(!Arc::ptr_eq(&initial, &admitted));
        assert!(admitted.started().is_none());
        assert!(!table.join("namespace-init").exists());
        let locator = table.join("posix-control-owner");
        controller.owner_config().unwrap().write(&locator).unwrap();
        assert_eq!(
            OwnerConfig::read_standalone(&locator).unwrap().process,
            root
        );
        std::fs::set_permissions(&locator, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(
            OwnerConfig::read_standalone(&locator)
                .unwrap_err()
                .raw_os_error(),
            Some(libc::EPERM)
        );
        controller.shutdown().unwrap();
        drop(fixture);
    }
}

#[cfg(test)]
mod mount_fixture {
    use crate as aim_storage;
    include!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../aim-storage/tests/support/mount_fixture.rs"
    ));
}
