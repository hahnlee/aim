//! Receiving: queued records, errors and the per-family receive paths.

use super::address::{DGRAM_MAGIC, FRAME, linux_addr_of_host, parse_header, put_addr};
use super::create::{Cred, peer_cred};
use super::query_options::{RCV_SHUTDOWN, queued};
use super::send::{advance, prefix};
use super::*;
use crate::sys::blocking;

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
            let mut meta = [0u8; crate::sys::netlink::META];
            let mut v = vec![libc::iovec {
                iov_base: meta.as_mut_ptr().cast(),
                iov_len: meta.len(),
            }];
            v.extend_from_slice(iov);
            recvmsg_host(fd, &mut v, &mut [], false, hflags).map(|(n, f, ..)| {
                let (name, [pid, uid, gid]) = crate::sys::netlink::parse_meta(&meta);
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
            crate::sys::packet::recv(p, fd, &mut buf, hflags, flags & L_MSG_TRUNC != 0).and_then(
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
    let mut ctrl = IncomingControl::buffer(parts::room(ctrl_cap));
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

pub(super) struct Received {
    /// Bytes delivered to the guest buffers (or the message length with
    /// MSG_TRUNC requested).
    pub(super) n: i64,
    pub(super) flags: i32,
    pub(super) ctrl: IncomingControl,
    pub(super) cred: Option<Cred>,
    pub(super) name: Option<Vec<u8>>,
}

pub(super) fn recvmsg_host(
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
    let r = loop {
        // SAFETY: a msghdr over live buffers.
        let r = unsafe { blocking::recvmsg(fd, &mut m, flags) };
        if r >= 0 {
            break r;
        }
        let error = errno::last();
        // Darwin's MSG_DONTWAIT also fails while another thread is inside a
        // receive on the socket, whatever is queued. Linux takes turns.
        if error != EAGAIN
            || flags & libc::MSG_DONTWAIT == 0
            || flags & libc::MSG_OOB != 0
            || get_int(fd, libc::SOL_SOCKET, libc::SO_NREAD).unwrap_or(0) <= 0
        {
            return Err(-(error as i64));
        }
    };
    if m.msg_flags & libc::MSG_CTRUNC != 0 || ctrl.is_empty() {
        // Kernel receive may have discarded queued carrier descriptors.
        crate::sys::close_effects::note_socket_close();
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
pub(in crate::sys) fn fionread(fd: i32) -> Option<Result<i32, i64>> {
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

/// The data of the first record queued.
fn record_length(fd: i32) -> Result<i32, i64> {
    get_int(fd, libc::SOL_SOCKET, libc::SO_NREAD).ok_or_else(|| -(errno::last() as i64))
}

/// The first queued datagram's payload: less the header of a framed one.
fn next_datagram(fd: i32) -> Result<i32, i64> {
    let n = record_length(fd)?;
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
/// The socket is `ended` once it is shut for receiving.
pub(super) fn recv_exact(
    fd: i32,
    mut iov: Vec<libc::iovec>,
    flags: i32,
    ended: impl Fn() -> bool,
) -> Result<usize, i64> {
    let mut got = 0;
    iov.retain(|v| v.iov_len > 0);
    let mut remaining = iov.as_mut_slice();
    while !remaining.is_empty() {
        let ended = ended();
        // Darwin's MSG_WAITALL waits despite MSG_DONTWAIT.
        let flags = flags
            | if ended {
                libc::MSG_DONTWAIT
            } else {
                libc::MSG_WAITALL
            };
        match recvmsg_host(fd, remaining, &mut [], false, flags) {
            Ok((0, ..)) => break,
            Err(e) if ended && e == -(EAGAIN as i64) => break,
            // Another peek would read the same again.
            Ok((n, ..)) if ended && flags & libc::MSG_PEEK != 0 => return Ok(n),
            Ok((n, ..)) => {
                got += n;
                remaining = advance(remaining, n);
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

/// [`recvmsg_host`] on a stream. Linux's MSG_WAITALL returns what is queued
/// once it may not wait, or no longer (`sock_rcvtimeo`, a signal), where
/// Darwin's waits despite MSG_DONTWAIT, and else fails and leaves it queued.
fn recvmsg_stream(
    fd: i32,
    iov: &mut [libc::iovec],
    ctrl: &mut [u8],
    name: bool,
    flags: i32,
) -> Result<HostRecv, i64> {
    let queued = flags & !libc::MSG_WAITALL | libc::MSG_DONTWAIT;
    if flags & libc::MSG_WAITALL == 0 || flags & libc::MSG_DONTWAIT != 0 {
        return recvmsg_host(fd, iov, ctrl, name, flags & !libc::MSG_WAITALL);
    }
    match recvmsg_host(fd, iov, ctrl, name, flags) {
        Err(error @ (-11 | -4)) => recvmsg_host(fd, iov, ctrl, name, queued).map_err(|_| error),
        r => r,
    }
}

pub(super) fn recv(
    input: &SocketInput,
    iov: &[libc::iovec],
    want_name: bool,
    ctrl_cap: usize,
    flags: u64,
) -> Result<Received, i64> {
    let socket = any_sock(input);
    // The error queue (`ip_recv_error`), which holds nothing: no error is
    // queued without IP_RECVERR (#2782). AF_UNIX and netlink have none and
    // ignore the flag.
    if flags & L_MSG_ERRQUEUE != 0
        && socket
            .as_ref()
            .is_some_and(|s| matches!(s.family, Family::Inet(_) | Family::Packet(_)))
    {
        return Err(-(EAGAIN as i64));
    }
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
        && (s.ty != SockType::Stream || queued(input.fd()) == 0)
        && let kept @ 1.. = s.kept_error.swap(0, Ordering::Relaxed)
    {
        return Err(-(kept as i64));
    }
    if socket
        .as_ref()
        .is_some_and(|s| s.ty == SockType::SeqPacket && s.peer_reset(input.fd(), true))
    {
        return Err(-(errno::ECONNRESET as i64));
    }
    let end = || Received {
        n: 0,
        flags: 0,
        ctrl: IncomingControl::default(),
        cred: None,
        name: None,
    };
    if let Some(s) = socket
        .as_ref()
        .filter(|s| s.connect_failed.load(Ordering::Relaxed))
    {
        return if received_shut(s) {
            Ok(end())
        } else {
            Err(-107) // ENOTCONN
        };
    }
    let datagram = socket.as_ref().filter(|s| s.ty == SockType::Dgram);
    let wait = socket
        .as_ref()
        .and_then(|s| super::shutdown_wait::Wait::receive(s));
    let shut = socket.as_ref().is_some_and(|s| received_shut(s));
    // A datagram socket shut for receiving is at end of file once its
    // queue is empty, where Darwin's receive waits; a non-blocking one
    // fails with EAGAIN as Darwin's does (`__skb_wait_for_more_packets`,
    // `__unix_dgram_recvmsg`).
    if shut
        && datagram.is_some()
        && flags & L_MSG_DONTWAIT == 0
        // SAFETY: F_GETFL on the pinned socket.
        && unsafe { libc::fcntl(input.fd(), libc::F_GETFL) } & libc::O_NONBLOCK == 0
        && queued(input.fd()) == 0
    {
        return Ok(end());
    }
    // A connection's receive then waits for no more than is queued.
    let flags = if shut && datagram.is_none() {
        flags | L_MSG_DONTWAIT
    } else {
        flags
    };
    // A stream's receive of no bytes waits for data too (`sock_rcvlowat` is
    // at least 1).
    let mut r = if iov_len(iov) == 0 && socket.as_ref().is_some_and(|s| s.stream()) {
        let mut byte = 0u8;
        let first = libc::iovec {
            iov_base: (&raw mut byte).cast(),
            iov_len: 1,
        };
        receive(input, &[first], false, 0, flags | L_MSG_PEEK)
            .and_then(|_| receive(input, iov, want_name, ctrl_cap, flags))
    } else {
        receive(input, iov, want_name, ctrl_cap, flags)
    };
    // An AF_UNIX datagram peer's close, which Darwin's receive returns as
    // its ECONNRESET socket error, is none: the receive goes on.
    if let (Err(-104), Some(s)) = (&r, socket.as_ref().filter(|s| s.unix_datagram())) {
        s.peer_gone.store(true, Ordering::Relaxed);
        // Taken, which a peeking receive does not.
        get_int(input.fd(), libc::SOL_SOCKET, libc::SO_ERROR);
        r = receive(input, iov, want_name, ctrl_cap, flags);
    }
    drop(wait);
    // Interrupted by a shutdown or an error, which the receive now finds.
    if matches!(r, Err(-4))
        && !shut
        && socket
            .as_ref()
            .is_some_and(|s| received_shut(s) || s.keeps_error())
        && crate::sys::thread::current().is_some_and(|th| !crate::sys::signal::interrupted(th))
    {
        return recv(input, iov, want_name, ctrl_cap, flags);
    }
    // A datagram the guest's buffer faults on is gone (`skb_free_datagram`),
    // where Darwin's receive leaves it queued.
    if let (Err(-14), Some(s)) = (&r, &socket)
        && flags & L_MSG_PEEK == 0
        && s.ty == SockType::Dgram
        && !matches!(&s.family, Family::Inet(o) if o.icmp4.load(Ordering::Relaxed)
            || o.link_udp.load(Ordering::Relaxed))
        && matches!(s.family, Family::Unix | Family::Inet(_))
    {
        // Darwin's recvmsg refuses an empty vector.
        let mut byte = 0u8;
        let rest = libc::iovec {
            iov_base: (&raw mut byte).cast(),
            iov_len: 1,
        };
        let _ = receive(input, &[rest], false, 0, L_MSG_DONTWAIT);
    }
    let r = match r {
        Err(-107) if shut && socket.as_ref().is_some_and(|s| s.tcp()) => Ok(end()),
        Err(error) if shut && datagram.is_none() && error == -(EAGAIN as i64) => Ok(end()),
        Err(-107)
            if socket
                .as_ref()
                .is_some_and(|s| s.ty == SockType::Stream && matches!(s.family, Family::Unix)) =>
        {
            Err(-(EINVAL as i64))
        }
        r => r,
    }?;
    if r.n == 0
        && iov_len(iov) != 0
        && socket
            .as_ref()
            .is_some_and(|s| s.ty == SockType::Stream && s.peer_reset(input.fd(), true))
    {
        return Err(-(errno::ECONNRESET as i64));
    }
    if flags & L_MSG_PEEK == 0
        && let Some(s) = socket
    {
        traffic::account(&s, input.fd(), false, r.n, r.name.as_deref());
    }
    Ok(r)
}

/// Whether `s` has a receive shutdown recorded where Darwin's failed or
/// would have dropped what is queued, which a connection is still read
/// before its end ([`kept`]): `tcp_recvmsg` then reads end of file before it fails an
/// unconnected socket with ENOTCONN, as a datagram socket's receive does
/// once its queue is empty. An AF_UNIX stream socket not connected fails
/// with EINVAL first (`unix_stream_read_generic`), whose Darwin
/// ENOTCONN the receive translates.
pub(super) fn received_shut(s: &SocketState) -> bool {
    s.shutdown.load(Ordering::Relaxed) & RCV_SHUTDOWN != 0
}

/// `sock_error` of datagram socket `s` on host `fd`, which
/// `__skb_try_recv_datagram` returns, taking it, before any queued
/// datagram, where Darwin's receive returns the datagrams first: the error
/// a recvmmsg kept, else the host socket's.
pub(super) fn take_error(s: &Sock, fd: i32) -> Result<(), i64> {
    let kept = s.kept_error.swap(0, Ordering::Relaxed);
    if kept != 0 {
        return Err(-(kept as i64));
    }
    match get_int(fd, libc::SOL_SOCKET, libc::SO_ERROR).unwrap_or(0) {
        0 => Ok(()),
        error => Err(-(errno::from_darwin(error) as i64)),
    }
}

pub(super) fn receive(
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
    let mut hctrl = IncomingControl::buffer(parts::room(ctrl_cap));
    let hflags = host_recv_flags(flags);
    let cap = iov_len(iov);
    // MSG_TRUNC asks for the length of the datagram, which Darwin gives of the
    // first one queued.
    let first_queued = |length: fn(i32) -> Result<i32, i64>| -> Result<i64, i64> {
        let mut byte = 0u8;
        let mut none = [libc::iovec {
            iov_base: (&raw mut byte).cast(),
            iov_len: 1,
        }];
        recvmsg_host(fd, &mut none, &mut [], false, hflags | libc::MSG_PEEK)?;
        Ok(length(fd)? as i64)
    };
    let Some(s) = s else {
        let whole = if flags & L_MSG_TRUNC != 0 && any_sock(&input).is_some_and(|s| s.datagram()) {
            Some(first_queued(record_length)?)
        } else {
            None
        };
        let mut v = iov.to_vec();
        let (n, f, cl, name) = recvmsg_stream(fd, &mut v, &mut hctrl, want_name, hflags)?;
        hctrl.truncate(cl);
        return Ok(Received {
            n: whole.unwrap_or(n as i64),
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
            let (n, f, cl, name) = recvmsg_stream(fd, &mut v, &mut hctrl, want_name, hflags)?;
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
            let whole = if flags & L_MSG_TRUNC != 0 {
                Some(first_queued(next_datagram)?)
            } else {
                None
            };
            let (n, f, cl, name) = recvmsg_host(fd, &mut v, &mut hctrl, want_name, hflags)?;
            hctrl.truncate(cl);
            let (magic, c) = parse_header(&hdr);
            if n >= FRAME && magic == DGRAM_MAGIC {
                return Ok(Received {
                    n: whole.unwrap_or((n - FRAME) as i64),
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
                data.extend_from_slice(&user_try!(crate::sys::user_memory::read_exact(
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
                n: whole.unwrap_or(w as i64),
                flags: f | if data.len() > cap { libc::MSG_TRUNC } else { 0 },
                ctrl: hctrl,
                cred: if passcred { peer_cred(fd) } else { None },
                name,
            })
        }
        SockType::SeqPacket => {
            let _g = s.recv.lock().unwrap();
            let ended = || received_shut(&s);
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
                    got = recv_exact(fd, vec![v[0]], libc::MSG_PEEK, ended)?;
                } else {
                    let rest = libc::iovec {
                        iov_base: hdr[got..].as_mut_ptr().cast(),
                        iov_len: FRAME - got,
                    };
                    got += recv_exact(fd, vec![rest], 0, ended)?;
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
                    ended,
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
                recv_exact(fd, prefix(iov, copy), 0, ended)?;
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
                        ended,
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
                name: s.peer.get(),
            })
        }
    }
}

// ---- syscalls ---------------------------------------------------------------

pub fn sendto(mut a: [u64; 6]) -> i64 {
    a[1] = crate::sys::user_memory::user_addr(a[1]);
    crate::sys::close_effects::run(|| {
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

pub fn recvfrom(mut a: [u64; 6]) -> i64 {
    a[1] = crate::sys::user_memory::user_addr(a[1]);
    crate::sys::close_effects::run(|| {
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
                if addr != 0 {
                    let name = r.name.as_deref().unwrap_or_default();
                    user_try!(put_addr(name, addr, addrlen));
                }
                r.n
            }
            Err(e) => e,
        }
    })
}
