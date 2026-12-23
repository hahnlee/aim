//! Authenticated native fs-verity control frames (#226). No guest fd is exposed.
use crate::{private_fd::PrivateFd, process_namespace::ProcessIdentity};
use std::{
    io::{self, Read, Write},
    os::fd::{AsRawFd, FromRawFd, OwnedFd},
    os::unix::net::UnixStream,
    time::Duration,
};
mod leases;

mod channel;
mod coordinator;
mod fork;
mod running;

use channel::error;
pub use channel::{Channel, Frame, authenticate};
use coordinator::Coordinator;
pub use coordinator::{Admission, Reservation};
pub use fork::ForkLease;
#[cfg(test)]
use running::EndpointDirectory;
pub use running::{OwnerConfig, RunningServer};

const MAGIC: &[u8; 8] = b"AIMVCTL1";
const SIZE: usize = 80;
const IDENTITY_BATCH: usize = 128;
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum Operation {
    Register = 1,
    MapBegin = 2,
    MapLive = 3,
    Unmap = 4,
    Prepare = 5,
    Prepared = 6,
    Abort = 7,
    Aborted = 8,
    Commit = 9,
    Committed = 10,
    Error = 11,
    MapAbort = 12,
    ForkHandoff = 13,
    EnableBegin = 14,
    EnablePrepared = 15,
    EnablePublished = 16,
    EnableComplete = 17,
    ForkBegin = 18,
    ForkIdentity = 19,
    UnmapBegin = 20,
    UnmapIdentity = 21,
    Writer = 22,
    Denial = 23,
    Exclusive = 24,
    AdoptWriter = 25,
}

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Condvar, Mutex};

/// Native listener authenticates the endpoint before accepting a registration.
pub struct Server {
    leases: Mutex<leases::Registry>,
    store: Mutex<Option<Arc<crate::fsverity::Store>>>,
    admission_listener: std::os::unix::net::UnixListener,
    listener: std::os::unix::net::UnixListener,
    pub coordinator: Arc<Coordinator>,
    channels: Mutex<BTreeMap<u64, Arc<Mutex<Channel>>>>,
    timeout: Duration,
    active_admissions: std::sync::atomic::AtomicUsize,
}
impl Server {
    pub fn bind(path: &std::path::Path, timeout: Duration) -> io::Result<Self> {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let parent = path.parent().ok_or_else(|| error(libc::EINVAL))?;
        std::fs::create_dir_all(parent)?;
        let metadata = std::fs::symlink_metadata(parent)?;
        if !metadata.is_dir() || metadata.uid() != unsafe { libc::geteuid() } {
            return Err(error(libc::EPERM));
        }
        std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700))?;
        let listener = std::os::unix::net::UnixListener::bind(path)?;
        let admission_path = path.with_extension("admission");
        let admission_listener = std::os::unix::net::UnixListener::bind(&admission_path)?;
        std::fs::set_permissions(&admission_path, std::fs::Permissions::from_mode(0o600))?;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
        Ok(Self {
            leases: Mutex::new(leases::Registry::new()?),
            store: Mutex::new(None),
            admission_listener,
            listener,
            coordinator: Arc::new(Coordinator::default()),
            channels: Mutex::new(BTreeMap::new()),
            timeout,
            active_admissions: std::sync::atomic::AtomicUsize::new(0),
        })
    }
    pub fn accept(&self) -> io::Result<(u64, ProcessIdentity)> {
        let (stream, _) = self.listener.accept()?;
        let channel = Channel::new(stream, None, self.timeout)?;
        let process = channel.peer;
        let member = self.coordinator.register(process)?;
        let mut channel = channel;
        channel.send(
            &Frame {
                operation: Operation::Register,
                transaction: member,
                identity: [0; 36],
                generation: 0,
                error: 0,
            },
            None,
        )?;
        self.channels
            .lock()
            .unwrap()
            .insert(member, Arc::new(Mutex::new(channel)));
        Ok((member, process))
    }
    pub fn prepare(&self, identity: [u8; 36], proof: &PrivateFd) -> io::Result<Transition> {
        let mut reservation = self.coordinator.reserve(identity)?;
        let channels = self.channels.lock().unwrap();
        let mut participants = Vec::new();
        for (&member, &process) in &reservation.peers {
            let channel = channels
                .get(&member)
                .ok_or_else(|| error(libc::ENOTCONN))?
                .clone();
            participants.push((member, process, channel));
        }
        drop(channels);
        for (member, process, channel) in &participants {
            reservation.prepared.insert(*member);
            let result = (|| {
                let mut peer = channel.lock().unwrap();
                peer.send(
                    &Frame {
                        operation: Operation::Prepare,
                        transaction: reservation.transaction,
                        identity,
                        generation: 0,
                        error: 0,
                    },
                    Some(proof),
                )?;
                let (ack, fd) = peer.receive()?;
                if fd.is_some()
                    || ack.operation != Operation::Prepared
                    || ack.transaction != reservation.transaction
                    || ack.identity != identity
                {
                    return Err(error(if ack.error != 0 {
                        ack.error
                    } else {
                        libc::EPROTO
                    }));
                }
                reservation.prepared(*member, *process)
            })();
            if let Err(failure) = result {
                let transition = Transition {
                    reservation: Some(reservation),
                    participants,
                };
                if let Err(abort) = transition.abort() {
                    return Err(abort);
                }
                return Err(failure);
            }
        }
        Ok(Transition {
            reservation: Some(reservation),
            participants,
        })
    }
}
pub struct Transition {
    reservation: Option<Reservation>,
    participants: Vec<(u64, ProcessIdentity, Arc<Mutex<Channel>>)>,
}
impl Transition {
    pub fn ready(&self) -> bool {
        self.reservation.as_ref().is_some_and(Reservation::ready)
    }
    pub fn published(&mut self) -> io::Result<()> {
        self.reservation
            .as_mut()
            .ok_or_else(|| error(libc::EINVAL))?
            .published()
    }
    fn finish(mut self, operation: Operation) -> io::Result<()> {
        let reservation = self
            .reservation
            .as_ref()
            .ok_or_else(|| error(libc::EINVAL))?;
        let mut acknowledged = BTreeSet::new();
        let mut failure = None;
        for (member, process, channel) in &self.participants {
            if !reservation.prepared.contains(member) {
                continue;
            }
            if !process.is_live() {
                acknowledged.insert(*member);
                continue;
            }
            let result = (|| {
                let mut peer = channel.lock().unwrap();
                peer.send(
                    &Frame {
                        operation,
                        transaction: reservation.transaction,
                        identity: reservation.identity,
                        generation: 0,
                        error: 0,
                    },
                    None,
                )?;
                let (ack, proof) = peer.receive()?;
                let expected = if operation == Operation::Commit {
                    Operation::Committed
                } else {
                    Operation::Aborted
                };
                if proof.is_some()
                    || ack.operation != expected
                    || ack.transaction != reservation.transaction
                    || ack.identity != reservation.identity
                {
                    return Err(error(if ack.error != 0 {
                        ack.error
                    } else {
                        libc::EPROTO
                    }));
                }
                Ok(())
            })();
            match result {
                Ok(()) => {
                    acknowledged.insert(*member);
                }
                Err(error) => {
                    failure = Some(error);
                }
            }
        }
        if let Some(error) = failure {
            return Err(error);
        }
        self.reservation.take().unwrap().finish(&acknowledged)
    }
    pub fn commit(self) -> io::Result<()> {
        if !self.reservation.as_ref().is_some_and(|r| r.durable) {
            return Err(error(libc::EINVAL));
        }
        self.finish(Operation::Commit)
    }
    pub fn abort(self) -> io::Result<()> {
        if self.reservation.as_ref().is_some_and(|r| r.durable) {
            return Err(error(libc::EPERM));
        }
        self.finish(Operation::Abort)
    }
}
/// A process connects using an explicit native instance endpoint and expected
/// init incarnation. Its dedicated worker consumes this authenticated channel.
pub fn connect(
    path: &std::path::Path,
    init: ProcessIdentity,
    timeout: Duration,
) -> io::Result<Channel> {
    use std::os::unix::fs::MetadataExt;
    let parent = path.parent().ok_or_else(|| error(libc::EINVAL))?;
    let directory = std::fs::symlink_metadata(parent)?;
    if !directory.is_dir()
        || directory.mode() & 0o777 != 0o700
        || directory.uid() != unsafe { libc::geteuid() }
    {
        return Err(error(libc::EPERM));
    }
    let socket = std::fs::symlink_metadata(path)?;
    if socket.mode() & 0o777 != 0o600 || socket.uid() != unsafe { libc::geteuid() } {
        return Err(error(libc::EPERM));
    }
    {
        use std::os::unix::ffi::OsStrExt;
        let bytes = path.as_os_str().as_bytes();
        let mut address: libc::sockaddr_un = unsafe { std::mem::zeroed() };
        if bytes.len() >= address.sun_path.len() {
            return Err(error(libc::ENAMETOOLONG));
        }
        address.sun_family = libc::AF_UNIX as _;
        address.sun_len = std::mem::size_of::<libc::sockaddr_un>() as _;
        for (slot, byte) in address.sun_path.iter_mut().zip(bytes) {
            *slot = *byte as _;
        }
        let descriptor = PrivateFd::allocate(|| {
            let fd = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM, 0) };
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            let owned = unsafe { OwnedFd::from_raw_fd(fd) };
            if unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
                return Err(io::Error::last_os_error());
            }
            if unsafe { libc::fcntl(fd, libc::F_SETFL, libc::O_NONBLOCK) } < 0 {
                return Err(io::Error::last_os_error());
            }
            if unsafe {
                libc::connect(
                    fd,
                    (&address as *const libc::sockaddr_un).cast(),
                    std::mem::size_of_val(&address) as _,
                )
            } < 0
            {
                let failure = io::Error::last_os_error();
                if !matches!(
                    failure.raw_os_error(),
                    Some(libc::EINPROGRESS) | Some(libc::EAGAIN)
                ) {
                    return Err(failure);
                }
            }
            Ok(owned)
        })?;
        let mut poll = libc::pollfd {
            fd: descriptor.as_raw_fd(),
            events: libc::POLLOUT,
            revents: 0,
        };
        let result = unsafe {
            libc::poll(
                &mut poll,
                1,
                timeout.as_millis().min(i32::MAX as u128) as i32,
            )
        };
        if result == 0 {
            return Err(error(libc::ETIMEDOUT));
        }
        if result < 0 {
            return Err(io::Error::last_os_error());
        }
        let mut status = 0i32;
        let mut length = std::mem::size_of::<i32>() as libc::socklen_t;
        if unsafe {
            libc::getsockopt(
                descriptor.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_ERROR,
                (&mut status as *mut i32).cast(),
                &mut length,
            )
        } < 0
        {
            return Err(io::Error::last_os_error());
        }
        if status != 0 {
            return Err(error(status));
        }
        if unsafe { libc::fcntl(descriptor.as_raw_fd(), libc::F_SETFL, 0) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Channel::from_private(descriptor, Some(init), timeout)
    }
}
impl Server {
    pub fn serve_admissions(self: Arc<Self>) -> io::Result<()> {
        for stream in self.admission_listener.incoming() {
            let stream = stream?;
            if self
                .active_admissions
                .fetch_add(1, std::sync::atomic::Ordering::AcqRel)
                >= 256
            {
                self.active_admissions
                    .fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
                drop(stream);
                continue;
            }
            let owner = self.clone();
            std::thread::Builder::new()
                .name("verity-admission".into())
                .spawn(move || {
                    match Channel::new(stream, None, owner.timeout)
                        .and_then(|channel| owner.admission_request(channel))
                    {
                        Ok(()) => {}
                        Err(failure) => eprintln!("verity admission failed: {failure}"),
                    }
                    owner
                        .active_admissions
                        .fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
                })?;
        }
        Ok(())
    }
    pub fn accept_admission(&self) -> io::Result<()> {
        let (stream, _) = self.admission_listener.accept()?;
        self.admission_request(Channel::new(stream, None, self.timeout)?)
    }
    pub fn admission_request(&self, mut channel: Channel) -> io::Result<()> {
        let (frame, proof) = channel.receive()?;
        if matches!(
            frame.operation,
            Operation::Writer | Operation::Denial | Operation::Exclusive | Operation::AdoptWriter
        ) {
            return self.lease_request(channel, frame, proof);
        }
        if proof.is_some() {
            return Err(error(libc::EPROTO));
        }
        {
            let state = self.coordinator.state.lock().unwrap();
            if state.processes.get(&frame.transaction) != Some(&channel.peer) {
                return Err(error(libc::EPERM));
            }
        }
        if frame.operation == Operation::ForkBegin {
            return self.fork_request(channel, frame);
        }
        if frame.operation == Operation::UnmapBegin {
            return self.unmap_request(channel, frame);
        }
        if frame.operation == Operation::Unmap {
            self.coordinator.unmap(frame.transaction, frame.identity)?;
            return channel.send(&frame, None);
        }
        if frame.operation != Operation::MapBegin {
            return Err(error(libc::EPROTO));
        }
        let guard = match self
            .coordinator
            .admission(frame.transaction, frame.identity)
        {
            Ok(guard) => guard,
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
        let generation = self.coordinator.state.lock().unwrap().inodes[&frame.identity].generation;
        channel.send(
            &Frame {
                generation,
                ..frame
            },
            None,
        )?;
        let (done, proof) = channel.receive()?;
        if proof.is_some()
            || done.transaction != frame.transaction
            || done.identity != frame.identity
        {
            return Err(error(libc::EPROTO));
        }
        match done.operation {
            Operation::MapLive => guard.published()?,
            Operation::MapAbort => drop(guard),
            Operation::ForkHandoff => {
                let state = self.coordinator.state.lock().unwrap();
                let process = state
                    .processes
                    .get(&done.generation)
                    .ok_or_else(|| error(libc::ESRCH))?;
                let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
                let size = std::mem::size_of_val(&info) as i32;
                if unsafe {
                    libc::proc_pidinfo(
                        process.host_pid,
                        libc::PROC_PIDTBSDINFO,
                        1,
                        (&mut info as *mut libc::proc_bsdinfo).cast(),
                        size,
                    )
                } != size
                    || info.pbi_ppid as i32 != channel.peer.host_pid
                    || !process.is_live()
                    || !state.inodes[&frame.identity]
                        .members
                        .contains_key(&done.generation)
                {
                    return Err(error(libc::EPERM));
                }
                drop(state);
                drop(guard);
            }
            _ => return Err(error(libc::EPROTO)),
        }
        channel.send(&done, None)
    }
}
pub struct Client {
    path: std::path::PathBuf,
    init: ProcessIdentity,
    pub member: u64,
    timeout: Duration,
}
pub struct RemoteAdmission {
    channel: Channel,
    frame: Frame,
}
impl RemoteAdmission {
    pub fn generation(&self) -> u64 {
        self.frame.generation
    }
}
impl RemoteAdmission {
    pub fn handoff(mut self, child_member: u64) -> io::Result<()> {
        self.frame.operation = Operation::ForkHandoff;
        self.frame.generation = child_member;
        self.channel.send(&self.frame, None)?;
        let (reply, proof) = self.channel.receive()?;
        if proof.is_some() || reply != self.frame {
            return Err(error(libc::EPROTO));
        }
        Ok(())
    }
    pub fn published(mut self) -> io::Result<()> {
        self.frame.operation = Operation::MapLive;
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
impl Client {
    pub fn attach(
        path: &std::path::Path,
        init: ProcessIdentity,
        timeout: Duration,
    ) -> io::Result<(Self, Channel)> {
        let mut channel = connect(path, init, timeout)?;
        let (frame, proof) = channel.receive()?;
        if frame.operation != Operation::Register || proof.is_some() || frame.transaction == 0 {
            return Err(error(libc::EPROTO));
        }
        Ok((
            Self {
                path: path.with_extension("admission"),
                init,
                member: frame.transaction,
                timeout,
            },
            channel,
        ))
    }
    pub fn admission(&self, identity: [u8; 36]) -> io::Result<RemoteAdmission> {
        let mut channel = connect(&self.path, self.init, self.timeout)?;
        let frame = Frame {
            operation: Operation::MapBegin,
            identity,
            transaction: self.member,
            generation: 0,
            error: 0,
        };
        channel.send(&frame, None)?;
        let (reply, proof) = channel.receive()?;
        if reply.operation == Operation::Error {
            return Err(error(reply.error));
        }
        if proof.is_some()
            || reply.operation != frame.operation
            || reply.transaction != frame.transaction
            || reply.identity != frame.identity
        {
            return Err(error(libc::EPROTO));
        }
        Ok(RemoteAdmission {
            channel,
            frame: reply,
        })
    }
    pub fn unmap(&self, identity: [u8; 36]) -> io::Result<()> {
        let mut channel = connect(&self.path, self.init, self.timeout)?;
        let frame = Frame {
            operation: Operation::Unmap,
            identity,
            transaction: self.member,
            generation: 0,
            error: 0,
        };
        channel.send(&frame, None)?;
        let (reply, proof) = channel.receive()?;
        if proof.is_some() || reply != frame {
            return Err(error(libc::EPROTO));
        }
        Ok(())
    }
    pub fn unmap_many(&self, identities: impl IntoIterator<Item = [u8; 36]>) -> io::Result<()> {
        let identities = identities.into_iter().collect::<BTreeSet<_>>();
        if identities.is_empty() {
            return Ok(());
        }
        if identities.len() > 65536 {
            return Err(error(libc::E2BIG));
        }
        let mut channel = connect(&self.path, self.init, self.timeout)?;
        let frame = Frame {
            operation: Operation::UnmapBegin,
            transaction: self.member,
            identity: [0; 36],
            generation: identities.len() as u64,
            error: 0,
        };
        channel.send_identities(&frame, Operation::UnmapIdentity, identities)?;
        let (reply, proof) = channel.receive()?;
        if reply.operation == Operation::Error {
            return Err(error(reply.error));
        }
        if proof.is_some() || reply != frame {
            return Err(error(libc::EPROTO));
        }
        Ok(())
    }
}
#[cfg(test)]
mod tests;
