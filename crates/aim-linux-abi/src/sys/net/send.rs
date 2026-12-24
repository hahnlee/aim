//! Sending: flags, waiting for room and the per-family transmit paths.

use super::address::{DGRAM_MAGIC, FRAME, family_mismatch, target_of};
use super::connection::on_link;
use super::control::{HostControl, control_to_host};
use super::create::own_cred;
use super::query_options::{SBI_CC, SEND_SHUTDOWN, SOI_STATE, socket_info};
use super::*;
use crate::sys::blocking;

// ---- send / receive --------------------------------------------------------

/// `MSG_NBIO`: a send that does not wait for room. Darwin's MSG_DONTWAIT only
/// does not wait for another thread's send.
const MSG_NBIO: i32 = 0x20000;

fn host_send_flags(f: u64) -> i32 {
    let mut h = 0;
    for (l, d) in [
        (L_MSG_OOB, libc::MSG_OOB),
        (L_MSG_DONTROUTE, libc::MSG_DONTROUTE),
        (L_MSG_DONTWAIT, MSG_NBIO),
        (L_MSG_EOR, libc::MSG_EOR),
    ] {
        if f & l != 0 {
            h |= d;
        }
    }
    h
}

pub(super) fn host_recv_flags(f: u64) -> i32 {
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

pub(super) fn linux_msg_flags(h: i32) -> i32 {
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

/// Whether AF_UNIX datagram socket `s`, host socket `fd`, has a peer, as
/// Linux's `unix_peer` holds it: one connected, or one that closed, which
/// Darwin disconnects from (its pending ECONNRESET, taken now, or one
/// taken before).
pub(super) fn had_peer(s: &Sock, fd: i32) -> bool {
    pending_error(fd);
    super::peer::address(fd) != 0 || s.peer_gone.load(Ordering::Relaxed)
}

/// Drops what AF_UNIX datagram socket `input` had queued
/// (`skb_queue_purge`): whether there was anything. Each datagram holds at least a byte of
/// the queue, so its bytes as of now bound the receives, however many more
/// arrive meanwhile. A pending ECONNRESET, its peer's close, would end the
/// receives first: it is taken.
pub(super) fn purge(input: &SocketInput) -> bool {
    pending_error(input.fd());
    let queued = socket_info(input.fd()).map_or(0, |info| {
        u32::from_ne_bytes(info[SBI_CC..SBI_CC + 4].try_into().unwrap())
    });
    for _ in 0..queued {
        if receive(input, &[], false, 0, L_MSG_DONTWAIT).is_err() {
            break;
        }
    }
    queued != 0
}

/// `sk_stream_wait_connect` for a TCP send on host socket `fd` that
/// Darwin failed with ENOTCONN: EPIPE for a socket neither connected nor
/// connecting (never connected, or listening); for a connecting one,
/// EAGAIN when the send must not wait, else the wait for the connection,
/// after which the send is tried again.
pub(super) fn wait_connect(fd: i32, flags: u64) -> Result<(), i64> {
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
    let timeout = send_timeout(fd);
    let timed = !timeout.is_zero();
    let deadline = std::time::Instant::now() + timeout;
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
        match unsafe { blocking::poll(&mut ready, 1, ms) } {
            0 => {}
            n if n > 0 => return Ok(()),
            _ => {
                let error = errno::last();
                // A host signal with no guest signal due goes on waiting.
                if error == crate::errno::EINTR && !crate::sys::signal::due() {
                    continue;
                }
                if error == crate::errno::EINTR && timed {
                    crate::sys::signal::not_restarted();
                }
                return Err(-(error as i64));
            }
        }
    }
}

/// Host socket `fd`'s SO_SNDTIMEO; zero: none.
fn send_timeout(fd: i32) -> std::time::Duration {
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
    std::time::Duration::new(timeout.tv_sec as u64, timeout.tv_usec as u32 * 1000)
}

/// A datagram `send` on host socket `fd` to a receiver whose queue may be
/// full. Darwin AF_UNIX reports that as ENOBUFS, even on a blocking send,
/// and POLLOUT does not track the destination's queue. Linux waits
/// interruptibly (`unix_wait_for_peer`, `netlink_attachskb`), or returns
/// EAGAIN for a non-blocking send or an expired SO_SNDTIMEO. Own the wait
/// here, using timed retries: there is no peer-queue writable event, and a
/// signal can arrive between a send and a wait.
pub(in crate::sys) fn send_when_room(
    fd: i32,
    nonblock: bool,
    mut send: impl FnMut() -> i64,
) -> i64 {
    const FULL: i64 = -(errno::EAGAIN as i64);
    let mut waiting = None;
    loop {
        match send() {
            -105 | FULL => {}
            result => return result,
        }
        if nonblock {
            return FULL;
        }
        let (start, timeout) =
            *waiting.get_or_insert_with(|| (std::time::Instant::now(), send_timeout(fd)));
        let intr = || {
            if !timeout.is_zero() {
                crate::sys::signal::not_restarted();
            }
            -(errno::EINTR as i64)
        };
        if crate::sys::signal::due() {
            return intr();
        }
        if !timeout.is_zero() && start.elapsed() >= timeout {
            return FULL;
        }
        if let Some(th) = crate::sys::thread::current() {
            th.park
                .park(th.tid, Some(crate::sys::park::after(1_000_000)));
        } else {
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        // A wakeup alone does not mean a timeout or a guest signal.
        if crate::sys::signal::due() {
            return intr();
        }
    }
}

/// `sk_stream_error` of a TCP send on `s`, host socket `fd`, that failed
/// with `r`: EPIPE gives way to a pending error (`sock_error`), the kept
/// one or the host socket's, which Darwin's send leaves pending, and
/// otherwise raises SIGPIPE unless MSG_NOSIGNAL.
pub(super) fn stream_error(s: &Sock, fd: i32, r: i64, flags: u64) -> i64 {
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

/// Whether a send on `s` finds it shut for sending (`SEND_SHUTDOWN`) where
/// only the record tells: Darwin's shutdown failed ([`shutdown`]), or an
/// AF_UNIX peer is shut for receiving. A
/// socket with nowhere to send to fails for that first.
pub(super) fn send_shut(s: &Sock, fd: i32, addressed: bool) -> bool {
    if s.shutdown.load(Ordering::Relaxed) & SEND_SHUTDOWN == 0 {
        return false;
    }
    let mut sa: libc::sockaddr_storage = unsafe { std::mem::zeroed() };
    let mut len = std::mem::size_of::<libc::sockaddr_storage>() as u32;
    let sa = (&raw mut sa).cast();
    // SAFETY: getpeername into local storage.
    addressed && !s.tcp() || unsafe { libc::getpeername(fd, sa, &mut len) } == 0
}

/// A send on `s` that failed with `r`: only a stream socket's EPIPE raises
/// SIGPIPE (`sock_alloc_send_pskb`, of the others, does not).
fn failed_send(s: Option<&Sock>, fd: i32, r: i64, flags: u64) -> i64 {
    match s {
        Some(s) if s.tcp() => stream_error(s, fd, r, flags),
        Some(s) if !s.stream() => r,
        _ => epipe(r, flags),
    }
}

/// A send failed with EPIPE: Linux raises SIGPIPE unless MSG_NOSIGNAL.
fn epipe(r: i64, flags: u64) -> i64 {
    if r == -32 && flags & L_MSG_NOSIGNAL == 0 {
        // SAFETY: directing SIGPIPE at the calling thread, as Linux does.
        unsafe { libc::pthread_kill(libc::pthread_self(), libc::SIGPIPE) };
    }
    r
}

pub(super) fn sendmsg_host(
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
    errno::check(unsafe { blocking::sendmsg(fd, &m, flags) } as i64)
}

pub(super) fn iov_len(iov: &[libc::iovec]) -> usize {
    iov.iter().map(|v| v.iov_len).sum()
}

/// Drop the first `n` bytes of an iovec list.
pub(super) fn advance(mut iov: &mut [libc::iovec], mut n: usize) -> &mut [libc::iovec] {
    while n > 0 && !iov.is_empty() {
        if iov[0].iov_len <= n {
            n -= iov[0].iov_len;
            iov = &mut iov[1..];
        } else {
            // SAFETY: moving inside the same guest buffer.
            iov[0].iov_base = (iov[0].iov_base as *mut u8).wrapping_add(n).cast();
            iov[0].iov_len -= n;
            n = 0;
        }
    }
    iov
}

/// The part of an iovec list that holds its first `n` bytes.
pub(super) fn prefix(iov: &[libc::iovec], mut n: usize) -> Vec<libc::iovec> {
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

/// Whether a record for seqpacket socket `s` is past the low-water mark of
/// [`send_whole`], which `transmit` then raises.
fn past_low_water(s: &Sock, iov: &[libc::iovec]) -> bool {
    let space = s.send_space.load(Ordering::Relaxed) as usize;
    s.framed() && space != 0 && FRAME + iov_len(iov) > space / 4 * 3
}

/// One Linux sendmsg on `fd`, and its traffic accounted.
pub(super) fn send(
    input: &SocketInput,
    iov: &[libc::iovec],
    name: Option<(u64, u32)>,
    ctrl: Option<(u64, usize)>,
    flags: u64,
) -> i64 {
    let name = name.filter(|n| n.0 != 0);
    // `tcp_sendmsg` and `unix_seqpacket_sendmsg` use no address, which is
    // read all the same (`move_addr_to_kernel`).
    let name = match name {
        Some((address, length)) if any_sock(input).is_some_and(|s| s.tcp() || s.framed()) => {
            if length > SOCKADDR_STORAGE {
                return -(EINVAL as i64);
            }
            user_try!(crate::sys::user_memory::read_exact(
                address,
                length as usize
            ));
            None
        }
        name => name,
    };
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
    let addressed = name.is_some();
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
    if unix_dgram.is_some() {
        let r = super::connection::autobind_passcred(input);
        if r < 0 {
            return r;
        }
    }
    // One past RECEIVE_ROOM, which only SO_SNDBUFFORCE allows, may never
    // find room.
    let waits = unix_dgram.is_some() && FRAME + iov_len(iov) <= RECEIVE_ROOM as usize
        || any_sock(input).is_some_and(|s| past_low_water(&s, iov));
    let nonblock = || flags & L_MSG_DONTWAIT != 0 || fdtab::nonblocking(input.fd());
    let transmit = || {
        let once = || transmit(input, iov, name, ctrl, flags);
        if waits {
            send_when_room(input.fd(), nonblock(), once)
        } else {
            once()
        }
    };
    let mut r = transmit();
    if let Some(s) = unix_dgram.as_ref().filter(|_| r == -104) {
        s.peer_gone.store(true, Ordering::Relaxed);
        r = if addressed { transmit() } else { refused(s) };
    }
    while r == -107 && any_sock(input).is_some_and(|s| s.tcp()) {
        match wait_connect(input.fd(), flags) {
            Ok(()) => r = transmit(),
            Err(error) => {
                return failed_send(any_sock(input).as_deref(), input.fd(), error, flags);
            }
        }
    }
    if let Some(s) = unix_dgram.as_ref().filter(|_| !addressed) {
        const FULL: i64 = -(EAGAIN as i64);
        let mut full = None;
        if waits && r == FULL && nonblock() {
            // Tried again once measured, as the peer may have read since.
            full = super::room::Full::measure(input.fd());
            r = transmit();
        }
        let refused = r == FULL && full.is_some();
        *s.full.lock().unwrap() = full.filter(|_| refused);
        if refused {
            crate::sys::epoll::wake_full(s);
        }
    }
    if unix_dgram.is_some() && !addressed && r == -89 {
        return -107;
    }
    if r > 0
        && let Some(s) = any_sock(input)
    {
        // SAFETY: the guest's sockaddr, which the send just read.
        let name = name.map(|(p, l)| crate::sys::user_memory::read_exact(p, l as usize));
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
    let Some(table) = crate::sys::cred::by_pid_dir() else {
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
        None => socket.peer.get().as_deref() == Some(endpoint.as_slice()),
    }
}

fn sender_signer(header: &[u8; FRAME]) -> std::io::Result<aim_storage::datagram_auth::Signer> {
    use aim_storage::datagram_auth as auth;
    use std::io::{self, Read};
    // Refresh on fork, exec or effective-credential changes.
    static CACHE: Mutex<Option<([u8; FRAME], auth::Signer)>> = Mutex::new(None);
    if let Some((ids, signer)) = &*CACHE.lock().unwrap()
        && ids == header
    {
        return Ok(signer.clone());
    }
    let table = crate::sys::cred::by_pid_dir().ok_or(io::ErrorKind::PermissionDenied)?;
    let _guard = crate::sys::fork::spawn::own_fds();
    let mut stream = aim_host_display::unixsock::connect_at(table, auth::ISSUER)?;
    // The issuer answers and closes at once, after which Darwin refuses the
    // option with EINVAL. What it sent is still there, and reads do not wait.
    match stream.set_read_timeout(Some(std::time::Duration::from_secs(1))) {
        Err(error) if error.raw_os_error() != Some(libc::EINVAL) => return Err(error),
        _ => {}
    }
    let mut ids = [0; 12];
    stream.read_exact(&mut ids)?;
    if ids != header[4..] {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    let mut key = [0; 32];
    stream.read_exact(&mut key)?;
    let signer = auth::Signer::new(&key);
    *CACHE.lock().unwrap() = Some((*header, signer.clone()));
    Ok(signer)
}

fn transmit(
    input: &SocketInput,
    iov: &[libc::iovec],
    name: Option<(u64, u32)>,
    ctrl: Option<(u64, usize)>,
    flags: u64,
) -> i64 {
    let fd = input.fd();
    let addressed = name.is_some_and(|n| n.0 != 0);
    let wait = any_sock(input)
        .filter(|s| s.connection())
        .and_then(|s| super::shutdown_wait::Wait::send(&s));
    if let Some(s) = any_sock(input).filter(|s| send_shut(s, fd, addressed)) {
        return failed_send(Some(&s), fd, -32, flags);
    }
    if let Some(r) = send_other(&input, iov, name, flags) {
        return r;
    }
    let s = sock(&input);
    let (target, destination) = match name {
        Some((p, l)) if p != 0 => match target_of(p, l, false) {
            Ok((_, n)) if family_mismatch(fd, &n) => return -EAFNOSUPPORT,
            Ok((mut t, n)) => {
                super::multicast::scope(fd, &mut t);
                (Some(t), Some(n))
            }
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
    // `unix_dgram_sendmsg` to a receiver shut for receiving, which Darwin
    // knows of only a connected one.
    if let Some(s) = s.as_ref().filter(|s| s.unix_datagram())
        && super::peer::refuses(s, fd, target.as_ref())
    {
        return -(errno::EPIPE as i64);
    }
    let mut hflags = host_send_flags(flags);
    let total = iov_len(iov);
    let ty = s.as_ref().map(|s| s.ty);
    let mut full = smallvec::SmallVec::<[libc::iovec; 8]>::new();
    let mut hdr = [0u8; FRAME];
    match ty {
        Some(SockType::SeqPacket) => {
            // The frame marks the record boundary. Darwin rejects MSG_EOR on its stream carrier.
            hflags &= !libc::MSG_EOR;
            let s = s.as_ref().unwrap();
            let space = s.send_space.load(Ordering::Relaxed) as usize;
            // `unix_dgram_sendmsg`.
            if space != 0 && total > space - 32 {
                return -(errno::from_darwin(libc::EMSGSIZE) as i64);
            }
            if past_low_water(s, iov) {
                // Darwin caps the mark at the room there is.
                let need = (FRAME + total) as i32;
                let mark = || get_int(fd, libc::SOL_SOCKET, libc::SO_SNDLOWAT);
                if mark().is_some_and(|mark| mark < need) {
                    set_int(fd, libc::SOL_SOCKET, libc::SO_SNDLOWAT, need);
                    if mark().is_some_and(|mark| mark < need) {
                        return -(EAGAIN as i64);
                    }
                }
                hflags |= MSG_NBIO;
            }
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
        let Ok(signer) = sender_signer(&hdr) else {
            return -(errno::EACCES as i64);
        };
        // Sign and send the same copy even if another thread changes guest memory.
        signed = user_try!(crate::sys::user_memory::gather_reserved(
            iov,
            total + aim_storage::datagram_auth::TAG
        ));
        signed.extend_from_slice(&signer.sign(&signed));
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
    // By the peer's shutdown for receiving.
    let interrupted = || {
        any_sock(input)
            .zip(wait.as_ref())
            .is_some_and(|(s, wait)| wait.send_interrupted(&s))
    };
    if r < 0 {
        // Darwin's EINVAL from a datagram receiver shut for receiving.
        let r = match r {
            -22 if ty == Some(SockType::Dgram) && control.bytes.is_empty() => -32,
            r if r == -(errno::EINTR as i64) && interrupted() => -32,
            r => r,
        };
        return failed_send(any_sock(input).as_deref(), fd, r, flags);
    }
    match ty {
        Some(SockType::SeqPacket) => {
            // A frame must go out whole: finish one that did not, as another
            // process's send may move the low-water mark meanwhile.
            let want = FRAME + total;
            let mut sent = r as usize;
            let mut remaining = advance(&mut full, sent);
            while sent < want {
                let n = sendmsg_host(fd, remaining, None, &mut [], 0);
                if n == -(EAGAIN as i64) {
                    let w = fdtab::wait_for(fd, libc::POLLOUT);
                    if w < 0 && w != -4 {
                        return w;
                    }
                    continue;
                }
                if n < 0 {
                    let n = if n == -(errno::EINTR as i64) && interrupted() {
                        -32
                    } else {
                        n
                    };
                    return failed_send(any_sock(input).as_deref(), fd, n, flags);
                }
                remaining = advance(remaining, n as usize);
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
    let gather = || crate::sys::user_memory::gather(iov);
    Some(match &s.family {
        Family::Netlink(n) => {
            let dst = match name.map(|(p, l)| crate::sys::netlink::parse_sockaddr(p, l)) {
                Some(Ok(d)) => Some(d),
                Some(Err(e)) => return Some(e),
                None => None,
            };
            crate::sys::netlink::send(fd, n, &user_try!(gather()), dst, host_send_flags(flags))
        }
        Family::Packet(p) => {
            let ifindex = match name.map(|(a, l)| crate::sys::packet::parse_sockaddr(a, l)) {
                Some(Ok((_, i))) => i,
                Some(Err(e)) => return Some(e),
                None => 0,
            };
            crate::sys::packet::send(p, &user_try!(gather()), ifindex)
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
pub(super) fn dhcp_to_router(
    fd: i32,
    s: &Sock,
    iov: &[libc::iovec],
    name: Option<(u64, u32)>,
) -> Option<i64> {
    let Family::Inet(o) = &s.family else {
        return None;
    };
    if o.device.get().is_none() {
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
        None if o.router.load(Ordering::Relaxed) => inet(s.peer.get().as_deref()?),
        None => host_inet_name(fd, true),
    };
    let (port, dst) = dst?;
    if port != crate::sys::dhcp::SERVER_PORT || !on_link(fd, o) {
        return None;
    }
    let src = match s.local.get().as_deref() {
        Some(local) => [local[4], local[5], local[6], local[7]],
        None => host_inet_name(fd, false).map_or([0; 4], |(_, a)| a),
    };
    let msg = user_try!(crate::sys::user_memory::gather(iov));
    Some(crate::sys::packet::udp_to_router(
        src.into(),
        dst.into(),
        &msg,
    ))
}

/// The port and address of a host AF_INET socket's peer or local name.
pub(super) fn host_inet_name(fd: i32, peer: bool) -> Option<(u16, [u8; 4])> {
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
