//! Event-driven PTY description capabilities. No-senders retires the actual OFD lease.
use super::{Endpoint, Pair, Readiness, Side};
use crate::{
    posix_control::{SendRight, authenticate_actor, task},
    private_fd::PrivateFd,
    process_namespace::ProcessIdentity,
};
use std::{
    collections::HashMap,
    io,
    os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd},
    sync::Arc,
    time::Duration,
};

mod client;
mod registry;
mod server;

use client::decode;
pub use client::{Client, RemoteEndpoint};
pub use registry::{CLASS, Capability, Observation, Registry};
use registry::{MAX_DATA, PROTOCOL};
pub use server::{OwnerConfig, RunningServer, Server};

fn error(code: i32) -> io::Error {
    io::Error::from_raw_os_error(code)
}
#[repr(C)]
#[derive(Default)]
struct Header {
    bits: u32,
    size: u32,
    remote: u32,
    local: u32,
    voucher: u32,
    id: i32,
}
unsafe extern "C" {
    fn mach_msg_destroy(message: *mut Header);
    fn mach_port_allocate(task: u32, right: u32, name: *mut u32) -> i32;
    fn mach_port_insert_right(task: u32, name: u32, right: u32, kind: u32) -> i32;
    fn mach_port_mod_refs(task: u32, name: u32, right: u32, delta: i32) -> i32;
    fn mach_port_move_member(task: u32, name: u32, set: u32) -> i32;
    fn mach_port_request_notification(
        task: u32,
        name: u32,
        id: i32,
        sync: u32,
        notify: u32,
        kind: u32,
        previous: *mut u32,
    ) -> i32;
    fn mach_msg(
        message: *mut u8,
        options: i32,
        send_size: u32,
        receive_size: u32,
        name: u32,
        timeout: u32,
        notify: u32,
    ) -> i32;
}
struct Port {
    name: u32,
    right: u32,
}
impl Port {
    fn allocate(right: u32) -> io::Result<Self> {
        let mut name = 0;
        if unsafe { mach_port_allocate(task(), right, &mut name) } != 0 {
            return Err(error(libc::EIO));
        }
        Ok(Self { name, right })
    }
}
impl Drop for Port {
    fn drop(&mut self) {
        unsafe {
            mach_port_mod_refs(task(), self.name, self.right, -1);
        }
    }
}

#[derive(Default)]
struct Frame {
    op: u32,
    flags: u64,
    serial: u64,
    status: i32,
    length: u32,
    side: u32,
    data: Vec<u8>,
}
struct Message {
    frame: Frame,
    ports: Vec<SendRight>,
    actor: ProcessIdentity,
    reply: Option<Reply>,
}
struct Reply(std::cell::Cell<u32>);
impl Reply {
    fn send(&self, frame: &Frame, ports: &[&SendRight]) -> io::Result<()> {
        let port = self.0.get();
        if port == 0 {
            return Err(error(libc::EPROTO));
        }
        send(port, 0, true, frame, ports)?;
        self.0.set(0);
        Ok(())
    }
}
impl Drop for Reply {
    fn drop(&mut self) {
        if self.0.get() != 0 {
            unsafe {
                mach_port_mod_refs(task(), self.0.get(), 2, -1);
            }
        }
    }
}
fn put(bytes: &mut [u8], offset: usize, value: u32) {
    bytes[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
}
fn get(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap())
}
fn send(dest: u32, reply: u32, once: bool, frame: &Frame, ports: &[&SendRight]) -> io::Result<()> {
    if ports.len() > 4 || frame.data.len() > MAX_DATA {
        return Err(error(libc::EMSGSIZE));
    }
    let mut words = [0u64; 600];
    let bytes = unsafe { std::slice::from_raw_parts_mut(words.as_mut_ptr().cast::<u8>(), 4800) };
    let start = 28 + ports.len() * 12;
    let payload_end = start + 40 + frame.data.len();
    let size = payload_end.next_multiple_of(4);
    put(
        bytes,
        0,
        0x80000000 | if once { 18 } else { 19 | (21 << 8) },
    );
    put(bytes, 4, size as u32);
    put(bytes, 8, dest);
    put(bytes, 12, reply);
    put(bytes, 20, PROTOCOL as u32);
    put(bytes, 24, ports.len() as u32);
    for (index, right) in ports.iter().enumerate() {
        let at = 28 + index * 12;
        put(bytes, at, right.name());
        bytes[at + 10] = 19;
        bytes[at + 11] = 0;
    }
    put(bytes, start, frame.op);
    bytes[start + 4..start + 12].copy_from_slice(&frame.flags.to_le_bytes());
    bytes[start + 12..start + 20].copy_from_slice(&frame.serial.to_le_bytes());
    put(bytes, start + 20, frame.status as u32);
    put(bytes, start + 24, frame.length);
    put(bytes, start + 28, frame.data.len() as u32);
    put(bytes, start + 32, frame.side);
    put(bytes, start + 36, 2);
    bytes[start + 40..payload_end].copy_from_slice(&frame.data);
    if unsafe {
        mach_msg(
            words.as_mut_ptr().cast(),
            1 | 0x10,
            size as u32,
            0,
            0,
            1000,
            0,
        )
    } != 0
    {
        return Err(error(libc::EIO));
    }
    Ok(())
}
fn receive(port: u32, timeout: Duration) -> io::Result<Message> {
    let mut words = [0u64; 600];
    let result = unsafe {
        mach_msg(
            words.as_mut_ptr().cast(),
            2 | 0x100 | 0x400 | (3 << 24),
            0,
            4800,
            port,
            timeout.as_millis().min(u32::MAX as u128) as u32,
            0,
        )
    };
    if result == 0x10004003 {
        return Err(error(libc::ETIMEDOUT));
    }
    if result == 0x10004005 {
        return Err(error(libc::EINTR));
    }
    if result != 0 {
        return Err(error(libc::EIO));
    }
    decode(words)
}

#[cfg(test)]
mod tests;
