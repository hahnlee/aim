//! The owner's server.

use super::registry::{
    ALLOCATE, CLAIM_TTY, CLASSIFY_CARRIER, DETACH_TTY, EXPORT_CARRIER, GET_FLAGS, GET_LOCK,
    GET_SESSION, IMPORT_CARRIER, INDEX_OF_SLAVE, INHERIT_PROCESS, LIST_INDICES, OPEN_SLAVE,
    OPEN_SLAVE_NODE, PAIR_INDEX, READ, READINESS, SET_FLAGS, SET_FOREGROUND, SET_LOCK, SHUTDOWN,
    SLAVE_OF_INDEX, WRITE,
};
use super::*;

pub struct Server {
    pub(super) registry: Registry,
    pub(super) service: Port,
    _send: SendRight,
    pub(super) runtime: std::path::PathBuf,
    controller: ProcessIdentity,
    pub(super) stopping: bool,
    parent_controller: bool,
    sessions: crate::pty_owner::session::Sessions,
    /// The guest's devpts instance: each live pair's index, as
    /// `devpts_new_index` hands them out (the lowest free first); an index
    /// is free again once its pair is released.
    pub(super) indices: Vec<(u32, std::sync::Weak<Pair>)>,
}

#[derive(Clone, Debug)]
pub struct OwnerConfig {
    pub endpoint: String,
    pub process: ProcessIdentity,
}

impl OwnerConfig {
    /// Publish the locator whole: readers poll for it while its owner
    /// starts, so it is written under a private name and linked into place.
    /// It has no use after the owner exits.
    pub fn write(&self, path: &std::path::Path) -> io::Result<()> {
        use std::{io::Write, os::unix::fs::OpenOptionsExt};
        if !self.process.is_live()
            || self.endpoint.is_empty()
            || self.endpoint.contains(['\t', '\n', '\0'])
        {
            return Err(error(libc::EINVAL));
        }
        let writer = ProcessIdentity::running(unsafe { libc::getpid() })?;
        let mut staged = path.as_os_str().to_owned();
        staged.push(format!(
            ".{}.{}.{}",
            writer.host_pid, writer.start_seconds, writer.start_microseconds
        ));
        let staged = std::path::PathBuf::from(staged);
        let mut file = crate::private_fd::PrivateFile::allocate(|| {
            std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
                .open(&staged)
        })?;
        let published = file
            .write_all(
                format!(
                    "AIMPTY2\t{}\t{}\t{}\t{}\n",
                    self.process.host_pid,
                    self.process.start_seconds,
                    self.process.start_microseconds,
                    self.endpoint
                )
                .as_bytes(),
            )
            .and_then(|()| std::fs::hard_link(&staged, path));
        let removed = std::fs::remove_file(&staged);
        published.and(removed)
    }
    pub fn read(path: &std::path::Path, init: ProcessIdentity) -> io::Result<Self> {
        let record = Self::read_record(path)?;
        if record.process != init || !init.is_live() {
            return Err(error(libc::EPERM));
        }
        Ok(record)
    }
    pub fn read_standalone(path: &std::path::Path) -> io::Result<Self> {
        Self::read_record(path)
    }
    fn read_record(path: &std::path::Path) -> io::Result<Self> {
        use std::{io::Read, os::unix::fs::OpenOptionsExt};
        let mut file = crate::private_fd::PrivateFile::allocate(|| {
            std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
                .open(path)
        })?;
        let mut stat: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstat(file.as_raw_fd(), &mut stat) } < 0 {
            return Err(io::Error::last_os_error());
        }
        if stat.st_mode & libc::S_IFMT != libc::S_IFREG {
            return Err(error(libc::EPROTO));
        }
        if stat.st_uid != unsafe { libc::geteuid() } || stat.st_mode & 0o077 != 0 {
            return Err(error(libc::EPERM));
        }
        let mut text = String::new();
        file.by_ref().take(1025).read_to_string(&mut text)?;
        if text.len() > 1024 || !text.ends_with('\n') {
            return Err(error(libc::EPROTO));
        }
        let fields = text.trim_end_matches('\n').split('\t').collect::<Vec<_>>();
        if fields.len() != 5
            || fields[0] != "AIMPTY2"
            || fields[4].is_empty()
            || fields[4].contains('\0')
        {
            return Err(error(libc::EPROTO));
        }
        let process = ProcessIdentity {
            host_pid: fields[1].parse().map_err(|_| error(libc::EPROTO))?,
            start_seconds: fields[2].parse().map_err(|_| error(libc::EPROTO))?,
            start_microseconds: fields[3].parse().map_err(|_| error(libc::EPROTO))?,
        };
        if !process.is_live() {
            return Err(error(libc::EPERM));
        }
        Ok(Self {
            endpoint: fields[4].into(),
            process,
        })
    }
}

pub struct RunningServer {
    pub config: OwnerConfig,
    pub(super) client: Client,
    pub(super) worker: Option<std::thread::JoinHandle<io::Result<()>>>,
}

impl RunningServer {
    pub fn start(endpoint: &str, runtime: &std::path::Path) -> io::Result<Self> {
        Self::from_server(endpoint, Server::register(endpoint, runtime)?)
    }
    pub fn start_with_credentials(
        endpoint: &str,
        runtime: &std::path::Path,
        table: &std::path::Path,
    ) -> io::Result<Self> {
        Self::from_server(
            endpoint,
            Server::register(endpoint, runtime)?.with_credentials(table)?,
        )
    }
    fn from_server(endpoint: &str, mut server: Server) -> io::Result<Self> {
        let process = ProcessIdentity::running(unsafe { libc::getpid() })?;
        let client = Client::lookup(endpoint, process)?;
        let worker = std::thread::Builder::new()
            .name("pty-owner".into())
            .spawn(move || server.run())?;
        Ok(Self {
            config: OwnerConfig {
                endpoint: endpoint.into(),
                process,
            },
            client,
            worker: Some(worker),
        })
    }
    pub fn shutdown(mut self) -> io::Result<()> {
        self.stop()
    }
    pub(super) fn stop(&mut self) -> io::Result<()> {
        let Some(worker) = self.worker.take() else {
            return Ok(());
        };
        if worker.is_finished() {
            return worker.join().map_err(|_| error(libc::EIO))?;
        }
        if let Err(failure) = self.client.shutdown() {
            self.worker = Some(worker);
            return Err(failure);
        }
        worker.join().map_err(|_| error(libc::EIO))?
    }
}

impl Drop for RunningServer {
    fn drop(&mut self) {
        if let Err(failure) = self.stop() {
            eprintln!("PTY owner shutdown: {failure}");
        }
    }
}

impl Server {
    pub fn register(name: &str, runtime: &std::path::Path) -> io::Result<Self> {
        let registry = Registry::new()?;
        let service = Port::allocate(1)?;
        if unsafe { mach_port_insert_right(task(), service.name, service.name, 20) } != 0 {
            return Err(error(libc::EIO));
        }
        let right = SendRight::adopt(service.name)?;
        crate::posix_control::register_service(name, &right)?;
        if unsafe { mach_port_move_member(task(), service.name, registry.ports.name) } != 0 {
            return Err(error(libc::EIO));
        }
        Ok(Self {
            registry,
            service,
            _send: right,
            runtime: runtime.into(),
            controller: ProcessIdentity::running(unsafe { libc::getpid() })?,
            stopping: false,
            parent_controller: false,
            sessions: crate::pty_owner::session::Sessions::new(),
            indices: Vec::new(),
        })
    }
    /// The live pairs by devpts index, ascending: a pair is released, and
    /// its index free, once the owner has retired its last description
    /// (its last close's no-senders notice and carriers), shortly after the
    /// close itself where devpts frees it at the close.
    fn live(&mut self) -> Vec<(u32, Arc<Pair>)> {
        self.indices.retain(|(_, pair)| pair.strong_count() > 0);
        let mut live: Vec<_> = self
            .indices
            .iter()
            .filter_map(|(index, pair)| Some((*index, pair.upgrade()?)))
            .collect();
        live.sort_by_key(|(index, _)| *index);
        live
    }
    /// `devpts_new_index`: the lowest index no live pair holds.
    fn new_index(&mut self) -> u32 {
        let mut next = 0;
        for (index, _) in self.live() {
            if index != next {
                break;
            }
            next += 1;
        }
        next
    }
    fn index_frame(index: u32) -> Frame {
        Frame {
            flags: u64::from(index),
            ..Default::default()
        }
    }
    pub fn with_parent_controller(mut self) -> io::Result<Self> {
        self.controller = ProcessIdentity::running(unsafe { libc::getppid() })?;
        self.registry.ensure_bridge()?;
        self.registry
            .bridge
            .as_ref()
            .unwrap()
            .watch_process(self.controller.host_pid)?;
        self.parent_controller = true;
        Ok(self)
    }
    pub fn with_credentials(mut self, table: &std::path::Path) -> io::Result<Self> {
        let table = std::fs::canonicalize(table)?;
        if !std::fs::symlink_metadata(&table)?.is_dir() {
            return Err(error(libc::ENOTDIR));
        }
        self.sessions.set_table(table);
        Ok(self)
    }
    pub fn run(&mut self) -> io::Result<()> {
        while !self.stopping {
            match self.step(Duration::from_secs(3600)) {
                Ok(()) => {
                    if self.parent_controller
                        && !self.controller.is_live()
                        && self.registry.descriptions.is_empty()
                        && self.registry.carriers.is_empty()
                    {
                        self.stopping = true;
                    }
                }
                Err(error)
                    if matches!(
                        error.raw_os_error(),
                        Some(libc::EINTR) | Some(libc::ETIMEDOUT)
                    ) => {}
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }
    pub fn step(&mut self, timeout: Duration) -> io::Result<()> {
        let mut words = [0u64; 600];
        let result = unsafe {
            mach_msg(
                words.as_mut_ptr().cast(),
                2 | 0x100 | 0x400 | (3 << 24),
                0,
                4800,
                self.registry.ports.name,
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
        let header = unsafe { &*words.as_ptr().cast::<Header>() };
        if self
            .registry
            .bridge_port
            .as_ref()
            .is_some_and(|port| port.name == header.local)
        {
            if let Some((0, pid, true)) = crate::pty_owner::carrier::event(header.id, &words) {
                self.sessions.leader_exit(pid)?;
                return Ok(());
            }
        }
        if self.registry.bridge_event(header, &words)? {
            return Ok(());
        }
        if header.local != self.service.name {
            return self.description_event(header);
        }
        // The shared decoder also validates the real kernel audit generation.
        let request = decode(words)?;
        let result = self.handle(&request);
        if let Err(failure) = result {
            let frame = Frame {
                op: request.frame.op,
                serial: request.frame.serial,
                status: failure.raw_os_error().unwrap_or(libc::EIO),
                ..Default::default()
            };
            request
                .reply
                .as_ref()
                .ok_or_else(|| error(libc::EPROTO))?
                .send(&frame, &[])?;
        }
        Ok(())
    }
    pub(super) fn description_event(&mut self, header: &Header) -> io::Result<()> {
        if header.id != 70 || header.bits & 0x80000000 != 0 || header.size != 36 {
            return Err(error(libc::EPROTO));
        }
        let Some(description) = self.registry.descriptions.remove(&header.local) else {
            return Ok(());
        };
        let pair = description.pair.clone();
        description.status.publish(true, true, description.flags);
        drop(description);
        pair.refresh()?;
        if pair.peer_closed(Side::Slave)? {
            self.sessions.master_closed(&pair)?;
        }
        self.registry.notify_pair(&pair)
    }
    fn grant_slave(&mut self, pair: Arc<Pair>, request: &Message) -> io::Result<()> {
        let flags = request.frame.flags;
        let capability = self
            .registry
            .grant_flags(pair.clone(), Side::Slave, flags)?;
        let previous = self.sessions.clone();
        let result = (|| {
            if flags & 0x100 == 0
                && matches!(flags & 3, 0 | 2)
                && self
                    .sessions
                    .claim(&pair, request.actor, false, true, true)?
            {
                self.registry.ensure_bridge()?;
                self.registry
                    .bridge
                    .as_ref()
                    .unwrap()
                    .watch_process(request.actor.host_pid)?;
            }
            self.registry
                .capability_reply(capability, Side::Slave, flags, request)
        })();
        if result.is_err() {
            self.sessions = previous;
        }
        result
    }
    fn handle(&mut self, request: &Message) -> io::Result<()> {
        if request.frame.op == INHERIT_PROCESS {
            if !request.ports.is_empty() || request.frame.data.len() != 20 {
                return Err(error(libc::EPROTO));
            }
            let bytes = &request.frame.data;
            let child = ProcessIdentity {
                host_pid: i32::from_le_bytes(bytes[..4].try_into().unwrap()),
                start_seconds: u64::from_le_bytes(bytes[4..12].try_into().unwrap()),
                start_microseconds: u64::from_le_bytes(bytes[12..20].try_into().unwrap()),
            };
            self.sessions.inherit(request.actor, child)?;
            return request
                .reply
                .as_ref()
                .ok_or_else(|| error(libc::EPROTO))?
                .send(
                    &Frame {
                        op: INHERIT_PROCESS,
                        serial: request.frame.serial,
                        ..Default::default()
                    },
                    &[],
                );
        }
        if matches!(
            request.frame.op,
            OPEN_SLAVE_NODE | SLAVE_OF_INDEX | INDEX_OF_SLAVE | LIST_INDICES
        ) {
            if !request.ports.is_empty() {
                return Err(error(libc::EPROTO));
            }
            let live = self.live();
            let data = &request.frame.data;
            let by_index = || -> io::Result<Arc<Pair>> {
                let index = u32::from_le_bytes(
                    data.as_slice()
                        .try_into()
                        .map_err(|_| error(libc::EPROTO))?,
                );
                live.iter()
                    .find(|(i, _)| *i == index)
                    .map(|(_, pair)| pair.clone())
                    .ok_or_else(|| error(libc::ENOENT))
            };
            let frame = match request.frame.op {
                OPEN_SLAVE_NODE => {
                    let pair = by_index()?;
                    if pair.slave_lock() {
                        return Err(error(libc::EIO));
                    }
                    return self.grant_slave(pair, request);
                }
                SLAVE_OF_INDEX => Frame {
                    data: by_index()?.slave_path().to_vec(),
                    ..Default::default()
                },
                INDEX_OF_SLAVE => live
                    .iter()
                    .find(|(_, pair)| pair.slave_path() == data.as_slice())
                    .map(|(index, _)| Self::index_frame(*index))
                    .ok_or_else(|| error(libc::ENOENT))?,
                _ => Frame {
                    data: live
                        .iter()
                        .flat_map(|(index, _)| index.to_le_bytes())
                        .collect(),
                    ..Default::default()
                },
            };
            return request
                .reply
                .as_ref()
                .ok_or_else(|| error(libc::EPROTO))?
                .send(
                    &Frame {
                        op: request.frame.op,
                        serial: request.frame.serial,
                        ..frame
                    },
                    &[],
                );
        }
        if request.frame.op == SHUTDOWN {
            if request.actor != self.controller {
                return Err(error(libc::EPERM));
            }
            self.registry.descriptions.clear();
            self.stopping = true;
            return request
                .reply
                .as_ref()
                .ok_or_else(|| error(libc::EPROTO))?
                .send(
                    &Frame {
                        op: SHUTDOWN,
                        serial: request.frame.serial,
                        ..Default::default()
                    },
                    &[],
                );
        }
        if request.frame.op == ALLOCATE {
            if !request.ports.is_empty() {
                return Err(error(libc::EPROTO));
            }
            let index = self.new_index();
            let pair = Arc::new(Pair::allocate(&self.runtime)?);
            self.indices.push((index, Arc::downgrade(&pair)));
            return self
                .registry
                .grant_reply(pair, Side::Master, request.frame.flags, request);
        }
        if request.ports.len() != 1 {
            return Err(error(libc::EPROTO));
        }
        if request.frame.op == EXPORT_CARRIER {
            let descriptor = self.registry.carrier(&request.ports[0])?;
            let port = SendRight::from_fd(descriptor.as_fd())?;
            return request
                .reply
                .as_ref()
                .ok_or_else(|| error(libc::EPROTO))?
                .send(
                    &Frame {
                        op: EXPORT_CARRIER,
                        serial: request.frame.serial,
                        ..Default::default()
                    },
                    &[&port],
                );
        }
        if request.frame.op == IMPORT_CARRIER {
            let right = self
                .registry
                .resolve_carrier(&request.ports[0])?
                .try_clone()?;
            return self.registry.existing_reply(&right, request);
        }
        if request.frame.op == CLASSIFY_CARRIER {
            let class = match self.registry.resolve_carrier(&request.ports[0]) {
                Ok(_) => CLASS,
                Err(error) if error.raw_os_error() == Some(libc::EPERM) => 0,
                Err(error) => return Err(error),
            };
            return request
                .reply
                .as_ref()
                .ok_or_else(|| error(libc::EPROTO))?
                .send(
                    &Frame {
                        op: CLASSIFY_CARRIER,
                        serial: request.frame.serial,
                        flags: class as u64,
                        ..Default::default()
                    },
                    &[],
                );
        }
        let description = self.registry.description(&request.ports[0])?;
        let pair = description.pair.clone();
        let side = description._endpoint.side;
        let flags = description.flags;
        if request.frame.op == OPEN_SLAVE {
            if side != Side::Master {
                return Err(error(libc::EPERM));
            }
            if pair.slave_lock() {
                return Err(error(libc::EIO));
            }
            return self.grant_slave(pair, request);
        }
        let frame = match request.frame.op {
            PAIR_INDEX => self
                .live()
                .iter()
                .find(|(_, live)| Arc::ptr_eq(live, &pair))
                .map(|(index, _)| Self::index_frame(*index))
                .ok_or_else(|| error(libc::ENOENT))?,
            GET_LOCK | SET_LOCK => {
                if side != Side::Master {
                    return Err(error(libc::ENOTTY));
                }
                if request.frame.op == SET_LOCK {
                    pair.set_slave_lock(request.frame.flags != 0);
                }
                Frame {
                    flags: u64::from(pair.slave_lock()),
                    ..Default::default()
                }
            }
            CLAIM_TTY => {
                if self.sessions.claim(
                    &pair,
                    request.actor,
                    request.frame.flags == 1,
                    false,
                    matches!(flags & 3, 0 | 2),
                )? {
                    self.registry.ensure_bridge()?;
                    self.registry
                        .bridge
                        .as_ref()
                        .unwrap()
                        .watch_process(request.actor.host_pid)?;
                }
                Frame::default()
            }
            GET_SESSION => {
                let (sid, pgrp) =
                    self.sessions
                        .state(&pair, request.actor, side == Side::Master)?;
                Frame {
                    flags: sid as u32 as u64 | (pgrp as u32 as u64) << 32,
                    ..Default::default()
                }
            }
            SET_FOREGROUND => {
                self.sessions
                    .set_foreground(&pair, request.actor, request.frame.flags as i32)?;
                Frame::default()
            }
            DETACH_TTY => {
                if side == Side::Master {
                    return Err(error(libc::ENOTTY));
                }
                self.sessions.detach(&pair, request.actor)?;
                Frame::default()
            }
            READINESS => {
                let readiness = if side == Side::Master {
                    pair.master_readiness()?
                } else {
                    let hangup = pair.peer_closed(side)?;
                    Readiness {
                        readable: hangup
                            || crate::pty_owner::readable(
                                description._endpoint.descriptor().as_raw_fd(),
                            )?,
                        hangup,
                    }
                };
                Frame {
                    flags: u64::from(readiness.readable) | u64::from(readiness.hangup) << 1,
                    ..Default::default()
                }
            }
            READ => {
                if !matches!(flags & 3, 0 | 2) {
                    return Err(error(libc::EBADF));
                }
                let mut data = vec![0; request.frame.length.min(MAX_DATA as u32) as usize];
                let count = if side == Side::Master {
                    pair.read_master(&mut data)?
                } else if !data.is_empty()
                    && pair.peer_closed(side)?
                    && !crate::pty_owner::readable(description._endpoint.descriptor().as_raw_fd())?
                {
                    0
                } else {
                    let count = unsafe {
                        libc::read(
                            description._endpoint.descriptor().as_raw_fd(),
                            data.as_mut_ptr().cast(),
                            data.len(),
                        )
                    };
                    if count < 0 {
                        return Err(io::Error::last_os_error());
                    }
                    count as usize
                };
                data.truncate(count);
                Frame {
                    data,
                    ..Default::default()
                }
            }
            WRITE => {
                if !matches!(flags & 3, 1 | 2) {
                    return Err(error(libc::EBADF));
                }
                if pair.peer_closed(side)? {
                    return Err(error(libc::EIO));
                }
                let fd = description._endpoint.descriptor().as_raw_fd();
                let count = unsafe {
                    libc::write(
                        fd,
                        request.frame.data.as_ptr().cast(),
                        request.frame.data.len(),
                    )
                };
                if count < 0 {
                    return Err(io::Error::last_os_error());
                }
                Frame {
                    length: count as u32,
                    ..Default::default()
                }
            }
            GET_FLAGS => Frame {
                flags,
                ..Default::default()
            },
            SET_FLAGS => {
                // Linux O_ASYNC, O_NONBLOCK and O_APPEND; the client
                // delivers O_ASYNC's signals (`tty_fasync`).
                let value = (flags & !0x2c00) | (request.frame.flags & 0x2c00);
                let target = request.ports[0].name();
                self.registry
                    .descriptions
                    .values_mut()
                    .find(|description| description._receive.name == target)
                    .unwrap()
                    .flags = value;
                let description = self.registry.description(&request.ports[0])?;
                description.status.publish(
                    description.pair.peer_closed(description._endpoint.side)?,
                    false,
                    value,
                );
                Frame {
                    flags: value,
                    ..Default::default()
                }
            }
            _ => return Err(error(libc::EINVAL)),
        };
        let frame = Frame {
            op: request.frame.op,
            serial: request.frame.serial,
            ..frame
        };
        request
            .reply
            .as_ref()
            .ok_or_else(|| error(libc::EPROTO))?
            .send(&frame, &[])
    }
}
