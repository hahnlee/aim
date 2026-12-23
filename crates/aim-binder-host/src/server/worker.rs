//! A connection's worker and the memory of its caller.

use super::*;

/// Serves the ioctls of any guest thread: a guest thread has one ioctl in
/// flight at a time, and a worker never blocks, so one worker per CPU
/// serves them all. A read that would wait parks instead
/// ([`Driver::ioctl_or_park`]), and the thread that brings its work
/// answers it.
///
/// Send resumed answers first so a caller can start handling its reply
/// while the worker acknowledges the server. Combine that acknowledgement
/// with the next receive, or the last resumed answer if this request parked.
pub(super) struct Worker(pub(super) Arc<Pool>);

impl Worker {
    pub(super) fn run(self) {
        OUTBOX.with(|o| *o.borrow_mut() = Some(Vec::new()));
        let mut buf = Buffer::default();
        // Replies without retained files combine send and receive.
        let mut answer: Option<Answer> = None;
        // Keep both queues across requests. Sending a reply can itself
        // deliver work, so release the thread-local borrow before sending.
        let mut resumed = Vec::new();
        loop {
            let next = match answer.take() {
                Some(a) if !a.files.is_empty() => {
                    // COPY_SEND takes its queue reference during send. Release
                    // the owner before waiting for an unrelated next request.
                    mach::reply(&mut buf, a.to, &a.msg);
                    drop(a);
                    mach::receive_thread(&mut buf, self.0.set, None)
                }
                Some(a) => mach::receive_thread(&mut buf, self.0.set, Some((a.to, &a.msg))),
                None => mach::receive_thread(&mut buf, self.0.set, None),
            };
            let Ok(req) = next else { continue };
            let own = match self.call(&req) {
                Ok(call) => call.run(),
                Err(a) => Some(a),
            };
            OUTBOX.with(|o| std::mem::swap(&mut resumed, o.borrow_mut().as_mut().unwrap()));
            answer = own.or_else(|| resumed.pop());
            resumed.drain(..).for_each(Answer::send);
        }
    }

    pub(super) fn call<'a>(&self, req: &'a mach::ThreadMessage<'_>) -> Result<Call<'a>, Answer> {
        let file = self.0.files.read().unwrap().get(&req.local).cloned();
        if !matches!(req.id, wire::IOCTL | wire::REJECT_DELIVERY) {
            let result = if req.ports.is_empty() {
                file.as_ref()
                    .ok_or(errno::EBADF)
                    .and_then(|f| self.0.file_request(f, req.id, &req.data))
            } else {
                for port in &req.ports {
                    mach::release_send(*port);
                }
                Err(wire::EPROTO)
            };
            return Err(Answer {
                to: req.reply,
                msg: control_message(result),
                files: Vec::new(),
            });
        }
        let (data, tid) = match req.data.split_last_chunk::<4>() {
            Some((data, tail)) => (data, i32::from_le_bytes(*tail)),
            None => (&[][..], 0),
        };
        if req.id == wire::REJECT_DELIVERY {
            let result = (|| {
                if !req.ports.is_empty() || data.len() != 16 {
                    return Err(wire::EPROTO);
                }
                let file = file.as_ref().ok_or(errno::EBADF)?;
                let mut reader = Reader::new(data);
                self.0
                    .driver
                    .reject_delivery(file.handle, tid, reader.u64()?, reader.u64()?)
            })();
            for port in &req.ports {
                mach::release_send(*port);
            }
            return Err(Answer::new(
                req.reply,
                IoctlReply {
                    status: result.err().unwrap_or(0),
                    ..Default::default()
                },
                Vec::new(),
            ));
        }

        // Release removes the file before destroying its port.
        let status = if file.is_some() {
            wire::EPROTO
        } else {
            errno::EBADF
        };
        let io = Ioctl::decode_segments(data)
            .ok()
            .filter(|io| valid_exported_files(io, &req.ports));
        let (Some(io), Some(file)) = (io, file) else {
            for p in &req.ports {
                mach::release_send(*p);
            }
            let reply = IoctlReply {
                status,
                ..Default::default()
            };
            return Err(Answer::new(req.reply, reply, Vec::new()));
        };
        let mut ports = req.ports.iter().copied();
        let files = io
            .fds
            .iter()
            .enumerate()
            .map(|(index, fd)| {
                let backing = ports.next().unwrap();
                let regular = io.regular[index].clone().map(|metadata| {
                    let writer = if metadata.writer {
                        Some(ports.next().unwrap())
                    } else {
                        None
                    };
                    RegularPorts { metadata, writer }
                });
                let file = Arc::new(FilePort(
                    backing,
                    io.file_classes[index],
                    regular,
                    io.sockets[index],
                )) as File;
                (*fd, file)
            })
            .collect();
        let guest = Gathered {
            segments: io.segments,
            files,
            reserved: io.reserved,
            grow: io.grow,
            ..Default::default()
        };
        Ok(Call {
            driver: self.0.driver.clone(),
            file,
            tid,
            to: req.reply,
            cmd: io.cmd,
            arg: io.arg,
            guest,
        })
    }
}

thread_local! {
    /// On a worker thread: the answers of calls resumed on it, which it
    /// sends.
    static OUTBOX: std::cell::RefCell<Option<Vec<Answer>>> = const { std::cell::RefCell::new(None) };
}

/// One guest ioctl, from its request until its answer.
pub(super) struct Call<'a> {
    pub(super) driver: Arc<Driver>,
    pub(super) file: Arc<OpenFile>,
    pub(super) tid: Tid,
    /// The requester's send-once right.
    pub(super) to: Port,
    cmd: u32,
    pub(super) arg: Vec<u8>,
    pub(super) guest: Gathered<'a>,
}

/// Where a parked call waits for its resume.
enum Slot {
    Running,
    /// Resumed before the call was stored: it retries at once.
    Woken,
    Parked(Box<Call<'static>>),
}

impl Call<'_> {
    /// Issue the ioctl: its answer, or `None` if its read parked, in which
    /// case the thread that resumes it sends the answer.
    pub(super) fn run(mut self) -> Option<Answer> {
        loop {
            let mut slot = None;
            let handle = self.file.handle;
            let outcome = self.driver.ioctl_or_park(
                handle,
                self.tid,
                self.cmd,
                &mut self.arg,
                &mut self.guest,
                || {
                    let waker = Arc::new(Mutex::new(Slot::Running));
                    slot = Some(waker.clone());
                    Box::new(move || {
                        let parked = std::mem::replace(&mut *waker.lock().unwrap(), Slot::Woken);
                        if let Slot::Parked(call) = parked
                            && let Some(answer) = call.run()
                        {
                            answer.deliver();
                        }
                    })
                },
            );
            match outcome {
                Some(result) => return Some(self.finish(result)),
                None => {
                    let slot = slot.unwrap();
                    let mut slot = slot.lock().unwrap();
                    if !matches!(*slot, Slot::Woken) {
                        *slot = Slot::Parked(Box::new(Call {
                            guest: self.guest.into_parked(&self.arg),
                            ..self
                        }));
                        return None;
                    }
                }
            }
        }
    }

    fn finish(self, result: Result<(), Errno>) -> Answer {
        let mut reply = self.guest.reply;
        reply.status = result.err().unwrap_or(0);
        reply.arg = self.arg;
        reply.drain = self.file.refresh(&self.driver);
        Answer::new(self.to, reply, self.guest.installed)
    }
}

/// An ioctl's answer, and the files it installs, kept until it is sent.
pub(super) struct Answer {
    to: Port,
    msg: Msg,
    pub(super) files: Vec<File>,
}

impl Answer {
    pub(super) fn new(to: Port, reply: IoctlReply, files: Vec<File>) -> Self {
        let ports = files
            .iter()
            .flat_map(|f| {
                let file = f.downcast_ref::<FilePort>().unwrap();
                std::iter::once((file.0, mach::COPY_SEND)).chain(
                    file.2
                        .as_ref()
                        .and_then(|regular| regular.writer)
                        .map(|port| (port, mach::COPY_SEND)),
                )
            })
            .collect();
        let msg = Msg {
            id: wire::REPLY,
            ports,
            data: reply.encode(),
        };
        Self { to, msg, files }
    }

    /// Send it, or leave it to the worker this runs on.
    fn deliver(self) {
        let this = OUTBOX.with(|o| match o.borrow_mut().as_mut() {
            Some(outbox) => {
                outbox.push(self);
                None
            }
            None => Some(self),
        });
        if let Some(answer) = this {
            answer.send();
        }
    }

    pub(super) fn send(self) {
        thread_local! {
            static BUF: std::cell::RefCell<Buffer> = std::cell::RefCell::new(Buffer::default());
        }
        BUF.with(|b| mach::reply(&mut b.borrow_mut(), self.to, &self.msg));
    }
}

/// The calling guest process as the driver sees it during one ioctl: the
/// memory the syscall layer gathered, and the fds it passed.
#[derive(Default)]
pub(super) struct Gathered<'a> {
    pub(super) segments: Vec<(u64, Cow<'a, [u8]>)>,
    /// The files the caller passed, by its fd (a few at most).
    pub(super) files: Vec<(u32, File)>,
    pub(super) reserved: Vec<u32>,
    pub(super) grow: bool,
    pub(super) reply: IoctlReply,
    pub(super) installed: Vec<File>,
}

impl Gathered<'_> {
    // Only BINDER_WRITE_READ parks. Once the driver consumed the write
    // stream, retries need none of the borrowed request bytes.
    pub(super) fn into_parked(self, arg: &[u8]) -> Gathered<'static> {
        let bwr = aim_binder_driver::uapi::WriteRead::decode(arg);
        let segments = if bwr.write_consumed == bwr.write_size {
            Vec::new()
        } else {
            self.segments
                .into_iter()
                .map(|(addr, bytes)| (addr, Cow::Owned(bytes.into_owned())))
                .collect()
        };
        Gathered { segments, ..self }
    }
}

impl GuestProcess for Gathered<'_> {
    fn copy_from_user(&mut self, address: u64, out: &mut [u8]) -> Result<(), Errno> {
        // Copying nothing succeeds, as copy_from_user does: a
        // BINDER_WRITE_READ restarted after a signal has all of its write
        // buffer consumed already, and nothing of it was gathered.
        if out.is_empty() {
            return Ok(());
        }
        let bytes = self
            .gathered_bytes(address, out.len())
            .ok_or(errno::EFAULT)?;
        out.copy_from_slice(bytes);
        Ok(())
    }

    fn gathered_bytes(&self, address: u64, len: usize) -> Option<&[u8]> {
        address.checked_add(len as u64)?;
        self.segments.iter().find_map(|(base, bytes)| {
            let at = address.checked_sub(*base)? as usize;
            bytes.get(at..at.checked_add(len)?)
        })
    }

    fn copy_to_user(&mut self, address: u64, data: &[u8]) -> Result<(), Errno> {
        self.copy_to_user_owned(address, data.to_vec())
    }

    fn copy_to_user_owned(&mut self, address: u64, data: Vec<u8>) -> Result<(), Errno> {
        self.reply.writes.push((address, data));
        Ok(())
    }

    fn get_file(&mut self, fd: u32) -> Result<File, Errno> {
        self.files
            .iter()
            .find(|(f, _)| *f == fd)
            .map(|(_, file)| file.clone())
            .ok_or(errno::EBADF)
    }

    fn install_file(&mut self, file: File) -> Result<u32, Errno> {
        if !file.is::<FilePort>() || self.reserved.is_empty() {
            // EMFILE: the reader has no fd for it.
            return Err(24);
        }
        let next = file.downcast_ref::<FilePort>().unwrap();
        if (next.1 == crate::regular_file::CLASS) != next.2.is_some()
            || (next.1 == crate::socket_scm::CLASS) != next.3.is_some()
        {
            return Err(wire::EPROTO);
        }
        let ports: usize = self
            .installed
            .iter()
            .map(|file| {
                1 + file
                    .downcast_ref::<FilePort>()
                    .unwrap()
                    .2
                    .as_ref()
                    .is_some_and(|regular| regular.writer.is_some()) as usize
            })
            .sum();
        let next = file.downcast_ref::<FilePort>().unwrap();
        if ports
            + 1
            + next
                .2
                .as_ref()
                .is_some_and(|regular| regular.writer.is_some()) as usize
            > mach::MAX_PORTS
        {
            return Err(24);
        }
        let fd = self.reserved.remove(0);
        self.reply.installs.push(fd);
        self.reply
            .file_classes
            .push(file.downcast_ref::<FilePort>().unwrap().1);
        self.reply.regular.push(
            file.downcast_ref::<FilePort>()
                .unwrap()
                .2
                .as_ref()
                .map(|regular| regular.metadata.clone()),
        );
        self.reply
            .sockets
            .push(file.downcast_ref::<FilePort>().unwrap().3);
        self.installed.push(file);
        Ok(fd)
    }

    fn delivered(&mut self, buffer: u64, transaction: u64) {
        self.reply.deliveries.push((buffer, transaction));
    }

    fn can_install(&mut self, count: usize) -> bool {
        // The installed files ride back as the reply's ports.
        if count <= self.reserved.len() || !self.grow || count > mach::MAX_PORTS {
            return true;
        }
        self.reply.want_fds = count as u32;
        false
    }

    fn close_fd(&mut self, fd: u32) {
        self.reply.closes.push(fd);
    }
}
