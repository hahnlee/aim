//! Control messages (`SCM_RIGHTS`, `SCM_CREDENTIALS` and the rest) in both
//! directions.

use std::os::fd::{FromRawFd, OwnedFd};

use super::create::Cred;
use super::options::{
    L_IP_TOS, L_IP_TTL, L_SO_TIMESTAMP_NEW, L_SO_TIMESTAMP_OLD, L_SO_TIMESTAMPNS_NEW,
    L_SO_TIMESTAMPNS_OLD, STAMP, STAMP_NEW, STAMP_NS,
};
use super::parts::{self, Parts};
use super::*;

// ---- control messages -------------------------------------------------------

/// Linux cmsgs -> Darwin cmsgs. SCM_CREDENTIALS is dropped: receivers get
/// the sender's identity from the frame header or the peer.
#[derive(Default)]
pub(super) struct HostControl {
    pub(super) bytes: Vec<u8>,
    // Path proof descriptors must remain alive through sendmsg, even if the
    // guest concurrently closes its public O_PATH descriptor.
    _exports: Vec<fdtab::ExportedFd>,
    _regular: Vec<regular_scm::Export>,
    _sockets: Vec<socket_scm::Export>,
    _parts: Parts,
}

pub(super) fn control_to_host(ptr: u64, len: usize) -> Result<HostControl, i64> {
    let owned = user_try!(crate::sys::user_memory::read_exact(ptr, len));
    let ptr = owned.as_ptr() as u64;
    let mut out = Vec::new();
    let mut exports = Vec::new();
    let mut regular = Vec::new();
    let mut sockets = Vec::new();
    let mut parts = Parts::default();
    // The last SCM_RIGHTS in `out`.
    let mut rights = None;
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
            rights = Some(out.len());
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
                        parts.add(fd, fd, None).map_err(|error| -(error as i64))?;
                        out.extend_from_slice(&exported.fd().to_ne_bytes());
                        regular.push(exported);
                    }
                    fdtab::ScmExport::Socket(source) => {
                        let exported =
                            socket_scm::export(source).map_err(|error| -(error as i64))?;
                        parts.add(fd, fd, None).map_err(|error| -(error as i64))?;
                        out.extend_from_slice(&exported.fd().to_ne_bytes());
                        sockets.push(exported);
                    }
                    fdtab::ScmExport::Other(exported) => {
                        let sent = parts
                            .add(fd, exported.fd, exported.kind())
                            .map_err(|error| -(error as i64))?;
                        out.extend_from_slice(&sent.to_ne_bytes());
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
    if let Some(at) = rights {
        let trailer = parts.trailer().map_err(|error| -(error as i64))?;
        if !trailer.is_empty() {
            // Nothing follows the last one's descriptors in `out`.
            for fd in trailer {
                out.extend_from_slice(&fd.to_ne_bytes());
            }
            let length = (out.len() - at) as u32;
            out[at..at + 4].copy_from_slice(&length.to_le_bytes());
        }
    }
    Ok(HostControl {
        bytes: out,
        _exports: exports,
        _regular: regular,
        _sockets: sockets,
        _parts: parts,
    })
}

#[derive(Default)]
pub(super) struct IncomingControl {
    pub(super) bytes: Vec<u8>,
    pub(super) owned: Vec<(i32, bool)>,
}

impl IncomingControl {
    pub(super) fn buffer(cap: usize) -> Self {
        Self {
            bytes: vec![0; cap],
            owned: Vec::new(),
        }
    }
    pub(super) fn truncate(&mut self, len: usize) {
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
    /// Descriptor `fd`, no longer the guest's to get.
    pub(super) fn take(&mut self, fd: i32) -> OwnedFd {
        self.owned.retain(|entry| entry.0 != fd);
        // SAFETY: a received descriptor that nothing else owns now.
        unsafe { OwnedFd::from_raw_fd(fd) }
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
            crate::sys::close_effects::note_socket_close();
            drop(kind);
        }
    }
}

fn adopt_received_descriptor(fd: i32) -> Result<(), errno::Errno> {
    if crate::sys::fuse_device::adopt(fd) {
        return Ok(());
    }
    if crate::sys::fuse_client::adopt(fd)? {
        return Ok(());
    }
    // Class5 carriers are regular lease files; classification must consult
    // the authoritative registry for every descriptor, not infer from type.
    // Carriers come from a binder host; without one there are none.
    let class = if crate::sys::binder::connected() {
        socket_scm::classify(fd)?
    } else {
        0
    };
    match class {
        0 => {
            fdtab::adopt_untyped(fd);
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
pub(super) fn control_to_guest(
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
    let mut received: Vec<i32> = msgs
        .iter()
        .filter(|(level, ty, _)| (*level, *ty) == (L_SOL_SOCKET, L_SCM_RIGHTS))
        .flat_map(|(_, _, data)| {
            data.chunks_exact(4)
                .map(|c| i32::from_le_bytes(c.try_into().unwrap()))
        })
        .collect();
    let parts::Assembled {
        guests,
        whole,
        owned,
    } = parts::assemble(host, &received).map_err(|error| -(error as i64))?;
    if guests < received.len() {
        // The parts are at the end of the last message that has any.
        let extra = (received.len() - guests) * 4;
        let rights = msgs
            .iter_mut()
            .rfind(|(level, ty, _)| (*level, *ty) == (L_SOL_SOCKET, L_SCM_RIGHTS));
        let data = &mut rights.unwrap().2;
        data.truncate(data.len().saturating_sub(extra));
        received.truncate(guests);
    }
    for &fd in &whole {
        if let Err(error) = adopt_received_descriptor(fd) {
            return Err(-(error as i64));
        }
    }
    for (fd, record) in owned {
        crate::sys::fasync::receive(fd, record).map_err(|error| -(error as i64))?;
    }
    for &fd in &received {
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
        user_try!(crate::sys::shared_files::begin(false))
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
        user_try!(crate::sys::user_memory::write_exact(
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
