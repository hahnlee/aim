//! Socket option numbers and `setsockopt`.

use super::*;

// ---- options -----------------------------------------------------------------

const L_SO_DEBUG: u64 = 1;

const L_SO_REUSEADDR: u64 = 2;

pub(super) const L_SO_TYPE: u64 = 3;

pub(super) const L_SO_ERROR: u64 = 4;

const L_SO_DONTROUTE: u64 = 5;

const L_SO_BROADCAST: u64 = 6;

const L_SO_SNDBUF: u64 = 7;

pub(super) const L_SO_RCVBUF: u64 = 8;

pub(super) const L_SO_KEEPALIVE: u64 = 9;

const L_SO_OOBINLINE: u64 = 10;

pub(super) const L_SO_PRIORITY: u64 = 12;

pub(super) const L_SO_BINDTODEVICE: u64 = 25;

const L_SO_ATTACH_FILTER: u64 = 26;

const L_SO_DETACH_FILTER: u64 = 27;

pub(super) const L_SO_MARK: u64 = 36;

pub(super) const L_SO_LINGER: u64 = 13;

const L_SO_REUSEPORT: u64 = 15;

pub(super) const L_SO_PASSCRED: u64 = 16;

pub(super) const L_SO_PEERCRED: u64 = 17;

const L_SO_RCVLOWAT: u64 = 18;

pub(super) const L_SO_SNDLOWAT: u64 = 19;

pub(super) const L_SO_RCVTIMEO: u64 = 20;

pub(super) const L_SO_SNDTIMEO: u64 = 21;

pub(super) const L_SO_ACCEPTCONN: u64 = 30;

const L_SO_SNDBUFFORCE: u64 = 32;

const L_SO_RCVBUFFORCE: u64 = 33;

pub(super) const L_SO_PROTOCOL: u64 = 38;

pub(super) const L_SO_DOMAIN: u64 = 39;

pub(super) const L_SO_RCVTIMEO_NEW: u64 = 66;

pub(super) const L_SO_SNDTIMEO_NEW: u64 = 67;

pub(super) const L_SO_TIMESTAMP_OLD: u64 = 29;

pub(super) const L_SO_TIMESTAMPNS_OLD: u64 = 35;

pub(super) const L_SO_TIMESTAMP_NEW: u64 = 63;

pub(super) const L_SO_TIMESTAMPNS_NEW: u64 = 64;

/// `Sock::stamp`: SOCK_RCVTSTAMP, SOCK_RCVTSTAMPNS, SOCK_TSTAMP_NEW.
pub(super) const STAMP: u8 = 1;

pub(super) const STAMP_NS: u8 = 2;

pub(super) const STAMP_NEW: u8 = 4;

pub(super) const IPPROTO_IP: u64 = 0;

pub(super) const L_IP_TOS: i32 = 1;

pub(super) const L_IP_TTL: i32 = 2;

/// Darwin's IP_RECVRETOPTS, Linux's IP_RETOPTS (7): a flag asking for the
/// options of a reply to each datagram received. (Darwin's IP_RETOPTS is
/// Linux's IP_OPTIONS.)
const IP_RECVRETOPTS: i32 = 6;

pub(super) const L_IP_MULTICAST_ALL: u64 = 49;

pub(super) const IPPROTO_ICMP: u64 = 1;

pub(super) const IPPROTO_TCP: u64 = 6;

pub(super) const L_TCP_MAXSEG: u64 = 2;

pub(super) const L_TCP_USER_TIMEOUT: u64 = 18;

/// TCP_MIN_MSS, MAX_TCP_WINDOW and TCP_MSS_DEFAULT.
const TCP_MIN_MSS: i32 = 88;

const MAX_TCP_WINDOW: i32 = 32767;

pub(super) const TCP_MSS_DEFAULT: i32 = 536;

/// Darwin's TCP_RXT_CONNDROPTIME: seconds of unacknowledged retransmission
/// before the connection drops.
pub(super) const TCP_RXT_CONNDROPTIME: i32 = 0x80;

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
/// holds, and reports, that limit. An AF_UNIX datagram socket's receive
/// buffer holds [`RECEIVE_ROOM`] more, which getsockopt takes off.
fn set_buffer(fd: i32, unix_datagram: bool, opt: u64, v: i32) -> i64 {
    let force = matches!(opt, L_SO_SNDBUFFORCE | L_SO_RCVBUFFORCE);
    if force && !crate::sys::cred::capable(CAP_NET_ADMIN) {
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
    let size = if unix_datagram && !send {
        size.saturating_add(RECEIVE_ROOM)
    } else {
        size
    };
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

/// Darwin (level, option) of a plain int option. An IPv6 socket takes
/// IPv4's too, for the IPv4 it sends; Darwin's takes only its own, which
/// apply to both.
pub(super) fn int_option(input: &SocketInput, level: u64, opt: u64) -> Option<(i32, i32)> {
    let v6 = || {
        any_sock(input)
            .is_some_and(|s| matches!(&s.family, Family::Inet(o) if o.domain == L_AF_INET6 as u32))
    };
    Some(match (level, opt) {
        (IPPROTO_IP, 1) if v6() => (libc::IPPROTO_IPV6, libc::IPV6_TCLASS),
        (IPPROTO_IP, 2) if v6() => (libc::IPPROTO_IPV6, libc::IPV6_UNICAST_HOPS),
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
        (IPPROTO_IPV6, 67) => (libc::IPPROTO_IPV6, libc::IPV6_TCLASS),
        _ => return None,
    })
}

pub(super) fn put_opt(v: &[u8], out: u64, outlen: u64) -> i64 {
    // SAFETY: guest option buffer and socklen_t.
    {
        let Ok(cap) = usize::try_from(user_read!(outlen, i32)) else {
            return -(EINVAL as i64);
        };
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
    // An AF_UNIX socket has options of SOL_SOCKET only.
    if level != 1 && sock(&input).is_some() {
        return -EOPNOTSUPP;
    }
    let int = || {
        if len < 4 {
            None
        } else {
            // SAFETY: guest int option value.
            Some(unsafe { crate::sys::user_memory::read_value::<i32>(val) })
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
        let s = any_sock(&input);
        let unix_datagram = s.as_ref().is_some_and(|s| s.unix_datagram());
        let Some(s) = s.filter(|_| matches!(opt, L_SO_SNDBUF | L_SO_SNDBUFFORCE)) else {
            return set_buffer(fd, unix_datagram, opt, v);
        };
        // Unknown while it changes; Darwin refuses a closed connection's.
        let old = s.send_space.swap(0, Ordering::Relaxed);
        let r = set_buffer(fd, unix_datagram, opt, v);
        if r == 0 {
            s.note_send_space(fd);
            if s.framed() {
                send_whole(fd, s.send_space.load(Ordering::Relaxed) as i32);
            }
        } else {
            s.send_space.store(old, Ordering::Relaxed);
        }
        return r;
    }
    if let Some(s) = any_sock(&input)
        && let Some(r) = super::multicast::setsockopt(fd, &s, level, opt, val, len)
    {
        return r;
    }
    if let Some((l, o)) = int_option(&input, level, opt) {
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
        if result == 0
            && level == 1
            && matches!(opt, L_SO_REUSEADDR | L_SO_REUSEPORT)
            && let Some(s) = any_sock(&input)
            && let Family::Inet(o) = &s.family
        {
            let change = match opt {
                L_SO_REUSEPORT => link_udp::Change::Reuseport(v != 0),
                _ => link_udp::Change::Reuseaddr(v != 0),
            };
            if o.link_udp.load(Ordering::Relaxed)
                && let Err(error) = link_udp::update(fd, change)
            {
                return -(error as i64);
            }
            if opt == L_SO_REUSEPORT {
                o.reuseport.store(v != 0, Ordering::Relaxed);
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
            Some(unsafe { crate::sys::user_memory::read_value::<u32>(val) })
        } else {
            None
        }
    };
    Some(match (level, opt, s.as_deref().map(|s| &s.family)) {
        (crate::sys::netlink::SOL_NETLINK, _, Some(Family::Netlink(n))) => match int() {
            Some(v) => crate::sys::netlink::setsockopt(n, opt, user_try!(v)),
            None => -(EINVAL as i64),
        },
        (1, L_SO_ATTACH_FILTER, Some(Family::Packet(p))) => {
            crate::sys::packet::attach_filter(p, val, len)
        }
        (1, L_SO_DETACH_FILTER, Some(Family::Packet(p))) => crate::sys::packet::detach_filter(p),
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
        if !crate::sys::cred::capable(12) {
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
    let index = match crate::sys::netif::host_index_of(&name) {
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
    o.device.set(bound.then_some(name.as_bytes()));
    // The device stays bound when the Mac's interface behind it changes:
    // this process follows the Mac's network to bind the new one
    // (`rebind_devices`).
    if bound {
        watch_devices();
    }
    0
}

pub(super) fn watch_devices() {
    crate::sys::uplink::watch(crate::sys::netif::refresh);
}

/// Binds host socket `fd` to host interface `index` (0 for none):
/// IP_BOUND_IF or IPV6_BOUND_IF, by the socket's family.
pub(super) fn bind_host_interface(fd: i32, index: u32) -> Result<(), errno::Errno> {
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
pub(in crate::sys) fn rebind_devices(uplink: u32) {
    let bound = fdtab::fds_where(
        |k| matches!(k, Kind::Sock(s) if matches!(&s.family, Family::Inet(o) if o.device.get().is_some())),
    );
    for (fd, kind) in bound {
        let Kind::Sock(s) = kind else { continue };
        let Family::Inet(o) = &s.family else { continue };
        if o.link_udp.load(Ordering::Relaxed) {
            continue;
        }
        let name = o.device_name();
        let rebound = crate::sys::netif::host_index_with(&name, uplink)
            .and_then(|i| bind_host_interface(fd, i));
        if let Err(e) = rebound {
            crate::diag!("[linux-abi] net: rebinding fd {fd} to device {name}: errno {e}");
        }
    }
}

/// The protocol of a host socket (`soi_protocol` of its
/// PROC_PIDFDSOCKETINFO): IPPROTO_UDP for a UDP socket, 0 for AF_UNIX.
/// libcore exempts UDP connects from StrictMode's network check by it.
pub(super) fn host_protocol(fd: i32) -> i32 {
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
