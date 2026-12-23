//! Record locks (`fcntl`): a process's own are in the table its runtime's
//! processes share, an open file description's with the host.
use crate::errno::{self, Errno};
use aim_storage::{
    inode_lease::Identity,
    kernfs::record_lock::{self, InodeLocks, Range},
    posix_control::{self, Frame, Operation, Owner},
    process_namespace::ProcessIdentity,
};
use std::{
    io,
    os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
fn io(error: std::io::Error) -> Errno {
    errno::from_darwin(error.raw_os_error().unwrap_or(libc::EIO))
}
/// Linux arm64 `struct flock`.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct LinuxFlock {
    pub kind: i16,
    pub whence: i16,
    pub pad: i32,
    pub start: i64,
    pub len: i64,
    pub pid: i32,
    pub pad2: i32,
}
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Command {
    Get,
    Set,
    Wait,
}

// Darwin's open-file-description locks (sys/fcntl.h, private).
const DARWIN_F_OFD_SETLK: i32 = 90;
const DARWIN_F_OFD_GETLK: i32 = 92;

/// The host's lock call of `range` on `fd`'s description: the lock found.
fn host_lock(fd: BorrowedFd<'_>, command: i32, range: Range) -> io::Result<Range> {
    let mut lock = libc::flock {
        l_start: range.start,
        l_len: range.len,
        l_pid: 0,
        l_type: match range.kind {
            record_lock::READ => libc::F_RDLCK,
            record_lock::WRITE => libc::F_WRLCK,
            _ => libc::F_UNLCK,
        },
        l_whence: libc::SEEK_SET as i16,
    };
    // SAFETY: fcntl with a local struct flock.
    if unsafe { libc::fcntl(fd.as_raw_fd(), command, &mut lock) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(Range {
        kind: match lock.l_type {
            libc::F_RDLCK => record_lock::READ,
            libc::F_WRLCK => record_lock::WRITE,
            _ => record_lock::UNLOCK,
        },
        start: lock.l_start,
        len: lock.l_len,
    })
}
/// The lock in the way of `range` that a description other than `fd`'s has.
fn held_by_another(fd: BorrowedFd<'_>, range: Range) -> io::Result<Option<Range>> {
    let found = host_lock(fd, DARWIN_F_OFD_GETLK, range)?;
    Ok((found.kind != record_lock::UNLOCK).then_some(found))
}
/// The lock in the way of `range` that any description of `fd`'s inode has,
/// `fd`'s own too, which a new description finds.
fn held_by_any(fd: BorrowedFd<'_>, inode: Identity, range: Range) -> io::Result<Option<Range>> {
    if let Some(found) = held_by_another(fd, range)? {
        return Ok(Some(found));
    }
    let path = std::ffi::CString::new(format!("/.vol/{}/{}", inode.dev, inode.ino)).unwrap();
    let flags = libc::O_RDONLY | libc::O_NONBLOCK | libc::O_CLOEXEC;
    let new = aim_storage::private_fd::PrivateFd::allocate(|| {
        // SAFETY: a host path; the descriptor is new.
        match unsafe { libc::open(path.as_ptr(), flags) } {
            fd if fd < 0 => Err(io::Error::last_os_error()),
            fd => Ok(unsafe { OwnedFd::from_raw_fd(fd) }),
        }
    });
    match new {
        Ok(new) => held_by_another(new.as_fd(), range),
        // An inode without a name left.
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// What `input` asks of `fd`: the range, and the inode it is in.
fn request(
    fd: BorrowedFd<'_>,
    command: Command,
    input: &LinuxFlock,
) -> Result<(Identity, Range), Errno> {
    let mut stat: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(fd.as_raw_fd(), &mut stat) } < 0 {
        return Err(errno::last());
    }
    let position = if input.whence == 1 {
        let position = unsafe { libc::lseek(fd.as_raw_fd(), 0, libc::SEEK_CUR) };
        if position < 0 {
            return Err(errno::last());
        }
        position
    } else {
        0
    };
    let range = record_lock::normalize(
        input.kind,
        input.whence,
        input.start,
        input.len,
        position,
        stat.st_size,
    )
    .map_err(io)?;
    if command != Command::Get && range.kind != record_lock::UNLOCK {
        let access = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_GETFL) };
        if access < 0 {
            return Err(errno::last());
        }
        let access = access & libc::O_ACCMODE;
        if range.kind == record_lock::READ && access == libc::O_WRONLY
            || range.kind == record_lock::WRITE && access == libc::O_RDONLY
        {
            return Err(errno::EBADF);
        }
    }
    Ok((Identity::from_stat(&stat), range))
}
fn locks(inode: Identity) -> Result<InodeLocks<'static>, Errno> {
    Ok(super::attrs::inode_state()?.record_locks_of(inode.dev as i32, inode.ino))
}
/// `input` with the lock found in its way, as F_GETLK answers.
fn found(input: LinuxFlock, held: Option<record_lock::Held>) -> LinuxFlock {
    let Some(held) = held else {
        return LinuxFlock {
            kind: record_lock::UNLOCK,
            ..input
        };
    };
    LinuxFlock {
        kind: held.range.kind,
        whence: 0,
        start: held.range.start,
        len: held.range.len,
        pid: held.guest_pid.unwrap_or(-1),
        ..input
    }
}

pub struct Client {
    pub owner: Owner,
    controller: ProcessIdentity,
    /// Whether the process may hold locks, for a close to look.
    locked: AtomicBool,
}
impl Client {
    pub fn new(owner: Owner, controller: ProcessIdentity) -> Result<Arc<Self>, Errno> {
        if !owner.process.is_live() || owner.guest_pid <= 0 || !controller.is_live() {
            return Err(errno::ESRCH);
        }
        Ok(Arc::new(Self {
            owner,
            controller,
            // Locks survive an exec.
            locked: AtomicBool::new(super::attrs::inode_state()?.holds_record_lock(owner)),
        }))
    }
    pub(super) fn holds_locks(&self) -> bool {
        self.locked.load(Ordering::Acquire)
    }
    pub fn close_inode(&self, key: Identity) -> Result<(), Errno> {
        locks(key)?.remove(self.owner).map_err(io)
    }
    pub fn lock(
        &self,
        fd: BorrowedFd<'_>,
        command: Command,
        input: LinuxFlock,
        interrupted: impl Fn() -> bool,
    ) -> Result<LinuxFlock, Errno> {
        let (inode, range) = request(fd, command, &input)?;
        let locks = locks(inode)?;
        let host = || held_by_any(fd, inode, range);
        if command == Command::Get {
            if range.kind == record_lock::UNLOCK {
                return Err(errno::EINVAL);
            }
            let held = locks.test(Some(self.owner), range, host).map_err(io)?;
            return Ok(found(input, held));
        }
        if range.kind != record_lock::UNLOCK {
            self.locked.store(true, Ordering::Release);
        }
        let wait: Option<&dyn Fn() -> bool> = match command {
            Command::Wait => Some(&interrupted),
            _ => None,
        };
        locks.set(self.owner, range, host, wait).map_err(io)?;
        Ok(input)
    }
}
/// The F_OFD commands.
fn lock_description(
    fd: BorrowedFd<'_>,
    command: Command,
    input: LinuxFlock,
    interrupted: impl Fn() -> bool,
) -> Result<LinuxFlock, Errno> {
    if input.pid != 0 {
        return Err(errno::EINVAL);
    }
    let (inode, range) = request(fd, command, &input)?;
    let locks = locks(inode)?;
    if command == Command::Get {
        let held = locks.test(None, range, || Ok(None)).map_err(io)?;
        let held = match held {
            None => held_by_another(fd, range)
                .map_err(io)?
                .map(record_lock::Held::by_description),
            held => held,
        };
        return Ok(found(input, held));
    }
    let host = || match host_lock(fd, DARWIN_F_OFD_SETLK, range) {
        Ok(_) => Ok(true),
        Err(error) if matches!(error.raw_os_error(), Some(libc::EAGAIN | libc::EACCES)) => {
            Ok(false)
        }
        Err(error) => Err(error),
    };
    let wait: Option<&dyn Fn() -> bool> = match command {
        Command::Wait => Some(&interrupted),
        _ => None,
    };
    locks.set_description(range, host, wait).map_err(io)?;
    Ok(input)
}
static CURRENT: Mutex<Option<Arc<Client>>> = Mutex::new(None);
/// Root configures an authenticated controller-produced owner at process start.
pub fn install(client: Arc<Client>) -> Result<(), Errno> {
    let actual = ProcessIdentity::running(unsafe { libc::getpid() }).map_err(io)?;
    if actual != client.owner.process {
        return Err(errno::EPERM);
    }
    *CURRENT.lock().unwrap() = Some(client);
    Ok(())
}
pub fn current() -> Result<Arc<Client>, Errno> {
    let client = CURRENT.lock().unwrap().clone().ok_or(37)?;
    // A pid is this process's own while it runs.
    if unsafe { libc::getpid() } != client.owner.process.host_pid {
        return Err(errno::ESRCH);
    }
    Ok(client)
}
/// Child fork state receives descriptors, but no parent POSIX lock ownership.
pub fn reset_fork() {
    *CURRENT.lock().unwrap() = None;
}
pub fn dispatch(
    fd: BorrowedFd<'_>,
    command: Command,
    description: bool,
    input: LinuxFlock,
) -> Result<LinuxFlock, Errno> {
    let interrupted = || super::thread::current().is_some_and(super::signal::interrupted);
    if description {
        lock_description(fd, command, input, interrupted)
    } else {
        current()?.lock(fd, command, input, interrupted)
    }
}

static FORK_LOCATOR: Mutex<Option<std::path::PathBuf>> = Mutex::new(None);
pub fn set_fork_locator(locator: Option<std::path::PathBuf>) {
    *FORK_LOCATOR.lock().unwrap() = locator;
}
/// Once init retires the PID namespace, no new child can attach. The
/// child still authenticates independently if shutdown races with fork.
pub(super) fn check_fork_namespace() -> Result<(), Errno> {
    if FORK_LOCATOR.lock().unwrap().is_none() {
        return Ok(());
    }
    let table = super::cred::by_pid_dir().ok_or(errno::ESRCH)?;
    let init =
        aim_storage::process_namespace::InitRegistration::read(table).map_err(|error| match io(
            error,
        ) {
            errno::ENOENT | errno::ESRCH => errno::ENOMEM,
            error => error,
        })?;
    if init.process != current()?.controller {
        return Err(errno::ENOMEM);
    }
    Ok(())
}

pub(super) fn attach_fork(while_pending: impl FnOnce() -> Result<(), Errno>) -> Result<(), Errno> {
    let locator = FORK_LOCATOR.lock().unwrap().clone();
    attach(locator.as_deref(), Operation::Attach, while_pending)
}
/// Attach to the native-admitted owner. Namespace init and the Mach reply
/// authenticate the controller; a host PID alone is never a guest PID claim.
pub fn start(locator: Option<&std::path::Path>) -> Result<(), Errno> {
    attach(locator, Operation::Attach, || Ok(()))
}
pub(crate) fn start_external(locator: Option<&std::path::Path>) -> Result<(), Errno> {
    attach(locator, Operation::ExternalAttach, || Ok(()))
}
fn attach(
    locator: Option<&std::path::Path>,
    operation: Operation,
    while_pending: impl FnOnce() -> Result<(), Errno>,
) -> Result<(), Errno> {
    let failure = |stage: &str, error: Errno| {
        crate::diag!(
            "POSIX admission pid={} stage={stage} errno={error}",
            unsafe { libc::getpid() }
        );
        error
    };
    let owner_io = |stage: &str, error: std::io::Error| {
        let host_errno = error.raw_os_error();
        let message = error.to_string();
        let linux = io(error);
        crate::diag!(
            "POSIX admission pid={} stage={stage} errno={linux} host_errno={host_errno:?} error={message}",
            unsafe { libc::getpid() }
        );
        linux
    };
    let table = super::cred::by_pid_dir().ok_or_else(|| failure("identity-table", errno::ESRCH))?;
    let config = if let Some(locator) = locator {
        let init = aim_storage::process_namespace::InitRegistration::read(table)
            .map_err(|error| owner_io("init-record", error))?;
        aim_storage::posix_broker::OwnerConfig::read(locator, init.process)
            .map_err(|error| owner_io("owner-config", error))?
    } else {
        let locator = table.join("posix-control-owner");
        if crate::vfs::guest_path_of_host(&locator).is_some() {
            return Err(failure("standalone-locator-visible", errno::EPERM));
        }
        aim_storage::posix_broker::OwnerConfig::read_standalone(&locator)
            .map_err(|error| owner_io("standalone-owner", error))?
    };
    let process = ProcessIdentity::running(unsafe { libc::getpid() })
        .map_err(|error| owner_io("actor-birth", error))?;
    let control = posix_control::Client::lookup(&config.endpoint)
        .map_err(|error| owner_io("endpoint-lookup", error))?;
    let pending = control
        .begin(Frame::new(operation, 1))
        .map_err(|error| owner_io("attach-send", error))?;
    let prepared = while_pending();
    let reply = pending
        .wait_authenticated(Duration::from_secs(5), config.process)
        .map_err(|error| owner_io("authenticated-reply", error))?;
    if reply.errno != 0 {
        return Err(failure("broker-reply", errno::from_darwin(reply.errno)));
    }
    if reply.guest_pid <= 0 {
        return Err(failure("reply-guest-pid", errno::ESRCH));
    }
    let client = Client::new(
        Owner {
            process,
            guest_pid: reply.guest_pid,
        },
        config.process,
    )
    .map_err(|error| failure("client-owner-live", error))?;
    prepared?;
    install(client).map_err(|error| failure("install-owner", error))
}

#[cfg(test)]
mod lifecycle_tests {
    use super::*;
    struct Diagnostics {
        capture: std::fs::File,
        saved: Vec<std::os::fd::OwnedFd>,
        hidden: std::os::fd::OwnedFd,
        previous: i32,
    }
    impl Diagnostics {
        fn new(path: &std::path::Path) -> Self {
            use std::os::fd::FromRawFd;
            let capture = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create_new(true)
                .open(path)
                .unwrap();
            let saved = (0..3)
                .map(|fd| {
                    let copy = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 3) };
                    assert!(copy >= 0);
                    unsafe { std::os::fd::OwnedFd::from_raw_fd(copy) }
                })
                .collect();
            assert_eq!(unsafe { libc::dup2(capture.as_raw_fd(), 2) }, 2);
            let previous = crate::diag::log_fd();
            let hidden =
                unsafe { std::os::fd::OwnedFd::from_raw_fd(crate::diag::stdio_null().unwrap()) };
            Self {
                capture,
                saved,
                hidden,
                previous,
            }
        }
        fn text(&self) -> String {
            use std::os::unix::fs::FileExt;
            let mut bytes = vec![0; self.capture.metadata().unwrap().len() as usize];
            self.capture.read_exact_at(&mut bytes, 0).unwrap();
            String::from_utf8(bytes).unwrap()
        }
        fn stage(&self, pid: i32, stage: &str, errno: Errno) {
            let text = self.text();
            let prefix = format!("POSIX admission pid={pid} stage={stage} errno={errno}");
            let lines = text
                .lines()
                .filter(|line| {
                    *line == prefix.as_str()
                        || line
                            .strip_prefix(prefix.as_str())
                            .is_some_and(|tail| tail.starts_with(' '))
                })
                .collect::<Vec<_>>();
            assert_eq!(lines.len(), 1, "{text}");
            if stage != "broker-reply" {
                assert!(
                    lines[0].contains(&format!("host_errno=Some({})", libc::ENOENT)),
                    "{text}"
                );
            }
            assert!(!text.contains("GUEST_STDERR_SENTINEL"), "{text}");
        }
    }
    impl Drop for Diagnostics {
        fn drop(&mut self) {
            for (fd, saved) in self.saved.iter().enumerate() {
                assert_eq!(
                    unsafe { libc::dup2(saved.as_raw_fd(), fd as i32) },
                    fd as i32
                );
            }
            crate::diag::log_to(self.previous);
            super::super::fdtab::unhide(self.hidden.as_raw_fd());
        }
    }
    #[test]
    fn authenticated_bootstrap_and_fork_reset_require_actual_owner_evidence() {
        const MARKER: &str = "posix-bootstrap-owner-fixture";
        if !std::env::args().any(|arg| arg == MARKER) {
            let output=std::process::Command::new(std::env::current_exe().unwrap()).args(["--exact","sys::posix_locks::lifecycle_tests::authenticated_bootstrap_and_fork_reset_require_actual_owner_evidence","--skip",MARKER,"--nocapture"]).output().unwrap();
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(output.status.success(), "{stderr}");
            assert!(
                String::from_utf8_lossy(&output.stdout).contains("POSIX_BOOTSTRAP_OWNER_EXECUTED")
            );
            return;
        }
        let (_view, _) = crate::vfs::test_view();
        let actual = ProcessIdentity::running(unsafe { libc::getpid() }).unwrap();
        // A directory an earlier run of the same pid left (one killed before
        // its guard ran) is another run's; take the next name, as #1917's
        // fixtures do.
        let root = (0u32..)
            .map(|n| {
                std::env::temp_dir().join(format!("aim-posix-bootstrap-{}-{n}", actual.host_pid))
            })
            .find(|root| match std::fs::create_dir(root) {
                Ok(()) => true,
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => false,
                Err(error) => panic!("{}: {error}", root.display()),
            })
            .unwrap();
        // Removed however the test leaves.
        struct Root(std::path::PathBuf);
        impl Drop for Root {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let _root = Root(root.clone());
        let table = root.join("by-pid");
        std::fs::create_dir(&table).unwrap();
        super::super::cred::init(super::super::cred::Identity::default(), Some(table.clone()));
        let controller = aim_storage::posix_broker::Controller::start(format!(
            "com.aim.posix-bootstrap.{}",
            actual.host_pid
        ))
        .unwrap();
        let locator = root.join("posix-control-owner");
        controller.owner_config().unwrap().write(&locator).unwrap();
        let diagnostics = Diagnostics::new(&root.join("admission-diagnostics"));
        assert_eq!(crate::diag::log_fd(), diagnostics.hidden.as_raw_fd());
        assert!(super::super::fdtab::is_hidden(
            diagnostics.hidden.as_raw_fd()
        ));
        let stat = |fd| {
            let mut stat: libc::stat = unsafe { std::mem::zeroed() };
            assert_eq!(unsafe { libc::fstat(fd, &mut stat) }, 0);
            (stat.st_dev, stat.st_ino, stat.st_rdev, stat.st_mode)
        };
        assert_eq!(
            stat(diagnostics.hidden.as_raw_fd()),
            stat(diagnostics.capture.as_raw_fd())
        );
        let null = std::fs::File::open("/dev/null").unwrap();
        assert_eq!(stat(2), stat(null.as_raw_fd()));
        let sentinel = b"GUEST_STDERR_SENTINEL\n";
        assert_eq!(
            unsafe { libc::write(2, sentinel.as_ptr().cast(), sentinel.len()) },
            sentinel.len() as isize
        );
        crate::diag!("HIDDEN_DIAGNOSTICS_SENTINEL");
        assert_eq!(diagnostics.text(), "HIDDEN_DIAGNOSTICS_SENTINEL\n");
        assert_eq!(start(Some(&locator)), Err(errno::ENOENT));
        assert!(current().is_err());
        diagnostics.stage(actual.host_pid, "init-record", errno::ENOENT);
        let registration = aim_storage::process_namespace::InitRegistration::register(
            &table,
            actual,
            &format!("posix-fixture-{}", actual.host_pid),
        )
        .unwrap();
        let missing = root.join("missing-control-owner");
        aim_storage::posix_broker::OwnerConfig {
            endpoint: format!(
                "com.aim.posix-bootstrap-absent.{}.{}",
                actual.host_pid, actual.start_microseconds
            ),
            process: actual,
        }
        .write(&missing)
        .unwrap();
        assert_eq!(start(Some(&missing)), Err(errno::ENOENT));
        assert!(current().is_err());
        diagnostics.stage(actual.host_pid, "endpoint-lookup", errno::ENOENT);
        assert_eq!(start(Some(&locator)), Err(errno::EPERM));
        diagnostics.stage(actual.host_pid, "broker-reply", errno::EPERM);
        assert!(
            current().is_err(),
            "no native admission is not a host PID fallback"
        );
        controller
            .register_guest(Owner {
                process: actual,
                guest_pid: 1,
            })
            .unwrap();
        start(Some(&locator)).unwrap();
        assert_eq!(
            current().unwrap().owner,
            Owner {
                process: actual,
                guest_pid: 1
            }
        );
        assert_eq!(
            diagnostics
                .text()
                .lines()
                .filter(|line| line.starts_with("POSIX admission "))
                .count(),
            3
        );
        drop(diagnostics);
        use std::os::fd::AsFd;
        let file_path = root.join("actual-lock");
        std::fs::write(&file_path, b"authenticated native owner").unwrap();
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&file_path)
            .unwrap();
        let lock = LinuxFlock {
            kind: 1,
            whence: 0,
            pad: 0,
            start: 0,
            len: 8,
            pid: 0,
            pad2: 0,
        };
        current()
            .unwrap()
            .lock(file.as_fd(), Command::Set, lock, || false)
            .unwrap();
        assert_eq!(
            current()
                .unwrap()
                .lock(file.as_fd(), Command::Get, lock, || false)
                .unwrap()
                .kind,
            2
        );
        // The process has a record lock while a pipe's EOF reader closes its
        // guest descriptor. A successful host close must not fail postclose.
        for flags in [0, 0o2000000] {
            let mut pipe = [-1i32; 2];
            assert_eq!(
                super::super::fs::pipe2([pipe.as_mut_ptr() as u64, flags, 0, 0, 0, 0]),
                0
            );
            assert!(super::super::fdtab::visible(pipe[0]) && super::super::fdtab::visible(pipe[1]));
            let reader = pipe[0];
            let worker = std::thread::spawn(move || {
                let mut bytes = vec![];
                let mut buffer = [0u8; 7];
                loop {
                    let count = super::super::fs::read([
                        reader as u64,
                        buffer.as_mut_ptr() as u64,
                        buffer.len() as u64,
                        0,
                        0,
                        0,
                    ]);
                    assert!(count >= 0, "lock-owner pipe read {count}");
                    if count == 0 {
                        break;
                    }
                    bytes.extend_from_slice(&buffer[..count as usize]);
                }
                assert!(super::super::fdtab::visible(reader));
                let before = unsafe { libc::fcntl(reader, libc::F_GETFD) };
                assert!(before >= 0);
                let closed = super::super::fs::close([reader as u64, 0, 0, 0, 0, 0]);
                let after = unsafe { libc::fcntl(reader, libc::F_GETFD) };
                assert_eq!(
                    closed,
                    0,
                    "lock-owner EOF close fd={reader} before={before} after={after} visible={}",
                    super::super::fdtab::visible(reader)
                );
                assert_eq!(after, -1);
                assert!(!super::super::fdtab::visible(reader));
                bytes
            });
            let bytes = b"original buffered pipe output";
            assert_eq!(
                super::super::fs::write([
                    pipe[1] as u64,
                    bytes.as_ptr() as u64,
                    bytes.len() as u64,
                    0,
                    0,
                    0
                ]),
                bytes.len() as i64
            );
            assert_eq!(
                super::super::fs::close([pipe[1] as u64, 0, 0, 0, 0, 0]),
                0,
                "lock-owner pipe writer close"
            );
            assert_eq!(worker.join().unwrap(), bytes);
        }
        current()
            .unwrap()
            .close_inode(Identity::from_fd(file.as_fd()).unwrap())
            .unwrap();
        drop(file);
        reset_fork();
        assert!(current().is_err());
        start(Some(&locator)).unwrap();
        assert_eq!(
            current().unwrap().owner.guest_pid,
            1,
            "authenticated exec reattach preserves real owner"
        );
        struct Child(Option<std::process::Child>);
        impl Drop for Child {
            fn drop(&mut self) {
                if let Some(mut child) = self.0.take() {
                    if child.try_wait().unwrap().is_none() {
                        let _ = child.kill();
                    }
                    let _ = child.wait();
                }
            }
        }
        let mut other = Child(Some(
            std::process::Command::new("/bin/sleep")
                .arg("30")
                .spawn()
                .unwrap(),
        ));
        let process = ProcessIdentity::running(other.0.as_ref().unwrap().id() as i32).unwrap();
        let wrong = Client::new(
            Owner {
                process,
                guest_pid: process.host_pid,
            },
            actual,
        )
        .unwrap();
        assert_eq!(install(wrong), Err(errno::EPERM));
        assert_eq!(current().unwrap().owner.process, actual);
        let mut child = other.0.take().unwrap();
        child.kill().unwrap();
        child.wait().unwrap();
        let stale = Owner {
            process,
            guest_pid: process.host_pid,
        };
        assert!(Client::new(stale, actual).is_err());
        set_fork_locator(Some(locator));
        assert_eq!(check_fork_namespace(), Ok(()));
        registration.remove(&table).unwrap();
        assert_eq!(check_fork_namespace(), Err(errno::ENOMEM));
        set_fork_locator(None);
        assert_eq!(check_fork_namespace(), Ok(()));
        reset_fork();
        controller.shutdown().unwrap();
        std::fs::remove_dir_all(root).unwrap();
        println!("POSIX_BOOTSTRAP_OWNER_EXECUTED");
    }
}

#[cfg(test)]
mod record_tests {
    use super::*;
    fn flock(kind: i16, start: i64, len: i64) -> LinuxFlock {
        LinuxFlock {
            kind,
            whence: 0,
            pad: 0,
            start,
            len,
            pid: 0,
            pad2: 0,
        }
    }
    #[test]
    fn process_and_description_locks_conflict_as_on_linux() {
        if super::super::fdtab::isolated_kernel_test(
            "sys::posix_locks::record_tests::process_and_description_locks_conflict_as_on_linux",
        ) {
            return;
        }
        let (_view, directory) = crate::vfs::test_view();
        let client = |pid: i32, guest_pid| {
            let process = ProcessIdentity::running(pid).unwrap();
            Client::new(Owner { process, guest_pid }, process).unwrap()
        };
        let one = client(std::process::id() as i32, 101);
        let two = client(unsafe { libc::getppid() }, 102);
        let path = directory.join("record-locks");
        std::fs::write(&path, b"0123456789abcdef").unwrap();
        let open = || {
            std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(&path)
                .unwrap()
        };
        let (file, other) = (open(), open());
        let never = || false;
        let (read, write) = (flock(0, 0, 8), flock(1, 0, 8));
        let errno = |result: Result<LinuxFlock, Errno>| result.err();
        let set =
            |client: &Client, lock| errno(client.lock(file.as_fd(), Command::Set, lock, never));
        let set_description =
            |lock| errno(lock_description(other.as_fd(), Command::Set, lock, never));

        assert!(!one.holds_locks());
        assert_eq!(set(&one, write), None);
        assert!(one.holds_locks());
        assert_eq!(set(&two, read), Some(errno::EAGAIN));
        assert_eq!(set(&two, flock(1, 8, 8)), None);
        assert_eq!(set_description(read), Some(errno::EAGAIN));
        for found in [
            two.lock(file.as_fd(), Command::Get, read, never),
            lock_description(other.as_fd(), Command::Get, read, never),
        ] {
            let found = found.unwrap();
            assert_eq!(
                (found.kind, found.whence, found.start, found.len, found.pid),
                (1, 0, 0, 8, 101)
            );
        }
        // A signal ends the wait for it.
        assert_eq!(
            errno(two.lock(file.as_fd(), Command::Wait, write, || true)),
            Some(errno::EINTR)
        );
        assert_eq!(
            errno(lock_description(
                other.as_fd(),
                Command::Wait,
                write,
                || true
            )),
            Some(errno::EINTR)
        );

        // A close of any of its descriptors drops the process's locks only.
        let inode = Identity::from_fd(file.as_fd()).unwrap();
        one.close_inode(inode).unwrap();
        assert_eq!(set_description(write), None);
        assert_eq!(set(&one, read), Some(errno::EAGAIN));
        // Not even those of the process that owns the description.
        assert_eq!(
            errno(one.lock(other.as_fd(), Command::Set, read, never)),
            Some(errno::EAGAIN)
        );
        let found = one.lock(file.as_fd(), Command::Get, read, never).unwrap();
        assert_eq!(
            (found.kind, found.start, found.len, found.pid),
            (1, 0, 8, -1)
        );
        assert_eq!(set_description(flock(2, 0, 0)), None);
        assert_eq!(set(&one, read), None);
        assert_eq!(set(&two, read), None);
        assert_eq!(set_description(read), None);
        assert_eq!(set(&one, write), Some(errno::EAGAIN));

        assert_eq!(
            errno(one.lock(file.as_fd(), Command::Get, flock(2, 0, 0), never)),
            Some(errno::EINVAL)
        );
        let named = LinuxFlock { pid: 1, ..read };
        assert_eq!(set_description(named), Some(errno::EINVAL));
        let reader = std::fs::File::open(&path).unwrap();
        assert_eq!(
            errno(one.lock(reader.as_fd(), Command::Set, write, never)),
            Some(errno::EBADF)
        );
        one.close_inode(inode).unwrap();
        two.close_inode(inode).unwrap();
    }
}
