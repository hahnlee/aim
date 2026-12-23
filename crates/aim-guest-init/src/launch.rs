//! Service process launch: each service is a host process running
//! `linux-run --root <image> ... <program> <args>`.
//!
//! init's child-side setup (`Service::Start` after `fork`) splits in two:
//! descriptors (`socket`, `file`) are created here and passed at fixed fd
//! numbers with their `ANDROID_SOCKET_*` / `ANDROID_FILE_*` variables;
//! credentials, priority and limits go into the identity record the syscall
//! layer reports from.

use std::collections::BTreeSet;
use std::ffi::CString;
use std::fs;
use std::io::{self, Write as _};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use aim_android_init::rc::{FileMode, SocketType};

use crate::identity::Identity;
use crate::paths::Layout;

/// The first fd a service's descriptors are passed at.
pub const FIRST_DESCRIPTOR_FD: i32 = 3;

/// One `socket` line, ready to create.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SocketSpec {
    pub name: String,
    pub socket_type: SocketType,
    pub passcred: bool,
    pub listen: bool,
    pub perm: u32,
    pub uid: u32,
    pub gid: u32,
    /// Host path of `/dev/socket/<name>`.
    pub host_path: PathBuf,
    /// `ANDROID_SOCKET_<name>` with non-alphanumerics as `_`.
    pub env_name: String,
    /// The fd number the child receives it at.
    pub fd: i32,
}

/// One `file` line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileSpec {
    pub guest: String,
    pub host: PathBuf,
    pub mode: FileMode,
    pub env_name: String,
    pub fd: i32,
}

/// Everything needed to start one service process.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LaunchSpec {
    pub service: String,
    pub origin: crate::service_namespace::LaunchOrigin,
    pub mount_namespace: Option<String>,
    /// Starts of this service so far, including this one.
    pub generation: u64,
    /// Guest argv after property expansion; `argv[0]` is the program.
    pub argv: Vec<String>,
    /// Guest environment: init's (`PATH` plus `export`s), the service's
    /// `setenv`s, then the descriptor variables.
    pub env: Vec<(String, String)>,
    pub sockets: Vec<SocketSpec>,
    pub files: Vec<FileSpec>,
    pub identity: Identity,
    pub identity_file: PathBuf,
    pub log_file: PathBuf,
}

/// `Descriptor::Publish`: the key plus the name, non-alphanumerics as `_`.
pub fn descriptor_env_name(prefix: &str, name: &str) -> String {
    format!("{prefix}{name}")
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect()
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LinuxRunOptions {
    pub cache: bool,
    pub path_map: bool,
    pub identity: bool,
    pub inline_identity: bool,
    pub inherit_env: bool,
    pub binder: bool,
    pub seclabel: bool,
    pub gpu: bool,
    pub vulkan: bool,
    pub display: bool,
    /// `--stdio-null`: the service's stdio is /dev/null, as init gives it,
    /// and only the layer's messages reach the log.
    pub stdio_null: bool,
}

impl LinuxRunOptions {
    /// Everything `docs/guest-init-contract.md` specifies.
    pub const CONTRACT: Self = Self {
        cache: true,
        path_map: true,
        identity: true,
        inline_identity: true,
        inherit_env: true,
        binder: true,
        seclabel: true,
        gpu: true,
        vulkan: true,
        display: true,
        stdio_null: true,
    };

    /// Which contract options a `linux-run` binary accepts, from its usage
    /// text.
    pub fn detect(binary: &Path) -> Result<Self, String> {
        let output = Command::new(binary)
            .arg("--help")
            .output()
            .map_err(|error| format!("linux-run capability query {}: {error}", binary.display()))?;
        Self::from_usage_output(output)
            .map_err(|error| format!("linux-run capability query {}: {error}", binary.display()))
    }

    fn from_usage_output(output: std::process::Output) -> Result<Self, String> {
        // linux-run's usage exits 2; a killed helper establishes no contract.
        if !matches!(output.status.code(), Some(0 | 2)) {
            return Err(format!("{} before usage was established", output.status));
        }
        let usage = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        let header = usage
            .lines()
            .any(|line| line.trim_start().starts_with("usage:"));
        let root = usage
            .split_whitespace()
            .any(|word| word.trim_matches(['[', ']']) == "--root");
        if !header || !root {
            return Err(format!("{} without valid usage evidence", output.status));
        }
        Ok(Self {
            cache: usage
                .split_whitespace()
                .any(|word| word.trim_matches(['[', ']']) == "--cache"),
            path_map: usage.contains("--path-map"),
            identity: usage.contains("--identity"),
            inline_identity: usage.contains("--identity-text") && usage.contains("--by-pid"),
            inherit_env: usage.contains("--inherit-env"),
            binder: usage.contains("--binder"),
            seclabel: usage.contains("--seclabel"),
            gpu: usage.contains("--gpu"),
            vulkan: usage.contains("--vulkan"),
            display: usage.contains("--display"),
            stdio_null: usage.contains("--stdio-null"),
        })
    }

    pub fn missing(&self) -> Vec<&'static str> {
        let mut out = Vec::new();
        if !self.path_map {
            out.push("--path-map");
        }
        if !self.identity {
            out.push("--identity");
        }
        if !self.inherit_env {
            out.push("--inherit-env");
        }
        if !self.binder {
            out.push("--binder");
        }
        if !self.seclabel {
            out.push("--seclabel");
        }
        if !self.stdio_null {
            out.push("--stdio-null");
        }
        out
    }
}

/// How to invoke `linux-run`.
#[derive(Clone, Debug)]
pub struct LinuxRun {
    pub binary: PathBuf,
    pub image: PathBuf,
    pub path_map_file: PathBuf,
    /// The bootstrap name of the binder host serving the guest's binder
    /// devices (docs/guest-init-contract.md, section 1).
    pub binder: Option<String>,
    /// Host devices every service may use: the host GPU libraries behind
    /// the GLES and Vulkan drivers and the display server behind the
    /// composer (docs/guest-init-contract.md, section 1).
    pub gpu: Option<PathBuf>,
    pub vulkan: Option<PathBuf>,
    pub display: Option<PathBuf>,
    pub trace: bool,
    pub options: LinuxRunOptions,
}

impl LinuxRun {
    /// The host command line (argv of the host process).
    pub fn command_line(&self, spec: &LaunchSpec) -> Vec<String> {
        let mut inherited = vec![0, 1, 2];
        inherited.extend(spec.sockets.iter().map(|socket| socket.fd));
        inherited.extend(spec.files.iter().map(|file| file.fd));
        self.command_line_with_fds(spec, &inherited)
    }
    fn command_line_with_fds(&self, spec: &LaunchSpec, inherited: &[i32]) -> Vec<String> {
        let mut out = vec![
            self.binary.display().to_string(),
            "--root".to_string(),
            self.image.display().to_string(),
        ];
        if self.options.path_map {
            out.push("--path-map".to_string());
            out.push(self.path_map_file.display().to_string());
        }
        if self.options.inline_identity {
            out.push("--identity-text".into());
            out.push(spec.identity.to_file_text());
            out.push("--by-pid".into());
            out.push(
                spec.identity_file
                    .with_file_name("by-pid")
                    .display()
                    .to_string(),
            );
        } else if self.options.identity {
            out.push("--identity".to_string());
            out.push(spec.identity_file.display().to_string());
        }
        if self.options.inherit_env {
            out.push("--inherit-env".to_string());
        }
        if self.options.binder
            && let Some(name) = &self.binder
        {
            out.push("--binder".to_string());
            out.push(name.clone());
        }
        // An empty label is one init would compute from the executable's
        // file context, which needs the policy; the layer then reports none.
        if self.options.seclabel && !spec.identity.seclabel.is_empty() {
            out.push("--seclabel".to_string());
            out.push(spec.identity.seclabel.clone());
        }
        for (flag, on, value) in [
            ("--gpu", self.options.gpu, &self.gpu),
            ("--vulkan", self.options.vulkan, &self.vulkan),
            ("--display", self.options.display, &self.display),
        ] {
            if let (true, Some(value)) = (on, value) {
                out.push(flag.to_string());
                out.push(value.display().to_string());
            }
        }
        if self.options.stdio_null {
            out.push("--stdio-null".to_string());
        }
        if self.trace {
            out.push("--trace".to_string());
        }
        out.push("--guest-fds".into());
        out.push(
            inherited
                .iter()
                .map(i32::to_string)
                .collect::<Vec<_>>()
                .join(","),
        );
        out.extend(spec.argv.iter().cloned());
        out
    }
}

/// How a service process ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Exit {
    Code(i32),
    Signal(i32),
}

impl Exit {
    /// `si_code == CLD_EXITED && si_status == 0`.
    pub fn is_success(self) -> bool {
        self == Exit::Code(0)
    }

    pub fn from_wait_status(status: i32) -> Self {
        if libc::WIFSIGNALED(status) {
            Exit::Signal(libc::WTERMSIG(status))
        } else {
            Exit::Code(libc::WEXITSTATUS(status))
        }
    }
}

impl std::fmt::Display for Exit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Exit::Code(code) => write!(f, "exited with status {code}"),
            Exit::Signal(signal) => write!(f, "killed by signal {signal}"),
        }
    }
}

/// Starts and stops service processes.
pub trait Launcher {
    /// Starts the process; returns its pid.
    fn launch(&mut self, spec: &LaunchSpec) -> Result<u32, String>;
    /// `KillProcessGroup`.
    fn kill_group(&mut self, pid: u32, signal: i32);
    /// Processes that exited since the last call.
    fn reap(&mut self) -> Vec<(u32, Exit)>;
    /// Waits for every owned process to exit and reaps it.
    fn reap_all(&mut self) -> Result<Vec<(u32, Exit)>, String> {
        Ok(self.reap())
    }
}

/// Records launches; pids are synthetic and nothing exits on its own.
#[derive(Debug)]
pub struct DryRunLauncher {
    pub linux_run: LinuxRun,
    pub launches: Vec<(u32, LaunchSpec)>,
    pub kills: Vec<(u32, i32)>,
    next_pid: u32,
    live: BTreeSet<u32>,
    exited: Vec<(u32, Exit)>,
}

impl DryRunLauncher {
    pub fn new(linux_run: LinuxRun) -> Self {
        Self {
            linux_run,
            launches: Vec::new(),
            kills: Vec::new(),
            next_pid: 1000,
            live: BTreeSet::new(),
            exited: Vec::new(),
        }
    }

    /// Makes `pid` exit at the next [`Launcher::reap`].
    pub fn exit(&mut self, pid: u32, exit: Exit) {
        if self.live.remove(&pid) {
            self.exited.push((pid, exit));
        }
    }

    /// The launch report printed by `guest-init --dry-run`.
    pub fn describe(&self, pid: u32, spec: &LaunchSpec) -> String {
        describe_launch(&self.linux_run, pid, spec)
    }
}

impl Launcher for DryRunLauncher {
    fn launch(&mut self, spec: &LaunchSpec) -> Result<u32, String> {
        self.next_pid += 1;
        self.live.insert(self.next_pid);
        self.launches.push((self.next_pid, spec.clone()));
        Ok(self.next_pid)
    }

    fn kill_group(&mut self, pid: u32, signal: i32) {
        self.kills.push((pid, signal));
        if signal == libc::SIGKILL || signal == libc::SIGTERM {
            self.exit(pid, Exit::Signal(signal));
        }
    }

    fn reap(&mut self) -> Vec<(u32, Exit)> {
        std::mem::take(&mut self.exited)
    }
}

/// Multi-line description of a launch.
pub fn describe_launch(linux_run: &LinuxRun, pid: u32, spec: &LaunchSpec) -> String {
    let mut out = format!(
        "launch {} [pid {pid}] uid={} gid={} groups={:?} caps(eff)={:#x}\n",
        spec.service,
        spec.identity.uid,
        spec.identity.gid,
        spec.identity.groups,
        spec.identity.capabilities.effective
    );
    out.push_str(&format!(
        "  exec: {}\n",
        shell_join(&linux_run.command_line(spec))
    ));
    let env: Vec<String> = spec.env.iter().map(|(k, v)| format!("{k}={v}")).collect();
    out.push_str(&format!("  env: {}\n", env.join(" ")));
    for socket in &spec.sockets {
        out.push_str(&format!(
            "  fd {}: socket /dev/socket/{} {:?}{}{} {:o} {}:{}\n",
            socket.fd,
            socket.name,
            socket.socket_type,
            if socket.passcred { "+passcred" } else { "" },
            if socket.listen { "+listen" } else { "" },
            socket.perm,
            socket.uid,
            socket.gid
        ));
    }
    for file in &spec.files {
        out.push_str(&format!(
            "  fd {}: file {} {:?}\n",
            file.fd, file.guest, file.mode
        ));
    }
    out
}

fn shell_join(args: &[String]) -> String {
    args.iter()
        .map(|a| {
            if a.is_empty() || a.contains(|c: char| c.is_whitespace() || "'\"$\\".contains(c)) {
                format!("'{}'", a.replace('\'', "'\\''"))
            } else {
                a.clone()
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Launches real processes with `posix_spawn`.
pub struct HostLauncher {
    cache: Option<String>,
    pub linux_run: LinuxRun,
    layout: Layout,
    children: BTreeSet<u32>,
    posix: Option<(
        std::sync::Arc<aim_storage::posix_broker::Controller>,
        PathBuf,
    )>,
    posix_children: std::collections::BTreeMap<u32, aim_storage::posix_control::Owner>,
    mount_children:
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

    fn forget(&mut self, pid: u32) {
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
fn spawn(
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn owned_mount_receipts_retire_on_exit_error_and_shutdown() {
        for mode in [
            "exit",
            "signal",
            "echild",
            "drop",
            "reused",
            "foreign",
            "malformed",
        ] {
            let directory = aim_paths::scratch_dir("aim-mount-retire");
            fs::create_dir(directory.join("image")).unwrap();
            let layout = Layout::new(
                directory.join("image"),
                directory.join("data"),
                Some(directory.join("run")),
            );
            let table = layout.identity_dir().join("by-pid");
            fs::create_dir_all(&table).unwrap();
            let log = fs::File::create(directory.join("log")).unwrap();
            let linux_run = LinuxRun {
                binary: "/unused/linux-run".into(),
                image: layout.image.clone(),
                path_map_file: layout.path_map_file(),
                binder: None,
                gpu: None,
                vulkan: None,
                display: None,
                trace: false,
                options: LinuxRunOptions::default(),
            };
            let mut launcher = HostLauncher::new(linux_run, layout);
            let pid = spawn(&["/usr/bin/true".into()], &[], &[], log.as_raw_fd(), true).unwrap();
            launcher.children.insert(pid);
            let process =
                aim_storage::process_namespace::ProcessIdentity::running(pid as i32).unwrap();
            launcher.mount_children.insert(pid, process);
            aim_storage::process_namespace::register_mount_namespace(&table, process, "owned")
                .unwrap();

            match mode {
                "reused" | "foreign" => super::mount_fixture::overwrite(
                    &table,
                    process.host_pid,
                    format!(
                        "AIMPROCNS1\t{}\t{}\t{}\treplacement\n",
                        process.host_pid + i32::from(mode == "foreign"),
                        process.start_seconds + u64::from(mode == "reused"),
                        process.start_microseconds,
                    ),
                )
                .unwrap(),
                "malformed" => {
                    super::mount_fixture::overwrite(&table, process.host_pid, b"damaged").unwrap()
                }
                _ => {}
            }
            let before = super::mount_fixture::snapshot(&table, process.host_pid).unwrap();
            if mode == "drop" {
                drop(launcher);
            } else {
                assert_eq!(
                    unsafe {
                        libc::kill(
                            pid as i32,
                            if mode == "signal" {
                                libc::SIGKILL
                            } else {
                                libc::SIGCONT
                            },
                        )
                    },
                    0
                );
                if mode == "echild" {
                    assert_eq!(
                        unsafe { libc::waitpid(pid as i32, std::ptr::null_mut(), 0) },
                        pid as i32
                    );
                    assert!(launcher.reap().is_empty());
                } else {
                    let exits = launcher.reap_all().unwrap();
                    assert_eq!(exits.len(), 1);
                    assert_eq!(
                        exits[0].1,
                        if mode == "signal" {
                            Exit::Signal(libc::SIGKILL)
                        } else {
                            Exit::Code(0)
                        }
                    );
                }
                assert!(launcher.children.is_empty());
                assert!(launcher.mount_children.is_empty());
            }
            if matches!(mode, "reused" | "foreign" | "malformed") {
                assert_eq!(
                    super::mount_fixture::snapshot(&table, process.host_pid).unwrap(),
                    before,
                    "{mode}"
                );
            } else {
                assert!(
                    aim_storage::process_namespace::mount_registrations(&table)
                        .unwrap()
                        .is_empty(),
                    "{mode}"
                );
            }
            fs::remove_dir_all(directory).unwrap();
        }
    }

    #[test]
    fn host_reap_all_waits_for_every_owned_child() {
        let directory =
            std::env::temp_dir().join(format!("aim-host-reap-all-{}", std::process::id()));
        fs::create_dir_all(directory.join("image")).unwrap();
        let layout = Layout::new(
            directory.join("image"),
            directory.join("data"),
            Some(directory.join("run")),
        );
        let linux_run = LinuxRun {
            binary: "/unused/linux-run".into(),
            image: layout.image.clone(),
            path_map_file: layout.path_map_file(),
            binder: None,
            gpu: None,
            vulkan: None,
            display: None,
            trace: false,
            options: LinuxRunOptions::default(),
        };
        let mut launcher = HostLauncher::new(linux_run, layout);
        // SAFETY: the child touches no shared Rust state and waits for the
        // launcher's shutdown signal.
        let pid = unsafe { libc::fork() };
        assert!(pid >= 0);
        if pid == 0 {
            unsafe {
                libc::setpgid(0, 0);
                loop {
                    libc::pause();
                }
            }
        }
        // Both sides set the group, so the kill below never precedes it.
        unsafe {
            libc::setpgid(pid, pid);
        }
        launcher.children.insert(pid as u32);
        launcher.kill_group(pid as u32, libc::SIGKILL);
        let exits = launcher.reap_all().unwrap();
        assert_eq!(exits.len(), 1);
        assert_eq!(exits[0].0, pid as u32);
        assert!(matches!(exits[0].1, Exit::Signal(libc::SIGKILL)));
        assert_eq!(
            unsafe { libc::waitpid(pid, std::ptr::null_mut(), libc::WNOHANG) },
            -1,
            "owned child must already be reaped"
        );
        fs::remove_dir_all(directory).unwrap();
    }

    /// A service's SIGTERM reaches it even when init's thread has it
    /// blocked, as a launcher's inherited mask would (#2704).
    #[test]
    fn a_service_starts_with_no_signal_blocked() {
        let log = fs::File::open("/dev/null").unwrap();
        let mut term: libc::sigset_t = 0;
        let mut old: libc::sigset_t = 0;
        // SAFETY: masks of this test's own thread, restored below.
        unsafe {
            libc::sigemptyset(&mut term);
            libc::sigaddset(&mut term, libc::SIGTERM);
            libc::pthread_sigmask(libc::SIG_BLOCK, &term, &mut old);
        }
        let spawned = spawn(
            &["/bin/sleep".into(), "60".into()],
            &[],
            &[],
            log.as_raw_fd(),
            false,
        );
        // SAFETY: as above.
        unsafe { libc::pthread_sigmask(libc::SIG_SETMASK, &old, std::ptr::null_mut()) };
        let pid = spawned.unwrap() as i32;
        let mut status = 0;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        // SAFETY: signalling and reaping the child this test started.
        unsafe {
            libc::kill(pid, libc::SIGTERM);
            while libc::waitpid(pid, &mut status, libc::WNOHANG) == 0 {
                if std::time::Instant::now() > deadline {
                    libc::kill(pid, libc::SIGKILL);
                    libc::waitpid(pid, &mut status, 0);
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        }
        assert!(libc::WIFSIGNALED(status));
        assert_eq!(libc::WTERMSIG(status), libc::SIGTERM);
    }

    /// A service takes SIGPIPE's default action, which init's children
    /// have, not this process's ignored one (the Rust runtime's).
    #[test]
    fn a_service_starts_with_the_default_sigpipe() {
        let log = fs::File::open("/dev/null").unwrap();
        let pid = spawn(
            &[
                "/bin/sh".into(),
                "-c".into(),
                "kill -PIPE $$; exit 3".into(),
            ],
            &[],
            &[],
            log.as_raw_fd(),
            false,
        )
        .unwrap() as i32;
        let mut status = 0;
        // SAFETY: reaping the child this test started.
        assert_eq!(unsafe { libc::waitpid(pid, &mut status, 0) }, pid);
        assert!(libc::WIFSIGNALED(status));
        assert_eq!(libc::WTERMSIG(status), libc::SIGPIPE);
    }

    #[test]
    fn host_nonblocking_reap_retires_an_already_reaped_owner() {
        let directory =
            std::env::temp_dir().join(format!("aim-host-reap-echild-{}", std::process::id()));
        fs::create_dir_all(directory.join("image")).unwrap();
        let layout = Layout::new(
            directory.join("image"),
            directory.join("data"),
            Some(directory.join("run")),
        );
        let linux_run = LinuxRun {
            binary: "/unused/linux-run".into(),
            image: layout.image.clone(),
            path_map_file: layout.path_map_file(),
            binder: None,
            gpu: None,
            vulkan: None,
            display: None,
            trace: false,
            options: LinuxRunOptions::default(),
        };
        let mut launcher = HostLauncher::new(linux_run, layout);
        // SAFETY: the child exits immediately without touching shared state.
        let pid = unsafe { libc::fork() };
        assert!(pid >= 0);
        if pid == 0 {
            unsafe { libc::_exit(0) }
        }
        assert_eq!(unsafe { libc::waitpid(pid, std::ptr::null_mut(), 0) }, pid);
        launcher.children.insert(pid as u32);
        assert!(launcher.reap().is_empty());
        assert!(
            launcher.children.is_empty(),
            "ECHILD must retire the launcher's stale ownership record"
        );
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn host_reap_all_retires_an_already_reaped_owner() {
        let directory =
            std::env::temp_dir().join(format!("aim-host-reap-all-echild-{}", std::process::id()));
        fs::create_dir_all(directory.join("image")).unwrap();
        let layout = Layout::new(
            directory.join("image"),
            directory.join("data"),
            Some(directory.join("run")),
        );
        let linux_run = LinuxRun {
            binary: "/unused/linux-run".into(),
            image: layout.image.clone(),
            path_map_file: layout.path_map_file(),
            binder: None,
            gpu: None,
            vulkan: None,
            display: None,
            trace: false,
            options: LinuxRunOptions::default(),
        };
        let mut launcher = HostLauncher::new(linux_run, layout);
        // SAFETY: the child exits immediately without touching shared state.
        let pid = unsafe { libc::fork() };
        assert!(pid >= 0);
        if pid == 0 {
            unsafe { libc::_exit(0) }
        }
        assert_eq!(unsafe { libc::waitpid(pid, std::ptr::null_mut(), 0) }, pid);
        launcher.children.insert(pid as u32);
        assert!(launcher.reap_all().unwrap().is_empty());
        assert!(
            launcher.children.is_empty(),
            "ECHILD must retire stale ownership before launcher Drop can signal it"
        );
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn posix_child_stays_stopped_until_native_identity_is_published() {
        let directory = aim_paths::scratch_dir("aim-posix-launch");
        let marker = directory.join("child-ran");
        let log = fs::File::create(directory.join("log")).unwrap();
        let pid = spawn(
            &["/usr/bin/touch".into(), marker.display().to_string()],
            &[],
            &[],
            log.as_raw_fd(),
            true,
        )
        .unwrap();
        struct Child(i32);
        impl Drop for Child {
            fn drop(&mut self) {
                unsafe {
                    libc::kill(self.0, libc::SIGKILL);
                    libc::waitpid(self.0, std::ptr::null_mut(), 0);
                }
            }
        }
        let child = Child(pid as i32);
        let process = aim_storage::process_namespace::ProcessIdentity::running(child.0).unwrap();
        let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
        let size = std::mem::size_of_val(&info) as i32;
        assert_eq!(
            unsafe {
                libc::proc_pidinfo(
                    child.0,
                    libc::PROC_PIDTBSDINFO,
                    1,
                    (&mut info as *mut libc::proc_bsdinfo).cast(),
                    size,
                )
            },
            size
        );
        assert_eq!(info.pbi_status, 4 /* XNU SSTOP */);
        assert!(!marker.exists());
        assert!(process.is_live());
        fs::write(
            directory.join("native-receipt"),
            format!(
                "{}:{}:{}",
                process.host_pid, process.start_seconds, process.start_microseconds
            ),
        )
        .unwrap();
        assert_eq!(unsafe { libc::kill(child.0, libc::SIGCONT) }, 0);
        let mut status = 0;
        assert_eq!(unsafe { libc::waitpid(child.0, &mut status, 0) }, child.0);
        assert!(libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0);
        assert!(marker.exists());
        std::mem::forget(child);
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn descriptor_names_follow_init() {
        assert_eq!(
            descriptor_env_name("ANDROID_SOCKET_", "ot-daemon"),
            "ANDROID_SOCKET_ot_daemon"
        );
        assert_eq!(
            descriptor_env_name("ANDROID_FILE_", "/dev/kmsg"),
            "ANDROID_FILE__dev_kmsg"
        );
    }

    #[test]
    fn native_service_socket_has_allocator_inode_owner_separate_from_bound_path() {
        let dir = std::env::temp_dir().join(format!("gi-socket-owner-{}", std::process::id()));
        let sockets = dir.join("dev/socket");
        fs::create_dir_all(&sockets).unwrap();
        let spec = SocketSpec {
            name: "owned-listener".into(),
            socket_type: SocketType::Stream,
            passcred: false,
            listen: true,
            perm: 0o660,
            uid: 2000,
            gid: 3003,
            host_path: sockets.join("owned-listener"),
            env_name: "ANDROID_SOCKET_owned_listener".into(),
            fd: 3,
        };
        let (fd, _, receipt) = create_owned_socket(&spec, &dir).unwrap();
        let identity = aim_storage::socket_inode::identity(fd.as_raw_fd()).unwrap();
        assert_eq!(receipt.identity, identity);
        receipt.validate(fd.as_raw_fd()).unwrap();
        let owner = aim_storage::socket_inode::Table::lock(&dir, receipt)
            .unwrap()
            .read()
            .unwrap()
            .unwrap();
        assert_eq!((owner.uid, owner.gid, owner.mode), (0, 0, 0o777));
        let path_owner = crate::guest_inode::read(&spec.host_path).unwrap().unwrap();
        assert_eq!(
            (path_owner.uid, path_owner.gid, path_owner.mode),
            (Some(2000), Some(3003), Some(0o660))
        );
        drop(fd);
        fs::remove_dir_all(dir).unwrap();
    }

    /// A datagram socket (logd's `logdw`) holds what Linux's does, not
    /// Darwin's 4 KiB.
    #[test]
    fn a_dgram_socket_gets_linux_buffers() {
        let dir = std::env::temp_dir().join(format!("gi-sock-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let spec = SocketSpec {
            name: "logdw".into(),
            socket_type: SocketType::Dgram,
            passcred: true,
            listen: false,
            perm: 0o222,
            uid: 0,
            gid: 0,
            host_path: dir.join("logdw"),
            env_name: "ANDROID_SOCKET_logdw".into(),
            fd: 3,
        };
        let (fd, _) = create_socket(&spec).unwrap();
        let mut v: libc::c_int = 0;
        let mut len = size_of::<libc::c_int>() as libc::socklen_t;
        // SAFETY: reading an int option of our socket into a local.
        unsafe {
            libc::getsockopt(
                fd.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_RCVBUF,
                (&mut v as *mut libc::c_int).cast(),
                &mut len,
            )
        };
        assert!(v >= 212_992, "{v}");
        let _ = fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod capability_failure_tests {
    use super::LinuxRunOptions;
    use std::process::Command;
    fn output(script: &str) -> std::process::Output {
        Command::new("/bin/sh")
            .args(["-c", script])
            .output()
            .unwrap()
    }
    #[test]
    fn actual_signalled_usage_helper_is_not_unsupported_legacy() {
        let error = LinuxRunOptions::from_usage_output(output("kill -KILL $$"))
            .err()
            .unwrap();
        assert!(
            error.contains("signal") && error.contains("usage"),
            "{error}"
        );
    }
    #[test]
    fn real_normal_usage_exit_two_preserves_partial_legacy_options() {
        let options = LinuxRunOptions::from_usage_output(output(
            "printf 'usage: linux-run [--root DIR] [--gpu DIR]\n'; exit 2",
        ))
        .unwrap();
        assert!(options.gpu);
        assert!(!options.cache);
        assert!(!options.identity);
        assert!(!options.path_map);
    }
    #[test]
    fn cache_option_requires_its_own_argument_name() {
        for (flag, expected) in [
            ("--cache", true),
            ("--cache-index", false),
            ("--no-cache", false),
        ] {
            let options = LinuxRunOptions::from_usage_output(output(&format!(
                "printf 'usage: linux-run --root DIR [{flag} DIR]\\n'"
            )))
            .unwrap();
            assert_eq!(options.cache, expected);
        }
    }
    #[test]
    fn empty_or_unrelated_error_output_does_not_establish_usage() {
        for script in [
            "exit 2",
            "printf 'cannot access --root\n' >&2; exit 1",
            "printf 'usage: unrelated\n'; exit 2",
        ] {
            assert!(LinuxRunOptions::from_usage_output(output(script)).is_err());
        }
    }
    #[test]
    fn missing_usage_helper_is_a_real_spawn_error() {
        let root = aim_paths::scratch_dir("aim-capability-missing");
        let error = LinuxRunOptions::detect(&root.join("absent")).err().unwrap();
        assert!(error.contains("capability query"));
        std::fs::remove_dir(root).unwrap();
    }
}

#[cfg(test)]
mod mount_fixture {
    include!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../aim-storage/tests/support/mount_fixture.rs"
    ));
}
