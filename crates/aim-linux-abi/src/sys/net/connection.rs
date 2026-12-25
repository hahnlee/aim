//! Binding, connecting, accepting, names and shutdown.

use super::address::{
    abstract_dir, escape, family_mismatch, linux_addr_of_host, put_addr, record_bound, target_of,
};
use super::create::{new_host_socket, setup_unix};
use super::peer;
use super::query_options::{RCV_SHUTDOWN, SEND_SHUTDOWN, queued};
use super::send::had_peer;
use super::*;
use crate::sys::blocking;

/// `net.ipv4.ip_unprivileged_port_start`: the kernel's default.
const UNPRIVILEGED_PORT_START: u16 = 1024;

const CAP_NET_BIND_SERVICE: u32 = 10;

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
        let address = user_try!(crate::sys::user_memory::read_exact(a[1], length as usize));
        // `inet_port_requires_bind_service`; Darwin gives any user a port of
        // its wildcard address.
        let port = u16::from_be_bytes([address[2], address[3]]);
        if (1..UNPRIVILEGED_PORT_START).contains(&port)
            && !crate::sys::cred::capable(CAP_NET_BIND_SERVICE)
        {
            return -(errno::EACCES as i64);
        }
        // Fork saves socket state under descriptor lifecycle admission. BPF
        // can take that admission to open a program, so retain only a copy.
        let groups = o.bpf_groups.lock().unwrap().clone();
        if let Err(error) = crate::sys::bpf::socket_bind(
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
                return match crate::sys::netlink::parse_sockaddr(a[1], a[2] as u32) {
                    Ok((portid, groups)) => crate::sys::netlink::bind(n, portid, groups),
                    Err(e) => e,
                };
            }
            Family::Packet(p) => {
                return match crate::sys::packet::parse_sockaddr(a[1], a[2] as u32) {
                    Ok((proto, ifindex)) => crate::sys::packet::bind(p, proto, ifindex),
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
        return autobind(&input);
    }
    if let Some(r) = bind_on_link(&input, &name) {
        return r;
    }
    bind_to(&input, &t, &name)
}

/// `unix_autobind`: gives an AF_UNIX socket without a name an abstract one
/// of five hexadecimal digits.
fn autobind(input: &SocketInput) -> i64 {
    const NAMES: u32 = 1 << 20;
    match host_name(input.fd(), false) {
        Ok(Some(name)) if name.len() > 2 => return 0,
        Ok(_) => {}
        Err(error) => return -(error as i64),
    }
    // SAFETY: no arguments.
    let first = unsafe { libc::arc4random() };
    for i in 0..NAMES {
        let digits = format!("{:05x}", first.wrapping_add(i) % NAMES);
        let mut name = L_AF_UNIX.to_le_bytes().to_vec();
        name.push(0);
        name.extend_from_slice(digits.as_bytes());
        let target = Target::UnixAt {
            dir: abstract_dir(),
            name: escape(digits.as_bytes()),
        };
        let r = bind_to(input, &target, &name);
        if r != -(errno::from_darwin(libc::EADDRINUSE) as i64) {
            return r;
        }
    }
    -(errno::ENOSPC as i64)
}

/// The name a connect or a datagram send first gives an AF_UNIX socket with
/// SO_PASSCRED (`unix_may_passcred`), for the receiver to answer to.
pub(super) fn autobind_passcred(input: &SocketInput) -> i64 {
    match any_sock(input) {
        Some(s)
            if matches!(s.family, Family::Unix)
                && s.passcred.load(Ordering::Relaxed)
                && s.local.get().is_none() =>
        {
            autobind(input)
        }
        _ => 0,
    }
}

/// The answer of AF_UNIX address `t` to a datagram socket, which tells what is
/// there without queueing a connection: a live stream socket answers
/// EPROTOTYPE, a live datagram socket accepts, and a file with no socket
/// refuses.
fn probe(t: &Target) -> i64 {
    let probe = new_host_socket(libc::AF_UNIX, libc::SOCK_DGRAM).unwrap_or(-1);
    let r = with_target(t, |sa, len| {
        errno::check(unsafe { libc::connect(probe, sa, len) } as i64)
    });
    // SAFETY: our probe socket.
    unsafe { libc::close(probe) };
    r
}

/// `unix_stream_connect` to `t`, which refused `connect` (ECONNREFUSED): if
/// its queue is full, a blocking socket waits until it takes the connection,
/// else EAGAIN. Nothing tells of the accept that makes room.
fn connect_when_room(
    fd: i32,
    t: &Target,
    deadline: Deadline,
    mut connect: impl FnMut() -> i64,
) -> i64 {
    const REFUSED: i64 = -(errno::ECONNREFUSED as i64);
    let there = || probe(t) == -(errno::from_darwin(libc::EPROTOTYPE) as i64);
    if !there() || !peer::full(t) {
        return REFUSED;
    }
    if nonblocking(fd) {
        return -(EAGAIN as i64);
    }
    let mut wait = std::time::Duration::from_millis(1);
    loop {
        match deadline.sleep(wait) {
            Ok(true) => {}
            Ok(false) => return -(EAGAIN as i64),
            Err(error) => return -(error as i64),
        }
        let r = connect();
        // Its name still has a listener: the same, or one that has room soon.
        if r != REFUSED || !there() {
            return r;
        }
        wait = (wait * 2).min(std::time::Duration::from_millis(8));
    }
}

/// Binds the socket to `t`, whose guest name is `name`.
fn bind_to(input: &SocketInput, t: &Target, name: &[u8]) -> i64 {
    let fd = input.fd();
    let bind_once = || {
        with_target(t, |sa, len| {
            errno::check(unsafe { libc::bind(fd, sa, len) } as i64)
        })
    };
    let mut r = bind_once();
    if r == -98
        && is_abstract(name)
        && let Target::UnixAt { dir, name } = t
    {
        // A stale file of an abstract socket that was never unbound.
        if probe(t) == -111 {
            let _ = std::fs::remove_file(dir.join(std::ffi::OsStr::from_bytes(name)));
            r = bind_once();
        }
    }
    if r == 0
        && let Err(error) = record_bound(name)
    {
        return -(error as i64);
    }
    if r == 0
        && let Some(s) = sock(input)
    {
        s.local.set(Some(name));
        s.file.set(peer::file(t).as_ref().map(<[u8; 16]>::as_slice));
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
                    return crate::sys::netlink::connect(n, None);
                }
                return match crate::sys::netlink::parse_sockaddr(a[1], a[2] as u32) {
                    Ok(dst) => crate::sys::netlink::connect(n, Some(dst)),
                    Err(e) => e,
                };
            }
            Family::Packet(_) => return -EOPNOTSUPP,
            Family::Unix | Family::Inet(_) => {}
        }
    }
    if a[1] != 0 && (2..=128).contains(&a[2]) {
        let name = user_try!(crate::sys::user_memory::read_exact(a[1], a[2] as usize));
        let name = name.as_slice();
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
                let connected = had_peer(&s, fd).then(|| peer::address(fd));
                // SAFETY: a sockaddr of ours, of its length.
                unsafe { libc::connect(fd, &unspec, 2) };
                s.peer_gone.store(false, Ordering::Relaxed);
                s.peer.set(None);
                if let Some(old) = connected {
                    peer::disconnected(&input, old);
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
    let r = autobind_passcred(&input);
    if r < 0 {
        return r;
    }
    let unix_dgram = any_sock(&input).filter(|s| s.unix_datagram());
    let old_peer = unix_dgram
        .as_ref()
        .map(|s| (had_peer(s, fd), peer::address(fd)));
    // `unix_stream_connect` to a listener shut for receiving.
    if let Some(s) = any_sock(&input).filter(|s| s.connection())
        && peer::refuses(&s, fd, Some(&t))
    {
        return -(errno::ECONNREFUSED as i64);
    }
    let zero_port = datagram_to_port_zero(fd, &mut t);
    super::multicast::scope(fd, &mut t);
    let deadline = Deadline::of(fd, libc::SO_SNDTIMEO);
    let timed = deadline.timed() && !nonblocking(fd) && any_sock(&input).is_some_and(|s| s.tcp());
    let once = || {
        with_target(&t, |sa, len| {
            if timed {
                return connect_by(deadline, fd, sa, len);
            }
            errno::check(unsafe { blocking::connect(fd, sa, len) } as i64)
        })
    };
    let mut r = once();
    if r == -(errno::ECONNREFUSED as i64) && any_sock(&input).is_some_and(|s| s.connection()) {
        r = connect_when_room(fd, &t, deadline, once);
    }
    if let Some(s) = any_sock(&input)
        && let Family::Inet(o) = &s.family
        && matches!(s.ty, SockType::Stream)
    {
        r = reconnect(fd, &s, r, deadline);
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
            && (old == 0 || peer::address(fd) != old)
        {
            peer::disconnected(&input, old);
        }
    }
    if r == -(libc::ENOENT as i64) && is_abstract(&name) {
        // An abstract name nobody bound: refused, not missing.
        r = -111;
    }
    if (r == 0 || r == -115)
        && let Some(s) = sock(&input)
    {
        s.peer.set(Some(&name));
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
/// once established or with its error, and a blocking socket waits for it. A blocking
/// connect interrupted by a signal is such a repeat when it restarts, as
/// is libcore's retry of it after EINTR.
/// `tcp_connect_init`: the MSS the user set clamps the connection's.
pub(super) fn clamp_mss(fd: i32, o: &InetOpts) {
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

fn reconnect(fd: i32, s: &Sock, r: i64, deadline: Deadline) -> i64 {
    const EINTR: i64 = errno::EINTR as i64;
    const EINPROGRESS: i64 = errno::from_darwin(libc::EINPROGRESS) as i64;
    const EALREADY: i64 = errno::from_darwin(libc::EALREADY) as i64;
    const EISCONN: i64 = errno::from_darwin(libc::EISCONN) as i64;
    const ECONNABORTED: i64 = errno::ECONNABORTED as i64;
    let connecting = s.connecting.load(Ordering::Relaxed);
    let r = match -r {
        EALREADY if connecting && !nonblocking(fd) => connected(fd, deadline).unwrap_or(r),
        EISCONN if connecting && !super::query_options::ended(fd) => 0,
        // `sock_error`: the connection failed since, or was reset.
        EISCONN if connecting => match get_int(fd, libc::SOL_SOCKET, libc::SO_ERROR) {
            Some(error @ 1..) => -(errno::from_darwin(error) as i64),
            _ => -ECONNABORTED,
        },
        // Darwin's socket never connects again (#3609).
        EISCONN if s.connect_failed.load(Ordering::Relaxed) => return -ECONNABORTED,
        _ => r,
    };
    s.connecting.store(
        matches!(-r, EINTR | EINPROGRESS | EALREADY),
        Ordering::Relaxed,
    );
    if !matches!(-r, 0 | EINTR | EINPROGRESS | EALREADY | EISCONN)
        && super::query_options::ended(fd)
    {
        s.connect_failed.store(true, Ordering::Relaxed);
        super::listener::closed(s);
        super::shutdown_wait::changed(s);
    }
    r
}

/// Whether the host descriptor is in non-blocking mode.
pub(super) fn nonblocking(fd: i32) -> bool {
    // SAFETY: F_GETFL on a descriptor the caller holds.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    flags & libc::O_NONBLOCK != 0
}

/// A connect of TCP socket `fd` until `deadline`, after which it goes on
/// (EINPROGRESS). Darwin's waits without end unless the socket is
/// non-blocking, which it is made for the call.
fn connect_by(deadline: Deadline, fd: i32, sa: *const libc::sockaddr, len: libc::socklen_t) -> i64 {
    // SAFETY: flags of a descriptor the caller holds, and its address.
    let r = unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
        let r = errno::check(libc::connect(fd, sa, len) as i64);
        libc::fcntl(fd, libc::F_SETFL, flags);
        r
    };
    if r != -(errno::from_darwin(libc::EINPROGRESS) as i64) {
        return r;
    }
    connected(fd, deadline).unwrap_or(r)
}

/// `inet_wait_for_connect` on a blocking socket, then the connection's
/// result (SO_ERROR); EINTR when a signal interrupts the wait, as the
/// connect is then restarted or retried. None after `deadline`.
fn connected(fd: i32, deadline: Deadline) -> Option<i64> {
    match deadline.wait(fd, libc::POLLOUT) {
        Ok(true) => {}
        Ok(false) => return None,
        Err(error) => return Some(-(error as i64)),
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
    Some(if r < 0 {
        -(errno::last() as i64)
    } else if e != 0 {
        -(errno::from_darwin(e) as i64)
    } else {
        0
    })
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
        if let Err(error) = link_udp::update(fd, link_udp::Change::Peer(None)) {
            return Some(-(error as i64));
        }
        o.router.store(false, Ordering::Relaxed);
        s.peer.set(None);
        return Some(0);
    }
    let server = name.len() >= 8
        && u16::from_le_bytes([name[0], name[1]]) == L_AF_INET
        && u16::from_be_bytes([name[2], name[3]]) == crate::sys::dhcp::SERVER_PORT;
    let routed = server && on_link(fd, o);
    if !routed {
        o.router.store(false, Ordering::Relaxed);
        return None;
    }
    if o.link_udp.load(Ordering::Relaxed) {
        let addr = name[4..8].try_into().unwrap();
        let port = u16::from_be_bytes([name[2], name[3]]);
        if let Err(error) = link_udp::update(fd, link_udp::Change::Peer(Some((addr, port)))) {
            return Some(-(error as i64));
        }
    }
    o.router.store(true, Ordering::Relaxed);
    s.peer.set(Some(name));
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
        && u16::from_be_bytes([name[2], name[3]]) == crate::sys::dhcp::CLIENT_PORT;
    if !client || !on_link(fd, o) {
        return None;
    }
    if s.local.get().is_some() || host_inet_name(fd, false).is_some_and(|(port, _)| port != 0) {
        return Some(-(EINVAL as i64));
    }
    let addr: [u8; 4] = name[4..8].try_into().unwrap();
    if addr != [0; 4]
        && !crate::sys::netif::links().iter().any(|l| {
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
    s.local.set(Some(&name[..name.len().min(16)]));
    Some(0)
}

/// Whether `fd` is a datagram socket bound to a device other than the
/// loopback, whose DHCP messages go to the virtual router.
pub(super) fn on_link(fd: i32, o: &InetOpts) -> bool {
    let device = o.device_name();
    !device.is_empty()
        && !o.icmp4.load(Ordering::Relaxed)
        && get_int(fd, libc::SOL_SOCKET, libc::SO_TYPE) == Some(libc::SOCK_DGRAM)
        && crate::sys::netif::by_name(&device).is_some_and(|l| !l.loopback())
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
    // Linux's queue takes one more than the backlog, a negative one its limit.
    let backlog = match any_sock(&input) {
        Some(s) if s.connection() && a[1] as i32 >= 0 => (a[1] as i32).saturating_add(1),
        _ => a[1] as i32,
    };
    // SAFETY: plain listen.
    let result = errno::check(unsafe { libc::listen(input.fd(), backlog) } as i64);
    if result == 0 {
        if let Some(s) = any_sock(&input) {
            s.listening.store(true, Ordering::Relaxed);
        }
    }
    result
}

/// Runs `accept` once a connection is queued on listener `s`, host socket
/// `fd`, or fails with EAGAIN after `deadline`.
fn accept_by(
    deadline: Deadline,
    s: &Sock,
    fd: i32,
    mut accept: impl FnMut() -> Result<i32, errno::Errno>,
) -> Result<i32, errno::Errno> {
    while deadline.poll(fd, libc::POLLIN)? {
        let _accepting = s.accepting.lock().expect("lock of a socket's state");
        let mut queued = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: one pollfd, no wait.
        if unsafe { libc::poll(&mut queued, 1, 0) } != 0 {
            return accept();
        }
    }
    Err(EAGAIN)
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
    let mut input = input;
    let unix = sock(&input);
    let deadline = Deadline::of(fd, libc::SO_RCVTIMEO);
    let timed = any_sock(&input).filter(|_| deadline.timed() && !nonblocking(fd));
    let nfd = loop {
        let wait = unix
            .as_deref()
            .and_then(super::shutdown_wait::Wait::receive);
        // An AF_UNIX listener shut for receiving still gives the
        // connections queued (`unix_accept`).
        if unix.as_deref().is_some_and(|s| received_shut(s)) {
            let mut queued = libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: one pollfd, no wait; F_GETFL on the pinned socket.
            let (n, status) = unsafe {
                (
                    libc::poll(&mut queued, 1, 0),
                    libc::fcntl(fd, libc::F_GETFL),
                )
            };
            if n == 0 {
                return -(if status & libc::O_NONBLOCK != 0 {
                    EAGAIN
                } else {
                    EINVAL
                } as i64);
            }
        }
        let peer = crate::sys::thread::current().filter(|_| crate::sys::fork::native::enabled());
        if let Some(th) = peer {
            th.fork_wait.start_poll();
        }
        let mut accept = || {
            // SAFETY: accept into local storage.
            let nfd = unsafe {
                blocking::accept(
                    fd,
                    (&mut sa as *mut libc::sockaddr_storage).cast(),
                    &mut len,
                )
            };
            if nfd < 0 { Err(errno::last()) } else { Ok(nfd) }
        };
        let mut accepted = match &timed {
            Some(s) => accept_by(deadline, s, fd, accept),
            None => accept(),
        };
        drop(wait);
        // Darwin's answers for a listener that was disconnected.
        if matches!(accepted, Err(errno::ECONNABORTED | EAGAIN))
            && unix.is_none()
            && super::listener::disconnected(fd)
        {
            accepted = Err(EINVAL);
        }
        if let Some(th) = peer
            && th.fork_wait.end_poll()
        {
            if accepted == Err(errno::EINTR) {
                input = th.fork_wait.hold_resources(th, input);
                if !crate::sys::signal::interrupted(th) {
                    len = std::mem::size_of_val(&sa) as u32;
                    continue;
                }
            } else {
                // A new socket must be published before a child can inherit it.
                th.fork_wait.cancel_poll();
            }
        }
        let err = match accepted {
            Ok(nfd) => break nfd,
            Err(err) => err,
        };
        if err == errno::EINTR
            && unix.as_deref().is_some_and(|s| received_shut(s))
            && crate::sys::thread::current().is_some_and(|th| !crate::sys::signal::interrupted(th))
        {
            continue;
        }
        if err == errno::EINTR && timed.is_some() && !deadline.interrupted() {
            continue;
        }
        return -(err as i64);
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
        setup_unix(nfd, l.ty);
        let s = Sock::new(nfd, l.ty);
        s.local.set(l.local.get().as_deref());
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
    crate::sys::shared_files::opened(nfd as i64)
}

fn name_of(input: &SocketInput, peer: bool, out: u64, outlen: u64) -> i64 {
    let fd = input.fd();
    if let Some(s) = any_sock(&input) {
        let name = match &s.family {
            Family::Netlink(n) if peer => match crate::sys::netlink::peer_name(n) {
                Ok(name) => Some(name),
                Err(e) => return -(e as i64),
            },
            Family::Netlink(n) => Some(n.local_name()),
            Family::Packet(_) if peer => return -107, // ENOTCONN
            Family::Packet(p) => Some(p.local_name()),
            Family::Inet(o) if peer && o.router.load(Ordering::Relaxed) => s.peer.get(),
            // Bound on a virtual link (`bind_on_link`).
            Family::Inet(_) if !peer && s.local.get().is_some() => s.local.get(),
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
        if let Some(n) = known.get() {
            // A peer name is only valid while connected.
            if !peer || get_int(fd, 0, libc::LOCAL_PEERPID).is_some() {
                user_try!(put_addr(&n, out, outlen));
                return 0;
            }
        }
    }
    match host_name(fd, peer) {
        Ok(Some(a)) => {
            user_try!(put_addr(&a, out, outlen));
            0
        }
        Ok(None) => -(EOPNOTSUPP),
        // Darwin's of a socket whose connect failed; Linux's is unconnected.
        Err(EINVAL) if peer => -107, // ENOTCONN
        Err(error) => -(error as i64),
    }
}

/// The Linux sockaddr of what Darwin knows as the socket's name.
fn host_name(fd: i32, peer: bool) -> Result<Option<Vec<u8>>, errno::Errno> {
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
        return Err(errno::last());
    }
    Ok(linux_addr_of_host(&sa, len))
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
    if let Some(s) = any_sock(&input).filter(|s| s.tcp() && s.listening.load(Ordering::Relaxed)) {
        // `inet_shutdown` of a `TCP_LISTEN` socket: a send shutdown alone
        // does nothing.
        if a[1] == libc::SHUT_WR as u64 {
            return 0;
        }
        let r = super::listener::disconnect(&s, input.fd());
        if r == 0 {
            super::shutdown_wait::changed(&s);
        }
        return r;
    }
    let how = a[1] as u32 + 1;
    let changed = any_sock(&input)
        .filter(|s| s.connection())
        .and_then(|s| peer::receive_shutdown(&s, input.fd(), how));
    // Darwin's receive shutdown drops what is queued, which Linux's leaves to
    // be read: it is recorded instead, and so is what follows it.
    let recorded = any_sock(&input).filter(|s| {
        (s.connection() || s.tcp())
            && (received_shut(s) || how & RCV_SHUTDOWN != 0 && queued(input.fd()) != 0)
    });
    let r = if recorded.is_some() && how & SEND_SHUTDOWN == 0 {
        0
    } else {
        let how = if recorded.is_some() {
            libc::SHUT_WR
        } else {
            a[1] as i32 // SHUT_RD/WR/RDWR agree.
        };
        // SAFETY: of the pinned socket.
        errno::check(unsafe { libc::shutdown(input.fd(), how) } as i64)
    };
    if let Some(s) = recorded.filter(|_| r == 0) {
        peer::record(&s, how);
        super::shutdown_wait::changed(&s);
    }
    if let Some(peer) = changed {
        peer.wake();
    }
    // Darwin's fails with ENOTCONN where Linux records the shutdown and
    // wakes the waiters: `unix_shutdown` in any state, and succeeds;
    // `inet_shutdown` of a `TCP_CLOSE` socket, an unconnected TCP or
    // datagram one, and fails.
    if r == -107
        && let Some(s) = any_sock(&input)
        && let unix = matches!(s.family, Family::Unix)
        && (unix || s.datagram() || unconnected(&s, input.fd()).is_some())
    {
        peer::record(&s, how);
        if how & RCV_SHUTDOWN != 0 {
            peer::refuse(&s);
        }
        super::shutdown_wait::changed(&s);
        if unix {
            return 0;
        }
    }
    r
}
