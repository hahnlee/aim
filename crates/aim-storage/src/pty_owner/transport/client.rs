//! The client's calls.

use super::registry::{
    ALLOCATE, CLAIM_TTY, CLASSIFY_CARRIER, DETACH_TTY, EXPORT_CARRIER, GET_FLAGS, GET_LOCK,
    GET_SESSION, IMPORT_CARRIER, INDEX_OF_SLAVE, INHERIT_PROCESS, LIST_INDICES, OPEN_SLAVE,
    OPEN_SLAVE_NODE, PAIR_INDEX, READ, READINESS, SET_FLAGS, SET_FOREGROUND, SET_LOCK, SHUTDOWN,
    SLAVE_OF_INDEX, WRITE,
};
use super::*;

struct Received([u64; 600]);

impl Drop for Received {
    fn drop(&mut self) {
        unsafe {
            mach_msg_destroy(self.0.as_mut_ptr().cast());
        }
    }
}

pub(super) fn decode(words: [u64; 600]) -> io::Result<Message> {
    let mut received = Received(words);
    let bytes =
        unsafe { std::slice::from_raw_parts_mut(received.0.as_mut_ptr().cast::<u8>(), 4800) };
    let size = get(bytes, 4) as usize;
    let count = get(bytes, 24) as usize;
    if get(bytes, 20) != PROTOCOL as u32
        || get(bytes, 0) & 0x80000000 == 0
        || count > 4
        || size > 4700
        || size < 28 + count * 12 + 40
    {
        return Err(error(libc::EPROTO));
    }
    let mut ports = Vec::new();
    for index in 0..count {
        let at = 28 + index * 12;
        if bytes[at + 11] != 0 || bytes[at + 10] != 17 {
            return Err(error(libc::EPROTO));
        }
        ports.push(SendRight::adopt(get(bytes, at))?);
        put(bytes, at, 0);
    }
    let start = 28 + count * 12;
    let length = get(bytes, start + 28) as usize;
    let payload_end = start + 40 + length;
    if length > MAX_DATA
        || size != payload_end.next_multiple_of(4)
        || get(bytes, start + 36) != 2
        || bytes[payload_end..size].iter().any(|byte| *byte != 0)
    {
        return Err(error(libc::EPROTO));
    }
    let trailer = size.next_multiple_of(4);
    let actor = authenticate_actor(get(bytes, trailer + 40) as i32, get(bytes, trailer + 48))?;
    let reply = get(bytes, 8);
    if reply != 0 && get(bytes, 0) & 0x1f != 18 {
        return Err(error(libc::EPROTO));
    }
    let result = Message {
        frame: Frame {
            op: get(bytes, start),
            flags: u64::from_le_bytes(bytes[start + 4..start + 12].try_into().unwrap()),
            serial: u64::from_le_bytes(bytes[start + 12..start + 20].try_into().unwrap()),
            status: get(bytes, start + 20) as i32,
            length: get(bytes, start + 24),
            side: get(bytes, start + 32),
            data: bytes[start + 40..payload_end].to_vec(),
        },
        ports,
        actor,
        reply: (reply != 0).then_some(Reply(std::cell::Cell::new(reply))),
    };
    put(bytes, 8, 0);
    Ok(result)
}

pub struct Client {
    pub(super) service: SendRight,
    pub(super) owner: ProcessIdentity,
    pub(super) next: std::sync::atomic::AtomicU64,
}

pub struct RemoteEndpoint {
    pub capability: Capability,
    pub side: Side,
    pub flags: u64,
}

impl RemoteEndpoint {
    pub fn try_clone(&self) -> io::Result<Self> {
        Ok(Self {
            capability: self.capability.try_clone()?,
            side: self.side,
            flags: self.flags,
        })
    }
}

impl Client {
    pub fn lookup(name: &str, owner: ProcessIdentity) -> io::Result<Self> {
        Ok(Self {
            service: crate::posix_control::Client::lookup(name)?.capability()?,
            owner,
            next: std::sync::atomic::AtomicU64::new(1),
        })
    }
    fn call(&self, mut frame: Frame, proof: Option<&SendRight>) -> io::Result<Message> {
        let serial = self.next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        frame.serial = serial;
        let reply = Port::allocate(1)?;
        let ports = proof.into_iter().collect::<Vec<_>>();
        send(self.service.name(), reply.name, false, &frame, &ports)?;
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let response = loop {
            let timeout = deadline.saturating_duration_since(std::time::Instant::now());
            if timeout.is_zero() {
                return Err(error(libc::ETIMEDOUT));
            }
            match receive(reply.name, timeout) {
                Ok(response) => break response,
                Err(error) if error.raw_os_error() == Some(libc::EINTR) => continue,
                Err(error) => return Err(error),
            }
        };
        if response.actor != self.owner
            || response.frame.serial != serial
            || response.frame.op != frame.op
        {
            return Err(error(libc::EPERM));
        }
        if response.frame.status != 0 {
            return Err(error(response.frame.status));
        }
        Ok(response)
    }
    fn import(&self, response: Message) -> io::Result<RemoteEndpoint> {
        let side = match response.frame.side {
            0 => Side::Master,
            1 => Side::Slave,
            _ => return Err(error(libc::EPROTO)),
        };
        if response.ports.len() != 4 {
            return Err(error(libc::EPROTO));
        }
        let mut ports = response.ports.into_iter();
        let backing = ports.next().unwrap();
        let right = ports.next().unwrap();
        let status = ports.next().unwrap();
        let notification = ports.next();
        let install = |right: SendRight| {
            PrivateFd::allocate(|| {
                let fd = right.into_fd()?;
                if unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(fd)
            })
        };
        let backing = install(backing)?;
        let status = crate::pty_owner::status::ReadOnly::adopt(install(status)?)?;
        let notification = notification.map(install).transpose()?;
        Ok(RemoteEndpoint {
            capability: Capability {
                carrier: None,
                status,
                backing,
                notification,
                right,
            },
            side,
            flags: response.frame.flags,
        })
    }
    pub fn allocate(&self, flags: u64) -> io::Result<RemoteEndpoint> {
        self.with_carrier(self.import(self.call(
            Frame {
                op: ALLOCATE,
                flags,
                ..Default::default()
            },
            None,
        )?)?)
    }
    pub fn open_slave(&self, master: &RemoteEndpoint, flags: u64) -> io::Result<RemoteEndpoint> {
        self.slave_from_right(master.capability.right(), flags)
    }
    /// The slave of the guest's devpts index `index` (`/dev/pts/<index>`).
    pub fn open_slave_index(&self, index: u32, flags: u64) -> io::Result<RemoteEndpoint> {
        self.with_carrier(self.import(self.call(
            Frame {
                op: OPEN_SLAVE_NODE,
                data: index.to_le_bytes().to_vec(),
                flags,
                ..Default::default()
            },
            None,
        )?)?)
    }
    /// The devpts index of an endpoint's pair.
    pub fn index(&self, endpoint: &RemoteEndpoint) -> io::Result<u32> {
        self.call(
            Frame {
                op: PAIR_INDEX,
                ..Default::default()
            },
            Some(endpoint.capability.right()),
        )
        .map(|reply| reply.frame.flags as u32)
    }
    /// The host slave of devpts index `index`; ENOENT when no pair has it.
    pub fn slave_of_index(&self, index: u32) -> io::Result<Vec<u8>> {
        self.call(
            Frame {
                op: SLAVE_OF_INDEX,
                data: index.to_le_bytes().to_vec(),
                ..Default::default()
            },
            None,
        )
        .map(|reply| reply.frame.data)
    }
    /// The devpts index of host slave `path`; ENOENT when it is no pair's.
    pub fn index_of_slave(&self, path: &[u8]) -> io::Result<u32> {
        self.call(
            Frame {
                op: INDEX_OF_SLAVE,
                data: path.to_vec(),
                ..Default::default()
            },
            None,
        )
        .map(|reply| reply.frame.flags as u32)
    }
    /// The devpts indices in use, ascending.
    pub fn indices(&self) -> io::Result<Vec<u32>> {
        let reply = self.call(
            Frame {
                op: LIST_INDICES,
                ..Default::default()
            },
            None,
        )?;
        if reply.frame.data.len() % 4 != 0 {
            return Err(error(libc::EPROTO));
        }
        Ok(reply
            .frame
            .data
            .chunks_exact(4)
            .map(|c| u32::from_le_bytes(c.try_into().unwrap()))
            .collect())
    }
    pub fn slave_from_right(&self, master: &SendRight, flags: u64) -> io::Result<RemoteEndpoint> {
        self.with_carrier(self.import(self.call(
            Frame {
                op: OPEN_SLAVE,
                flags,
                ..Default::default()
            },
            Some(master),
        )?)?)
    }
    fn with_carrier(&self, mut endpoint: RemoteEndpoint) -> io::Result<RemoteEndpoint> {
        endpoint.capability.carrier = Some(self.export_carrier(&endpoint)?);
        Ok(endpoint)
    }
    pub fn export_carrier(&self, endpoint: &RemoteEndpoint) -> io::Result<PrivateFd> {
        let mut response = self.call(
            Frame {
                op: EXPORT_CARRIER,
                ..Default::default()
            },
            Some(endpoint.capability.right()),
        )?;
        if response.ports.len() != 1 {
            return Err(error(libc::EPROTO));
        }
        let port = response.ports.pop().unwrap();
        PrivateFd::allocate(|| port.into_fd())
    }
    pub fn import_carrier(&self, carrier: PrivateFd) -> io::Result<RemoteEndpoint> {
        let proof = SendRight::from_fd(carrier.as_fd())?;
        let mut endpoint = self.import(self.call(
            Frame {
                op: IMPORT_CARRIER,
                ..Default::default()
            },
            Some(&proof),
        )?)?;
        endpoint.capability.carrier = Some(carrier);
        Ok(endpoint)
    }
    pub fn classify(&self, fd: BorrowedFd<'_>) -> io::Result<u32> {
        let proof = SendRight::from_fd(fd)?;
        Ok(self
            .call(
                Frame {
                    op: CLASSIFY_CARRIER,
                    ..Default::default()
                },
                Some(&proof),
            )?
            .frame
            .flags as u32)
    }
    pub fn readiness(&self, endpoint: &RemoteEndpoint) -> io::Result<Readiness> {
        let response = self.call(
            Frame {
                op: READINESS,
                ..Default::default()
            },
            Some(endpoint.capability.right()),
        )?;
        Ok(Readiness {
            readable: response.frame.flags & 1 != 0,
            hangup: response.frame.flags & 2 != 0,
        })
    }
    pub fn read(&self, endpoint: &RemoteEndpoint, bytes: &mut [u8]) -> io::Result<usize> {
        let response = self.call(
            Frame {
                op: READ,
                length: bytes.len().min(MAX_DATA) as u32,
                ..Default::default()
            },
            Some(endpoint.capability.right()),
        )?;
        if response.frame.data.len() > bytes.len() {
            return Err(error(libc::EPROTO));
        }
        bytes[..response.frame.data.len()].copy_from_slice(&response.frame.data);
        Ok(response.frame.data.len())
    }
    pub fn write(&self, endpoint: &RemoteEndpoint, bytes: &[u8]) -> io::Result<usize> {
        let response = self.call(
            Frame {
                op: WRITE,
                data: bytes[..bytes.len().min(MAX_DATA)].to_vec(),
                ..Default::default()
            },
            Some(endpoint.capability.right()),
        )?;
        Ok(response.frame.length as usize)
    }
    pub fn shutdown(&self) -> io::Result<()> {
        self.call(
            Frame {
                op: SHUTDOWN,
                ..Default::default()
            },
            None,
        )
        .map(|_| ())
    }
    pub fn flags(&self, endpoint: &RemoteEndpoint) -> io::Result<u64> {
        Ok(self
            .call(
                Frame {
                    op: GET_FLAGS,
                    ..Default::default()
                },
                Some(endpoint.capability.right()),
            )?
            .frame
            .flags)
    }
    pub fn set_flags(&self, endpoint: &RemoteEndpoint, flags: u64) -> io::Result<()> {
        self.call(
            Frame {
                op: SET_FLAGS,
                flags,
                ..Default::default()
            },
            Some(endpoint.capability.right()),
        )
        .map(|_| ())
    }
    pub fn slave_lock(&self, endpoint: &RemoteEndpoint, set: Option<bool>) -> io::Result<bool> {
        self.call(
            Frame {
                op: if set.is_some() { SET_LOCK } else { GET_LOCK },
                flags: u64::from(set.unwrap_or(false)),
                ..Default::default()
            },
            Some(endpoint.capability.right()),
        )
        .map(|reply| reply.frame.flags != 0)
    }
    pub fn claim_tty(&self, endpoint: &RemoteEndpoint, force: bool) -> io::Result<()> {
        self.call(
            Frame {
                op: CLAIM_TTY,
                flags: u64::from(force),
                ..Default::default()
            },
            Some(endpoint.capability.right()),
        )
        .map(|_| ())
    }
    pub fn tty_session(&self, endpoint: &RemoteEndpoint) -> io::Result<(i32, i32)> {
        self.call(
            Frame {
                op: GET_SESSION,
                ..Default::default()
            },
            Some(endpoint.capability.right()),
        )
        .map(|reply| {
            (
                reply.frame.flags as u32 as i32,
                (reply.frame.flags >> 32) as u32 as i32,
            )
        })
    }
    pub fn set_foreground(&self, endpoint: &RemoteEndpoint, pgrp: i32) -> io::Result<()> {
        self.call(
            Frame {
                op: SET_FOREGROUND,
                flags: pgrp as u32 as u64,
                ..Default::default()
            },
            Some(endpoint.capability.right()),
        )
        .map(|_| ())
    }
    pub fn detach_tty(&self, endpoint: &RemoteEndpoint) -> io::Result<()> {
        self.call(
            Frame {
                op: DETACH_TTY,
                ..Default::default()
            },
            Some(endpoint.capability.right()),
        )
        .map(|_| ())
    }
    pub fn inherit_child(&self, child: ProcessIdentity) -> io::Result<()> {
        let mut data = child.host_pid.to_le_bytes().to_vec();
        data.extend(child.start_seconds.to_le_bytes());
        data.extend(child.start_microseconds.to_le_bytes());
        self.call(
            Frame {
                op: INHERIT_PROCESS,
                data,
                ..Default::default()
            },
            None,
        )
        .map(|_| ())
    }
}
