//! An open binder device as the guest's descriptor sees it.

use super::*;

/// An open binder file description of this process.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BinderFile {
    /// The file port (a send right).
    pub port: Port,
    /// The guest fd that stands for it.
    pub fd: i32,
}

impl BinderFile {
    fn control(
        &self,
        t: &mut ThreadState,
        id: i32,
        data: Vec<u8>,
    ) -> Result<mach::Received, Errno> {
        let r = call(
            t,
            self.port,
            &Msg {
                id,
                ports: Vec::new(),
                data,
            },
        )?;
        status(&r)?;
        Ok(r)
    }

    /// Flush this actual open description after a public Linux fd close.
    /// The caller retains a private close pin until this acknowledgement.
    pub fn flush(&self) -> Result<(), Errno> {
        with_thread(|t| self.control(t, wire::FLUSH, Vec::new()))??;
        Ok(())
    }

    /// Install the receive buffer at `[vm_start, vm_start+len)`, which the
    /// caller reserved; it becomes a read-only view of the daemon's buffer.
    pub fn mmap(&self, vm_start: u64, len: u64) -> Result<(), Errno> {
        let mut w = Writer::default();
        w.u64(vm_start).u64(len);
        let r = with_thread(|t| self.control(t, wire::MMAP, w.0))??;
        let entry = *r.ports.first().ok_or(wire::EPROTO)?;
        let mapped = mach::map_read_only(entry, vm_start, len.min(MAX_MAPPING as u64));
        mach::release_send(entry);
        mapped.map_err(|_| errno::ENOMEM)
    }

    /// The calling thread polls this fd (epoll_ctl, poll): `binder_poll`.
    pub fn poll(&self, tid: i32) -> Result<(), Errno> {
        let mut w = Writer::default();
        w.i32(tid);
        let r = with_thread(|t| self.control(t, wire::POLL, w.0))??;
        let mut rd = status(&r)?;
        self.drain(rd.u32()?);
        Ok(())
    }

    /// A signal is due for guest thread `tid`: its blocking read (or the
    /// next one it starts) fails with EINTR. Called from any thread.
    pub fn interrupt(&self, tid: i32) -> Result<(), Errno> {
        let mut w = Writer::default();
        w.i32(tid);
        with_thread(|t| self.control(t, wire::INTERRUPT, w.0))??;
        Ok(())
    }

    pub(super) fn drain(&self, n: u32) {
        let mut sink = [0u8; 8];
        for _ in 0..n.min(sink.len() as u32) {
            // SAFETY: consuming a readiness byte from our own socket.
            unsafe { libc::recv(self.fd, sink.as_mut_ptr().cast(), 1, libc::MSG_DONTWAIT) };
        }
    }

    /// `ioctl(fd, cmd, arg)` with `arg` a guest address.
    pub fn ioctl(
        &self,
        tid: i32,
        cmd: u32,
        arg: u64,
        mem: &mut dyn UserMemory,
    ) -> Result<(), Errno> {
        self.ioctl_reserving(tid, cmd, arg, mem, RESERVED_FDS)
    }

    /// [`Self::ioctl`] with at least `reserve` placeholders for a read.
    fn ioctl_reserving(
        &self,
        tid: i32,
        cmd: u32,
        arg: u64,
        mem: &mut dyn UserMemory,
        reserve: usize,
    ) -> Result<(), Errno> {
        let size = ioc_size(cmd);
        // binder_ioctl never reads the argument of these; libbinder's
        // thread destructor passes 0 for BINDER_THREAD_EXIT.
        let ignores_arg = matches!(cmd, BINDER_THREAD_EXIT | BINDER_SET_CONTEXT_MGR);
        let reads_arg = cmd >> 30 & 1 != 0 && !ignores_arg;
        let writes_arg = cmd >> 31 != 0;
        let mut io = Ioctl {
            cmd,
            arg: if reads_arg && size > 0 {
                mem.read(arg, size)?
            } else {
                vec![0; size]
            },
            ..Default::default()
        };
        let mut reads = false;
        if cmd == BINDER_WRITE_READ {
            let bwr = WriteRead::decode(&io.arg);
            gather_writes(&bwr, mem, &mut io);
            reads = bwr.read_size > bwr.read_consumed;
        }
        let fds = std::mem::take(&mut io.fds);
        io.file_classes.clear();
        io.regular.clear();
        io.sockets.clear();
        let exports = fds
            .iter()
            .map(|fd| mem.export_fd(*fd as i32))
            .collect::<Result<Vec<_>, _>>()?;
        let mut ports = Vec::new();
        for (fd, exported) in fds.into_iter().zip(exports) {
            let regular = match mem.regular_export(fd as i32) {
                Ok(regular) => regular,
                Err(error) => {
                    for (port, _) in ports {
                        mach::release_send(port);
                    }
                    return Err(error);
                }
            };
            let socket = match mem.socket_export(fd as i32) {
                Ok(socket) => socket,
                Err(error) => {
                    for (port, _) in ports {
                        mach::release_send(port);
                    }
                    return Err(error);
                }
            };
            let class = mem.file_class(fd as i32);
            if (class == crate::socket_scm::CLASS) != socket.is_some() {
                for (port, _) in ports {
                    mach::release_send(port);
                }
                return Err(wire::EPROTO);
            }
            if (class == crate::regular_file::CLASS) != regular.is_some() {
                for (port, _) in ports {
                    mach::release_send(port);
                }
                return Err(wire::EPROTO);
            }
            let needed = 1 + regular
                .as_ref()
                .is_some_and(|regular| regular.metadata.writer)
                as usize;
            if ports.len() + needed > mach::MAX_PORTS {
                break;
            }
            if let Some(p) = mach::fd_to_port(exported) {
                let writer = if let Some(regular) = &regular {
                    if regular.metadata.writer != regular.writer_fd.is_some() {
                        mach::release_send(p);
                        for (port, _) in ports {
                            mach::release_send(port);
                        }
                        return Err(wire::EPROTO);
                    }
                    match regular.writer_fd {
                        Some(fd) => match mach::fd_to_port(fd) {
                            Some(port) => Some(port),
                            None => {
                                mach::release_send(p);
                                for (port, _) in ports {
                                    mach::release_send(port);
                                }
                                return Err(errno::EBADF);
                            }
                        },
                        None => None,
                    }
                } else {
                    None
                };
                io.fds.push(fd);
                io.file_classes.push(class);
                io.regular.push(regular.map(|regular| regular.metadata));
                io.sockets.push(socket);
                ports.push((p, mach::MOVE_SEND));
                if let Some(writer) = writer {
                    ports.push((writer, mach::MOVE_SEND));
                }
            }
        }
        if let Err(error) = io.validate() {
            for (port, _) in ports {
                mach::release_send(port);
            }
            return Err(error);
        }
        let (reply, writers) = with_thread(
            |t| -> Result<(IoctlReply, Vec<Option<crate::regular_file::WriterPort>>), Errno> {
                if reads {
                    t.reserved.refill(reserve);
                    io.grow = t.reserved.fds.len() >= reserve;
                }
                let reserved = if reads {
                    t.reserved.fds.as_slice()
                } else {
                    &[]
                };
                let mut data = io.encode_into(
                    std::mem::take(&mut t.request),
                    reserved.iter().map(|&fd| fd as u32),
                );
                data.extend_from_slice(&tid.to_le_bytes());
                let msg = Msg {
                    id: wire::IOCTL,
                    ports,
                    data,
                };
                let r = match mach::call_thread(&mut t.buf, self.port, t.reply, &msg) {
                    Ok(r) if r.id == wire::REPLY => r,
                    _ => return Err(EIO),
                };
                // Keep one inline request per thread, never a large out-of-line parcel.
                if msg.data.capacity() <= mach::INLINE_MAX {
                    t.request = msg.data;
                }
                let reply = match IoctlReply::decode_with_arg(&r.data, io.arg) {
                    Ok(reply) => reply,
                    Err(error) => {
                        for port in r.ports {
                            mach::release_send(port);
                        }
                        return Err(error);
                    }
                };
                let count = reply.installs.len()
                    + reply
                        .regular
                        .iter()
                        .flatten()
                        .filter(|metadata| metadata.writer)
                        .count();
                if count != r.ports.len() {
                    for port in r.ports {
                        mach::release_send(port);
                    }
                    reject_deliveries(t, self.port, tid, &reply)?;
                    return Err(wire::EPROTO);
                }
                let mut ports = r.ports.into_iter();
                let mut writers = Vec::with_capacity(reply.installs.len());
                for (index, fd) in reply.installs.iter().enumerate() {
                    let p = ports.next().unwrap();
                    let result = mem.install_fileport(*fd as i32, p);
                    mach::release_send(p);
                    if let Err(error) = result {
                        for port in ports {
                            mach::release_send(port);
                        }
                        for fd in reply.installs.iter().chain(&reply.closes) {
                            if let Err(secondary) = mem.close_file(*fd as i32) {
                                eprintln!(
                                    "Binder import rollback close fd={fd}: errno {secondary}"
                                );
                            }
                            t.reserved.take(*fd as i32);
                        }
                        reject_deliveries(t, self.port, tid, &reply)?;
                        return Err(error);
                    }
                    writers.push(
                        if reply.regular[index]
                            .as_ref()
                            .is_some_and(|metadata| metadata.writer)
                        {
                            Some(crate::regular_file::WriterPort::new(ports.next().unwrap()))
                        } else {
                            None
                        },
                    );
                    t.reserved.take(*fd as i32);
                }
                Ok((reply, writers))
            },
        )??;
        for (index, (fd, writer)) in reply.installs.iter().zip(writers).enumerate() {
            let result = match (&reply.regular[index], reply.sockets[index]) {
                (None, Some(receipt)) => mem.install_socket(*fd as i32, receipt),
                (Some(metadata), None) => mem.install_regular(*fd as i32, metadata, writer),
                (None, None) => mem.install_typed(*fd as i32, reply.file_classes[index]),
                _ => Err(wire::EPROTO),
            };
            if let Err(error) = result {
                for fd in reply.installs.iter().chain(&reply.closes) {
                    if let Err(secondary) = mem.close_file(*fd as i32) {
                        eprintln!("Binder typed import rollback close fd={fd}: errno {secondary}");
                    }
                }
                with_thread(|t| -> Result<(), Errno> {
                    reject_deliveries(t, self.port, tid, &reply)
                })??;
                self.drain(reply.drain);
                return Err(error);
            }
        }
        for (addr, bytes) in &reply.writes {
            mem.write(*addr, bytes)?;
        }
        let mut close_error = None;
        for fd in &reply.closes {
            if let Err(error) = mem.close_file(*fd as i32) {
                close_error.get_or_insert(error);
            }
        }
        self.drain(reply.drain);
        if let Some(error) = close_error {
            return Err(error);
        }
        if writes_arg && size > 0 && (reply.status == 0 || cmd == BINDER_WRITE_READ) {
            mem.write(arg, &reply.arg)?;
        }
        if reply.status == 0 && reply.want_fds > 0 {
            // The read stopped before a transaction with more files than we
            // had placeholders for; the updated arg continues it.
            return self.ioctl_reserving(tid, cmd, arg, mem, reply.want_fds as usize);
        }
        match reply.status {
            0 => Ok(()),
            e => Err(e),
        }
    }
}

fn reject_deliveries(
    thread: &mut ThreadState,
    port: Port,
    tid: i32,
    reply: &IoctlReply,
) -> Result<(), Errno> {
    for (buffer, id) in reply.deliveries.iter().rev() {
        let mut data = Writer::default();
        data.u64(*buffer).u64(*id).i32(tid);
        let result = call(
            thread,
            port,
            &Msg {
                id: wire::REJECT_DELIVERY,
                ports: Vec::new(),
                data: data.0,
            },
        )?;
        let result = IoctlReply::decode(&result.data)?;
        if result.status != 0 {
            return Err(result.status);
        }
    }
    Ok(())
}

/// Put a received file at the reserved number `fd` (close-on-exec, as the
/// driver installs it).
pub(super) fn install(fd: i32, port: Port) -> Result<(), Errno> {
    let result = (|| {
        let new = mach::port_to_fd(port).ok_or(errno::EBADF)?;
        let result = if unsafe { libc::dup2(new, fd) } < 0 {
            Err(errno::EBADF)
        } else if unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
            Err(errno::EBADF)
        } else {
            Ok(())
        };
        unsafe { libc::close(new) };
        result
    })();
    result
}

/// Gather the guest memory the write stream makes the driver read.
fn gather_writes(bwr: &WriteRead, mem: &mut dyn UserMemory, io: &mut Ioctl) {
    if bwr.write_size <= bwr.write_consumed || bwr.write_size > MAX_MAPPING as u64 {
        return;
    }
    let start = bwr.write_buffer + bwr.write_consumed;
    let Ok(stream) = mem.read(start, (bwr.write_size - bwr.write_consumed) as usize) else {
        return;
    };
    let mut pos = 0;
    while pos + 4 <= stream.len() {
        let cmd = u32::from_le_bytes(stream[pos..pos + 4].try_into().unwrap());
        pos += 4;
        let Some(size) = command_payload_size(cmd) else {
            break;
        };
        if pos + size > stream.len() {
            break;
        }
        if matches!(
            cmd,
            BC_TRANSACTION | BC_REPLY | BC_TRANSACTION_SG | BC_REPLY_SG
        ) {
            let tr = TransactionData::decode(&stream[pos..]);
            let sg = matches!(cmd, BC_TRANSACTION_SG | BC_REPLY_SG);
            gather_transaction(&tr, sg, mem, io);
        }
        pos += size;
    }
    io.segments.push((start, stream));
}

fn read_segment(mem: &mut dyn UserMemory, addr: u64, len: u64) -> Option<Vec<u8>> {
    if len == 0 || len > MAX_MAPPING as u64 {
        return None;
    }
    mem.read(addr, len as usize).ok()
}

/// A transaction's data and offsets, its scatter-gather buffers, and the
/// fds of its FD and FDA objects.
pub(super) fn gather_transaction(
    tr: &TransactionData,
    sg: bool,
    mem: &mut dyn UserMemory,
    io: &mut Ioctl,
) {
    let data = read_segment(mem, tr.buffer, tr.data_size);
    let offsets = read_segment(mem, tr.offsets, tr.offsets_size);
    let mut buffers: Vec<Option<(u64, Vec<u8>)>> = Vec::new();
    let add_fd = |fd: u32, io: &mut Ioctl| {
        if !io.fds.contains(&fd) {
            io.fds.push(fd);
        }
    };
    for chunk in offsets.as_deref().unwrap_or_default().chunks_exact(8) {
        let off = u64::from_le_bytes(chunk.try_into().unwrap()) as usize;
        let object = |len: usize| data.as_ref()?.get(off..off.checked_add(len)?);
        let mut buffer = None;
        match object(4).map(|k| u32::from_le_bytes(k.try_into().unwrap())) {
            Some(BINDER_TYPE_FD) => {
                if let Some(o) = object(FD_OBJECT_SIZE) {
                    add_fd(u32::from_le_bytes(o[8..12].try_into().unwrap()), io);
                }
            }
            Some(BINDER_TYPE_PTR) if sg => {
                if let Some(o) = object(BUFFER_OBJECT_SIZE) {
                    let bp = BufferObject::decode(o);
                    buffer = read_segment(mem, bp.buffer, bp.length).map(|b| (bp.buffer, b));
                }
            }
            Some(BINDER_TYPE_FDA) if sg => {
                if let Some(o) = object(FD_ARRAY_OBJECT_SIZE) {
                    let fda = FdArrayObject::decode(o);
                    if let Some(Some((_, parent))) = buffers.get(fda.parent as usize) {
                        let base = fda.parent_offset as usize;
                        for i in 0..fda.num_fds.min(mach::MAX_PORTS as u64) as usize {
                            if let Some(b) = parent.get(base + i * 4..base + i * 4 + 4) {
                                add_fd(u32::from_le_bytes(b.try_into().unwrap()), io);
                            }
                        }
                    }
                }
            }
            _ => {}
        }
        if sg {
            buffers.push(buffer);
        }
    }
    // Move the original snapshots into wire order after the last FDA
    // object has had a chance to reference an earlier buffer.
    if let Some(data) = data {
        io.segments.push((tr.buffer, data));
    }
    if let Some(offsets) = offsets {
        io.segments.push((tr.offsets, offsets));
    }
    io.segments.extend(buffers.into_iter().flatten());
}
