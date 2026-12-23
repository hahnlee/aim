//! Process-local authenticated control worker; prepared VM guards never migrate.
use aim_storage::{
    fsverity::{Identity, Metadata},
    verity_control::{Channel, Frame, Operation},
};
use std::{io, os::fd::AsRawFd, sync::Arc};
fn error(code: i32) -> io::Error {
    io::Error::from_raw_os_error(code)
}
/// Runs on one dedicated native thread. Imported proofs keep hidden descriptors
/// throughout the actual pager prepare/commit/abort lifetime.
pub fn worker(mut channel: Channel) -> io::Result<()> {
    worker_inner(&mut channel, None, || Ok(false))
}
pub fn worker_with_store(
    mut channel: Channel,
    store: Arc<aim_storage::fsverity::Store>,
) -> io::Result<()> {
    worker_inner(&mut channel, Some(store), || Ok(false))
}
fn worker_inner(
    channel: &mut Channel,
    store: Option<Arc<aim_storage::fsverity::Store>>,
    pause: impl Fn() -> io::Result<bool>,
) -> io::Result<()> {
    let mut pending: Option<(u64, [u8; 36], super::verity_pager::PreparedMapsGuard)> = None;
    let mut pending_digest = Vec::new();
    loop {
        if pending.is_none() && pause()? {
            return Ok(());
        }
        let (frame, proof) = match channel.receive() {
            Ok(value) => value,
            Err(failure)
                if pending.is_none()
                    && matches!(
                        failure.raw_os_error(),
                        Some(libc::ETIMEDOUT) | Some(libc::EAGAIN)
                    ) =>
            {
                continue;
            }
            Err(failure) => {
                if let Some((_, identity, guard)) = pending.take() {
                    if let Some(store) = &store {
                        let identity = Identity::from_bytes(&identity)?;
                        match store.lookup(identity) {
                            Ok(Some(marker)) if marker.descriptor().digest() == pending_digest => {
                                guard.commit()?
                            }
                            Ok(None) => guard.abort()?,
                            Ok(Some(_)) | Err(_) => {
                                guard.fail_closed()?;
                                return Err(error(libc::EIO));
                            }
                        }
                    } else {
                        guard.abort()?;
                    }
                }
                return Err(failure);
            }
        };
        let result = match frame.operation {
            Operation::Prepare => {
                if pending.is_some() {
                    Err(error(libc::EBUSY))
                } else {
                    let identity =
                        Identity::from_bytes(&frame.identity).map_err(|_| error(libc::EINVAL))?;
                    let metadata = Arc::new(
                        Metadata::from_private_fd(
                            proof.ok_or_else(|| error(libc::EPROTO))?,
                            identity,
                        )
                        .map_err(|failure| match failure {
                            aim_storage::fsverity::Error::Linux(code) => error(code),
                            aim_storage::fsverity::Error::Io(error) => error,
                        })?,
                    );
                    pending_digest = metadata.descriptor().digest();
                    match super::verity_pager::prepare_enable(identity, metadata) {
                        Ok(guard) => {
                            pending = Some((frame.transaction, frame.identity, guard));
                            Ok(Operation::Prepared)
                        }
                        Err(failure) => Err(failure),
                    }
                }
            }
            Operation::Abort | Operation::Commit => {
                if proof.is_some() {
                    return Err(error(libc::EPROTO));
                }
                match pending.take() {
                    Some((transaction, identity, guard))
                        if transaction == frame.transaction && identity == frame.identity =>
                    {
                        if frame.operation == Operation::Abort {
                            guard.abort().map(|()| Operation::Aborted)
                        } else {
                            guard.commit().map(|()| Operation::Committed)
                        }
                    }
                    Some(previous) => {
                        pending = Some(previous);
                        Err(error(libc::EPROTO))
                    }
                    None => Err(error(libc::ENOENT)),
                }
            }
            _ => Err(error(libc::EPROTO)),
        };
        let (operation, code) = match result {
            Ok(operation) => (operation, 0),
            Err(failure) => (
                Operation::Error,
                failure.raw_os_error().unwrap_or(libc::EIO),
            ),
        };
        channel.send(
            &Frame {
                operation,
                error: code,
                ..frame
            },
            None,
        )?;
    }
}
#[cfg(test)]
mod tests;

/// Created before guest execution from the native instance's explicit endpoint.
/// Closing its private control socket wakes the worker and aborts pending maps.
pub struct Runtime {
    pub client: Arc<aim_storage::verity_control::Client>,
    shutdown: aim_storage::private_fd::PrivateFd,
    thread: Option<std::thread::JoinHandle<io::Result<Option<Channel>>>>,
    pause: Option<(
        aim_storage::private_fd::PrivateFd,
        Arc<aim_storage::fsverity::Store>,
    )>,
}
impl Runtime {
    pub fn start(
        path: &std::path::Path,
        init: aim_storage::process_namespace::ProcessIdentity,
        timeout: std::time::Duration,
    ) -> io::Result<Self> {
        let (client, channel) = aim_storage::verity_control::Client::attach(path, init, timeout)?;
        let shutdown = channel.shutdown_handle()?;
        let thread = std::thread::Builder::new()
            .name("verity-control".into())
            .spawn(move || worker(channel).map(|()| None))?;
        Ok(Self {
            client: Arc::new(client),
            shutdown,
            thread: Some(thread),
            pause: None,
        })
    }
    pub fn start_with_store(
        path: &std::path::Path,
        init: aim_storage::process_namespace::ProcessIdentity,
        timeout: std::time::Duration,
        store: Arc<aim_storage::fsverity::Store>,
    ) -> io::Result<Self> {
        let (client, channel) = aim_storage::verity_control::Client::attach(path, init, timeout)?;
        let shutdown = channel.shutdown_handle()?;
        let mut runtime = Self {
            client: Arc::new(client),
            shutdown,
            thread: None,
            pause: None,
        };
        runtime.resume(channel, store)?;
        Ok(runtime)
    }
    fn resume(
        &mut self,
        mut channel: Channel,
        store: Arc<aim_storage::fsverity::Store>,
    ) -> io::Result<()> {
        let pause = {
            use aim_storage::private_fd::PrivateFd;
            let (tx, rx) = std::os::unix::net::UnixStream::pair()?;
            let rx = PrivateFd::adopt(rx.into())?;
            self.pause = Some((PrivateFd::adopt(tx.into())?, store.clone()));
            // Runtime keeps this duplicate alive until the worker joins.
            let control = self.shutdown.as_raw_fd();
            move || {
                let mut fds = [control, rx.as_raw_fd()].map(|fd| libc::pollfd {
                    fd,
                    events: libc::POLLIN,
                    revents: 0,
                });
                loop {
                    // SAFETY: both descriptors live through the poll.
                    if unsafe { libc::poll(fds.as_mut_ptr(), 2, -1) } >= 0 {
                        return Ok(fds[1].revents != 0);
                    }
                    let e = io::Error::last_os_error();
                    if e.kind() != io::ErrorKind::Interrupted {
                        return Err(e);
                    }
                }
            }
        };
        self.thread = Some(
            std::thread::Builder::new()
                .name("verity-control".into())
                .spawn(move || {
                    worker_inner(&mut channel, Some(store), pause)?;
                    Ok(Some(channel))
                })?,
        );
        Ok(())
    }
    // Preserve the parent's authenticated channel across the single-thread
    // window. Never shut down a socket shared with the other process.
    pub(crate) fn pause(&mut self) -> io::Result<Channel> {
        let (wake, _) = self.pause.as_ref().ok_or_else(|| error(libc::EINVAL))?;
        if unsafe { libc::shutdown(wake.as_raw_fd(), libc::SHUT_WR) } != 0 {
            return Err(io::Error::last_os_error());
        }
        self.thread
            .take()
            .unwrap()
            .join()
            .map_err(|_| error(libc::EIO))??
            .ok_or_else(|| error(libc::EPIPE))
    }
    pub(crate) fn restart(&mut self, channel: Channel) -> io::Result<()> {
        let (_, store) = self.pause.take().unwrap();
        self.resume(channel, store)
    }
    pub fn shutdown(mut self) -> io::Result<()> {
        self.stop()
    }
    fn stop(&mut self) -> io::Result<()> {
        if self.thread.is_none() {
            return Ok(());
        }
        if unsafe { libc::shutdown(self.shutdown.as_raw_fd(), libc::SHUT_RDWR) } != 0 {
            return Err(io::Error::last_os_error());
        }
        if let Some(thread) = self.thread.take() {
            match thread.join() {
                Ok(Ok(_)) => Ok(()),
                Ok(Err(error))
                    if matches!(
                        error.raw_os_error(),
                        Some(libc::EPIPE) | Some(libc::ECONNRESET)
                    ) =>
                {
                    Ok(())
                }
                Ok(Err(error)) => Err(error),
                Err(_) => Err(error(libc::EIO)),
            }
        } else {
            Ok(())
        }
    }
}
impl Drop for Runtime {
    fn drop(&mut self) {
        if let Err(failure) = self.stop() {
            eprintln!("verity worker shutdown failed: {failure}");
        }
    }
}

/// The process startup owner installs this client before any guest thread.
pub fn client() -> Option<Arc<aim_storage::verity_control::Client>> {
    crate::verity_client()
}
