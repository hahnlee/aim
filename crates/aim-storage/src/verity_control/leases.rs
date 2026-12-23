//! The owner retains only readers. Darwin tracks writer aliases, including
//! descriptors queued in transit, and reports EOF after the last close.
use super::*;
use crate::{inode_lease::Identity, pipe_identity};
use Operation::{AdoptWriter, Denial, Exclusive, Writer};

/// sys/fcntl.h.
const F_SETNOSIGPIPE: i32 = 73;

struct Claim {
    reader: PrivateFd,
    kind: Operation,
}
pub(super) struct Registry {
    queue: PrivateFd,
    claims: BTreeMap<(Identity, i32), Claim>,
    readers: BTreeMap<i32, Identity>,
}
impl Registry {
    pub(super) fn new() -> io::Result<Self> {
        let queue = PrivateFd::allocate(|| {
            let fd = unsafe { libc::kqueue() };
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(unsafe { OwnedFd::from_raw_fd(fd) })
        })?;
        Ok(Self {
            queue,
            claims: BTreeMap::new(),
            readers: BTreeMap::new(),
        })
    }
    fn reap(&mut self) -> io::Result<()> {
        if self.claims.is_empty() {
            return Ok(());
        }
        let mut events: [libc::kevent; 32] = unsafe { std::mem::zeroed() };
        let now = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        loop {
            let n = unsafe {
                libc::kevent(
                    self.queue.as_raw_fd(),
                    std::ptr::null(),
                    0,
                    events.as_mut_ptr(),
                    events.len() as i32,
                    &now,
                )
            };
            if n < 0 {
                let e = io::Error::last_os_error();
                if e.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(e);
            }
            for event in &events[..n as usize] {
                if event.flags & libc::EV_EOF != 0 {
                    let fd = event.ident as i32;
                    if let Some(identity) = self.readers.remove(&fd) {
                        self.claims.remove(&(identity, fd));
                    }
                }
            }
            if n < events.len() as i32 {
                return Ok(());
            }
        }
    }
    fn request(
        &mut self,
        identity: Identity,
        kind: Operation,
        proof: Option<&PrivateFd>,
    ) -> io::Result<Option<PrivateFd>> {
        self.reap()?;
        let mut matching = self
            .claims
            .range((identity, 0)..=(identity, i32::MAX))
            .map(|(_, claim)| claim);
        if kind == AdoptWriter {
            let fd = proof.ok_or_else(|| error(libc::EINVAL))?;
            let key = pipe_identity::key(fd.as_raw_fd())?.ok_or_else(|| error(libc::EINVAL))?;
            // Only imports need a kernel identity. The retained reader
            // reports the same two pipe handles in the opposite order.
            for claim in matching.filter(|c| c.kind == Writer) {
                if pipe_identity::info(claim.reader.as_raw_fd())? == (key.1, key.0) {
                    return Ok(None);
                }
            }
            return Err(error(libc::EINVAL));
        }
        if proof.is_some() || !matches!(kind, Writer | Denial | Exclusive) {
            return Err(error(libc::EPROTO));
        }
        if matching.any(|c| {
            !matches!(
                (kind, c.kind),
                (Writer, Writer) | (Denial, Denial | Exclusive) | (Exclusive, Denial)
            )
        }) {
            return Err(error(libc::EBUSY));
        }
        let (reader, writer) = crate::private_fd::pipe()?;
        // `WriterLease::check_live` writes to the pipe. The flag belongs to
        // the open description, so every holder's copy has it.
        if unsafe { libc::fcntl(writer.as_raw_fd(), F_SETNOSIGPIPE, 1) } < 0 {
            return Err(io::Error::last_os_error());
        }
        let fd = reader.as_raw_fd();
        let event = libc::kevent {
            ident: fd as _,
            filter: libc::EVFILT_READ,
            flags: libc::EV_ADD | libc::EV_CLEAR,
            fflags: 0,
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
        {
            return Err(io::Error::last_os_error());
        }
        self.readers.insert(fd, identity);
        self.claims.insert((identity, fd), Claim { reader, kind });
        Ok(Some(writer))
    }
}
impl Server {
    pub(super) fn lease_request(
        &self,
        mut channel: Channel,
        mut frame: Frame,
        proof: Option<PrivateFd>,
    ) -> io::Result<()> {
        if frame.transaction != 0 || frame.generation != 0 || frame.error != 0 {
            return Err(error(libc::EPROTO));
        }
        let identity = Identity::from_bytes(&frame.identity)?;
        let result = self
            .leases
            .lock()
            .unwrap()
            .request(identity, frame.operation, proof.as_ref());
        match result {
            Ok(fd) => channel.send(&frame, fd.as_ref()),
            Err(e) => {
                frame.error = e.raw_os_error().unwrap_or(libc::EIO);
                channel.send(&frame, None)
            }
        }
    }
}
impl OwnerConfig {
    pub(crate) fn lease(
        &self,
        identity: Identity,
        operation: Operation,
        proof: Option<&PrivateFd>,
    ) -> io::Result<Option<PrivateFd>> {
        let mut channel = connect(
            &self.endpoint.with_extension("admission"),
            self.process,
            Duration::from_secs(5),
        )?;
        let mut frame = Frame {
            identity: identity.to_bytes(),
            operation,
            transaction: 0,
            generation: 0,
            error: 0,
        };
        channel.send(&frame, proof)?;
        let (reply, fd) = channel.receive()?;
        frame.error = reply.error;
        if reply != frame || fd.is_some() != (reply.error == 0 && operation != AdoptWriter) {
            return Err(error(libc::EPROTO));
        }
        if reply.error != 0 {
            return Err(error(reply.error));
        }
        Ok(fd)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn reap_multiple_batches_preserves_live_siblings() {
        const MARKER: &str = "LEASE_REAP_FIXTURE_EXECUTED";
        if crate::inode_lease::tests::isolated_fork_fixture(
            "verity_control::leases::tests::reap_multiple_batches_preserves_live_siblings",
            MARKER,
        ) {
            return;
        }
        let mut registry = Registry::new().unwrap();
        let identity = Identity {
            dev: 1,
            ino: 1,
            generation: 1,
            birth_seconds: 1,
            birth_nanoseconds: 0,
        };
        let live = registry.request(identity, Writer, None).unwrap().unwrap();
        let mut writers = Vec::new();
        for ino in 1..=66 {
            writers.push(
                registry
                    .request(Identity { ino, ..identity }, Writer, None)
                    .unwrap()
                    .unwrap(),
            );
        }
        // The second writer for this inode must match its own reader.
        registry
            .request(identity, AdoptWriter, Some(&writers[0]))
            .unwrap();
        assert_eq!(
            registry
                .request(identity, AdoptWriter, Some(&writers[1]))
                .err()
                .unwrap()
                .raw_os_error(),
            Some(libc::EINVAL)
        );
        drop(writers);
        registry
            .request(identity, AdoptWriter, Some(&live))
            .unwrap();
        assert_eq!(registry.claims.len(), 1);
        assert_eq!(registry.readers.len(), 1);
        assert_eq!(
            registry
                .request(identity, Denial, None)
                .err()
                .unwrap()
                .raw_os_error(),
            Some(libc::EBUSY)
        );
        let other = registry
            .request(
                Identity {
                    generation: 2,
                    ..identity
                },
                Denial,
                None,
            )
            .unwrap();
        drop((live, other));
        registry.reap().unwrap();
        assert!(registry.claims.is_empty() && registry.readers.is_empty());
        println!("{MARKER}");
    }
}
