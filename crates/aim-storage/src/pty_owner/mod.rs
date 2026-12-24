//! Native PTY pair ownership and endpoint leases (#1259).
mod carrier;
mod session;
pub mod status;
pub mod transport;
use crate::private_fd::PrivateFd;
use std::{
    ffi::{CStr, CString},
    fs, io,
    os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd},
    path::Path,
    sync::{Arc, Mutex},
};

fn failure(code: i32) -> io::Error {
    io::Error::from_raw_os_error(code)
}
fn readable(fd: i32) -> io::Result<bool> {
    let mut poll = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    if unsafe { libc::poll(&mut poll, 1, 0) } < 0 {
        return Err(io::Error::last_os_error());
    }
    if poll.revents & libc::POLLNVAL != 0 {
        return Err(failure(libc::EBADF));
    }
    Ok(poll.revents & libc::POLLIN != 0)
}
fn descriptor(create: impl FnOnce() -> i32) -> io::Result<PrivateFd> {
    PrivateFd::allocate(|| {
        let fd = create();
        if fd < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(unsafe { OwnedFd::from_raw_fd(fd) })
        }
    })
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Side {
    Master,
    Slave,
}
struct Directory {
    parent: PrivateFd,
    fd: PrivateFd,
    name: CString,
}
impl Drop for Directory {
    fn drop(&mut self) {
        if unsafe {
            libc::unlinkat(
                self.parent.as_raw_fd(),
                self.name.as_ptr(),
                libc::AT_REMOVEDIR,
            )
        } < 0
        {
            eprintln!(
                "PTY owner directory cleanup: {}",
                io::Error::last_os_error()
            );
        }
    }
}
/// The backing closes before the lease that counts it. Every endpoint is the
/// owner's, so the count is too: a lock on a file would also be held by the
/// copies of a process it is starting.
pub struct Endpoint {
    backing: PrivateFd,
    lease: Arc<()>,
    pub side: Side,
}
impl Endpoint {
    pub fn descriptor(&self) -> BorrowedFd<'_> {
        self.backing.as_fd()
    }
    pub fn try_clone(&self) -> io::Result<Self> {
        Ok(Self {
            backing: self.backing.try_clone()?,
            lease: self.lease.clone(),
            side: self.side,
        })
    }
}
struct State {
    master: Option<PrivateFd>,
    slave: Option<PrivateFd>,
    master_opened: bool,
    slave_opened: bool,
    slave_closed: bool,
    termios: libc::termios,
    slave_locked: bool,
}
pub struct Pair {
    state: Mutex<State>,
    slave_name: Vec<u8>,
    directory: Directory,
    /// By [`Side`].
    leases: [Arc<()>; 2],
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Readiness {
    pub readable: bool,
    pub hangup: bool,
}
impl Pair {
    pub fn slave_path(&self) -> &[u8] {
        &self.slave_name[..self.slave_name.len() - 1]
    }
    pub fn allocate(runtime: &Path) -> io::Result<Self> {
        let mut nonce = [0u8; 16];
        if unsafe { libc::getentropy(nonce.as_mut_ptr().cast(), nonce.len()) } < 0 {
            return Err(io::Error::last_os_error());
        }
        if !runtime.is_absolute() || fs::canonicalize(runtime)? != runtime {
            return Err(failure(libc::EINVAL));
        }
        use std::os::unix::ffi::OsStrExt;
        let path =
            CString::new(runtime.as_os_str().as_bytes()).map_err(|_| failure(libc::EINVAL))?;
        let parent = descriptor(|| unsafe {
            libc::open(
                path.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        })?;
        let mut metadata: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstat(parent.as_raw_fd(), &mut metadata) } < 0 {
            return Err(io::Error::last_os_error());
        }
        if metadata.st_mode & 0o077 != 0 || metadata.st_uid != unsafe { libc::geteuid() } {
            return Err(failure(libc::EPERM));
        }
        let name = CString::new(
            nonce
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>(),
        )
        .unwrap();
        if unsafe { libc::mkdirat(parent.as_raw_fd(), name.as_ptr(), 0o700) } < 0 {
            return Err(io::Error::last_os_error());
        }
        let fd = match descriptor(|| unsafe {
            libc::openat(
                parent.as_raw_fd(),
                name.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        }) {
            Ok(fd) => fd,
            Err(error) => {
                if unsafe { libc::unlinkat(parent.as_raw_fd(), name.as_ptr(), libc::AT_REMOVEDIR) }
                    < 0
                {
                    eprintln!("PTY allocation cleanup: {}", io::Error::last_os_error());
                }
                return Err(error);
            }
        };
        let directory = Directory { parent, fd, name };
        // XNU's EREDRIVEOPEN, "redrive open", which it returns to the process
        // when openers keep racing for the next minor.
        const EREDRIVEOPEN: i32 = -6;
        let flags = libc::O_RDWR | libc::O_NOCTTY | libc::O_NONBLOCK | libc::O_CLOEXEC;
        let master = descriptor(|| {
            loop {
                let fd = unsafe { libc::posix_openpt(flags) };
                let error = io::Error::last_os_error();
                if fd >= 0 || error.raw_os_error() != Some(EREDRIVEOPEN) {
                    return fd;
                }
            }
        })?;
        if unsafe { libc::grantpt(master.as_raw_fd()) } < 0
            || unsafe { libc::unlockpt(master.as_raw_fd()) } < 0
        {
            return Err(io::Error::last_os_error());
        }
        let mut name = [0i8; 128];
        if unsafe {
            libc::ioctl(
                master.as_raw_fd(),
                0x40807453u64 as libc::c_ulong,
                name.as_mut_ptr(),
            )
        } < 0
        {
            return Err(io::Error::last_os_error());
        }
        let slave_name = unsafe { CStr::from_ptr(name.as_ptr()) }
            .to_bytes_with_nul()
            .to_vec();
        let slave = descriptor(|| unsafe {
            libc::open(
                slave_name.as_ptr().cast(),
                libc::O_RDWR | libc::O_NOCTTY | libc::O_NONBLOCK | libc::O_CLOEXEC,
            )
        })?;
        let mut termios = unsafe { std::mem::zeroed() };
        if unsafe { libc::tcgetattr(slave.as_raw_fd(), &mut termios) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            directory,
            leases: Default::default(),
            slave_name,
            state: Mutex::new(State {
                master: Some(master),
                slave: Some(slave),
                master_opened: false,
                slave_opened: false,
                slave_closed: false,
                termios,
                slave_locked: false,
            }),
        })
    }
    fn no_endpoints(&self, side: Side) -> bool {
        Arc::strong_count(&self.leases[side as usize]) == 1
    }
    pub fn acquire(&self, side: Side) -> io::Result<Endpoint> {
        let mut state = self.state.lock().unwrap();
        if state.master.is_none() {
            return Err(failure(libc::EIO));
        }
        if side == Side::Slave && state.slave_locked {
            return Err(failure(libc::EIO));
        }
        let backing = match side {
            Side::Master => {
                state.master_opened = true;
                state.master.as_ref().unwrap().try_clone()?
            }
            Side::Slave => {
                if state.slave.is_none() {
                    let slave = descriptor(|| unsafe {
                        libc::open(
                            self.slave_name.as_ptr().cast(),
                            libc::O_RDWR | libc::O_NOCTTY | libc::O_NONBLOCK | libc::O_CLOEXEC,
                        )
                    })?;
                    if unsafe { libc::tcsetattr(slave.as_raw_fd(), libc::TCSANOW, &state.termios) }
                        < 0
                    {
                        return Err(io::Error::last_os_error());
                    }
                    state.slave = Some(slave);
                }
                state.slave_opened = true;
                state.slave_closed = false;
                state.slave.as_ref().unwrap().try_clone()?
            }
        };
        Ok(Endpoint {
            backing,
            lease: self.leases[side as usize].clone(),
            side,
        })
    }
    fn refresh_locked(&self, state: &mut State) -> io::Result<()> {
        if state.master_opened && self.no_endpoints(Side::Master) {
            state.master.take();
            state.slave.take();
            state.slave_closed = true;
            return Ok(());
        }
        if state.slave_opened && self.no_endpoints(Side::Slave) {
            state.slave_closed = true;
            if let Some(slave) = &state.slave {
                let mut queued = 0;
                if unsafe { libc::ioctl(slave.as_raw_fd(), libc::TIOCOUTQ, &mut queued) } < 0 {
                    return Err(io::Error::last_os_error());
                }
                let mut available = 0;
                let master = state.master.as_ref().ok_or_else(|| failure(libc::EIO))?;
                if unsafe { libc::ioctl(master.as_raw_fd(), libc::FIONREAD, &mut available) } < 0 {
                    return Err(io::Error::last_os_error());
                }

                if queued == 0 && available == 0 && !readable(master.as_raw_fd())? {
                    if unsafe { libc::tcgetattr(slave.as_raw_fd(), &mut state.termios) } < 0 {
                        return Err(io::Error::last_os_error());
                    }
                    state.slave.take();
                }
            }
        }
        Ok(())
    }
    pub fn refresh(&self) -> io::Result<()> {
        self.refresh_locked(&mut self.state.lock().unwrap())
    }
    pub fn peer_closed(&self, side: Side) -> io::Result<bool> {
        let mut state = self.state.lock().unwrap();
        self.refresh_locked(&mut state)?;
        Ok(match side {
            Side::Master => state.slave_closed,
            Side::Slave => state.master.is_none(),
        })
    }
    pub fn slave_lock(&self) -> bool {
        self.state.lock().unwrap().slave_locked
    }
    pub fn set_slave_lock(&self, locked: bool) {
        self.state.lock().unwrap().slave_locked = locked;
    }
    pub fn master_readiness(&self) -> io::Result<Readiness> {
        let mut state = self.state.lock().unwrap();
        self.refresh_locked(&mut state)?;
        let master = state.master.as_ref().ok_or_else(|| failure(libc::EIO))?;
        Ok(Readiness {
            readable: state.slave.is_some() && readable(master.as_raw_fd())?,
            hangup: state.slave_closed,
        })
    }
    pub fn read_master(&self, bytes: &mut [u8]) -> io::Result<usize> {
        if bytes.is_empty() {
            return Ok(0);
        }
        let mut state = self.state.lock().unwrap();
        self.refresh_locked(&mut state)?;
        let master = state.master.as_ref().ok_or_else(|| failure(libc::EIO))?;
        let mut queued = 0;
        if unsafe { libc::ioctl(master.as_raw_fd(), libc::FIONREAD, &mut queued) } < 0 {
            return Err(io::Error::last_os_error());
        }
        if state.slave.is_none() && state.slave_closed {
            return Err(failure(libc::EIO));
        }
        let count =
            unsafe { libc::read(master.as_raw_fd(), bytes.as_mut_ptr().cast(), bytes.len()) };
        if count < 0 {
            return Err(io::Error::last_os_error());
        }
        self.refresh_locked(&mut state)?;
        Ok(count as usize)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    pub(super) fn isolated(name: &str) -> bool {
        if std::env::args().any(|arg| arg == "pty-owner-kernel-fixture") {
            return false;
        }
        struct Child(std::process::Child);
        impl Drop for Child {
            fn drop(&mut self) {
                if self.0.try_wait().ok().flatten().is_none() {
                    let _ = self.0.kill();
                }
                let _ = self.0.wait();
            }
        }
        let mut child = Child(
            std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    name,
                    "--nocapture",
                    "--skip",
                    "pty-owner-kernel-fixture",
                ])
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .unwrap(),
        );
        // Drain both pipes while the child runs, so a full pipe cannot
        // stall it and a failure reports what it printed.
        let drain = |pipe: Option<Box<dyn std::io::Read + Send>>| {
            std::thread::spawn(move || {
                let mut output = String::new();
                if let Some(mut pipe) = pipe {
                    let _ = pipe.read_to_string(&mut output);
                }
                output
            })
        };
        let stdout = drain(child.0.stdout.take().map(|p| Box::new(p) as _));
        let stderr = drain(child.0.stderr.take().map(|p| Box::new(p) as _));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let status = loop {
            if let Some(status) = child.0.try_wait().unwrap() {
                break Some(status);
            }
            if std::time::Instant::now() >= deadline {
                let _ = child.0.kill();
                let _ = child.0.wait();
                break None;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        };
        let (stdout, stderr) = (stdout.join().unwrap(), stderr.join().unwrap());
        let report = format!("{status:?}\n--- stdout\n{stdout}\n--- stderr\n{stderr}");
        assert!(status.is_some(), "PTY kernel fixture timed out: {report}");
        assert!(
            status.unwrap().success() && stdout.contains("1 passed"),
            "PTY kernel fixture failed: {report}"
        );
        true
    }
    /// A test's runtime directory by its canonical path, removed after
    /// the test.
    pub(super) struct Runtime {
        path: PathBuf,
        _root: aim_paths::Scratch,
    }
    impl std::ops::Deref for Runtime {
        type Target = std::path::Path;
        fn deref(&self) -> &std::path::Path {
            &self.path
        }
    }
    impl AsRef<std::path::Path> for Runtime {
        fn as_ref(&self) -> &std::path::Path {
            &self.path
        }
    }
    pub(super) fn runtime() -> Runtime {
        // A unique name: an earlier run with this pid may have left one.
        let root = aim_paths::Scratch::new("aim-pty-owner");
        fs::set_permissions(&root, std::os::unix::fs::PermissionsExt::from_mode(0o700)).unwrap();
        Runtime {
            path: fs::canonicalize(&root).unwrap(),
            _root: root,
        }
    }
    #[test]
    fn kernel_root_rejects_symlink_and_public_directory() {
        if isolated("pty_owner::tests::kernel_root_rejects_symlink_and_public_directory") {
            return;
        }
        let root = runtime();
        let link = root.with_extension("alias");
        std::os::unix::fs::symlink(&root, &link).unwrap();
        assert!(
            matches!(Pair::allocate(&link),Err(error)if error.raw_os_error()==Some(libc::EINVAL))
        );
        fs::remove_file(link).unwrap();
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&root, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(
            matches!(Pair::allocate(&root),Err(error)if error.raw_os_error()==Some(libc::EPERM))
        );
        assert_eq!(fs::read_dir(&root).unwrap().count(), 0);
        fs::remove_dir(root).unwrap();
    }
    #[test]
    fn completed_output_survives_last_slave_close_with_hangup_and_eio() {
        if isolated(
            "pty_owner::tests::completed_output_survives_last_slave_close_with_hangup_and_eio",
        ) {
            return;
        }
        let runtime = runtime();
        let pair = Pair::allocate(&runtime).unwrap();
        let master = pair.acquire(Side::Master).unwrap();
        let slave = pair.acquire(Side::Slave).unwrap();
        let duplicate = slave.try_clone().unwrap();
        let bytes = [b'x'; 268];
        assert_eq!(
            unsafe {
                libc::write(
                    slave.descriptor().as_raw_fd(),
                    bytes.as_ptr().cast(),
                    bytes.len(),
                )
            },
            268
        );
        drop(slave);
        assert!(
            !pair.master_readiness().unwrap().hangup,
            "real duplicate retains slave open description"
        );
        drop(duplicate);
        assert_eq!(
            pair.master_readiness().unwrap(),
            Readiness {
                readable: true,
                hangup: true
            }
        );
        let mut received = [0u8; 268];
        assert_eq!(pair.read_master(&mut received).unwrap(), 268);
        assert_eq!(received, bytes);
        assert_eq!(
            pair.master_readiness().unwrap(),
            Readiness {
                readable: false,
                hangup: true
            }
        );
        assert_eq!(
            pair.read_master(&mut received).unwrap_err().raw_os_error(),
            Some(libc::EIO)
        );
        let reopened = pair.acquire(Side::Slave).unwrap();
        assert!(!pair.master_readiness().unwrap().hangup);
        drop(reopened);
        drop(master);
        pair.refresh().unwrap();
        assert_eq!(
            pair.master_readiness().unwrap_err().raw_os_error(),
            Some(libc::EIO)
        );
        drop(pair);
        assert_eq!(fs::read_dir(&runtime).unwrap().count(), 0);
        fs::remove_dir(runtime).unwrap();
    }
    #[test]
    fn backpressured_output_is_retained_until_both_kernel_queues_are_empty() {
        if isolated(
            "pty_owner::tests::backpressured_output_is_retained_until_both_kernel_queues_are_empty",
        ) {
            return;
        }
        let runtime = runtime();
        let pair = Pair::allocate(&runtime).unwrap();
        let master = pair.acquire(Side::Master).unwrap();
        let slave = pair.acquire(Side::Slave).unwrap();
        let bytes = [b'x'; 4096];
        let mut written = 0;
        while written < 1 << 20 {
            let count = unsafe {
                libc::write(
                    slave.descriptor().as_raw_fd(),
                    bytes.as_ptr().cast(),
                    bytes.len(),
                )
            };
            if count < 0 {
                assert_eq!(
                    io::Error::last_os_error().raw_os_error(),
                    Some(libc::EWOULDBLOCK)
                );
                break;
            }
            assert!(count > 0);
            written += count as usize;
        }
        assert!(
            written >= 268 && written < 1 << 20,
            "actual PTY must produce backpressure"
        );
        drop(slave);
        assert!(pair.master_readiness().unwrap().hangup);
        let mut received = Vec::new();
        while received.len() < written {
            let mut chunk = [0; 4096];
            let count = pair.read_master(&mut chunk).unwrap();
            assert!(count > 0);
            received.extend_from_slice(&chunk[..count]);
        }
        assert_eq!(received.len(), written);
        assert!(received.iter().all(|byte| *byte == b'x'));
        assert_eq!(
            pair.read_master(&mut [0; 1]).unwrap_err().raw_os_error(),
            Some(libc::EIO)
        );
        drop(master);
        drop(pair);
        fs::remove_dir(runtime).unwrap();
    }
    /// The owner starts processes: one forked meanwhile holds copies of its
    /// descriptors until its exec, and Darwin releases a lock on one up to
    /// tens of ms after that.
    #[test]
    fn a_forked_child_of_the_owner_does_not_keep_the_slave_open() {
        if isolated("pty_owner::tests::a_forked_child_of_the_owner_does_not_keep_the_slave_open") {
            return;
        }
        let runtime = runtime();
        let pair = Pair::allocate(&runtime).unwrap();
        let master = pair.acquire(Side::Master).unwrap();
        let slave = pair.acquire(Side::Slave).unwrap();
        // SAFETY: the child only waits for its end.
        let child = unsafe { libc::fork() };
        assert!(child >= 0);
        if child == 0 {
            unsafe {
                libc::pause();
                libc::_exit(0);
            }
        }
        drop(slave);
        let hangup = pair.master_readiness().unwrap().hangup;
        // SAFETY: our own child.
        unsafe {
            libc::kill(child, libc::SIGKILL);
            libc::waitpid(child, std::ptr::null_mut(), 0);
        }
        assert!(hangup);
        drop(master);
        drop(pair);
        fs::remove_dir(runtime).unwrap();
    }
}
