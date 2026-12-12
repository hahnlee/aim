//! Private boot experiment. Init owns the sockets and the daemon's lifetime.
use super::Boot;
use aim_storage::datagram_auth as auth;
use std::io::{self, BufRead, BufReader, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

struct Issuer {
    key: auth::Key,
    stop: UnixStream,
    worker: Option<std::thread::JoinHandle<()>>,
}

impl Issuer {
    fn start(table: &Path, endpoint: &str) -> io::Result<Self> {
        let mut key = [0; 32];
        // SAFETY: the whole array is writable.
        unsafe {
            libc::arc4random_buf(key.as_mut_ptr().cast(), key.len());
        }
        let listener = crate::unixsock::listen(&table.join(auth::ISSUER), 128)?;
        let (stop, watch) = UnixStream::pair()?;
        std::fs::write(table.join(auth::ENDPOINT), endpoint)?;
        let table = table.to_owned();
        let worker = std::thread::Builder::new()
            .name("dgram-credentials".into())
            .spawn(move || {
                let mut fds = [watch.as_raw_fd(), listener.as_raw_fd()].map(|fd| libc::pollfd {
                    fd,
                    events: libc::POLLIN,
                    revents: 0,
                });
                loop {
                    // SAFETY: both descriptors remain open throughout the loop.
                    if unsafe { libc::poll(fds.as_mut_ptr(), 2, -1) } < 0 {
                        let error = io::Error::last_os_error();
                        if error.kind() == io::ErrorKind::Interrupted {
                            continue;
                        }
                        eprintln!("datagram credential poll: {error}");
                        break;
                    }
                    if fds[0].revents != 0 {
                        break;
                    }
                    let result = listener.accept().and_then(|(mut stream, _)| {
                        let pid = auth::peer_pid(&stream)?;
                        let (uid, gid) = auth::credentials(&table, pid)?;
                        let mut ids = [0u8; 12];
                        ids[..4].copy_from_slice(&pid.to_le_bytes());
                        ids[4..8].copy_from_slice(&uid.to_le_bytes());
                        ids[8..].copy_from_slice(&gid.to_le_bytes());
                        stream.set_write_timeout(Some(Duration::from_secs(1)))?;
                        stream.write_all(&ids)?;
                        stream.write_all(&auth::derive(&key, &ids))
                    });
                    if let Err(error) = result {
                        eprintln!("datagram credential request: {error}");
                    }
                }
            })?;
        Ok(Self {
            key,
            stop,
            worker: Some(worker),
        })
    }
}

impl Drop for Issuer {
    fn drop(&mut self) {
        let _ = self.stop.shutdown(std::net::Shutdown::Both);
        if self.worker.take().unwrap().join().is_err() {
            eprintln!("datagram credential thread panicked");
        }
    }
}

pub(super) struct PrivateLogd {
    issuer: Option<Issuer>,
    // The pre_exec closure retains the bound sockets between generations.
    command: Command,
    period: Duration,
    restart_at: Instant,
    child: Option<Running>,
}

struct Running(std::process::Child, std::os::unix::net::UnixStream);

impl PrivateLogd {
    fn spawn(&mut self) -> Result<u32, String> {
        let (ready, writer) = std::os::unix::net::UnixStream::pair().map_err(|e| e.to_string())?;
        ready
            .set_read_timeout(Some(Duration::from_secs(3)))
            .map_err(|e| e.to_string())?;
        let started = Instant::now();
        let result = self
            .command
            .stdout(Stdio::from(std::os::fd::OwnedFd::from(writer)))
            .spawn();
        // Release the parent's writer before waiting for the readiness message.
        self.command.stdout(Stdio::null());
        let mut child = Running(result.map_err(|e| e.to_string())?, ready);
        if let Some(issuer) = &self.issuer {
            child
                .0
                .stdin
                .as_mut()
                .unwrap()
                .write_all(&issuer.key)
                .map_err(|e| e.to_string())?;
        }
        let mut line = String::new();
        BufReader::new(&mut child.1)
            .read_line(&mut line)
            .map_err(|e| e.to_string())?;
        if line.trim() != "ready" {
            return Err("private logd failed to start".into());
        }
        let pid = child.0.id();
        self.child = Some(child);
        self.restart_at = started + self.period;
        Ok(pid)
    }

    fn reap(&mut self) -> std::io::Result<Option<std::process::ExitStatus>> {
        let Some(child) = &mut self.child else {
            return Ok(None);
        };
        let status = child.0.try_wait()?;
        if status.is_some() {
            self.child = None;
        }
        Ok(status)
    }

    pub(super) fn deadline(&self) -> Option<Instant> {
        self.child.is_none().then_some(self.restart_at)
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        // A crash was already reaped and is reported by init.
        if matches!(self.0.try_wait(), Ok(Some(_))) {
            return;
        }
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
        use std::os::unix::process::CommandExt;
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
        command.stdin(Stdio::piped());
        let issuer = Issuer::start(
            &self.layout.identity_dir().join("by-pid"),
            "/dev/socket/logdw",
        )
        .map_err(|e| e.to_string())?;
        self.private_logd = Some(PrivateLogd {
            issuer: Some(issuer),
            command,
            period: Duration::from_secs(record.def.restart_period),
            restart_at: Instant::now(),
            child: None,
        });
        self.launch_private_logd()
    }

    pub(super) fn launch_private_logd(&mut self) -> Result<(), String> {
        let logd = self
            .private_logd
            .as_mut()
            .ok_or("private logd not configured")?;
        let pid = logd.spawn()?;
        self.executor
            .set_property("init.svc_debug_pid.logd", &pid.to_string())?;
        self.executor.set_property("init.svc.logd", "running")?;
        self.executor.set_property("logd.ready", "true")
    }

    pub(super) fn reap_private_logd(&mut self) -> Result<(), String> {
        let Some(logd) = &mut self.private_logd else {
            return Ok(());
        };
        if let Some(status) = logd.reap().map_err(|e| e.to_string())? {
            eprintln!("private logd exited: {status}, scheduling restart");
            self.executor.set_property("logd.ready", "false")?;
            self.executor.set_property("init.svc_debug_pid.logd", "")?;
            self.executor.set_property("init.svc.logd", "restarting")?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn issuer_requires_live_membership_and_tracks_effective_ids() {
        use aim_storage::process_namespace::{
            ProcessIdentity, register_mount_namespace, retire_mount_namespace,
        };
        use std::io::Read;
        let table = aim_paths::scratch_dir("aim-issuer");
        let issuer = Issuer::start(&table, "/dev/socket/test").unwrap();
        let request = || {
            let mut stream = crate::unixsock::connect_at(&table, auth::ISSUER).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let mut data = Vec::new();
            stream.read_to_end(&mut data).unwrap();
            data
        };
        let pid = std::process::id();
        let file = table.join(pid.to_string());
        std::fs::write(&file, "uid\t0\ngid\t0\n").unwrap();
        assert!(request().is_empty());
        let process = ProcessIdentity::running_strict(pid as i32).unwrap();
        register_mount_namespace(&table, process, "test").unwrap();
        let root = request();
        assert_eq!(root.len(), 44);
        std::fs::write(&file, "uid\t0\ngid\t0\neuid\t12001\negid\t12002\n").unwrap();
        let app = request();
        let ids: [u8; 12] = [
            pid.to_le_bytes(),
            12001u32.to_le_bytes(),
            12002u32.to_le_bytes(),
        ]
        .concat()
        .try_into()
        .unwrap();
        assert_eq!(&app[..12], &ids);
        assert!(&app[12..] == auth::derive(&issuer.key, &ids));
        assert!(app[12..] != root[12..]);
        retire_mount_namespace(&table, process).unwrap();
        assert!(request().is_empty());
        drop(issuer);
        std::fs::remove_dir_all(table).unwrap();
    }

    fn fixture(script: &str) -> PrivateLogd {
        let mut command = Command::new("/bin/sh");
        command.args(["-c", script]).stdin(Stdio::piped());
        PrivateLogd {
            issuer: None,
            command,
            period: Duration::from_secs(5),
            restart_at: Instant::now(),
            child: None,
        }
    }

    #[test]
    fn restart_deadline_tracks_each_start_and_exit_is_consumed_once() {
        let mut service = fixture("echo ready; read line; exit 7");
        for _ in 0..2 {
            let before = Instant::now();
            service.spawn().unwrap();
            let after = Instant::now();
            assert!(service.deadline().is_none());
            assert!(service.reap().unwrap().is_none());
            let child = &mut service.child.as_mut().unwrap().0;
            drop(child.stdin.take());
            child.wait().unwrap();
            assert_eq!(service.reap().unwrap().unwrap().code(), Some(7));
            assert!(service.reap().unwrap().is_none());
            let at = service.deadline().unwrap();
            assert!((before + service.period..=after + service.period).contains(&at));
        }
    }

    #[test]
    fn exit_before_readiness_does_not_publish_a_child() {
        let mut service = fixture("exit 7");
        assert!(service.spawn().is_err());
        assert!(service.child.is_none());
    }
}
