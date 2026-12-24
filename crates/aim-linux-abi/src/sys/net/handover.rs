//! One open file handed to another process over a connection of the ptrace
//! agent, as `SCM_RIGHTS` hands it over a guest's socket.

use super::control::{HostControl, IncomingControl, control_to_guest, control_to_host};
use super::*;

/// The Linux `cmsghdr` and one descriptor, padded.
const RIGHTS: usize = 24;

/// Guest descriptor `fd` ready to be sent.
pub(crate) struct Handover(HostControl);

impl Handover {
    pub(crate) fn of(fd: i32) -> Result<Self, i64> {
        let mut message = [0u8; RIGHTS];
        message[..8].copy_from_slice(&20u64.to_ne_bytes());
        message[8..12].copy_from_slice(&L_SOL_SOCKET.to_ne_bytes());
        message[12..16].copy_from_slice(&L_SCM_RIGHTS.to_ne_bytes());
        message[16..20].copy_from_slice(&fd.to_ne_bytes());
        control_to_host(message.as_ptr() as u64, 20).map(Self)
    }

    /// Send it with one byte over `connection`.
    pub(crate) fn send(mut self, connection: i32) -> bool {
        let mut byte = 0u8;
        let mut iov = libc::iovec {
            iov_base: (&raw mut byte).cast(),
            iov_len: 1,
        };
        // SAFETY: plain data.
        let mut message: libc::msghdr = unsafe { std::mem::zeroed() };
        message.msg_iov = &mut iov;
        message.msg_iovlen = 1;
        message.msg_control = self.0.bytes.as_mut_ptr().cast();
        message.msg_controllen = self.0.bytes.len() as u32;
        // SAFETY: a message over live buffers.
        errno::retry_host(|| unsafe { libc::sendmsg(connection, &message, 0) as i32 }).is_ok()
    }
}

/// The descriptor that [`Handover::send`] sent over `connection`, open here
/// with close-on-exec.
pub(crate) fn receive_handover(connection: i32) -> Result<i32, i64> {
    let mut byte = 0u8;
    let mut iov = libc::iovec {
        iov_base: (&raw mut byte).cast(),
        iov_len: 1,
    };
    let mut control = IncomingControl::buffer(parts::room(RIGHTS));
    // SAFETY: plain data.
    let mut message: libc::msghdr = unsafe { std::mem::zeroed() };
    message.msg_iov = &mut iov;
    message.msg_iovlen = 1;
    message.msg_control = control.as_mut_ptr().cast();
    message.msg_controllen = control.len() as u32;
    // SAFETY: a message over live buffers.
    let read = errno::retry_host(|| unsafe { libc::recvmsg(connection, &mut message, 0) as i32 })
        .map_err(|error| -(error as i64))?;
    if read == 0 {
        return Err(-(errno::ESRCH as i64));
    }
    control.truncate(message.msg_controllen as usize);
    // Darwin drops a descriptor that finds no free number here.
    if control.owned.is_empty() {
        return Err(-(errno::from_darwin(libc::EMFILE) as i64));
    }
    let mut rights = [0u8; RIGHTS];
    let out = rights.as_mut_ptr() as u64;
    control_to_guest(&mut control, None, 0, true, out, RIGHTS)?;
    Ok(i32::from_ne_bytes(rights[16..20].try_into().unwrap()))
}
