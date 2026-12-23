use super::*;
mod metadata;
use std::{
    collections::{BTreeMap, VecDeque},
    sync::{Arc, Condvar, Mutex, mpsc},
};

mod requests;
mod retire;

pub use requests::serve;
#[cfg(test)]
use retire::{Retiring, retire};

const ENOTCONN: i32 = 107;
const EPROTO: i32 = 71;
struct Pending {
    reply: mpsc::Sender<Result<Vec<u8>, Errno>>,
    delivered: bool,
    packet: Vec<u8>,
    epoch: u64,
}
struct Device {
    signal: Arc<UnixStream>,
    notified: bool,
    ready: bool,
    redirect: Option<(SessionKey, u64, Arc<UnixStream>)>,
}
struct Description {
    node: u64,
    generation: u64,
    fh: u64,
    flags: Mutex<u32>,
    directory: bool,
    uid: u32,
    gid: u32,
    pid: u32,
    relative: String,
    guest: String,
    open_flags: u32,
    policy: MountPolicy,
    owner: std::sync::Weak<Owner>,
    offset: Mutex<u64>,
}
struct State {
    metadata: metadata::Cache,
    mounted: bool,
    initialized: Option<Result<(), Errno>>,
    init_reply: Option<Vec<u8>>,
    max_write: u32,
    aborted: bool,
    next: u64,
    queue: VecDeque<Vec<u8>>,
    pending: BTreeMap<u64, Pending>,
    devices: BTreeMap<u64, Device>,
    files: BTreeMap<u64, Arc<Description>>,
    notifications: VecDeque<(i32, Vec<u8>)>,
    inode_locks: BTreeMap<u64, Arc<Mutex<()>>>,
    retiring: BTreeMap<(u64, u64), usize>,
    seen: bool,
}
struct Owner {
    key: SessionKey,
    state: Mutex<State>,
    ready: Condvar,
}
fn u32_at(bytes: &[u8], offset: usize) -> Result<u32, Errno> {
    Ok(u32::from_le_bytes(
        bytes
            .get(offset..offset + 4)
            .ok_or(EINVAL)?
            .try_into()
            .unwrap(),
    ))
}
fn u64_at(bytes: &[u8], offset: usize) -> Result<u64, Errno> {
    Ok(u64::from_le_bytes(
        bytes
            .get(offset..offset + 8)
            .ok_or(EINVAL)?
            .try_into()
            .unwrap(),
    ))
}
fn request_packet(
    op: u32,
    node: u64,
    unique: u64,
    payload: &[u8],
    uid: u32,
    gid: u32,
    pid: u32,
) -> Vec<u8> {
    let mut data = Vec::new();
    data.extend(((HEADER_SIZE + payload.len()) as u32).to_le_bytes());
    data.extend(op.to_le_bytes());
    data.extend(unique.to_le_bytes());
    data.extend(node.to_le_bytes());
    data.extend(uid.to_le_bytes());
    data.extend(gid.to_le_bytes());
    data.extend(pid.to_le_bytes());
    data.extend(0u32.to_le_bytes());
    data.extend(payload);
    data
}
impl Owner {
    /// Readiness is level-triggered, not one byte per request. Coalesce each
    /// device's wakeup and never send while holding the connection state lock.
    fn signal(&self) {
        let signals = {
            let mut state = self.state.lock().unwrap();
            state
                .devices
                .values_mut()
                .filter_map(|device| {
                    if !device.ready || device.notified {
                        return None;
                    }
                    device.notified = true;
                    Some(device.signal.clone())
                })
                .collect::<Vec<_>>()
        };
        for signal in signals {
            if signal_marker(&signal).is_err() {
                let mut state = self.state.lock().unwrap();
                for device in state.devices.values_mut() {
                    if Arc::ptr_eq(&device.signal, &signal) {
                        device.notified = false;
                    }
                }
            }
        }
    }
    fn abort(&self) {
        let mut state = self.state.lock().unwrap();
        state.aborted = true;
        state.queue.clear();
        for (_, pending) in std::mem::take(&mut state.pending) {
            let _ = pending.reply.send(Err(ENOTCONN));
        }
        drop(state);
        self.ready.notify_all();
        self.signal();
    }
    fn enqueue(
        &self,
        op: u32,
        node: u64,
        payload: &[u8],
        uid: u32,
        gid: u32,
        pid: u32,
        no_reply: bool,
    ) -> Result<(u64, Option<mpsc::Receiver<Result<Vec<u8>, Errno>>>), Errno> {
        let mut state = self.state.lock().unwrap();
        if state.aborted {
            return Err(ENOTCONN);
        }
        if !state.mounted {
            return Err(ENODEV);
        }
        let unique = state.next;
        state.next = state.next.checked_add(1).ok_or(EIO)?;
        let packet = request_packet(op, node, unique, payload, uid, gid, pid);
        let channel = if no_reply {
            None
        } else {
            let (send, receive) = mpsc::channel();
            let epoch = state.metadata.epoch;
            state.pending.insert(
                unique,
                Pending {
                    reply: send,
                    delivered: false,
                    packet: packet.clone(),
                    epoch,
                },
            );
            Some(receive)
        };
        state.queue.push_back(packet);
        drop(state);
        self.ready.notify_all();
        self.signal();
        Ok((unique, channel))
    }
    fn mount(self: &Arc<Self>) -> Result<(), Errno> {
        {
            let mut state = self.state.lock().unwrap();
            if state.aborted {
                return Err(ENOTCONN);
            }
            if state.mounted {
                return Ok(());
            }
            state.mounted = true;
        }
        let mut init = Vec::new();
        init.extend(7u32.to_le_bytes());
        init.extend(39u32.to_le_bytes());
        init.extend((128 * 1024u32).to_le_bytes());
        init.extend((1u32 | 32).to_le_bytes());
        let (_, receive) = self.enqueue(
            INIT,
            0,
            &init,
            0,
            0,
            unsafe { libc::getpid() } as u32,
            false,
        )?;
        let owner = self.clone();
        std::thread::spawn(move || {
            let result = receive
                .unwrap()
                .recv()
                .unwrap_or(Err(ENOTCONN))
                .and_then(|body| {
                    if body.len() < 24
                        || u32_at(&body, 0)? != 7
                        || u32_at(&body, 4)? < 6
                        || u32_at(&body, 20)? == 0
                    {
                        return Err(EPROTO);
                    }
                    Ok(body)
                });
            let mut state = owner.state.lock().unwrap();
            match result {
                Ok(body) => {
                    state.max_write = u32_at(&body, 20)
                        .unwrap()
                        .min((MAX_MESSAGE - HEADER_SIZE - 40) as u32);
                    state.init_reply = Some(body);
                    state.initialized = Some(Ok(()));
                }
                Err(error) => state.initialized = Some(Err(error)),
            };
            owner.ready.notify_all();
        });
        Ok(())
    }
    fn submit(&self, body: &[u8], no_reply: bool, peer: Option<RawFd>) -> Result<Vec<u8>, Errno> {
        if body.len() < 24 {
            return Err(EINVAL);
        }
        let op = u32_at(body, 0)?;
        let node = u64_at(body, 4)?;
        let uid = u32_at(body, 12)?;
        let gid = u32_at(body, 16)?;
        let pid = u32_at(body, 20)?;
        if body.len() + HEADER_SIZE > MAX_MESSAGE {
            return Err(EINVAL);
        }
        if no_reply && !matches!(op, FORGET | BATCH_FORGET) {
            return Err(EINVAL);
        }
        if op != INIT {
            let mut state = self.state.lock().unwrap();
            while state.initialized.is_none() && !state.aborted {
                state = self
                    .ready
                    .wait_timeout(state, Duration::from_millis(50))
                    .unwrap()
                    .0;
                if peer.is_some_and(peer_closed) {
                    return Err(errno::EINTR);
                }
            }
            if state.aborted {
                return Err(ENOTCONN);
            }
            state.initialized.unwrap()?;
        }
        if op == BATCH_FORGET {
            let count = u32_at(body, 24)? as usize;
            if body.len() != 32 + count * 16 {
                return Err(EINVAL);
            }
            for entry in body[32..].chunks_exact(16) {
                self.submit(
                    &request_body(FORGET, u64_at(entry, 0)?, &entry[8..], uid, gid, pid),
                    true,
                    peer,
                )?;
            }
            return Ok(Vec::new());
        }
        let (cached, forgets) = {
            let mut state = self.state.lock().unwrap();
            if state.aborted {
                return Err(ENOTCONN);
            }
            state.metadata.prepare(op, node, &body[24..])?
        };
        for (node, count) in forgets {
            self.enqueue(FORGET, node, &count.to_le_bytes(), uid, gid, pid, true)?;
        }
        if let Some(reply) = cached {
            return Ok(reply);
        }
        let (unique, receive) = self.enqueue(op, node, &body[24..], uid, gid, pid, no_reply)?;
        let Some(receive) = receive else {
            return Ok(Vec::new());
        };
        loop {
            match receive.recv_timeout(Duration::from_millis(50)) {
                Ok(result) => return result,
                Err(mpsc::RecvTimeoutError::Disconnected) => return Err(ENOTCONN),
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    if peer.is_some_and(peer_closed) {
                        let mut state = self.state.lock().unwrap();
                        let sent = state
                            .pending
                            .remove(&unique)
                            .is_some_and(|pending| pending.delivered);
                        state
                            .queue
                            .retain(|packet| u64_at(packet, 8).ok() != Some(unique));
                        drop(state);
                        if sent {
                            let _ = self.enqueue(36, 0, &unique.to_le_bytes(), uid, gid, pid, true);
                        }
                        return Err(errno::EINTR);
                    }
                }
            }
        }
    }
    fn reply_device(&self, body: &[u8]) -> Result<Vec<u8>, Errno> {
        if body.len() < OUT_HEADER_SIZE || u32_at(body, 0)? as usize != body.len() {
            return Err(EINVAL);
        }
        let error = u32_at(body, 4)? as i32;
        let unique = u64_at(body, 8)?;
        if unique == 0 {
            if !(1..=6).contains(&error) {
                return Err(EINVAL);
            }
            let notification = &body[16..];
            let valid = match error {
                1 => notification.len() == 8,
                2 => notification.len() == 24,
                3 => {
                    notification.len() >= 16
                        && u32_at(notification, 8)? as usize == notification.len() - 16
                }
                4 => {
                    notification.len() >= 24
                        && u32_at(notification, 16)? as usize == notification.len() - 24
                }
                5 => notification.len() == 32,
                6 => {
                    notification.len() >= 24
                        && u32_at(notification, 16)? as usize == notification.len() - 24
                }
                _ => false,
            };
            if !valid {
                return Err(EINVAL);
            }
            // Preserve kernel notifications for the routing/cache owner; never treat them as replies.
            let mut state = self.state.lock().unwrap();
            if matches!(error, 2 | 3 | 6) {
                state.metadata.notify(error, notification)?;
            }
            state.notifications.push_back((error, body[16..].to_vec()));
            return Ok((body.len() as u64).to_le_bytes().to_vec());
        }
        if error > 0 || error <= -4096 || error != 0 && body.len() != 16 {
            return Err(EINVAL);
        }
        let mut state = self.state.lock().unwrap();
        if state.aborted {
            return Err(errno::ENOENT);
        }
        let Some(pending) = state.pending.get(&unique) else {
            return Err(errno::ENOENT);
        };
        if !pending.delivered {
            return Err(errno::ENOENT);
        }
        if error == 0 {
            validate_reply(&pending.packet, body.len() - 16)?;
        }
        let pending = state.pending.remove(&unique).unwrap();
        if error == 0 {
            state
                .metadata
                .record(&pending.packet, &body[16..], pending.epoch)?;
        }
        drop(state);
        pending
            .reply
            .send(if error == 0 {
                Ok(body[16..].to_vec())
            } else {
                Err(-error)
            })
            .map_err(|_| errno::ENOENT)?;
        Ok((body.len() as u64).to_le_bytes().to_vec())
    }
    fn read_device(&self, stream: &UnixStream, number: u64, body: &[u8]) -> Result<(), Errno> {
        if body.len() != 9 {
            return Err(EINVAL);
        }
        let size = u64_at(body, 0)? as usize;
        let nonblock = body[8] != 0;
        let packet = {
            let mut state = self.state.lock().unwrap();
            if !state.devices.contains_key(&number) {
                return Err(EBADF);
            }
            if !state.mounted {
                return Err(errno::EPERM);
            }
            while state.queue.is_empty() && !state.aborted {
                if nonblock {
                    return Err(errno::EAGAIN);
                }
                state = self
                    .ready
                    .wait_timeout(state, Duration::from_millis(50))
                    .unwrap()
                    .0;
                if peer_closed(stream.as_raw_fd()) {
                    return Err(errno::EINTR);
                }
            }
            if state.aborted {
                return Err(ENODEV);
            }
            let packet = state.queue.pop_front().ok_or(EIO)?;
            if let Some(pending) = state.pending.get_mut(&u64_at(&packet, 8)?) {
                pending.delivered = true;
            }
            packet
        };
        let unique = u64_at(&packet, 8)?;
        if size < packet.len() {
            if let Some(pending) = self.state.lock().unwrap().pending.remove(&unique) {
                let _ = pending.reply.send(Err(EIO));
            }
            return Err(EINVAL);
        }
        if let Err(error) = reply(stream.as_raw_fd(), Ok(&packet)) {
            let mut state = self.state.lock().unwrap();
            if let Some(pending) = state.pending.get_mut(&unique) {
                pending.delivered = false;
            }
            state.queue.push_front(packet);
            drop(state);
            self.ready.notify_all();
            self.signal();
            return Err(error);
        }
        let mut acknowledged = [0];
        if read_exact_fd(stream.as_raw_fd(), &mut acknowledged).is_err() || acknowledged[0] != 1 {
            let mut state = self.state.lock().unwrap();
            if let Some(pending) = state.pending.get_mut(&unique) {
                pending.delivered = false;
            }
            state.queue.push_front(packet);
            drop(state);
            self.ready.notify_all();
            self.signal();
            return Ok(());
        }
        let mut state = self.state.lock().unwrap();
        if let Some(pending) = state.pending.get_mut(&unique) {
            pending.delivered = true;
        }
        // The client drained the readiness socket before acknowledging.
        if let Some(device) = state.devices.get_mut(&number) {
            device.notified = false;
        }
        let queued = !state.queue.is_empty();
        drop(state);
        if queued {
            self.signal();
        }
        Ok(())
    }
    fn redirect(&self, number: u64) -> Result<Option<(SessionKey, u64)>, Errno> {
        let state = self.state.lock().unwrap();
        let device = state.devices.get(&number).ok_or(EBADF)?;
        Ok(device
            .redirect
            .as_ref()
            .map(|(key, id, _)| (key.clone(), *id)))
    }
}
fn validate_reply(packet: &[u8], length: usize) -> Result<(), Errno> {
    let op = u32_at(packet, 4)?;
    let fixed = match op {
        1 | 6 | 8 | 9 | 13 => Some(128),
        3 | 4 => Some(104),
        14 | 27 => Some(16),
        16 => Some(8),
        17 => Some(80),
        18 | 20 | 25 | 29 | 30 | 34 | 38 | 10 | 11 | 12 | 45 => Some(0),
        35 | 51 => Some(144),
        _ => None,
    };
    if fixed.is_some_and(|expected| length != expected) {
        return Err(EINVAL);
    }
    if matches!(op, 15 | 28 | 44) && length > u32_at(packet, 56)? as usize {
        return Err(EINVAL);
    }
    Ok(())
}
fn signal_marker(stream: &UnixStream) -> Result<(), Errno> {
    loop {
        let count = unsafe {
            libc::send(
                stream.as_raw_fd(),
                [1u8].as_ptr().cast(),
                1,
                libc::MSG_DONTWAIT,
            )
        };
        if count == 1 {
            return Ok(());
        }
        let error = errno::last();
        if error == errno::EINTR {
            continue;
        }
        // A full notification buffer is already readable; readiness is level
        // state, so it does not need another byte.
        if error == errno::EAGAIN {
            return Ok(());
        }
        return Err(error);
    }
}
fn wait_device_peer(stream: &UnixStream) -> Result<(), Errno> {
    loop {
        let mut poll = libc::pollfd {
            fd: stream.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        if unsafe { libc::poll(&mut poll, 1, -1) } < 0 {
            let error = errno::last();
            if error == errno::EINTR {
                continue;
            }
            return Err(error);
        }
        let mut byte = [0u8];
        if unsafe { libc::read(stream.as_raw_fd(), byte.as_mut_ptr().cast(), 1) } >= 0 {
            return Ok(());
        }
        let error = errno::last();
        if matches!(error, errno::EINTR | errno::EAGAIN) {
            continue;
        }
        return Err(error);
    }
}

fn peer_closed(fd: RawFd) -> bool {
    let mut byte = 0u8;
    let count = unsafe {
        libc::recv(
            fd,
            (&mut byte as *mut u8).cast(),
            1,
            libc::MSG_PEEK | libc::MSG_DONTWAIT,
        )
    };
    count == 0
}
fn read_frame(stream: &UnixStream) -> Result<(u32, u64, Vec<u8>), Errno> {
    let mut header = [0; 24];
    read_exact_fd(stream.as_raw_fd(), &mut header)?;
    if &header[..8] != b"AIMFUSE1" {
        return Err(EINVAL);
    }
    let op = u32_at(&header, 8)?;
    let number = u64_at(&header, 12)?;
    let len = u32_at(&header, 20)? as usize;
    if len > MAX_MESSAGE {
        return Err(EINVAL);
    }
    let mut body = vec![0; len];
    read_exact_fd(stream.as_raw_fd(), &mut body)?;
    Ok((op, number, body))
}
fn clone_device(owner: &Arc<Owner>, number: u64, body: &[u8]) -> Result<Vec<u8>, Errno> {
    let target = SessionKey(PathBuf::from(
        String::from_utf8(body.to_vec()).map_err(|_| EINVAL)?,
    ));
    if target == owner.key {
        return Err(EINVAL);
    }
    {
        let state = owner.state.lock().unwrap();
        if state.mounted || state.devices.get(&number).ok_or(EBADF)?.redirect.is_some() {
            return Err(EINVAL);
        }
    }
    let fd = open_on_key(&target, 0, OPEN_DEVICE, &[])?;
    let (_, source_id) = descriptor(fd)?;
    use std::os::fd::FromRawFd;
    let source = Arc::new(unsafe { UnixStream::from_raw_fd(fd) });
    let signal = {
        let mut state = owner.state.lock().unwrap();
        let device = state.devices.get_mut(&number).ok_or(EBADF)?;
        device.redirect = Some((target.clone(), source_id, source.clone()));
        device.signal.clone()
    };
    std::thread::spawn(move || {
        let mut byte = [0];
        while read_exact_fd(source.as_raw_fd(), &mut byte).is_ok() {
            if write_all_fd(signal.as_raw_fd(), &byte).is_err() {
                break;
            }
        }
    });
    Ok(Vec::new())
}

#[cfg(test)]
mod readiness_tests;
