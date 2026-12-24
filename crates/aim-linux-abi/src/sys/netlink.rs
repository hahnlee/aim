//! AF_NETLINK: NETLINK_ROUTE, the rtnetlink subset Android's network stack
//! uses on the kernel's devices (`netif`): link and address dumps
//! (bionic's getifaddrs), address and link changes (netd, NetworkStack),
//! and the link and address groups (EthernetTracker's and IpClient's
//! NetlinkMonitors); and NETLINK_KOBJECT_UEVENT, whose one group carries
//! the kernel's uevents (`uevent`) and the ones a privileged process hands
//! the kernel to announce; NETLINK_AUDIT (`netlink_audit`) and
//! NETLINK_GENERIC (`genetlink`), and NETLINK_USERSOCK for user protocols.
//! Other netlink families are
//! EPROTONOSUPPORT.
//!
//! A netlink socket is a host AF_UNIX datagram socket bound to
//! `<runtime>/netlink/<protocol>:<portid>-<groups>`, so poll, epoll and
//! plain reads work on it. A request is handled in the calling process, and
//! the replies and every announcement are datagrams sent to the listening
//! sockets' names, one netlink message each (a dump is several reads, as a
//! large dump is on Linux). Each datagram starts with what Linux keeps
//! beside the message: the group it was sent to, the sender's port id and
//! its credentials, which a receive turns into the source address and
//! SCM_CREDENTIALS. A name whose socket is gone is removed when a send
//! finds it refused.
//!
//! - Dumps: RTM_GETLINK, RTM_GETADDR, RTM_GETROUTE (the kernel's IPv6
//!   table, `addrconf`; there is no IPv4 one); RTM_GETNEIGH and
//!   RTM_GETRULE dump nothing (no neighbours or rules: the host routes
//!   every socket).
//! - Changes: RTM_NEWLINK/RTM_SETLINK (flags, MTU), RTM_NEWADDR,
//!   RTM_DELADDR; with CAP_NET_ADMIN.
//! - Groups: RTNLGRP_LINK, RTNLGRP_IPV4_IFADDR, RTNLGRP_IPV6_IFADDR,
//!   RTNLGRP_IPV6_ROUTE, RTNLGRP_IPV6_PREFIX and RTNLGRP_ND_USEROPT (a
//!   router advertisement's RDNSS).

use std::net::IpAddr;
use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Mutex, OnceLock};

use super::addrconf::Route6;
use super::netif::{self, Addr, Event, Link};
use crate::errno::{self, EINVAL, ENODEV, EPERM, Errno};

mod messages;
mod requests;

use messages::{addr_msg, admin, link_msg, route_msg};
pub(super) use messages::{align, attr, attrs, nlmsg};
use requests::{inject, request};

pub const NETLINK_ROUTE: u64 = 0;
pub const NETLINK_USERSOCK: u64 = 2;
pub const NETLINK_KOBJECT_UEVENT: u64 = 15;
pub const NETLINK_GENERIC: u64 = 16;
use super::netlink_audit::NETLINK_AUDIT;
pub const L_AF_NETLINK: u16 = 16;
pub const SOL_NETLINK: u64 = 270;

const NLMSG_ERROR: u16 = 2;
pub(super) const NLMSG_DONE: u16 = 3;
const NLM_F_REQUEST: u16 = 0x1;
pub(super) const NLM_F_MULTI: u16 = 0x2;
const NLM_F_ACK: u16 = 0x4;
pub(super) const NLM_F_DUMP: u16 = 0x300;
const NLM_F_REPLACE: u16 = 0x100;
const NLM_F_EXCL: u16 = 0x200;

const RTM_NEWLINK: u16 = 16;
const RTM_DELLINK: u16 = 17;
const RTM_GETLINK: u16 = 18;
const RTM_SETLINK: u16 = 19;
const RTM_NEWADDR: u16 = 20;
const RTM_DELADDR: u16 = 21;
const RTM_GETADDR: u16 = 22;
const RTM_NEWPREFIX: u16 = 52;
const RTM_NEWNDUSEROPT: u16 = 68;
const RTM_NEWROUTE: u16 = 24;
const RTM_DELROUTE: u16 = 25;
const RTM_GETROUTE: u16 = 26;
const RTM_GETNEIGH: u16 = 30;
const RTM_GETRULE: u16 = 34;

const IFLA_ADDRESS: u16 = 1;
const IFLA_BROADCAST: u16 = 2;
const IFLA_IFNAME: u16 = 3;
const IFLA_MTU: u16 = 4;
const IFLA_TXQLEN: u16 = 13;
const IFLA_OPERSTATE: u16 = 16;

const IFA_ADDRESS: u16 = 1;
const IFA_LOCAL: u16 = 2;
const IFA_LABEL: u16 = 3;
const IFA_BROADCAST: u16 = 4;
const IFA_CACHEINFO: u16 = 6;
const IFA_FLAGS: u16 = 8;
const IFA_F_DEPRECATED: u32 = 0x20;
const IFA_F_PERMANENT: u32 = 0x80;

const RTA_DST: u16 = 1;
const RTA_OIF: u16 = 4;
const RTA_GATEWAY: u16 = 5;
const RTA_PRIORITY: u16 = 6;
const RTA_METRICS: u16 = 8;
const RTA_CACHEINFO: u16 = 12;
const RTA_TABLE: u16 = 15;
const RTA_PREF: u16 = 20;
const RTAX_HOPLIMIT: u16 = 10;
/// `RT_TABLE_COMPAT`: what rtm_table says of a table above 255.
const RT_TABLE_COMPAT: u8 = 252;

/// RTNLGRP_LINK, RTNLGRP_IPV4_IFADDR, RTNLGRP_IPV6_IFADDR,
/// RTNLGRP_IPV6_ROUTE as bind masks.
const GRP_LINK: u32 = 1 << 0;
const GRP_IPV4_IFADDR: u32 = 1 << 4;
const GRP_IPV6_IFADDR: u32 = 1 << 8;
const GRP_IPV6_ROUTE: u32 = 1 << 10;
const GRP_IPV6_PREFIX: u32 = 1 << 17;
const GRP_ND_USEROPT: u32 = 1 << 19;
/// `NDUSEROPT_SRCADDR`, `PREFIX_ADDRESS`, `PREFIX_CACHEINFO`.
const NDUSEROPT_SRCADDR: u16 = 1;
const PREFIX_ADDRESS: u16 = 1;
const PREFIX_CACHEINFO: u16 = 2;
/// `ICMPV6_ROUTER_ADVERTISEMENT`, `ND_OPT_PREFIX_INFORMATION`.
const ICMPV6_ROUTER_ADVERTISEMENT: u8 = 134;
const ND_OPT_PREFIX_INFORMATION: u8 = 3;

const NETLINK_ADD_MEMBERSHIP: u64 = 1;
const NETLINK_DROP_MEMBERSHIP: u64 = 2;
const NETLINK_NO_ENOBUFS: u64 = 5;
const NETLINK_CAP_ACK: u64 = 10;
const NETLINK_EXT_ACK: u64 = 11;
const NETLINK_GET_STRICT_CHK: u64 = 12;

const EOPNOTSUPP: Errno = 95;
const ECONNREFUSED: Errno = 111;
const EADDRINUSE: Errno = 98;
const CAP_NET_ADMIN: u32 = 12;
const CAP_SYS_ADMIN: u32 = 21;
/// The largest uevent the kernel sends.
const UEVENT_BUFFER_SIZE: usize = 2048;

/// A netlink socket's state.
pub struct Socket {
    /// SOCK_RAW or SOCK_DGRAM (the same for netlink).
    pub ty: u64,
    pub proto: u64,
    portid: AtomicU32,
    groups: AtomicU32,
    cap_ack: AtomicU32,
    /// The host name the socket is bound to.
    path: Mutex<PathBuf>,
    /// The process that bound it, which removes the name when it closes
    /// the socket (a fork child that closes its copy does not).
    owner: i64,
}

impl Drop for Socket {
    fn drop(&mut self) {
        if self.owner == super::process::getpid() {
            let _ = std::fs::remove_file(&*self.path.lock().unwrap());
        }
    }
}

fn dir() -> PathBuf {
    netif::kernel_dir("netlink")
}

fn name_of(proto: u64, portid: u32, groups: u32) -> String {
    format!("{proto}:{}-{groups:x}", portid as i32)
}

/// The protocol, port id and groups of a socket's name.
fn parse_name(name: &str) -> Option<(u64, u32, u32)> {
    let (proto, rest) = name.split_once(':')?;
    let (p, g) = rest.rsplit_once('-')?;
    Some((
        proto.parse().ok()?,
        p.parse::<i32>().ok()? as u32,
        u32::from_str_radix(g, 16).ok()?,
    ))
}

/// Autobind counters, per protocol (MAX_LINKS): port ids are per protocol
/// on Linux.
static NEXT: [AtomicU32; 32] = [const { AtomicU32::new(0) }; 32];

/// Bind host socket `fd` to the name of `portid` (and `groups`), replacing
/// a stale name of the same port.
fn bind_name(fd: i32, proto: u64, portid: u32, groups: u32) -> Result<PathBuf, Errno> {
    let p = dir().join(name_of(proto, portid, groups));
    let t = super::net::host_target_of_path(&p);
    for _ in 0..2 {
        let r = super::net::with_target(&t, |sa, len| {
            // SAFETY: binding our socket to a name in the netlink directory.
            errno::check(unsafe { libc::bind(fd, sa, len) } as i64)
        });
        match r {
            0 => return Ok(p),
            r if r == -(EADDRINUSE as i64) && !alive(&p) => {
                let _ = std::fs::remove_file(&p);
            }
            r => return Err(-r as Errno),
        }
    }
    Err(EADDRINUSE)
}

/// Whether a live socket of `proto` holds port id `portid`, with any groups.
pub(super) fn taken(proto: u64, portid: u32) -> bool {
    let Ok(entries) = std::fs::read_dir(dir()) else {
        return false;
    };
    entries.flatten().any(|e| {
        e.file_name()
            .to_str()
            .and_then(parse_name)
            .is_some_and(|(p, id, _)| (p, id) == (proto, portid))
            && alive(&e.path())
    })
}

/// Whether a socket is bound at `p`: connecting a datagram probe to a
/// name with no socket is refused.
fn alive(p: &std::path::Path) -> bool {
    // SAFETY: a probe socket of our own, closed below.
    let probe = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_DGRAM, 0) };
    let r = super::net::with_target(&super::net::host_target_of_path(p), |sa, len| {
        // SAFETY: connecting our probe.
        errno::check(unsafe { libc::connect(probe, sa, len) } as i64)
    });
    // SAFETY: our probe.
    unsafe { libc::close(probe) };
    r != -(ECONNREFUSED as i64) && r != -2
}

/// A new port id: the process id for its first socket of the protocol,
/// then negative numbers unique to the process, as Linux autobinds.
fn new_portid(proto: u64) -> u32 {
    let pid = super::process::getpid() as u32;
    let next = &NEXT[proto as usize];
    match next.fetch_add(1, Ordering::Relaxed) {
        0 => pid,
        n => (-((pid as i32 & 0xf_ffff) << 11 | (n as i32 & 0x7ff)) - 4096) as u32,
    }
}

/// `socket(AF_NETLINK, ty, proto)`: a bound host datagram socket.
pub fn socket(ty: u64, proto: u64) -> Result<(i32, Socket), i64> {
    if ![
        NETLINK_ROUTE,
        NETLINK_USERSOCK,
        NETLINK_AUDIT,
        NETLINK_KOBJECT_UEVENT,
        NETLINK_GENERIC,
    ]
    .contains(&proto)
    {
        return Err(-93); // EPROTONOSUPPORT
    }
    if proto == NETLINK_KOBJECT_UEVENT {
        // Drain earlier owner records before this socket can join a group:
        // Linux does not replay existing devices when a listener binds.
        super::evdev::watch()
            .map_err(|e| -(errno::from_darwin(e.raw_os_error().unwrap_or(libc::EIO)) as i64))?;
    }
    // SAFETY: a plain datagram socket.
    let fd = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_DGRAM, 0) };
    if fd < 0 {
        return Err(-(errno::last() as i64));
    }
    super::net::size_buffers(fd);
    let portid = new_portid(proto);
    match bind_name(fd, proto, portid, 0) {
        Ok(path) => Ok((
            fd,
            Socket {
                ty,
                proto,
                portid: AtomicU32::new(portid),
                groups: AtomicU32::new(0),
                cap_ack: AtomicU32::new(0),
                path: Mutex::new(path),
                owner: super::process::getpid(),
            },
        )),
        Err(e) => {
            // SAFETY: closing the socket we made.
            unsafe { libc::close(fd) };
            Err(-(e as i64))
        }
    }
}

impl Socket {
    /// Give the socket a new port id and group set, renaming its name.
    fn rename(&self, portid: u32, groups: u32) -> Result<(), Errno> {
        let mut path = self.path.lock().unwrap();
        let new = dir().join(name_of(self.proto, portid, groups));
        if new != *path {
            if portid != self.portid.load(Ordering::Relaxed) && taken(self.proto, portid) {
                return Err(EADDRINUSE);
            }
            std::fs::rename(&*path, &new).map_err(|e| e.raw_os_error().unwrap_or(EINVAL))?;
            *path = new;
        }
        self.portid.store(portid, Ordering::Relaxed);
        self.groups.store(groups, Ordering::Relaxed);
        listening(self.proto, groups);
        Ok(())
    }

    /// Linux `struct sockaddr_nl` of this socket.
    pub fn local_name(&self) -> Vec<u8> {
        sockaddr_nl(
            self.portid.load(Ordering::Relaxed),
            self.groups.load(Ordering::Relaxed),
        )
    }

    /// Fork: the socket's state.
    pub fn save(&self, w: &mut super::fork_state::Writer) {
        w.u64(self.ty);
        w.u64(self.proto);
        w.u32(self.portid.load(Ordering::Relaxed));
        w.u32(self.groups.load(Ordering::Relaxed));
        w.u32(self.cap_ack.load(Ordering::Relaxed));
        w.bytes(self.path.lock().unwrap().as_os_str().as_encoded_bytes());
    }

    pub fn load(r: &mut super::fork_state::Reader) -> Socket {
        let (ty, proto) = (r.u64(), r.u64());
        let (portid, groups, cap_ack) = (r.u32(), r.u32(), r.u32());
        let path = PathBuf::from(String::from_utf8_lossy(&r.bytes()).into_owned());
        if proto == NETLINK_KOBJECT_UEVENT {
            listening(proto, groups);
        }
        Socket {
            ty,
            proto,
            portid: AtomicU32::new(portid),
            groups: AtomicU32::new(groups),
            cap_ack: AtomicU32::new(cap_ack),
            path: Mutex::new(path),
            owner: 0,
        }
    }
}

/// A process listening to link changes watches the Mac's network, whose
/// changes are link changes.
fn listening(proto: u64, groups: u32) {
    if proto == NETLINK_ROUTE && groups & GRP_LINK != 0 {
        super::uplink::watch(netif::refresh);
    }
    if proto == NETLINK_KOBJECT_UEVENT && groups & 1 != 0 {
        if let Err(e) = super::evdev::watch() {
            crate::diag!("[linux-abi] input hotplug listener: {e}");
        }
    }
}

/// The state of the socket bound to `name` in the netlink directory (a
/// netlink socket that arrived by exec or `SCM_RIGHTS`).
pub fn adopt(name: &std::ffi::OsStr) -> Option<Socket> {
    let (proto, portid, groups) = parse_name(name.to_str()?)?;
    let path = dir().join(name);
    std::fs::symlink_metadata(&path).ok()?;
    listening(proto, groups);
    Some(Socket {
        ty: 3,
        proto,
        portid: AtomicU32::new(portid),
        groups: AtomicU32::new(groups),
        cap_ack: AtomicU32::new(0),
        path: Mutex::new(path),
        owner: super::process::getpid(),
    })
}

pub fn sockaddr_nl(portid: u32, groups: u32) -> Vec<u8> {
    let mut v = L_AF_NETLINK.to_le_bytes().to_vec();
    v.extend_from_slice(&[0, 0]);
    v.extend_from_slice(&portid.to_le_bytes());
    v.extend_from_slice(&groups.to_le_bytes());
    v
}

/// Parse a guest `sockaddr_nl`: (port id, groups).
pub fn parse_sockaddr(ptr: u64, len: u32) -> Result<(u32, u32), i64> {
    if ptr == 0 || len < 12 {
        return Err(-(EINVAL as i64));
    }
    // SAFETY: a guest sockaddr of at least 12 bytes.
    let b = user_try!(crate::sys::user_memory::read_exact(ptr, 12));
    if u16::from_le_bytes([b[0], b[1]]) != L_AF_NETLINK {
        return Err(-(EINVAL as i64));
    }
    Ok((
        u32::from_le_bytes(b[4..8].try_into().unwrap()),
        u32::from_le_bytes(b[8..12].try_into().unwrap()),
    ))
}

/// `bind`: a port id of 0 keeps the socket's; groups replace its groups.
pub fn bind(s: &Socket, portid: u32, groups: u32) -> i64 {
    if s.proto == NETLINK_USERSOCK && groups != 0 && admin().is_err() {
        return -(EPERM as i64);
    }
    let portid = if portid == 0 {
        s.portid.load(Ordering::Relaxed)
    } else {
        portid
    };
    let groups = if s.proto == NETLINK_AUDIT {
        match super::netlink_audit::bind_groups(groups) {
            Ok(groups) => groups,
            Err(e) => return -(e as i64),
        }
    } else {
        groups
    };
    match s.rename(portid, groups) {
        Ok(()) => 0,
        Err(e) => -(e as i64),
    }
}

/// The connected peer is inode metadata, shared by fork/exec and received
/// descriptors, like the backing socket's receive queue. A single xattr
/// update publishes the connection state, port id and lowest group together.
const PEER: &std::ffi::CStr = c"dev.aim.netlink-peer";

fn peer(path: &std::path::Path) -> Result<Option<(u32, u32)>, Errno> {
    let path = std::ffi::CString::new(path.as_os_str().as_bytes()).map_err(|_| EINVAL)?;
    let mut b = [0u8; 12];
    // SAFETY: a live pathname and a writable buffer of the supplied size.
    let n = unsafe {
        libc::getxattr(
            path.as_ptr(),
            PEER.as_ptr(),
            b.as_mut_ptr().cast(),
            b.len(),
            0,
            0,
        )
    };
    if n < 0 {
        return match errno::last() {
            errno::ENODATA => Ok(None),
            e => Err(e),
        };
    }
    if n != b.len() as isize {
        return Err(errno::EIO);
    }
    let word = |i| u32::from_le_bytes(b[i..i + 4].try_into().unwrap());
    Ok((word(0) != 0).then(|| (word(4), word(8))))
}

pub fn peer_name(s: &Socket) -> Result<Vec<u8>, Errno> {
    let (portid, groups) = peer(&s.path.lock().unwrap())?.unwrap_or((0, 0));
    Ok(sockaddr_nl(portid, groups))
}

fn allowed(s: &Socket, portid: u32, groups: u32) -> Result<(), Errno> {
    // netlink(7), NL_CFG_F_NONROOT_SEND: only USERSOCK among our families
    // allows a non-admin sender to address other user sockets or groups.
    if s.proto != NETLINK_USERSOCK && (portid != 0 || groups != 0) {
        admin()?;
    }
    Ok(())
}

/// `netlink_connect`: no destination lookup until send; AF_UNSPEC clears
/// both the default destination and the incoming unicast peer restriction.
pub fn connect(s: &Socket, dst: Option<(u32, u32)>) -> i64 {
    let (portid, groups) = dst.unwrap_or((0, 0));
    if let Err(e) = allowed(s, portid, groups) {
        return -(e as i64);
    }
    let mut b = Vec::with_capacity(12);
    for v in [
        u32::from(dst.is_some()),
        portid,
        groups & groups.wrapping_neg(),
    ] {
        b.extend_from_slice(&v.to_le_bytes());
    }
    let path = s.path.lock().unwrap();
    let path = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
    // SAFETY: a live pathname and an initialized attribute buffer.
    errno::check(unsafe {
        libc::setxattr(
            path.as_ptr(),
            PEER.as_ptr(),
            b.as_ptr().cast(),
            b.len(),
            0,
            0,
        )
    } as i64)
}

pub fn setsockopt(s: &Socket, opt: u64, v: u32) -> i64 {
    let bit = |g: u32| {
        if (1..=32).contains(&g) {
            Ok(1u32 << (g - 1))
        } else {
            Err(-(EINVAL as i64))
        }
    };
    let groups = s.groups.load(Ordering::Relaxed);
    let r = match opt {
        NETLINK_ADD_MEMBERSHIP => bit(v).map(|b| groups | b),
        NETLINK_DROP_MEMBERSHIP => bit(v).map(|b| groups & !b),
        NETLINK_CAP_ACK => {
            s.cap_ack.store(v, Ordering::Relaxed);
            return 0;
        }
        // Extended acks are optional, the kernel checks strictly anyway,
        // and a full receive queue drops announcements without ENOBUFS.
        NETLINK_EXT_ACK | NETLINK_GET_STRICT_CHK | NETLINK_NO_ENOBUFS => return 0,
        _ => return -92, // ENOPROTOOPT
    };
    match r {
        Ok(g) => bind(s, 0, g),
        Err(e) => e,
    }
}

// ---- delivery ---------------------------------------------------------------

/// The process's unbound sending socket.
fn sender() -> i32 {
    static FD: OnceLock<i32> = OnceLock::new();
    *FD.get_or_init(|| {
        // SAFETY: a plain datagram socket, kept for the process.
        let fd = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_DGRAM, 0) };
        if fd < 0 {
            return -1;
        }
        // SAFETY: plain fcntl on our fd.
        unsafe {
            libc::fcntl(fd, libc::F_SETFL, libc::O_NONBLOCK);
            libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
        }
        super::net::size_buffers(fd);
        super::fdtab::hide(fd)
    })
}

/// What precedes each message on a socket's queue: the group it was sent
/// to (as a bind mask; 0 for a unicast), the sender's port id (0: the
/// kernel) and the sender's pid, uid and gid.
pub const META: usize = 20;

/// The kernel as a sender.
const KERNEL: (u32, [u32; 3]) = (0, [0; 3]);

/// The source address (`struct sockaddr_nl`) and credentials (`struct
/// ucred`) of a received message's metadata.
pub fn parse_meta(m: &[u8; META]) -> (Vec<u8>, [u32; 3]) {
    let w = |i: usize| u32::from_le_bytes(m[i..i + 4].try_into().unwrap());
    (sockaddr_nl(w(4), w(0)), [w(8), w(12), w(16)])
}

/// Send one message to the socket named `p`. Returns the Linux errno of a
/// failure. A full queue drops the message, as Linux drops a broadcast to
/// a full receiver.
fn deliver(p: &std::path::Path, group: u32, from: (u32, [u32; 3]), msg: &[u8]) -> Option<Errno> {
    deliver_on(sender(), p, group, from, msg, 0).err()
}

fn deliver_on(
    fd: i32,
    p: &std::path::Path,
    group: u32,
    from: (u32, [u32; 3]),
    msg: &[u8],
    flags: i32,
) -> Result<(), Errno> {
    let mut d = Vec::with_capacity(META + msg.len());
    for v in [group, from.0, from.1[0], from.1[1], from.1[2]] {
        d.extend_from_slice(&v.to_le_bytes());
    }
    d.extend_from_slice(msg);
    let r = super::net::with_target(&super::net::host_target_of_path(p), |sa, len| {
        // SAFETY: sending our buffer to a named socket.
        errno::check(unsafe { libc::sendto(fd, d.as_ptr().cast(), d.len(), flags, sa, len) } as i64)
    });
    if r < 0 { Err(-r as Errno) } else { Ok(()) }
}

/// Send each `(group, message)` to the sockets of `proto` bound to its
/// group, except the sender and unicast destination in `except`.
fn broadcast(
    proto: u64,
    msgs: &[(u32, Vec<u8>)],
    from: (u32, [u32; 3]),
    except: Option<(u32, u32)>,
) {
    let Ok(entries) = std::fs::read_dir(dir()) else {
        return;
    };
    for e in entries.flatten() {
        let Some((p, id, groups)) = e.file_name().to_str().and_then(parse_name) else {
            continue;
        };
        if p != proto || except.is_some_and(|(sender, dst)| id == sender || id == dst) {
            continue;
        }
        for (g, m) in msgs {
            if groups & g == 0 {
                continue;
            }
            if matches!(deliver(&e.path(), *g, from, m), Some(ECONNREFUSED | 2)) {
                let _ = std::fs::remove_file(e.path());
                break;
            }
        }
    }
}

/// The kernel's message to the socket of `proto` bound to `portid`;
/// whether it got there.
pub(super) fn unicast(proto: u64, portid: u32, msg: &[u8]) -> bool {
    let Ok(entries) = std::fs::read_dir(dir()) else {
        return false;
    };
    entries.flatten().any(|e| {
        e.file_name()
            .to_str()
            .and_then(parse_name)
            .is_some_and(|(p, id, _)| p == proto && id == portid)
            && deliver(&e.path(), 0, KERNEL, msg).is_none()
    })
}

/// The kernel's message to the sockets of `proto` in `group`.
pub(super) fn multicast(proto: u64, group: u32, msg: &[u8]) {
    broadcast(proto, &[(group, msg.to_vec())], KERNEL, None);
}

/// Announce device changes to the sockets listening to their groups.
pub fn announce(events: &[Event]) {
    if events.is_empty() {
        return;
    }
    let msgs: Vec<(u32, Vec<u8>)> = events
        .iter()
        .map(|e| match e {
            Event::Link(l) => (GRP_LINK, link_msg(RTM_NEWLINK, 0, 0, 0, l)),
            Event::NewAddr(l, a) | Event::DelAddr(l, a) => {
                let ty = if matches!(e, Event::NewAddr(..)) {
                    RTM_NEWADDR
                } else {
                    RTM_DELADDR
                };
                let g = if a.ip.is_ipv4() {
                    GRP_IPV4_IFADDR
                } else {
                    GRP_IPV6_IFADDR
                };
                (g, addr_msg(ty, 0, 0, 0, l, a))
            }
            Event::NewRoute(r) => (GRP_IPV6_ROUTE, route_msg(RTM_NEWROUTE, 0, 0, 0, r)),
            Event::DelRoute(r) => (GRP_IPV6_ROUTE, route_msg(RTM_DELROUTE, 0, 0, 0, r)),
            Event::UserOpt { index, opt, router } => {
                // struct nduseroptmsg, the option, NDUSEROPT_SRCADDR
                // (`ndisc_ra_useropt`).
                let mut b = vec![10u8, 0];
                b.extend_from_slice(&(opt.len() as u16).to_le_bytes());
                b.extend_from_slice(&(*index as i32).to_le_bytes());
                b.extend_from_slice(&[ICMPV6_ROUTER_ADVERTISEMENT, 0, 0, 0, 0, 0, 0, 0]);
                b.extend_from_slice(opt);
                b.resize(align(b.len()), 0);
                attr(&mut b, NDUSEROPT_SRCADDR, &router.octets());
                (GRP_ND_USEROPT, nlmsg(RTM_NEWNDUSEROPT, 0, 0, 0, &b))
            }
            Event::Prefix {
                index,
                prefix,
                plen,
                flags,
                valid,
                preferred,
            } => {
                // struct prefixmsg, PREFIX_ADDRESS, PREFIX_CACHEINFO
                // (`inet6_fill_prefix`).
                let mut b = vec![10u8, 0, 0, 0];
                b.extend_from_slice(&(*index as i32).to_le_bytes());
                b.extend_from_slice(&[ND_OPT_PREFIX_INFORMATION, *plen, *flags, 0]);
                attr(&mut b, PREFIX_ADDRESS, &prefix.octets());
                let mut ci = preferred.to_le_bytes().to_vec();
                ci.extend_from_slice(&valid.to_le_bytes());
                attr(&mut b, PREFIX_CACHEINFO, &ci);
                (GRP_IPV6_PREFIX, nlmsg(RTM_NEWPREFIX, 0, 0, 0, &b))
            }
        })
        .collect();
    broadcast(NETLINK_ROUTE, &msgs, KERNEL, None);
}

/// Broadcast a kernel uevent (`uevent::emit`) to the uevent sockets bound
/// to its group, the only one the kernel sends to.
pub fn uevent(msg: &[u8]) {
    broadcast(NETLINK_KOBJECT_UEVENT, &[(1, msg.to_vec())], KERNEL, None);
}

/// A message the socket sent to `dst` (port id and groups; the kernel when
/// None: the connected destination, initially the kernel). Unicast data
/// stays opaque, as on Linux; only port 0 interprets requests.
pub fn send(fd: i32, s: &Socket, data: &[u8], dst: Option<(u32, u32)>, flags: i32) -> i64 {
    if flags & libc::MSG_OOB != 0 {
        return -(EOPNOTSUPP as i64);
    }
    if data.is_empty() {
        return -(errno::ENODATA as i64);
    }
    let portid = s.portid.load(Ordering::Relaxed);
    let (dst_portid, groups) = match dst {
        Some(dst) => {
            if let Err(e) = allowed(s, dst.0, dst.1) {
                return -(e as i64);
            }
            dst
        }
        None => match peer(&s.path.lock().unwrap()) {
            Ok(dst) => dst.unwrap_or((0, 0)),
            Err(e) => return -(e as i64),
        },
    };
    // Linux sends to the lowest group named.
    let group = groups & groups.wrapping_neg();
    let path = s.path.lock().unwrap().clone();
    let c = super::cred::peer(super::process::getpid() as i32);
    let cred = [c.pid as u32, c.uid, c.gid];
    if group != 0 {
        broadcast(
            s.proto,
            &[(group, data.to_vec())],
            (portid, cred),
            Some((portid, dst_portid)),
        );
    }
    if dst_portid != 0 {
        return match send_user(fd, s.proto, dst_portid, group, (portid, cred), data, flags) {
            Ok(()) => data.len() as i64,
            Err(e) => -(e as i64),
        };
    }
    if s.proto == NETLINK_USERSOCK {
        // Linux's USERSOCK kernel endpoint has no input handler, so it
        // refuses unicast to port 0 even after a multicast was delivered.
        return -(ECONNREFUSED as i64);
    }
    let cap_ack = s.cap_ack.load(Ordering::Relaxed) != 0;
    let mut replies = Vec::new();
    let mut at = 0;
    while at + 16 <= data.len() {
        let len = u32::from_le_bytes(data[at..at + 4].try_into().unwrap()) as usize;
        if len < 16 || at + len > data.len() {
            break;
        }
        let m = &data[at..at + len];
        let ty = u16::from_le_bytes([m[4], m[5]]);
        let flags = u16::from_le_bytes([m[6], m[7]]);
        let seq = u32::from_le_bytes(m[8..12].try_into().unwrap());
        // Control messages and non-requests are not answered.
        if flags & NLM_F_REQUEST != 0 && ty >= 16 {
            let err = match s.proto {
                NETLINK_ROUTE => request(ty, flags, seq, portid, &m[16..], &mut replies),
                NETLINK_AUDIT => {
                    super::netlink_audit::request(ty, seq, portid, &m[16..], &mut replies)
                }
                NETLINK_GENERIC => {
                    super::genetlink::request(ty, flags, seq, portid, &m[16..], &mut replies)
                }
                _ => inject(&m[16..], cred),
            };
            if err != 0 || flags & NLM_F_ACK != 0 {
                // struct nlmsgerr: the error and the request's header,
                // with its payload for an error unless NETLINK_CAP_ACK.
                let mut b = (-err).to_le_bytes().to_vec();
                b.extend_from_slice(if err != 0 && !cap_ack { m } else { &m[..16] });
                replies.push(nlmsg(NLMSG_ERROR, 0, seq, portid, &b));
            }
        }
        at += align(len);
    }
    for r in &replies {
        deliver(&path, 0, KERNEL, r);
    }
    data.len() as i64
}

fn send_user(
    fd: i32,
    proto: u64,
    portid: u32,
    group: u32,
    from: (u32, [u32; 3]),
    data: &[u8],
    flags: i32,
) -> Result<(), Errno> {
    let nonblock = flags & libc::MSG_DONTWAIT != 0 || super::fdtab::nonblocking(fd);
    let sent = super::net::send_when_room(fd, nonblock, || {
        match send_user_once(fd, proto, portid, group, from, data, flags) {
            Ok(()) => 0,
            Err(error) => -(error as i64),
        }
    });
    match sent {
        0 => Ok(()),
        error => Err(-error as Errno),
    }
}

fn send_user_once(
    fd: i32,
    proto: u64,
    portid: u32,
    group: u32,
    from: (u32, [u32; 3]),
    data: &[u8],
    flags: i32,
) -> Result<(), Errno> {
    let entries = std::fs::read_dir(dir())
        .map_err(|e| errno::from_darwin(e.raw_os_error().unwrap_or(libc::EIO)))?;
    for entry in entries {
        let entry = entry.map_err(|e| errno::from_darwin(e.raw_os_error().unwrap_or(libc::EIO)))?;
        if !entry
            .file_name()
            .to_str()
            .and_then(parse_name)
            .is_some_and(|(p, id, _)| (p, id) == (proto, portid))
        {
            continue;
        }
        let path = entry.path();
        let result = (|| {
            // netlink_getsockbyportid: a connected receiver refuses
            // unicast from every port other than its connected peer.
            if peer(&path)?.is_some_and(|(id, _)| id != from.0) {
                return Err(ECONNREFUSED);
            }
            // The outer loop owns Linux's blocking and timeout semantics; a
            // datagram send itself does not wait (`net::send`).
            deliver_on(fd, &path, group, from, data, flags & !libc::MSG_DONTWAIT)
        })();
        return result.map_err(|e| if e == errno::ENOENT { ECONNREFUSED } else { e });
    }
    Err(ECONNREFUSED)
}

#[cfg(test)]
mod tests;
