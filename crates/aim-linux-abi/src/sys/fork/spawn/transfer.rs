//! The parent's side of handing its state over.

use super::snapshot::{Ool, OolPorts, Payload, Received, Snapshot};
use super::*;

/// Consume the parent's port rights whether or not the child reaches READY.
pub(super) fn serve(
    port: Port,
    snap: Snapshot,
    blob: Vec<u8>,
    mut lease: Option<aim_storage::verity_control::ForkLease>,
) -> Result<(), i64> {
    // SAFETY: the child's send right is now the only one. Its death must
    // wake both the initial receive and the wait for restoration.
    let kr = unsafe {
        mach_port_deallocate(task(), port);
        let mut prev = 0;
        mach_port_request_notification(
            task(),
            port,
            MACH_NOTIFY_NO_SENDERS,
            0,
            port,
            MACH_MSG_TYPE_MAKE_SEND_ONCE,
            &mut prev,
        )
    };
    let result = if kr == 0 {
        transfer(port, snap, blob, &mut lease)
    } else {
        crate::diag!("[linux-abi] fork no-senders registration: kr {kr:#x}");
        Err(-(EAGAIN as i64))
    };
    if let Some(lease) = lease {
        if let Err(error) = lease.abort() {
            crate::diag!("[linux-abi] fork verity abort: {error}");
        }
    }
    // SAFETY: dropping our receive right; the child's send right dies.
    unsafe { mach_port_mod_refs(task(), port, MACH_PORT_RIGHT_RECEIVE, -1) };
    result
}

fn transfer(
    port: Port,
    mut snap: Snapshot,
    blob: Vec<u8>,
    fork_lease: &mut Option<aim_storage::verity_control::ForkLease>,
) -> Result<(), i64> {
    let mut hello: Received<Header> = Received {
        msg: Header::default(),
        trailer: [0; 128],
    };
    // SAFETY: receiving into our buffer on our port.
    let kr = unsafe {
        mach_msg(
            &mut hello.msg,
            MACH_RCV_MSG | MACH_RCV_TIMEOUT,
            0,
            std::mem::size_of::<Received<Header>>() as u32,
            port,
            HANDOVER_TIMEOUT_MS,
            0,
        )
    };
    let reply = hello.msg.remote;
    if kr != 0 || hello.msg.id != HELLO || reply == 0 {
        let id = hello.msg.id;
        crate::diag!("[linux-abi] fork: child did not request state (kr {kr:#x}, id {id})");
        return Err(-(errno::EIO as i64));
    }
    let mut msg = Payload {
        header: Header {
            bits: MACH_MSG_TYPE_MOVE_SEND_ONCE | MACH_MSGH_BITS_COMPLEX,
            size: std::mem::size_of::<Payload>() as u32,
            remote: reply,
            ..Header::default()
        },
        descriptors: 2,
        entries: OolPorts {
            address: snap.entries.as_ptr() as u64,
            deallocate: 0,
            copy: MACH_MSG_VIRTUAL_COPY,
            disposition: MACH_MSG_TYPE_MOVE_SEND as u8,
            kind: MACH_MSG_OOL_PORTS_DESCRIPTOR,
            count: snap.entries.len() as u32,
        },
        blob: Ool {
            address: blob.as_ptr() as u64,
            deallocate: 0,
            copy: MACH_MSG_VIRTUAL_COPY,
            pad: 0,
            kind: MACH_MSG_OOL_DESCRIPTOR,
            size: blob.len() as u32,
        },
    };
    // SAFETY: sending our message; the entries' rights move with it.
    let kr = unsafe {
        mach_msg(
            &mut msg.header,
            MACH_SEND_MSG,
            std::mem::size_of::<Payload>() as u32,
            0,
            0,
            0,
            0,
        )
    };
    if kr != 0 {
        crate::diag!("[linux-abi] fork: cannot send the child its state (kr {kr:#x})");
        return Err(-(errno::EIO as i64));
    }
    snap.entries.clear();
    let mut ready = Received {
        msg: Ready::default(),
        trailer: [0; 128],
    };
    let result = unsafe {
        mach_msg(
            &mut ready.msg.header,
            MACH_RCV_MSG | MACH_RCV_TIMEOUT,
            0,
            std::mem::size_of::<Received<Ready>>() as u32,
            port,
            HANDOVER_TIMEOUT_MS,
            0,
        )
    };
    if result != 0 || ready.msg.header.id != READY || ready.msg.header.remote == 0 {
        let id = ready.msg.header.id;
        crate::diag!(
            "[linux-abi] fork: child did not acknowledge restore (kr {result:#x}, id {id})"
        );
        return Err(-(errno::EIO as i64));
    }
    let verified = match fork_lease.take() {
        Some(lease) if ready.msg.member != 0 => lease.child_published(ready.msg.member),
        Some(lease) => lease
            .abort()
            .and_then(|_| Err(std::io::Error::from_raw_os_error(libc::EPROTO))),
        None => Ok(()),
    };
    let error = verified
        .err()
        .map(|error| crate::errno::from_darwin(error.raw_os_error().unwrap_or(libc::EIO)))
        .unwrap_or(0);
    let mut ack = ReadyAck {
        header: Header {
            bits: MACH_MSG_TYPE_MOVE_SEND_ONCE,
            size: std::mem::size_of::<ReadyAck>() as u32,
            remote: ready.msg.header.remote,
            id: READY_ACK,
            ..Header::default()
        },
        error,
    };
    let sent = unsafe {
        mach_msg(
            &mut ack.header,
            MACH_SEND_MSG,
            std::mem::size_of::<ReadyAck>() as u32,
            0,
            0,
            0,
            0,
        )
    };
    if sent != 0 {
        crate::diag!("[linux-abi] fork ready acknowledgement: kr {sent:#x}");
        return Err(-(errno::EIO as i64));
    }
    if error != 0 {
        return Err(-(error as i64));
    }
    Ok(())
}
