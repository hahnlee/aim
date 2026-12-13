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
//!   peer pid's `<runtime>/identity/by-pid/<pid>` for stream peers
//!   (`docs/guest-init-contract.md` section 4).
//! - **Names:** filesystem paths go through the path map. Host paths can
//!   exceed Darwin's 104-byte `sun_path`, so bind/connect use the short name
//!   inside the directory, made the thread's working directory with
//!   `pthread_fchdir_np` for the call. Abstract names (leading NUL) are files
//!   in a private directory. getsockname/getpeername return guest names.
//! - **Recognition across processes:** SEQPACKET and datagram sockets carry
//!   a marker (the SO_LINGER time, unused while lingering is off); sockets
//!   guest-init created are listed in `<runtime>/sockets`.
//! - **Options Darwin has no place for:** an AF_INET/AF_INET6 socket given
//!   SO_MARK, SO_BINDTODEVICE or TCP_USER_TIMEOUT gets an entry holding
//!   them (`Family::Inet`); SO_BINDTODEVICE also binds the host socket to
//!   the host interface behind the device (`IP_BOUND_IF`), and
//!   TCP_USER_TIMEOUT sets Darwin's `TCP_RXT_CONNDROPTIME` in seconds. A datagram socket
//!   connected to port 0 is connected to the discard port on the host.

use std::ffi::CString;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use super::fdtab::{self, Kind};
use crate::errno::{self, EAGAIN, EBADF, EINVAL};
use crate::vfs;

mod link_udp;
mod proc_table;
mod regular_scm;
mod socket_inode;
mod socket_scm;
mod traffic;
pub(super) use link_udp::deliver as deliver_link_udp;
pub(super) use proc_table::{
    SocketMetadata, UnixMetadata, metadata as proc_metadata,
    socket_identity as proc_socket_identity, table as proc_table, unix_metadata,
};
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

const EAFNOSUPPORT: i64 = 97;
pub(super) const ENOTSOCK: i64 = 88;
const EPROTONOSUPPORT: i64 = 93;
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

/// SO_MARK, SO_BINDTODEVICE and IP_MULTICAST_ALL of an AF_INET/AF_INET6
/// socket, whether it is connected to port 0 (`datagram_to_port_zero`) or
/// to the virtual DHCP server (`connect_to_router`), whether it is an IPv4
/// ping socket (`recv_ping`), and whether a stream connect is in progress
/// (`reconnect`).
#[derive(Default)]
pub struct InetOpts {
    bpf_groups: Mutex<Vec<String>>,
    domain: u32,
    protocol: u32,
    mark: std::sync::atomic::AtomicU32,
    device: Mutex<String>,
    /// IP_MULTICAST_ALL cleared (Linux sets it on a new socket).
    multicast_own: AtomicBool,
    /// TCP_USER_TIMEOUT in milliseconds, as set.
    user_timeout: std::sync::atomic::AtomicU32,
    /// TCP_MAXSEG as set (`user_mss`; 0: none).
    user_mss: std::sync::atomic::AtomicU32,
    port_zero: AtomicBool,
    router: AtomicBool,
    /// A UDP receive queue on the virtual link, rather than the host network.
    link_udp: AtomicBool,
    /// SO_REUSEPORT as requested (host SO_REUSEADDR also enables it).
    reuseport: AtomicBool,
    icmp4: AtomicBool,
    /// Linux's `SS_CONNECTING`: a connect started (EINPROGRESS, or a
    /// blocking one interrupted) whose result no connect has reported yet.
    connecting: AtomicBool,
}

/// A socket's Linux state: an AF_UNIX socket's, or another family's.
pub struct Sock {
    pub ty: SockType,
    pub family: Family,
    pub(super) inode_allocation: Mutex<Option<aim_storage::socket_inode::Receipt>>,
    inet_owner: Mutex<Option<SocketMetadata>>,
    /// SO_PASSCRED: attach SCM_CREDENTIALS to received messages.
    passcred: AtomicBool,
    /// The receive timestamps asked for (SO_TIMESTAMP and SO_TIMESTAMPNS,
    /// old or new): `STAMP_*`.
    stamp: std::sync::atomic::AtomicU8,
    /// Serializes framed receives, so one message is read whole.
    recv: Mutex<()>,
    /// Listening (`TCP_LISTEN`): what SO_ACCEPTCONN reports, which Darwin
    /// does not answer for AF_UNIX.
    listening: AtomicBool,
    /// A TCP, AF_UNIX stream or AF_UNIX seqpacket socket that may still
    /// be unconnected: `TCP_CLOSE` with no shutdown, which `tcp_poll`,
    /// `unix_poll` and `unix_dgram_poll` report as EPOLLOUT | EPOLLHUP and
    /// Darwin as nothing. Cleared once its host socket is in another
    /// state, which it never returns to: a closed connection stays shut.
    unconnected: AtomicBool,
    /// The shutdowns of an unconnected TCP socket, which `inet_shutdown`
    /// records though it fails with ENOTCONN, where Darwin's records
    /// none: Linux's `sk_shutdown` how in the low two bits, above them a
    /// count of the calls, each of which wakes its waiters.
    shutdown: std::sync::atomic::AtomicU32,
    /// The error, a Linux errno, of a recvmmsg that had received messages
    /// already: `do_recvmmsg` writes it back to `sk_err`, for the next
    /// receive, send, SO_ERROR or poll to report.
    kept_error: std::sync::atomic::AtomicI32,
    /// An AF_UNIX datagram socket whose connected peer closed, which
    /// Darwin reports as an ECONNRESET socket error and Linux as no error
    /// at all: the next send without an address fails with ECONNREFUSED
    /// and disconnects it (`unix_dgram_sendmsg`).
    peer_gone: AtomicBool,
    /// Linux sockaddr of the local and peer names, when known.
    local: Mutex<Option<Vec<u8>>>,
    peer: Mutex<Option<Vec<u8>>>,
}

impl Sock {
    /// An AF_INET or AF_INET6 datagram or raw socket, whose pending error
    /// `sock_poll` reports, and a receive returns, whatever is queued.
    pub(super) fn datagram(&self) -> bool {
        self.ty != SockType::Stream && matches!(self.family, Family::Inet(_))
    }

    /// An AF_UNIX datagram socket.
    fn unix_datagram(&self) -> bool {
        self.ty == SockType::Dgram && matches!(self.family, Family::Unix)
    }

    /// An AF_INET or AF_INET6 stream socket: TCP.
    pub(super) fn tcp(&self) -> bool {
        self.ty == SockType::Stream && matches!(self.family, Family::Inet(_))
    }

    fn new(ty: SockType) -> Arc<Sock> {
        Sock::of(ty, Family::Unix)
    }

    fn of(ty: SockType, family: Family) -> Arc<Sock> {
        let connection = matches!(
            (&ty, &family),
            (SockType::Stream, Family::Inet(_) | Family::Unix)
                | (SockType::SeqPacket, Family::Unix)
        );
        Arc::new(Sock {
            ty,
            family,
            inode_allocation: Mutex::new(None),
            inet_owner: Mutex::new(None),
            passcred: AtomicBool::new(false),
            stamp: std::sync::atomic::AtomicU8::new(0),
            recv: Mutex::new(()),
            listening: AtomicBool::new(false),
            unconnected: AtomicBool::new(connection),
            shutdown: std::sync::atomic::AtomicU32::new(0),
            kept_error: std::sync::atomic::AtomicI32::new(0),
            peer_gone: AtomicBool::new(false),
            local: Mutex::new(None),
            peer: Mutex::new(None),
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
        w.bool(owner.probes_known);
    });
    w.bool(s.passcred.load(std::sync::atomic::Ordering::Relaxed));
    w.u32(s.stamp.load(Ordering::Relaxed) as u32);
    w.bool(s.listening.load(Ordering::Relaxed));
    w.u32(s.shutdown.load(Ordering::Relaxed));
    w.i32(s.kept_error.load(Ordering::Relaxed));
    w.bool(s.peer_gone.load(Ordering::Relaxed));
    w.opt(s.local.lock().unwrap().as_deref(), |w, a| w.bytes(a));
    w.opt(s.peer.lock().unwrap().as_deref(), |w, a| w.bytes(a));
    match &s.family {
        Family::Unix => w.u32(0),
        Family::Inet(o) => {
            w.u32(1);
            w.u32(o.domain);
            w.u32(o.protocol);
            w.bytes(o.bpf_groups.lock().unwrap().join("\n").as_bytes());
            w.u32(o.mark.load(Ordering::Relaxed));
            w.bytes(o.device.lock().unwrap().as_bytes());
            w.bool(o.port_zero.load(Ordering::Relaxed));
            w.bool(o.router.load(Ordering::Relaxed));
            w.bool(o.link_udp.load(Ordering::Relaxed));
            w.bool(o.reuseport.load(Ordering::Relaxed));
            w.bool(o.icmp4.load(Ordering::Relaxed));
            w.bool(o.multicast_own.load(Ordering::Relaxed));
            w.u32(o.user_timeout.load(Ordering::Relaxed));
            w.u32(o.user_mss.load(Ordering::Relaxed));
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
        probes_known: r.bool(),
    });
    let passcred = r.bool();
    let stamp = r.u32() as u8;
    let listening = r.bool();
    let shutdown = r.u32();
    let kept_error = r.i32();
    let peer_gone = r.bool();
    let local = r.opt(|r| r.bytes());
    let peer = r.opt(|r| r.bytes());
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
            o.mark.store(r.u32(), Ordering::Relaxed);
            *o.device.lock().unwrap() = String::from_utf8_lossy(&r.bytes()).into_owned();
            o.port_zero.store(r.bool(), Ordering::Relaxed);
            o.router.store(r.bool(), Ordering::Relaxed);
            o.link_udp.store(r.bool(), Ordering::Relaxed);
            o.reuseport.store(r.bool(), Ordering::Relaxed);
            o.icmp4.store(r.bool(), Ordering::Relaxed);
            o.multicast_own.store(r.bool(), Ordering::Relaxed);
            o.user_timeout.store(r.u32(), Ordering::Relaxed);
            o.user_mss.store(r.u32(), Ordering::Relaxed);
            Family::Inet(o)
        }
        2 => Family::Netlink(super::netlink::Socket::load(r)),
        3 => Family::Packet(super::packet::Socket::load(r)),
        _ => Family::Unix,
    };
    let s = Sock::of(ty, family);
    *s.inode_allocation.lock().unwrap() = inode_allocation;
    *s.inet_owner.lock().unwrap() = inet_owner;
    s.passcred.store(passcred, Ordering::Relaxed);
    s.stamp.store(stamp, Ordering::Relaxed);
    s.listening.store(listening, Ordering::Relaxed);
    s.shutdown.store(shutdown, Ordering::Relaxed);
    s.kept_error.store(kept_error, Ordering::Relaxed);
    s.peer_gone.store(peer_gone, Ordering::Relaxed);
    *s.local.lock().unwrap() = local;
    *s.peer.lock().unwrap() = peer;
    s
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
            return Err(-ENOTSOCK);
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

/// Recognize an inherited or transferred socket and retain its Linux state.
/// Creation ownership comes from its actual sockfs inode owner.
pub fn adopt(fd: i32) {
    if fdtab::get(fd).is_some()
        || super::fuse_device::is_typed(fd)
        || super::fuse_client::get(fd).is_some()
    {
        return;
    }
    let Some(host_ty) = get_int(fd, libc::SOL_SOCKET, libc::SO_TYPE) else {
        return;
    };
    let mut sa: libc::sockaddr_storage = unsafe { std::mem::zeroed() };
    let mut len = std::mem::size_of::<libc::sockaddr_storage>() as u32;
    // SAFETY: getsockname into local storage.
    if unsafe {
        libc::getsockname(
            fd,
            (&mut sa as *mut libc::sockaddr_storage).cast(),
            &mut len,
        )
    } < 0
    {
        return;
    }
    if matches!(sa.ss_family as i32, libc::AF_INET | libc::AF_INET6) {
        // Recognition retains transport state, never fabricates an inherited
        // socket's creation UID or its missing sockfs inode record (#1144).
        let ty = match host_ty {
            libc::SOCK_DGRAM => SockType::Dgram,
            libc::SOCK_RAW => SockType::Raw,
            _ => SockType::Stream,
        };
        let domain = if sa.ss_family as i32 == libc::AF_INET {
            2
        } else {
            10
        };
        let options = InetOpts {
            domain,
            protocol: host_protocol(fd) as u32,
            ..InetOpts::default()
        };
        let socket = Sock::of(ty, Family::Inet(options));
        fdtab::insert(fd, Kind::Sock(socket));
        return;
    }
    if sa.ss_family as i32 != libc::AF_UNIX {
        return;
    }
    if let Some(n) = netlink_of_host(&sa) {
        fdtab::insert(
            fd,
            Kind::Sock(Sock::of(SockType::Dgram, Family::Netlink(n))),
        );
        return;
    }
    let mut l = libc::linger {
        l_onoff: 0,
        l_linger: 0,
    };
    let mut ll = std::mem::size_of::<libc::linger>() as u32;
    // SAFETY: reading SO_LINGER into a local.
    unsafe {
        libc::getsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_LINGER,
            (&mut l as *mut libc::linger).cast(),
            &mut ll,
        )
    };
    let mut local = linux_addr_of_host(&sa, len);
    let listed = local
        .as_deref()
        .and_then(unix_path_of)
        .and_then(|n| sockets_table(&n));
    if let Some((guest, ..)) = &listed {
        local = Some(unix_addr(guest));
    }
    if l.l_linger == aim_sync_file::MARK {
        super::sync_file::adopt(fd);
        return;
    }
    if l.l_linger == super::evdev::MARK {
        super::evdev::adopt(fd);
        return;
    }
    let passcred = listed.as_ref().is_some_and(|l| l.2);
    let ty = match (l.l_linger, &listed) {
        (MARK_SEQPACKET, _) => SockType::SeqPacket,
        (MARK_DGRAM, _) => SockType::Dgram,
        (_, Some((_, t, _))) => *t,
        _ if host_ty == libc::SOCK_DGRAM => SockType::Dgram,
        _ => SockType::Stream,
    };
    let s = Sock::new(ty);
    s.passcred.store(passcred, Ordering::Relaxed);
    *s.local.lock().unwrap() = local;
    fdtab::insert(fd, Kind::Sock(s));
}

/// A netlink socket's state from its host name: a name in the netlink
/// directory (or its last component, when it was bound relative to it).
fn netlink_of_host(sa: &libc::sockaddr_storage) -> Option<super::netlink::Socket> {
    // SAFETY: an AF_UNIX address.
    let sun = unsafe { &*(sa as *const libc::sockaddr_storage as *const libc::sockaddr_un) };
    let path: Vec<u8> = sun
        .sun_path
        .iter()
        .take_while(|&&c| c != 0)
        .map(|&c| c as u8)
        .collect();
    let path = Path::new(std::ffi::OsStr::from_bytes(&path));
    super::netlink::adopt(path.file_name()?)
}

// ---- credentials ---------------------------------------------------------

/// Linux `struct ucred`.
#[derive(Clone, Copy, Default)]
struct Cred {
    pid: i32,
    uid: u32,
    gid: u32,
}

/// The guest identity of host process `pid` (`sys::cred`, from the
/// process table; this process's own for itself).
fn cred_of(pid: i32) -> Cred {
    let c = super::cred::peer(pid);
    Cred {
        pid: super::pidns::guest_pid(c.pid).unwrap_or(0),
        uid: c.uid,
        gid: c.gid,
    }
}

fn own_cred() -> Cred {
    cred_of(super::process::getpid() as i32)
}

fn peer_cred(fd: i32) -> Option<Cred> {
    Some(cred_of(get_int(fd, 0, libc::LOCAL_PEERPID)?))
}

const FRAME: usize = 16;
const DGRAM_MAGIC: u32 = 0x5243_584c; // "LXCR"

fn header(first: u32, c: Cred) -> [u8; FRAME] {
    let mut h = [0u8; FRAME];
    h[0..4].copy_from_slice(&first.to_le_bytes());
    h[4..8].copy_from_slice(&c.pid.to_le_bytes());
    h[8..12].copy_from_slice(&c.uid.to_le_bytes());
    h[12..16].copy_from_slice(&c.gid.to_le_bytes());
    h
}

fn parse_header(h: &[u8; FRAME]) -> (u32, Cred) {
    let w = |i: usize| u32::from_le_bytes(h[i..i + 4].try_into().unwrap());
    (
        w(0),
        Cred {
            pid: w(4) as i32,
            uid: w(8),
            gid: w(12),
        },
    )
}

// ---- addresses ------------------------------------------------------------

unsafe extern "C" {
    /// Sets the calling thread's working directory; -1 returns it to the
    /// process's.
    fn pthread_fchdir_np(fd: libc::c_int) -> libc::c_int;
}

/// Where an address points on the host.
pub(super) enum Target {
    /// A ready Darwin sockaddr.
    Host(Vec<u8>),
    /// An AF_UNIX name relative to a directory.
    UnixAt { dir: PathBuf, name: Vec<u8> },
    /// An AF_UNIX address with no name (Linux autobind).
    Unnamed,
}

fn sun(name: &[u8]) -> Vec<u8> {
    let mut v = vec![0u8; std::mem::size_of::<libc::sockaddr_un>()];
    v[0] = v.len() as u8;
    v[1] = libc::AF_UNIX as u8;
    v[2..2 + name.len()].copy_from_slice(name);
    v
}

/// Run `f` with the host sockaddr of `t`.
pub(super) fn with_target(t: &Target, f: impl FnOnce(*const libc::sockaddr, u32) -> i64) -> i64 {
    match t {
        Target::Host(sa) => f(sa.as_ptr().cast(), sa.len() as u32),
        Target::Unnamed => -(EINVAL as i64),
        Target::UnixAt { dir, name } => {
            let Ok(c) = CString::new(dir.as_os_str().as_bytes()) else {
                return -(EINVAL as i64);
            };
            // SAFETY: a directory fd made this thread's cwd for one call,
            // then restored.
            unsafe {
                let dfd = libc::open(
                    c.as_ptr(),
                    libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
                );
                if dfd < 0 {
                    return -(errno::last() as i64);
                }
                if pthread_fchdir_np(dfd) != 0 {
                    let e = errno::last();
                    libc::close(dfd);
                    return -(e as i64);
                }
                let sa = sun(name);
                let r = f(sa.as_ptr().cast(), sa.len() as u32);
                let e = errno::last();
                pthread_fchdir_np(-1);
                libc::close(dfd);
                if r < 0 { -(e as i64) } else { r }
            }
        }
    }
}

/// Directory holding abstract-namespace sockets: one per guest instance.
fn abstract_dir() -> PathBuf {
    let d = match vfs::runtime_dir() {
        Some(r) => r.join("abstract"),
        None => {
            use sha2::Digest;
            let h = sha2::Sha256::digest(vfs::root().as_os_str().as_bytes());
            let tag: String = h[..6].iter().map(|b| format!("{b:02x}")).collect();
            // SAFETY: trivial.
            std::env::temp_dir().join(format!("linux-abi-abstract-{}-{tag}", unsafe {
                libc::getuid()
            }))
        }
    };
    let _ = std::fs::create_dir_all(&d);
    d
}

fn escape(name: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    for &b in name {
        if b.is_ascii_alphanumeric() || b"._-".contains(&b) {
            out.push(b);
        } else {
            out.extend_from_slice(format!("%{b:02x}").as_bytes());
        }
    }
    if out.len() > 100 {
        use sha2::Digest;
        let h = sha2::Sha256::digest(name);
        out = h
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>()
            .into_bytes();
    }
    out
}

fn unescape(name: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < name.len() {
        if name[i] == b'%'
            && i + 2 < name.len()
            && let Ok(v) =
                u8::from_str_radix(std::str::from_utf8(&name[i + 1..i + 3]).unwrap_or(""), 16)
        {
            out.push(v);
            i += 3;
        } else {
            out.push(name[i]);
            i += 1;
        }
    }
    out
}

pub(super) fn host_target_of_path(host: &Path) -> Target {
    let bytes = host.as_os_str().as_bytes();
    if bytes.len() < 104 {
        return Target::Host(sun(bytes));
    }
    Target::UnixAt {
        dir: host.parent().map(Path::to_path_buf).unwrap_or_default(),
        name: host
            .file_name()
            .map(|n| n.as_bytes().to_vec())
            .unwrap_or_default(),
    }
}

/// Whether `addr` is an AF_INET6 address for an AF_INET socket, which
/// Linux refuses with EAFNOSUPPORT (Darwin: EINVAL). libcore relies on it:
/// it tries a v4-mapped IPv6 address first and falls back to AF_INET on
/// that errno.
fn family_mismatch(fd: i32, addr: &[u8]) -> bool {
    if addr.len() < 2 || u16::from_le_bytes([addr[0], addr[1]]) != L_AF_INET6 {
        return false;
    }
    let mut sa: libc::sockaddr_storage = unsafe { std::mem::zeroed() };
    let mut len = std::mem::size_of::<libc::sockaddr_storage>() as u32;
    // SAFETY: getsockname into local storage.
    unsafe {
        libc::getsockname(
            fd,
            (&mut sa as *mut libc::sockaddr_storage).cast(),
            &mut len,
        )
    };
    sa.ss_family as i32 == libc::AF_INET
}

/// Translate a guest sockaddr. `bind`: the last path component is not
/// followed. Returns the target and the guest name to remember.
/// unix(7): binding a path makes a socket file in its directory
/// (`vfs_mknod`: write and search on the directory), and connecting or
/// sending to one needs write permission on it (`unix_find_bsd`).
fn path_socket_permission(
    r: &vfs::Resolved,
    bind: bool,
    id: &super::cred::Identity,
) -> Result<(), errno::Errno> {
    if !super::attrs::recording() {
        return Ok(());
    }
    let (stat, want) = if bind {
        (super::fs::stat_resolved_parent(r), 3)
    } else {
        (
            super::fs::stat_resolved(r, true).map_err(|error| (-error) as errno::Errno),
            2,
        )
    };
    let stat = match stat {
        Ok(stat) => stat,
        // A missing socket file is the connect's own ENOENT.
        Err(errno::ENOENT) if !bind => return Ok(()),
        Err(error) => return Err(error),
    };
    if super::attrs::permits(&stat, want, id, super::attrs::FS) {
        Ok(())
    } else {
        Err(errno::EACCES)
    }
}

/// A socket file a guest bound belongs to it (`unix_bind_bsd`: mode
/// `0777 & ~umask`, the binder's fs ids).
fn record_bound(name: &[u8]) -> Result<(), errno::Errno> {
    if !super::attrs::recording() {
        return Ok(());
    }
    if name.get(..2) != Some(&L_AF_UNIX.to_le_bytes()[..]) {
        return Ok(());
    }
    let Some(guest) = unix_path_of(name) else {
        return Ok(());
    };
    let r = vfs::resolve(vfs::LINUX_AT_FDCWD, guest.as_bytes(), false)?;
    super::attrs::created(
        super::attrs::Host::Path(&r.host),
        || r.guest.clone(),
        Some(0o777 & !super::pstate::current_umask()),
    )
}

fn target_of(ptr: u64, len: u32, bind: bool) -> Result<(Target, Vec<u8>), i64> {
    if ptr == 0 || !(2..=128).contains(&len) {
        return Err(-(EINVAL as i64));
    }
    // SAFETY: guest sockaddr of `len` bytes.
    let g = user_try!(crate::sys::user_memory::read_exact(ptr, len as usize));
    let fam = u16::from_le_bytes([g[0], g[1]]);
    match fam {
        L_AF_UNIX => {
            let path = &g[2..];
            if path.is_empty() {
                return Ok((Target::Unnamed, g));
            }
            if path[0] == 0 {
                let name = escape(&path[1..]);
                return Ok((
                    Target::UnixAt {
                        dir: abstract_dir(),
                        name,
                    },
                    g,
                ));
            }
            let end = path.iter().position(|&c| c == 0).unwrap_or(path.len());
            let id = super::cred::current();
            let search = |directory: &str, known: Option<&libc::stat>| {
                super::attrs::search(directory, &id, super::attrs::FS, known)
            };
            // bind makes the socket's inode.
            let r = if bind {
                vfs::resolve_checked_new(vfs::LINUX_AT_FDCWD, &path[..end], false, search)
            } else {
                vfs::resolve_checked(vfs::LINUX_AT_FDCWD, &path[..end], true, search)
            }
            .map_err(|e| -(e as i64))?;
            if bind && r.read_only() {
                return Err(-(libc::EROFS as i64));
            }
            path_socket_permission(&r, bind, &id).map_err(|e| -(e as i64))?;
            let host = PathBuf::from(std::ffi::OsStr::from_bytes(r.host.as_bytes()));
            let mut name = (L_AF_UNIX).to_le_bytes().to_vec();
            name.extend_from_slice(r.guest.as_bytes());
            name.push(0);
            Ok((host_target_of_path(&host), name))
        }
        L_AF_INET if len >= 16 => {
            let mut h = g[..16].to_vec();
            h[0] = 16;
            h[1] = libc::AF_INET as u8;
            Ok((Target::Host(h), g))
        }
        L_AF_INET6 if len >= 24 => {
            let mut h = vec![0u8; 28];
            h[..len.min(28) as usize].copy_from_slice(&g[..len.min(28) as usize]);
            h[0] = 28;
            h[1] = libc::AF_INET6 as u8;
            // A guest address on eth0 is the Mac's to the host (`nat66`).
            super::nat66::translate(&mut h, super::nat66::to_host);
            Ok((Target::Host(h), g))
        }
        L_AF_INET | L_AF_INET6 => Err(-(EINVAL as i64)),
        _ => Err(-EAFNOSUPPORT),
    }
}

/// Whether a Linux sockaddr is an AF_UNIX abstract name.
fn is_abstract(addr: &[u8]) -> bool {
    addr.len() > 2 && addr[..2] == L_AF_UNIX.to_le_bytes() && addr[2] == 0
}

/// Guest path of a Linux AF_UNIX sockaddr with a filesystem name.
fn unix_path_of(addr: &[u8]) -> Option<String> {
    let p = addr.get(2..)?;
    if p.first().is_none_or(|&c| c == 0) {
        return None;
    }
    let end = p.iter().position(|&c| c == 0).unwrap_or(p.len());
    Some(String::from_utf8_lossy(&p[..end]).into_owned())
}

/// A Linux sockaddr for a host one.
fn linux_addr_of_host(sa: &libc::sockaddr_storage, len: u32) -> Option<Vec<u8>> {
    // SAFETY: viewing the storage the kernel filled.
    let raw = unsafe {
        std::slice::from_raw_parts(
            (sa as *const libc::sockaddr_storage).cast::<u8>(),
            (len as usize).min(std::mem::size_of::<libc::sockaddr_storage>()),
        )
    };
    if raw.len() < 2 {
        return Some(L_AF_UNIX.to_le_bytes().to_vec());
    }
    let (fam, rest) = (raw[1] as i32, &raw[2..]);
    let lfam = match fam {
        libc::AF_UNIX => L_AF_UNIX,
        libc::AF_INET => L_AF_INET,
        libc::AF_INET6 => L_AF_INET6,
        _ => return None,
    };
    let mut out = lfam.to_le_bytes().to_vec();
    if fam != libc::AF_UNIX {
        out.extend_from_slice(rest);
        if fam == libc::AF_INET6 {
            // The Mac's address is the guest's own on eth0 (`nat66`).
            super::nat66::translate(&mut out, super::nat66::to_guest);
        }
        return Some(out);
    }
    let end = rest.iter().position(|&c| c == 0).unwrap_or(rest.len());
    let path = std::ffi::OsStr::from_bytes(&rest[..end]);
    if path.is_empty() {
        return Some(out);
    }
    let host = Path::new(path);
    let adir = abstract_dir();
    if let Ok(name) = host.strip_prefix(&adir) {
        out.push(0);
        out.extend_from_slice(&unescape(name.as_os_str().as_bytes()));
        return Some(out);
    }
    match vfs::guest_path_of_host(host) {
        Some(g) if host.is_absolute() => out.extend_from_slice(g.as_bytes()),
        _ => out.extend_from_slice(path.as_bytes()),
    }
    out.push(0);
    Some(out)
}

/// Store a Linux sockaddr into guest (addr, *addrlen), Linux-style: the
/// length written back is the full length even when truncated.
fn put_addr(addr: &[u8], out: u64, outlen: u64) -> Result<(), i32> {
    // SAFETY: guest socklen_t and buffer of that many bytes.
    {
        let cap = user_read!(outlen, u32) as usize;
        user_try!(unsafe {
            crate::sys::user_memory::copy_bytes(
                addr.as_ptr() as *const u8,
                out as *mut u8,
                cap.min(addr.len()),
            )
        });
        user_write!(outlen, u32, addr.len() as u32);
    }
    Ok(())
}

// ---- socket lifecycle -----------------------------------------------------

fn new_host_socket(domain: i32, ty: i32) -> Result<i32, i64> {
    // SAFETY: plain socket.
    let fd = unsafe { libc::socket(domain, ty, 0) };
    if fd < 0 {
        return Err(-(errno::last() as i64));
    }
    set_int(fd, libc::SOL_SOCKET, libc::SO_NOSIGPIPE, 1);
    Ok(fd)
}

/// Linux's default buffers (net.core.[rw]mem_default); Darwin's AF_UNIX
/// defaults (2 KiB datagrams, 8 KiB streams) are too small for logd.
const BUFFER: i32 = 212_992;

/// Give a host datagram socket Linux's default buffers.
pub(super) fn size_buffers(fd: i32) {
    set_int(fd, libc::SOL_SOCKET, libc::SO_SNDBUF, BUFFER);
    set_int(fd, libc::SOL_SOCKET, libc::SO_RCVBUF, BUFFER);
}

fn setup_unix(fd: i32, ty: SockType) {
    if ty != SockType::Stream {
        size_buffers(fd);
        mark(fd, ty);
    }
}

fn unix_type(t: u64) -> Result<(SockType, i32), i64> {
    Ok(match t {
        L_SOCK_STREAM => (SockType::Stream, libc::SOCK_STREAM),
        L_SOCK_DGRAM => (SockType::Dgram, libc::SOCK_DGRAM),
        L_SOCK_SEQPACKET => (SockType::SeqPacket, libc::SOCK_STREAM),
        _ => return Err(-EPROTONOSUPPORT),
    })
}

pub fn socket(a: [u64; 6]) -> i64 {
    let (domain, ty, proto) = (a[0] as u16, a[1], a[2]);
    let (nonblock, cloexec) = (ty & L_SOCK_NONBLOCK != 0, ty & L_SOCK_CLOEXEC != 0);
    let base = ty & 0xf;
    let fd = match domain {
        L_AF_UNIX => {
            if proto != 0 {
                return -EPROTONOSUPPORT;
            }
            let (st, host_ty) = match unix_type(base) {
                Ok(t) => t,
                Err(e) => return e,
            };
            let fd = match new_host_socket(libc::AF_UNIX, host_ty) {
                Ok(fd) => fd,
                Err(e) => return e,
            };
            setup_unix(fd, st);
            fdtab::insert(fd, Kind::Sock(Sock::new(st)));
            fd
        }
        L_AF_INET | L_AF_INET6 => {
            let host_ty = match base {
                L_SOCK_STREAM => libc::SOCK_STREAM,
                L_SOCK_DGRAM => libc::SOCK_DGRAM,
                L_SOCK_RAW => libc::SOCK_RAW,
                _ => return -EPROTONOSUPPORT,
            };
            let d = if domain == L_AF_INET {
                libc::AF_INET
            } else {
                libc::AF_INET6
            };
            // SAFETY: plain socket with the guest's protocol number (IPPROTO
            // values agree).
            let fd = unsafe { libc::socket(d, host_ty, proto as i32) };
            if fd < 0 {
                return -(errno::last() as i64);
            }
            if let Err(error) = super::bpf::socket_create() {
                unsafe {
                    libc::close(fd);
                }
                return -(error as i64);
            }
            set_int(fd, libc::SOL_SOCKET, libc::SO_NOSIGPIPE, 1);
            let groups = match super::bpf::socket_cgroup() {
                Ok(groups) => groups,
                Err(error) => {
                    unsafe {
                        libc::close(fd);
                    }
                    return -(error as i64);
                }
            };
            let o = InetOpts {
                domain: domain as u32,
                protocol: host_protocol(fd) as u32,
                bpf_groups: Mutex::new(groups),
                ..InetOpts::default()
            };
            o.icmp4.store(
                host_ty == libc::SOCK_DGRAM && d == libc::AF_INET && proto == IPPROTO_ICMP,
                Ordering::Relaxed,
            );
            let ty = match host_ty {
                libc::SOCK_STREAM => SockType::Stream,
                libc::SOCK_DGRAM => SockType::Dgram,
                _ => SockType::Raw,
            };
            let socket = Sock::of(ty, Family::Inet(o));
            if ty != SockType::Raw {
                match proc_table::created(fd) {
                    Ok(owner) => *socket.inet_owner.lock().unwrap() = Some(owner),
                    Err(error) => {
                        unsafe {
                            libc::close(fd);
                        }
                        return -(error as i64);
                    }
                }
            }
            fdtab::insert(fd, Kind::Sock(socket));
            fd
        }
        // PF_KEY: libbpf_android's synchronizeKernelRCU opens and closes
        // one for the synchronize_rcu() of its release, before it reads a
        // bpf map it swapped out. Map updates here are visible at once, so
        // the socket only has to exist; it is an unconnected datagram
        // socket, and no key management is offered through it.
        L_AF_KEY if base == L_SOCK_RAW && proto == PF_KEY_V2 => {
            let fd = match new_host_socket(libc::AF_UNIX, libc::SOCK_DGRAM) {
                Ok(fd) => fd,
                Err(e) => return e,
            };
            fdtab::insert(fd, Kind::Sock(Sock::new(SockType::Dgram)));
            fd
        }
        super::netlink::L_AF_NETLINK => {
            if base != L_SOCK_RAW && base != L_SOCK_DGRAM {
                return -94; // ESOCKTNOSUPPORT
            }
            let (fd, n) = match super::netlink::socket(base, proto) {
                Ok(s) => s,
                Err(e) => return e,
            };
            fdtab::insert(
                fd,
                Kind::Sock(Sock::of(SockType::Dgram, Family::Netlink(n))),
            );
            fd
        }
        super::packet::L_AF_PACKET => {
            let (fd, p) = match super::packet::socket(base, proto) {
                Ok(s) => s,
                Err(e) => return e,
            };
            fdtab::insert(fd, Kind::Sock(Sock::of(SockType::Dgram, Family::Packet(p))));
            fd
        }
        _ => return -EAFNOSUPPORT,
    };
    fdtab::set_flags(fd, nonblock, cloexec);
    if let Err(error) = socket_inode::allocated(fd) {
        fdtab::on_close(fd);
        unsafe {
            libc::close(fd);
        }
        return -(error as i64);
    }
    if let Err(error) = fdtab::publish_guest(fd) {
        fdtab::on_close(fd);
        unsafe {
            libc::close(fd);
        }
        return -(error as i64);
    }
    fd as i64
}

pub fn socketpair(a: [u64; 6]) -> i64 {
    let (domain, ty, sv) = (a[0] as u16, a[1], a[3]);
    if domain != L_AF_UNIX {
        return -EAFNOSUPPORT;
    }
    let (st, host_ty) = match unix_type(ty & 0xf) {
        Ok(t) => t,
        Err(e) => return e,
    };
    let mut fds = [0i32; 2];
    // The result is written under the fd lifecycle lock, which a fault
    // into a verified page must not need: fault `sv` in first.
    if let Err(error) = super::user_memory::prepare_write(sv, std::mem::size_of_val(&fds)) {
        return -(error as i64);
    }
    let txn = user_try!(super::shared_files::begin(false));
    // SAFETY: socketpair into a local array.
    if unsafe { libc::socketpair(libc::AF_UNIX, host_ty, 0, fds.as_mut_ptr()) } < 0 {
        return -(errno::last() as i64);
    }
    for fd in fds {
        set_int(fd, libc::SOL_SOCKET, libc::SO_NOSIGPIPE, 1);
        setup_unix(fd, st);
        fdtab::set_flags(fd, ty & L_SOCK_NONBLOCK != 0, ty & L_SOCK_CLOEXEC != 0);
        fdtab::insert(fd, Kind::Sock(Sock::new(st)));
        if let Err(error) = socket_inode::allocated(fd) {
            for fd in fds {
                fdtab::on_close(fd);
                unsafe {
                    libc::close(fd);
                }
            }
            return -(error as i64);
        }
    }
    super::shared_files::pair(txn, fds, sv)
}

/// Whether `fd` is a file the layer keeps as a host socket that is no
/// socket to the guest (eventfd, timerfd, evdev, sync_file, binder):
/// socket calls on it fail with ENOTSOCK, as on Linux.
pub fn hidden_socket(fd: i32) -> bool {
    matches!(
        fdtab::get(fd),
        Some(
            Kind::Event(_)
                | Kind::Timer(_)
                | Kind::Evdev(_)
                | Kind::SyncFile
                | Kind::Binder(_)
                | Kind::ProxyFile
        )
    )
}

fn is_socket(fd: i32) -> Result<(), i64> {
    if super::fuse_device::is_typed(fd) {
        return Err(-ENOTSOCK);
    }
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: fstat into a local buffer.
    if unsafe { libc::fstat(fd, &mut st) } < 0 {
        return Err(-(EBADF as i64));
    }
    if st.st_mode & libc::S_IFMT != libc::S_IFSOCK {
        return Err(-ENOTSOCK);
    }
    Ok(())
}

pub fn bind(a: [u64; 6]) -> i64 {
    let input = match SocketInput::capture(a[0] as i32) {
        Ok(input) => input,
        Err(error) => return error,
    };
    let fd = input.fd();
    if let Err(e) = is_socket(fd) {
        return e;
    }
    if let Some(s) = any_sock(&input)
        && let Family::Inet(o) = &s.family
        && s.ty != SockType::Raw
    {
        let length = a[2] as u32;
        if length < if o.domain == 2 { 16 } else { 24 } || length > 128 {
            return -(EINVAL as i64);
        }
        let address = user_try!(super::user_memory::read_exact(a[1], length as usize));
        // Fork saves socket state under descriptor lifecycle admission. BPF
        // can take that admission to open a program, so retain only a copy.
        let groups = o.bpf_groups.lock().unwrap().clone();
        if let Err(error) = super::bpf::socket_bind(
            &groups,
            o.domain,
            o.protocol,
            if s.ty == SockType::Stream { 1 } else { 2 },
            &address,
        ) {
            return -(error as i64);
        }
    }
    if let Some(s) = any_sock(&input) {
        match &s.family {
            Family::Netlink(n) => {
                return match super::netlink::parse_sockaddr(a[1], a[2] as u32) {
                    Ok((portid, groups)) => super::netlink::bind(n, portid, groups),
                    Err(e) => e,
                };
            }
            Family::Packet(p) => {
                return match super::packet::parse_sockaddr(a[1], a[2] as u32) {
                    Ok((proto, ifindex)) => super::packet::bind(p, proto, ifindex),
                    Err(e) => e,
                };
            }
            Family::Unix | Family::Inet(_) => {}
        }
    }
    let (t, name) = match target_of(a[1], a[2] as u32, true) {
        Ok(t) => t,
        Err(e) => return e,
    };
    if family_mismatch(fd, &name) {
        return -EAFNOSUPPORT;
    }
    if matches!(t, Target::Unnamed) {
        // Linux autobind: nothing to do for a Darwin AF_UNIX socket.
        return 0;
    }
    if let Some(r) = bind_on_link(&input, &name) {
        return r;
    }
    let bind_once = || {
        with_target(&t, |sa, len| {
            errno::check(unsafe { libc::bind(fd, sa, len) } as i64)
        })
    };
    let mut r = bind_once();
    if r == -98
        && is_abstract(&name)
        && let Target::UnixAt { dir, name } = &t
    {
        // A stale file of an abstract socket that was never unbound. A
        // datagram probe tells without queueing a connection: a live stream
        // socket answers EPROTOTYPE, a live datagram socket accepts, and a
        // file with no socket refuses.
        let probe = new_host_socket(libc::AF_UNIX, libc::SOCK_DGRAM).unwrap_or(-1);
        let c = with_target(&t, |sa, len| {
            errno::check(unsafe { libc::connect(probe, sa, len) } as i64)
        });
        // SAFETY: our probe socket.
        unsafe { libc::close(probe) };
        if c == -111 {
            let _ = std::fs::remove_file(dir.join(std::ffi::OsStr::from_bytes(name)));
            r = bind_once();
        }
    }
    if r == 0
        && let Err(error) = record_bound(&name)
    {
        return -(error as i64);
    }
    if r == 0
        && let Some(s) = sock(&input)
    {
        *s.local.lock().unwrap() = Some(name);
    }
    r
}

pub fn connect(a: [u64; 6]) -> i64 {
    let input = match SocketInput::capture(a[0] as i32) {
        Ok(input) => input,
        Err(error) => return error,
    };
    let fd = input.fd();
    if let Err(e) = is_socket(fd) {
        return e;
    }
    if let Some(s) = any_sock(&input) {
        match &s.family {
            Family::Netlink(n) => {
                if a[1] != 0 && a[2] >= 2
                    // SAFETY: the guest address contains at least its family.
                    && user_read!(a[1], u16) == 0
                {
                    return super::netlink::connect(n, None);
                }
                return match super::netlink::parse_sockaddr(a[1], a[2] as u32) {
                    Ok(dst) => super::netlink::connect(n, Some(dst)),
                    Err(e) => e,
                };
            }
            Family::Packet(_) => return -EOPNOTSUPP,
            Family::Unix | Family::Inet(_) => {}
        }
    }
    if a[1] != 0 && (2..=128).contains(&a[2]) {
        // SAFETY: a sockaddr of the checked length, as target_of reads below.
        let name = unsafe { std::slice::from_raw_parts(a[1] as *const u8, a[2] as usize) };
        if name[..2] == [0, 0] {
            if let Some(result) = connect_to_router(&input, name) {
                return result;
            }
            // `unix_dgram_connect` of AF_UNSPEC disconnects; Darwin's
            // connect does, then fails with EINVAL.
            if let Some(s) = any_sock(&input).filter(|s| s.unix_datagram()) {
                let unspec = libc::sockaddr {
                    sa_len: 2,
                    sa_family: libc::AF_UNSPEC as u8,
                    sa_data: [0; 14],
                };
                let connected = had_peer(&s, fd);
                // SAFETY: a sockaddr of ours, of its length.
                unsafe { libc::connect(fd, &unspec, 2) };
                s.peer_gone.store(false, Ordering::Relaxed);
                *s.peer.lock().unwrap() = None;
                if connected {
                    purge(&input);
                }
                return 0;
            }
        }
    }
    let (mut t, name) = match target_of(a[1], a[2] as u32, false) {
        Ok(t) => t,
        Err(e) => return e,
    };
    if family_mismatch(fd, &name) {
        return -EAFNOSUPPORT;
    }
    if let Some(r) = connect_to_router(&input, &name) {
        return r;
    }
    let unix_dgram = any_sock(&input).filter(|s| s.unix_datagram());
    let old_peer = unix_dgram
        .as_ref()
        .map(|s| (had_peer(s, fd), unix_peer(fd)));
    let zero_port = datagram_to_port_zero(fd, &mut t);
    let mut r = with_target(&t, |sa, len| {
        errno::check(unsafe { libc::connect(fd, sa, len) } as i64)
    });
    if let Some(s) = any_sock(&input)
        && let Family::Inet(o) = &s.family
        && matches!(s.ty, SockType::Stream)
    {
        r = reconnect(fd, o, r);
        if r == 0 {
            clamp_mss(fd, o);
        }
    }
    // A new peer: the one that closed is forgotten, and what an AF_UNIX
    // datagram socket queued from another one dropped
    // (`unix_dgram_connect`).
    if r == 0
        && let Some(s) = any_sock(&input)
    {
        s.peer_gone.store(false, Ordering::Relaxed);
        if let Some((true, old)) = old_peer
            && (old == 0 || unix_peer(fd) != old)
        {
            purge(&input);
        }
    }
    if r == -(libc::ENOENT as i64) && is_abstract(&name) {
        // An abstract name nobody bound: refused, not missing.
        r = -111;
    }
    if (r == 0 || r == -115)
        && let Some(s) = sock(&input)
    {
        *s.peer.lock().unwrap() = Some(name);
    }
    if r == 0 {
        match (any_sock(&input), zero_port) {
            (Some(s), _) => {
                if let Family::Inet(o) = &s.family {
                    o.port_zero.store(zero_port, Ordering::Relaxed);
                }
            }
            (None, _) => {}
        }
    }
    r
}

/// `inet_stream_connect`'s answer to a stream connect whose Darwin result
/// is `r`. Darwin answers a connect of a socket that is still connecting
/// with EALREADY, and of one connected since with EISCONN. Linux reports
/// the connection to the first connect after it (`SS_CONNECTING`): with 0
/// once established, and a blocking socket waits for it. A blocking
/// connect interrupted by a signal is such a repeat when it restarts, as
/// is libcore's retry of it after EINTR.
/// `tcp_connect_init`: the MSS the user set clamps the connection's.
fn clamp_mss(fd: i32, o: &InetOpts) {
    let user = o.user_mss.load(Ordering::Relaxed) as i32;
    if user != 0 && get_int(fd, libc::IPPROTO_TCP, libc::TCP_MAXSEG).is_some_and(|h| user < h) {
        // SAFETY: an int option on the host socket; Darwin takes no less
        // than its minmss less headers.
        unsafe {
            libc::setsockopt(
                fd,
                libc::IPPROTO_TCP,
                libc::TCP_MAXSEG,
                (&user as *const i32).cast(),
                4,
            )
        };
    }
}

fn reconnect(fd: i32, o: &InetOpts, r: i64) -> i64 {
    const EINTR: i64 = errno::EINTR as i64;
    const EINPROGRESS: i64 = errno::from_darwin(libc::EINPROGRESS) as i64;
    const EALREADY: i64 = errno::from_darwin(libc::EALREADY) as i64;
    const EISCONN: i64 = errno::from_darwin(libc::EISCONN) as i64;
    let connecting = o.connecting.load(Ordering::Relaxed);
    let r = match -r {
        EALREADY if connecting && !nonblocking(fd) => connected(fd),
        EISCONN if connecting => 0,
        _ => r,
    };
    o.connecting.store(
        matches!(-r, EINTR | EINPROGRESS | EALREADY),
        Ordering::Relaxed,
    );
    r
}

/// Whether the host descriptor is in non-blocking mode.
fn nonblocking(fd: i32) -> bool {
    // SAFETY: F_GETFL on a descriptor the caller holds.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    flags & libc::O_NONBLOCK != 0
}

/// `inet_wait_for_connect` on a blocking socket, then the connection's
/// result (SO_ERROR); EINTR when a signal interrupts the wait, as the
/// connect is then restarted or retried.
fn connected(fd: i32) -> i64 {
    let mut p = libc::pollfd {
        fd,
        events: libc::POLLOUT,
        revents: 0,
    };
    // SAFETY: one pollfd on the stack, for a descriptor the caller holds.
    if unsafe { libc::poll(&mut p, 1, -1) } < 0 {
        return -(errno::last() as i64);
    }
    let mut e: libc::c_int = 0;
    let mut l = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
    // SAFETY: an int and its length on the stack.
    let r = unsafe {
        libc::getsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_ERROR,
            (&mut e as *mut libc::c_int).cast(),
            &mut l,
        )
    };
    if r < 0 {
        -(errno::last() as i64)
    } else if e != 0 {
        -(errno::from_darwin(e) as i64)
    } else {
        0
    }
}

/// A datagram socket bound to a device other than the loopback that
/// connects to the DHCP server port (DhcpClient, once bound to its lease)
/// is connected to `eth0`'s virtual router, where its datagrams go
/// (`dhcp_to_router`), not to the Mac's network. The host socket stays
/// unconnected: the Mac's own DHCP client holds that address pair, so a
/// host connect fails with EADDRINUSE. None: an ordinary connect.
fn connect_to_router(input: &SocketInput, name: &[u8]) -> Option<i64> {
    let fd = input.fd();
    let s = any_sock(&input)?;
    let Family::Inet(o) = &s.family else {
        return None;
    };
    if o.link_udp.load(Ordering::Relaxed)
        && name.len() >= 2
        && u16::from_le_bytes([name[0], name[1]]) == 0
    {
        if let Err(error) = link_udp::update(fd, Some(None), None) {
            return Some(-(error as i64));
        }
        o.router.store(false, Ordering::Relaxed);
        *s.peer.lock().unwrap() = None;
        return Some(0);
    }
    let server = name.len() >= 8
        && u16::from_le_bytes([name[0], name[1]]) == L_AF_INET
        && u16::from_be_bytes([name[2], name[3]]) == super::dhcp::SERVER_PORT;
    let routed = server && on_link(fd, o);
    if !routed {
        o.router.store(false, Ordering::Relaxed);
        return None;
    }
    if o.link_udp.load(Ordering::Relaxed) {
        let addr = name[4..8].try_into().unwrap();
        let port = u16::from_be_bytes([name[2], name[3]]);
        if let Err(error) = link_udp::update(fd, Some(Some((addr, port))), None) {
            return Some(-(error as i64));
        }
    }
    o.router.store(true, Ordering::Relaxed);
    *s.peer.lock().unwrap() = Some(name.to_vec());
    Some(0)
}

/// A datagram socket bound to a device other than the loopback that binds
/// the DHCP client port (DhcpClient) is bound on the device's virtual link
/// only, as the local name it reports: its DHCP messages go to the virtual
/// router (`dhcp_to_router`), which answers both UDP and packet sockets, and
/// nothing from the Mac's network reaches it. A host bind would take the
/// Mac's UDP port 68 from the Mac and from other guests. None: an ordinary
/// bind.
fn bind_on_link(input: &SocketInput, name: &[u8]) -> Option<i64> {
    let fd = input.fd();
    let s = any_sock(&input)?;
    let Family::Inet(o) = &s.family else {
        return None;
    };
    let client = name.len() >= 8
        && u16::from_le_bytes([name[0], name[1]]) == L_AF_INET
        && u16::from_be_bytes([name[2], name[3]]) == super::dhcp::CLIENT_PORT;
    if !client || !on_link(fd, o) {
        return None;
    }
    let mut local = s.local.lock().unwrap();
    if local.is_some() || host_inet_name(fd, false).is_some_and(|(port, _)| port != 0) {
        return Some(-(EINVAL as i64));
    }
    let addr: [u8; 4] = name[4..8].try_into().unwrap();
    if addr != [0; 4]
        && !super::netif::links().iter().any(|l| {
            l.addrs
                .iter()
                .any(|a| a.ip == std::net::IpAddr::V4(addr.into()))
        })
    {
        return Some(-99); // EADDRNOTAVAIL: inet_addr_type_table must be RTN_LOCAL.
    }
    if let Err(error) = link_udp::bind(fd, addr, o.reuseport.load(Ordering::Relaxed)) {
        return Some(-(error as i64));
    }
    o.link_udp.store(true, Ordering::Relaxed);
    *local = Some(name[..name.len().min(16)].to_vec());
    Some(0)
}

/// Whether `fd` is a datagram socket bound to a device other than the
/// loopback, whose DHCP messages go to the virtual router.
fn on_link(fd: i32, o: &InetOpts) -> bool {
    let device = o.device.lock().unwrap().clone();
    !device.is_empty()
        && !o.icmp4.load(Ordering::Relaxed)
        && get_int(fd, libc::SOL_SOCKET, libc::SO_TYPE) == Some(libc::SOCK_DGRAM)
        && super::netif::by_name(&device).is_some_and(|l| !l.loopback())
}

/// The discard port, which stands in for port 0 on the host.
const DISCARD: u16 = 9;

/// Linux connects a datagram socket to port 0 (bionic's and
/// DnsResolver's "have IPv4/IPv6" probes do, then read the source address
/// the route chose); Darwin refuses it. The host socket is connected to
/// the discard port instead, and getpeername reports port 0. Returns
/// whether `t` was changed.
fn datagram_to_port_zero(fd: i32, t: &mut Target) -> bool {
    let Target::Host(sa) = t else {
        return false;
    };
    let inet = sa[1] as i32 == libc::AF_INET || sa[1] as i32 == libc::AF_INET6;
    if !inet
        || sa[2..4] != [0, 0]
        || get_int(fd, libc::SOL_SOCKET, libc::SO_TYPE) != Some(libc::SOCK_DGRAM)
    {
        return false;
    }
    sa[2..4].copy_from_slice(&DISCARD.to_be_bytes());
    true
}

pub fn listen(a: [u64; 6]) -> i64 {
    let input = match SocketInput::capture(a[0] as i32) {
        Ok(input) => input,
        Err(error) => return error,
    };
    // SAFETY: plain listen.
    let result = errno::check(unsafe { libc::listen(input.fd(), a[1] as i32) } as i64);
    if result == 0 {
        if let Some(s) = any_sock(&input) {
            s.listening.store(true, Ordering::Relaxed);
        }
    }
    result
}

pub fn accept4(a: [u64; 6]) -> i64 {
    let input = match SocketInput::capture(a[0] as i32) {
        Ok(input) => input,
        Err(error) => return error,
    };
    let (fd, addr, addrlen, flags) = (input.fd(), a[1], a[2], a[3]);
    if flags & !(L_SOCK_NONBLOCK | L_SOCK_CLOEXEC) != 0 {
        return -(EINVAL as i64);
    }
    if let Err(error) = fdtab::check_capacity() {
        return -(error as i64);
    }
    let mut sa: libc::sockaddr_storage = unsafe { std::mem::zeroed() };
    let mut len = std::mem::size_of::<libc::sockaddr_storage>() as u32;
    #[cfg(feature = "native-fork")]
    let mut input = input;
    let nfd = loop {
        #[cfg(feature = "native-fork")]
        let peer = super::thread::current().filter(|_| super::fork::native::enabled());
        #[cfg(feature = "native-fork")]
        if let Some(th) = peer {
            th.fork_wait.start_poll();
        }
        // SAFETY: accept into local storage.
        let nfd = unsafe {
            libc::accept(
                fd,
                (&mut sa as *mut libc::sockaddr_storage).cast(),
                &mut len,
            )
        };
        let err = errno::last();
        #[cfg(feature = "native-fork")]
        if let Some(th) = peer
            && th.fork_wait.end_poll()
        {
            if nfd < 0 && err == errno::EINTR {
                input = th.fork_wait.hold_resources(th, input);
                if !super::signal::interrupted(th) {
                    len = std::mem::size_of_val(&sa) as u32;
                    continue;
                }
            } else {
                // A new socket must be published before a child can inherit it.
                th.fork_wait.cancel_poll();
            }
        }
        if nfd < 0 {
            return -(err as i64);
        }
        break nfd;
    };
    // Darwin accepted sockets inherit O_NONBLOCK; Linux's do not.
    // SAFETY: plain fcntl on the new fd.
    unsafe {
        let fl = libc::fcntl(nfd, libc::F_GETFL);
        libc::fcntl(nfd, libc::F_SETFL, fl & !libc::O_NONBLOCK);
    }
    fdtab::set_flags(
        nfd,
        flags & L_SOCK_NONBLOCK != 0,
        flags & L_SOCK_CLOEXEC != 0,
    );
    set_int(nfd, libc::SOL_SOCKET, libc::SO_NOSIGPIPE, 1);
    let peer = linux_addr_of_host(&sa, len);
    if let Some(l) = sock(&input) {
        let s = Sock::new(l.ty);
        setup_unix(nfd, l.ty);
        *s.local.lock().unwrap() = l.local.lock().unwrap().clone();
        s.passcred
            .store(l.passcred.load(Ordering::Relaxed), Ordering::Relaxed);
        fdtab::insert(nfd, Kind::Sock(s));
    }
    if sa.ss_family as i32 == libc::AF_INET || sa.ss_family as i32 == libc::AF_INET6 {
        let owner = match proc_table::created(nfd) {
            Ok(owner) => owner,
            Err(error) => {
                fdtab::on_close(nfd);
                unsafe {
                    libc::close(nfd);
                }
                return -(error as i64);
            }
        };
        let options = InetOpts {
            domain: if sa.ss_family as i32 == libc::AF_INET {
                2
            } else {
                10
            },
            protocol: 6,
            ..InetOpts::default()
        };
        if let Some(listener) = any_sock(&input)
            && let Family::Inet(original) = &listener.family
        {
            *options.bpf_groups.lock().unwrap() = original.bpf_groups.lock().unwrap().clone();
        }
        let socket = Sock::of(SockType::Stream, Family::Inet(options));
        *socket.inet_owner.lock().unwrap() = Some(owner);
        fdtab::insert(nfd, Kind::Sock(socket));
    }
    if let Err(error) = socket_inode::allocated(nfd) {
        fdtab::on_close(nfd);
        unsafe {
            libc::close(nfd);
        }
        return -(error as i64);
    }
    if addr != 0
        && let Some(p) = peer
    {
        if let Err(error) = put_addr(&p, addr, addrlen) {
            fdtab::on_close(nfd);
            unsafe {
                libc::close(nfd);
            }
            return -(error as i64);
        }
    }
    super::shared_files::opened(nfd as i64)
}

fn name_of(input: &SocketInput, peer: bool, out: u64, outlen: u64) -> i64 {
    let fd = input.fd();
    if let Some(s) = any_sock(&input) {
        let name = match &s.family {
            Family::Netlink(n) if peer => match super::netlink::peer_name(n) {
                Ok(name) => Some(name),
                Err(e) => return -(e as i64),
            },
            Family::Netlink(n) => Some(n.local_name()),
            Family::Packet(_) if peer => return -107, // ENOTCONN
            Family::Packet(p) => Some(p.local_name()),
            Family::Inet(o) if peer && o.router.load(Ordering::Relaxed) => {
                s.peer.lock().unwrap().clone()
            }
            // Bound on a virtual link (`bind_on_link`).
            Family::Inet(_) if !peer && s.local.lock().unwrap().is_some() => {
                s.local.lock().unwrap().clone()
            }
            Family::Inet(o) if peer && o.port_zero.load(Ordering::Relaxed) => {
                let mut sa: libc::sockaddr_storage = unsafe { std::mem::zeroed() };
                let mut len = std::mem::size_of::<libc::sockaddr_storage>() as u32;
                // SAFETY: getpeername into local storage.
                let r = unsafe {
                    libc::getpeername(
                        fd,
                        (&mut sa as *mut libc::sockaddr_storage).cast(),
                        &mut len,
                    )
                };
                if r < 0 {
                    return -(errno::last() as i64);
                }
                linux_addr_of_host(&sa, len).map(|mut a| {
                    a[2..4].fill(0);
                    a
                })
            }
            Family::Unix | Family::Inet(_) => None,
        };
        if let Some(n) = name {
            user_try!(put_addr(&n, out, outlen));
            return 0;
        }
    }
    if let Some(s) = sock(&input) {
        let known = if peer { &s.peer } else { &s.local };
        if let Some(n) = known.lock().unwrap().clone() {
            // A peer name is only valid while connected.
            if !peer || get_int(fd, 0, libc::LOCAL_PEERPID).is_some() {
                user_try!(put_addr(&n, out, outlen));
                return 0;
            }
        }
    }
    let mut sa: libc::sockaddr_storage = unsafe { std::mem::zeroed() };
    let mut len = std::mem::size_of::<libc::sockaddr_storage>() as u32;
    let p = (&mut sa as *mut libc::sockaddr_storage).cast();
    // SAFETY: into local storage.
    let r = unsafe {
        if peer {
            libc::getpeername(fd, p, &mut len)
        } else {
            libc::getsockname(fd, p, &mut len)
        }
    };
    if r < 0 {
        return -(errno::last() as i64);
    }
    match linux_addr_of_host(&sa, len) {
        Some(a) => {
            user_try!(put_addr(&a, out, outlen));
            0
        }
        None => -(EOPNOTSUPP),
    }
}

pub fn getsockname(a: [u64; 6]) -> i64 {
    let input = match SocketInput::capture(a[0] as i32) {
        Ok(input) => input,
        Err(error) => return error,
    };
    name_of(&input, false, a[1], a[2])
}

pub fn getpeername(a: [u64; 6]) -> i64 {
    let input = match SocketInput::capture(a[0] as i32) {
        Ok(input) => input,
        Err(error) => return error,
    };
    name_of(&input, true, a[1], a[2])
}

pub fn shutdown(a: [u64; 6]) -> i64 {
    let input = match SocketInput::capture(a[0] as i32) {
        Ok(input) => input,
        Err(error) => return error,
    };
    if a[1] > 2 {
        return -(EINVAL as i64);
    }
    // SAFETY: SHUT_RD/WR/RDWR agree.
    let r = errno::check(unsafe { libc::shutdown(input.fd(), a[1] as i32) } as i64);
    // Darwin's fails with ENOTCONN where Linux records the shutdown and
    // wakes the waiters: `unix_shutdown` in any state, and succeeds;
    // `inet_shutdown` of a `TCP_CLOSE` socket, an unconnected TCP or
    // datagram one, and fails.
    if r == -107
        && let Some(s) = any_sock(&input)
        && let unix = matches!(s.family, Family::Unix)
        && (unix || s.datagram() || unconnected(&s, input.fd()).is_some())
    {
        let how = a[1] as u32 + 1;
        let _ = s
            .shutdown
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |word| {
                Some((word | how).wrapping_add(4))
            });
        if unix {
            return 0;
        }
    }
    r
}

// ---- control messages -------------------------------------------------------

/// Linux cmsgs -> Darwin cmsgs. SCM_CREDENTIALS is dropped: receivers get
/// the sender's identity from the frame header or the peer.
#[derive(Default)]
struct HostControl {
    bytes: Vec<u8>,
    // Path proof descriptors must remain alive through sendmsg, even if the
    // guest concurrently closes its public O_PATH descriptor.
    _exports: Vec<fdtab::ExportedFd>,
    _regular: Vec<regular_scm::Export>,
    _sockets: Vec<socket_scm::Export>,
}
fn control_to_host(ptr: u64, len: usize) -> Result<HostControl, i64> {
    let owned = user_try!(super::user_memory::read_exact(ptr, len));
    let ptr = owned.as_ptr() as u64;
    let mut out = Vec::new();
    let mut exports = Vec::new();
    let mut regular = Vec::new();
    let mut sockets = Vec::new();
    let mut off = 0usize;
    while off + 16 <= len {
        // SAFETY: inside the guest control buffer.
        let (clen, level, ty) = unsafe {
            let p = (ptr as *const u8).add(off);
            (
                (p as *const u64).read_unaligned() as usize,
                (p.add(8) as *const i32).read_unaligned(),
                (p.add(12) as *const i32).read_unaligned(),
            )
        };
        if clen < 16 || off + clen > len {
            return Err(-(EINVAL as i64));
        }
        // An SCM_RIGHTS without fds passes nothing on Linux (libbase's
        // SendFileDescriptors sends one for an empty list).
        if level == L_SOL_SOCKET && ty == L_SCM_RIGHTS && clen >= 20 {
            let n = clen - 16;
            let hlen = 12 + n;
            out.extend_from_slice(&(hlen as u32).to_le_bytes());
            out.extend_from_slice(&libc::SOL_SOCKET.to_le_bytes());
            out.extend_from_slice(&libc::SCM_RIGHTS.to_le_bytes());
            // Every entry retains its actual open description. Typed carriers
            // keep one SCM descriptor and leave the guest payload intact.
            for index in 0..n / 4 {
                let fd = unsafe {
                    ((ptr as *const u8).add(off + 16 + index * 4) as *const i32).read_unaligned()
                };
                match fdtab::export_scm(fd).map_err(|error| -(error as i64))? {
                    fdtab::ScmExport::Regular(source) => {
                        let exported =
                            regular_scm::export(source).map_err(|error| -(error as i64))?;
                        out.extend_from_slice(&exported.fd().to_ne_bytes());
                        regular.push(exported);
                    }
                    fdtab::ScmExport::Socket(source) => {
                        let exported =
                            socket_scm::export(source).map_err(|error| -(error as i64))?;
                        out.extend_from_slice(&exported.fd().to_ne_bytes());
                        sockets.push(exported);
                    }
                    fdtab::ScmExport::Other(exported) => {
                        out.extend_from_slice(&exported.fd.to_ne_bytes());
                        exports.push(exported);
                    }
                }
            }
            // Preserve any original ancillary tail bytes for host validation.
            let tail = n % 4;
            if tail != 0 {
                out.extend_from_slice(unsafe {
                    std::slice::from_raw_parts((ptr as *const u8).add(off + 16 + n - tail), tail)
                });
            }
            out.resize((out.len() + 3) & !3, 0);
        } else if !(level == L_SOL_SOCKET && matches!(ty, L_SCM_CREDENTIALS | L_SCM_RIGHTS)) {
            return Err(-(EINVAL as i64));
        }
        off += (clen + 7) & !7;
    }
    Ok(HostControl {
        bytes: out,
        _exports: exports,
        _regular: regular,
        _sockets: sockets,
    })
}

#[derive(Default)]
struct IncomingControl {
    bytes: Vec<u8>,
    owned: Vec<(i32, bool)>,
}
impl IncomingControl {
    fn buffer(cap: usize) -> Self {
        Self {
            bytes: vec![0; cap],
            owned: Vec::new(),
        }
    }
    fn truncate(&mut self, len: usize) {
        self.bytes.truncate(len);
        let mut off = 0;
        while off + 12 <= self.bytes.len() {
            let word = |i| u32::from_ne_bytes(self.bytes[off + i..off + i + 4].try_into().unwrap());
            let (len, level, ty) = (word(0) as usize, word(4) as i32, word(8) as i32);
            if len < 12 || len > self.bytes.len() - off {
                break;
            }
            if level == libc::SOL_SOCKET && ty == libc::SCM_RIGHTS {
                for raw in self.bytes[off + 12..off + len].chunks_exact(4) {
                    self.owned
                        .push((i32::from_ne_bytes(raw.try_into().unwrap()), false));
                }
            }
            off += (len + 3) & !3;
        }
    }
    fn publish(&mut self, fd: i32) -> Result<(), i64> {
        fdtab::publish_guest(fd).map_err(|e| -(e as i64))?;
        self.owned.iter_mut().find(|entry| entry.0 == fd).unwrap().1 = true;
        Ok(())
    }
    fn withdraw_publication(&mut self) {
        for (fd, published) in &mut self.owned {
            if *published {
                fdtab::withdraw_guest(*fd)
                    .expect("SCM receiver owns published visibility under lifecycle admission");
                *published = false;
            }
        }
    }
}
impl std::ops::Deref for IncomingControl {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        &self.bytes
    }
}
impl std::ops::DerefMut for IncomingControl {
    fn deref_mut(&mut self) -> &mut [u8] {
        &mut self.bytes
    }
}
impl Drop for IncomingControl {
    fn drop(&mut self) {
        if self.owned.is_empty() {
            return;
        }
        {
            let _admission = fdtab::lifecycle();
            self.withdraw_publication();
        }
        for &(fd, _) in &self.owned {
            // Keep typed lifetime owners through actual close, outside admission
            // because their final private descriptor drop reenters the owner.
            let kind = fdtab::get(fd);
            fdtab::on_close(fd);
            unsafe {
                libc::close(fd);
            }
            super::close_effects::note_socket_close();
            drop(kind);
        }
    }
}

fn adopt_received_descriptor(fd: i32) -> Result<(), errno::Errno> {
    if super::fuse_device::adopt(fd) {
        return Ok(());
    }
    if super::fuse_client::adopt(fd)? {
        return Ok(());
    }
    // Class5 carriers are regular lease files; classification must consult
    // the authoritative registry for every descriptor, not infer from type.
    // Carriers come from a binder host; without one there are none.
    let class = if super::binder::connected() {
        socket_scm::classify(fd)?
    } else {
        0
    };
    match class {
        0 => {
            fdtab::adopt_untyped(fd);
            Ok(())
        }
        aim_binder_host::proxy_file::CLASS => {
            fdtab::insert(fd, Kind::ProxyFile);
            Ok(())
        }
        aim_binder_host::path_file::CLASS => fdtab::install_path(fd),
        aim_binder_host::regular_scm::CLASS => regular_scm::adopt(fd),
        aim_binder_host::socket_scm::CLASS => socket_scm::adopt(fd),
        aim_binder_host::pty_file::CLASS => fdtab::install_pty(fd),
        _ => Err(71),
    }
}

/// Darwin cmsgs (plus credentials) -> Linux cmsgs in the guest buffer:
/// descriptors, the receive time as `stamp` asks (`__sock_recv_timestamp`),
/// and IP_TTL and IP_TOS. Returns (bytes written, MSG_CTRUNC if something
/// did not fit).
fn control_to_guest(
    host: &mut IncomingControl,
    cred: Option<Cred>,
    stamp: u8,
    cloexec: bool,
    out: u64,
    cap: usize,
) -> Result<(usize, i32), i64> {
    let mut msgs: Vec<(i32, i32, Vec<u8>)> = Vec::new();
    let mut ip: Vec<(i32, i32, Vec<u8>)> = Vec::new();
    let mut off = 0usize;
    while off + 12 <= host.len() {
        let w = |i: usize| u32::from_le_bytes(host[off + i..off + i + 4].try_into().unwrap());
        let (clen, level, ty) = (w(0) as usize, w(4) as i32, w(8) as i32);
        if clen < 12 || off + clen > host.len() {
            break;
        }
        let data = &host[off + 12..off + clen];
        if level == libc::SOL_SOCKET && ty == libc::SCM_RIGHTS {
            // Darwin can hand back a bare SCM_RIGHTS header (a sender's
            // empty one); Linux never delivers one, and libbase aborts on it.
            if !data.is_empty() {
                msgs.push((L_SOL_SOCKET, L_SCM_RIGHTS, data.to_vec()));
            }
        } else if level == libc::SOL_SOCKET
            && ty == libc::SCM_TIMESTAMP
            && stamp & STAMP != 0
            && data.len() >= 12
        {
            // struct timeval { long, int }: Linux's 64-bit timeval or
            // timespec.
            let sec = i64::from_le_bytes(data[..8].try_into().unwrap());
            let usec = i32::from_le_bytes(data[8..12].try_into().unwrap()) as i64;
            let (ty, frac) = match (stamp & STAMP_NS != 0, stamp & STAMP_NEW != 0) {
                (false, false) => (L_SO_TIMESTAMP_OLD, usec),
                (false, true) => (L_SO_TIMESTAMP_NEW, usec),
                (true, false) => (L_SO_TIMESTAMPNS_OLD, usec * 1000),
                (true, true) => (L_SO_TIMESTAMPNS_NEW, usec * 1000),
            };
            let mut d = sec.to_le_bytes().to_vec();
            d.extend_from_slice(&frac.to_le_bytes());
            msgs.push((L_SOL_SOCKET, ty as i32, d));
        } else if level == libc::IPPROTO_IP && ty == libc::IP_RECVTTL && !data.is_empty() {
            ip.push((0, L_IP_TTL, (data[0] as i32).to_le_bytes().to_vec()));
        } else if level == libc::IPPROTO_IP && ty == libc::IP_RECVTOS && !data.is_empty() {
            ip.push((0, L_IP_TOS, vec![data[0]]));
        }
        off += (clen + 3) & !3;
    }
    // ip_cmsg_recv_offset's come after the socket's.
    msgs.extend(ip);
    let received: Vec<i32> = msgs
        .iter()
        .filter(|(level, ty, _)| (*level, *ty) == (L_SOL_SOCKET, L_SCM_RIGHTS))
        .flat_map(|(_, _, data)| {
            data.chunks_exact(4)
                .map(|c| i32::from_le_bytes(c.try_into().unwrap()))
        })
        .collect();
    for &fd in &received {
        if let Err(error) = adopt_received_descriptor(fd) {
            return Err(-(error as i64));
        }
        let previous = unsafe { libc::fcntl(fd, libc::F_GETFD) };
        if previous < 0 {
            return Err(-(errno::last() as i64));
        }
        let flags = (previous & !libc::FD_CLOEXEC) | if cloexec { libc::FD_CLOEXEC } else { 0 };
        if unsafe { libc::fcntl(fd, libc::F_SETFD, flags) } < 0 {
            return Err(-(errno::last() as i64));
        }
    }
    let txn = if received.is_empty() {
        None
    } else {
        user_try!(super::shared_files::begin(false))
    };
    let mut admission = (!received.is_empty()).then(fdtab::lifecycle);
    let mut planned = 0;
    let mut flags = 0;
    for (level, ty, data) in &mut msgs {
        if (*level, *ty) == (L_SOL_SOCKET, L_SCM_RIGHTS) {
            // Linux delivers as many whole descriptors as fit, even when
            // there is no room for the last record's alignment padding.
            let room = if out == 0 {
                0
            } else {
                cap.saturating_sub(planned + 16) & !3
            };
            if data.len() > room {
                flags |= L_MSG_CTRUNC;
                data.truncate(room);
            }
            if data.is_empty() {
                continue;
            }
            for raw in data.chunks_exact(4) {
                if let Err(error) = host.publish(i32::from_ne_bytes(raw.try_into().unwrap())) {
                    host.withdraw_publication();
                    return Err(error);
                }
            }
        }
        let clen = 16 + data.len();
        if out != 0 && planned + clen <= cap {
            planned += ((clen + 7) & !7).min(cap - planned);
        }
    }
    let mut batch = txn.as_ref().map(|txn| txn.batch());
    if let Some(batch) = &mut batch {
        // Pinning and moving slots take lifecycle admission internally.
        // Update the owner even on failure so Drop closes the final slot.
        drop(admission.take());
        for (level, ty, data) in &mut msgs {
            if (*level, *ty) != (L_SOL_SOCKET, L_SCM_RIGHTS) {
                continue;
            }
            for raw in data.chunks_exact_mut(4) {
                let old = i32::from_ne_bytes(raw[..].try_into().unwrap());
                let entry = host.owned.iter_mut().find(|e| e.0 == old).unwrap();
                user_try!(batch.install(&mut entry.0));
                raw.copy_from_slice(&entry.0.to_ne_bytes());
            }
        }
    }
    let mut w = 0usize;
    // Credentials come last and carry no descriptors to publish. Keep
    // the common credentials-only receive entirely on the stack here.
    let credentials = cred.map(|c| {
        let mut bytes = [0; 12];
        bytes[..4].copy_from_slice(&c.pid.to_le_bytes());
        bytes[4..8].copy_from_slice(&c.uid.to_le_bytes());
        bytes[8..].copy_from_slice(&c.gid.to_le_bytes());
        bytes
    });
    let records = msgs
        .iter()
        .map(|(level, ty, d)| (*level, *ty, d.as_slice()));
    for (level, ty, data) in records.chain(
        credentials
            .as_ref()
            .map(|d| (L_SOL_SOCKET, L_SCM_CREDENTIALS, d.as_slice())),
    ) {
        let clen = 16 + data.len();
        let space = (clen + 7) & !7;
        if out == 0
            || w + clen > cap
            || (level == L_SOL_SOCKET && ty == L_SCM_RIGHTS && data.is_empty())
        {
            flags |= L_MSG_CTRUNC;
            continue;
        }
        let len = space.min(cap - w);
        let mut small = [0u8; 32];
        let mut large;
        let rec = if len <= small.len() {
            &mut small[..len]
        } else {
            large = vec![0u8; len];
            &mut large[..]
        };
        rec[0..8].copy_from_slice(&(clen as u64).to_le_bytes());
        rec[8..12].copy_from_slice(&level.to_le_bytes());
        rec[12..16].copy_from_slice(&ty.to_le_bytes());
        rec[16..clen].copy_from_slice(data);
        user_try!(super::user_memory::write_exact(
            out.wrapping_add(w as u64),
            rec
        ));
        w += rec.len();
    }
    if let Some(batch) = batch {
        batch.commit();
    }
    host.owned.retain(|&(_, published)| !published);
    Ok((w, flags))
}

// ---- send / receive --------------------------------------------------------

fn host_send_flags(f: u64) -> i32 {
    let mut h = 0;
    for (l, d) in [
        (L_MSG_OOB, libc::MSG_OOB),
        (L_MSG_DONTROUTE, libc::MSG_DONTROUTE),
        (L_MSG_DONTWAIT, libc::MSG_DONTWAIT),
        (L_MSG_EOR, libc::MSG_EOR),
    ] {
        if f & l != 0 {
            h |= d;
        }
    }
    h
}

fn host_recv_flags(f: u64) -> i32 {
    let mut h = 0;
    for (l, d) in [
        (L_MSG_OOB, libc::MSG_OOB),
        (L_MSG_PEEK, libc::MSG_PEEK),
        (L_MSG_DONTWAIT, libc::MSG_DONTWAIT),
        (L_MSG_WAITALL, libc::MSG_WAITALL),
    ] {
        if f & l != 0 {
            h |= d;
        }
    }
    h
}

fn linux_msg_flags(h: i32) -> i32 {
    let mut f = 0;
    if h & libc::MSG_TRUNC != 0 {
        f |= L_MSG_TRUNC as i32;
    }
    if h & libc::MSG_CTRUNC != 0 {
        f |= L_MSG_CTRUNC;
    }
    if h & libc::MSG_EOR != 0 {
        f |= L_MSG_EOR as i32;
    }
    if h & libc::MSG_OOB != 0 {
        f |= L_MSG_OOB as i32;
    }
    f
}

/// The peer AF_UNIX socket `fd` is connected to (its `unsi_conn_pcb`), 0
/// for none.
fn unix_peer(fd: i32) -> u64 {
    socket_info(fd).map_or(0, |info| {
        u64::from_ne_bytes(info[UNSI_CONN_PCB..UNSI_CONN_PCB + 8].try_into().unwrap())
    })
}

/// Whether AF_UNIX datagram socket `s`, host socket `fd`, has a peer, as
/// Linux's `unix_peer` holds it: one connected, or one that closed, which
/// Darwin disconnects from (its pending ECONNRESET, taken now, or one
/// taken before).
fn had_peer(s: &Sock, fd: i32) -> bool {
    pending_error(fd);
    unix_peer(fd) != 0 || s.peer_gone.load(Ordering::Relaxed)
}

/// `unix_dgram_disconnected`: drop what AF_UNIX datagram socket `input`
/// had queued (`skb_queue_purge`). Each datagram holds at least a byte of
/// the queue, so its bytes as of now bound the receives, however many more
/// arrive meanwhile. A pending ECONNRESET, its peer's close, would end the
/// receives first: it is taken.
fn purge(input: &SocketInput) {
    pending_error(input.fd());
    let queued = socket_info(input.fd()).map_or(0, |info| {
        u32::from_ne_bytes(info[SBI_CC..SBI_CC + 4].try_into().unwrap())
    });
    for _ in 0..queued {
        if receive(input, &[], false, 0, L_MSG_DONTWAIT).is_err() {
            break;
        }
    }
}

/// `sk_stream_wait_connect` for a TCP send on host socket `fd` that
/// Darwin failed with ENOTCONN: EPIPE for a socket neither connected nor
/// connecting (never connected, or listening); for a connecting one,
/// EAGAIN when the send must not wait, else the wait for the connection,
/// after which the send is tried again.
fn wait_connect(fd: i32, flags: u64) -> Result<(), i64> {
    const SS_ISCONNECTING: i16 = 0x4;
    let connecting = socket_info(fd).is_some_and(|info| {
        i16::from_ne_bytes(info[SOI_STATE..SOI_STATE + 2].try_into().unwrap()) & SS_ISCONNECTING
            != 0
    });
    if !connecting {
        return Err(-32);
    }
    // SAFETY: F_GETFL on the socket.
    if flags & L_MSG_DONTWAIT != 0
        || unsafe { libc::fcntl(fd, libc::F_GETFL) } & libc::O_NONBLOCK != 0
    {
        return Err(-(EAGAIN as i64));
    }
    // Up to SO_SNDTIMEO, then EAGAIN; a signal's EINTR is restarted as
    // ERESTARTSYS untimed, and not timed (`sock_intr_errno`).
    let mut timeout = libc::timeval {
        tv_sec: 0,
        tv_usec: 0,
    };
    let mut len = std::mem::size_of::<libc::timeval>() as u32;
    // SAFETY: a timeval of ours, of its length.
    unsafe {
        libc::getsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_SNDTIMEO,
            (&mut timeout as *mut libc::timeval).cast(),
            &mut len,
        )
    };
    let timed = timeout.tv_sec != 0 || timeout.tv_usec != 0;
    let deadline = std::time::Instant::now()
        + std::time::Duration::new(timeout.tv_sec as u64, timeout.tv_usec as u32 * 1000);
    loop {
        // Waited in chunks poll's int milliseconds can hold.
        let ms = if timed {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            if left.is_zero() {
                return Err(-(EAGAIN as i64));
            }
            left.as_millis().clamp(1, i32::MAX as u128) as i32
        } else {
            -1
        };
        let mut ready = libc::pollfd {
            fd,
            events: libc::POLLOUT,
            revents: 0,
        };
        // SAFETY: one pollfd of ours.
        match unsafe { libc::poll(&mut ready, 1, ms) } {
            0 => {}
            n if n > 0 => return Ok(()),
            _ => {
                let error = errno::last();
                // A host signal with no guest signal due goes on waiting.
                if error == crate::errno::EINTR && !super::signal::due() {
                    continue;
                }
                if error == crate::errno::EINTR && timed {
                    super::signal::not_restarted();
                }
                return Err(-(error as i64));
            }
        }
    }
}

/// `sk_stream_error` of a TCP send on `s`, host socket `fd`, that failed
/// with `r`: EPIPE gives way to a pending error (`sock_error`), the kept
/// one or the host socket's, which Darwin's send leaves pending, and
/// otherwise raises SIGPIPE unless MSG_NOSIGNAL.
fn stream_error(s: &Sock, fd: i32, r: i64, flags: u64) -> i64 {
    if r == -32 {
        let kept = s.kept_error.swap(0, Ordering::Relaxed);
        if kept != 0 {
            return -(kept as i64);
        }
        if let error @ 1.. = get_int(fd, libc::SOL_SOCKET, libc::SO_ERROR).unwrap_or(0) {
            return -(errno::from_darwin(error) as i64);
        }
    }
    epipe(r, flags)
}

/// A send failed with EPIPE: Linux raises SIGPIPE unless MSG_NOSIGNAL.
fn epipe(r: i64, flags: u64) -> i64 {
    if r == -32 && flags & L_MSG_NOSIGNAL == 0 {
        // SAFETY: directing SIGPIPE at the calling thread, as Linux does.
        unsafe { libc::pthread_kill(libc::pthread_self(), libc::SIGPIPE) };
    }
    r
}

fn sendmsg_host(
    fd: i32,
    iov: &mut [libc::iovec],
    name: Option<(*const libc::sockaddr, u32)>,
    ctrl: &mut [u8],
    flags: i32,
) -> i64 {
    let mut m: libc::msghdr = unsafe { std::mem::zeroed() };
    if let Some((sa, len)) = name {
        m.msg_name = sa as *mut _;
        m.msg_namelen = len;
    }
    m.msg_iov = iov.as_mut_ptr();
    m.msg_iovlen = iov.len() as i32;
    if !ctrl.is_empty() {
        m.msg_control = ctrl.as_mut_ptr().cast();
        m.msg_controllen = ctrl.len() as u32;
    }
    // SAFETY: a msghdr over live buffers.
    errno::check(unsafe { libc::sendmsg(fd, &m, flags) } as i64)
}

/// Guest iovecs as host iovecs (same layout: base, len).
fn guest_iov(ptr: u64, n: u64) -> Result<Vec<libc::iovec>, i64> {
    if n > 1024 {
        return Err(-(EINVAL as i64));
    }
    if n == 0 {
        return Ok(Vec::new());
    }
    // SAFETY: guest iovec array of n entries.
    {
        let mut vectors = Vec::with_capacity(n as usize);
        for index in 0..n {
            vectors.push(user_read!(ptr + index * 16, libc::iovec));
        }
        Ok(vectors)
    }
}

fn iov_len(iov: &[libc::iovec]) -> usize {
    iov.iter().map(|v| v.iov_len).sum()
}

/// Drop the first `n` bytes of an iovec list.
fn advance(iov: &mut Vec<libc::iovec>, mut n: usize) {
    while n > 0 && !iov.is_empty() {
        if iov[0].iov_len <= n {
            n -= iov[0].iov_len;
            iov.remove(0);
        } else {
            // SAFETY: moving inside the same guest buffer.
            iov[0].iov_base = (iov[0].iov_base as *mut u8).wrapping_add(n).cast();
            iov[0].iov_len -= n;
            n = 0;
        }
    }
}

/// The part of an iovec list that holds its first `n` bytes.
fn prefix(iov: &[libc::iovec], mut n: usize) -> Vec<libc::iovec> {
    let mut out = Vec::new();
    for v in iov {
        if n == 0 {
            break;
        }
        let take = v.iov_len.min(n);
        out.push(libc::iovec {
            iov_base: v.iov_base,
            iov_len: take,
        });
        n -= take;
    }
    out
}

/// One Linux sendmsg on `fd`, and its traffic accounted.
fn send(
    input: &SocketInput,
    iov: &[libc::iovec],
    name: Option<(u64, u32)>,
    ctrl: Option<(u64, usize)>,
    flags: u64,
) -> i64 {
    // `sock_alloc_send_pskb` returns `sk_err` first; Darwin's send its own.
    if let Some(s) = any_sock(input)
        && let kept @ 1.. = s.kept_error.swap(0, Ordering::Relaxed)
    {
        return -(kept as i64);
    }
    // An AF_UNIX datagram socket without an address sends to its peer:
    // once the peer closed, ECONNREFUSED, which disconnects it and drops
    // what it had queued (`unix_dgram_disconnected`); unconnected,
    // ENOTCONN, where Darwin's fails with EDESTADDRREQ. Darwin reports the
    // peer's close as an ECONNRESET socket error, which a send returns.
    let unix_dgram = any_sock(input).filter(|s| s.unix_datagram());
    let addressed = name.is_some_and(|n| n.0 != 0);
    let refused = |s: &Sock| {
        s.peer_gone.store(false, Ordering::Relaxed);
        purge(input);
        -111
    };
    if let Some(s) = unix_dgram
        .as_ref()
        .filter(|s| !addressed && s.peer_gone.load(Ordering::Relaxed))
    {
        return refused(s);
    }
    let mut r = transmit(input, iov, name, ctrl, flags);
    if let Some(s) = unix_dgram.as_ref().filter(|_| r == -104) {
        s.peer_gone.store(true, Ordering::Relaxed);
        r = if addressed {
            transmit(input, iov, name, ctrl, flags)
        } else {
            refused(s)
        };
    }
    while r == -107 && any_sock(input).is_some_and(|s| s.tcp()) {
        match wait_connect(input.fd(), flags) {
            Ok(()) => r = transmit(input, iov, name, ctrl, flags),
            Err(error) => {
                return match any_sock(input) {
                    Some(s) => stream_error(&s, input.fd(), error, flags),
                    None => epipe(error, flags),
                };
            }
        }
    }
    if unix_dgram.is_some() && !addressed && r == -89 {
        return -107;
    }
    if r > 0
        && let Some(s) = any_sock(input)
    {
        // SAFETY: the guest's sockaddr, which the send just read.
        let name = name
            .filter(|n| n.0 != 0)
            .map(|(p, l)| crate::sys::user_memory::read_exact(p, l as usize));
        let name = user_try!(name.transpose());
        traffic::account(&s, input.fd(), true, r, name.as_deref());
    }
    r
}

// Native datagram receivers may require a credential-bound tag. The endpoint
// is published by init before any guest processes start. Guest socket pairs
// and normal Android receivers retain the original wire format.
fn authenticated_destination(socket: &Sock, destination: Option<&[u8]>) -> bool {
    static ENDPOINT: std::sync::OnceLock<Option<Vec<u8>>> = std::sync::OnceLock::new();
    let Some(table) = super::cred::by_pid_dir() else {
        return false;
    };
    let Some(endpoint) = ENDPOINT.get_or_init(|| {
        let path = std::fs::read(table.join(aim_storage::datagram_auth::ENDPOINT)).ok()?;
        let mut addr = L_AF_UNIX.to_le_bytes().to_vec();
        addr.extend(path);
        addr.push(0);
        Some(addr)
    }) else {
        return false;
    };
    match destination {
        Some(addr) => addr == endpoint,
        None => socket.peer.lock().unwrap().as_deref() == Some(endpoint.as_slice()),
    }
}

fn sender_key(header: &[u8; FRAME]) -> std::io::Result<aim_storage::datagram_auth::Key> {
    use aim_storage::datagram_auth as auth;
    use std::io::{self, Read};
    // Refresh on fork, exec or effective-credential changes.
    static CACHE: Mutex<Option<([u8; FRAME], auth::Key)>> = Mutex::new(None);
    if let Some((ids, key)) = *CACHE.lock().unwrap()
        && &ids == header
    {
        return Ok(key);
    }
    let table = super::cred::by_pid_dir().ok_or(io::ErrorKind::PermissionDenied)?;
    let _guard = super::fork::spawn::own_fds();
    let mut stream = aim_host_display::unixsock::connect_at(table, auth::ISSUER)?;
    stream.set_read_timeout(Some(std::time::Duration::from_secs(1)))?;
    let mut ids = [0; 12];
    stream.read_exact(&mut ids)?;
    if ids != header[4..] {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    let mut key = [0; 32];
    stream.read_exact(&mut key)?;
    *CACHE.lock().unwrap() = Some((*header, key));
    Ok(key)
}

fn transmit(
    input: &SocketInput,
    iov: &[libc::iovec],
    name: Option<(u64, u32)>,
    ctrl: Option<(u64, usize)>,
    flags: u64,
) -> i64 {
    let fd = input.fd();
    if let Some(r) = send_other(&input, iov, name, flags) {
        return r;
    }
    let s = sock(&input);
    let (target, destination) = match name {
        Some((p, l)) if p != 0 => match target_of(p, l, false) {
            Ok((_, n)) if family_mismatch(fd, &n) => return -EAFNOSUPPORT,
            Ok((t, n)) => (Some(t), Some(n)),
            Err(e) => return e,
        },
        _ => (None, None),
    };
    let abstract_target = destination.as_deref().is_some_and(is_abstract);
    let mut control = match ctrl {
        Some((p, l)) if p != 0 && l > 0 => match control_to_host(p, l) {
            Ok(c) => c,
            Err(e) => return e,
        },
        _ => HostControl::default(),
    };
    let mut hflags = host_send_flags(flags);
    let total = iov_len(iov);
    let ty = s.as_ref().map(|s| s.ty);
    let mut full: Vec<libc::iovec> = Vec::with_capacity(iov.len() + 1);
    let mut hdr = [0u8; FRAME];
    match ty {
        Some(SockType::SeqPacket) => {
            // The frame marks the record boundary. Darwin rejects MSG_EOR on its stream carrier.
            hflags &= !libc::MSG_EOR;
            hdr = header(total as u32, own_cred());
        }
        Some(SockType::Dgram) => hdr = header(DGRAM_MAGIC, own_cred()),
        _ => {}
    }
    if matches!(ty, Some(SockType::SeqPacket | SockType::Dgram)) {
        full.push(libc::iovec {
            iov_base: hdr.as_mut_ptr().cast(),
            iov_len: FRAME,
        });
    }
    let mut signed;
    let authenticated = ty == Some(SockType::Dgram)
        && authenticated_destination(s.as_ref().unwrap(), destination.as_deref());
    if authenticated {
        if total > 65535 {
            return -(errno::from_darwin(libc::EMSGSIZE) as i64);
        }
        let Ok(key) = sender_key(&hdr) else {
            return -(errno::EACCES as i64);
        };
        // Sign and send the same copy even if another thread changes guest memory.
        signed = user_try!(super::user_memory::gather(iov));
        signed.extend_from_slice(&aim_storage::datagram_auth::sign(&key, &signed));
        full.push(libc::iovec {
            iov_base: signed.as_mut_ptr().cast(),
            iov_len: signed.len(),
        });
    } else {
        full.extend_from_slice(iov);
    }
    let r = match &target {
        Some(t) => with_target(t, |sa, len| {
            sendmsg_host(fd, &mut full, Some((sa, len)), &mut control.bytes, hflags)
        }),
        None => sendmsg_host(fd, &mut full, None, &mut control.bytes, hflags),
    };
    if r == -(libc::ENOENT as i64) && abstract_target {
        return -111;
    }
    if r < 0 {
        return match any_sock(input).filter(|s| s.tcp()) {
            Some(s) => stream_error(&s, fd, r, flags),
            None => epipe(r, flags),
        };
    }
    match ty {
        Some(SockType::SeqPacket) => {
            // A frame must go out whole: finish a partial one, waiting.
            let want = FRAME + total;
            let mut sent = r as usize;
            advance(&mut full, sent);
            while sent < want {
                let n = sendmsg_host(fd, &mut full, None, &mut [], 0);
                if n == -(EAGAIN as i64) {
                    let w = fdtab::wait_for(fd, libc::POLLOUT);
                    if w < 0 && w != -4 {
                        return w;
                    }
                    continue;
                }
                if n < 0 {
                    return epipe(n, flags);
                }
                advance(&mut full, n as usize);
                sent += n as usize;
            }
            total as i64
        }
        Some(SockType::Dgram) => (r as usize).saturating_sub(FRAME).min(total) as i64,
        _ => r,
    }
}

/// A send on a netlink or packet socket, which the layer handles. None:
/// another family.
fn send_other(
    input: &SocketInput,
    iov: &[libc::iovec],
    name: Option<(u64, u32)>,
    flags: u64,
) -> Option<i64> {
    let fd = input.fd();
    let s = any_sock(&input)?;
    let name = name.filter(|n| n.0 != 0);
    let gather = || super::user_memory::gather(iov);
    Some(match &s.family {
        Family::Netlink(n) => {
            let dst = match name.map(|(p, l)| super::netlink::parse_sockaddr(p, l)) {
                Some(Ok(d)) => Some(d),
                Some(Err(e)) => return Some(e),
                None => None,
            };
            super::netlink::send(fd, n, &user_try!(gather()), dst, host_send_flags(flags))
        }
        Family::Packet(p) => {
            let ifindex = match name.map(|(a, l)| super::packet::parse_sockaddr(a, l)) {
                Some(Ok((_, i))) => i,
                Some(Err(e)) => return Some(e),
                None => 0,
            };
            super::packet::send(p, &user_try!(gather()), ifindex)
        }
        Family::Inet(_) => return dhcp_to_router(fd, &s, iov, name),
        Family::Unix => return None,
    })
}

/// A DHCP client's datagram to the server port from a socket bound to a
/// device other than the loopback: DhcpClient's renewals (to the lease's
/// server) and rebinding broadcasts. They go to `eth0`'s virtual router
/// (`packet::udp_to_router`), as they would on a real link, instead of to
/// the Mac's network. None: another datagram, sent as usual.
fn dhcp_to_router(fd: i32, s: &Sock, iov: &[libc::iovec], name: Option<(u64, u32)>) -> Option<i64> {
    let Family::Inet(o) = &s.family else {
        return None;
    };
    if o.device.lock().unwrap().is_empty() {
        return None;
    }
    let inet = |b: &[u8]| {
        (b.len() >= 8 && u16::from_le_bytes([b[0], b[1]]) == L_AF_INET)
            .then(|| (u16::from_be_bytes([b[2], b[3]]), [b[4], b[5], b[6], b[7]]))
    };
    let dst = match name {
        // SAFETY: a guest sockaddr of `l` bytes.
        Some((p, l)) => inet(&user_try!(crate::sys::user_memory::read_exact(
            p, l as usize
        ))),
        None if o.router.load(Ordering::Relaxed) => inet(s.peer.lock().unwrap().as_deref()?),
        None => host_inet_name(fd, true),
    };
    let (port, dst) = dst?;
    if port != super::dhcp::SERVER_PORT || !on_link(fd, o) {
        return None;
    }
    let src = match s.local.lock().unwrap().as_deref() {
        Some(local) => [local[4], local[5], local[6], local[7]],
        None => host_inet_name(fd, false).map_or([0; 4], |(_, a)| a),
    };
    let msg = user_try!(super::user_memory::gather(iov));
    Some(super::packet::udp_to_router(src.into(), dst.into(), &msg))
}

/// The port and address of a host AF_INET socket's peer or local name.
fn host_inet_name(fd: i32, peer: bool) -> Option<(u16, [u8; 4])> {
    // SAFETY: an all-zero sockaddr_in is valid.
    let mut sa: libc::sockaddr_in = unsafe { std::mem::zeroed() };
    let mut len = std::mem::size_of::<libc::sockaddr_in>() as u32;
    let p = (&mut sa as *mut libc::sockaddr_in).cast();
    // SAFETY: the name into local storage of its size.
    let r = unsafe {
        if peer {
            libc::getpeername(fd, p, &mut len)
        } else {
            libc::getsockname(fd, p, &mut len)
        }
    };
    (r == 0 && sa.sin_family as i32 == libc::AF_INET)
        .then(|| (u16::from_be(sa.sin_port), sa.sin_addr.s_addr.to_ne_bytes()))
}

/// A receive on a netlink or packet socket. None: another family.
fn recv_other(
    input: &SocketInput,
    iov: &[libc::iovec],
    ctrl_cap: usize,
    flags: u64,
) -> Option<Result<Received, i64>> {
    let fd = input.fd();
    let s = any_sock(&input)?;
    let hflags = host_recv_flags(flags);
    Some(match &s.family {
        Family::Netlink(_) => {
            let mut meta = [0u8; super::netlink::META];
            let mut v = vec![libc::iovec {
                iov_base: meta.as_mut_ptr().cast(),
                iov_len: meta.len(),
            }];
            v.extend_from_slice(iov);
            recvmsg_host(fd, &mut v, &mut [], false, hflags).map(|(n, f, ..)| {
                let (name, [pid, uid, gid]) = super::netlink::parse_meta(&meta);
                Received {
                    n: n.saturating_sub(meta.len()) as i64,
                    flags: f,
                    ctrl: IncomingControl::default(),
                    cred: s.passcred.load(Ordering::Relaxed).then_some(Cred {
                        pid: pid as i32,
                        uid,
                        gid,
                    }),
                    name: Some(name),
                }
            })
        }
        Family::Packet(p) => {
            let mut buf = vec![0u8; iov_len(iov)];
            super::packet::recv(p, fd, &mut buf, hflags, flags & L_MSG_TRUNC != 0).and_then(
                |(n, truncated, name)| {
                    let filled = n.min(buf.len());
                    let mut at = 0;
                    for v in iov {
                        let k = v.iov_len.min(filled - at);
                        // SAFETY: the guest's iovec buffers.
                        {
                            user_try!(unsafe {
                                crate::sys::user_memory::copy_bytes(
                                    buf[at..].as_ptr() as *const u8,
                                    v.iov_base as *mut u8,
                                    k,
                                )
                            })
                        };
                        at += k;
                    }
                    Ok(Received {
                        n: n as i64,
                        flags: if truncated { libc::MSG_TRUNC } else { 0 },
                        ctrl: IncomingControl::default(),
                        cred: None,
                        name: Some(name),
                    })
                },
            )
        }
        Family::Inet(o) if o.icmp4.load(Ordering::Relaxed) => {
            recv_ping(fd, iov, ctrl_cap, hflags, flags)
        }
        Family::Inet(o) if o.link_udp.load(Ordering::Relaxed) => {
            link_udp::recv(fd, iov, ctrl_cap, flags)
        }
        Family::Unix | Family::Inet(_) => return None,
    })
}

/// Whether host control messages hold one of `level` and `ty`.
fn has_cmsg(ctrl: &[u8], level: i32, ty: i32) -> bool {
    let mut off = 0;
    while off + 12 <= ctrl.len() {
        let w = |i: usize| u32::from_ne_bytes(ctrl[off + i..off + i + 4].try_into().unwrap());
        if w(4) as i32 == level && w(8) as i32 == ty {
            return true;
        }
        off += ((w(0) as usize).max(12) + 3) & !3;
    }
    false
}

/// A receive on an IPv4 ping socket (SOCK_DGRAM, IPPROTO_ICMP): Darwin
/// delivers the IP header too, Linux only the ICMP message. The TTL and
/// TOS a socket asked for come from that header.
fn recv_ping(
    fd: i32,
    iov: &[libc::iovec],
    ctrl_cap: usize,
    hflags: i32,
    flags: u64,
) -> Result<Received, i64> {
    let mut pkt = vec![0u8; 65536];
    let mut v = [libc::iovec {
        iov_base: pkt.as_mut_ptr().cast(),
        iov_len: pkt.len(),
    }];
    let mut ctrl = IncomingControl::buffer(if ctrl_cap > 0 { ctrl_cap + 64 } else { 0 });
    let (n, _, cl, name) = recvmsg_host(fd, &mut v, &mut ctrl, true, hflags)?;
    ctrl.truncate(cl);
    if n >= 20 && ctrl_cap > 0 {
        for (opt, byte) in [(libc::IP_RECVTTL, pkt[8]), (libc::IP_RECVTOS, pkt[1])] {
            if get_int(fd, libc::IPPROTO_IP, opt).is_some_and(|v| v != 0)
                && !has_cmsg(&ctrl, libc::IPPROTO_IP, opt)
            {
                // A Darwin cmsghdr { len, level, type } and the byte.
                for word in [13u32, libc::IPPROTO_IP as u32, opt as u32] {
                    ctrl.bytes.extend_from_slice(&word.to_ne_bytes());
                }
                ctrl.bytes.extend_from_slice(&[byte, 0, 0, 0]);
            }
        }
    }
    let ihl = pkt.first().map_or(0, |b| ((b & 0xf) as usize) * 4).min(n);
    let msg = &pkt[ihl..n];
    let mut at = 0;
    for v in iov {
        let k = v.iov_len.min(msg.len() - at);
        // SAFETY: the guest's iovec buffers.
        user_try!(unsafe {
            crate::sys::user_memory::copy_bytes(
                msg[at..].as_ptr() as *const u8,
                v.iov_base as *mut u8,
                k,
            )
        });
        at += k;
    }
    Ok(Received {
        n: if flags & L_MSG_TRUNC != 0 {
            msg.len()
        } else {
            at
        } as i64,
        flags: if at < msg.len() { libc::MSG_TRUNC } else { 0 },
        ctrl,
        cred: None,
        name,
    })
}

/// What one host recvmsg returned: bytes, msg_flags, control length and
/// the sender's Linux address.
type HostRecv = (usize, i32, usize, Option<Vec<u8>>);

struct Received {
    /// Bytes delivered to the guest buffers (or the message length with
    /// MSG_TRUNC requested).
    n: i64,
    flags: i32,
    ctrl: IncomingControl,
    cred: Option<Cred>,
    name: Option<Vec<u8>>,
}

fn recvmsg_host(
    fd: i32,
    iov: &mut [libc::iovec],
    ctrl: &mut [u8],
    name: bool,
    flags: i32,
) -> Result<HostRecv, i64> {
    let mut sa: libc::sockaddr_storage = unsafe { std::mem::zeroed() };
    let mut m: libc::msghdr = unsafe { std::mem::zeroed() };
    if name {
        m.msg_name = (&mut sa as *mut libc::sockaddr_storage).cast();
        m.msg_namelen = std::mem::size_of::<libc::sockaddr_storage>() as u32;
    }
    m.msg_iov = iov.as_mut_ptr();
    m.msg_iovlen = iov.len() as i32;
    if !ctrl.is_empty() {
        m.msg_control = ctrl.as_mut_ptr().cast();
        m.msg_controllen = ctrl.len() as u32;
    }
    // SAFETY: a msghdr over live buffers.
    let r = unsafe { libc::recvmsg(fd, &mut m, flags) };
    if r < 0 {
        return Err(-(errno::last() as i64));
    }
    if m.msg_flags & libc::MSG_CTRUNC != 0 || ctrl.is_empty() {
        // Kernel receive may have discarded queued carrier descriptors.
        super::close_effects::note_socket_close();
    }
    let addr = (name && m.msg_namelen > 0)
        .then(|| linux_addr_of_host(&sa, m.msg_namelen))
        .flatten();
    Ok((r as usize, m.msg_flags, m.msg_controllen as usize, addr))
}

/// FIONREAD (SIOCINQ) of a socket the layer frames or speaks for, as
/// Linux answers it; `None` for the host's answer (a stream).
/// - netlink has no ioctl of its own and 0x541b is no socket ioctl
///   (`sock_do_ioctl`): ENOTTY.
/// - AF_UNIX (`unix_inq_len`): EINVAL while listening; for SOCK_DGRAM the
///   next datagram's length, for SOCK_SEQPACKET every queued record's,
///   without the layer's header; for SOCK_STREAM the host's count.
pub(super) fn fionread(fd: i32) -> Option<Result<i32, i64>> {
    let Some(Kind::Sock(s)) = fdtab::get(fd) else {
        return None;
    };
    match (&s.family, s.ty) {
        (Family::Inet(o), _) if o.link_udp.load(Ordering::Relaxed) => Some(
            get_int(fd, libc::SOL_SOCKET, libc::SO_NREAD)
                .map(|n| (n - 16).max(0))
                .ok_or_else(|| -(errno::last() as i64)),
        ),
        (Family::Netlink(_), _) => Some(Err(-(crate::errno::ENOTTY as i64))),
        (Family::Unix, _) if s.listening.load(Ordering::Relaxed) => Some(Err(-(EINVAL as i64))),
        (Family::Unix, SockType::Dgram) => Some(next_datagram(fd)),
        (Family::Unix, SockType::SeqPacket) => {
            let _g = s.recv.lock().unwrap();
            Some(queued_records(fd))
        }
        _ => None,
    }
}

/// The first queued datagram's payload: Darwin's SO_NREAD (the first
/// record's data), less the header of a framed one.
fn next_datagram(fd: i32) -> Result<i32, i64> {
    let Some(n) = get_int(fd, libc::SOL_SOCKET, libc::SO_NREAD) else {
        return Err(-(errno::last() as i64));
    };
    if (n as usize) < FRAME {
        return Ok(n);
    }
    let mut hdr = [0u8; FRAME];
    // SAFETY: peeking a header into local storage.
    let got = unsafe {
        libc::recv(
            fd,
            hdr.as_mut_ptr().cast(),
            FRAME,
            libc::MSG_PEEK | libc::MSG_DONTWAIT,
        )
    };
    if got == FRAME as isize && parse_header(&hdr).0 == DGRAM_MAGIC {
        Ok(n - FRAME as i32)
    } else {
        Ok(n)
    }
}

/// The payloads of the complete records queued on a SOCK_SEQPACKET's host
/// stream (each its header, then its length of data); a record whose rest
/// has not arrived is not queued yet.
fn queued_records(fd: i32) -> Result<i32, i64> {
    let mut n = 0i32;
    // SAFETY: FIONREAD into a local int.
    if unsafe { libc::ioctl(fd, libc::FIONREAD, &mut n) } < 0 {
        return Err(-(errno::last() as i64));
    }
    if n <= 0 {
        return Ok(0);
    }
    let mut buf = vec![0u8; n as usize];
    // SAFETY: peeking into a local buffer of its length.
    let got = unsafe {
        libc::recv(
            fd,
            buf.as_mut_ptr().cast(),
            buf.len(),
            libc::MSG_PEEK | libc::MSG_DONTWAIT,
        )
    };
    if got < 0 {
        return Err(-(errno::last() as i64));
    }
    let (mut at, mut total) = (0usize, 0i64);
    while at + FRAME <= got as usize {
        let (len, _) = parse_header(buf[at..at + FRAME].try_into().unwrap());
        let end = at + FRAME + len as usize;
        if end > got as usize {
            break;
        }
        total += len as i64;
        at = end;
    }
    Ok(total.min(i32::MAX as i64) as i32)
}

/// Receive exactly the bytes of `iov`, waiting as needed (the rest of a
/// frame whose start already arrived). Returns what arrived before EOF.
fn recv_exact(fd: i32, mut iov: Vec<libc::iovec>, flags: i32) -> Result<usize, i64> {
    let mut got = 0;
    iov.retain(|v| v.iov_len > 0);
    while !iov.is_empty() {
        match recvmsg_host(fd, &mut iov, &mut [], false, flags | libc::MSG_WAITALL) {
            Ok((0, ..)) => break,
            Ok((n, ..)) => {
                got += n;
                advance(&mut iov, n);
            }
            Err(e) if e == -(EAGAIN as i64) || e == -4 => {
                let w = fdtab::wait_for(fd, libc::POLLIN);
                if w < 0 && w != -4 {
                    return Err(w);
                }
            }
            Err(e) => return Err(e),
        }
    }
    Ok(got)
}

fn recv(
    input: &SocketInput,
    iov: &[libc::iovec],
    want_name: bool,
    ctrl_cap: usize,
    flags: u64,
) -> Result<Received, i64> {
    let socket = any_sock(input);
    // Unconnected datagrams need their source for interface accounting even
    // when the caller did not ask for its address.
    let want_name = want_name
        || socket
            .as_ref()
            .is_some_and(|s| s.ty == SockType::Dgram && matches!(&s.family, Family::Inet(_)));
    if let Some(s) = socket.as_ref().filter(|s| s.datagram()) {
        take_error(s, input.fd())?;
    }
    // `tcp_recvmsg` and `unix_stream_read_generic` return `sk_err` once
    // nothing is queued to read; an AF_UNIX datagram or seqpacket receive
    // before what is queued (`__skb_try_recv_datagram`).
    if let Some(s) = socket.as_ref().filter(|s| !s.datagram())
        && s.kept_error.load(Ordering::Relaxed) != 0
        && (s.ty != SockType::Stream
            || socket_info(input.fd()).is_some_and(|info| {
                u32::from_ne_bytes(info[SBI_CC..SBI_CC + 4].try_into().unwrap()) == 0
            }))
        && let kept @ 1.. = s.kept_error.swap(0, Ordering::Relaxed)
    {
        return Err(-(kept as i64));
    }
    let end = || Received {
        n: 0,
        flags: 0,
        ctrl: IncomingControl::default(),
        cred: None,
        name: None,
    };
    let shut = socket.as_ref().is_some_and(|s| received_shut(s));
    // A datagram socket shut for receiving is at end of file once its
    // queue is empty, where Darwin's receive waits; a non-blocking one
    // fails with EAGAIN as Darwin's does (`__skb_wait_for_more_packets`,
    // `__unix_dgram_recvmsg`).
    if shut
        && socket.as_ref().is_some_and(|s| s.ty == SockType::Dgram)
        && flags & L_MSG_DONTWAIT == 0
        // SAFETY: F_GETFL on the pinned socket.
        && unsafe { libc::fcntl(input.fd(), libc::F_GETFL) } & libc::O_NONBLOCK == 0
        && socket_info(input.fd()).is_some_and(|info| {
            u32::from_ne_bytes(info[SBI_CC..SBI_CC + 4].try_into().unwrap()) == 0
        })
    {
        return Ok(end());
    }
    let mut r = receive(input, iov, want_name, ctrl_cap, flags);
    // An AF_UNIX datagram peer's close, which Darwin's receive returns as
    // its ECONNRESET socket error, is none: the receive goes on.
    if let (Err(-104), Some(s)) = (&r, socket.as_ref().filter(|s| s.unix_datagram())) {
        s.peer_gone.store(true, Ordering::Relaxed);
        // Taken, which a peeking receive does not.
        get_int(input.fd(), libc::SOL_SOCKET, libc::SO_ERROR);
        r = receive(input, iov, want_name, ctrl_cap, flags);
    }
    let r = match r {
        Err(-107) if shut && socket.as_ref().is_some_and(|s| s.tcp()) => Ok(end()),
        Err(-107)
            if socket
                .as_ref()
                .is_some_and(|s| s.ty == SockType::Stream && matches!(s.family, Family::Unix)) =>
        {
            Err(-(EINVAL as i64))
        }
        r => r,
    }?;
    if flags & L_MSG_PEEK == 0
        && let Some(s) = socket
    {
        traffic::account(&s, input.fd(), false, r.n, r.name.as_deref());
    }
    Ok(r)
}

/// Whether `s` has a receive shutdown recorded where Darwin's failed
/// ([`kept`]): `tcp_recvmsg` then reads end of file before it fails an
/// unconnected socket with ENOTCONN, as a datagram socket's receive does
/// once its queue is empty. An AF_UNIX stream socket not connected fails
/// with EINVAL first (`unix_stream_read_generic`), whose Darwin
/// ENOTCONN the receive translates.
fn received_shut(s: &Sock) -> bool {
    s.shutdown.load(Ordering::Relaxed) & RCV_SHUTDOWN != 0
}

/// `sock_error` of datagram socket `s` on host `fd`, which
/// `__skb_try_recv_datagram` returns, taking it, before any queued
/// datagram, where Darwin's receive returns the datagrams first: the error
/// a recvmmsg kept, else the host socket's.
fn take_error(s: &Sock, fd: i32) -> Result<(), i64> {
    let kept = s.kept_error.swap(0, Ordering::Relaxed);
    if kept != 0 {
        return Err(-(kept as i64));
    }
    match get_int(fd, libc::SOL_SOCKET, libc::SO_ERROR).unwrap_or(0) {
        0 => Ok(()),
        error => Err(-(errno::from_darwin(error) as i64)),
    }
}

fn receive(
    input: &SocketInput,
    iov: &[libc::iovec],
    want_name: bool,
    ctrl_cap: usize,
    flags: u64,
) -> Result<Received, i64> {
    let fd = input.fd();
    if let Some(r) = recv_other(&input, iov, ctrl_cap, flags) {
        return r;
    }
    let s = sock(&input);
    let mut hctrl = IncomingControl::buffer(if ctrl_cap > 0 { ctrl_cap + 64 } else { 0 });
    let hflags = host_recv_flags(flags);
    let cap = iov_len(iov);
    let Some(s) = s else {
        let mut v = iov.to_vec();
        let (n, f, cl, name) = recvmsg_host(fd, &mut v, &mut hctrl, want_name, hflags)?;
        hctrl.truncate(cl);
        return Ok(Received {
            n: n as i64,
            flags: f,
            ctrl: hctrl,
            cred: None,
            name,
        });
    };
    let passcred = s.passcred.load(Ordering::Relaxed);
    match s.ty {
        SockType::Stream | SockType::Raw => {
            let mut v = iov.to_vec();
            let (n, f, cl, name) = recvmsg_host(fd, &mut v, &mut hctrl, want_name, hflags)?;
            hctrl.truncate(cl);
            Ok(Received {
                n: n as i64,
                flags: f,
                ctrl: hctrl,
                cred: if passcred && n > 0 {
                    peer_cred(fd)
                } else {
                    None
                },
                name,
            })
        }
        SockType::Dgram => {
            let mut hdr = [0u8; FRAME];
            let mut v = Vec::with_capacity(1 + iov.len());
            v.push(libc::iovec {
                iov_base: hdr.as_mut_ptr().cast(),
                iov_len: FRAME,
            });
            v.extend_from_slice(iov);
            let (n, f, cl, name) = recvmsg_host(fd, &mut v, &mut hctrl, want_name, hflags)?;
            hctrl.truncate(cl);
            let (magic, c) = parse_header(&hdr);
            if n >= FRAME && magic == DGRAM_MAGIC {
                return Ok(Received {
                    n: (n - FRAME) as i64,
                    flags: f,
                    ctrl: hctrl,
                    cred: passcred.then_some(c),
                    name,
                });
            }
            // Not framed (a host sender): move the data into place.
            let mut data = hdr[..n.min(FRAME)].to_vec();
            let rest = n.saturating_sub(FRAME);
            for p in prefix(iov, rest) {
                // SAFETY: bytes the kernel just wrote to the guest buffer.
                data.extend_from_slice(&user_try!(super::user_memory::read_exact(
                    p.iov_base as u64,
                    p.iov_len
                )));
            }
            let mut w = 0;
            for p in prefix(iov, data.len().min(cap)) {
                // SAFETY: guest buffer.
                user_try!(unsafe {
                    crate::sys::user_memory::copy_bytes(
                        data[w..].as_ptr() as *const u8,
                        p.iov_base as *mut u8,
                        p.iov_len,
                    )
                });
                w += p.iov_len;
            }
            Ok(Received {
                n: w as i64,
                flags: f | if data.len() > cap { libc::MSG_TRUNC } else { 0 },
                ctrl: hctrl,
                cred: if passcred { peer_cred(fd) } else { None },
                name,
            })
        }
        SockType::SeqPacket => {
            let _g = s.recv.lock().unwrap();
            let peek = flags & L_MSG_PEEK != 0;
            let dontwait = flags & L_MSG_DONTWAIT != 0;
            let mut hdr = [0u8; FRAME];
            let first = if dontwait { libc::MSG_DONTWAIT } else { 0 }
                | if peek { libc::MSG_PEEK } else { 0 };
            let mut v = [libc::iovec {
                iov_base: hdr.as_mut_ptr().cast(),
                iov_len: FRAME,
            }];
            // A blocking receive here honors O_NONBLOCK, SO_RCVTIMEO and
            // signals as Linux's does; the rest of the frame follows.
            let (n, first_flags, cl, _) = recvmsg_host(fd, &mut v, &mut hctrl, false, first)?;
            hctrl.truncate(cl);
            let mut got = n;
            if got == 0 {
                return Ok(Received {
                    n: 0,
                    flags: 0,
                    ctrl: hctrl,
                    cred: None,
                    name: None,
                });
            }
            let peekf = if peek { libc::MSG_PEEK } else { 0 };
            if got < FRAME {
                if peek {
                    got = recv_exact(fd, vec![v[0]], libc::MSG_PEEK)?;
                } else {
                    let rest = libc::iovec {
                        iov_base: hdr[got..].as_mut_ptr().cast(),
                        iov_len: FRAME - got,
                    };
                    got += recv_exact(fd, vec![rest], 0)?;
                }
                if got < FRAME {
                    drop(hctrl);
                    return Ok(Received {
                        n: 0,
                        flags: first_flags,
                        ctrl: IncomingControl::default(),
                        cred: None,
                        name: None,
                    });
                }
            }
            let (len, c) = parse_header(&hdr);
            let len = len as usize;
            let copy = len.min(cap);
            if peek {
                let mut buf = vec![0u8; FRAME + copy];
                let n = recv_exact(
                    fd,
                    vec![libc::iovec {
                        iov_base: buf.as_mut_ptr().cast(),
                        iov_len: buf.len(),
                    }],
                    peekf,
                )?;
                let mut w = 0;
                for p in prefix(iov, n.saturating_sub(FRAME)) {
                    // SAFETY: guest buffer.
                    {
                        user_try!(unsafe {
                            crate::sys::user_memory::copy_bytes(
                                buf[FRAME + w..].as_ptr() as *const u8,
                                p.iov_base as *mut u8,
                                p.iov_len,
                            )
                        })
                    };
                    w += p.iov_len;
                }
            } else {
                recv_exact(fd, prefix(iov, copy), 0)?;
                let mut left = len - copy;
                let mut scratch = [0u8; 4096];
                while left > 0 {
                    let k = left.min(scratch.len());
                    let n = recv_exact(
                        fd,
                        vec![libc::iovec {
                            iov_base: scratch.as_mut_ptr().cast(),
                            iov_len: k,
                        }],
                        0,
                    )?;
                    if n == 0 {
                        break;
                    }
                    left -= n;
                }
            }
            Ok(Received {
                n: if flags & L_MSG_TRUNC != 0 {
                    len as i64
                } else {
                    copy as i64
                },
                flags: first_flags | if len > cap { libc::MSG_TRUNC } else { 0 },
                ctrl: hctrl,
                cred: passcred.then_some(c),
                name: s.peer.lock().unwrap().clone(),
            })
        }
    }
}

// ---- syscalls ---------------------------------------------------------------

pub fn sendto(a: [u64; 6]) -> i64 {
    super::close_effects::run(|| {
        let input = match SocketInput::capture(a[0] as i32) {
            Ok(input) => input,
            Err(error) => return error,
        };
        let iov = [libc::iovec {
            iov_base: a[1] as *mut _,
            iov_len: a[2] as usize,
        }];
        send(&input, &iov, Some((a[4], a[5] as u32)), None, a[3])
    })
}

pub fn recvfrom(a: [u64; 6]) -> i64 {
    super::close_effects::run(|| {
        let input = match SocketInput::capture(a[0] as i32) {
            Ok(input) => input,
            Err(error) => return error,
        };
        let (buf, len, flags, addr, addrlen) = (a[1], a[2] as usize, a[3], a[4], a[5]);
        let iov = [libc::iovec {
            iov_base: buf as *mut _,
            iov_len: len,
        }];
        match recv(&input, &iov, addr != 0, 0, flags) {
            Ok(r) => {
                if addr != 0
                    && let Some(n) = &r.name
                {
                    user_try!(put_addr(n, addr, addrlen));
                } else if addr != 0 && addrlen != 0 {
                    // SAFETY: guest socklen_t.
                    user_write!(addrlen, u32, 0);
                }
                r.n
            }
            Err(e) => e,
        }
    })
}

/// Linux arm64 `struct msghdr`.
#[repr(C)]
#[derive(Clone, Copy)]
struct LinuxMsghdr {
    name: u64,
    namelen: u32,
    _pad: u32,
    iov: u64,
    iovlen: u64,
    control: u64,
    controllen: u64,
    flags: i32,
    _pad2: u32,
}
const _: () = assert!(std::mem::size_of::<LinuxMsghdr>() == 56);

fn sendmsg_one(input: &SocketInput, m: &LinuxMsghdr, flags: u64) -> i64 {
    let iov = match guest_iov(m.iov, m.iovlen) {
        Ok(v) => v,
        Err(e) => return e,
    };
    send(
        &input,
        &iov,
        (m.name != 0).then_some((m.name, m.namelen)),
        Some((m.control, m.controllen as usize)),
        flags,
    )
}

fn recvmsg_one(input: &SocketInput, mp: u64, flags: u64) -> i64 {
    // SAFETY: guest struct msghdr.
    let mut m = user_read!(mp, LinuxMsghdr);
    let iov = match guest_iov(m.iov, m.iovlen) {
        Ok(v) => v,
        Err(e) => return e,
    };
    let mut r = match recv(&input, &iov, m.name != 0, m.controllen as usize, flags) {
        Ok(r) => r,
        Err(e) => return e,
    };
    let stamp = any_sock(input).map_or(0, |s| s.stamp.load(Ordering::Relaxed));
    let (cl, ctrunc) = match control_to_guest(
        &mut r.ctrl,
        r.cred,
        stamp,
        flags & L_MSG_CMSG_CLOEXEC != 0,
        m.control,
        m.controllen as usize,
    ) {
        Ok(value) => value,
        Err(error) => return error,
    };
    m.controllen = cl as u64;
    m.flags = linux_msg_flags(r.flags) | ctrunc;
    if m.name != 0 {
        match &r.name {
            Some(n) => {
                let k = n.len().min(m.namelen as usize);
                // SAFETY: guest name buffer of namelen bytes.
                user_try!(unsafe {
                    crate::sys::user_memory::copy_bytes(
                        n.as_ptr() as *const u8,
                        m.name as *mut u8,
                        k,
                    )
                });
                m.namelen = n.len() as u32;
            }
            None => m.namelen = 0,
        }
    }
    // SAFETY: guest struct msghdr.
    user_write!(mp, LinuxMsghdr, m);
    r.n
}

pub fn sendmsg(a: [u64; 6]) -> i64 {
    super::close_effects::run(|| {
        let input = match SocketInput::capture(a[0] as i32) {
            Ok(input) => input,
            Err(error) => return error,
        };
        // SAFETY: guest struct msghdr.
        let m = user_read!(a[1], LinuxMsghdr);
        sendmsg_one(&input, &m, a[2])
    })
}

pub fn recvmsg(a: [u64; 6]) -> i64 {
    super::close_effects::run(|| {
        let input = match SocketInput::capture(a[0] as i32) {
            Ok(input) => input,
            Err(error) => return error,
        };
        recvmsg_one(&input, a[1], a[2])
    })
}

/// Linux `struct mmsghdr`: a msghdr and the byte count, 64 bytes.
const MMSG: u64 = 64;

pub fn sendmmsg(a: [u64; 6]) -> i64 {
    super::close_effects::run(|| {
        let input = match SocketInput::capture(a[0] as i32) {
            Ok(input) => input,
            Err(error) => return error,
        };
        let (vec, n, flags) = (a[1], a[2].min(1024), a[3]);
        for i in 0..n {
            let p = vec + i * MMSG;
            // SAFETY: guest mmsghdr array.
            let m = user_read!(p, LinuxMsghdr);
            let r = sendmsg_one(&input, &m, flags);
            if r < 0 {
                return if i > 0 { i as i64 } else { r };
            }
            // SAFETY: msg_len follows the msghdr.
            user_write!(p + 56, u32, r as u32);
        }
        n as i64
    })
}

pub fn recvmmsg(a: [u64; 6]) -> i64 {
    super::close_effects::run(|| {
        let input = match SocketInput::capture(a[0] as i32) {
            Ok(input) => input,
            Err(error) => return error,
        };
        const L_MSG_WAITFORONE: u64 = 0x10000;
        let (vec, n, mut flags) = (a[1], a[2].min(1024), a[3]);
        for i in 0..n {
            let p = vec + i * MMSG;
            let r = recvmsg_one(&input, p, flags & !L_MSG_WAITFORONE);
            if r < 0 {
                if i == 0 {
                    return r;
                }
                if r != -(crate::errno::EAGAIN as i64)
                    && let Some(s) = any_sock(&input)
                {
                    s.kept_error.store(-r as i32, Ordering::Relaxed);
                }
                return i as i64;
            }
            // SAFETY: msg_len follows the msghdr.
            user_write!(p + 56, u32, r as u32);
            if flags & L_MSG_WAITFORONE != 0 {
                flags |= L_MSG_DONTWAIT;
            }
        }
        n as i64
    })
}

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
#[cfg(feature = "native-fork")]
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

/// read/readv on a socket with Linux state (a plain host read, accounted,
/// for AF_INET options).
pub(super) fn read_pinned(pin: &fdtab::Pinned, iov: &[libc::iovec]) -> Option<i64> {
    let input = match SocketInput::checked(SocketPin::Borrowed(pin)) {
        Ok(input) => input,
        Err(error) => return Some(error),
    };
    let s = any_sock(&input)?;
    // Linux sock_read_iter returns before receiving when the iovec is empty.
    if s.ty == SockType::Dgram && matches!(&s.family, Family::Inet(_)) && iov_len(iov) == 0 {
        return Some(0);
    }
    if let Family::Inet(o) = &s.family
        && s.ty != SockType::Dgram
        && !o.icmp4.load(Ordering::Relaxed)
        && !o.link_udp.load(Ordering::Relaxed)
    {
        // A raw socket's read is `raw_recvmsg`'s.
        if s.datagram()
            && let Err(error) = take_error(&s, input.fd())
        {
            return Some(error);
        }
        // SAFETY: the guest's iovec buffers.
        let r =
            errno::check(unsafe { libc::readv(input.fd(), iov.as_ptr(), iov.len() as i32) } as i64);
        let r = if r == -107 && s.tcp() && received_shut(&s) {
            0
        } else {
            r
        };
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
            dhcp_to_router(fd, &s, iov, None).unwrap_or_else(|| {
                // SAFETY: the guest's iovec buffers.
                errno::check(unsafe { libc::writev(fd, iov.as_ptr(), iov.len() as i32) } as i64)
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
    Some(send(&input, iov, None, None, 0))
}

// ---- options -----------------------------------------------------------------

const L_SO_DEBUG: u64 = 1;
const L_SO_REUSEADDR: u64 = 2;
const L_SO_TYPE: u64 = 3;
const L_SO_ERROR: u64 = 4;
const L_SO_DONTROUTE: u64 = 5;
const L_SO_BROADCAST: u64 = 6;
const L_SO_SNDBUF: u64 = 7;
const L_SO_RCVBUF: u64 = 8;
const L_SO_KEEPALIVE: u64 = 9;
const L_SO_OOBINLINE: u64 = 10;
const L_SO_PRIORITY: u64 = 12;
const L_SO_BINDTODEVICE: u64 = 25;
const L_SO_ATTACH_FILTER: u64 = 26;
const L_SO_DETACH_FILTER: u64 = 27;
const L_SO_MARK: u64 = 36;
const L_SO_LINGER: u64 = 13;
const L_SO_REUSEPORT: u64 = 15;
const L_SO_PASSCRED: u64 = 16;
const L_SO_PEERCRED: u64 = 17;
const L_SO_RCVLOWAT: u64 = 18;
const L_SO_SNDLOWAT: u64 = 19;
const L_SO_RCVTIMEO: u64 = 20;
const L_SO_SNDTIMEO: u64 = 21;
const L_SO_ACCEPTCONN: u64 = 30;
const L_SO_SNDBUFFORCE: u64 = 32;
const L_SO_RCVBUFFORCE: u64 = 33;
const L_SO_PROTOCOL: u64 = 38;
const L_SO_DOMAIN: u64 = 39;
const L_SO_RCVTIMEO_NEW: u64 = 66;
const L_SO_SNDTIMEO_NEW: u64 = 67;

const L_SO_TIMESTAMP_OLD: u64 = 29;
const L_SO_TIMESTAMPNS_OLD: u64 = 35;
const L_SO_TIMESTAMP_NEW: u64 = 63;
const L_SO_TIMESTAMPNS_NEW: u64 = 64;
/// `Sock::stamp`: SOCK_RCVTSTAMP, SOCK_RCVTSTAMPNS, SOCK_TSTAMP_NEW.
const STAMP: u8 = 1;
const STAMP_NS: u8 = 2;
const STAMP_NEW: u8 = 4;

const IPPROTO_IP: u64 = 0;
const L_IP_TOS: i32 = 1;
const L_IP_TTL: i32 = 2;
/// Darwin's IP_RECVRETOPTS, Linux's IP_RETOPTS (7): a flag asking for the
/// options of a reply to each datagram received. (Darwin's IP_RETOPTS is
/// Linux's IP_OPTIONS.)
const IP_RECVRETOPTS: i32 = 6;
const L_IP_MULTICAST_ALL: u64 = 49;
const IPPROTO_ICMP: u64 = 1;
const IPPROTO_TCP: u64 = 6;
const L_TCP_MAXSEG: u64 = 2;
const L_TCP_USER_TIMEOUT: u64 = 18;
/// TCP_MIN_MSS, MAX_TCP_WINDOW and TCP_MSS_DEFAULT.
const TCP_MIN_MSS: i32 = 88;
const MAX_TCP_WINDOW: i32 = 32767;
const TCP_MSS_DEFAULT: i32 = 536;
/// Darwin's TCP_RXT_CONNDROPTIME: seconds of unacknowledged retransmission
/// before the connection drops.
const TCP_RXT_CONNDROPTIME: i32 = 0x80;
const IPPROTO_IPV6: u64 = 41;

/// `net.core.wmem_max` and `rmem_max`: the kernel's defaults, which no
/// guest sysctl changes here.
const WMEM_MAX: u32 = 212_992;
const RMEM_MAX: u32 = 212_992;
/// `SOCK_MIN_SNDBUF`, `SOCK_MIN_RCVBUF`: `TCP_SKB_MIN_TRUESIZE` (2048 and an
/// aligned `struct sk_buff`), twice for sending.
const SOCK_MIN_SNDBUF: i32 = 4608;
const SOCK_MIN_RCVBUF: i32 = 2304;
/// `CAP_NET_ADMIN`.
const CAP_NET_ADMIN: u32 = 12;

/// `sk_setsockopt`'s SO_SNDBUF, SO_RCVBUF and their FORCE forms
/// (socket(7)): the size capped at `wmem_max`/`rmem_max` unless forced
/// (CAP_NET_ADMIN), then doubled for the kernel's bookkeeping, at least the
/// minimum, which is what getsockopt reports. The host buffer holds that
/// size and Darwin reports what it holds; a forced size past Darwin's limit
/// holds, and reports, that limit.
fn set_buffer(fd: i32, opt: u64, v: i32) -> i64 {
    let force = matches!(opt, L_SO_SNDBUFFORCE | L_SO_RCVBUFFORCE);
    if force && !super::cred::capable(CAP_NET_ADMIN) {
        return -(errno::EPERM as i64);
    }
    let send = matches!(opt, L_SO_SNDBUF | L_SO_SNDBUFFORCE);
    // A forced size below zero is zero; an unforced one is compared as
    // unsigned (`min_t(u32, ...)`), so a negative one is the maximum.
    let requested = match (force, send) {
        (true, _) => v.max(0),
        (false, true) => (v as u32).min(WMEM_MAX) as i32,
        (false, false) => (v as u32).min(RMEM_MAX) as i32,
    };
    let (host, min) = if send {
        (libc::SO_SNDBUF, SOCK_MIN_SNDBUF)
    } else {
        (libc::SO_RCVBUF, SOCK_MIN_RCVBUF)
    };
    let size = (requested.min(i32::MAX / 2) * 2).max(min);
    // SAFETY: an int option on the host socket.
    let set = |n: i32| unsafe {
        libc::setsockopt(fd, libc::SOL_SOCKET, host, (&n as *const i32).cast(), 4)
    };
    if set(size) == 0 {
        return 0;
    }
    let error = errno::last();
    if error != libc::ENOBUFS {
        return -(error as i64);
    }
    // Past Darwin's limit, `kern.ipc.maxsockbuf`: the most it holds.
    let mut max = 0i32;
    let mut len = std::mem::size_of::<i32>();
    // SAFETY: an int sysctl into a local of its size.
    let read = unsafe {
        libc::sysctlbyname(
            c"kern.ipc.maxsockbuf".as_ptr(),
            (&mut max as *mut i32).cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if read == 0 && max < size && set(max) == 0 {
        return 0;
    }
    -(error as i64)
}

/// Darwin (level, option) of a plain int option.
fn int_option(level: u64, opt: u64) -> Option<(i32, i32)> {
    Some(match (level, opt) {
        (1, L_SO_DEBUG) => (libc::SOL_SOCKET, libc::SO_DEBUG),
        (1, L_SO_REUSEADDR) => (libc::SOL_SOCKET, libc::SO_REUSEADDR),
        (1, L_SO_DONTROUTE) => (libc::SOL_SOCKET, libc::SO_DONTROUTE),
        (1, L_SO_BROADCAST) => (libc::SOL_SOCKET, libc::SO_BROADCAST),
        (1, L_SO_SNDBUF) => (libc::SOL_SOCKET, libc::SO_SNDBUF),
        (1, L_SO_RCVBUF) => (libc::SOL_SOCKET, libc::SO_RCVBUF),
        (1, L_SO_KEEPALIVE) => (libc::SOL_SOCKET, libc::SO_KEEPALIVE),
        (1, L_SO_OOBINLINE) => (libc::SOL_SOCKET, libc::SO_OOBINLINE),
        (1, L_SO_REUSEPORT) => (libc::SOL_SOCKET, libc::SO_REUSEPORT),
        (1, L_SO_RCVLOWAT) => (libc::SOL_SOCKET, libc::SO_RCVLOWAT),
        (1, L_SO_SNDLOWAT) => (libc::SOL_SOCKET, libc::SO_SNDLOWAT),
        (1, L_SO_ACCEPTCONN) => (libc::SOL_SOCKET, libc::SO_ACCEPTCONN),
        (IPPROTO_TCP, 1) => (libc::IPPROTO_TCP, libc::TCP_NODELAY),
        (IPPROTO_TCP, 4) => (libc::IPPROTO_TCP, libc::TCP_KEEPALIVE),
        (IPPROTO_TCP, 5) => (libc::IPPROTO_TCP, libc::TCP_KEEPINTVL),
        (IPPROTO_TCP, 6) => (libc::IPPROTO_TCP, libc::TCP_KEEPCNT),
        (IPPROTO_IP, 1) => (libc::IPPROTO_IP, libc::IP_TOS),
        (IPPROTO_IP, 2) => (libc::IPPROTO_IP, libc::IP_TTL),
        (IPPROTO_IP, 7) => (libc::IPPROTO_IP, IP_RECVRETOPTS),
        (IPPROTO_IP, 12) => (libc::IPPROTO_IP, libc::IP_RECVTTL),
        (IPPROTO_IP, 13) => (libc::IPPROTO_IP, libc::IP_RECVTOS),
        (IPPROTO_IPV6, 16) => (libc::IPPROTO_IPV6, libc::IPV6_UNICAST_HOPS),
        (IPPROTO_IPV6, 26) => (libc::IPPROTO_IPV6, libc::IPV6_V6ONLY),
        _ => return None,
    })
}

fn put_opt(v: &[u8], out: u64, outlen: u64) -> i64 {
    // SAFETY: guest option buffer and socklen_t.
    {
        let cap = user_read!(outlen, u32) as usize;
        let n = cap.min(v.len());
        user_try!(unsafe {
            crate::sys::user_memory::copy_bytes(v.as_ptr() as *const u8, out as *mut u8, n)
        });
        user_write!(outlen, u32, n as u32);
    }
    0
}

pub fn setsockopt(a: [u64; 6]) -> i64 {
    let input = match SocketInput::capture(a[0] as i32) {
        Ok(input) => input,
        Err(error) => return error,
    };
    let (fd, level, opt, val, len) = (input.fd(), a[1], a[2], a[3], a[4] as u32);
    let int = || {
        if len < 4 {
            None
        } else {
            // SAFETY: guest int option value.
            Some(unsafe { super::user_memory::read_value::<i32>(val) })
        }
    };
    if level == 1
        && matches!(
            opt,
            L_SO_SNDBUF | L_SO_RCVBUF | L_SO_SNDBUFFORCE | L_SO_RCVBUFFORCE
        )
    {
        let Some(v) = int() else {
            return -(EINVAL as i64);
        };
        let v = user_try!(v);
        return set_buffer(fd, opt, v);
    }
    if let Some((l, o)) = int_option(level, opt) {
        let Some(v) = int() else {
            return -(EINVAL as i64);
        };
        let v = user_try!(v);
        if l == libc::SOL_SOCKET
            && o == libc::SO_REUSEADDR
            && get_int(fd, libc::SOL_SOCKET, libc::SO_TYPE) == Some(libc::SOCK_DGRAM)
        {
            // Datagram sockets that all set SO_REUSEADDR share a port on
            // Linux (socket(7)); on Darwin that takes SO_REUSEPORT too.
            // SAFETY: an int option.
            let r = unsafe {
                libc::setsockopt(fd, l, libc::SO_REUSEPORT, (&v as *const i32).cast(), 4)
            };
            if r < 0 {
                return -(errno::last() as i64);
            }
        }
        // SAFETY: an int option.
        let result =
            errno::check(
                unsafe { libc::setsockopt(fd, l, o, (&v as *const i32).cast(), 4) } as i64,
            );
        if result == 0 && level == 1 && opt == L_SO_REUSEPORT {
            if let Some(s) = any_sock(&input) {
                if let Family::Inet(o) = &s.family {
                    if o.link_udp.load(Ordering::Relaxed) {
                        if let Err(error) = link_udp::update(fd, None, Some(v != 0)) {
                            return -(error as i64);
                        }
                    }
                    o.reuseport.store(v != 0, Ordering::Relaxed);
                }
            }
        }
        if result == 0 && l == libc::SOL_SOCKET && o == libc::SO_KEEPALIVE && v != 0 {
            if let Some(socket) = any_sock(&input) {
                if let Some(owner) = socket.inet_owner.lock().unwrap().as_mut() {
                    owner.probes_known = false;
                }
            }
        }
        return result;
    }
    if let Some(r) = setsockopt_other(&input, level, opt, val, len) {
        return r;
    }
    match (level, opt) {
        (
            1,
            L_SO_TIMESTAMP_OLD | L_SO_TIMESTAMPNS_OLD | L_SO_TIMESTAMP_NEW | L_SO_TIMESTAMPNS_NEW,
        ) => {
            let Some(v) = int() else {
                return -(EINVAL as i64);
            };
            let v = user_try!(v);
            // sock_set_timestamp; Darwin's SO_TIMESTAMP gives the time of
            // each, to the microsecond.
            let on = (v != 0) as i32;
            // SAFETY: an int option on the host socket.
            let r = unsafe {
                libc::setsockopt(
                    fd,
                    libc::SOL_SOCKET,
                    libc::SO_TIMESTAMP,
                    (&on as *const i32).cast(),
                    4,
                )
            };
            if r < 0 {
                return -(errno::last() as i64);
            }
            if let Some(s) = any_sock(&input) {
                let new = matches!(opt, L_SO_TIMESTAMP_NEW | L_SO_TIMESTAMPNS_NEW);
                let ns = matches!(opt, L_SO_TIMESTAMPNS_OLD | L_SO_TIMESTAMPNS_NEW);
                let stamp = if v == 0 {
                    0
                } else {
                    STAMP | if ns { STAMP_NS } else { 0 }
                } | if new { STAMP_NEW } else { 0 };
                s.stamp.store(stamp, Ordering::Relaxed);
            }
            0
        }
        (1, L_SO_PASSCRED) => {
            let Some(v) = int() else {
                return -(EINVAL as i64);
            };
            let v = user_try!(v);
            match any_sock(&input) {
                Some(s) => s.passcred.store(v != 0, Ordering::Relaxed),
                None => {
                    if let Err(e) = is_socket(fd) {
                        return e;
                    }
                }
            }
            0
        }
        (1, L_SO_RCVTIMEO | L_SO_SNDTIMEO | L_SO_RCVTIMEO_NEW | L_SO_SNDTIMEO_NEW) => {
            if len < 16 {
                return -(EINVAL as i64);
            }
            // SAFETY: guest struct timeval { i64, i64 }.
            let t = user_read!(val, [i64; 2]);
            let tv = libc::timeval {
                tv_sec: t[0],
                tv_usec: t[1] as i32,
            };
            let o = if matches!(opt, L_SO_RCVTIMEO | L_SO_RCVTIMEO_NEW) {
                libc::SO_RCVTIMEO
            } else {
                libc::SO_SNDTIMEO
            };
            // SAFETY: a timeval option.
            errno::check(unsafe {
                libc::setsockopt(
                    fd,
                    libc::SOL_SOCKET,
                    o,
                    (&tv as *const libc::timeval).cast(),
                    std::mem::size_of::<libc::timeval>() as u32,
                )
            } as i64)
        }
        (1, L_SO_LINGER) => {
            if len < 8 {
                return -(EINVAL as i64);
            }
            if sock(&input).is_some_and(|s| s.ty != SockType::Stream) {
                // The linger time is the socket's marker; AF_UNIX sockets
                // have nothing to linger for.
                return 0;
            }
            // SAFETY: struct linger is { int, int } on both.
            errno::check(unsafe {
                libc::setsockopt(fd, libc::SOL_SOCKET, libc::SO_LINGER, val as *const _, 8)
            } as i64)
        }
        // Queueing priority only orders the device queue on Linux.
        (1, L_SO_PRIORITY) => 0,
        _ => -ENOPROTOOPT,
    }
}

/// The AF_INET options, netlink options and packet filters. None: not
/// one of them.
fn setsockopt_other(input: &SocketInput, level: u64, opt: u64, val: u64, len: u32) -> Option<i64> {
    let fd = input.fd();
    let s = any_sock(&input);
    let int = || {
        // SAFETY: a guest int option value.
        if len >= 4 {
            Some(unsafe { super::user_memory::read_value::<u32>(val) })
        } else {
            None
        }
    };
    Some(match (level, opt, s.as_deref().map(|s| &s.family)) {
        (super::netlink::SOL_NETLINK, _, Some(Family::Netlink(n))) => match int() {
            Some(v) => super::netlink::setsockopt(n, opt, user_try!(v)),
            None => -(EINVAL as i64),
        },
        (1, L_SO_ATTACH_FILTER, Some(Family::Packet(p))) => {
            super::packet::attach_filter(p, val, len)
        }
        (1, L_SO_DETACH_FILTER, Some(Family::Packet(p))) => super::packet::detach_filter(p),
        (1, L_SO_MARK | L_SO_BINDTODEVICE, None | Some(Family::Inet(_)))
        | (IPPROTO_IP, L_IP_MULTICAST_ALL, None | Some(Family::Inet(_)))
        | (IPPROTO_TCP, L_TCP_MAXSEG | L_TCP_USER_TIMEOUT, None | Some(Family::Inet(_))) => {
            if let Err(e) = is_socket(fd) {
                return Some(e);
            }
            let s = match s {
                Some(s) => s,
                None => return None,
            };
            let Family::Inet(o) = &s.family else {
                unreachable!()
            };
            inet_option(fd, o, opt, val, len)
        }
        _ => return None,
    })
}

/// SO_MARK (CAP_NET_ADMIN), SO_BINDTODEVICE, IP_MULTICAST_ALL and
/// TCP_USER_TIMEOUT on an AF_INET/AF_INET6 socket.
///
/// IP_MULTICAST_ALL off limits a socket's multicast to the groups it
/// joined itself (ip(7)). Darwin delivers multicast that way whatever the
/// flag (`udp_input` skips sockets without their own memberships), so the
/// flag is recorded for getsockopt; a socket that keeps it on does not get
/// the groups other sockets joined (#524).
fn inet_option(fd: i32, o: &InetOpts, opt: u64, val: u64, len: u32) -> i64 {
    if opt == L_TCP_MAXSEG {
        // tcp(7): the MSS to announce and clamp to, 88 to 32767 (0
        // clears it), which takes effect at connect. Darwin only lowers its
        // current MSS, to no less than its minmss less headers: the host
        // gets the value where it can take it.
        if len < 4 {
            return -(EINVAL as i64);
        }
        // SAFETY: a guest int option value.
        let v = user_read!(val, i32);
        if v != 0 && !(TCP_MIN_MSS..=MAX_TCP_WINDOW).contains(&v) {
            return -(EINVAL as i64);
        }
        if v != 0 && get_int(fd, libc::IPPROTO_TCP, libc::TCP_MAXSEG).is_some_and(|h| v < h) {
            // SAFETY: an int option on the host socket.
            unsafe {
                libc::setsockopt(
                    fd,
                    libc::IPPROTO_TCP,
                    libc::TCP_MAXSEG,
                    (&v as *const i32).cast(),
                    4,
                )
            };
        }
        o.user_mss.store(v as u32, Ordering::Relaxed);
        return 0;
    }
    if opt == L_TCP_USER_TIMEOUT {
        // tcp(7): the milliseconds transmitted data may stay unacknowledged
        // before the connection closes, 0 the system default. Darwin counts
        // whole seconds, so the host gets the timeout rounded up.
        if len < 4 {
            return -(EINVAL as i64);
        }
        // SAFETY: a guest int option value.
        let ms = user_read!(val, i32);
        if ms < 0 {
            return -(EINVAL as i64);
        }
        let secs = (ms as u32).div_ceil(1000) as i32;
        // SAFETY: an int option on the host socket.
        let r = unsafe {
            libc::setsockopt(
                fd,
                libc::IPPROTO_TCP,
                TCP_RXT_CONNDROPTIME,
                (&secs as *const i32).cast(),
                4,
            )
        };
        if r < 0 {
            return -(errno::last() as i64);
        }
        o.user_timeout.store(ms as u32, Ordering::Relaxed);
        return 0;
    }
    if opt == L_IP_MULTICAST_ALL {
        // ip_setsockopt reads an int, or one byte from a shorter value.
        // SAFETY: the guest's option value of `len` bytes.
        let v = match len {
            0 => return -(EINVAL as i64),
            1..4 => user_read!(val, u8) as i32,
            _ => user_read!(val, i32),
        };
        if v != 0 && v != 1 {
            return -(EINVAL as i64);
        }
        o.multicast_own.store(v == 0, Ordering::Relaxed);
        return 0;
    }
    if opt == L_SO_MARK {
        if len < 4 {
            return -(EINVAL as i64);
        }
        if !super::cred::capable(12) {
            return -1; // EPERM
        }
        // SAFETY: a guest int option value.
        o.mark.store(user_read!(val, u32), Ordering::Relaxed);
        return 0;
    }
    // SAFETY: the guest's device name of `len` bytes.
    let name = user_try!(crate::sys::user_memory::read_exact(
        val,
        (len as usize).min(16)
    ));
    let end = name.iter().position(|&b| b == 0).unwrap_or(name.len());
    let name = String::from_utf8_lossy(&name[..end]).into_owned();
    let index = match super::netif::host_index_of(&name) {
        Ok(i) => i,
        Err(e) => return -(e as i64),
    };
    let host_index = if o.link_udp.load(Ordering::Relaxed) {
        0
    } else {
        index
    };
    if let Err(e) = bind_host_interface(fd, host_index) {
        return -(e as i64);
    }
    let bound = !name.is_empty();
    *o.device.lock().unwrap() = name;
    // The device stays bound when the Mac's interface behind it changes:
    // this process follows the Mac's network to bind the new one
    // (`rebind_devices`).
    if bound {
        super::uplink::watch(super::netif::refresh);
    }
    0
}

/// Binds host socket `fd` to host interface `index` (0 for none):
/// IP_BOUND_IF or IPV6_BOUND_IF, by the socket's family.
fn bind_host_interface(fd: i32, index: u32) -> Result<(), errno::Errno> {
    let mut sa: libc::sockaddr_storage = unsafe { std::mem::zeroed() };
    let mut sl = std::mem::size_of::<libc::sockaddr_storage>() as u32;
    // SAFETY: getsockname into local storage.
    unsafe { libc::getsockname(fd, (&mut sa as *mut libc::sockaddr_storage).cast(), &mut sl) };
    let v6 = sa.ss_family as i32 == libc::AF_INET6;
    let (l, o) = if v6 {
        (libc::IPPROTO_IPV6, libc::IPV6_BOUND_IF)
    } else {
        (libc::IPPROTO_IP, libc::IP_BOUND_IF)
    };
    let i = index as i32;
    // SAFETY: an int option on the host socket.
    if unsafe { libc::setsockopt(fd, l, o, (&i as *const i32).cast(), 4) } < 0 {
        return Err(errno::last());
    }
    Ok(())
}

/// SO_BINDTODEVICE binds a socket to the device, whichever of the Mac's
/// interfaces is behind it: this process's sockets bound to a device move
/// to the interface behind it now, `uplink` (the Mac moving from Wi-Fi to
/// cable).
pub(super) fn rebind_devices(uplink: u32) {
    let bound = fdtab::fds_where(
        |k| matches!(k, Kind::Sock(s) if matches!(&s.family, Family::Inet(o) if !o.device.lock().unwrap().is_empty())),
    );
    for (fd, kind) in bound {
        let Kind::Sock(s) = kind else { continue };
        let Family::Inet(o) = &s.family else { continue };
        if o.link_udp.load(Ordering::Relaxed) {
            continue;
        }
        let name = o.device.lock().unwrap().clone();
        let rebound =
            super::netif::host_index_with(&name, uplink).and_then(|i| bind_host_interface(fd, i));
        if let Err(e) = rebound {
            crate::diag!("[linux-abi] net: rebinding fd {fd} to device {name}: errno {e}");
        }
    }
}

/// The protocol of a host socket (`soi_protocol` of its
/// PROC_PIDFDSOCKETINFO): IPPROTO_UDP for a UDP socket, 0 for AF_UNIX.
/// libcore exempts UDP connects from StrictMode's network check by it.
fn host_protocol(fd: i32) -> i32 {
    const PROC_PIDFDSOCKETINFO: i32 = 3;
    /// sizeof(struct socket_fdinfo) and offsetof(.psi.soi_protocol).
    const SIZE: usize = 792;
    const PROTOCOL: usize = 180;
    let mut info = [0u8; SIZE];
    // SAFETY: proc_pidfdinfo into a buffer of the struct's size.
    let n = unsafe {
        libc::proc_pidfdinfo(
            libc::getpid(),
            fd,
            PROC_PIDFDSOCKETINFO,
            info.as_mut_ptr().cast(),
            SIZE as i32,
        )
    };
    if n as usize != SIZE {
        return 0;
    }
    i32::from_ne_bytes(info[PROTOCOL..PROTOCOL + 4].try_into().unwrap())
}

/// sizeof(struct socket_fdinfo), and offsetof its `.psi.soi_state`,
/// `.psi.soi_error` and `.psi.soi_rcv.sbi_cc`.
const SOCKET_FDINFO: usize = 792;
const SOI_OPTIONS: usize = 188;
const SOI_STATE: usize = 192;
const SOI_ERROR: usize = 202;
const SBI_CC: usize = 208;
/// `soi_proto.pri_un.unsi_conn_pcb`.
const UNSI_CONN_PCB: usize = 272;
/// Darwin's `soi_state` flags of a shut direction.
const SS_CANTSENDMORE: i16 = 0x10;
const SS_CANTRCVMORE: i16 = 0x20;

/// Guest socket `fd`'s PROC_PIDFDSOCKETINFO; None for any other fd.
fn socket_info(fd: i32) -> Option<[u8; SOCKET_FDINFO]> {
    if !matches!(fdtab::get(fd), Some(Kind::Sock(_))) {
        return None;
    }
    const PROC_PIDFDSOCKETINFO: i32 = 3;
    let mut info = [0u8; SOCKET_FDINFO];
    // SAFETY: proc_pidfdinfo into a buffer of the struct's size.
    let n = unsafe {
        libc::proc_pidfdinfo(
            libc::getpid(),
            fd,
            PROC_PIDFDSOCKETINFO,
            info.as_mut_ptr().cast(),
            SOCKET_FDINFO as i32,
        )
    };
    (n as usize == SOCKET_FDINFO).then_some(info)
}

/// A socket's pending error as Linux sees it.
pub(super) enum Pending {
    /// `sk_err`, which `sock_poll` reports as EPOLLERR and the next
    /// receive, send or SO_ERROR returns once, with the bytes queued to
    /// receive.
    Error(u32),
    /// An AF_UNIX datagram socket's peer closed, which Darwin reports as
    /// an ECONNRESET socket error and Linux as no error: taken now and
    /// recorded for the next send ([`Sock`]'s `peer_gone`). Darwin's poll
    /// reports the error readable, here with the bytes queued.
    PeerClosed(u32),
}

/// The pending error of host socket `fd` (`soi_error` and
/// `soi_rcv.sbi_cc` of its PROC_PIDFDSOCKETINFO), read without clearing
/// it as SO_ERROR does, or the error a recvmmsg kept. None without one, or
/// for any other fd.
pub(super) fn pending_error(fd: i32) -> Option<Pending> {
    let Some(Kind::Sock(s)) = fdtab::get(fd) else {
        return None;
    };
    let info = socket_info(fd)?;
    let queued = u32::from_ne_bytes(info[SBI_CC..SBI_CC + 4].try_into().unwrap());
    let host = u16::from_ne_bytes(info[SOI_ERROR..SOI_ERROR + 2].try_into().unwrap()) != 0;
    let kept = s.kept_error.load(Ordering::Relaxed) != 0;
    if host && s.ty == SockType::Dgram && matches!(s.family, Family::Unix) {
        get_int(fd, libc::SOL_SOCKET, libc::SO_ERROR);
        s.peer_gone.store(true, Ordering::Relaxed);
        if !kept {
            return Some(Pending::PeerClosed(queued));
        }
    }
    (host || kept).then_some(Pending::Error(queued))
}

/// The directions shut on guest socket `fd` (its `soi_state`'s
/// SS_CANTRCVMORE and SS_CANTSENDMORE), as Linux's `sk_shutdown`, which
/// `unix_poll` and `datagram_poll` report as a hangup only once both are
/// shut. Darwin marks either with EOF and HUP alike. None for any other fd.
pub(super) fn shut_directions(fd: i32) -> Option<super::tcp_shutdown::Shutdown> {
    let info = socket_info(fd)?;
    let state = i16::from_ne_bytes(info[SOI_STATE..SOI_STATE + 2].try_into().unwrap());
    Some(super::tcp_shutdown::Shutdown {
        receive: state & SS_CANTRCVMORE != 0,
        send: state & SS_CANTSENDMORE != 0,
    })
}

/// `RCV_SHUTDOWN` in a word of [`unconnected`].
pub(super) const RCV_SHUTDOWN: u32 = 1;

/// The shutdowns of `s`, on host socket `fd`, if it is a
/// connection-oriented socket never connected, which `tcp_poll`,
/// `unix_poll` and `unix_dgram_poll` report as EPOLLOUT | EPOLLHUP
/// (`TCP_CLOSE`), and also EPOLLIN | EPOLLRDNORM | EPOLLRDHUP once shut
/// for receiving, and no host knote or poll as anything: neither
/// connected, connecting nor listening (its `soi_state` and
/// `soi_options`), nor shut either way on the host, as a closed connection
/// is. Linux's `sk_shutdown` (`RCV_SHUTDOWN`, `SEND_SHUTDOWN`) is in the
/// low two bits, above them a count that changes with each `shutdown`.
pub(super) fn unconnected(s: &Sock, fd: i32) -> Option<u32> {
    const SO_ACCEPTCONN: i16 = 0x2;
    const SS_ISCONNECTED: i16 = 0x2;
    const SS_ISCONNECTING: i16 = 0x4;
    if !s.unconnected.load(Ordering::Relaxed) {
        return None;
    }
    let unconnected = socket_info(fd).is_some_and(|info| {
        let field = |at: usize| i16::from_ne_bytes(info[at..at + 2].try_into().unwrap());
        field(SOI_OPTIONS) & SO_ACCEPTCONN == 0
            && field(SOI_STATE)
                & (SS_ISCONNECTED | SS_ISCONNECTING | SS_CANTSENDMORE | SS_CANTRCVMORE)
                == 0
    });
    if !unconnected {
        s.unconnected.store(false, Ordering::Relaxed);
        return None;
    }
    Some(s.shutdown.load(Ordering::Relaxed))
}

/// What `tcp_poll`, `unix_poll` and `unix_dgram_poll` report for a socket
/// from state this layer keeps, which no host poll or knote reports.
pub(super) struct Kept {
    /// Linux event bits, the same for poll and epoll.
    pub events: u32,
    /// Never connected: the host's readiness is none of the socket's.
    pub unconnected: bool,
    /// The shutdowns they follow from ([`unconnected`]'s word), which an
    /// edge-triggered interest is reported once for.
    pub generation: u32,
}

/// [`Kept`] of `s` on host socket `fd`, if any: an unconnected socket's
/// readiness, the shutdowns recorded where Darwin's failed with ENOTCONN
/// (`RCV_SHUTDOWN` readable, both hung up), and the error a recvmmsg kept
/// (EPOLLERR, for no wakeup: only a level-triggered interest reports it,
/// as `ep_send_events` keeps one on the ready list).
pub(super) fn kept(s: &Sock, fd: i32) -> Option<Kept> {
    const IN: u32 = 0x1 | 0x40 | 0x2000;
    const OUT: u32 = 0x4 | 0x100;
    const WRBAND: u32 = 0x200;
    const HUP: u32 = 0x10;
    const ERR: u32 = 0x8;
    let unconnected = unconnected(s, fd);
    let generation = unconnected.unwrap_or_else(|| s.shutdown.load(Ordering::Relaxed));
    let mut events = 0;
    if s.kept_error.load(Ordering::Relaxed) != 0 {
        events |= ERR;
    }
    if unconnected.is_some() {
        events |= HUP | OUT | if s.tcp() { 0 } else { WRBAND };
    }
    if generation & RCV_SHUTDOWN != 0 {
        events |= IN;
    }
    if generation & 3 == 3 {
        events |= HUP;
    }
    (unconnected.is_some() || events != 0).then_some(Kept {
        events,
        unconnected: unconnected.is_some(),
        generation,
    })
}

pub fn getsockopt(a: [u64; 6]) -> i64 {
    let input = match SocketInput::capture(a[0] as i32) {
        Ok(input) => input,
        Err(error) => return error,
    };
    let (fd, level, opt, val, len) = (input.fd(), a[1], a[2], a[3], a[4]);
    if let Err(e) = is_socket(fd) {
        return e;
    }
    if let Some(s) = any_sock(&input) {
        let int = |v: i32| put_opt(&v.to_le_bytes(), val, len);
        match (level, opt, &s.family) {
            (1, L_SO_ACCEPTCONN, _) => return int(s.listening.load(Ordering::Relaxed) as i32),
            (1, L_SO_MARK, Family::Inet(o)) => return int(o.mark.load(Ordering::Relaxed) as i32),
            (IPPROTO_IP, L_IP_MULTICAST_ALL, Family::Inet(o)) => {
                return int(!o.multicast_own.load(Ordering::Relaxed) as i32);
            }
            (IPPROTO_TCP, L_TCP_USER_TIMEOUT, Family::Inet(o)) => {
                return int(o.user_timeout.load(Ordering::Relaxed) as i32);
            }
            (IPPROTO_TCP, L_TCP_MAXSEG, Family::Inet(o)) => {
                // `mss_cache`, or the user's MSS before a connection.
                let user = o.user_mss.load(Ordering::Relaxed) as i32;
                // TCPF_CLOSE | TCPF_LISTEN: no peer.
                let mut sa: libc::sockaddr_storage = unsafe { std::mem::zeroed() };
                let mut sl = std::mem::size_of::<libc::sockaddr_storage>() as u32;
                // SAFETY: getpeername into local storage.
                let connected = unsafe {
                    libc::getpeername(fd, (&mut sa as *mut libc::sockaddr_storage).cast(), &mut sl)
                } == 0;
                if !connected && user != 0 {
                    return int(user);
                }
                if !connected {
                    return int(TCP_MSS_DEFAULT);
                }
                // A connect that completed later (EINPROGRESS) is clamped here.
                clamp_mss(fd, o);
                let Some(v) = get_int(fd, libc::IPPROTO_TCP, libc::TCP_MAXSEG) else {
                    return -(errno::last() as i64);
                };
                return int(v);
            }
            (
                1,
                L_SO_TIMESTAMP_OLD | L_SO_TIMESTAMPNS_OLD | L_SO_TIMESTAMP_NEW
                | L_SO_TIMESTAMPNS_NEW,
                _,
            ) => {
                let st = s.stamp.load(Ordering::Relaxed);
                let (on, ns, new) = (st & STAMP != 0, st & STAMP_NS != 0, st & STAMP_NEW != 0);
                return int(match opt {
                    L_SO_TIMESTAMP_OLD => on && !new && !ns,
                    L_SO_TIMESTAMPNS_OLD => ns && !new,
                    L_SO_TIMESTAMP_NEW => on && new && !ns,
                    _ => ns && new,
                } as i32);
            }
            (1, L_SO_BINDTODEVICE, Family::Inet(o)) => {
                let mut n = o.device.lock().unwrap().as_bytes().to_vec();
                n.push(0);
                return put_opt(&n, val, len);
            }
            (1, L_SO_DOMAIN, Family::Netlink(_)) => {
                return int(super::netlink::L_AF_NETLINK as i32);
            }
            (1, L_SO_DOMAIN, Family::Packet(_)) => return int(super::packet::L_AF_PACKET as i32),
            (1, L_SO_TYPE, Family::Netlink(n)) => return int(n.ty as i32),
            (1, L_SO_TYPE, Family::Packet(_)) => return int(L_SOCK_RAW as i32),
            (1, L_SO_PROTOCOL, Family::Netlink(n)) => return int(n.proto as i32),
            (1, L_SO_PROTOCOL, Family::Packet(p)) => return int(p.protocol() as i32),
            _ => {}
        }
    }
    if level == 1 && opt == L_SO_MARK {
        return put_opt(&0i32.to_le_bytes(), val, len);
    }
    if level == IPPROTO_IP && opt == L_IP_MULTICAST_ALL {
        return put_opt(&1i32.to_le_bytes(), val, len);
    }
    if level == IPPROTO_TCP && opt == L_TCP_USER_TIMEOUT {
        // Never set: the host's (a non-TCP socket fails as on Linux).
        let Some(v) = get_int(fd, libc::IPPROTO_TCP, TCP_RXT_CONNDROPTIME) else {
            return -(errno::last() as i64);
        };
        return put_opt(&(v * 1000).to_le_bytes(), val, len);
    }
    if let Some((l, o)) = int_option(level, opt) {
        let Some(v) = get_int(fd, l, o) else {
            return -(errno::last() as i64);
        };
        return put_opt(&v.to_le_bytes(), val, len);
    }
    let s = sock(&input);
    match (level, opt) {
        (1, L_SO_TYPE) => {
            let t = match s.map(|s| s.ty) {
                Some(SockType::SeqPacket) => L_SOCK_SEQPACKET,
                Some(SockType::Dgram) => L_SOCK_DGRAM,
                Some(SockType::Stream) => L_SOCK_STREAM,
                Some(SockType::Raw) => L_SOCK_RAW,
                None => match get_int(fd, libc::SOL_SOCKET, libc::SO_TYPE) {
                    Some(libc::SOCK_DGRAM) => L_SOCK_DGRAM,
                    Some(libc::SOCK_RAW) => L_SOCK_RAW,
                    _ => L_SOCK_STREAM,
                },
            };
            put_opt(&(t as i32).to_le_bytes(), val, len)
        }
        (1, L_SO_ERROR) => {
            // An AF_UNIX datagram peer's close is no error.
            pending_error(fd);
            let kept = any_sock(&input).map_or(0, |s| s.kept_error.swap(0, Ordering::Relaxed));
            let l = match kept {
                0 => match get_int(fd, libc::SOL_SOCKET, libc::SO_ERROR).unwrap_or(0) {
                    0 => 0,
                    e => errno::from_darwin(e),
                },
                kept => kept,
            };
            put_opt(&l.to_le_bytes(), val, len)
        }
        (1, L_SO_DOMAIN) => {
            let mut sa: libc::sockaddr_storage = unsafe { std::mem::zeroed() };
            let mut sl = std::mem::size_of::<libc::sockaddr_storage>() as u32;
            // SAFETY: getsockname into local storage.
            unsafe {
                libc::getsockname(fd, (&mut sa as *mut libc::sockaddr_storage).cast(), &mut sl)
            };
            let d = match sa.ss_family as i32 {
                libc::AF_INET => L_AF_INET,
                libc::AF_INET6 => L_AF_INET6,
                _ => L_AF_UNIX,
            };
            put_opt(&(d as i32).to_le_bytes(), val, len)
        }
        (1, L_SO_PROTOCOL) => put_opt(&host_protocol(fd).to_le_bytes(), val, len),
        (1, L_SO_PASSCRED) => {
            let v = any_sock(&input).is_some_and(|s| s.passcred.load(Ordering::Relaxed)) as i32;
            put_opt(&v.to_le_bytes(), val, len)
        }
        (1, L_SO_PEERCRED) => {
            let c = peer_cred(fd).unwrap_or(Cred {
                pid: 0,
                uid: u32::MAX,
                gid: u32::MAX,
            });
            let mut b = c.pid.to_le_bytes().to_vec();
            b.extend_from_slice(&c.uid.to_le_bytes());
            b.extend_from_slice(&c.gid.to_le_bytes());
            put_opt(&b, val, len)
        }
        (1, L_SO_RCVTIMEO | L_SO_SNDTIMEO | L_SO_RCVTIMEO_NEW | L_SO_SNDTIMEO_NEW) => {
            let mut tv = libc::timeval {
                tv_sec: 0,
                tv_usec: 0,
            };
            let mut tl = std::mem::size_of::<libc::timeval>() as u32;
            let o = if matches!(opt, L_SO_RCVTIMEO | L_SO_RCVTIMEO_NEW) {
                libc::SO_RCVTIMEO
            } else {
                libc::SO_SNDTIMEO
            };
            // SAFETY: a timeval option into a local.
            unsafe {
                libc::getsockopt(
                    fd,
                    libc::SOL_SOCKET,
                    o,
                    (&mut tv as *mut libc::timeval).cast(),
                    &mut tl,
                )
            };
            let mut b = tv.tv_sec.to_le_bytes().to_vec();
            b.extend_from_slice(&(tv.tv_usec as i64).to_le_bytes());
            put_opt(&b, val, len)
        }
        (1, L_SO_LINGER) => {
            let mut l = [0i32; 2];
            if s.is_none_or(|s| s.ty == SockType::Stream) {
                let mut ll = 8u32;
                // SAFETY: struct linger into a local.
                unsafe {
                    libc::getsockopt(
                        fd,
                        libc::SOL_SOCKET,
                        libc::SO_LINGER,
                        l.as_mut_ptr().cast(),
                        &mut ll,
                    )
                };
            }
            let mut b = l[0].to_le_bytes().to_vec();
            b.extend_from_slice(&l[1].to_le_bytes());
            put_opt(&b, val, len)
        }
        (1, L_SO_PRIORITY) => put_opt(&0i32.to_le_bytes(), val, len),
        _ => -ENOPROTOOPT,
    }
}

#[cfg(test)]
mod tests {
    /// A fork child's copy of a socket keeps the shutdowns recorded where
    /// Darwin's failed and the error a recvmmsg kept, which Linux keeps in
    /// the `struct sock` the child shares.
    #[test]
    fn a_fork_keeps_a_sockets_recorded_shutdown_and_kept_error() {
        use super::*;
        let s = Sock::of(SockType::Stream, Family::Unix);
        s.shutdown.store(RCV_SHUTDOWN + 4, Ordering::Relaxed);
        s.kept_error.store(104, Ordering::Relaxed);
        let mut writer = super::super::fork_state::Writer::default();
        save_sock(&s, &mut writer);
        let saved = writer.into_bytes();
        let child = load_sock(&mut super::super::fork_state::Reader::new(&saved));
        assert_eq!(child.shutdown.load(Ordering::Relaxed), RCV_SHUTDOWN + 4);
        assert_eq!(child.kept_error.load(Ordering::Relaxed), 104);
    }

    /// An error a recvmmsg kept comes before what is queued on an AF_UNIX
    /// datagram or seqpacket socket (`__skb_try_recv_datagram`), after it
    /// on a stream one (`unix_stream_read_generic`).
    #[test]
    fn a_unix_kept_error_comes_before_or_after_the_queue_by_type() {
        use super::*;
        let _view = crate::vfs::test_view();
        for (ty, first) in [(2u64, true), (5, true), (1, false)] {
            let mut pair = [0i32; 2];
            assert_eq!(
                socketpair([
                    1,
                    ty | 0o4000 | 0o2000000,
                    0,
                    pair.as_mut_ptr() as u64,
                    0,
                    0
                ]),
                0
            );
            let (fd, peer) = (pair[0] as u64, pair[1] as u64);
            assert_eq!(sendto([peer, b"q".as_ptr() as u64, 1, 0, 0, 0]), 1);
            let Some(Kind::Sock(s)) = fdtab::get(fd as i32) else {
                panic!("type {ty}: no socket");
            };
            s.kept_error.store(104, Ordering::Relaxed);
            let mut buffer = [0u8; 4];
            let mut receive = || recvfrom([fd, buffer.as_mut_ptr() as u64, 4, 0, 0, 0]);
            let order = if first { [-104, 1] } else { [1, -104] };
            assert_eq!([receive(), receive()], order, "type {ty}");
            for fd in [fd, peer] {
                assert_eq!(super::super::fs::close([fd, 0, 0, 0, 0, 0]), 0);
            }
        }
    }

    /// A raw socket's read() is `raw_recvmsg`'s, which returns a pending
    /// error before any datagram (`skb_recv_datagram`). Darwin opens raw
    /// sockets only for root, so the raw socket here is a UDP host socket
    /// with a raw socket's Linux state, and its error one a recvmmsg kept.
    #[test]
    fn a_raw_socket_read_returns_its_pending_error_first() {
        use super::*;
        let _view = crate::vfs::test_view();
        let fd = socket([2, 2 | 0o4000, 0, 0, 0, 0]);
        assert!(fd >= 0, "socket {fd}");
        let raw = Sock::of(SockType::Raw, Family::Inet(InetOpts::default()));
        raw.kept_error.store(111, Ordering::Relaxed);
        fdtab::insert(fd as i32, Kind::Sock(raw));
        let mut buffer = [0u8; 4];
        let read = |buffer: &mut [u8; 4]| {
            super::super::fs::read([fd as u64, buffer.as_mut_ptr() as u64, 4, 0, 0, 0])
        };
        assert_eq!(read(&mut buffer), -111);
        assert_eq!(read(&mut buffer), -11);
        assert_eq!(super::super::fs::close([fd as u64, 0, 0, 0, 0, 0]), 0);
    }

    #[test]
    fn proxy_scm_receipt_reexport_dup_and_revocation_keep_owner_class() {
        if super::super::fdtab::isolated_kernel_test(
            "sys::net::tests::proxy_scm_receipt_reexport_dup_and_revocation_keep_owner_class",
        ) {
            return;
        }
        use aim_binder_host::{proxy_file, server::Server};
        use std::os::fd::{AsRawFd, IntoRawFd};
        use std::os::unix::net::UnixStream;
        let name = format!("dev.aim.test.proxy-registry.{}", std::process::id());
        let _server = Server::start(&name).unwrap();
        super::super::binder::init(&name).unwrap();
        let path = std::env::temp_dir().join(format!("aim-linux-proxy-scm-{}", std::process::id()));
        let file = std::fs::OpenOptions::new()
            .create_new(true)
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        let (owner, capability, worker) = proxy_file::open(file).unwrap();
        let fd = capability.into_raw_fd();
        super::fdtab::insert(fd, super::Kind::ProxyFile);
        let (sender, receiver) = UnixStream::pair().unwrap();
        super::fdtab::publish_guest(fd).unwrap();
        super::fdtab::publish_guest(sender.as_raw_fd()).unwrap();
        super::fdtab::publish_guest(receiver.as_raw_fd()).unwrap();
        let transfer = |fd: i32| {
            super::fdtab::publish_guest(fd).unwrap();
            let mut control = [0u8; 24];
            control[..8].copy_from_slice(&20u64.to_ne_bytes());
            control[8..12].copy_from_slice(&1i32.to_ne_bytes());
            control[12..16].copy_from_slice(&1i32.to_ne_bytes());
            control[16..20].copy_from_slice(&fd.to_ne_bytes());
            let mut payload = [b'x'];
            let iov = libc::iovec {
                iov_base: payload.as_mut_ptr().cast(),
                iov_len: 1,
            };
            let mut msg = super::LinuxMsghdr {
                name: 0,
                namelen: 0,
                _pad: 0,
                iov: &iov as *const _ as u64,
                iovlen: 1,
                control: control.as_mut_ptr() as u64,
                controllen: 24,
                flags: 0,
                _pad2: 0,
            };
            assert_eq!(
                super::sendmsg_one(
                    &super::SocketInput::capture(sender.as_raw_fd()).unwrap(),
                    &msg,
                    0
                ),
                1
            );
            control.fill(0);
            assert_eq!(
                super::recvmsg_one(
                    &super::SocketInput::capture(receiver.as_raw_fd()).unwrap(),
                    &mut msg as *mut _ as u64,
                    super::L_MSG_CMSG_CLOEXEC
                ),
                1
            );
            assert_eq!(msg.flags & super::L_MSG_CTRUNC, 0);
            let received = i32::from_ne_bytes(control[16..20].try_into().unwrap());
            assert!(super::super::proxy_file::is_proxy(received));
            assert!(unsafe { libc::fcntl(received, libc::F_GETFD) } & libc::FD_CLOEXEC != 0);
            received
        };
        let received = transfer(fd);
        super::super::fs::close([fd as u64, 0, 0, 0, 0, 0]);
        let exported = transfer(received);
        let duplicate = super::super::fs::dup([exported as u64, 0, 0, 0, 0, 0]) as i32;
        assert!(super::super::proxy_file::is_proxy(duplicate));
        let bytes = b"typed";
        assert_eq!(
            super::super::fs::write([received as u64, bytes.as_ptr() as u64, 5, 0, 0, 0]),
            5
        );
        assert_eq!(super::super::proxy_file::seek(duplicate, 0, 1), 5);
        owner.revoke();
        assert_eq!(super::super::proxy_file::sync(exported), -1);
        for fd in [received, exported, duplicate] {
            super::super::fs::close([fd as u64, 0, 0, 0, 0, 0]);
        }
        for endpoint in [sender.as_raw_fd(), receiver.as_raw_fd()] {
            super::fdtab::withdraw_guest(endpoint).unwrap();
            super::fdtab::on_close(endpoint);
        }
        drop(worker);
        std::fs::remove_file(path).unwrap();
    }
    use super::*;

    #[test]
    fn abstract_names_round_trip() {
        for n in [&b"logd"[..], b"jdwp-control", b"a/b c\0d"] {
            assert_eq!(unescape(&escape(n)), n);
        }
    }

    #[test]
    fn multicast_all_is_recorded_per_socket() {
        if fdtab::isolated_kernel_test("sys::net::tests::multicast_all_is_recorded_per_socket") {
            return;
        }
        let (_view, _directory) = crate::vfs::test_view();
        let fd = socket([L_AF_INET6 as u64, L_SOCK_DGRAM, 0, 0, 0, 0]) as i32;
        assert!(fd >= 0);
        let get = || {
            let (mut v, mut l) = (-1i32, 4u32);
            let r = getsockopt([
                fd as u64,
                IPPROTO_IP,
                L_IP_MULTICAST_ALL,
                &mut v as *mut i32 as u64,
                &mut l as *mut u32 as u64,
                0,
            ]);
            (r, v)
        };
        let set = |v: i32, len: u64| {
            setsockopt([
                fd as u64,
                IPPROTO_IP,
                L_IP_MULTICAST_ALL,
                &v as *const i32 as u64,
                len,
                0,
            ])
        };
        assert_eq!(get(), (0, 1));
        assert_eq!(set(0, 4), 0);
        assert_eq!(get(), (0, 0));
        assert_eq!(set(2, 4), -(EINVAL as i64));
        assert_eq!(set(1, 1), 0);
        assert_eq!(get(), (0, 1));
        assert_eq!(set(0, 0), -(EINVAL as i64));
        fdtab::withdraw_guest(fd).unwrap();
        fdtab::on_close(fd);
        // SAFETY: our socket.
        unsafe { libc::close(fd) };
    }

    #[test]
    fn tcp_user_timeout_round_trips() {
        if fdtab::isolated_kernel_test("sys::net::tests::tcp_user_timeout_round_trips") {
            return;
        }
        // SAFETY: a host socket this test owns.
        let fd = unsafe { libc::socket(libc::AF_INET, libc::SOCK_STREAM, 0) };
        assert!(fd >= 0);
        let prior = match fdtab::get(fd) {
            Some(Kind::Sock(socket)) => match socket.family {
                Family::Inet(_) => "Inet",
                Family::Unix => "Unix",
                Family::Netlink(_) => "Netlink",
                Family::Packet(_) => "Packet",
            },
            Some(_) => "nonSocket",
            None => "none",
        };
        assert_eq!(
            prior,
            "none",
            "fresh native TCP fd inherited unrelated metadata: fd={fd} visible={} hidden={}",
            fdtab::visible(fd),
            fdtab::is_hidden(fd)
        );
        adopt(fd);
        fdtab::publish_guest(fd).unwrap();
        assert!(
            matches!(fdtab::get(fd),Some(Kind::Sock(socket)) if matches!(socket.family,Family::Inet(_))),
            "actual TCP socket did not receive Inet state"
        );
        let get = || {
            let (mut v, mut l) = (-1i32, 4u32);
            let r = getsockopt([
                fd as u64,
                IPPROTO_TCP,
                L_TCP_USER_TIMEOUT,
                &mut v as *mut i32 as u64,
                &mut l as *mut u32 as u64,
                0,
            ]);
            (r, v)
        };
        let set = |v: i32| {
            setsockopt([
                fd as u64,
                IPPROTO_TCP,
                L_TCP_USER_TIMEOUT,
                &v as *const i32 as u64,
                4,
                0,
            ])
        };
        assert_eq!(get(), (0, 0));
        assert_eq!(set(1500), 0);
        assert_eq!(get(), (0, 1500));
        assert_eq!(
            get_int(fd, libc::IPPROTO_TCP, TCP_RXT_CONNDROPTIME),
            Some(2)
        );
        assert_eq!(set(-1), -(EINVAL as i64));
        fdtab::withdraw_guest(fd).unwrap();
        fdtab::on_close(fd);
        // SAFETY: our socket.
        unsafe { libc::close(fd) };
    }

    #[test]
    fn frame_header_round_trips() {
        let c = Cred {
            pid: 42,
            uid: 1036,
            gid: 1037,
        };
        let (len, d) = parse_header(&header(99, c));
        assert_eq!((len, d.pid, d.uid, d.gid), (99, 42, 1036, 1037));
    }
}

#[cfg(test)]
mod hidden_net_boundary_tests {
    use super::*;
    #[test]
    fn hidden_proof_descriptors_cannot_be_used_or_sent_as_guest_sockets() {
        if fdtab::isolated_kernel_test(
            "sys::net::hidden_net_boundary_tests::hidden_proof_descriptors_cannot_be_used_or_sent_as_guest_sockets",
        ) {
            return;
        }
        use std::os::fd::AsRawFd;
        let (proof, peer) = std::os::unix::net::UnixStream::pair().unwrap();
        let fd = proof.as_raw_fd();
        fdtab::keep_hidden(fd);
        struct Hidden(i32);
        impl Drop for Hidden {
            fn drop(&mut self) {
                fdtab::unhide(self.0);
            }
        }
        let _hidden = Hidden(fd);
        let args = [fd as u64, 0, 0, 0, 0, 0];
        for (name, call) in [
            ("bind", bind as fn([u64; 6]) -> i64),
            ("connect", connect),
            ("listen", listen),
            ("accept4", accept4),
            ("getsockname", getsockname),
            ("getpeername", getpeername),
            ("shutdown", shutdown),
            ("sendto", sendto),
            ("recvfrom", recvfrom),
            ("sendmsg", sendmsg),
            ("recvmsg", recvmsg),
            ("sendmmsg", sendmmsg),
            ("recvmmsg", recvmmsg),
            ("setsockopt", setsockopt),
            ("getsockopt", getsockopt),
        ] {
            assert_eq!(
                call(args),
                -(EBADF as i64),
                "hidden descriptor accepted by {name}: roleVisible={} hidden={}",
                fdtab::visible(fd),
                fdtab::is_hidden(fd)
            );
        }
        assert_eq!(
            super::super::fs::read([fd as u64, 0, 0, 0, 0, 0]),
            -(EBADF as i64)
        );
        assert_eq!(
            super::super::fs::write([fd as u64, 0, 0, 0, 0, 0]),
            -(EBADF as i64)
        );
        let mut rights = [0u8; 24];
        rights[..8].copy_from_slice(&20u64.to_ne_bytes());
        rights[8..12].copy_from_slice(&(L_SOL_SOCKET as i32).to_ne_bytes());
        rights[12..16].copy_from_slice(&L_SCM_RIGHTS.to_ne_bytes());
        rights[16..20].copy_from_slice(&fd.to_ne_bytes());
        assert!(
            matches!(control_to_host(rights.as_ptr() as u64,rights.len()), Err(error) if error == -(EBADF as i64))
        );
        assert!(super::super::procfs::fd_link(fd).is_none());
        // Kernel libc still owns a usable proof socket; guest checks did not
        // shut it down or alter its data while rejecting the guessed number.
        assert_eq!(unsafe { libc::write(fd, b"k".as_ptr().cast(), 1) }, 1);
        let mut byte = 0u8;
        assert_eq!(
            unsafe { libc::read(peer.as_raw_fd(), (&mut byte as *mut u8).cast(), 1) },
            1
        );
        assert_eq!(byte, b'k');
    }
}

#[cfg(test)]
mod path_scm_boundary_tests {
    use super::*;
    #[test]
    fn path_scm_keeps_single_fd_payload_flags_and_proof_alive_after_sender_close() {
        if super::super::fdtab::isolated_kernel_test(
            "sys::net::path_scm_boundary_tests::path_scm_keeps_single_fd_payload_flags_and_proof_alive_after_sender_close",
        ) {
            return;
        }
        use std::os::fd::AsRawFd;
        let (_view, directory) = vfs::test_view();
        let name = format!("dev.aim.test.path-scm.{}", std::process::id());
        let _server = aim_binder_host::server::Server::start(&name).unwrap();
        super::super::binder::init(&name).unwrap();
        let file = directory.join("data/path-scm-input");
        std::fs::write(&file, b"original").unwrap();
        let path = c"/data/path-scm-input";
        let fd = super::super::fs::openat([
            vfs::LINUX_AT_FDCWD as u64,
            path.as_ptr() as u64,
            0o10000000u64 | super::super::fs::O_CLOEXEC,
            0,
            0,
            0,
        ]) as i32;
        assert!(fd >= 0);
        let rights = |fd: i32| {
            let mut value = [0u8; 24];
            value[..8].copy_from_slice(&20u64.to_ne_bytes());
            value[8..12].copy_from_slice(&1i32.to_ne_bytes());
            value[12..16].copy_from_slice(&1i32.to_ne_bytes());
            value[16..20].copy_from_slice(&fd.to_ne_bytes());
            value
        };
        let mut original = rights(fd);
        let mut exported = control_to_host(original.as_ptr() as u64, original.len()).unwrap();
        assert_eq!(exported.bytes.len(), 16);
        let proof = i32::from_ne_bytes(exported.bytes[12..16].try_into().unwrap());
        assert_ne!(proof, fd);
        assert!(fdtab::is_hidden(proof));
        assert_eq!(super::super::fs::close([fd as u64, 0, 0, 0, 0, 0]), 0);
        assert!(unsafe { libc::fcntl(proof, libc::F_GETFD) } >= 0);
        let (sender, receiver) = std::os::unix::net::UnixStream::pair().unwrap();
        fdtab::publish_guest(sender.as_raw_fd()).unwrap();
        fdtab::publish_guest(receiver.as_raw_fd()).unwrap();
        let mut payload = [b'p'];
        let mut iov = [libc::iovec {
            iov_base: payload.as_mut_ptr().cast(),
            iov_len: 1,
        }];
        assert_eq!(
            sendmsg_host(sender.as_raw_fd(), &mut iov, None, &mut exported.bytes, 0),
            1
        );
        drop(exported);
        original.fill(0);
        let mut message = LinuxMsghdr {
            name: 0,
            namelen: 0,
            _pad: 0,
            iov: iov.as_ptr() as u64,
            iovlen: 1,
            control: original.as_mut_ptr() as u64,
            controllen: 24,
            flags: 0,
            _pad2: 0,
        };
        assert_eq!(
            recvmsg_one(
                &SocketInput::capture(receiver.as_raw_fd()).unwrap(),
                &mut message as *mut _ as u64,
                L_MSG_CMSG_CLOEXEC
            ),
            1
        );
        assert_eq!(payload, [b'p']);
        assert_eq!(message.controllen, 24);
        assert_eq!(message.flags & L_MSG_CTRUNC, 0);
        let received = i32::from_ne_bytes(original[16..20].try_into().unwrap());
        assert!(matches!(fdtab::get(received), Some(Kind::Path(_))));
        assert_eq!(
            super::super::fs::fcntl([received as u64, 3, 0, 0, 0, 0]) as u64,
            0o10000000u64
        );
        let mut byte = 0u8;
        assert_eq!(
            super::super::fs::read([received as u64, (&mut byte as *mut u8) as u64, 1, 0, 0, 0]),
            -(EBADF as i64)
        );
        super::super::fs::close([received as u64, 0, 0, 0, 0, 0]);
        let ordinary = std::fs::File::open(&file).unwrap();
        fdtab::publish_guest(ordinary.as_raw_fd()).unwrap();
        let normal = rights(ordinary.as_raw_fd());
        let control = control_to_host(normal.as_ptr() as u64, normal.len()).unwrap();
        let held = i32::from_ne_bytes(control.bytes[12..16].try_into().unwrap());
        let mut original_stat: libc::stat = unsafe { std::mem::zeroed() };
        let mut held_stat: libc::stat = unsafe { std::mem::zeroed() };
        assert_eq!(
            unsafe { libc::fstat(ordinary.as_raw_fd(), &mut original_stat) },
            0
        );
        assert_eq!(unsafe { libc::fstat(held, &mut held_stat) }, 0);
        assert_eq!(
            (held_stat.st_dev, held_stat.st_ino),
            (original_stat.st_dev, original_stat.st_ino)
        );
        assert_eq!(unsafe { libc::lseek(held, 2, libc::SEEK_SET) }, 2);
        assert_eq!(
            unsafe { libc::lseek(ordinary.as_raw_fd(), 0, libc::SEEK_CUR) },
            2
        );
        for endpoint in [
            sender.as_raw_fd(),
            receiver.as_raw_fd(),
            ordinary.as_raw_fd(),
        ] {
            fdtab::withdraw_guest(endpoint).unwrap();
            fdtab::on_close(endpoint);
        }
        std::fs::remove_file(file).unwrap();
    }
}

#[cfg(test)]
mod incoming_control_tests {
    use super::*;
    use std::os::fd::AsRawFd;

    fn rights(fd: i32) -> Vec<u8> {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&16u32.to_ne_bytes());
        bytes.extend_from_slice(&libc::SOL_SOCKET.to_ne_bytes());
        bytes.extend_from_slice(&libc::SCM_RIGHTS.to_ne_bytes());
        bytes.extend_from_slice(&fd.to_ne_bytes());
        bytes
    }
    fn receive_control(sender: i32, receiver: i32, fd: i32) -> IncomingControl {
        let mut byte = [1u8];
        let mut iov = [libc::iovec {
            iov_base: byte.as_mut_ptr().cast(),
            iov_len: 1,
        }];
        let mut control = rights(fd);
        assert_eq!(sendmsg_host(sender, &mut iov, None, &mut control, 0), 1);
        let mut incoming = IncomingControl::buffer(128);
        let (n, _, len, _) = recvmsg_host(receiver, &mut iov, &mut incoming, false, 0).unwrap();
        assert_eq!(n, 1);
        incoming.truncate(len);
        assert_eq!(incoming.owned.len(), 1);
        incoming
    }
    #[test]
    fn incoming_control_closes_rights_after_rest_read_error_and_truncation() {
        if fdtab::isolated_kernel_test(
            "sys::net::incoming_control_tests::incoming_control_closes_rights_after_rest_read_error_and_truncation",
        ) {
            return;
        }
        let name = format!("dev.aim.test.incoming-scm.{}", std::process::id());
        let _server = aim_binder_host::server::Server::start(&name).unwrap();
        super::super::binder::init(&name).unwrap();
        let (sender, receiver) = std::os::unix::net::UnixStream::pair().unwrap();
        let (proof, observer) = std::os::unix::net::UnixStream::pair().unwrap();
        let incoming = receive_control(sender.as_raw_fd(), receiver.as_raw_fd(), proof.as_raw_fd());
        let received = incoming.owned[0].0;
        assert!(!fdtab::visible(received));
        assert_eq!(
            unsafe { libc::fcntl(received, libc::F_GETFD) } & libc::FD_CLOEXEC,
            0,
            "ordinary raw SCM receipt remains inheritable in this kernel instance"
        );
        drop(proof);
        let file = std::fs::File::open("/dev/null").unwrap();
        let mut byte = 0u8;
        let result = (|| -> Result<(), i64> {
            let _control = incoming;
            recv_exact(
                file.as_raw_fd(),
                vec![libc::iovec {
                    iov_base: (&mut byte as *mut u8).cast(),
                    iov_len: 1,
                }],
                0,
            )?;
            Ok(())
        })();
        assert!(result.is_err());
        assert_eq!(unsafe { libc::fcntl(received, libc::F_GETFD) }, -1);
        assert_eq!(
            unsafe {
                libc::recv(
                    observer.as_raw_fd(),
                    (&mut byte as *mut u8).cast(),
                    1,
                    libc::MSG_DONTWAIT,
                )
            },
            0
        );

        let (proof, observer) = std::os::unix::net::UnixStream::pair().unwrap();
        let mut incoming =
            receive_control(sender.as_raw_fd(), receiver.as_raw_fd(), proof.as_raw_fd());
        let received = incoming.owned[0].0;
        drop(proof);
        assert_eq!(
            control_to_guest(&mut incoming, None, 0, false, 0, 0).unwrap(),
            (0, L_MSG_CTRUNC)
        );
        drop(incoming);
        assert_eq!(unsafe { libc::fcntl(received, libc::F_GETFD) }, -1);
        assert_eq!(
            unsafe {
                libc::recv(
                    observer.as_raw_fd(),
                    (&mut byte as *mut u8).cast(),
                    1,
                    libc::MSG_DONTWAIT,
                )
            },
            0
        );
    }
    #[test]
    fn incoming_control_inherited_inet_retains_transport_without_guessing_creation_owner() {
        if super::super::fdtab::isolated_kernel_test(
            "sys::net::incoming_control_tests::incoming_control_inherited_inet_retains_transport_without_guessing_creation_owner",
        ) {
            return;
        }
        for bind_address in ["127.0.0.1:0", "[::1]:0"] {
            let socket = std::net::UdpSocket::bind(bind_address).unwrap();
            let fd = socket.as_raw_fd();
            adopt(fd);
            fdtab::publish_guest(fd).unwrap();
            let input = SocketInput::capture(fd).unwrap();
            let state = any_sock(&input).unwrap();
            assert!(matches!(state.family, Family::Inet(_)));
            assert!(state.inet_owner.lock().unwrap().is_none());
            let mut destination = vec![
                0u8;
                if socket.local_addr().unwrap().is_ipv4() {
                    16
                } else {
                    28
                }
            ];
            let family = if destination.len() == 16 {
                L_AF_INET
            } else {
                L_AF_INET6
            };
            destination[..2].copy_from_slice(&family.to_ne_bytes());
            if family == L_AF_INET {
                destination[4..8].copy_from_slice(&[127, 0, 0, 1]);
            } else {
                destination[23] = 1;
            }
            assert_eq!(
                connect([
                    fd as u64,
                    destination.as_ptr() as u64,
                    destination.len() as u64,
                    0,
                    0,
                    0
                ]),
                0
            );
            let mut peer = [0u8; 28];
            let mut len = peer.len() as u32;
            assert_eq!(
                getpeername([
                    fd as u64,
                    peer.as_mut_ptr() as u64,
                    &mut len as *mut _ as u64,
                    0,
                    0,
                    0
                ]),
                0
            );
            assert_eq!(&peer[2..4], &[0, 0]);
            assert!(state.inet_owner.lock().unwrap().is_none());
            drop(input);
            fdtab::withdraw_guest(fd).unwrap();
            fdtab::on_close(fd);
        }
    }

    #[test]
    fn incoming_control_socket_input_retains_original_description_after_close_reuse() {
        if super::super::fdtab::isolated_kernel_test(
            "sys::net::incoming_control_tests::incoming_control_socket_input_retains_original_description_after_close_reuse",
        ) {
            return;
        }
        use std::os::fd::IntoRawFd;
        let (original, original_peer) = std::os::unix::net::UnixStream::pair().unwrap();
        let (replacement, replacement_peer) = std::os::unix::net::UnixStream::pair().unwrap();
        let fd = original.into_raw_fd();
        let state = Sock::new(SockType::Stream);
        fdtab::insert(fd, Kind::Sock(state.clone()));
        fdtab::publish_guest(fd).unwrap();
        let input = SocketInput::capture(fd).unwrap();
        {
            let _guard = fdtab::lifecycle();
            fdtab::withdraw_guest(fd).unwrap();
            fdtab::on_close(fd);
            assert_eq!(unsafe { libc::close(fd) }, 0);
            assert_eq!(unsafe { libc::dup2(replacement.as_raw_fd(), fd) }, fd);
            fdtab::insert(fd, Kind::Sock(Sock::new(SockType::Dgram)));
            fdtab::publish_guest(fd).unwrap();
        }
        assert!(Arc::ptr_eq(&any_sock(&input).unwrap(), &state));
        assert!(matches!(sock(&input).unwrap().ty, SockType::Stream));
        assert_eq!(
            unsafe { libc::write(original_peer.as_raw_fd(), b"o".as_ptr().cast(), 1) },
            1
        );
        assert_eq!(
            unsafe { libc::write(replacement_peer.as_raw_fd(), b"r".as_ptr().cast(), 1) },
            1
        );
        let mut byte = 0u8;
        let iov = [libc::iovec {
            iov_base: (&mut byte as *mut u8).cast(),
            iov_len: 1,
        }];
        assert_eq!(recv(&input, &iov, false, 0, 0).unwrap().n, 1);
        assert_eq!(byte, b'o');
        assert_eq!(
            unsafe { libc::read(fd, (&mut byte as *mut u8).cast(), 1) },
            1
        );
        assert_eq!(byte, b'r');
        drop(input);
        assert_eq!(
            unsafe {
                libc::recv(
                    original_peer.as_raw_fd(),
                    (&mut byte as *mut u8).cast(),
                    1,
                    libc::MSG_DONTWAIT,
                )
            },
            0
        );
        fdtab::withdraw_guest(fd).unwrap();
        fdtab::on_close(fd);
        unsafe {
            libc::close(fd);
        }
    }

    #[test]
    fn incoming_control_fragmented_seqpacket_eof_closes_undeliverable_rights() {
        if super::super::fdtab::isolated_kernel_test(
            "sys::net::incoming_control_tests::incoming_control_fragmented_seqpacket_eof_closes_undeliverable_rights",
        ) {
            return;
        }
        let (sender, receiver) = std::os::unix::net::UnixStream::pair().unwrap();
        let fd = receiver.as_raw_fd();
        fdtab::insert(fd, Kind::Sock(Sock::new(SockType::SeqPacket)));
        let (proof, observer) = std::os::unix::net::UnixStream::pair().unwrap();
        let mut byte = [1u8];
        let mut iov = [libc::iovec {
            iov_base: byte.as_mut_ptr().cast(),
            iov_len: 1,
        }];
        let mut control = rights(proof.as_raw_fd());
        assert_eq!(
            sendmsg_host(sender.as_raw_fd(), &mut iov, None, &mut control, 0),
            1
        );
        drop(proof);
        sender.shutdown(std::net::Shutdown::Write).unwrap();
        fdtab::publish_guest(fd).unwrap();
        let input = SocketInput::capture(fd).unwrap();
        let received = recv(&input, &iov, false, 128, 0).unwrap();
        assert_eq!(received.n, 0);
        assert!(received.ctrl.owned.is_empty());
        assert_eq!(
            unsafe {
                libc::recv(
                    observer.as_raw_fd(),
                    byte.as_mut_ptr().cast(),
                    1,
                    libc::MSG_DONTWAIT,
                )
            },
            0
        );
        fdtab::withdraw_guest(fd).unwrap();
        fdtab::on_close(fd);
    }

    #[test]
    fn incoming_control_publication_and_partial_rollback_preserve_ownership() {
        if super::super::fdtab::isolated_kernel_test(
            "sys::net::incoming_control_tests::incoming_control_publication_and_partial_rollback_preserve_ownership",
        ) {
            return;
        }
        let name = format!("dev.aim.test.incoming-publish.{}", std::process::id());
        let _server = aim_binder_host::server::Server::start(&name).unwrap();
        super::super::binder::init(&name).unwrap();
        let (sender, receiver) = std::os::unix::net::UnixStream::pair().unwrap();
        let proof = std::fs::File::open("/dev/null").unwrap();
        let mut incoming =
            receive_control(sender.as_raw_fd(), receiver.as_raw_fd(), proof.as_raw_fd());
        let fd = incoming.owned[0].0;
        let mut output = [0u8; 24];
        assert_eq!(
            control_to_guest(&mut incoming, None, 0, true, output.as_mut_ptr() as u64, 24).unwrap(),
            (24, 0)
        );
        assert!(fdtab::visible(fd));
        assert!(incoming.owned.is_empty());
        drop(incoming);
        assert!(unsafe { libc::fcntl(fd, libc::F_GETFD) } >= 0);
        fdtab::withdraw_guest(fd).unwrap();
        fdtab::on_close(fd);
        unsafe {
            libc::close(fd);
        }

        let mut first =
            receive_control(sender.as_raw_fd(), receiver.as_raw_fd(), proof.as_raw_fd());
        let mut second =
            receive_control(sender.as_raw_fd(), receiver.as_raw_fd(), proof.as_raw_fd());
        let a = first.owned[0].0;
        let b = second.owned[0].0;
        first.bytes.extend_from_slice(&second.bytes);
        first.owned.append(&mut second.owned);
        fdtab::keep_hidden(b);
        let mut failed_output = [0xabu8; 48];
        assert_eq!(
            control_to_guest(
                &mut first,
                None,
                0,
                false,
                failed_output.as_mut_ptr() as u64,
                48
            ),
            Err(-(EBADF as i64))
        );
        drop(first);
        fdtab::unhide(b);
        assert!(!fdtab::visible(a));
        assert_eq!(unsafe { libc::fcntl(a, libc::F_GETFD) }, -1);
        assert_eq!(unsafe { libc::fcntl(b, libc::F_GETFD) }, -1);
        assert_eq!(failed_output, [0xab; 48]);
    }
}
