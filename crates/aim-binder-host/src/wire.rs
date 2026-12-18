//! Requests between a guest's syscall layer and the daemon, and their
//! payload encoding (little-endian, length-prefixed byte strings).
//!
//! | id | sent to | request | reply |
//! | --- | --- | --- | --- |
//! | [`OPEN`] | service port | device, O_NONBLOCK, euid, security context; the readiness socket as a fileport | status; the file port |
//! | [`THREAD`] | file port | tid | status; the thread port |
//! | [`MMAP`] | file port | guest address, length | status; the memory entry |
//! | [`POLL`] | file port | tid | status, readiness drain |
//! | [`INTERRUPT`] | file port | tid | status |
//! | [`IOCTL`] | thread port | [`Ioctl`] | [`IoctlReply`] |
//! | [`FILES`] | service port | index of the first file | status, the number of files, then each file's device, inode and size from that index on; their memory entries |
//! | [`INHERIT`] | service port | inherited readiness socket as a fileport | status; the original file port |
//! | [`SOCKET_SCM_CHANNEL`] | service port | empty or byte 1 to request a registry view | status, authenticated endpoint, optional read-only memory entry |
//! | [`DRAIN_SOCKET_SCM`] | service port | empty | status, byte 1 if drained or 0 to retry on the Unix channel |
//! | [`FILE_CLASS`] | service port | actual descriptor as a fileport | status, explicitly registered capability class |

use aim_binder_driver::Errno;

pub const INHERIT: i32 = 0x6264_0013;
pub const OPEN: i32 = 0x6264_0001;
pub const FLUSH: i32 = 0x6264_0012;
pub const THREAD: i32 = 0x6264_0002;
pub const MMAP: i32 = 0x6264_0003;
pub const POLL: i32 = 0x6264_0004;
pub const IOCTL: i32 = 0x6264_0008;
const IOCTL_VERSION: u32 = 5;
pub const REJECT_DELIVERY: i32 = 0x6264_000b;
pub const INTERRUPT: i32 = 0x6264_0006;
pub const MEMFD_CREATE: i32 = 0x6264_0019;
pub const MEMFD_REOPEN: i32 = 0x6264_001a;
pub const MEMFD_RESOLVE: i32 = 0x6264_001b;
pub const MEMFD_TRUNCATE: i32 = 0x6264_0018;
pub const MEMFD_EXTENT: i32 = 0x6264_0017;
pub const MEMFD_EXTENT_SIZE: u64 = 2 << 20;
pub const FILES: i32 = 0x6264_0007;
pub const FILE_CLASS: i32 = 0x6264_0009;
pub const DRAIN_SOCKET_SCM: i32 = 0x6264_0014;
pub const SOCKET_SCM_CHANNEL: i32 = 0x6264_0011;
pub const CREATE_REGULAR_SCM: i32 = 0x6264_000c;
pub const RESOLVE_REGULAR_SCM: i32 = 0x6264_000d;
pub const DRAIN_REGULAR_SCM: i32 = 0x6264_000e;
pub const CREATE_PATH: i32 = 0x6264_000a;
pub const REPLY: i32 = 0x6264_0100;

/// Captured regular open-description metadata. Its writer descriptor is a
/// separate hidden fileport, never an additional guest FD object.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RegularMetadata {
    pub flags: u64,
    pub uid: u32,
    pub gid: u32,
    pub identity: [u8; 36],
    pub writer: bool,
}
impl RegularMetadata {
    pub(crate) fn encode(&self, writer: &mut Writer) {
        writer
            .u64(self.flags)
            .u32(self.uid)
            .u32(self.gid)
            .bytes(&self.identity)
            .u32(self.writer as u32);
    }
    pub(crate) fn decode(reader: &mut Reader<'_>) -> Result<Self, Errno> {
        let flags = reader.u64()?;
        let uid = reader.u32()?;
        let gid = reader.u32()?;
        let identity = reader.bytes()?.try_into().map_err(|_| EPROTO)?;
        let writer = match reader.u32()? {
            0 => false,
            1 => true,
            _ => return Err(EPROTO),
        };
        Ok(Self {
            flags,
            uid,
            gid,
            identity,
            writer,
        })
    }
}
fn valid_class(class: u32) -> bool {
    matches!(
        class,
        0 | crate::proxy_file::CLASS
            | crate::path_file::CLASS
            | crate::regular_file::CLASS
            | crate::socket_scm::CLASS
            | crate::pty_file::CLASS
    )
}
fn validate_metadata(
    classes: &[u32],
    regular: &[Option<RegularMetadata>],
    sockets: &[Option<aim_storage::socket_inode::Receipt>],
    count: usize,
) -> Result<(), Errno> {
    if classes.len() != count || regular.len() != count || sockets.len() != count {
        return Err(EPROTO);
    }
    for ((class, regular), socket) in classes.iter().zip(regular).zip(sockets) {
        if !valid_class(*class)
            || (*class == crate::regular_file::CLASS) != regular.is_some()
            || (*class == crate::socket_scm::CLASS) != socket.is_some()
        {
            return Err(EPROTO);
        }
        if regular
            .as_ref()
            .is_some_and(|metadata| matches!(metadata.flags & 3, 1 | 2) != metadata.writer)
        {
            return Err(EPROTO);
        }
    }
    Ok(())
}
fn encode_regular(writer: &mut Writer, class: u32, regular: Option<&RegularMetadata>) {
    if class == crate::regular_file::CLASS {
        // All production CLASS3 producers provide this sealed receipt.
        if let Some(regular) = regular {
            regular.encode(writer);
        }
    }
}
fn decode_regular(reader: &mut Reader<'_>, class: u32) -> Result<Option<RegularMetadata>, Errno> {
    if class == crate::regular_file::CLASS {
        RegularMetadata::decode(reader).map(Some)
    } else {
        Ok(None)
    }
}

fn decode_socket(
    reader: &mut Reader<'_>,
    class: u32,
) -> Result<Option<aim_storage::socket_inode::Receipt>, Errno> {
    if class == crate::socket_scm::CLASS {
        aim_storage::socket_inode::Receipt::from_bytes(reader.bytes()?)
            .map(Some)
            .map_err(|_| EPROTO)
    } else {
        Ok(None)
    }
}

/// A file whose pages the daemon's process shares as a memory object
/// ([`crate::server::Server::share_file`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SharedFile {
    pub dev: u64,
    pub ino: u64,
    pub size: u64,
    /// A read-only memory entry of the file's pages (a send right).
    pub entry: crate::mach::Port,
}

/// Linux EPROTO: a malformed message.
pub const EPROTO: Errno = 71;

#[derive(Default)]
pub struct Writer(pub Vec<u8>);

impl Writer {
    pub fn with_capacity(n: usize) -> Self {
        Self(Vec::with_capacity(n))
    }

    pub fn u32(&mut self, v: u32) -> &mut Self {
        self.0.extend_from_slice(&v.to_le_bytes());
        self
    }

    pub fn i32(&mut self, v: i32) -> &mut Self {
        self.u32(v as u32)
    }

    pub fn u64(&mut self, v: u64) -> &mut Self {
        self.0.extend_from_slice(&v.to_le_bytes());
        self
    }

    fn files(
        &mut self,
        fds: &[u32],
        classes: &[u32],
        regular: &[Option<RegularMetadata>],
        sockets: &[Option<aim_storage::socket_inode::Receipt>],
    ) {
        self.u32(fds.len() as u32);
        for (index, fd) in fds.iter().enumerate() {
            let class = classes.get(index).copied().unwrap_or(0);
            self.u32(*fd).u32(class);
            encode_regular(self, class, regular.get(index).and_then(Option::as_ref));
            if let Some(receipt) = sockets.get(index).copied().flatten() {
                self.bytes(&receipt.to_bytes());
            }
        }
    }

    pub fn bytes(&mut self, b: &[u8]) -> &mut Self {
        self.u32(b.len() as u32);
        self.0.extend_from_slice(b);
        self
    }
}

pub struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    pub fn new(b: &'a [u8]) -> Self {
        Self(b)
    }
    pub fn remaining(&self) -> usize {
        self.0.len()
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8], Errno> {
        if self.0.len() < n {
            return Err(EPROTO);
        }
        let (head, tail) = self.0.split_at(n);
        self.0 = tail;
        Ok(head)
    }

    pub fn u32(&mut self) -> Result<u32, Errno> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into().unwrap()))
    }

    pub fn i32(&mut self) -> Result<i32, Errno> {
        Ok(self.u32()? as i32)
    }

    pub fn u64(&mut self) -> Result<u64, Errno> {
        Ok(u64::from_le_bytes(self.take(8)?.try_into().unwrap()))
    }

    fn descriptors(&mut self) -> Result<Vec<u32>, Errno> {
        let count = self.u32()? as usize;
        let bytes = self.take(count.checked_mul(4).ok_or(EPROTO)?)?;
        Ok(bytes
            .as_chunks::<4>()
            .0
            .iter()
            .copied()
            .map(u32::from_le_bytes)
            .collect())
    }

    fn segments<S: From<&'a [u8]>>(&mut self) -> Result<Vec<(u64, S)>, Errno> {
        let count = self.u32()? as usize;
        // Each entry needs at least an address and a length before its bytes.
        if count > self.remaining() / 12 {
            return Err(EPROTO);
        }
        let mut segments = Vec::with_capacity(count);
        for _ in 0..count {
            segments.push((self.u64()?, self.bytes()?.into()));
        }
        Ok(segments)
    }

    pub fn bytes(&mut self) -> Result<&'a [u8], Errno> {
        let n = self.u32()? as usize;
        self.take(n)
    }
}

/// One binder ioctl. The syscall layer copied the argument structure in and
/// gathered the guest memory the driver will read: the write stream, and
/// each transaction's data, offsets and scatter-gather buffers.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Ioctl<S = Vec<u8>> {
    pub cmd: u32,
    pub arg: Vec<u8>,
    /// (guest address, bytes).
    pub segments: Vec<(u64, S)>,
    /// Guest fds of FD and FDA objects; their fileports ride along as the
    /// message's ports, in the same order.
    pub fds: Vec<u32>,
    pub file_classes: Vec<u32>,
    pub regular: Vec<Option<RegularMetadata>>,
    pub sockets: Vec<Option<aim_storage::socket_inode::Receipt>>,
    /// Placeholder fds the daemon may hand out for received files.
    pub reserved: Vec<u32>,
    /// The caller can prepare more placeholders when a transaction needs
    /// them ([`IoctlReply::want_fds`]); otherwise the transaction's files
    /// fail to install, with `EMFILE`.
    pub grow: bool,
}

impl<S> Ioctl<S> {
    pub fn validate(&self) -> Result<(), Errno> {
        validate_metadata(
            &self.file_classes,
            &self.regular,
            &self.sockets,
            self.fds.len(),
        )
    }
}

impl Ioctl {
    pub fn encode(&self) -> Vec<u8> {
        self.encode_into(Vec::new(), self.reserved.iter().copied())
    }

    pub(crate) fn encode_into(
        &self,
        mut data: Vec<u8>,
        reserved: impl ExactSizeIterator<Item = u32>,
    ) -> Vec<u8> {
        let segments: usize = self.segments.iter().map(|(_, b)| 12 + b.len()).sum();
        let fds = 8 * self.fds.len() + 4 * reserved.len();
        data.clear();
        data.reserve(28 + self.arg.len() + segments + fds);
        let mut w = Writer(data);
        w.u32(IOCTL_VERSION).u32(self.cmd).bytes(&self.arg);
        w.u32(self.segments.len() as u32);
        for (addr, bytes) in &self.segments {
            w.u64(*addr).bytes(bytes);
        }
        w.files(&self.fds, &self.file_classes, &self.regular, &self.sockets);
        w.u32(reserved.len() as u32);
        for fd in reserved {
            w.u32(fd);
        }
        w.u32(self.grow as u32);
        w.0
    }

    pub fn decode(b: &[u8]) -> Result<Self, Errno> {
        Self::decode_segments(b)
    }
}

impl<S: Default> Ioctl<S> {
    pub(crate) fn decode_segments<'a>(b: &'a [u8]) -> Result<Self, Errno>
    where
        S: From<&'a [u8]>,
    {
        let mut r = Reader::new(b);
        if r.u32()? != IOCTL_VERSION {
            return Err(EPROTO);
        }
        let mut io = Ioctl {
            cmd: r.u32()?,
            arg: r.bytes()?.to_vec(),
            segments: r.segments()?,
            ..Default::default()
        };
        for _ in 0..r.u32()? {
            io.fds.push(r.u32()?);
            let class = r.u32()?;
            if !valid_class(class) {
                return Err(EPROTO);
            }
            io.file_classes.push(class);
            io.regular.push(decode_regular(&mut r, class)?);
            io.sockets.push(decode_socket(&mut r, class)?);
        }
        io.reserved = r.descriptors()?;
        io.grow = match r.u32()? {
            0 => false,
            1 => true,
            _ => return Err(EPROTO),
        };
        io.validate()?;
        if r.remaining() != 0 {
            return Err(EPROTO);
        }
        Ok(io)
    }
}

/// What the syscall layer applies when an ioctl returns.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct IoctlReply {
    /// 0 or a positive Linux errno.
    pub status: i32,
    pub arg: Vec<u8>,
    /// copy_to_user, in order.
    pub writes: Vec<(u64, Vec<u8>)>,
    /// Reserved fds to replace with received files (the message's ports,
    /// in the same order).
    pub installs: Vec<u32>,
    pub file_classes: Vec<u32>,
    pub regular: Vec<Option<RegularMetadata>>,
    pub sockets: Vec<Option<aim_storage::socket_inode::Receipt>>,
    /// Actual receiving buffer and transaction IDs, authenticated by its thread port.
    pub deliveries: Vec<(u64, u64)>,
    /// Fds of freed fd arrays to close.
    pub closes: Vec<u32>,
    /// Readiness bytes to drain from the binder fd.
    pub drain: u32,
    /// A transaction carries more files than `reserved` had room for: the
    /// read stopped before it, and the caller reads again with this many.
    pub want_fds: u32,
}

impl IoctlReply {
    pub fn validate(&self) -> Result<(), Errno> {
        validate_metadata(
            &self.file_classes,
            &self.regular,
            &self.sockets,
            self.installs.len(),
        )
    }
    pub fn encode(&self) -> Vec<u8> {
        let writes: usize = self.writes.iter().map(|(_, b)| 12 + b.len()).sum();
        let fds = 8 * self.installs.len() + 4 * self.closes.len();
        let deliveries = 16 * self.deliveries.len();
        let mut w = Writer::with_capacity(36 + self.arg.len() + writes + fds + deliveries);
        w.u32(IOCTL_VERSION).i32(self.status).bytes(&self.arg);
        w.u32(self.writes.len() as u32);
        for (addr, bytes) in &self.writes {
            w.u64(*addr).bytes(bytes);
        }
        w.files(
            &self.installs,
            &self.file_classes,
            &self.regular,
            &self.sockets,
        );
        w.u32(self.closes.len() as u32);
        for fd in &self.closes {
            w.u32(*fd);
        }
        w.u32(self.drain).u32(self.want_fds);
        w.u32(self.deliveries.len() as u32);
        for (buffer, id) in &self.deliveries {
            w.u64(*buffer).u64(*id);
        }
        w.0
    }

    pub fn decode(b: &[u8]) -> Result<Self, Errno> {
        Self::decode_with_arg(b, Vec::new())
    }

    // The request has been sent. Reuse its argument allocation for copyout.
    pub(crate) fn decode_with_arg(b: &[u8], mut arg: Vec<u8>) -> Result<Self, Errno> {
        let mut r = Reader::new(b);
        if r.u32()? != IOCTL_VERSION {
            return Err(EPROTO);
        }
        let status = r.i32()?;
        arg.clear();
        arg.extend_from_slice(r.bytes()?);
        let mut rep = IoctlReply {
            status,
            arg,
            writes: r.segments()?,
            ..Default::default()
        };
        for _ in 0..r.u32()? {
            rep.installs.push(r.u32()?);
            let class = r.u32()?;
            if !valid_class(class) {
                return Err(EPROTO);
            }
            rep.file_classes.push(class);
            rep.regular.push(decode_regular(&mut r, class)?);
            rep.sockets.push(decode_socket(&mut r, class)?);
        }
        rep.closes = r.descriptors()?;
        rep.drain = r.u32()?;
        rep.want_fds = r.u32()?;
        for _ in 0..r.u32()? {
            rep.deliveries.push((r.u64()?, r.u64()?));
        }
        rep.validate()?;
        if r.remaining() != 0 {
            return Err(EPROTO);
        }
        Ok(rep)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn socket_receipt_codec_requires_exact_class_and_rejects_trailing_or_missing_bytes() {
        let receipt = aim_storage::socket_inode::Receipt {
            identity: aim_storage::socket_inode::Identity {
                inode: 23u64.wrapping_mul(0x9e3779b97f4a7c15).rotate_left(23),
                cookie: 23,
            },
            generation: [3; 16],
        };
        let mut io = Ioctl {
            fds: vec![7],
            file_classes: vec![crate::socket_scm::CLASS],
            regular: vec![None],
            sockets: vec![Some(receipt)],
            ..Default::default()
        };
        assert_eq!(Ioctl::decode(&io.encode()).unwrap(), io);
        let previous = vec![0xff; 512];
        let storage = previous.as_ptr();
        let encoded = io.encode_into(previous, io.reserved.iter().copied());
        assert_eq!(encoded.as_ptr(), storage);
        assert_eq!(encoded, io.encode());
        let empty = Ioctl::default();
        assert_eq!(
            empty.encode_into(encoded, std::iter::empty()),
            empty.encode()
        );
        let mut reply = IoctlReply {
            installs: vec![9],
            file_classes: vec![crate::socket_scm::CLASS],
            regular: vec![None],
            sockets: vec![Some(receipt)],
            ..Default::default()
        };
        assert_eq!(IoctlReply::decode(&reply.encode()).unwrap(), reply);
        let mut bytes = reply.encode();
        bytes.push(0);
        assert_eq!(IoctlReply::decode(&bytes), Err(EPROTO));
        let mut bytes = io.encode();
        bytes.push(0);
        assert_eq!(Ioctl::decode(&bytes), Err(EPROTO));
        io.sockets[0] = None;
        assert_eq!(io.validate(), Err(EPROTO));
        assert!(Ioctl::decode(&io.encode()).is_err());
        reply.file_classes[0] = 0;
        assert_eq!(reply.validate(), Err(EPROTO));
        reply.file_classes[0] = 99;
        assert_eq!(reply.validate(), Err(EPROTO));
    }
    #[test]
    fn regular_receipts_preserve_one_guest_fd_and_reject_missing_or_foreign_metadata() {
        let metadata = RegularMetadata {
            flags: 2,
            uid: 1000,
            gid: 1001,
            identity: [7; 36],
            writer: true,
        };
        let mut io = Ioctl {
            fds: vec![5],
            file_classes: vec![crate::regular_file::CLASS],
            regular: vec![Some(metadata.clone())],
            sockets: vec![None],
            ..Default::default()
        };
        assert!(io.validate().is_ok());
        let decoded = Ioctl::decode(&io.encode()).unwrap();
        assert_eq!(decoded, io);
        assert_eq!(decoded.fds, vec![5]);
        io.regular[0] = None;
        assert_eq!(io.validate(), Err(EPROTO));
        io.regular[0] = Some(metadata);
        io.file_classes[0] = 0;
        assert_eq!(io.validate(), Err(EPROTO));
    }
    #[test]
    fn existing_path_class_round_trips_and_version_three_is_rejected() {
        let io = Ioctl {
            fds: vec![7],
            file_classes: vec![crate::path_file::CLASS],
            regular: vec![None],
            sockets: vec![None],
            ..Default::default()
        };
        assert_eq!(Ioctl::decode(&io.encode()).unwrap(), io);
        let reply = IoctlReply {
            installs: vec![7],
            file_classes: vec![crate::path_file::CLASS],
            regular: vec![None],
            sockets: vec![None],
            ..Default::default()
        };
        assert_eq!(IoctlReply::decode(&reply.encode()).unwrap(), reply);
        let mut old = io.encode();
        old[..4].copy_from_slice(&3u32.to_le_bytes());
        assert_eq!(Ioctl::decode(&old), Err(EPROTO));
        let mut old = reply.encode();
        old[..4].copy_from_slice(&3u32.to_le_bytes());
        assert_eq!(IoctlReply::decode(&old), Err(EPROTO));
    }
    #[test]
    fn bounded_lists_reject_missing_data() {
        for count in [1u32, u32::MAX] {
            let bytes = count.to_le_bytes();
            assert_eq!(Reader::new(&bytes).descriptors(), Err(EPROTO));
            assert_eq!(Reader::new(&bytes).segments::<Vec<u8>>(), Err(EPROTO));
        }
        let mut w = Writer::default();
        w.u32(1).u64(123).u32(4).u32(17);
        for end in 0..w.0.len() {
            assert_eq!(Reader::new(&w.0[..end]).segments::<Vec<u8>>(), Err(EPROTO));
        }
    }

    #[test]
    fn ioctl_round_trips() {
        let io = Ioctl {
            cmd: 0xc030_6201,
            arg: vec![1; 48],
            segments: vec![(0x1000, vec![2; 12]), (0x2000, vec![])],
            fds: vec![3, 4],
            file_classes: vec![0, 0],
            regular: vec![None, None],
            sockets: vec![None, None],
            reserved: (9..17).collect(),
            grow: true,
        };
        assert_eq!(Ioctl::decode(&io.encode()).unwrap(), io);
        let rep = IoctlReply {
            status: 4,
            arg: vec![5; 4],
            writes: vec![(0x3000, vec![6; 8])],
            installs: vec![9],
            file_classes: vec![0],
            regular: vec![None],
            sockets: vec![None],
            closes: vec![7],
            drain: 1,
            want_fds: 12,
            deliveries: vec![(0x4000, 123)],
        };
        assert_eq!(IoctlReply::decode(&rep.encode()).unwrap(), rep);
        let storage = io.arg.as_ptr();
        let reused = IoctlReply::decode_with_arg(&rep.encode(), io.arg).unwrap();
        assert_eq!(reused.arg.as_ptr(), storage);
        assert_eq!(reused, rep);
        assert_eq!(Ioctl::decode(&[1, 2]), Err(EPROTO));
    }
    #[test]
    fn typed_capability_classes_are_versioned_and_unknown_classes_rejected() {
        let mut reply = IoctlReply {
            installs: vec![7],
            file_classes: vec![crate::proxy_file::CLASS],
            regular: vec![None],
            sockets: vec![None],
            ..Default::default()
        };
        assert_eq!(IoctlReply::decode(&reply.encode()).unwrap(), reply);
        reply.file_classes[0] = 99;
        assert_eq!(IoctlReply::decode(&reply.encode()), Err(EPROTO));
        let mut legacy = reply.encode();
        legacy[..4].copy_from_slice(&1u32.to_le_bytes());
        assert_eq!(IoctlReply::decode(&legacy), Err(EPROTO));
    }
}
