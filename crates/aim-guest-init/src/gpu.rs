//! One renderer per boot. The client finds its socket beside its own
//! dylib, so even two boots of the same image have separate sessions.
use std::fs;
use std::io::{self, Read};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

pub(crate) struct Daemon {
    pub dir: PathBuf,
    child: Option<Child>,
}

pub(crate) struct Starting {
    daemon: Daemon,
    deadline: Instant,
}

impl Starting {
    pub fn start(bundle: &Path) -> io::Result<Self> {
        // Keep the path short enough for sockaddr_un even on deep checkouts.
        let dir = PathBuf::from(format!(
            "/private/tmp/aim-gpu-{}-{:016x}",
            std::process::id(),
            // SAFETY: arc4random has no arguments.
            unsafe { (libc::arc4random() as u64) << 32 | libc::arc4random() as u64 }
        ));
        fs::DirBuilder::new().mode(0o700).create(&dir)?;
        let mut daemon = Daemon { dir, child: None };
        fs::copy(bundle.join("libEGL.dylib"), daemon.dir.join("libEGL.dylib"))?;
        symlink("libEGL.dylib", daemon.dir.join("libGLESv2.dylib"))?;
        let child = Command::new(bundle.join("daemon"))
            .arg(daemon.dir.join("gpu.sock"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        daemon.child = Some(child);
        Ok(Self {
            daemon,
            deadline: Instant::now() + Duration::from_secs(10),
        })
    }

    pub fn finish(self) -> io::Result<Daemon> {
        let Self {
            mut daemon,
            deadline,
        } = self;
        let mut ready = daemon.child.as_mut().unwrap().stdout.take().unwrap();
        let mut fd = libc::pollfd {
            fd: ready.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        for expected in b"ready\n" {
            loop {
                let ms = deadline
                    .saturating_duration_since(Instant::now())
                    .as_millis() as i32;
                // SAFETY: one live pipe in a local pollfd.
                match unsafe { libc::poll(&mut fd, 1, ms) } {
                    1 => break,
                    0 => return Err(io::ErrorKind::TimedOut.into()),
                    _ if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted => {
                        continue;
                    }
                    _ => return Err(io::Error::last_os_error()),
                }
            }
            let mut b = [0];
            ready.read_exact(&mut b)?;
            if b[0] != *expected {
                return Err(io::Error::other("invalid renderer handshake"));
            }
        }
        Ok(daemon)
    }
}

impl Daemon {
    pub fn check(&mut self) -> io::Result<()> {
        if let Some(status) = self.child.as_mut().unwrap().try_wait()? {
            return Err(io::Error::other(format!("renderer exited: {status}")));
        }
        Ok(())
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        if let Some(child) = &mut self.child {
            drop(child.stdin.take());
            let deadline = Instant::now() + Duration::from_secs(3);
            loop {
                match child.try_wait() {
                    Ok(None) if Instant::now() < deadline => {
                        std::thread::sleep(Duration::from_millis(5))
                    }
                    Ok(None) => {
                        eprintln!("GPU daemon shutdown timed out");
                        let _ = child.kill();
                        let _ = child.wait();
                        break;
                    }
                    Ok(Some(status)) if status.success() => break,
                    result => {
                        eprintln!("GPU daemon shutdown: {result:?}");
                        break;
                    }
                }
            }
        }
        if let Err(e) = fs::remove_dir_all(&self.dir) {
            eprintln!("GPU directory cleanup: {e}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn private_renderer_lifetime_and_failed_handshake() {
        let bundle = std::env::temp_dir().join(format!("aim-render-test-{}", std::process::id()));
        fs::DirBuilder::new().mode(0o700).create(&bundle).unwrap();
        let executable = bundle.join("daemon");
        fs::write(bundle.join("libEGL.dylib"), b"client").unwrap();
        fs::write(&executable, "#!/bin/sh\necho ready\ncat >/dev/null\n").unwrap();
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();
        // A later preparation step may fail before the handshake is collected.
        let pending = Starting::start(&bundle).unwrap();
        let dir = pending.daemon.dir.clone();
        drop(pending);
        assert!(!dir.exists());

        let mut renderer = Starting::start(&bundle).unwrap().finish().unwrap();
        renderer.check().unwrap();
        let dir = renderer.dir.clone();
        assert_eq!(
            fs::metadata(&dir).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(fs::read(dir.join("libGLESv2.dylib")).unwrap(), b"client");
        drop(renderer);
        assert!(!dir.exists());

        fs::write(&executable, "#!/bin/sh\necho bad\n").unwrap();
        assert!(Starting::start(&bundle).and_then(Starting::finish).is_err());
        fs::remove_dir_all(bundle).unwrap();
    }
}
