//! Sockets: AF_UNIX with Linux semantics on Darwin, AF_INET/AF_INET6
//! passed through with address and option translation, AF_NETLINK
//! (`netlink`) and AF_PACKET (`packet`) on the kernel's devices (`netif`).
//!
//! - **SEQPACKET** (Darwin has none for AF_UNIX) is a stream socket carrying
//!   frames: a 16-byte header (length, sender pid, uid, gid) and the
//!   payload. A receive returns one whole message (MSG_TRUNC when the buffer
//!   is short); EOF and POLLHUP come from the stream.
//! - **Datagram** sockets prefix each datagram with the same credentials
//!   header (magic instead of length), stripped on receive, since Darwin
//!   cannot attach SCM_CREDENTIALS. A datagram without it (from a host
//!   program) is delivered unchanged.
//! - **Credentials:** SCM_CREDENTIALS (with SO_PASSCRED) and SO_PEERCRED
//!   report guest identities: the sender's own for framed messages, the
//!   peer's shared process identity for stream peers
//!   (`docs/guest-init-contract.md` section 4).
//! - **Names:** filesystem paths go through the path map. Host paths can
//!   exceed Darwin's 104-byte `sun_path`, so bind/connect use the short name
//!   inside the directory, made the thread's working directory with
//!   `pthread_fchdir_np` for the call. Abstract names (leading NUL) are files
//!   in a private directory. getsockname/getpeername return guest names.
//! - **Recognition across processes:** SEQPACKET and datagram sockets carry
//!   a marker (the SO_LINGER time, unused while lingering is off); sockets
//!   guest-init created are listed in `<runtime>/sockets`.
//! - **State Darwin has no place for** (SO_MARK, SO_BINDTODEVICE, a kept
//!   error, ...) is shared by the processes that hold the socket
//!   ([`State`]). SO_BINDTODEVICE also binds the host socket to
//!   the host interface behind the device (`IP_BOUND_IF`), and
//!   TCP_USER_TIMEOUT sets Darwin's `TCP_RXT_CONNDROPTIME` in seconds. A datagram socket
//!   connected to port 0 is connected to the discard port on the host.

use std::ffi::CString;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use aim_storage::socket_state::{Slot, SocketState, Values};

use super::fdtab::{self, Kind};
use crate::errno::{self, EAGAIN, EBADF, EINVAL};
use crate::sys::blocking;
use crate::vfs;

mod link_udp;
mod proc_table;
mod regular_scm;
pub(super) mod socket_inode;
mod socket_scm;
mod timeout;
mod traffic;
pub(super) use link_udp::deliver as deliver_link_udp;
pub(super) use proc_table::{
    Info as SocketInfo, SocketMetadata, TcpMetrics, UnixMetadata, metadata as proc_metadata,
    socket_identity as proc_socket_identity, table as proc_table, unix_metadata,
};
pub(crate) use socket_inode::allocate_inherited;
pub(crate) use socket_inode::install as install_socket_receipt;
pub(crate) use socket_inode::is_socket as is_socket_inode;
pub(crate) use socket_inode::stat as socket_inode_stat;
pub(crate) use socket_inode::with as with_socket_inode;
pub(crate) use socket_inode::{Export as SocketExport, export_pinned as export_socket_pinned};
pub(crate) use socket_scm::{Export as BinderSocketExport, export as export_binder_socket};
pub(crate) use socket_scm::{
    classify as classify_socket_scm, drain as drain_socket_carriers, init as init_socket_carriers,
    reset as reset_socket_scm,
};

mod address;
mod connection;
mod control;
mod create;
mod handover;
mod listener;
mod message;
mod multicast;
mod options;
mod parts;
mod peer;
mod query_options;
mod receive;
mod room;
mod send;
pub(super) mod shutdown_wait;

pub(super) use address::{Target, host_target_of_path, with_target};
#[cfg(test)]
use address::{escape, unescape};
use address::{header, is_abstract};
pub use connection::{accept4, bind, connect, getpeername, getsockname, listen, shutdown};
use control::IncomingControl;
pub(super) use create::size_buffers;
pub use create::{adopt, hidden_socket, socket, socketpair};
use create::{is_socket, send_whole};
pub(super) use handover::{Handover, receive_handover};
#[cfg(test)]
use message::recvmsg_one;
pub use message::{recvmmsg, recvmsg, sendmmsg, sendmsg};
pub(super) use options::rebind_devices;
pub use options::setsockopt;
use options::{IPPROTO_TCP, bind_host_interface, watch_devices};
pub use query_options::getsockopt;
pub(super) use query_options::{
    Kept, Pending, connect_failed, kept, pending_error, shut_directions, unconnected,
};
pub(super) use receive::fionread;
#[cfg(test)]
use receive::recv_exact;
use receive::{Received, receive, received_shut, recv, recvmsg_host, take_error};
pub use receive::{recvfrom, sendto};
pub(super) use room::full;
pub(super) use send::send_when_room;
#[cfg(test)]
use send::sendmsg_host;
use send::{
    dhcp_to_router, host_inet_name, host_recv_flags, iov_len, send, send_shut, stream_error,
    wait_connect,
};
pub(super) use shutdown_wait::changed_elsewhere;
use timeout::Deadline;

const L_AF_UNIX: u16 = 1;
const L_AF_INET: u16 = 2;
const L_AF_INET6: u16 = 10;
const L_AF_KEY: u16 = 15;
const PF_KEY_V2: u64 = 2;

const L_SOCK_STREAM: u64 = 1;
const L_SOCK_DGRAM: u64 = 2;
const L_SOCK_RAW: u64 = 3;
const L_SOCK_SEQPACKET: u64 = 5;
const L_SOCK_NONBLOCK: u64 = 0o4000;
const L_SOCK_CLOEXEC: u64 = 0o2000000;

/// `sizeof(struct sockaddr_storage)`.
const SOCKADDR_STORAGE: u32 = 128;

const EAFNOSUPPORT: i64 = 97;
pub(super) const ENOTSOCK: i64 = 88;
const EPROTONOSUPPORT: i64 = 93;
const ESOCKTNOSUPPORT: i64 = 94;
const ENOPROTOOPT: i64 = 92;
const EOPNOTSUPP: i64 = 95;

// Linux MSG_* flags.
const L_MSG_OOB: u64 = 1;
const L_MSG_PEEK: u64 = 2;
const L_MSG_DONTROUTE: u64 = 4;
const L_MSG_CTRUNC: i32 = 8;
const L_MSG_TRUNC: u64 = 0x20;
const L_MSG_DONTWAIT: u64 = 0x40;
const L_MSG_EOR: u64 = 0x80;
const L_MSG_WAITALL: u64 = 0x100;
const L_MSG_NOSIGNAL: u64 = 0x4000;
const L_MSG_ERRQUEUE: u64 = 0x2000;
const L_MSG_CMSG_CLOEXEC: u64 = 0x4000_0000;

const L_SOL_SOCKET: i32 = 1;
const L_SCM_RIGHTS: i32 = 1;
const L_SCM_CREDENTIALS: i32 = 2;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SockType {
    Stream,
    Dgram,
    SeqPacket,
    Raw,
}

/// What kind of socket a [`Sock`] is.
pub enum Family {
    Unix,
    Inet(InetOpts),
    Netlink(super::netlink::Socket),
    Packet(Arc<super::packet::Socket>),
}

/// An AF_INET/AF_INET6 socket.
#[derive(Default)]
pub struct InetOpts {
    bpf_groups: Mutex<Vec<String>>,
    domain: u32,
    protocol: u32,
    state: Arc<State>,
}

/// A socket's Linux state: an AF_UNIX socket's, or another family's.
pub struct Sock {
    pub ty: SockType,
    pub family: Family,
    pub(super) inode_allocation: Mutex<Option<aim_storage::socket_inode::Receipt>>,
    inet_owner: Mutex<Option<SocketMetadata>>,
    state: Arc<State>,
    /// Serializes framed receives, so one message is read whole.
    recv: Mutex<()>,
    /// An AF_UNIX datagram socket whose last datagram its peer refused.
    full: Mutex<Option<room::Full>>,
}

/// The state every holder of a socket shares, in its inode record's slot;
/// until it has a record, this process's own.
#[derive(Default)]
struct State {
    own: SocketState,
    shared: OnceLock<Slot>,
    /// The `shutdown` this process's waiters last looked at.
    seen: AtomicU32,
}

impl std::ops::Deref for State {
    type Target = SocketState;
    fn deref(&self) -> &SocketState {
        self.shared.get().map_or(&self.own, |slot| slot)
    }
}

impl std::ops::Deref for InetOpts {
    type Target = SocketState;
    fn deref(&self) -> &SocketState {
        &self.state
    }
}

impl InetOpts {
    /// The device it is bound to, or "".
    fn device_name(&self) -> String {
        String::from_utf8_lossy(&self.device.get().unwrap_or_default()).into_owned()
    }
}

impl std::ops::Deref for Sock {
    type Target = SocketState;
    fn deref(&self) -> &SocketState {
        &self.state
    }
}

impl Sock {
    /// An AF_INET or AF_INET6 datagram or raw socket, whose pending error
    /// `sock_poll` reports, and a receive returns, whatever is queued.
    pub(super) fn datagram(&self) -> bool {
        self.ty != SockType::Stream && matches!(self.family, Family::Inet(_))
    }

    /// An AF_UNIX datagram socket.
    pub(in crate::sys) fn unix_datagram(&self) -> bool {
        self.ty == SockType::Dgram && matches!(self.family, Family::Unix)
    }

    /// An AF_INET or AF_INET6 stream socket: TCP.
    pub(super) fn tcp(&self) -> bool {
        self.ty == SockType::Stream && matches!(self.family, Family::Inet(_))
    }

    /// An AF_UNIX stream or seqpacket socket.
    fn connection(&self) -> bool {
        self.ty != SockType::Dgram && matches!(self.family, Family::Unix)
    }

    /// Whether an error (`sk_err`) is kept that no call reported yet.
    pub(super) fn keeps_error(&self) -> bool {
        self.kept_error.load(Ordering::Relaxed) != 0
    }

    /// Whether both are the same socket, which a process can hold as
    /// several: one it sent to itself, say.
    pub(super) fn same(&self, other: &Sock) -> bool {
        self.is(other)
    }

    /// Whether `state` is the socket's.
    pub(super) fn is(&self, state: &SocketState) -> bool {
        std::ptr::eq::<SocketState>(&**self, state)
    }

    /// The AF_UNIX socket of host socket `fd`.
    fn new(fd: i32, ty: SockType) -> Arc<Sock> {
        let s = Sock::of(ty, Family::Unix);
        s.note_send_space(fd);
        s
    }

    fn note_send_space(&self, fd: i32) {
        if self.connection() {
            let size = get_int(fd, libc::SOL_SOCKET, libc::SO_SNDBUF).unwrap_or(0);
            self.send_space.store(size as u32, Ordering::Relaxed);
        }
    }

    /// Whether the peer closed with unread data, for which
    /// `unix_release_sock` sets this end's `sk_err` to ECONNRESET. `take`
    /// clears it, as `sock_error` does.
    fn peer_reset(&self, fd: i32, take: bool) -> bool {
        let size = self.send_space.load(Ordering::Relaxed);
        let reset = size != 0
            && get_int(fd, libc::SOL_SOCKET, libc::SO_SNDBUF)
                .is_some_and(|now| (now as u32) < size);
        if reset && take {
            return self.send_space.swap(0, Ordering::Relaxed) != 0;
        }
        reset
    }

    fn of(ty: SockType, family: Family) -> Arc<Sock> {
        let connection = matches!(
            (&ty, &family),
            (SockType::Stream, Family::Inet(_) | Family::Unix)
                | (SockType::SeqPacket, Family::Unix)
        );
        let state = match &family {
            Family::Inet(options) => options.state.clone(),
            _ => Arc::default(),
        };
        state.unconnected.store(connection, Ordering::Relaxed);
        Arc::new(Sock {
            ty,
            family,
            inode_allocation: Mutex::new(None),
            inet_owner: Mutex::new(None),
            state,
            recv: Mutex::new(()),
            full: Mutex::new(None),
        })
    }
}

/// Fork: a socket's Linux state.
pub(super) fn save_sock(s: &Sock, w: &mut super::fork_state::Writer) {
    w.u32(match s.ty {
        SockType::Stream => 0,
        SockType::Dgram => 1,
        SockType::SeqPacket => 2,
        SockType::Raw => 3,
    });
    w.opt(*s.inode_allocation.lock().unwrap(), |w, receipt| {
        w.bytes(&receipt.to_bytes())
    });
    w.opt(*s.inet_owner.lock().unwrap(), |w, owner| {
        w.u32(owner.uid);
        w.u64(owner.inode);
        w.u64(owner.cookie);
    });
    w.opt(s.state.shared.get(), |w, slot| w.u64(slot.index() as u64));
    if s.state.shared.get().is_none() {
        let values = s.values();
        values.fields.iter().for_each(|&v| w.u32(v));
        for name in values.names {
            w.opt(name, |w, name| w.bytes(&name));
        }
    }
    match &s.family {
        Family::Unix => w.u32(0),
        Family::Inet(o) => {
            w.u32(1);
            w.u32(o.domain);
            w.u32(o.protocol);
            w.bytes(o.bpf_groups.lock().unwrap().join("\n").as_bytes());
        }
        Family::Netlink(n) => {
            w.u32(2);
            n.save(w);
        }
        Family::Packet(p) => {
            w.u32(3);
            p.save(w);
        }
    }
}

pub(super) fn load_sock(r: &mut super::fork_state::Reader) -> Arc<Sock> {
    let ty = match r.u32() {
        0 => SockType::Stream,
        1 => SockType::Dgram,
        3 => SockType::Raw,
        _ => SockType::SeqPacket,
    };
    let inode_allocation = r.opt(|r| {
        aim_storage::socket_inode::Receipt::from_bytes(&r.bytes())
            .expect("trusted fork socket receipt encoding")
    });
    let inet_owner = r.opt(|r| SocketMetadata {
        fd: -1,
        uid: r.u32(),
        inode: r.u64(),
        cookie: r.u64(),
        local: None,
        peer: None,
        port_zero: false,
        tcp: None,
    });
    let slot = r.opt(|r| r.u64() as usize);
    let values = slot.is_none().then(|| Values {
        fields: std::array::from_fn(|_| r.u32()),
        names: std::array::from_fn(|_| r.opt(|r| r.bytes())),
    });
    let family = match r.u32() {
        1 => {
            let o = InetOpts {
                domain: r.u32(),
                protocol: r.u32(),
                ..InetOpts::default()
            };
            *o.bpf_groups.lock().unwrap() = String::from_utf8(r.bytes())
                .unwrap()
                .lines()
                .map(str::to_owned)
                .collect();
            Family::Inet(o)
        }
        2 => Family::Netlink(super::netlink::Socket::load(r)),
        3 => Family::Packet(super::packet::Socket::load(r)),
        _ => Family::Unix,
    };
    let s = Sock::of(ty, family);
    *s.inode_allocation.lock().unwrap() = inode_allocation;
    *s.inet_owner.lock().unwrap() = inet_owner;
    if let Some(slot) = slot {
        let slot = socket_inode::slot(slot).expect("a held socket's state");
        let _ = s.state.shared.set(slot);
    }
    if let Some(values) = values {
        s.set(&values);
    }
    s
}

/// In a fork child, which holds its parent's sockets too.
pub(super) fn after_fork_child() {
    for (_, kind) in fdtab::fds_where(|kind| matches!(kind, Kind::Sock(_))) {
        if let Kind::Sock(s) = kind
            && let Some(slot) = s.state.shared.get()
        {
            slot.inherit();
        }
    }
}

enum SocketPin<'a> {
    Owned(fdtab::Pinned),
    // read/write already captured guest authority; its alias is private (#1204).
    Borrowed(&'a fdtab::Pinned),
}
impl std::ops::Deref for SocketPin<'_> {
    type Target = fdtab::Pinned;
    fn deref(&self) -> &Self::Target {
        match self {
            Self::Owned(pin) => pin,
            Self::Borrowed(pin) => pin,
        }
    }
}
struct SocketInput<'a> {
    pin: SocketPin<'a>,
}
impl SocketInput<'static> {
    fn capture(fd: i32) -> Result<Self, i64> {
        let pin = fdtab::pin_guest(fd).map_err(|error| -(error as i64))?;
        Self::checked(SocketPin::Owned(pin))
    }
}
impl<'a> SocketInput<'a> {
    fn checked(pin: SocketPin<'a>) -> Result<Self, i64> {
        let input = Self { pin };
        if !input.pin.socket_allowed() {
            // `fdget` finds no O_PATH description.
            return Err(match input.pin.kind() {
                Some(Kind::Path(_)) => -(EBADF as i64),
                _ => -ENOTSOCK,
            });
        }
        // pin_guest checked S_IFSOCK and excluded typed owners before
        // handing us a stable duplicate. The public fd may already be gone.
        super::close_effects::observe_socket().map_err(|error| -(error as i64))?;
        Ok(input)
    }
    fn fd(&self) -> i32 {
        use std::os::fd::AsRawFd;
        self.pin.descriptor().as_raw_fd()
    }
}
/// State and raw descriptor come from the same retained open description.
fn any_sock(input: &SocketInput) -> Option<Arc<Sock>> {
    match input.pin.kind() {
        Some(Kind::Sock(socket)) => Some(socket.clone()),
        _ => None,
    }
}
fn sock(input: &SocketInput) -> Option<Arc<Sock>> {
    any_sock(input).filter(|socket| matches!(socket.family, Family::Unix))
}

// ---- recognition --------------------------------------------------------

const MARK_SEQPACKET: i32 = 0x5351;
const MARK_DGRAM: i32 = 0x4447;

fn set_int(fd: i32, level: i32, opt: i32, v: i32) {
    // SAFETY: setting an int option on a socket.
    unsafe { libc::setsockopt(fd, level, opt, (&v as *const i32).cast(), 4) };
}

fn get_int(fd: i32, level: i32, opt: i32) -> Option<i32> {
    let mut v = 0i32;
    let mut len = 4u32;
    // SAFETY: reading an int option.
    (unsafe { libc::getsockopt(fd, level, opt, (&mut v as *mut i32).cast(), &mut len) } == 0)
        .then_some(v)
}

fn mark(fd: i32, ty: SockType) {
    let l = libc::linger {
        l_onoff: 0,
        l_linger: match ty {
            SockType::SeqPacket => MARK_SEQPACKET,
            SockType::Dgram => MARK_DGRAM,
            SockType::Stream | SockType::Raw => return,
        },
    };
    // SAFETY: setting SO_LINGER (off) on our socket.
    unsafe {
        libc::setsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_LINGER,
            (&l as *const libc::linger).cast(),
            std::mem::size_of::<libc::linger>() as u32,
        )
    };
}

/// The `<runtime>/sockets` line (last one wins) for a socket name: its
/// guest path, guest type and passcred. guest-init binds by the short name
/// inside the directory, so a bare name matches a path's last component.
fn sockets_table(name: &str) -> Option<(String, SockType, bool)> {
    let text = std::fs::read_to_string(vfs::runtime_dir()?.join("sockets")).ok()?;
    let mut found = None;
    for line in text.lines() {
        let f: Vec<&str> = line.split('\t').collect();
        if f.len() < 5 {
            continue;
        }
        let short = !name.contains('/') && f[1].rsplit('/').next() == Some(name);
        if f[1] != name && !short {
            continue;
        }
        let ty = match f[2] {
            "seqpacket" => SockType::SeqPacket,
            "dgram" => SockType::Dgram,
            _ => SockType::Stream,
        };
        found = Some((f[1].to_string(), ty, f[4] == "passcred"));
    }
    found
}

/// A Linux AF_UNIX sockaddr for a guest path.
fn unix_addr(guest: &str) -> Vec<u8> {
    let mut v = L_AF_UNIX.to_le_bytes().to_vec();
    v.extend_from_slice(guest.as_bytes());
    v.push(0);
    v
}

use aim_storage::datagram_auth::RECEIVE_ROOM;

/// fchown on socket `fd` set its owner to `uid`, which, as Linux's
/// `sockfs_setattr` does, becomes the socket's uid (`sk_uid`) too.
pub(super) fn socket_chowned(fd: i32, uid: u32) {
    if let Some(Kind::Sock(s)) = fdtab::get(fd)
        && let Some(owner) = s.inet_owner.lock().unwrap().as_mut()
    {
        owner.uid = uid;
    }
}

// Stream reads consume no framing bytes before returning EINTR. A
// timed receive cannot be restarted with a new full timeout.
pub(super) fn can_pause_read(pin: &fdtab::Pinned) -> bool {
    use std::os::fd::AsRawFd;
    if !pin.socket_allowed()
        || !matches!(pin.kind(), Some(Kind::Sock(s)) if s.ty == SockType::Stream
            && matches!(s.family, Family::Unix | Family::Inet(_)))
    {
        return false;
    }
    let mut tv = libc::timeval {
        tv_sec: 0,
        tv_usec: 0,
    };
    let mut len = std::mem::size_of_val(&tv) as libc::socklen_t;
    // SAFETY: a pinned socket and a writable timeval.
    let rc = unsafe {
        libc::getsockopt(
            pin.descriptor().as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_RCVTIMEO,
            (&raw mut tv).cast(),
            &mut len,
        )
    };
    rc == 0 && tv.tv_sec == 0 && tv.tv_usec == 0
}

impl Sock {
    pub(super) fn stream(&self) -> bool {
        self.ty == SockType::Stream
    }
    /// A SOCK_SEQPACKET one, whose records the layer frames on a stream.
    pub(super) fn framed(&self) -> bool {
        self.ty == SockType::SeqPacket
    }
}

/// read/readv on a socket with Linux state (a plain host read, accounted,
/// for AF_INET options).
pub(super) fn read_pinned(pin: &fdtab::Pinned, iov: &[libc::iovec]) -> Option<i64> {
    let input = match SocketInput::checked(SocketPin::Borrowed(pin)) {
        Ok(input) => input,
        Err(error) => return Some(error),
    };
    let s = any_sock(&input)?;
    // Linux sock_read_iter returns before receiving when the iovec is empty.
    if iov_len(iov) == 0 {
        return Some(0);
    }
    if let Family::Inet(o) = &s.family
        && s.ty != SockType::Dgram
        && !o.icmp4.load(Ordering::Relaxed)
        && !o.link_udp.load(Ordering::Relaxed)
        && !received_shut(&s)
        && !s.connect_failed.load(Ordering::Relaxed)
    {
        // A raw socket's read is `raw_recvmsg`'s.
        if s.datagram()
            && let Err(error) = take_error(&s, input.fd())
        {
            return Some(error);
        }
        // SAFETY: the guest's iovec buffers.
        let r = errno::check(
            unsafe { blocking::readv(input.fd(), iov.as_ptr(), iov.len() as i32) } as i64,
        );
        traffic::account(&s, input.fd(), false, r, None);
        return Some(r);
    }
    Some(match recv(&input, iov, false, 0, 0) {
        Ok(r) => r.n,
        Err(e) => e,
    })
}

/// write/writev on a socket with Linux state (a plain host write,
/// accounted, for AF_INET options, but for DHCP to the virtual router).
pub(super) fn write_pinned(pin: &fdtab::Pinned, iov: &[libc::iovec]) -> Option<i64> {
    let input = match SocketInput::checked(SocketPin::Borrowed(pin)) {
        Ok(input) => input,
        Err(error) => return Some(error),
    };
    let fd = input.fd();
    let s = any_sock(&input)?;
    if let Family::Inet(_) = &s.family {
        let write = || {
            if send_shut(&s, fd, false) {
                return -32;
            }
            dhcp_to_router(fd, &s, iov, None).unwrap_or_else(|| {
                // SAFETY: the guest's iovec buffers.
                errno::check(unsafe { blocking::writev(fd, iov.as_ptr(), iov.len() as i32) } as i64)
            })
        };
        let mut r = write();
        while r == -107 && s.tcp() {
            match wait_connect(fd, 0) {
                Ok(()) => r = write(),
                Err(error) => {
                    r = error;
                    break;
                }
            }
        }
        traffic::account(&s, fd, true, r, None);
        // A TCP write's `sk_stream_error`, as a send's without
        // MSG_NOSIGNAL.
        return Some(if s.tcp() {
            stream_error(&s, fd, r, 0)
        } else {
            r
        });
    }
    // A borrowed fd's send must not wait (`fdtab::pin_guest_write`).
    let flags = if pin.borrows_socket() {
        L_MSG_DONTWAIT
    } else {
        0
    };
    Some(send(&input, iov, None, None, flags))
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod hidden_net_boundary_tests;

#[cfg(test)]
mod path_scm_boundary_tests;

#[cfg(test)]
mod incoming_control_tests;
