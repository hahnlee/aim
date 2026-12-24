//! `socket` and `socketpair`, adopted sockets and the credentials a peer
//! sees.

use super::address::{linux_addr_of_host, unix_path_of};
use super::options::{IPPROTO_ICMP, host_protocol};
use super::*;

/// Recognize an inherited or transferred socket and retain its Linux state.
/// Creation ownership comes from its actual sockfs inode owner.
pub fn adopt(fd: i32) {
    if fdtab::get(fd).is_some()
        || crate::sys::fuse_device::is_typed(fd)
        || crate::sys::fuse_client::get(fd).is_some()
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
    let host = local.as_deref().and_then(unix_path_of);
    let listed = host.as_deref().and_then(sockets_table);
    if let Some((guest, ..)) = &listed {
        local = Some(unix_addr(guest));
    }
    if l.l_linger == aim_sync_file::MARK {
        crate::sys::sync_file::adopt(fd);
        return;
    }
    if l.l_linger == crate::sys::evdev::MARK {
        crate::sys::evdev::adopt(fd);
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
    let s = Sock::new(fd, ty);
    s.passcred.store(passcred, Ordering::Relaxed);
    s.local.set(local.as_deref());
    let file = host
        .filter(|_| listed.is_some())
        .and_then(|host| aim_storage::socket_inode::file(Path::new(&host)));
    s.file.set(file.as_ref().map(<[u8; 16]>::as_slice));
    fdtab::insert(fd, Kind::Sock(s));
}

/// A netlink socket's state from its host name: a name in the netlink
/// directory (or its last component, when it was bound relative to it).
fn netlink_of_host(sa: &libc::sockaddr_storage) -> Option<crate::sys::netlink::Socket> {
    // SAFETY: an AF_UNIX address.
    let sun = unsafe { &*(sa as *const libc::sockaddr_storage as *const libc::sockaddr_un) };
    let path: Vec<u8> = sun
        .sun_path
        .iter()
        .take_while(|&&c| c != 0)
        .map(|&c| c as u8)
        .collect();
    let path = Path::new(std::ffi::OsStr::from_bytes(&path));
    crate::sys::netlink::adopt(path.file_name()?)
}

// ---- credentials ---------------------------------------------------------

/// Linux `struct ucred`.
#[derive(Clone, Copy, Default)]
pub(super) struct Cred {
    pub(super) pid: i32,
    pub(super) uid: u32,
    pub(super) gid: u32,
}

/// The guest identity of host process `pid` (`sys::cred`, from the
/// process table; this process's own for itself).
fn cred_of(pid: i32) -> Cred {
    let c = crate::sys::cred::peer(pid);
    Cred {
        pid: crate::sys::pidns::guest_pid(c.pid).unwrap_or(0),
        uid: c.uid,
        gid: c.gid,
    }
}

pub(super) fn own_cred() -> Cred {
    cred_of(crate::sys::process::getpid() as i32)
}

pub(super) fn peer_cred(fd: i32) -> Option<Cred> {
    Some(cred_of(get_int(fd, 0, libc::LOCAL_PEERPID)?))
}

// ---- socket lifecycle -----------------------------------------------------

pub(super) fn new_host_socket(domain: i32, ty: i32) -> Result<i32, i64> {
    // SAFETY: plain socket.
    let fd = unsafe { libc::socket(domain, ty, 0) };
    if fd < 0 {
        return Err(-(errno::last() as i64));
    }
    set_int(fd, libc::SOL_SOCKET, libc::SO_NOSIGPIPE, 1);
    Ok(fd)
}

/// Linux's default buffers (net.core.[rw]mem_default); Darwin's AF_UNIX
/// defaults (2 KiB datagrams, 8 KiB streams) are too small for logd, block a
/// writer Linux would not, and take a stream's data in small pieces.
const BUFFER: i32 = 212_992;

/// Give a host AF_UNIX socket Linux's default buffers.
pub(in crate::sys) fn size_buffers(fd: i32) {
    set_int(fd, libc::SOL_SOCKET, libc::SO_SNDBUF, BUFFER);
    set_int(fd, libc::SOL_SOCKET, libc::SO_RCVBUF, BUFFER);
}

/// Sends a record of seqpacket socket `fd` whole or not at all: Darwin's
/// send takes part of what does not fit only while the low-water mark is
/// free. With it at 3/4 of the buffer, `size`, POLLOUT is as Linux's too
/// (`unix_writable`).
pub(super) fn send_whole(fd: i32, size: i32) {
    set_int(fd, libc::SOL_SOCKET, libc::SO_SNDLOWAT, size / 4 * 3);
}

pub(super) fn setup_unix(fd: i32, ty: SockType) {
    size_buffers(fd);
    if ty != SockType::Stream {
        if ty == SockType::SeqPacket {
            send_whole(fd, BUFFER);
        }
        if ty == SockType::Dgram {
            set_int(fd, libc::SOL_SOCKET, libc::SO_RCVBUF, BUFFER + RECEIVE_ROOM);
        }
        mark(fd, ty);
    }
}

/// `unix_create`: SOCK_RAW is SOCK_DGRAM's other name.
fn unix_type(t: u64) -> Result<(SockType, i32), i64> {
    Ok(match t {
        L_SOCK_STREAM => (SockType::Stream, libc::SOCK_STREAM),
        L_SOCK_DGRAM | L_SOCK_RAW => (SockType::Dgram, libc::SOCK_DGRAM),
        L_SOCK_SEQPACKET => (SockType::SeqPacket, libc::SOCK_STREAM),
        _ => return Err(-ESOCKTNOSUPPORT),
    })
}

/// What `__sys_socket`, `__sock_create`, `unix_create`, `inet_create` and
/// `inet6_create` refuse of a socket's arguments.
fn check_arguments(domain: u64, ty: u64, proto: u64) -> Result<(), i64> {
    const SOCK_TYPE_MASK: u64 = 0xf;
    const AF_MAX: i32 = 46;
    const SOCK_MAX: u64 = 11;
    const IPPROTO_MAX: i32 = 263;
    let ty = ty as u32 as u64;
    if ty & !(SOCK_TYPE_MASK | L_SOCK_NONBLOCK | L_SOCK_CLOEXEC) != 0 {
        return Err(-(EINVAL as i64));
    }
    if !(0..AF_MAX).contains(&(domain as i32)) {
        return Err(-EAFNOSUPPORT);
    }
    let (base, proto) = (ty & SOCK_TYPE_MASK, proto as i32);
    if base >= SOCK_MAX {
        return Err(-(EINVAL as i64));
    }
    match domain as u16 {
        L_AF_UNIX => {
            if proto != 0 && proto != L_AF_UNIX as i32 {
                return Err(-EPROTONOSUPPORT);
            }
            unix_type(base)?;
        }
        family @ (L_AF_INET | L_AF_INET6) => {
            if !(0..IPPROTO_MAX).contains(&proto) {
                return Err(-(EINVAL as i64));
            }
            let icmp = if family == L_AF_INET {
                libc::IPPROTO_ICMP
            } else {
                libc::IPPROTO_ICMPV6
            };
            let supported = match base {
                L_SOCK_STREAM => proto == 0 || proto == libc::IPPROTO_TCP,
                L_SOCK_DGRAM => proto == 0 || proto == libc::IPPROTO_UDP || proto == icmp,
                L_SOCK_RAW => proto != 0,
                _ => return Err(-ESOCKTNOSUPPORT),
            };
            if !supported {
                return Err(-EPROTONOSUPPORT);
            }
        }
        _ => {}
    }
    Ok(())
}

pub fn socket(a: [u64; 6]) -> i64 {
    if let Err(error) = check_arguments(a[0], a[1], a[2]) {
        return error;
    }
    let (domain, ty, proto) = (a[0] as u16, a[1], a[2]);
    let (nonblock, cloexec) = (ty & L_SOCK_NONBLOCK != 0, ty & L_SOCK_CLOEXEC != 0);
    let base = ty & 0xf;
    let fd = match domain {
        L_AF_UNIX => {
            let (st, host_ty) = match unix_type(base) {
                Ok(t) => t,
                Err(e) => return e,
            };
            let fd = match new_host_socket(libc::AF_UNIX, host_ty) {
                Ok(fd) => fd,
                Err(e) => return e,
            };
            setup_unix(fd, st);
            fdtab::insert(fd, Kind::Sock(Sock::new(fd, st)));
            fd
        }
        L_AF_INET | L_AF_INET6 => {
            let host_ty = match base {
                L_SOCK_STREAM => libc::SOCK_STREAM,
                L_SOCK_DGRAM => libc::SOCK_DGRAM,
                _ => libc::SOCK_RAW,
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
            let groups = match crate::sys::bpf::socket_create() {
                Ok(groups) => groups,
                Err(error) => {
                    unsafe {
                        libc::close(fd);
                    }
                    return -(error as i64);
                }
            };
            set_int(fd, libc::SOL_SOCKET, libc::SO_NOSIGPIPE, 1);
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
            fdtab::insert(fd, Kind::Sock(Sock::new(fd, SockType::Dgram)));
            fd
        }
        crate::sys::netlink::L_AF_NETLINK => {
            if base != L_SOCK_RAW && base != L_SOCK_DGRAM {
                return -ESOCKTNOSUPPORT;
            }
            let (fd, n) = match crate::sys::netlink::socket(base, proto) {
                Ok(s) => s,
                Err(e) => return e,
            };
            fdtab::insert(
                fd,
                Kind::Sock(Sock::of(SockType::Dgram, Family::Netlink(n))),
            );
            fd
        }
        crate::sys::packet::L_AF_PACKET => {
            let (fd, p) = match crate::sys::packet::socket(base, proto) {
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
    if let Err(error) = check_arguments(a[0], ty, a[2]) {
        return error;
    }
    match domain {
        L_AF_UNIX => {}
        // `sock_no_socketpair`.
        L_AF_INET
        | L_AF_INET6
        | L_AF_KEY
        | crate::sys::netlink::L_AF_NETLINK
        | crate::sys::packet::L_AF_PACKET => return -EOPNOTSUPP,
        _ => return -EAFNOSUPPORT,
    }
    let (st, host_ty) = match unix_type(ty & 0xf) {
        Ok(t) => t,
        Err(e) => return e,
    };
    let mut fds = [0i32; 2];
    // The result is written under the fd lifecycle lock, which a fault
    // into a verified page must not need: fault `sv` in first.
    if let Err(error) = crate::sys::user_memory::prepare_write(sv, std::mem::size_of_val(&fds)) {
        return -(error as i64);
    }
    let txn = user_try!(crate::sys::shared_files::begin(false));
    // SAFETY: socketpair into a local array.
    if unsafe { libc::socketpair(libc::AF_UNIX, host_ty, 0, fds.as_mut_ptr()) } < 0 {
        return -(errno::last() as i64);
    }
    for fd in fds {
        set_int(fd, libc::SOL_SOCKET, libc::SO_NOSIGPIPE, 1);
        setup_unix(fd, st);
        fdtab::set_flags(fd, ty & L_SOCK_NONBLOCK != 0, ty & L_SOCK_CLOEXEC != 0);
        fdtab::insert(fd, Kind::Sock(Sock::new(fd, st)));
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
    crate::sys::shared_files::pair(txn, fds, sv)
}

/// Whether `fd` is a file of a kind that is no socket to the guest, though
/// the layer may keep it as a host socket (timerfd, signalfd, evdev,
/// sync_file, binder): socket calls on it fail with ENOTSOCK, as on Linux.
/// On an O_PATH descriptor they are EBADF.
pub fn hidden_socket(fd: i32) -> bool {
    fdtab::get(fd).is_some_and(|kind| !matches!(kind, Kind::Sock(_) | Kind::Path(_)))
}

pub(super) fn is_socket(fd: i32) -> Result<(), i64> {
    if crate::sys::fuse_device::is_typed(fd) {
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
