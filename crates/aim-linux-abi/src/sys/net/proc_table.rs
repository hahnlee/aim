//! Namespace socket tables (#1144). Linux proc_net_tcp and udp_seq_show;
//! Darwin socket_fdinfo is read only for registered guest socket owners.
#[cfg(test)]
use super::options::L_SO_KEEPALIVE;
use super::*;
use crate::errno::{EIO, ESRCH, Errno};
use std::collections::BTreeMap;
use std::os::fd::AsRawFd;

#[derive(Clone, Copy)]
pub(crate) struct SocketMetadata {
    pub fd: i32,
    pub uid: u32,
    pub inode: u64,
    pub cookie: u64,
    pub local: Option<[u8; 28]>,
    pub peer: Option<[u8; 28]>,
    pub port_zero: bool,
    pub probes_known: bool,
}

// SDK sys/proc_info.h socket_fdinfo, the same layout used by host_protocol.
struct Info([u8; 792]);
impl Info {
    fn read(pid: i32, fd: i32) -> Result<Self, Errno> {
        let mut info = Self([0; 792]);
        let size = unsafe { libc::proc_pidfdinfo(pid, fd, 3, info.0.as_mut_ptr().cast(), 792) };
        if size != 792 {
            let error = errno::last();
            return Err(if error == 0 { EIO } else { error });
        }
        Ok(info)
    }
    fn word(&self, at: usize) -> u32 {
        u32::from_ne_bytes(self.0[at..at + 4].try_into().unwrap())
    }
    fn cookie(&self) -> u64 {
        u64::from_ne_bytes(self.0[160..168].try_into().unwrap())
    }
    fn family(&self) -> i32 {
        self.word(184) as i32
    }
    fn address(&self, local: bool) -> String {
        let at = if local { 312 } else { 296 };
        if self.family() == libc::AF_INET {
            format!("{:08X}", self.word(at + 12))
        } else {
            (0..4)
                .map(|word| format!("{:08X}", self.word(at + word * 4)))
                .collect()
        }
    }
    fn port(&self, local: bool) -> u16 {
        u16::from_be(self.word(if local { 268 } else { 264 }) as u16)
    }
}

pub(super) fn created(fd: i32) -> Result<SocketMetadata, Errno> {
    let info = Info::read(unsafe { libc::getpid() }, fd)?;
    if !matches!(info.family(), libc::AF_INET | libc::AF_INET6) {
        return Err(97);
    }
    // An opaque socket handle identifies the actual shared open description.
    // Encode it bijectively rather than exposing a host kernel address.
    let cookie = info.cookie();
    if cookie == 0 {
        return Err(EIO);
    }
    let inode = cookie.wrapping_mul(0x9e3779b97f4a7c15).rotate_left(23);
    Ok(SocketMetadata {
        fd,
        uid: super::super::attrs::ids(super::super::attrs::FS).0,
        inode,
        cookie,
        local: None,
        peer: None,
        port_zero: false,
        probes_known: info.word(188) & libc::SO_KEEPALIVE as u32 == 0,
    })
}

/// A live host process's descriptors, resilient to concurrent creation and exit.
fn descriptors(pid: i32) -> Result<Vec<libc::proc_fdinfo>, Errno> {
    let size = size_of::<libc::proc_fdinfo>();
    let count =
        unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDLISTFDS, 0, std::ptr::null_mut(), 0) };
    if count <= 0 {
        let error = errno::last();
        if error == ESRCH {
            return Ok(Vec::new());
        }
        return Err(if error == 0 { EIO } else { error });
    }
    let mut capacity = count as usize / size + 32;
    loop {
        let mut fds: Vec<libc::proc_fdinfo> = Vec::with_capacity(capacity);
        let n = unsafe {
            libc::proc_pidinfo(
                pid,
                libc::PROC_PIDLISTFDS,
                0,
                fds.as_mut_ptr().cast(),
                (capacity * size) as i32,
            )
        };
        if n <= 0 {
            let error = errno::last();
            if error == ESRCH {
                return Ok(Vec::new());
            }
            return Err(if error == 0 { EIO } else { error });
        }
        if n as usize == capacity * size {
            capacity *= 2;
            continue;
        }
        unsafe {
            fds.set_len(n as usize / size);
        }
        return Ok(fds);
    }
}

/// Live open descriptions in this network namespace, including inherited
/// aliases. A virtual UDP binding lasts until its last descriptor closes.
pub(super) fn live_socket_options() -> Result<BTreeMap<u64, (u32, u16)>, Errno> {
    let me = unsafe { libc::getpid() };
    let members = super::super::pidns::members().unwrap_or_else(|| vec![me]);
    let mut sockets = BTreeMap::new();
    for pid in members {
        let descriptors = descriptors(pid)?;
        for fd in descriptors {
            if fd.proc_fdtype != libc::PROX_FDTYPE_SOCKET as u32 {
                continue;
            }
            match Info::read(pid, fd.proc_fd) {
                Ok(info) => {
                    sockets.insert(info.cookie(), (info.word(188), info.port(true)));
                }
                Err(error) if matches!(error, errno::EBADF | errno::ENOENT | ESRCH) => {}
                Err(error) => return Err(error),
            }
        }
    }
    Ok(sockets)
}

pub(crate) fn socket_identity(fd: i32) -> Option<(u64, u32)> {
    let Kind::Sock(socket) = fdtab::get(fd)? else {
        return None;
    };
    let owner = (*socket.inet_owner.lock().unwrap())?;
    let info = Info::read(unsafe { libc::getpid() }, fd).ok()?;
    if info.cookie() != owner.cookie {
        return None;
    }
    let uid = super::socket_inode::stat(fd)?.ok()?.st_uid;
    Some((owner.inode, uid))
}

pub(crate) fn metadata() -> Result<Vec<SocketMetadata>, Errno> {
    let mut owners = Vec::new();
    for fd in fdtab::open_fds() {
        if fdtab::is_hidden(fd) {
            continue;
        }
        let Some(Kind::Sock(socket)) = fdtab::get(fd) else {
            continue;
        };
        let Some(mut owner) = *socket.inet_owner.lock().unwrap() else {
            continue;
        };
        owner.fd = fd;
        if let Some(stat) = super::socket_inode::stat(fd) {
            owner.uid = stat?.st_uid;
        }
        let copied = |name: Option<Vec<u8>>| {
            name.map(|bytes| {
                let mut value = [0; 28];
                let count = bytes.len().min(28);
                value[..count].copy_from_slice(&bytes[..count]);
                value
            })
        };
        owner.local = copied(socket.local.lock().unwrap().clone());
        if let Family::Inet(options) = &socket.family {
            if options.router.load(Ordering::Relaxed) {
                owner.peer = copied(socket.peer.lock().unwrap().clone());
            }
            owner.port_zero = options.port_zero.load(Ordering::Relaxed);
        }
        let info = match Info::read(unsafe { libc::getpid() }, fd) {
            Ok(info) => info,
            Err(error) if matches!(error, crate::errno::EBADF | crate::errno::ENOENT | ESRCH) => {
                continue;
            }
            Err(error) => return Err(error),
        };
        if info.cookie() == owner.cookie {
            owners.push(owner);
        }
    }
    Ok(owners)
}

fn endpoint(info: &Info, local: bool, guest: Option<[u8; 28]>, port_zero: bool) -> (String, u16) {
    if let Some(guest) = guest {
        let family = u16::from_ne_bytes(guest[..2].try_into().unwrap());
        let address = if family == L_AF_INET {
            format!(
                "{:08X}",
                u32::from_ne_bytes(guest[4..8].try_into().unwrap())
            )
        } else {
            guest[8..24]
                .chunks_exact(4)
                .map(|word| format!("{:08X}", u32::from_ne_bytes(word.try_into().unwrap())))
                .collect()
        };
        return (address, u16::from_be_bytes(guest[2..4].try_into().unwrap()));
    }
    (
        info.address(local),
        if port_zero { 0 } else { info.port(local) },
    )
}

#[derive(Clone, Copy)]
struct TcpMetrics {
    retransmits: u32,
    probes: u32,
}

fn tcp_metrics(
    cookies: &std::collections::BTreeSet<u64>,
) -> Result<BTreeMap<u64, TcpMetrics>, Errno> {
    if cookies.is_empty() {
        return Ok(BTreeMap::new());
    }
    // XNU tcp_subr.c tcpcb_to_xtcpcb64, SDK tcp_var.h pack(4). Unlike
    // TCP_CONNECTION_INFO lifetime totals, t_rxtshift is current backoff.
    let mut length = 0;
    if unsafe {
        libc::sysctlbyname(
            c"net.inet.tcp.pcblist64".as_ptr(),
            std::ptr::null_mut(),
            &mut length,
            std::ptr::null_mut(),
            0,
        )
    } != 0
    {
        return Err(errno::last());
    }
    let mut bytes = Vec::new();
    loop {
        bytes.resize(length, 0);
        let result = unsafe {
            libc::sysctlbyname(
                c"net.inet.tcp.pcblist64".as_ptr(),
                bytes.as_mut_ptr().cast(),
                &mut length,
                std::ptr::null_mut(),
                0,
            )
        };
        if result == 0 {
            bytes.truncate(length);
            break;
        }
        let error = errno::last();
        if error != crate::errno::ENOMEM {
            return Err(error);
        }
        length = length.max(bytes.len().saturating_mul(2));
    }
    let word = |at: usize| -> Result<u32, Errno> {
        Ok(u32::from_ne_bytes(
            bytes.get(at..at + 4).ok_or(EIO)?.try_into().unwrap(),
        ))
    };
    if bytes.len() < 48 || word(0)? != 24 {
        return Err(EIO);
    }
    let mut at = 24;
    let mut found = BTreeMap::new();
    while at < bytes.len() {
        let size = word(at)? as usize;
        if size == 24 {
            if at + size != bytes.len() {
                return Err(EIO);
            }
            break;
        }
        if size != 472 || at + size > bytes.len() {
            return Err(EIO);
        }
        let cookie = u64::from_ne_bytes(bytes[at + 152..at + 160].try_into().unwrap());
        if cookies.contains(&cookie) {
            let backoff = word(at + 400)?;
            if backoff > i32::MAX as u32 {
                return Err(EIO);
            }
            // XNU tcp_setpersist and TCPT_REXMT use the same backoff slot;
            // an active persistence timer distinguishes zero-window probes.
            if word(at + 280)? != 0 {
                // tcp_setpersist increments/caps backoff before probes. Its
                // value cannot stand in for Linux's unanswered probe count.
                return Err(errno::from_darwin(libc::EOPNOTSUPP));
            }
            found.insert(
                cookie,
                TcpMetrics {
                    retransmits: backoff,
                    probes: 0,
                },
            );
        }
        at += size;
    }
    Ok(found)
}

pub(crate) fn table(kind: &str) -> Result<Vec<u8>, Errno> {
    if kind == "unix" {
        return unix_table();
    }
    let (family, protocol) = match kind {
        "tcp" => (libc::AF_INET, libc::IPPROTO_TCP),
        "tcp6" => (libc::AF_INET6, libc::IPPROTO_TCP),
        "udp" => (libc::AF_INET, libc::IPPROTO_UDP),
        "udp6" => (libc::AF_INET6, libc::IPPROTO_UDP),
        _ => return Err(crate::errno::ENOENT),
    };
    let me = unsafe { libc::getpid() };
    // Without a configured guest namespace, only this kernel process is owned.
    let members = super::super::pidns::members().unwrap_or_else(|| vec![me]);
    let mut sockets = BTreeMap::new();
    for pid in members {
        let owners = if pid == me {
            metadata()?
        } else {
            match super::super::ptrace::remote_net_sockets(pid) {
                Ok(owners) => owners,
                Err(ESRCH) => continue,
                Err(error) => return Err(error),
            }
        };
        for owner in owners {
            let info = match Info::read(pid, owner.fd) {
                Ok(info) => info,
                // FD close and process exit are normal table traversal races.
                Err(error)
                    if matches!(error, crate::errno::EBADF | crate::errno::ENOENT | ESRCH) =>
                {
                    continue;
                }
                Err(error) => return Err(error),
            };
            if info.cookie() != owner.cookie
                || info.family() != family
                || info.word(180) as i32 != protocol
            {
                continue;
            }
            let state = if protocol == libc::IPPROTO_TCP {
                match info.word(344) {
                    0 => continue,
                    1 => 0x0a,
                    2 => 2,
                    3 => 3,
                    4 => 1,
                    5 => 8,
                    6 => 4,
                    7 => 0x0b,
                    8 => 9,
                    9 => 5,
                    10 => 6,
                    _ => return Err(EIO),
                }
            } else if info.port(false) != 0 {
                1
            } else {
                7
            };
            if protocol == libc::IPPROTO_UDP && info.port(true) == 0 {
                continue;
            }
            if protocol == libc::IPPROTO_TCP
                && state != 0x0a
                && (!owner.probes_known || info.word(188) & libc::SO_KEEPALIVE as u32 != 0)
            {
                // XNU public TCB data lacks the exact keepalive probe count.
                return Err(errno::from_darwin(libc::EOPNOTSUPP));
            }
            sockets.entry(owner.inode).or_insert((owner, info, state));
        }
    }
    let cookies = sockets
        .values()
        .filter(|(_, _, state)| protocol == libc::IPPROTO_TCP && *state != 0x0a)
        .map(|(owner, _, _)| owner.cookie)
        .collect();
    let metrics = tcp_metrics(&cookies)?;
    let mut sockets = sockets.into_values().collect::<Vec<_>>();
    sockets.sort_by_key(|(owner, _, state)| (*state != 0x0a, owner.inode));
    let mut text = String::from(
        "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n",
    );
    for (slot, (owner, info, state)) in sockets.into_iter().enumerate() {
        // XNU exports t_timer offsets relative to a private timer-entry epoch,
        // not absolute uptime. Its inactive keep timer is not Linux sk_timer.
        // Until the actual epoch/probe producer exists, refuse active logical
        // TCP timers rather than publishing an invented expiry (#1144).
        if protocol == libc::IPPROTO_TCP && state != 0x0a {
            for (index, enabled) in [
                (0, true),
                (1, true),
                (2, info.word(188) & libc::SO_KEEPALIVE as u32 != 0),
                (3, true),
            ] {
                if enabled && info.word(348 + index * 4) != 0 {
                    return Err(errno::from_darwin(libc::EOPNOTSUPP));
                }
            }
        }
        let counters = if protocol == libc::IPPROTO_TCP && state != 0x0a {
            *metrics.get(&owner.cookie).ok_or(crate::errno::EAGAIN)?
        } else {
            TcpMetrics {
                retransmits: 0,
                probes: 0,
            }
        };
        let local = endpoint(&info, true, owner.local, false);
        let peer = endpoint(&info, false, owner.peer, owner.port_zero);
        text.push_str(&format!("{slot:4}: {}:{:04X} {}:{:04X} {state:02X} {:08X}:{:08X} {:02X}:{:08X} {:08X} {} {} {}\n",
            local.0, local.1, peer.0, peer.1,
            if protocol == libc::IPPROTO_TCP { info.word(232) } else { info.word(240) },
            if state == 0x0a { u16::from_ne_bytes(info.0[194..196].try_into().unwrap()) as u32 }
                else if protocol == libc::IPPROTO_TCP { info.word(208) } else { info.word(216) },
            0, 0, counters.retransmits, owner.uid, counters.probes, owner.inode));
    }
    Ok(text.into_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn proc_net_actual_socket_ipv4_ipv6_stat_read_and_namespace_filter() {
        let (_view, _) = vfs::test_view();
        let external = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let unrelated = external.local_addr().unwrap().port();
        let mut owned = Vec::new();
        for (domain, ty, kind) in [
            (2, 1, "tcp"),
            (10, 1, "tcp6"),
            (2, 2, "udp"),
            (10, 2, "udp6"),
        ] {
            let fd = socket([domain, ty, 0, 0, 0, 0]) as i32;
            assert!(fd >= 0);
            let mut address = [0u8; 28];
            address[..2].copy_from_slice(&(domain as u16).to_ne_bytes());
            let len = if domain == 2 {
                address[4..8].copy_from_slice(&[127, 0, 0, 1]);
                16
            } else {
                address[23] = 1;
                28
            };
            assert_eq!(bind([fd as u64, address.as_ptr() as u64, len, 0, 0, 0]), 0);
            if ty == 1 {
                assert_eq!(listen([fd as u64, 2, 0, 0, 0, 0]), 0);
            }
            let owner = metadata()
                .unwrap()
                .into_iter()
                .find(|owner| owner.fd == fd)
                .unwrap();
            assert_eq!(
                owner.uid,
                super::super::super::attrs::ids(super::super::super::attrs::FS).0
            );
            let mut actual: libc::sockaddr_storage = unsafe { std::mem::zeroed() };
            let mut actual_len = std::mem::size_of_val(&actual) as libc::socklen_t;
            assert_eq!(
                unsafe {
                    libc::getsockname(
                        fd,
                        (&mut actual as *mut libc::sockaddr_storage).cast(),
                        &mut actual_len,
                    )
                },
                0
            );
            let actual_bytes = unsafe {
                std::slice::from_raw_parts(
                    (&actual as *const libc::sockaddr_storage).cast::<u8>(),
                    actual_len as usize,
                )
            };
            let port = u16::from_be_bytes([actual_bytes[2], actual_bytes[3]]);
            let expected_address = if domain == 2 {
                "0100007F"
            } else {
                "00000000000000000000000001000000"
            };
            let token = format!("{expected_address}:{port:04X}");
            assert_ne!(owner.inode, 0);
            let Kind::Sock(original) = fdtab::get(fd).unwrap() else {
                panic!()
            };
            let mut writer = super::super::super::fork_state::Writer::default();
            save_sock(&original, &mut writer);
            let saved = writer.into_bytes();
            let restored = load_sock(&mut super::super::super::fork_state::Reader::new(&saved));
            let fork_owner = restored.inet_owner.lock().unwrap().unwrap();
            assert_eq!(
                (fork_owner.uid, fork_owner.inode, fork_owner.cookie),
                (owner.uid, owner.inode, owner.cookie)
            );
            let text = String::from_utf8(table(kind).unwrap()).unwrap();
            let row = text.lines().find(|line| line.contains(&token)).unwrap();
            let fields = row.split_whitespace().collect::<Vec<_>>();
            assert_eq!(fields[3], if ty == 1 { "0A" } else { "07" });
            assert_eq!(fields[7].parse::<u32>().unwrap(), owner.uid);
            assert_eq!(fields[9].parse::<u64>().unwrap(), owner.inode);
            if ty == 1 {
                let client = socket([domain, 1, 0, 0, 0, 0]) as i32;
                assert!(client >= 0);
                address[2..4].copy_from_slice(&port.to_be_bytes());
                assert_eq!(
                    connect([client as u64, address.as_ptr() as u64, len, 0, 0, 0]),
                    0
                );
                let accepted = accept4([fd as u64, 0, 0, 0, 0, 0]) as i32;
                assert!(accepted >= 0);
                let accepted_owner = metadata()
                    .unwrap()
                    .into_iter()
                    .find(|value| value.fd == accepted)
                    .unwrap();
                assert_eq!(accepted_owner.uid, owner.uid);
                assert_ne!(accepted_owner.inode, owner.inode);
                let connected = String::from_utf8(table(kind).unwrap()).unwrap();
                assert!(
                    connected.lines().any(|line| line.contains(&token)
                        && line.split_whitespace().nth(3) == Some("01"))
                );
                let enabled = 1i32;
                assert_eq!(
                    setsockopt([
                        accepted as u64,
                        1,
                        L_SO_KEEPALIVE,
                        (&enabled as *const i32) as u64,
                        4,
                        0
                    ]),
                    0
                );
                assert_eq!(
                    table(kind).err(),
                    Some(errno::from_darwin(libc::EOPNOTSUPP))
                );
                let disabled = 0i32;
                assert_eq!(
                    setsockopt([
                        accepted as u64,
                        1,
                        L_SO_KEEPALIVE,
                        (&disabled as *const i32) as u64,
                        4,
                        0
                    ]),
                    0
                );
                assert_eq!(
                    table(kind).err(),
                    Some(errno::from_darwin(libc::EOPNOTSUPP))
                );
                super::super::super::fs::close([accepted as u64, 0, 0, 0, 0, 0]);
                super::super::super::fs::close([client as u64, 0, 0, 0, 0, 0]);
            }

            let dup = unsafe { libc::dup(fd) };
            assert!(dup >= 0);
            fdtab::on_dup(fd, dup);
            fdtab::publish_guest(dup).unwrap();
            assert_eq!(
                String::from_utf8(table(kind).unwrap())
                    .unwrap()
                    .lines()
                    .filter(|line| line.contains(&token))
                    .count(),
                1
            );
            assert_eq!(
                super::super::super::fs::close([dup as u64, 0, 0, 0, 0, 0]),
                0
            );
            let path = format!("/proc/net/{kind}");
            let stat = super::super::super::procfs::stat(&path, true)
                .unwrap()
                .unwrap();
            assert_eq!(stat.st_mode & libc::S_IFMT, libc::S_IFREG);
            let opened = super::super::super::procfs::open(&path, 0, libc::O_RDONLY).unwrap();
            assert!(opened >= 0);
            fdtab::publish_guest(opened as i32).unwrap();
            let mut bytes = vec![0; 8192];
            // The host descriptor carries the snapshot. Linux read supplies its contents.
            let size = super::super::super::fs::read([
                opened as u64,
                bytes.as_mut_ptr() as u64,
                bytes.len() as u64,
                0,
                0,
                0,
            ]);
            assert!(size > 0);
            bytes.truncate(size as usize);
            assert!(String::from_utf8(bytes).unwrap().contains(&token));
            assert_eq!(
                super::super::super::fs::close([opened as u64, 0, 0, 0, 0, 0]),
                0
            );
            assert_eq!(
                super::super::super::procfs::open(&path, 1, libc::O_WRONLY),
                Some(-13)
            );
            owned.push((fd, kind, token));
        }
        assert!(
            !String::from_utf8(table("tcp").unwrap())
                .unwrap()
                .contains(&format!("0100007F:{unrelated:04X}"))
        );
        assert!(
            matches!(super::super::super::procfs::node("/proc/net"), Some(super::super::super::procfs::Node::Link(path)) if path == "self/net")
        );
        assert!(matches!(
            super::super::super::procfs::node("/proc/self/net"),
            Some(super::super::super::procfs::Node::Dir(_))
        ));
        for (fd, kind, token) in owned {
            super::super::super::fs::close([fd as u64, 0, 0, 0, 0, 0]);
            assert!(
                !String::from_utf8(table(kind).unwrap())
                    .unwrap()
                    .contains(&token)
            );
        }
    }
}

/// Guest-owned, named Linux abstract sockets. The native fd stays pinned
/// while reading the retained Linux name, type, sockfs receipt and Darwin state.
pub(crate) struct UnixMetadata {
    pub inode: u64,
    pub kind: u32,
    pub flags: u32,
    pub state: u32,
    pub name: Vec<u8>,
}
fn transient(error: Errno) -> bool {
    matches!(
        error,
        errno::EBADF | errno::ENOENT | ESRCH | 88 | errno::EINVAL
    )
}

pub(crate) fn unix_metadata() -> Result<Vec<UnixMetadata>, Errno> {
    let mut owned = BTreeMap::new();
    for fd in fdtab::open_fds() {
        if fdtab::is_hidden(fd) {
            continue;
        }
        let Some(Kind::Sock(s)) = fdtab::get(fd) else {
            continue;
        };
        if !matches!(s.family, Family::Unix) {
            continue;
        }
        let name = s.local.lock().unwrap().clone();
        let Some(addr) = name.filter(|v| super::is_abstract(v)) else {
            continue;
        };
        let pin = match fdtab::pin_guest(fd) {
            Ok(pin) => pin,
            Err(error) if transient(error) => continue,
            Err(error) => return Err(error),
        };
        let Some(Kind::Sock(actual)) = pin.kind() else {
            continue;
        };
        if !Arc::ptr_eq(&s, actual) {
            continue;
        }
        let Some(receipt) = *actual.inode_allocation.lock().unwrap() else {
            continue;
        };
        let kernel = Info::read(unsafe { libc::getpid() }, pin.descriptor().as_raw_fd())?;
        if kernel.family() != libc::AF_UNIX || kernel.cookie() != receipt.identity.cookie {
            continue;
        }
        let native_state = u16::from_ne_bytes(kernel.0[192..194].try_into().unwrap());
        let listening = (kernel.word(188) & libc::SO_ACCEPTCONN as u32) != 0;
        let state = if native_state & 2 != 0 {
            3
        } else if native_state & 4 != 0 {
            2
        } else if native_state & 8 != 0 {
            4
        } else {
            1
        };
        let kind = match actual.ty {
            SockType::Stream => 1,
            SockType::Dgram => 2,
            SockType::SeqPacket => 5,
            SockType::Raw => 3,
        };
        let meta = UnixMetadata {
            inode: receipt.identity.inode,
            kind,
            flags: if listening { 1 << 16 } else { 0 },
            state,
            name: addr[2..]
                .iter()
                .map(|&b| if b == 0 { b'@' } else { b })
                .collect(),
        };
        owned.insert(meta.inode, meta);
    }
    Ok(owned.into_values().collect())
}

/// Match only a socket's *bound* Darwin sockaddr, never a connected peer's.
/// A Linux process may bind a long or binary name. Its original bytes
/// come from the guest socket metadata, not this filename prefilter.
fn is_abstract_candidate(info: &Info, names: &std::collections::BTreeSet<Vec<u8>>) -> bool {
    if info.family() != libc::AF_UNIX || info.0[281] as i32 != libc::AF_UNIX {
        return false;
    }
    let n = info.0[280] as usize;
    if !(3..=std::mem::size_of::<libc::sockaddr_un>()).contains(&n) {
        return false;
    }
    let path = &info.0[282..280 + n];
    let len = path.iter().position(|&b| b == 0).unwrap_or(path.len());
    names.contains(&path[..len])
}

fn unix_table() -> Result<Vec<u8>, Errno> {
    use std::{
        collections::BTreeSet,
        os::unix::{ffi::OsStrExt, fs::FileTypeExt},
    };
    let mut text = b"Num       RefCount Protocol Flags    Type St Inode Path\n".to_vec();
    let mut names = BTreeSet::new();
    // Only the runtime's private abstract namespace. A socket filesystem entry
    // is a candidate for locating its owner, never proof that it is live.
    for entry in std::fs::read_dir(super::abstract_dir())
        .map_err(|e| errno::from_darwin(e.raw_os_error().unwrap_or(libc::EIO)))?
    {
        let entry = match entry {
            Ok(entry) => entry,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => return Err(EIO),
        };
        if entry.file_type().is_ok_and(|t| t.is_socket()) {
            names.insert(entry.file_name().as_bytes().to_vec());
        }
    }
    if names.is_empty() {
        return Ok(text);
    }
    let me = unsafe { libc::getpid() };
    let members = super::super::pidns::members().unwrap_or_else(|| vec![me]);
    let mut rows = BTreeMap::new();
    for pid in members {
        let sockets = if pid == me {
            unix_metadata()?
        } else {
            // Avoid waking a guest agent unless this process actually hosts a
            // socket with a possible bound name. Hidden Darwin-only descriptors
            // and same-named pathname sockets are excluded by guest metadata.
            let mut candidate = false;
            for fd in descriptors(pid)? {
                if fd.proc_fdtype != libc::PROX_FDTYPE_SOCKET as u32 {
                    continue;
                }
                match Info::read(pid, fd.proc_fd) {
                    Ok(info) if is_abstract_candidate(&info, &names) => {
                        candidate = true;
                        break;
                    }
                    Ok(_) => {}
                    Err(error) if transient(error) => {}
                    Err(error) => return Err(error),
                }
            }
            if !candidate {
                continue;
            }
            match super::super::ptrace::remote_unix_sockets(pid) {
                Ok(rows) => rows,
                Err(ESRCH) => continue,
                Err(error) => return Err(error),
            }
        };
        for s in sockets {
            rows.insert(s.inode, s);
        }
    }
    for (_, s) in rows {
        // Kernel pointers are masked. Darwin exposes no Linux sk_refcnt.
        // Leave the unsupported refcount column at zero. AF_UNIX protocol is 0.
        text.extend_from_slice(
            format!(
                "0000000000000000: 00000000 00000000 {:08X} {:04X} {:02X} {} ",
                s.flags, s.kind, s.state, s.inode
            )
            .as_bytes(),
        );
        text.extend_from_slice(&s.name);
        text.push(b'\n');
    }
    Ok(text)
}
