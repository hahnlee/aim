//! Frames and their transport.

use super::*;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Frame {
    pub operation: Operation,
    pub transaction: u64,
    pub identity: [u8; 36],
    pub generation: u64,
    pub error: i32,
}

impl Frame {
    pub fn encode(&self) -> [u8; SIZE] {
        let mut out = [0; SIZE];
        out[..8].copy_from_slice(MAGIC);
        out[8..12].copy_from_slice(&(self.operation as u32).to_le_bytes());
        out[16..24].copy_from_slice(&self.transaction.to_le_bytes());
        out[24..60].copy_from_slice(&self.identity);
        out[60..68].copy_from_slice(&self.generation.to_le_bytes());
        out[68..72].copy_from_slice(&self.error.to_le_bytes());
        out
    }
    pub fn decode(input: [u8; SIZE]) -> io::Result<Self> {
        if &input[..8] != MAGIC
            || input[12..16]
                .iter()
                .chain(input[72..].iter())
                .any(|b| *b != 0)
        {
            return Err(error(libc::EPROTO));
        }
        let operation = match u32::from_le_bytes(input[8..12].try_into().unwrap()) {
            1 => Operation::Register,
            2 => Operation::MapBegin,
            3 => Operation::MapLive,
            4 => Operation::Unmap,
            5 => Operation::Prepare,
            6 => Operation::Prepared,
            7 => Operation::Abort,
            8 => Operation::Aborted,
            9 => Operation::Commit,
            10 => Operation::Committed,
            11 => Operation::Error,
            12 => Operation::MapAbort,
            13 => Operation::ForkHandoff,
            14 => Operation::EnableBegin,
            15 => Operation::EnablePrepared,
            16 => Operation::EnablePublished,
            17 => Operation::EnableComplete,
            18 => Operation::ForkBegin,
            19 => Operation::ForkIdentity,
            20 => Operation::UnmapBegin,
            21 => Operation::UnmapIdentity,
            22 => Operation::Writer,
            23 => Operation::Denial,
            24 => Operation::Exclusive,
            25 => Operation::AdoptWriter,
            _ => return Err(error(libc::EPROTO)),
        };
        Ok(Self {
            operation,
            transaction: u64::from_le_bytes(input[16..24].try_into().unwrap()),
            identity: input[24..60].try_into().unwrap(),
            generation: u64::from_le_bytes(input[60..68].try_into().unwrap()),
            error: i32::from_le_bytes(input[68..72].try_into().unwrap()),
        })
    }
}

pub(super) fn error(code: i32) -> io::Error {
    io::Error::from_raw_os_error(code)
}

/// All listeners observe the same persistent EOF on shutdown. A completed
/// worker is collected before admitting another request or during shutdown.
pub(super) fn await_connection(
    listener: &std::os::unix::net::UnixListener,
    wake: &UnixStream,
) -> io::Result<()> {
    let mut fds = [listener.as_raw_fd(), wake.as_raw_fd()].map(|fd| libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    });
    if unsafe { libc::poll(fds.as_mut_ptr(), 2, -1) } < 0 {
        let failure = io::Error::last_os_error();
        if failure.kind() != io::ErrorKind::Interrupted {
            return Err(failure);
        }
    }
    Ok(())
}

/// PID is read from the kernel socket peer, then bound to its actual start time.
pub fn authenticate(
    stream: &UnixStream,
    expected: Option<ProcessIdentity>,
) -> io::Result<ProcessIdentity> {
    let mut pid = 0i32;
    let mut length = std::mem::size_of::<i32>() as libc::socklen_t;
    if unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_LOCAL,
            libc::LOCAL_PEERPID,
            (&mut pid as *mut i32).cast(),
            &mut length,
        )
    } != 0
    {
        return Err(io::Error::last_os_error());
    }
    let (mut uid, mut gid) = (0, 0);
    if unsafe { libc::getpeereid(stream.as_raw_fd(), &mut uid, &mut gid) } != 0 {
        return Err(io::Error::last_os_error());
    }
    if uid != unsafe { libc::geteuid() } {
        return Err(error(libc::EPERM));
    }
    let actual = ProcessIdentity::running(pid)?;
    if expected.is_some_and(|e| e != actual) {
        return Err(error(libc::EPERM));
    }
    Ok(actual)
}

pub struct Channel {
    pub(super) stream: PrivateFd,
    pub peer: ProcessIdentity,
}

impl Channel {
    pub fn shutdown_handle(&self) -> io::Result<PrivateFd> {
        self.stream.try_clone()
    }
    pub(super) fn borrowed(&self) -> std::mem::ManuallyDrop<UnixStream> {
        std::mem::ManuallyDrop::new(unsafe { UnixStream::from_raw_fd(self.stream.as_raw_fd()) })
    }
    pub fn new(
        stream: UnixStream,
        expected: Option<ProcessIdentity>,
        timeout: Duration,
    ) -> io::Result<Self> {
        Self::from_private(PrivateFd::adopt(stream.into())?, expected, timeout)
    }
    pub(super) fn from_private(
        stream: PrivateFd,
        expected: Option<ProcessIdentity>,
        timeout: Duration,
    ) -> io::Result<Self> {
        let borrowed =
            std::mem::ManuallyDrop::new(unsafe { UnixStream::from_raw_fd(stream.as_raw_fd()) });
        let peer = authenticate(&borrowed, expected)?;
        borrowed.set_read_timeout(Some(timeout))?;
        borrowed.set_write_timeout(Some(timeout))?;
        let enabled = 1i32;
        if unsafe {
            libc::setsockopt(
                stream.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_NOSIGPIPE,
                (&enabled as *const i32).cast(),
                std::mem::size_of::<i32>() as _,
            )
        } < 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(Self { stream, peer })
    }
    pub fn send(&mut self, frame: &Frame, proof: Option<&PrivateFd>) -> io::Result<()> {
        if !self.peer.is_live() {
            return Err(error(libc::ESRCH));
        }
        let bytes = frame.encode();
        let mut vector = libc::iovec {
            iov_base: bytes.as_ptr() as *mut _,
            iov_len: SIZE,
        };
        let mut message: libc::msghdr = unsafe { std::mem::zeroed() };
        message.msg_iov = &mut vector;
        message.msg_iovlen = 1;
        let mut control = [0usize; 4];
        if let Some(fd) = proof {
            message.msg_control = control.as_mut_ptr().cast();
            message.msg_controllen =
                unsafe { libc::CMSG_SPACE(std::mem::size_of::<i32>() as u32) } as _;
            unsafe {
                let header = libc::CMSG_FIRSTHDR(&message);
                (*header).cmsg_level = libc::SOL_SOCKET;
                (*header).cmsg_type = libc::SCM_RIGHTS;
                (*header).cmsg_len = libc::CMSG_LEN(std::mem::size_of::<i32>() as u32) as _;
                std::ptr::write_unaligned(libc::CMSG_DATA(header).cast::<i32>(), fd.as_raw_fd());
            }
        }
        let sent = unsafe { libc::sendmsg(self.stream.as_raw_fd(), &message, 0) };
        if sent < 0 {
            return Err(io::Error::last_os_error());
        }
        if sent == 0 {
            return Err(error(libc::EPIPE));
        }
        if (sent as usize) < SIZE {
            self.borrowed().write_all(&bytes[sent as usize..])?;
        }
        Ok(())
    }
    // No descriptors accompany these frames. Keep the stream format and
    // bound the buffer even for a full 65,536-inode transaction.
    pub(super) fn send_identities(
        &mut self,
        begin: &Frame,
        operation: Operation,
        identities: BTreeSet<[u8; 36]>,
    ) -> io::Result<()> {
        let mut frames = Vec::with_capacity((identities.len() + 1).min(IDENTITY_BATCH));
        frames.push(begin.encode());
        let mut remaining = identities.into_iter();
        loop {
            frames.extend(
                remaining
                    .by_ref()
                    .take(IDENTITY_BATCH - frames.len())
                    .map(|identity| {
                        Frame {
                            operation,
                            identity,
                            ..begin.clone()
                        }
                        .encode()
                    }),
            );
            if !self.peer.is_live() {
                return Err(error(libc::ESRCH));
            }
            self.borrowed().write_all(frames.as_flattened())?;
            if remaining.len() == 0 {
                return Ok(());
            }
            frames.clear();
        }
    }
    fn receive_part(&mut self, bytes: &mut [u8]) -> io::Result<(usize, Option<PrivateFd>)> {
        let (received, mut descriptors) = loop {
            let mut ready = libc::pollfd {
                fd: self.stream.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            let wait = unsafe {
                libc::poll(
                    &mut ready,
                    1,
                    self.borrowed()
                        .read_timeout()?
                        .unwrap_or(Duration::from_secs(5))
                        .as_millis()
                        .min(i32::MAX as u128) as i32,
                )
            };
            if wait == 0 {
                return Err(error(libc::ETIMEDOUT));
            }
            if wait < 0 {
                let failure = io::Error::last_os_error();
                if failure.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(failure);
            }
            let result = crate::private_fd::receive_allocations(|| {
                let mut vector = libc::iovec {
                    iov_base: bytes.as_mut_ptr().cast(),
                    iov_len: bytes.len(),
                };
                let mut control = [0usize; 4];
                let mut message: libc::msghdr = unsafe { std::mem::zeroed() };
                message.msg_iov = &mut vector;
                message.msg_iovlen = 1;
                message.msg_control = control.as_mut_ptr().cast();
                message.msg_controllen = std::mem::size_of_val(&control) as _;
                let received = unsafe {
                    libc::recvmsg(self.stream.as_raw_fd(), &mut message, libc::MSG_DONTWAIT)
                };
                if received < 0 {
                    return Err(io::Error::last_os_error());
                }
                if received == 0 {
                    return Err(error(libc::EPIPE));
                }
                let mut descriptors = Vec::new();
                unsafe {
                    let mut h = libc::CMSG_FIRSTHDR(&message);
                    while !h.is_null() {
                        if (*h).cmsg_level == libc::SOL_SOCKET && (*h).cmsg_type == libc::SCM_RIGHTS
                        {
                            if ((*h).cmsg_len as usize) < libc::CMSG_LEN(0) as usize {
                                return Err(error(libc::EPROTO));
                            }
                            let n = ((*h).cmsg_len as usize - libc::CMSG_LEN(0) as usize)
                                / std::mem::size_of::<i32>();
                            for i in 0..n {
                                let fd = std::ptr::read_unaligned(
                                    libc::CMSG_DATA(h).cast::<i32>().add(i),
                                );
                                descriptors.push(OwnedFd::from_raw_fd(fd));
                            }
                        }
                        h = libc::CMSG_NXTHDR(&message, h);
                    }
                }
                if message.msg_flags & (libc::MSG_CTRUNC | libc::MSG_TRUNC) != 0
                    || descriptors.len() > 1
                {
                    return Err(error(libc::EPROTO));
                }
                Ok((received as usize, descriptors))
            });
            match result {
                Err(failure) if failure.kind() == io::ErrorKind::WouldBlock => continue,
                other => break other?,
            }
        };
        Ok((received, descriptors.pop()))
    }

    pub fn receive(&mut self) -> io::Result<(Frame, Option<PrivateFd>)> {
        let mut bytes = [0u8; SIZE];
        let (received, proof) = self.receive_part(&mut bytes)?;
        if received < SIZE {
            if self.borrowed().read_exact(&mut bytes[received..]).is_err() {
                return Err(error(libc::EPROTO));
            }
        }
        let frame = Frame::decode(bytes)?;
        if !self.peer.is_live() {
            return Err(error(libc::ESRCH));
        }
        Ok((frame, proof))
    }

    // Stream reads need not end at a frame boundary. Process complete frames
    // immediately and never consume the following handoff or its descriptor.
    pub(super) fn receive_identities(
        &mut self,
        begin: &Frame,
        operation: Operation,
        timeout: Duration,
    ) -> io::Result<BTreeSet<[u8; 36]>> {
        let deadline = std::time::Instant::now() + timeout;
        let mut identities = BTreeSet::new();
        let count = begin.generation as usize;
        let mut bytes = vec![0u8; count.min(IDENTITY_BATCH) * SIZE];
        let mut pending = 0;
        while identities.len() < count {
            if std::time::Instant::now() >= deadline {
                return Err(error(libc::ETIMEDOUT));
            }
            let limit = bytes.len().min((count - identities.len()) * SIZE);
            let (n, proof) = self.receive_part(&mut bytes[pending..limit])?;
            if proof.is_some() {
                return Err(error(libc::EPROTO));
            }
            if !self.peer.is_live() {
                return Err(error(libc::ESRCH));
            }
            let filled = pending + n;
            let (frames, tail) = bytes[..filled].as_chunks::<SIZE>();
            for &data in frames {
                let next = Frame::decode(data)?;
                if next.operation != operation
                    || next.transaction != begin.transaction
                    || next.generation != begin.generation
                    || next.error != 0
                    || !identities.insert(next.identity)
                {
                    return Err(error(libc::EPROTO));
                }
                crate::fsverity::Identity::from_bytes(&next.identity)?;
            }
            pending = tail.len();
            bytes.copy_within(filled - pending..filled, 0);
        }
        Ok(identities)
    }
}
