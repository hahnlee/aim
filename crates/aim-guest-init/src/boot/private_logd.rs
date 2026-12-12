//! Private boot experiment. Init owns the sockets and the daemon's lifetime.
use super::Boot;
use std::path::Path;
use std::time::{Duration, Instant};

pub(super) struct PrivateLogd(
    pub(super) std::process::Child,
    std::os::unix::net::UnixStream,
);

impl Drop for PrivateLogd {
    fn drop(&mut self) {
        drop(self.0.stdin.take());
        let deadline = Instant::now() + Duration::from_secs(2);
        while matches!(self.0.try_wait(), Ok(None)) {
            if Instant::now() >= deadline {
                if let Err(e) = self.0.kill() {
                    eprintln!("private logd kill: {e}");
                }
                break;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        match self.0.wait() {
            Ok(status) if status.success() => {
                let mut stats = String::new();
                match std::io::Read::read_to_string(&mut self.1, &mut stats) {
                    Ok(_) => eprintln!("private logd: {}", stats.trim()),
                    Err(e) => eprintln!("private logd stats: {e}"),
                }
            }
            other => eprintln!("private logd stop: {other:?}"),
        }
    }
}

impl Boot {
    pub fn start_private_logd(&mut self, program: &Path) -> Result<(), String> {
        use std::io::{BufRead, BufReader};
        use std::os::fd::AsRawFd;
        use std::os::unix::process::CommandExt;
        use std::process::{Command, Stdio};
        if self.private_logd.is_some()
            || self.options.ce_keychain.is_none()
            || !["logd", "logd-reinit"]
                .iter()
                .all(|name| self.options.exclude.contains(*name))
        {
            return Err("private logd requires a separate guest without Android logd".into());
        }
        let record = self
            .executor
            .supervisor
            .record("logd")
            .ok_or("missing logd.rc")?;
        let spec = self.executor.planner.plan(record, &*self.props.borrow())?;
        let mut command = Command::new(program);
        command
            .arg("--inherited")
            .arg(self.layout.identity_dir().join("by-pid"));
        let default = self
            .property("ro.logd.size")
            .unwrap_or_else(|| "256K".into());
        for name in [
            "main", "radio", "events", "system", "crash", "stats", "security", "kernel",
        ] {
            command.arg(
                self.property(&format!("ro.logd.size.{name}"))
                    .as_ref()
                    .unwrap_or(&default),
            );
        }
        let mut sockets = Vec::new();
        for name in ["logdw", "logdr", "logd"] {
            let mut socket = spec
                .sockets
                .iter()
                .find(|s| s.name == name)
                .ok_or("missing logd socket")?
                .clone();
            socket.listen = name != "logdw";
            let (fd, _) = crate::launch::create_socket(&socket)?;
            command.arg(fd.as_raw_fd().to_string());
            sockets.push(fd);
        }
        // SAFETY: only async-signal-safe fcntl on descriptors owned until spawn.
        unsafe {
            command.pre_exec(move || {
                for socket in &sockets {
                    if libc::fcntl(socket.as_raw_fd(), libc::F_SETFD, 0) < 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                }
                Ok(())
            });
        }
        let (ready, writer) = std::os::unix::net::UnixStream::pair().map_err(|e| e.to_string())?;
        ready
            .set_read_timeout(Some(Duration::from_secs(3)))
            .map_err(|e| e.to_string())?;
        let mut child = PrivateLogd(
            command
                .stdin(Stdio::piped())
                .stdout(Stdio::from(std::os::fd::OwnedFd::from(writer)))
                .spawn()
                .map_err(|e| e.to_string())?,
            ready,
        );
        drop(command);
        let mut line = String::new();
        BufReader::new(&mut child.1)
            .read_line(&mut line)
            .map_err(|e| e.to_string())?;
        if line.trim() != "ready" {
            return Err("private logd failed to start".into());
        }
        self.executor.set_property("logd.ready", "true")?;
        self.private_logd = Some(child);
        Ok(())
    }
}
