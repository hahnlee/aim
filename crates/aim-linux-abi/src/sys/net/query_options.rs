//! `getsockopt` and the host state it is answered from.

use super::connection::clamp_mss;
use super::create::{Cred, peer_cred};
use super::options::{
    IPPROTO_IP, L_IP_MULTICAST_ALL, L_SO_ACCEPTCONN, L_SO_BINDTODEVICE, L_SO_DOMAIN, L_SO_ERROR,
    L_SO_LINGER, L_SO_MARK, L_SO_PASSCRED, L_SO_PEERCRED, L_SO_PRIORITY, L_SO_PROTOCOL,
    L_SO_RCVBUF, L_SO_RCVTIMEO, L_SO_RCVTIMEO_NEW, L_SO_SNDLOWAT, L_SO_SNDTIMEO, L_SO_SNDTIMEO_NEW,
    L_SO_TIMESTAMP_NEW, L_SO_TIMESTAMP_OLD, L_SO_TIMESTAMPNS_NEW, L_SO_TIMESTAMPNS_OLD, L_SO_TYPE,
    L_TCP_MAXSEG, L_TCP_USER_TIMEOUT, STAMP, STAMP_NEW, STAMP_NS, TCP_MSS_DEFAULT,
    TCP_RXT_CONNDROPTIME, host_protocol, int_option, put_opt,
};
use super::*;

/// sizeof(struct socket_fdinfo), and offsetof its `.psi.soi_state`,
/// `.psi.soi_so`, `.psi.soi_error` and `.psi.soi_rcv.sbi_cc`.
pub(super) const SOCKET_FDINFO: usize = 792;

pub(super) const SOI_SO: usize = 160;

pub(super) const SO_ACCEPTCONN: i16 = 0x2;
pub(super) const SOI_OPTIONS: usize = 188;

pub(super) const SOI_STATE: usize = 192;

const SOI_ERROR: usize = 202;

pub(super) const SBI_CC: usize = 208;

/// `soi_proto.pri_un.unsi_conn_so`.
pub(super) const UNSI_CONN_SO: usize = 264;

/// Darwin's `soi_state` flags of a shut direction.
pub(super) const SS_CANTSENDMORE: i16 = 0x10;

pub(super) const SS_CANTRCVMORE: i16 = 0x20;

/// Guest socket `fd`'s PROC_PIDFDSOCKETINFO; None for any other fd.
pub(super) fn socket_info(fd: i32) -> Option<[u8; SOCKET_FDINFO]> {
    if !matches!(fdtab::get(fd), Some(Kind::Sock(_))) {
        return None;
    }
    const PROC_PIDFDSOCKETINFO: i32 = 3;
    let mut info = [0u8; SOCKET_FDINFO];
    // SAFETY: getpid; proc_pidfdinfo into a buffer of the struct's size.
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

/// The bytes queued to receive on host socket `fd` (`soi_rcv.sbi_cc`), 0 for
/// any other fd.
pub(super) fn queued(fd: i32) -> u32 {
    socket_info(fd).map_or(0, |info| {
        u32::from_ne_bytes(info[SBI_CC..SBI_CC + 4].try_into().unwrap())
    })
}

/// A socket's pending error as Linux sees it.
pub(in crate::sys) enum Pending {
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
pub(in crate::sys) fn pending_error(fd: i32) -> Option<Pending> {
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
    (host || kept || s.peer_reset(fd, false)).then_some(Pending::Error(queued))
}

/// The directions shut on guest socket `fd` (its `soi_state`'s
/// SS_CANTRCVMORE and SS_CANTSENDMORE), as Linux's `sk_shutdown`, which
/// `unix_poll` and `datagram_poll` report as a hangup only once both are
/// shut. Darwin marks either with EOF and HUP alike, and none for sending
/// whose AF_UNIX peer is shut for receiving. None for any other fd.
pub(in crate::sys) fn shut_directions(fd: i32) -> Option<crate::sys::tcp_shutdown::Shutdown> {
    let info = socket_info(fd)?;
    let state = i16::from_ne_bytes(info[SOI_STATE..SOI_STATE + 2].try_into().unwrap());
    let peer = matches!(fdtab::get(fd), Some(Kind::Sock(s))
        if s.connection() && s.shutdown.load(Ordering::Relaxed) & SEND_SHUTDOWN != 0);
    Some(crate::sys::tcp_shutdown::Shutdown {
        receive: state & SS_CANTRCVMORE != 0,
        send: state & SS_CANTSENDMORE != 0 || peer,
    })
}

/// Whether the connection of host socket `fd` failed, was reset or closed:
/// Darwin connects it no more.
pub(super) fn ended(fd: i32) -> bool {
    const SS_ISDISCONNECTED: i16 = 0x2000;
    socket_info(fd).is_some_and(|info| {
        i16::from_ne_bytes(info[SOI_STATE..SOI_STATE + 2].try_into().unwrap()) & SS_ISDISCONNECTED
            != 0
    })
}

/// Whether `fd` is a socket whose connect failed, which the host keeps shut.
pub(in crate::sys) fn connect_failed(fd: i32) -> bool {
    matches!(fdtab::get(fd), Some(Kind::Sock(s)) if s.connect_failed.load(Ordering::Relaxed))
}

/// `RCV_SHUTDOWN` in a word of [`unconnected`].
pub(in crate::sys) const RCV_SHUTDOWN: u32 = 1;
pub(super) const SEND_SHUTDOWN: u32 = 2;

/// The shutdowns of `s`, on host socket `fd`, if it is a
/// connection-oriented socket never connected, which `tcp_poll`,
/// `unix_poll` and `unix_dgram_poll` report as EPOLLOUT | EPOLLHUP
/// (`TCP_CLOSE`), and also EPOLLIN | EPOLLRDNORM | EPOLLRDHUP once shut
/// for receiving, and no host knote or poll as anything: neither
/// connected, connecting nor listening (its `soi_state` and
/// `soi_options`), nor shut either way on the host, as a closed connection
/// is; or a listener disconnected ([`super::listener`]), or a socket whose
/// connect failed. Linux's `sk_shutdown` (`RCV_SHUTDOWN`, `SEND_SHUTDOWN`) is in the low two bits, above them a count that changes with each `shutdown`.
pub(in crate::sys) fn unconnected(s: &Sock, fd: i32) -> Option<u32> {
    const SS_ISCONNECTED: i16 = 0x2;
    const SS_ISCONNECTING: i16 = 0x4;
    if !s.unconnected.load(Ordering::Relaxed) {
        return None;
    }
    let unconnected = s.connect_failed.load(Ordering::Relaxed)
        || socket_info(fd).is_some_and(|info| {
            let field = |at: usize| i16::from_ne_bytes(info[at..at + 2].try_into().unwrap());
            super::listener::ended(&info)
                || field(SOI_OPTIONS) & SO_ACCEPTCONN == 0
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
pub(in crate::sys) struct Kept {
    /// Linux event bits, the same for poll and epoll.
    pub events: u32,
    /// Never connected: the host's readiness is none of the socket's.
    pub unconnected: bool,
    /// The shutdowns they follow from ([`unconnected`]'s word), which an
    /// edge-triggered interest is reported once for.
    pub generation: u32,
}

/// [`Kept`] of `s` on host socket `fd`, if any: an unconnected socket's
/// readiness, the shutdowns recorded where Darwin's failed with ENOTCONN or
/// would have dropped queued data (`RCV_SHUTDOWN` readable, both hung up), and the error a recvmmsg kept
/// (EPOLLERR, for no wakeup: only a level-triggered interest reports it
/// alone, as `ep_send_events` keeps one on the ready list).
pub(in crate::sys) fn kept(s: &Sock, fd: i32) -> Option<Kept> {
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
    if generation & 3 == 3
        || generation & 3 != 0
            && s.ty != SockType::Dgram
            && shut_directions(fd).is_some_and(|shut| {
                (shut.receive || generation & RCV_SHUTDOWN != 0)
                    && (shut.send || generation & SEND_SHUTDOWN != 0)
            })
    {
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
    if level != 1 && sock(&input).is_some() {
        return -EOPNOTSUPP;
    }
    if let Some(s) = any_sock(&input) {
        let int = |v: i32| put_opt(&v.to_le_bytes(), val, len);
        if let Family::Inet(o) = &s.family
            && let Some(v) = super::multicast::getsockopt(fd, o, level, opt)
        {
            return int(v);
        }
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
                let mut n = o.device.get().unwrap_or_default();
                n.push(0);
                return put_opt(&n, val, len);
            }
            (1, L_SO_DOMAIN, Family::Netlink(_)) => {
                return int(crate::sys::netlink::L_AF_NETLINK as i32);
            }
            (1, L_SO_DOMAIN, Family::Packet(_)) => {
                return int(crate::sys::packet::L_AF_PACKET as i32);
            }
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
    if let Some((l, o)) = int_option(&input, level, opt) {
        let Some(v) = get_int(fd, l, o) else {
            return -(errno::last() as i64);
        };
        let v = match opt {
            L_SO_RCVBUF
                if level == 1
                    && v >= RECEIVE_ROOM
                    && any_sock(&input).is_some_and(|s| s.unix_datagram()) =>
            {
                v - RECEIVE_ROOM
            }
            _ => v,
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
            let kept =
                any_sock(&input).map_or(0, |s| match s.kept_error.swap(0, Ordering::Relaxed) {
                    0 if s.peer_reset(fd, true) => errno::ECONNRESET,
                    kept => kept,
                });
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
        // Fixed in `sk_getsockopt`, and not to be set.
        (1, L_SO_SNDLOWAT) => put_opt(&1i32.to_le_bytes(), val, len),
        // `ip_getsockopt` of another protocol's level.
        _ if level != 1
            && level != IPPROTO_IP
            && any_sock(&input).is_some_and(|s| {
                matches!(&s.family, Family::Inet(o)
                    if o.domain == L_AF_INET as u32 && level != o.protocol as u64)
            }) =>
        {
            -EOPNOTSUPP
        }
        _ => -ENOPROTOOPT,
    }
}
