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

mod host;

pub use host::{HostLauncher, create_socket};
#[cfg(test)]
use host::{create_owned_socket, spawn};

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
    /// `ro.vendor.aim.fork.<service>` is `spawn`: the service's forks are
    /// fresh processes (docs/fork.md).
    pub spawn_forks: bool,
    /// The groups `task_profiles` puts the process in, in order, and what
    /// of it cannot be applied.
    pub cgroups: Vec<Result<crate::task_profiles::Join, String>>,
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
    pub spawn_forks: bool,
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
        spawn_forks: true,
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
            spawn_forks: usage.contains("--spawn-forks"),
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
    /// The options of the host devices.
    fn devices(&self) -> Vec<String> {
        [
            ("--gpu", self.options.gpu, &self.gpu),
            ("--vulkan", self.options.vulkan, &self.vulkan),
            ("--display", self.options.display, &self.display),
        ]
        .into_iter()
        .filter_map(|(flag, on, value)| Some((flag, value.as_ref().filter(|_| on)?)))
        .flat_map(|(flag, value)| [flag.to_string(), value.display().to_string()])
        .collect()
    }

    /// Publishes the host devices in the layout's devices file, for the
    /// shells started beside init's services.
    pub fn write_devices(&self, layout: &Layout) -> Result<(), String> {
        let path = layout.devices_file();
        let text: String = self.devices().iter().map(|a| format!("{a}\n")).collect();
        std::fs::write(&path, text).map_err(|e| format!("{}: {e}", path.display()))
    }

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
        out.extend(self.devices());
        if self.options.spawn_forks && spec.spawn_forks {
            out.push("--spawn-forks".to_string());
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

#[cfg(test)]
mod tests;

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
