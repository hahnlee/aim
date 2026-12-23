//! Leases a fork's child takes over, and transitions.

use super::*;

/// Parent holds admission without adding a mapping membership. A child must
/// register its own actual process and publish every restored identity first.
pub struct ForkLease {
    pub(super) channel: Channel,
    pub(super) frame: Frame,
}

impl Client {
    pub fn fork_lease(
        &self,
        identities: impl IntoIterator<Item = [u8; 36]>,
    ) -> io::Result<ForkLease> {
        let identities = identities.into_iter().collect::<BTreeSet<_>>();
        if identities.len() > 65536 {
            return Err(error(libc::E2BIG));
        }
        let mut channel = connect(&self.path, self.init, self.timeout)?;
        let frame = Frame {
            operation: Operation::ForkBegin,
            transaction: self.member,
            identity: [0; 36],
            generation: identities.len() as u64,
            error: 0,
        };
        channel.send_identities(&frame, Operation::ForkIdentity, identities)?;
        let (reply, proof) = channel.receive()?;
        if reply.operation == Operation::Error {
            return Err(error(reply.error));
        }
        if proof.is_some() || reply != frame {
            return Err(error(libc::EPROTO));
        }
        Ok(ForkLease { channel, frame })
    }
}

impl ForkLease {
    pub fn child_published(mut self, child_member: u64) -> io::Result<()> {
        self.frame.operation = Operation::ForkHandoff;
        self.frame.generation = child_member;
        self.channel.send(&self.frame, None)?;
        let (reply, proof) = self.channel.receive()?;
        if proof.is_some() || reply != self.frame {
            return Err(error(libc::EPROTO));
        }
        Ok(())
    }
    pub fn abort(mut self) -> io::Result<()> {
        self.frame.operation = Operation::MapAbort;
        self.channel.send(&self.frame, None)?;
        let (reply, proof) = self.channel.receive()?;
        if proof.is_some() || reply != self.frame {
            return Err(error(libc::EPROTO));
        }
        Ok(())
    }
}

impl Coordinator {
    fn batch_admission(
        self: &Arc<Self>,
        process: u64,
        identities: &BTreeSet<[u8; 36]>,
        timeout: Duration,
    ) -> io::Result<Vec<Admission>> {
        let deadline = std::time::Instant::now() + timeout;
        let mut state = self.state.lock().unwrap();
        loop {
            if !state.processes.get(&process).is_some_and(|p| p.is_live()) {
                return Err(error(libc::ESRCH));
            }
            let mut active = false;
            for identity in identities {
                let inode = state.inodes.entry(*identity).or_default();
                if inode.poisoned {
                    return Err(error(libc::EIO));
                }
                active |= inode.active.is_some();
            }
            if !active {
                break;
            }
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            if remaining.is_zero() {
                return Err(error(libc::ETIMEDOUT));
            }
            let (next, result) = self.changed.wait_timeout(state, remaining).unwrap();
            state = next;
            if result.timed_out() {
                return Err(error(libc::ETIMEDOUT));
            }
        }
        let mut guards = Vec::new();
        guards
            .try_reserve_exact(identities.len())
            .map_err(|_| error(libc::ENOMEM))?;
        for identity in identities {
            state.inodes.get_mut(identity).unwrap().admissions += 1;
            guards.push(Admission {
                owner: self.clone(),
                process,
                identity: *identity,
                published: false,
            });
        }
        Ok(guards)
    }
}

impl Server {
    pub(super) fn fork_request(&self, mut channel: Channel, frame: Frame) -> io::Result<()> {
        if frame.generation > 65536 || frame.identity != [0; 36] || frame.error != 0 {
            return Err(error(libc::EPROTO));
        }
        let identities =
            channel.receive_identities(&frame, Operation::ForkIdentity, self.timeout)?;
        let guards =
            match self
                .coordinator
                .batch_admission(frame.transaction, &identities, self.timeout)
            {
                Ok(guards) => guards,
                Err(failure) => {
                    channel.send(
                        &Frame {
                            operation: Operation::Error,
                            error: failure.raw_os_error().unwrap_or(libc::EIO),
                            ..frame
                        },
                        None,
                    )?;
                    return Err(failure);
                }
            };
        channel.send(&frame, None)?;
        let (done, proof) = channel.receive()?;
        if proof.is_some()
            || done.transaction != frame.transaction
            || done.identity != [0; 36]
            || done.error != 0
        {
            return Err(error(libc::EPROTO));
        }
        match done.operation {
            Operation::MapAbort => {}
            Operation::ForkHandoff => {
                let mut state = self.coordinator.state.lock().unwrap();
                let process = state
                    .processes
                    .get(&done.generation)
                    .ok_or_else(|| error(libc::ESRCH))?;
                let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
                let size = std::mem::size_of_val(&info) as i32;
                if !process.is_live()
                    || unsafe {
                        libc::proc_pidinfo(
                            process.host_pid,
                            libc::PROC_PIDTBSDINFO,
                            1,
                            (&mut info as *mut libc::proc_bsdinfo).cast(),
                            size,
                        )
                    } != size
                    || info.pbi_ppid as i32 != channel.peer.host_pid
                {
                    return Err(error(libc::EPERM));
                }
                // The lease's admissions hold every enable back, so the child joins the
                // inodes it inherited mapped here, in one step.
                for identity in &identities {
                    state
                        .inodes
                        .get_mut(identity)
                        .ok_or_else(|| error(libc::EPROTO))?
                        .members
                        .insert(done.generation, 1);
                }
                self.coordinator.changed.notify_all();
            }
            _ => return Err(error(libc::EPROTO)),
        }
        drop(guards);
        channel.send(&done, None)
    }
    pub(super) fn unmap_request(&self, mut channel: Channel, frame: Frame) -> io::Result<()> {
        if frame.generation == 0
            || frame.generation > 65536
            || frame.identity != [0; 36]
            || frame.error != 0
        {
            return Err(error(libc::EPROTO));
        }
        let identities =
            channel.receive_identities(&frame, Operation::UnmapIdentity, self.timeout)?;
        match self.coordinator.unmap_many(frame.transaction, &identities) {
            Ok(()) => channel.send(&frame, None),
            Err(failure) => {
                channel.send(
                    &Frame {
                        operation: Operation::Error,
                        error: failure.raw_os_error().unwrap_or(libc::EIO),
                        ..frame
                    },
                    None,
                )?;
                Err(failure)
            }
        }
    }
}

fn metadata_error(failure: crate::fsverity::Error) -> io::Error {
    match failure {
        crate::fsverity::Error::Linux(code) => error(code),
        crate::fsverity::Error::Io(error) => error,
    }
}

fn file_identity(file: &impl std::os::fd::AsFd) -> io::Result<(u64, u64)> {
    let mut stat: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(file.as_fd().as_raw_fd(), &mut stat) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok((stat.st_dev as u64, stat.st_ino))
}

impl Server {
    pub fn enable_request(&self, mut channel: Channel) -> io::Result<()> {
        let store = self
            .store
            .lock()
            .unwrap()
            .clone()
            .ok_or_else(|| error(libc::ENODEV))?;
        let (frame, proof) = channel.receive()?;
        if frame.operation != Operation::EnableBegin {
            return Err(error(libc::EPROTO));
        }
        {
            let state = self.coordinator.state.lock().unwrap();
            if state.processes.get(&frame.transaction) != Some(&channel.peer) {
                return Err(error(libc::EPERM));
            }
        }
        let identity = crate::fsverity::Identity::from_bytes(&frame.identity)?;
        let proof = proof.ok_or_else(|| error(libc::EPROTO))?;
        let prepared = crate::fsverity::Metadata::from_private_fd(proof.try_clone()?, identity)
            .map_err(metadata_error)?;
        let expected = file_identity(&prepared.backing_descriptor())?;
        let mut transition = self.prepare(frame.identity, &proof)?;
        let ack = Frame {
            operation: Operation::EnablePrepared,
            ..frame.clone()
        };
        let exchange = (|| {
            channel.send(&ack, None)?;
            channel.receive()
        })();
        let marker = store.lookup(identity).map_err(metadata_error)?;
        let committed = marker.as_ref().is_some_and(|metadata| {
            file_identity(&metadata.backing_descriptor()).ok() == Some(expected)
        });
        if committed {
            transition.published()?;
        }
        match exchange {
            Ok((published, receipt))
                if published.operation == Operation::Abort
                    && published.transaction == frame.transaction
                    && !committed =>
            {
                transition.abort()?;
                channel.send(
                    &Frame {
                        operation: Operation::Aborted,
                        ..frame
                    },
                    None,
                )
            }
            Ok((published, receipt))
                if published.operation == Operation::EnablePublished
                    && published.transaction == frame.transaction
                    && published.identity == frame.identity =>
            {
                let receipt = crate::fsverity::Metadata::from_private_fd(
                    receipt.ok_or_else(|| error(libc::EPROTO))?,
                    identity,
                )
                .map_err(metadata_error)?;
                if !committed
                    || file_identity(&receipt.backing_descriptor())? != expected
                    || receipt.descriptor().digest() != prepared.descriptor().digest()
                {
                    if committed {
                        transition.published()?;
                        transition.commit()?;
                    } else {
                        transition.abort()?;
                    }
                    return Err(error(libc::EPROTO));
                }
                transition.published()?;
                transition.commit()?;
                channel.send(
                    &Frame {
                        operation: Operation::EnableComplete,
                        ..frame
                    },
                    None,
                )
            }
            _ => {
                if committed {
                    transition.published()?;
                    transition.commit()?;
                } else {
                    transition.abort()?;
                }
                Err(error(libc::EIO))
            }
        }
    }
}

pub struct RemoteTransition {
    pub(super) channel: Channel,
    pub(super) frame: Frame,
}

impl Client {
    pub fn enable_transition(
        &self,
        identity: [u8; 36],
        proof: &PrivateFd,
    ) -> io::Result<RemoteTransition> {
        let endpoint = self.path.with_extension("enable");
        let mut channel = connect(&endpoint, self.init, self.timeout)?;
        let frame = Frame {
            operation: Operation::EnableBegin,
            transaction: self.member,
            identity,
            generation: 0,
            error: 0,
        };
        channel.send(&frame, Some(proof))?;
        let (reply, fd) = channel.receive()?;
        if fd.is_some()
            || reply.operation != Operation::EnablePrepared
            || reply.transaction != frame.transaction
            || reply.identity != identity
        {
            return Err(error(libc::EPROTO));
        }
        Ok(RemoteTransition { channel, frame })
    }
}

impl RemoteTransition {
    pub fn published(mut self, metadata: &crate::fsverity::Metadata) -> io::Result<()> {
        let proof = PrivateFd::allocate(|| {
            let fd = unsafe {
                libc::fcntl(
                    metadata.backing_descriptor().as_raw_fd(),
                    libc::F_DUPFD_CLOEXEC,
                    0,
                )
            };
            if fd < 0 {
                Err(io::Error::last_os_error())
            } else {
                Ok(unsafe { OwnedFd::from_raw_fd(fd) })
            }
        })?;
        self.frame.operation = Operation::EnablePublished;
        self.channel.send(&self.frame, Some(&proof))?;
        let (reply, fd) = self.channel.receive()?;
        if fd.is_some()
            || reply.operation != Operation::EnableComplete
            || reply.transaction != self.frame.transaction
        {
            return Err(error(libc::EIO));
        }
        Ok(())
    }
    pub fn abort(mut self) -> io::Result<()> {
        self.frame.operation = Operation::Abort;
        self.channel.send(&self.frame, None)?;
        let (reply, fd) = self.channel.receive()?;
        if fd.is_some() || reply.operation != Operation::Aborted {
            return Err(error(libc::EIO));
        }
        Ok(())
    }
}
