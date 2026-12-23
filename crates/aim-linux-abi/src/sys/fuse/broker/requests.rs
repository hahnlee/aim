//! The broker's requests, and the threads that serve them.

use super::*;

fn file_io(
    owner: &Arc<Owner>,
    description: &Description,
    body: &[u8],
    peer: RawFd,
) -> Result<Vec<u8>, Errno> {
    if body.len() < 26 {
        return Err(EINVAL);
    }
    let write = body[0] != 0;
    let explicit = body[1] != 0;
    let flags = *description.flags.lock().unwrap();
    if flags & 0x200000 != 0 {
        return Err(EBADF);
    }
    if write && flags & 3 == 0 || !write && flags & 3 == 1 {
        return Err(EBADF);
    }
    let mut current = description.offset.lock().unwrap();
    let mut offset = if explicit { u64_at(body, 2)? } else { *current };
    let size = u32_at(body, 10)?;
    if write && body.len() != 26 + size as usize {
        return Err(EINVAL);
    }
    if description.directory && write {
        return Err(21);
    }
    if write && description.policy.read_only {
        return Err(30);
    }
    let uid = u32_at(body, 14)?;
    let gid = u32_at(body, 18)?;
    let pid = u32_at(body, 22)?;
    if !description.policy.allow_other && uid != description.policy.uid && uid != 0 {
        return Err(errno::EACCES);
    }
    let inode = owner
        .state
        .lock()
        .unwrap()
        .inode_locks
        .entry(description.node)
        .or_insert_with(|| Arc::new(Mutex::new(())))
        .clone();
    let _write_guard = if write {
        Some(inode.lock().unwrap())
    } else {
        None
    };
    if write && flags & 0x400 != 0 {
        let mut input = Vec::new();
        input.extend(1u32.to_le_bytes());
        input.extend(0u32.to_le_bytes());
        input.extend(description.fh.to_le_bytes());
        let attr = owner.submit(
            &request_body(3, description.node, &input, uid, gid, pid),
            false,
            Some(peer),
        )?;
        offset = u64_at(&attr, 24)?;
    }
    let opcode = if write {
        16
    } else if description.directory {
        28
    } else {
        15
    };
    let maximum = {
        let mut state = owner.state.lock().unwrap();
        while state.initialized.is_none() && !state.aborted {
            state = owner
                .ready
                .wait_timeout(state, Duration::from_millis(50))
                .unwrap()
                .0;
            if peer_closed(peer) {
                return Err(errno::EINTR);
            }
        }
        if state.aborted {
            return Err(ENOTCONN);
        }
        state.initialized.unwrap()?;
        state.max_write as usize
    };
    if maximum == 0 {
        return Err(EPROTO);
    }
    let mut response = Vec::new();
    let mut total = 0usize;
    let mut cookie = offset;
    while total < (size as usize) {
        let chunk = (size as usize - total).min(maximum);
        let position = if description.directory {
            cookie
        } else {
            offset.checked_add(total as u64).ok_or(EINVAL)?
        };
        let mut payload = Vec::new();
        payload.extend(description.fh.to_le_bytes());
        payload.extend(position.to_le_bytes());
        payload.extend((chunk as u32).to_le_bytes());
        payload.extend(0u32.to_le_bytes());
        payload.extend(0u64.to_le_bytes());
        payload.extend(flags.to_le_bytes());
        payload.extend(0u32.to_le_bytes());
        if write {
            payload.extend(&body[26 + total..26 + total + chunk]);
        }
        let part = match owner.submit(
            &request_body(opcode, description.node, &payload, uid, gid, pid),
            false,
            Some(peer),
        ) {
            Ok(part) => part,
            Err(error) => {
                if total == 0 {
                    return Err(error);
                }
                break;
            }
        };
        let advanced = if write {
            if part.len() != 8 {
                return Err(EIO);
            }
            let count = u32_at(&part, 0)? as usize;
            if count > chunk {
                return Err(EIO);
            }
            count
        } else {
            if part.len() > chunk {
                return Err(EIO);
            }
            part.len()
        };
        if description.directory {
            let mut at = 0;
            while at < part.len() {
                let length = u32_at(&part, at + 16)? as usize;
                let step = (24usize.checked_add(length).ok_or(EIO)? + 7) & !7;
                if length == 0 || at + step > part.len() {
                    return Err(EIO);
                }
                cookie = u64_at(&part, at + 8)?;
                at += step;
            }
        }
        if !write {
            response.extend(part);
        }
        total += advanced;
        if advanced < chunk {
            break;
        }
    }
    if write {
        response.extend((total as u32).to_le_bytes());
        response.extend(0u32.to_le_bytes());
    }
    if !explicit {
        *current = if description.directory {
            cookie
        } else {
            offset.checked_add(total as u64).ok_or(EINVAL)?
        };
    }
    let mut output = offset.to_le_bytes().to_vec();
    output.extend(response);
    Ok(output)
}

fn handle(owner: Arc<Owner>, stream: UnixStream) {
    let result = (|| -> Result<(), Errno> {
        let (op, number, body) = read_frame(&stream)?;
        if matches!(op, OPEN_DEVICE | OPEN_FILE | BORROW_FILE) {
            if number == 0 {
                return Err(EINVAL);
            }
            let signal = Arc::new(stream.try_clone().map_err(io_error)?);
            if op == OPEN_DEVICE {
                let mut state = owner.state.lock().unwrap();
                if state.aborted {
                    return Err(ENOTCONN);
                }
                if state.devices.contains_key(&number) {
                    return Err(EINVAL);
                }
                state.seen = true;
                state.devices.insert(
                    number,
                    Device {
                        signal: signal.clone(),
                        notified: false,
                        ready: false,
                        redirect: None,
                    },
                );
            } else if op == BORROW_FILE {
                if body.len() != 8 && body.len() != 16 {
                    return Err(EINVAL);
                }
                let node = u64_at(&body, 0)?;
                let generation = if body.len() == 16 {
                    Some(u64_at(&body, 8)?)
                } else {
                    None
                };
                let mut state = owner.state.lock().unwrap();
                let file = state
                    .files
                    .values()
                    .filter(|file| {
                        file.node == node
                            && generation.is_none_or(|generation| file.generation == generation)
                            && !file.directory
                            && *file.flags.lock().unwrap() & 0x200000 == 0
                    })
                    .min_by_key(|file| match *file.flags.lock().unwrap() & 3 {
                        2 => 0,
                        0 => 1,
                        _ => 2,
                    })
                    .cloned()
                    .ok_or(errno::ENOENT)?;
                if state.files.contains_key(&number) {
                    return Err(EINVAL);
                }
                state.files.insert(number, file);
            } else {
                if body.len() < 56 {
                    return Err(EINVAL);
                }
                let mut at = 56;
                let relative = read_text(&body, &mut at)?;
                let guest = read_text(&body, &mut at)?;
                if at != body.len() {
                    return Err(EINVAL);
                }
                let policy = MountPolicy {
                    uid: u32_at(&body, 37)?,
                    gid: u32_at(&body, 41)?,
                    allow_other: body[45] != 0,
                    default_permissions: body[46] != 0,
                    read_only: body[47] != 0,
                };
                let description = Arc::new(Description {
                    node: u64_at(&body, 0)?,
                    generation: u64_at(&body, 48)?,
                    fh: u64_at(&body, 8)?,
                    flags: Mutex::new(u32_at(&body, 16)? & !0x80000),
                    directory: body[20] != 0,
                    uid: u32_at(&body, 21)?,
                    gid: u32_at(&body, 25)?,
                    pid: u32_at(&body, 29)?,
                    open_flags: u32_at(&body, 33)?,
                    policy,
                    relative,
                    guest,
                    owner: Arc::downgrade(&owner),
                    offset: Mutex::new(0),
                });
                let inode = owner
                    .state
                    .lock()
                    .unwrap()
                    .inode_locks
                    .entry(description.node)
                    .or_insert_with(|| Arc::new(Mutex::new(())))
                    .clone();
                let _inode = inode.lock().unwrap();
                let mut state = owner.state.lock().unwrap();
                if state.aborted {
                    return Err(ENOTCONN);
                }
                if state.files.contains_key(&number) {
                    return Err(EINVAL);
                }
                state.files.insert(number, description);
                state.seen = true;
            }
            reply(stream.as_raw_fd(), Ok(&[]))?;
            if op == OPEN_DEVICE {
                // Clone and stream share status flags. Never use a blocking
                // notification writer, nor interpret its EAGAIN as daemon EOF.
                stream.set_nonblocking(true).map_err(io_error)?;
                let queued = {
                    let mut state = owner.state.lock().unwrap();
                    state.devices.get_mut(&number).ok_or(EBADF)?.ready = true;
                    !state.queue.is_empty()
                };
                if queued {
                    owner.signal();
                }
                let _ = wait_device_peer(&stream);
            } else {
                let mut byte = [0];
                let _ = read_exact_fd(stream.as_raw_fd(), &mut byte);
            }
            if op == OPEN_DEVICE {
                let redirect = owner
                    .state
                    .lock()
                    .unwrap()
                    .devices
                    .remove(&number)
                    .and_then(|device| device.redirect);
                if let Some((_, _, socket)) = redirect {
                    let _ = socket.shutdown(std::net::Shutdown::Both);
                }
            } else {
                let description = owner.state.lock().unwrap().files.remove(&number);
                drop(description);
            }
            let local = socket_path(stream.as_raw_fd(), true)?;
            let _ = fs::remove_file(local);
            let no_devices = owner.state.lock().unwrap().devices.is_empty();
            if no_devices {
                owner.abort();
            }
            return Ok(());
        }
        if matches!(op, DEVICE_READ | DEVICE_WRITE | DEVICE_POLL) {
            if let Some((key, id)) = owner.redirect(number)? {
                if op == DEVICE_READ {
                    let source = connect(&key)?;
                    send_frame(source.as_raw_fd(), op, id, &body)?;
                    let value = read_reply(source.as_raw_fd())?;
                    reply(stream.as_raw_fd(), Ok(&value))?;
                    let mut ack = [0];
                    read_exact_fd(stream.as_raw_fd(), &mut ack)?;
                    write_all_fd(source.as_raw_fd(), &ack)?;
                } else {
                    let value = rpc(&key, op, id, &body)?;
                    reply(stream.as_raw_fd(), Ok(&value))?;
                }
                return Ok(());
            }
        }
        if op == DEVICE_READ {
            return owner.read_device(&stream, number, &body);
        }
        let value = match op {
            IDENTIFY => {
                if number != 0 && !owner.state.lock().unwrap().files.contains_key(&number) {
                    if let Some((target, _)) = owner.redirect(number)? {
                        target.0.to_str().ok_or(EINVAL)?.as_bytes().to_vec()
                    } else {
                        owner.key.0.to_str().ok_or(EINVAL)?.as_bytes().to_vec()
                    }
                } else {
                    owner.key.0.to_str().ok_or(EINVAL)?.as_bytes().to_vec()
                }
            }
            DEVICE_WRITE => owner.reply_device(&body)?,
            DEVICE_POLL => {
                let state = owner.state.lock().unwrap();
                let mask: u16 = if state.aborted {
                    8
                } else {
                    4 | if state.queue.is_empty() { 0 } else { 1 }
                };
                mask.to_le_bytes().to_vec()
            }
            REQUEST => {
                if u32_at(&body, 0)? == INIT {
                    let mut state = owner.state.lock().unwrap();
                    while state.initialized.is_none() && !state.aborted {
                        drop(state);
                        owner.mount()?;
                        state = owner.state.lock().unwrap();
                        state = owner
                            .ready
                            .wait_timeout(state, Duration::from_millis(50))
                            .unwrap()
                            .0;
                    }
                    if state.aborted {
                        return Err(ENOTCONN);
                    }
                    state.initialized.unwrap()?;
                    let body = state.init_reply.clone().ok_or(EIO)?;
                    drop(state);
                    reply(stream.as_raw_fd(), Ok(&body))?;
                    return Ok(());
                }
                owner.mount()?;
                owner.submit(
                    &body,
                    matches!(u32_at(&body, 0)?, FORGET | BATCH_FORGET),
                    Some(stream.as_raw_fd()),
                )?
            }
            NO_REPLY => {
                owner.mount()?;
                owner.submit(&body, true, Some(stream.as_raw_fd()))?
            }
            MOUNT => {
                owner.mount()?;
                Vec::new()
            }
            ABORT => {
                owner.abort();
                Vec::new()
            }
            CLONE => clone_device(&owner, number, &body)?,
            NOTIFICATIONS => {
                let mut state = owner.state.lock().unwrap();
                let mut output = (state.notifications.len() as u32).to_le_bytes().to_vec();
                for (code, body) in state.notifications.drain(..) {
                    output.extend(code.to_le_bytes());
                    output.extend((body.len() as u32).to_le_bytes());
                    output.extend(body);
                }
                output
            }
            FILE_DESCRIBE => {
                let state = owner.state.lock().unwrap();
                let file = state.files.get(&number).ok_or(EBADF)?;
                let mut out = Vec::new();
                out.extend(file.node.to_le_bytes());
                out.extend(file.fh.to_le_bytes());
                out.extend(file.flags.lock().unwrap().to_le_bytes());
                out.push(file.directory as u8);
                out.extend(file.open_flags.to_le_bytes());
                out.extend(file.policy.uid.to_le_bytes());
                out.extend(file.policy.gid.to_le_bytes());
                out.push(file.policy.allow_other as u8);
                out.push(file.policy.default_permissions as u8);
                out.push(file.policy.read_only as u8);
                out.extend(file.generation.to_le_bytes());
                text(&mut out, &file.relative);
                text(&mut out, &file.guest);
                out
            }
            FILE_OFFSET => {
                let file = owner
                    .state
                    .lock()
                    .unwrap()
                    .files
                    .get(&number)
                    .cloned()
                    .ok_or(EBADF)?;
                let mut offset = file.offset.lock().unwrap();
                if !body.is_empty() {
                    if body.len() != 8 {
                        return Err(EINVAL);
                    }
                    *offset = u64_at(&body, 0)?;
                }
                offset.to_le_bytes().to_vec()
            }
            FILE_FLAGS => {
                let file = owner
                    .state
                    .lock()
                    .unwrap()
                    .files
                    .get(&number)
                    .cloned()
                    .ok_or(EBADF)?;
                let mut flags = file.flags.lock().unwrap();
                if !body.is_empty() {
                    if body.len() != 4 {
                        return Err(EINVAL);
                    }
                    let mutable = 0x400 | 0x800 | 0x2000 | 0x4000 | 0x40000;
                    *flags = (*flags & !mutable) | (u32_at(&body, 0)? & mutable);
                }
                flags.to_le_bytes().to_vec()
            }
            FILE_IO => {
                let file = owner
                    .state
                    .lock()
                    .unwrap()
                    .files
                    .get(&number)
                    .cloned()
                    .ok_or(EBADF)?;
                file_io(&owner, &file, &body, stream.as_raw_fd())?
            }
            _ => return Err(EINVAL),
        };
        reply(stream.as_raw_fd(), Ok(&value))?;
        Ok(())
    })();
    if let Err(error) = result {
        let _ = reply(stream.as_raw_fd(), Err(error));
    }
}

/// Reuse idle RPC workers. Blocking device reads, pending requests and open
/// capabilities must never consume a bounded pool needed to deliver replies.
#[derive(Default)]
struct Workers(Arc<Mutex<Vec<mpsc::Sender<UnixStream>>>>);

impl Workers {
    fn dispatch(&self, owner: Arc<Owner>, mut stream: UnixStream) {
        while let Some(idle) = self.0.lock().unwrap().pop() {
            match idle.send(stream) {
                Ok(()) => return,
                Err(error) => stream = error.0,
            }
        }
        let idle = Arc::downgrade(&self.0);
        std::thread::spawn(move || {
            loop {
                handle(owner.clone(), stream);
                let Some(idle) = idle.upgrade() else {
                    break;
                };
                let (send, receive) = mpsc::channel();
                idle.lock().unwrap().push(send);
                drop(idle);
                match receive.recv_timeout(Duration::from_secs(1)) {
                    Ok(next) => stream = next,
                    Err(_) => break,
                }
            }
        });
    }
}

pub fn serve(path: &Path) -> Result<(), Errno> {
    let (listener, _transport) = crate::sys::fuse::transport::listen(path)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600)).map_err(io_error)?;
    // The socket's path exists from bind, before it listens: clients wait
    // for this marker, made once connections are accepted.
    fs::write(crate::sys::fuse::ready_marker(path), b"").map_err(io_error)?;
    listener.set_nonblocking(true).map_err(io_error)?;
    let owner = Arc::new(Owner {
        key: SessionKey(path.to_owned()),
        state: Mutex::new(State {
            metadata: metadata::Cache::default(),
            mounted: false,
            initialized: None,
            init_reply: None,
            max_write: 0,
            aborted: false,
            next: 1,
            queue: VecDeque::new(),
            pending: BTreeMap::new(),
            devices: BTreeMap::new(),
            files: BTreeMap::new(),
            notifications: VecDeque::new(),
            inode_locks: BTreeMap::new(),
            retiring: BTreeMap::new(),
            seen: false,
        }),
        ready: Condvar::new(),
    });
    let started = std::time::Instant::now();
    let workers = Workers::default();
    loop {
        match listener.accept() {
            Ok((stream, _)) => {
                stream.set_nonblocking(false).map_err(io_error)?;
                no_sigpipe(stream.as_raw_fd());
                workers.dispatch(owner.clone(), stream);
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(error) => return Err(io_error(error)),
        }
        {
            let state = owner.state.lock().unwrap();
            if state.seen
                && state.devices.is_empty()
                && state.files.is_empty()
                && state.retiring.is_empty()
                || !state.seen && started.elapsed() > Duration::from_secs(10)
            {
                break;
            }
        }
        // Wait only when accept drained the queue. Sleeping after each accept
        // serialized every request/read/reply RPC behind a 2 ms timer.
        let mut ready = libc::pollfd {
            fd: listener.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        if unsafe { libc::poll(&mut ready, 1, 50) } < 0 && errno::last() != errno::EINTR {
            return Err(errno::last());
        }
    }
    owner.abort();
    Ok(())
}
