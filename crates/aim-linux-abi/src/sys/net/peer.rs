//! What Linux does to an AF_UNIX socket's peer, or finds in it, where Darwin
//! does not: the peer is found by its address on the host and changed in the
//! state that its holders share.
use super::query_options::{
    RCV_SHUTDOWN, SBI_CC, SEND_SHUTDOWN, SOI_SO, SOI_STATE, SS_CANTSENDMORE, UNSI_CONN_SO,
    socket_info,
};
use super::send::purge;
use super::socket_inode::directory;
use super::*;
use aim_storage::socket_inode;

/// The address of the peer host socket `fd` is connected to
/// (`unsi_conn_so`), 0 for none.
pub(super) fn address(fd: i32) -> u64 {
    socket_info(fd).map_or(0, |info| connected(&info))
}

/// The address of host socket `fd` if anything else holds it too, as another
/// process may.
pub(super) fn shared(fd: i32) -> Option<u64> {
    /// `fi_status` of `struct proc_fileinfo`, and its flag.
    const FI_STATUS: usize = 4;
    const PROC_FP_SHARED: u32 = 1;
    let info = socket_info(fd)?;
    let status = u32::from_ne_bytes(info[FI_STATUS..FI_STATUS + 4].try_into().unwrap());
    (status & PROC_FP_SHARED != 0).then(|| own(&info))
}

fn own(info: &[u8]) -> u64 {
    u64::from_ne_bytes(info[SOI_SO..SOI_SO + 8].try_into().unwrap())
}

fn connected(info: &[u8]) -> u64 {
    u64::from_ne_bytes(info[UNSI_CONN_SO..UNSI_CONN_SO + 8].try_into().unwrap())
}

/// The state of the socket at `address`, if one of ours has it.
fn state(address: u64) -> Option<Slot> {
    let found = socket_inode::find(&directory(), address);
    found.unwrap_or_else(|error| {
        crate::diag!("[linux-abi] no state of socket {address:#x}: {error}");
        None
    })
}

/// A connected peer whose waiters are to look at its state again.
pub(super) struct Changed(Slot, u64);

impl Changed {
    pub(super) fn wake(&self) {
        super::shutdown_wait::changed(&self.0, Some(self.1));
    }
}

/// `unix_shutdown`: the peer of `s`, host socket `fd`, a connection that is
/// about to be shut for receiving, is shut for sending. Darwin tells it only
/// of a send shutdown and leaves its blocked senders waiting. The peer, if
/// Darwin wakes not all that wait for it.
pub(super) fn receive_shutdown(s: &Sock, fd: i32, how: u32) -> Option<Changed> {
    if s.ty == SockType::Dgram || how & RCV_SHUTDOWN == 0 {
        return None;
    }
    let info = socket_info(fd)?;
    let address = connected(&info);
    let peer = (address != 0).then(|| state(address)).flatten()?;
    record(&peer, SEND_SHUTDOWN);
    // Senders wait only with something queued. A hangup is due if the peer
    // was shut for receiving; else Darwin reports that shutdown.
    let queued = info[SBI_CC..SBI_CC + 4] != [0; 4];
    let shut = i16::from_ne_bytes(info[SOI_STATE..SOI_STATE + 2].try_into().unwrap());
    (queued || how & SEND_SHUTDOWN == 0 && shut & SS_CANTSENDMORE != 0)
        .then_some(Changed(peer, address))
}

/// Records a change of `state`, shut for `how` too.
pub(super) fn record(state: &SocketState, how: u32) {
    let _ = state
        .shutdown
        .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |word| {
            Some((word | how).wrapping_add(4))
        });
}

/// The host file of an AF_UNIX address.
pub(super) fn file(target: &Target) -> Option<[u8; 16]> {
    match target {
        Target::Host(address) => {
            let path = address.get(2..)?.split(|&byte| byte == 0).next()?;
            socket_inode::file(Path::new(std::ffi::OsStr::from_bytes(path)))
        }
        Target::UnixAt { dir, name } => {
            socket_inode::file(&dir.join(std::ffi::OsStr::from_bytes(name)))
        }
        Target::Unnamed => None,
    }
}

/// From here on the socket's file refuses what is sent or connected to it.
pub(super) fn refuse(s: &Sock) {
    if s.file.get().is_some()
        && let Some(slot) = s.state.shared.get()
    {
        slot.refuse();
    }
}

/// Whether the AF_UNIX socket that `s`, host socket `fd`, sends or connects
/// to, at `target` or else its peer, is shut for receiving.
pub(super) fn refuses(s: &Sock, fd: i32, target: Option<&Target>) -> bool {
    let Some(slot) = s.state.shared.get().filter(|slot| slot.refusals()) else {
        return false;
    };
    let Some(target) = target else {
        return state(address(fd)).is_some_and(|peer| received_shut(&peer));
    };
    file(target).is_some_and(|file| {
        slot.refused(&directory(), &file).unwrap_or_else(|error| {
            crate::diag!("[linux-abi] no state of a socket's file: {error}");
            false
        })
    })
}

/// `unix_dgram_disconnected`: AF_UNIX datagram socket `input` lost what its
/// former peer, at `address`, and others had sent, which is an error to that
/// peer if it is connected back.
pub(super) fn disconnected(input: &SocketInput, address: u64) {
    if !purge(input) || address == 0 {
        return;
    }
    let own = socket_info(input.fd()).map_or(0, |info| own(&info));
    match socket_inode::connected_to(address, own) {
        Ok(true) => {}
        Ok(false) => return,
        Err(error) => {
            crate::diag!("[linux-abi] the peer of socket {address:#x}: {error}");
            return;
        }
    }
    if let Some(peer) = state(address) {
        peer.kept_error.store(errno::ECONNRESET, Ordering::Relaxed);
        record(&peer, 0);
        super::shutdown_wait::changed(&peer, Some(address));
    }
}
