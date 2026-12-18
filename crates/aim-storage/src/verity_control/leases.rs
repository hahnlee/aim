//! The owner retains only readers. Darwin tracks writer aliases, including
//! descriptors queued in transit, and reports EOF after the last close.
use super::*;
use crate::{inode_lease::Identity, pipe_identity};
use Operation::{AdoptWriter, Denial, Exclusive, Writer};

struct Claim {
    _reader: PrivateFd,
    key: pipe_identity::Key,
    identity: Identity,
    kind: Operation,
}
pub(super) struct Registry {
    queue: PrivateFd,
    claims: BTreeMap<i32, Claim>,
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
        })
    }
    fn reap(&mut self) -> io::Result<()> {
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
                    self.claims.remove(&(event.ident as i32));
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
        if kind == AdoptWriter {
            let fd = proof.ok_or_else(|| error(libc::EINVAL))?;
            let key = pipe_identity::key(fd.as_raw_fd())?.ok_or_else(|| error(libc::EINVAL))?;
            if self
                .claims
                .values()
                .any(|c| c.identity == identity && c.kind == Writer && c.key == key)
            {
                return Ok(None);
            }
            return Err(error(libc::EINVAL));
        }
        if proof.is_some() || !matches!(kind, Writer | Denial | Exclusive) {
            return Err(error(libc::EPROTO));
        }
        if self.claims.values().any(|c| {
            c.identity == identity
                && !matches!(
                    (kind, c.kind),
                    (Writer, Writer) | (Denial, Denial | Exclusive) | (Exclusive, Denial)
                )
        }) {
            return Err(error(libc::EBUSY));
        }
        let (reader, writer) = crate::private_fd::pipe()?;
        let key = pipe_identity::key(writer.as_raw_fd())?.ok_or_else(|| error(libc::EPROTO))?;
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
        self.claims.insert(
            fd,
            Claim {
                _reader: reader,
                key,
                identity,
                kind,
            },
        );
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
