//! Starting a service as a host process.

use super::*;

/// Launches real processes with `posix_spawn`.
pub struct HostLauncher {
    pub(super) cache: Option<String>,
    pub linux_run: LinuxRun,
    pub(super) layout: Layout,
    pub(super) children: BTreeSet<u32>,
    posix: Option<(
        std::sync::Arc<aim_storage::posix_broker::Controller>,
        PathBuf,
    )>,
    posix_children: std::collections::BTreeMap<u32, aim_storage::posix_control::Owner>,
    pub(super) mount_children:
        std::collections::BTreeMap<u32, aim_storage::process_namespace::ProcessIdentity>,
}

impl HostLauncher {
    pub fn new(linux_run: LinuxRun, layout: Layout) -> Self {
        Self {
            // Preserve the runner's fallback for missing or non-UTF-8 paths.
            cache: linux_run
                .options
                .cache
                .then(aim_storage::translation_cache::existing_dir)
                .flatten()
                .and_then(|dir| dir.into_os_string().into_string().ok()),
            linux_run,
            layout,
            children: BTreeSet::new(),
            posix: None,
            posix_children: Default::default(),
            mount_children: Default::default(),
        }
    }

    pub fn with_posix(
        mut self,
        controller: std::sync::Arc<aim_storage::posix_broker::Controller>,
        locator: PathBuf,
    ) -> Self {
        self.posix = Some((controller, locator));
        self
    }

    pub fn children(&self) -> impl Iterator<Item = u32> + '_ {
        self.children.iter().copied()
    }

    fn retired(&mut self, pid: u32, status: i32) -> (u32, Exit) {
        self.forget(pid);
        (pid, Exit::from_wait_status(status))
    }

    pub(super) fn forget(&mut self, pid: u32) {
        self.children.remove(&pid);
        if let Err(error) = self.retire_mount_namespace(pid) {
            eprintln!("native mount namespace retirement: {error}");
        }
        if let Some(owner) = self.posix_children.remove(&pid) {
            if let Some((controller, _)) = &self.posix {
                if let Err(error) = controller.guest_exited(owner) {
                    eprintln!("native POSIX service retirement: {error}");
                }
            }
        }
        let by_pid = self.layout.identity_dir().join("by-pid");
        if let Err(e) = aim_storage::process_identity::forget(&by_pid, pid as i32) {
            eprintln!("identity retirement: {e}");
        }
        if let Err(e) = aim_storage::process_record::retire(&by_pid, pid as i32) {
            eprintln!("process record retirement: {e}");
        }
    }

    fn retire_mount_namespace(&mut self, pid: u32) -> io::Result<()> {
        if let Some(process) = self.mount_children.remove(&pid) {
            aim_storage::process_namespace::retire_mount_namespace(
                &self.layout.identity_dir().join("by-pid"),
                process,
            )?;
        }
        Ok(())
    }
}

/// `CreateSocket` (system/core/init/util.cpp) on the host: an AF_UNIX
/// socket bound at the mapped `/dev/socket/<name>`, chmod'ed to `perm`,
/// listening when `+listen` was given. Darwin has no `SOCK_SEQPACKET` for
/// AF_UNIX; such sockets are created as `SOCK_STREAM` and the guest type is
/// recorded in the sockets table for the syscall layer.
/// The native launcher represents original init's root filesystem identity;
/// the socket pathname's SocketSpec uid/gid are a separate bind-time owner.
pub fn create_owned_socket(
    spec: &SocketSpec,
    runtime: &Path,
) -> Result<(OwnedFd, i32, aim_storage::socket_inode::Receipt), String> {
    let (fd, ty) = create_socket(spec)?;
    let receipt = aim_storage::socket_inode::allocated(runtime, fd.as_raw_fd(), 0, 0)
        .map_err(|error| format!("socket inode allocation {}: {error}", spec.name))?;
    Ok((fd, ty, receipt))
}

pub fn create_socket(spec: &SocketSpec) -> Result<(OwnedFd, i32), String> {
    let host_type = match spec.socket_type {
        SocketType::Stream => libc::SOCK_STREAM,
        SocketType::Dgram => libc::SOCK_DGRAM,
        SocketType::Seqpacket => libc::SOCK_SEQPACKET,
    };
    let dir = spec
        .host_path
        .parent()
        .ok_or_else(|| format!("{}: no parent directory", spec.host_path.display()))?;
    let name = spec
        .host_path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| format!("{}: bad socket name", spec.host_path.display()))?;
    let (fd, created_type) = match crate::unixsock::bind_at(dir, name, host_type) {
        Ok(fd) => (fd, host_type),
        Err(_) if host_type == libc::SOCK_SEQPACKET => (
            crate::unixsock::bind_at(dir, name, libc::SOCK_STREAM)
                .map_err(|e| format!("bind {}: {e}", spec.host_path.display()))?,
            libc::SOCK_STREAM,
        ),
        Err(e) => return Err(format!("bind {}: {e}", spec.host_path.display())),
    };
    if created_type == libc::SOCK_DGRAM {
        set_linux_buffers(fd.as_raw_fd());
    }
    // The guest owner and mode, on the inode; before the host mode, which
    // may deny the owner the write access an attribute change needs.
    let owner = crate::guest_inode::GuestInode {
        uid: Some(spec.uid),
        gid: Some(spec.gid),
        mode: Some(spec.perm),
    };
    crate::guest_inode::change(&spec.host_path, owner)
        .map_err(|e| format!("{}: {e}", spec.host_path.display()))?;
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(&spec.host_path, fs::Permissions::from_mode(spec.perm))
        .map_err(|e| format!("chmod {}: {e}", spec.host_path.display()))?;
    // SAFETY: listen on our socket.
    if spec.listen && unsafe { libc::listen(fd.as_raw_fd(), libc::SOMAXCONN) } != 0 {
        return Err(format!("listen: {}", io::Error::last_os_error()));
    }
    Ok((fd, created_type))
}

/// Linux's default socket buffers (net.core.[rw]mem_default). Darwin gives
/// an AF_UNIX datagram socket 4 KiB to receive into, so logd's `logdw`
/// overflowed and liblog dropped thousands of messages in a boot.
fn set_linux_buffers(fd: i32) {
    const BUFFER: libc::c_int = 212_992;
    const RECEIVE: libc::c_int = BUFFER + aim_storage::datagram_auth::RECEIVE_ROOM;
    for (opt, size) in [(libc::SO_SNDBUF, BUFFER), (libc::SO_RCVBUF, RECEIVE)] {
        // SAFETY: setting an int option on our socket.
        unsafe {
            libc::setsockopt(
                fd,
                libc::SOL_SOCKET,
                opt,
                (&size as *const libc::c_int).cast(),
                size_of::<libc::c_int>() as libc::socklen_t,
            )
        };
    }
}

fn open_file(spec: &FileSpec) -> Result<OwnedFd, String> {
    let flags = match spec.mode {
        FileMode::Read => libc::O_RDONLY,
        FileMode::Write => libc::O_WRONLY,
        FileMode::ReadWrite => libc::O_RDWR,
    };
    // A kernel file has no host file to open.
    if let Ok(fd) = aim_storage::kernfs::open::control(&spec.host, flags) {
        return Ok(fd.into());
    }
    let c_path = CString::new(spec.host.as_os_str().as_bytes()).map_err(|e| e.to_string())?;
    // SAFETY: open of a host path.
    let fd = unsafe { libc::open(c_path.as_ptr(), flags | libc::O_CLOEXEC) };
    if fd < 0 {
        return Err(format!(
            "{} ({}): {}",
            spec.guest,
            spec.host.display(),
            io::Error::last_os_error()
        ));
    }
    // SAFETY: fresh fd.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

fn socket_type_name(socket_type: SocketType) -> &'static str {
    match socket_type {
        SocketType::Stream => "stream",
        SocketType::Dgram => "dgram",
        SocketType::Seqpacket => "seqpacket",
    }
}

fn append(path: &Path, line: &str) {
    if let Ok(mut file) = fs::OpenOptions::new().create(true).append(true).open(path) {
        let _ = file.write_all(line.as_bytes());
    }
}

impl Launcher for HostLauncher {
    fn launch(&mut self, spec: &LaunchSpec) -> Result<u32, String> {
        if !self.linux_run.options.inline_identity {
            fs::write(&spec.identity_file, spec.identity.to_file_text())
                .map_err(|e| format!("{}: {e}", spec.identity_file.display()))?;
        }
        let mut passed: Vec<(OwnedFd, i32)> = Vec::new();
        let mut socket_receipts = Vec::new();
        for socket in &spec.sockets {
            let (fd, host_type, receipt) = create_owned_socket(socket, &self.layout.runtime)?;
            append(
                &self.layout.sockets_file(),
                &format!(
                    "{}\t/dev/socket/{}\t{}\t{}\t{}\t{}\n",
                    spec.service,
                    socket.name,
                    socket_type_name(socket.socket_type),
                    if host_type == libc::SOCK_STREAM {
                        "stream"
                    } else if host_type == libc::SOCK_DGRAM {
                        "dgram"
                    } else {
                        "seqpacket"
                    },
                    if socket.passcred { "passcred" } else { "-" },
                    if socket.listen { "listen" } else { "-" },
                ),
            );
            socket_receipts.push(format!(
                "{}:{}",
                socket.fd,
                receipt
                    .to_bytes()
                    .iter()
                    .map(|byte| format!("{byte:02x}"))
                    .collect::<String>()
            ));
            passed.push((fd, socket.fd));
        }
        // A file that cannot be opened is not published (init logs and
        // continues without its ANDROID_FILE_ variable).
        let mut env = spec.env.clone();
        for file in &spec.files {
            match open_file(file) {
                Ok(fd) => passed.push((fd, file.fd)),
                Err(error) => {
                    env.retain(|(key, _)| *key != file.env_name);
                    append(
                        &spec.log_file,
                        &format!("[guest-init] could not open file descriptor: {error}\n"),
                    );
                }
            }
        }
        let log = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&spec.log_file)
            .map_err(|e| format!("{}: {e}", spec.log_file.display()))?;
        let mut inherited = vec![0, 1, 2];
        inherited.extend(passed.iter().map(|(_, target)| *target));
        let mut argv = self.linux_run.command_line_with_fds(spec, &inherited);
        if let Some(cache) = &self.cache {
            argv.splice(1..1, ["--cache".into(), cache.clone()]);
        }
        let position = argv.iter().position(|arg| arg == "--guest-fds").unwrap();
        argv.splice(
            position..position,
            ["--socket-receipts".into(), socket_receipts.join(",")],
        );
        if let Some((_, locator)) = &self.posix {
            argv.splice(
                position..position,
                ["--posix-control".into(), locator.display().to_string()],
            );
        }
        let managed =
            match fs::symlink_metadata(self.layout.identity_dir().join("by-pid/namespace-init")) {
                Ok(_) => true,
                Err(error) if error.kind() == io::ErrorKind::NotFound => false,
                Err(error) => return Err(error.to_string()),
            };
        let suspended = managed || self.posix.is_some();
        let pid = spawn(&argv, &env, &passed, log.as_raw_fd(), suspended)?;
        if suspended {
            let registered = (|| {
                let process = aim_storage::process_namespace::ProcessIdentity::running(pid as i32)
                    .map_err(|error| error.to_string())?;
                self.mount_children.insert(pid, process);
                let table = self.layout.identity_dir().join("by-pid");
                let init = aim_storage::process_namespace::InitRegistration::read(&table)
                    .map_err(|error| error.to_string())?;
                crate::service_namespace::admit(
                    &self.layout.runtime,
                    process,
                    spec.mount_namespace.as_deref(),
                )?;
                aim_storage::process_identity::publish(
                    &table,
                    process.host_pid,
                    &spec.identity.to_file_text(),
                )
                .map_err(|error| format!("native child identity publication: {error}"))?;
                let guest_pid = if init.process == process {
                    1
                } else {
                    process.host_pid
                };
                let owner = aim_storage::posix_control::Owner { process, guest_pid };
                if let Some((controller, _)) = &self.posix {
                    controller
                        .register_guest(owner)
                        .map_err(|error| format!("POSIX child admission: {error}"))?;
                }
                let start = (process.start_seconds, process.start_microseconds);
                for join in &spec.cgroups {
                    let placed = join.clone().and_then(|join| {
                        aim_storage::cgroup_v1::place(
                            join.controller,
                            &join.root,
                            &join.group,
                            (process.host_pid, start),
                        )
                        .map_err(|error| format!("join {}: {error}", join.group.display()))
                    });
                    // init reports a profile that fails and runs the service.
                    if let Err(error) = placed {
                        eprintln!("service '{}': {error}", spec.service);
                    }
                }
                if unsafe { libc::kill(pid as i32, libc::SIGCONT) } != 0 {
                    return Err(io::Error::last_os_error().to_string());
                }
                Ok::<_, String>(owner)
            })();
            match registered {
                Ok(owner) => {
                    if self.posix.is_some() {
                        self.posix_children.insert(pid, owner);
                    }
                }
                Err(failure) => {
                    let killed = unsafe { libc::kill(pid as i32, libc::SIGKILL) };
                    if killed != 0 && io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
                    {
                        return Err(format!(
                            "{failure}; child termination: {}",
                            io::Error::last_os_error()
                        ));
                    }
                    loop {
                        let result = unsafe { libc::waitpid(pid as i32, std::ptr::null_mut(), 0) };
                        if result == pid as i32 {
                            break;
                        }
                        if io::Error::last_os_error().raw_os_error() != Some(libc::EINTR) {
                            return Err(format!(
                                "{failure}; child reap: {}",
                                io::Error::last_os_error()
                            ));
                        }
                    }
                    let by_pid = self.layout.identity_dir().join("by-pid");
                    self.retire_mount_namespace(pid).map_err(|error| {
                        format!("{failure}; native mount namespace cleanup: {error}")
                    })?;
                    match aim_storage::process_identity::forget(&by_pid, pid as i32) {
                        Ok(()) => {}
                        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                        Err(error) => {
                            return Err(format!("{failure}; native identity cleanup: {error}"));
                        }
                    }
                    return Err(failure);
                }
            }
        }
        self.children.insert(pid);
        if !suspended && !self.linux_run.options.inline_identity {
            let _ = std::os::unix::fs::symlink(
                &spec.identity_file,
                self.layout
                    .identity_dir()
                    .join("by-pid")
                    .join(pid.to_string()),
            );
        }
        Ok(pid)
    }

    fn kill_group(&mut self, pid: u32, signal: i32) {
        // SAFETY: signalling our own child's process group (or the child).
        unsafe {
            if libc::kill(-(pid as i32), signal) != 0 {
                libc::kill(pid as i32, signal);
            }
        }
    }

    fn reap(&mut self) -> Vec<(u32, Exit)> {
        let mut out = Vec::new();
        for pid in self.children.clone() {
            let mut status = 0;
            loop {
                // SAFETY: waitpid on our own child.
                let result = unsafe { libc::waitpid(pid as i32, &mut status, libc::WNOHANG) };
                if result == pid as i32 {
                    out.push(self.retired(pid, status));
                    break;
                }
                if result == 0 {
                    break;
                }
                let error = io::Error::last_os_error();
                if error.raw_os_error() == Some(libc::EINTR) {
                    continue;
                }
                if error.raw_os_error() == Some(libc::ECHILD) {
                    self.forget(pid);
                } else {
                    eprintln!("waitpid({pid}, WNOHANG): {error}");
                }
                break;
            }
        }
        out
    }

    fn reap_all(&mut self) -> Result<Vec<(u32, Exit)>, String> {
        let mut out = Vec::new();
        for pid in self.children.clone() {
            let mut status = 0;
            loop {
                // SAFETY: blocking waitpid on our own child after shutdown
                // has signalled every process group.
                let result = unsafe { libc::waitpid(pid as i32, &mut status, 0) };
                if result == pid as i32 {
                    out.push(self.retired(pid, status));
                    break;
                }
                let error = io::Error::last_os_error();
                if result < 0 && error.raw_os_error() == Some(libc::EINTR) {
                    continue;
                }
                if result < 0 && error.raw_os_error() == Some(libc::ECHILD) {
                    self.forget(pid);
                    break;
                }
                return Err(format!("waitpid({pid}): {error}"));
            }
        }
        Ok(out)
    }
}

impl Drop for HostLauncher {
    /// Services do not outlive their init.
    fn drop(&mut self) {
        for pid in std::mem::take(&mut self.children) {
            self.kill_group(pid, libc::SIGKILL);
            let mut status = 0;
            // SAFETY: reaping our own child.
            loop {
                let result = unsafe { libc::waitpid(pid as i32, &mut status, 0) };
                if result == pid as i32
                    || result < 0 && io::Error::last_os_error().raw_os_error() == Some(libc::ECHILD)
                {
                    self.forget(pid);
                    break;
                }
                if io::Error::last_os_error().raw_os_error() != Some(libc::EINTR) {
                    eprintln!(
                        "native launcher shutdown waitpid({pid}): {}",
                        io::Error::last_os_error()
                    );
                    break;
                }
            }
        }
    }
}

/// `posix_spawn` with only the listed descriptors inherited
/// (`POSIX_SPAWN_CLOEXEC_DEFAULT`), stdin from `/dev/null`, stdout and
/// stderr to `log_fd`, in a new process group with no signal blocked and
/// SIGPIPE's default action.
pub(super) fn spawn(
    argv: &[String],
    env: &[(String, String)],
    passed: &[(OwnedFd, i32)],
    log_fd: i32,
    suspended: bool,
) -> Result<u32, String> {
    let c_argv: Vec<CString> = argv
        .iter()
        .map(|a| CString::new(a.as_str()).map_err(|e| e.to_string()))
        .collect::<Result<_, _>>()?;
    let c_env: Vec<CString> = env
        .iter()
        .map(|(k, v)| CString::new(format!("{k}={v}")).map_err(|e| e.to_string()))
        .collect::<Result<_, _>>()?;
    let mut argv_ptrs: Vec<*mut libc::c_char> =
        c_argv.iter().map(|a| a.as_ptr() as *mut _).collect();
    argv_ptrs.push(std::ptr::null_mut());
    let mut env_ptrs: Vec<*mut libc::c_char> = c_env.iter().map(|a| a.as_ptr() as *mut _).collect();
    env_ptrs.push(std::ptr::null_mut());
    let dev_null = c"/dev/null";
    // SAFETY: posix_spawn with initialized attribute and file action objects.
    unsafe {
        let mut actions: libc::posix_spawn_file_actions_t = std::mem::zeroed();
        let mut attr: libc::posix_spawnattr_t = std::mem::zeroed();
        libc::posix_spawn_file_actions_init(&mut actions);
        libc::posix_spawnattr_init(&mut attr);
        if let Err(error) = aim_process::disclaim(&mut attr) {
            libc::posix_spawn_file_actions_destroy(&mut actions);
            libc::posix_spawnattr_destroy(&mut attr);
            return Err(format!("spawn responsibility: {error}"));
        }
        // A service starts with no signal blocked, as init's children do
        // (its `UnblockSignals` at fork), whatever mask this process has,
        // and with SIGPIPE's default action, which the Rust runtime ignores
        // in this process and init does not.
        let mut unblocked: libc::sigset_t = 0;
        libc::sigemptyset(&mut unblocked);
        libc::posix_spawnattr_setsigmask(&mut attr, &unblocked);
        let mut defaults: libc::sigset_t = 0;
        libc::sigemptyset(&mut defaults);
        libc::sigaddset(&mut defaults, libc::SIGPIPE);
        libc::posix_spawnattr_setsigdefault(&mut attr, &defaults);
        libc::posix_spawnattr_setflags(
            &mut attr,
            (libc::POSIX_SPAWN_SETPGROUP
                | libc::POSIX_SPAWN_SETSIGMASK
                | libc::POSIX_SPAWN_SETSIGDEF
                | libc::POSIX_SPAWN_CLOEXEC_DEFAULT
                | if suspended {
                    libc::POSIX_SPAWN_START_SUSPENDED
                } else {
                    0
                }) as libc::c_short,
        );
        libc::posix_spawnattr_setpgroup(&mut attr, 0);
        libc::posix_spawn_file_actions_addopen(
            &mut actions,
            0,
            dev_null.as_ptr(),
            libc::O_RDONLY,
            0,
        );
        libc::posix_spawn_file_actions_adddup2(&mut actions, log_fd, 1);
        libc::posix_spawn_file_actions_adddup2(&mut actions, log_fd, 2);
        // Sources may collide with targets: move every source above the
        // target range first.
        let mut staged = Vec::new();
        for (fd, target) in passed {
            let high = libc::fcntl(fd.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 256);
            if high < 0 {
                return Err(format!("F_DUPFD: {}", io::Error::last_os_error()));
            }
            staged.push(OwnedFd::from_raw_fd(high));
            libc::posix_spawn_file_actions_adddup2(&mut actions, high, *target);
        }
        let mut pid: libc::pid_t = 0;
        let r = libc::posix_spawn(
            &mut pid,
            c_argv[0].as_ptr(),
            &actions,
            &attr,
            argv_ptrs.as_ptr(),
            env_ptrs.as_ptr(),
        );
        libc::posix_spawn_file_actions_destroy(&mut actions);
        libc::posix_spawnattr_destroy(&mut attr);
        drop(staged);
        if r != 0 {
            return Err(format!(
                "posix_spawn {}: {}",
                argv[0],
                io::Error::from_raw_os_error(r)
            ));
        }
        Ok(pid as u32)
    }
}
