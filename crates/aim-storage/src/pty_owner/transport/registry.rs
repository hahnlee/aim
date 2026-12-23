//! The capabilities and descriptions a pty's owner tracks.

use super::*;

fn nonblocking_pipe() -> io::Result<(PrivateFd, PrivateFd)> {
    let pair = crate::private_fd::pipe()?;
    for fd in [&pair.0, &pair.1] {
        if unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK) } < 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(pair)
}

pub(super) struct Notification {
    pub(super) read: PrivateFd,
    pub(super) write: PrivateFd,
    armed: bool,
}

impl Notification {
    pub(super) fn new() -> io::Result<Self> {
        let (read, write) = nonblocking_pipe()?;
        Ok(Self {
            read,
            write,
            armed: false,
        })
    }
    pub(super) fn set(&mut self, armed: bool) -> io::Result<()> {
        if self.armed == armed {
            return Ok(());
        }
        if armed {
            if unsafe { libc::write(self.write.as_raw_fd(), b"H".as_ptr().cast(), 1) } != 1 {
                return Err(io::Error::last_os_error());
            }
        } else {
            let mut byte = 0u8;
            let count =
                unsafe { libc::read(self.read.as_raw_fd(), (&mut byte as *mut u8).cast(), 1) };
            if count != 1 {
                return Err(io::Error::last_os_error());
            }
        }
        self.armed = armed;
        Ok(())
    }
}

pub(super) struct Description {
    pub(super) status: crate::pty_owner::status::Status,
    pub(super) _endpoint: Endpoint,
    pub(super) flags: u64,
    pub(super) pair: Arc<Pair>,
    pub(super) notification: Option<Notification>,
    pub(super) _receive: Port,
    _notify: Port,
}

/// Backing destruction precedes capability release, including failed imports.
pub struct Capability {
    pub(super) status: crate::pty_owner::status::ReadOnly,
    pub(super) backing: PrivateFd,
    pub(super) notification: Option<PrivateFd>,
    pub(super) carrier: Option<PrivateFd>,
    pub(super) right: SendRight,
}

impl Capability {
    pub fn observe(&self) -> io::Result<Observation> {
        Ok(Observation {
            data: self.backing.try_clone()?,
            notification: self
                .notification
                .as_ref()
                .map(PrivateFd::try_clone)
                .transpose()?,
            status: self.status.try_clone()?,
        })
    }
    pub fn status(&self) -> &crate::pty_owner::status::ReadOnly {
        &self.status
    }
    pub fn descriptor(&self) -> BorrowedFd<'_> {
        self.backing.as_fd()
    }
    pub fn notification(&self) -> Option<BorrowedFd<'_>> {
        self.notification.as_ref().map(AsFd::as_fd)
    }
    pub fn carrier(&self) -> Option<BorrowedFd<'_>> {
        self.carrier.as_ref().map(AsFd::as_fd)
    }
    pub fn right(&self) -> &SendRight {
        &self.right
    }
    pub fn try_clone(&self) -> io::Result<Self> {
        Ok(Self {
            status: self.status.try_clone()?,
            backing: self.backing.try_clone()?,
            notification: self
                .notification
                .as_ref()
                .map(PrivateFd::try_clone)
                .transpose()?,
            carrier: self
                .carrier
                .as_ref()
                .map(PrivateFd::try_clone)
                .transpose()?,
            right: self.right.try_clone()?,
        })
    }
}

pub struct Observation {
    pub(super) data: PrivateFd,
    pub(super) notification: Option<PrivateFd>,
    pub status: crate::pty_owner::status::ReadOnly,
}

impl Observation {
    /// Restore weak resources from an authenticated kernel fork receipt.
    pub fn from_parts(
        data: PrivateFd,
        status: crate::pty_owner::status::ReadOnly,
        notification: PrivateFd,
    ) -> io::Result<Self> {
        if unsafe { libc::isatty(data.as_raw_fd()) } != 1 {
            return Err(error(libc::ENOTTY));
        }
        let mut stat: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstat(notification.as_raw_fd(), &mut stat) } < 0 {
            return Err(io::Error::last_os_error());
        }
        if stat.st_mode & libc::S_IFMT != libc::S_IFIFO {
            return Err(error(libc::EPROTO));
        }
        Ok(Self {
            data,
            status,
            notification: Some(notification),
        })
    }
    pub fn data(&self) -> BorrowedFd<'_> {
        self.data.as_fd()
    }
    pub fn notification(&self) -> Option<BorrowedFd<'_>> {
        self.notification.as_ref().map(AsFd::as_fd)
    }
    pub fn try_clone(&self) -> io::Result<Self> {
        Ok(Self {
            data: self.data.try_clone()?,
            notification: self
                .notification
                .as_ref()
                .map(PrivateFd::try_clone)
                .transpose()?,
            status: self.status.try_clone()?,
        })
    }
}

/// One port set receives every description's private no-senders notification.
pub(super) struct Carrier {
    pub(super) reader: PrivateFd,
    pub(super) right: SendRight,
    pub(super) tag: u64,
}

pub struct Registry {
    pub(super) ports: Port,
    pub(super) descriptions: HashMap<u32, Description>,
    pub(super) carriers: HashMap<crate::pipe_identity::Key, Carrier>,
    pub(super) bridge_port: Option<Port>,
    pub(super) bridge: Option<crate::pty_owner::carrier::Bridge>,
    next_carrier: u64,
}

impl Registry {
    pub fn new() -> io::Result<Self> {
        Ok(Self {
            ports: Port::allocate(3)?,
            descriptions: HashMap::new(),
            carriers: HashMap::new(),
            bridge_port: None,
            bridge: None,
            next_carrier: 1,
        })
    }
    pub fn grant(&mut self, pair: Arc<Pair>, side: Side) -> io::Result<Capability> {
        self.grant_flags(pair, side, 2)
    }
    pub(super) fn grant_flags(
        &mut self,
        pair: Arc<Pair>,
        side: Side,
        flags: u64,
    ) -> io::Result<Capability> {
        let endpoint = pair.acquire(side)?;
        let receive = Port::allocate(1)?;
        let notify = Port::allocate(1)?;
        if unsafe { mach_port_insert_right(task(), receive.name, receive.name, 20) } != 0 {
            return Err(error(libc::EIO));
        }
        let right = SendRight::adopt(receive.name)?;
        if unsafe { mach_port_move_member(task(), notify.name, self.ports.name) } != 0 {
            return Err(error(libc::EIO));
        }
        let mut previous = 0;
        if unsafe {
            mach_port_request_notification(
                task(),
                receive.name,
                70,
                1,
                notify.name,
                21,
                &mut previous,
            )
        } != 0
        {
            return Err(error(libc::EIO));
        }
        if previous != 0 {
            drop(SendRight::adopt(previous)?);
            return Err(error(libc::EPROTO));
        }
        let notification = Some(Notification::new()?);
        let status = crate::pty_owner::status::Status::new(&pair, receive.name, flags & !0x80000)?;
        let readonly = crate::pty_owner::status::ReadOnly::adopt(PrivateFd::allocate(|| {
            let fd = unsafe { libc::fcntl(status.read_fd().as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0) };
            if fd < 0 {
                Err(io::Error::last_os_error())
            } else {
                Ok(unsafe { OwnedFd::from_raw_fd(fd) })
            }
        })?)?;
        let capability = Capability {
            status: readonly,
            backing: crate::private_fd::PrivateFd::allocate(|| {
                let fd = unsafe {
                    libc::fcntl(endpoint.descriptor().as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0)
                };
                if fd < 0 {
                    Err(io::Error::last_os_error())
                } else {
                    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
                }
            })?,
            notification: notification
                .as_ref()
                .map(|notification| notification.read.try_clone())
                .transpose()?,
            carrier: None,
            right,
        };
        self.descriptions.insert(
            notify.name,
            Description {
                status,
                _endpoint: endpoint,
                flags: flags & !0x80000,
                pair: pair.clone(),
                notification,
                _receive: receive,
                _notify: notify,
            },
        );
        self.notify_pair(&pair)?;
        Ok(capability)
    }
    pub(super) fn notify_pair(&mut self, pair: &Arc<Pair>) -> io::Result<()> {
        for description in self
            .descriptions
            .values_mut()
            .filter(|description| Arc::ptr_eq(&description.pair, pair))
        {
            description.status.publish(
                pair.peer_closed(description._endpoint.side)?,
                false,
                description.flags,
            );
            if let Some(notification) = &mut description.notification {
                notification.set(pair.peer_closed(description._endpoint.side)?)?;
            }
        }
        Ok(())
    }
    pub fn receive_event(&mut self, timeout: Duration) -> io::Result<()> {
        let mut bytes = [0u64; 64];
        let result = unsafe {
            mach_msg(
                bytes.as_mut_ptr().cast(),
                2 | 0x100 | 0x400,
                0,
                512,
                self.ports.name,
                timeout.as_millis().min(u32::MAX as u128) as u32,
                0,
            )
        };
        if result == 0x10004003 {
            return Err(error(libc::ETIMEDOUT));
        }
        if result == 0x10004005 {
            return Err(error(libc::EINTR));
        }
        if result != 0 {
            return Err(error(libc::EIO));
        }
        let header = unsafe { &*bytes.as_ptr().cast::<Header>() };
        if header.id != 70 || header.bits & 0x80000000 != 0 || header.size != 36 {
            return Err(error(libc::EPROTO));
        }
        let description = self
            .descriptions
            .remove(&header.local)
            .ok_or_else(|| error(libc::EPROTO))?;
        let pair = description.pair.clone();
        description.status.publish(true, true, description.flags);
        drop(description);
        pair.refresh()?;
        self.notify_pair(&pair)
    }
    pub(super) fn carrier(&mut self, right: &SendRight) -> io::Result<PrivateFd> {
        self.description(right)?;
        self.ensure_bridge()?;
        let (reader, writer) = nonblocking_pipe()?;
        let key =
            crate::pipe_identity::key(writer.as_raw_fd())?.ok_or_else(|| error(libc::EPROTO))?;
        if crate::pipe_identity::info(reader.as_raw_fd())? != (key.1, key.0) {
            return Err(error(libc::EPROTO));
        }
        let tag = self.next_carrier;
        self.next_carrier = self
            .next_carrier
            .checked_add(1)
            .ok_or_else(|| error(libc::EOVERFLOW))?;
        let retained = right.try_clone()?;
        self.bridge
            .as_ref()
            .unwrap()
            .register(reader.as_raw_fd(), tag)?;
        self.carriers.insert(
            key,
            Carrier {
                reader,
                right: retained,
                tag,
            },
        );
        Ok(writer)
    }
    pub(super) fn ensure_bridge(&mut self) -> io::Result<()> {
        if self.bridge.is_none() {
            let receive = Port::allocate(1)?;
            if unsafe { mach_port_insert_right(task(), receive.name, receive.name, 20) } != 0
                || unsafe { mach_port_move_member(task(), receive.name, self.ports.name) } != 0
            {
                return Err(error(libc::EIO));
            }
            let sender = SendRight::adopt(receive.name)?;
            self.bridge = Some(crate::pty_owner::carrier::Bridge::new(sender)?);
            self.bridge_port = Some(receive);
        }
        Ok(())
    }
    pub(super) fn resolve_carrier(&self, right: &SendRight) -> io::Result<&SendRight> {
        if let Some(bridge) = &self.bridge {
            bridge.healthy()?;
        }
        let fd = PrivateFd::allocate(|| right.into_fd())?;
        let key = crate::pipe_identity::key(fd.as_raw_fd())?.ok_or_else(|| error(libc::EPERM))?;
        let carrier = self.carriers.get(&key).ok_or_else(|| error(libc::EPERM))?;
        if crate::pipe_identity::info(carrier.reader.as_raw_fd())? != (key.1, key.0) {
            return Err(error(libc::EPERM));
        }
        Ok(&carrier.right)
    }
    pub(super) fn bridge_event(&mut self, header: &Header, words: &[u64]) -> io::Result<bool> {
        if self
            .bridge_port
            .as_ref()
            .is_none_or(|port| port.name != header.local)
        {
            return Ok(false);
        }
        let (tag, fd, _eof) = crate::pty_owner::carrier::event(header.id, words)
            .ok_or_else(|| error(libc::EPROTO))?;
        let key = self
            .carriers
            .iter()
            .find(|(_, carrier)| carrier.tag == tag && carrier.reader.as_raw_fd() == fd)
            .map(|(key, _)| *key);
        let Some(key) = key else {
            return Ok(true);
        };
        let carrier = self.carriers.remove(&key).unwrap();
        // A carrier is an opaque capability proof. Readability without EOF, or
        // buffered data followed by EOF, invalidates that proof. Retire only
        // this carrier so unrelated PTYs remain available through the owner.
        drop(carrier);
        Ok(true)
    }
    pub fn count(&self) -> usize {
        self.descriptions.len()
    }
}

impl Drop for Registry {
    fn drop(&mut self) {
        if let Some(bridge) = &self.bridge {
            bridge.stopping();
        }
        self.bridge_port.take();
        if let Some(mut bridge) = self.bridge.take() {
            bridge.stop();
        }
    }
}

pub(super) const PROTOCOL: i32 = 0x50545932;

pub(super) const ALLOCATE: u32 = 1;

pub(super) const OPEN_SLAVE: u32 = 2;

pub(super) const READINESS: u32 = 3;

pub(super) const READ: u32 = 4;

pub(super) const WRITE: u32 = 5;

pub(super) const GET_FLAGS: u32 = 6;

pub(super) const SET_FLAGS: u32 = 7;

pub(super) const SHUTDOWN: u32 = 8;

pub(super) const EXPORT_CARRIER: u32 = 9;

pub(super) const IMPORT_CARRIER: u32 = 10;

pub(super) const CLASSIFY_CARRIER: u32 = 11;

pub(super) const GET_LOCK: u32 = 12;

pub(super) const SET_LOCK: u32 = 13;

pub(super) const CLAIM_TTY: u32 = 14;

pub(super) const GET_SESSION: u32 = 15;

pub(super) const SET_FOREGROUND: u32 = 16;

pub(super) const DETACH_TTY: u32 = 17;

pub(super) const OPEN_SLAVE_NODE: u32 = 18;

pub(super) const INHERIT_PROCESS: u32 = 19;

/// The guest's devpts index of an endpoint's pair.
pub(super) const PAIR_INDEX: u32 = 20;

/// The host slave of the pair with a devpts index.
pub(super) const SLAVE_OF_INDEX: u32 = 21;

/// The devpts index of the pair with a host slave.
pub(super) const INDEX_OF_SLAVE: u32 = 22;

/// The devpts indices in use, ascending.
pub(super) const LIST_INDICES: u32 = 23;

pub const CLASS: u32 = 7;

pub(super) const MAX_DATA: usize = 4096;

impl Registry {
    pub(super) fn description(&self, right: &SendRight) -> io::Result<&Description> {
        self.descriptions
            .values()
            .find(|description| description._receive.name == right.name())
            .ok_or_else(|| error(libc::EPERM))
    }
    pub(super) fn existing_reply(&self, right: &SendRight, request: &Message) -> io::Result<()> {
        let description = self.description(right)?;
        let backing = SendRight::from_fd(description._endpoint.descriptor())?;
        let status = SendRight::from_fd(description.status.read_fd())?;
        let notification = SendRight::from_fd(
            description
                .notification
                .as_ref()
                .ok_or_else(|| error(libc::EPROTO))?
                .read
                .as_fd(),
        )?;
        request
            .reply
            .as_ref()
            .ok_or_else(|| error(libc::EPROTO))?
            .send(
                &Frame {
                    op: request.frame.op,
                    serial: request.frame.serial,
                    flags: description.flags,
                    side: u32::from(description._endpoint.side == Side::Slave),
                    ..Default::default()
                },
                &[&backing, right, &status, &notification],
            )
    }
    pub(super) fn grant_reply(
        &mut self,
        pair: Arc<Pair>,
        side: Side,
        flags: u64,
        request: &Message,
    ) -> io::Result<()> {
        let capability = self.grant_flags(pair, side, flags)?;
        self.capability_reply(capability, side, flags, request)
    }
    pub(super) fn capability_reply(
        &self,
        capability: Capability,
        side: Side,
        flags: u64,
        request: &Message,
    ) -> io::Result<()> {
        let backing = SendRight::from_fd(capability.descriptor())?;
        let notification = capability
            .notification()
            .map(SendRight::from_fd)
            .transpose()?;
        let status = SendRight::from_fd(capability.status().descriptor())?;
        let mut ports = vec![&backing, capability.right(), &status];
        if let Some(notification) = &notification {
            ports.push(notification);
        }
        let frame = Frame {
            op: request.frame.op,
            flags,
            serial: request.frame.serial,
            side: if side == Side::Master { 0 } else { 1 },
            ..Default::default()
        };
        request
            .reply
            .as_ref()
            .ok_or_else(|| error(libc::EPROTO))?
            .send(&frame, &ports)
    }
}
