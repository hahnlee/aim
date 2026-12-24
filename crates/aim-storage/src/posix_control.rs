//! Admission of guest processes by their native controller, over Mach
//! messages whose sender the kernel names. Record locks of the admitted are
//! in [`kernfs::record_lock`](crate::kernfs::record_lock).
use crate::process_namespace::ProcessIdentity;
use std::{
    ffi::CString,
    io,
    os::fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd},
    time::{Duration, Instant},
};
fn error(code: i32) -> io::Error {
    io::Error::from_raw_os_error(code)
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Owner {
    pub process: ProcessIdentity,
    pub guest_pid: i32,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum Operation {
    Attach = 1,
    ExternalAttach = 2,
}
const MAGIC: &[u8; 8] = b"AIMPLK02";
const FRAME: usize = 32;
#[derive(Clone, Copy, Debug)]
pub struct Frame {
    pub operation: Operation,
    pub request: u64,
    pub errno: i32,
    pub guest_pid: i32,
}
impl Frame {
    pub fn new(operation: Operation, request: u64) -> Self {
        Self {
            operation,
            request,
            errno: 0,
            guest_pid: 0,
        }
    }
    pub fn encode(self) -> [u8; FRAME] {
        let mut b = [0; FRAME];
        b[..8].copy_from_slice(MAGIC);
        b[8..12].copy_from_slice(&(self.operation as u32).to_le_bytes());
        b[16..24].copy_from_slice(&self.request.to_le_bytes());
        b[24..28].copy_from_slice(&self.errno.to_le_bytes());
        b[28..32].copy_from_slice(&self.guest_pid.to_le_bytes());
        b
    }
    pub fn decode(b: &[u8]) -> io::Result<Self> {
        if b.len() != FRAME || &b[..8] != MAGIC || b[12..16].iter().any(|v| *v != 0) {
            return Err(error(libc::EPROTO));
        }
        let operation = match u32::from_le_bytes(b[8..12].try_into().unwrap()) {
            1 => Operation::Attach,
            2 => Operation::ExternalAttach,
            _ => return Err(error(libc::EPROTO)),
        };
        Ok(Self {
            operation,
            request: u64::from_le_bytes(b[16..24].try_into().unwrap()),
            errno: i32::from_le_bytes(b[24..28].try_into().unwrap()),
            guest_pid: i32::from_le_bytes(b[28..32].try_into().unwrap()),
        })
    }
}
unsafe extern "C" {
    static mach_task_self_: u32;
    static bootstrap_port: u32;
    fn mach_port_allocate(task: u32, right: u32, name: *mut u32) -> i32;
    fn mach_port_insert_right(task: u32, name: u32, right: u32, kind: u32) -> i32;
    fn mach_port_mod_refs(task: u32, name: u32, right: u32, delta: i32) -> i32;
    fn mach_port_deallocate(task: u32, name: u32) -> i32;
    fn mach_msg(
        msg: *mut u8,
        options: i32,
        send: u32,
        receive: u32,
        name: u32,
        timeout: u32,
        notify: u32,
    ) -> i32;
    fn bootstrap_register(bp: u32, name: *const i8, port: u32) -> i32;
    fn bootstrap_look_up(bp: u32, name: *const i8, port: *mut u32) -> i32;
    fn fileport_makeport(fd: i32, port: *mut u32) -> i32;
    fn fileport_makefd(port: u32) -> i32;
}
pub(crate) fn task() -> u32 {
    unsafe { mach_task_self_ }
}
pub(crate) fn register_service(name: &str, port: &SendRight) -> io::Result<()> {
    let name = CString::new(name).map_err(|_| error(libc::EINVAL))?;
    if unsafe { bootstrap_register(bootstrap_port, name.as_ptr(), port.name()) } != 0 {
        return Err(error(libc::EADDRINUSE));
    }
    Ok(())
}
pub struct SendRight(u32, u32);
impl SendRight {
    pub fn adopt(port: u32) -> io::Result<Self> {
        if port == 0 {
            return Err(error(libc::EINVAL));
        }
        Ok(Self(port, std::process::id()))
    }
    pub fn name(&self) -> u32 {
        self.0
    }
    pub fn try_clone(&self) -> io::Result<Self> {
        if unsafe { mach_port_mod_refs(task(), self.0, 0, 1) } != 0 {
            return Err(error(libc::EIO));
        }
        Ok(Self(self.0, self.1))
    }
    pub fn from_fd(fd: BorrowedFd<'_>) -> io::Result<Self> {
        let mut port = 0;
        if unsafe { fileport_makeport(fd.as_raw_fd(), &mut port) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Self::adopt(port)
    }
    pub fn into_fd(&self) -> io::Result<OwnedFd> {
        let fd = unsafe { fileport_makefd(self.0) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(unsafe { OwnedFd::from_raw_fd(fd) })
    }
}
impl Drop for SendRight {
    fn drop(&mut self) {
        // A copied name after Darwin fork may identify an unrelated right.
        if self.1 != std::process::id() {
            return;
        }
        unsafe {
            mach_port_deallocate(task(), self.0);
        }
    }
}
struct Receive(u32);
impl Receive {
    fn new() -> io::Result<Self> {
        let mut port = 0;
        if unsafe { mach_port_allocate(task(), 1, &mut port) } != 0 {
            return Err(error(libc::EIO));
        }
        Ok(Self(port))
    }
}
impl Drop for Receive {
    fn drop(&mut self) {
        unsafe {
            mach_port_mod_refs(task(), self.0, 1, -1);
        }
    }
}
fn put(b: &mut [u8], at: usize, value: u32) {
    b[at..at + 4].copy_from_slice(&value.to_ne_bytes());
}
fn word(b: &[u8], at: usize) -> u32 {
    u32::from_ne_bytes(b[at..at + 4].try_into().unwrap())
}
fn send(dest: u32, reply: u32, frame: Frame, once: bool) -> io::Result<()> {
    const SIZE: usize = 24 + FRAME;
    let mut buffer = [0u64; SIZE / 8];
    let b = unsafe { std::slice::from_raw_parts_mut(buffer.as_mut_ptr().cast::<u8>(), SIZE) };
    put(b, 0, if once { 18 } else { 19 | (21 << 8) });
    put(b, 4, SIZE as u32);
    put(b, 8, dest);
    put(b, 12, reply);
    b[24..].copy_from_slice(&frame.encode());
    // Let Mach wait for queue space rather than fail the admission.
    let result = unsafe { mach_msg(buffer.as_mut_ptr().cast(), 1, SIZE as u32, 0, 0, 0, 0) };
    if result != 0 {
        eprintln!(
            "[posix-owner] stage=send pid={} mach={result:#x} operation={:?} request={} destination={dest} reply={reply}",
            std::process::id(),
            frame.operation,
            frame.request
        );
        return Err(error(libc::EIO));
    }
    Ok(())
}
// XNU proc_info_private.h: PROC_PIDUNIQIDENTIFIERINFO(17), API struct
// proc_uniqidentifierinfo(56), p_uniqueid at16 and p_idversion at32.
pub(crate) fn process_generation(pid: i32) -> io::Result<(u64, u32)> {
    let mut bytes = [0u8; 56];
    let size = unsafe { libc::proc_pidinfo(pid, 17, 0, bytes.as_mut_ptr().cast(), 56) };
    if size <= 0 {
        return Err(io::Error::last_os_error());
    }
    if size != 56 {
        return Err(error(libc::EIO));
    }
    Ok((
        u64::from_ne_bytes(bytes[16..24].try_into().unwrap()),
        u32::from_ne_bytes(bytes[32..36].try_into().unwrap()),
    ))
}
pub(crate) fn authenticate_actor(pid: i32, audit_version: u32) -> io::Result<ProcessIdentity> {
    let before = process_generation(pid)?;
    if before.1 != audit_version {
        return Err(error(libc::EPERM));
    }
    let identity = ProcessIdentity::running(pid)?;
    if process_generation(pid)? != before {
        return Err(error(libc::EPERM));
    }
    Ok(identity)
}
struct Incoming {
    frame: Frame,
    reply: u32,
    pid: i32,
    pid_version: u32,
}
fn receive(port: u32, timeout: Duration) -> io::Result<Incoming> {
    let mut buffer = [0u64; 32];
    let result = unsafe {
        mach_msg(
            buffer.as_mut_ptr().cast(),
            2 | 0x100 | 0x400 | (3 << 24),
            0,
            256,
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
        eprintln!(
            "[posix-owner] stage=receive pid={} port={port} mach={result:#x}",
            std::process::id()
        );
        return Err(error(libc::EIO));
    }
    let b = unsafe { std::slice::from_raw_parts(buffer.as_ptr().cast::<u8>(), 256) };
    let size = word(b, 4) as usize;
    if word(b, 0) & 0x80000000 != 0 || size != 24 + FRAME {
        eprintln!(
            "[posix-owner] stage=receive-frame pid={} port={port} id={} bits={:#x} size={size}",
            std::process::id(),
            word(b, 20),
            word(b, 0)
        );
        return Err(error(libc::EPROTO));
    }
    let trailer = size.next_multiple_of(4);
    if word(b, trailer + 4) < 52 {
        return Err(error(libc::EPROTO));
    }
    Ok(Incoming {
        frame: Frame::decode(&b[24..size])?,
        reply: word(b, 8),
        pid: word(b, trailer + 40) as i32,
        pid_version: word(b, trailer + 48),
    })
}
pub struct Reply(Option<u32>);
impl Reply {
    pub fn send(mut self, frame: Frame) -> io::Result<()> {
        let port = self.0.ok_or_else(|| error(libc::EPROTO))?;
        send(port, 0, frame, true)?;
        self.0 = None;
        Ok(())
    }
}
impl Drop for Reply {
    fn drop(&mut self) {
        if let Some(port) = self.0.take() {
            unsafe {
                mach_port_deallocate(task(), port);
            }
        }
    }
}
pub struct Request {
    pub frame: Frame,
    pub actor: ProcessIdentity,
    pub reply: Reply,
}
pub struct Endpoint {
    receive: Receive,
    _send: SendRight,
}
impl Endpoint {
    pub fn register(name: &str) -> io::Result<Self> {
        let name = CString::new(name).map_err(|_| error(libc::EINVAL))?;
        let receive = Receive::new()?;
        if unsafe { mach_port_insert_right(task(), receive.0, receive.0, 20) } != 0 {
            return Err(error(libc::EIO));
        }
        let right = SendRight::adopt(receive.0)?;
        if unsafe { bootstrap_register(bootstrap_port, name.as_ptr(), right.0) } != 0 {
            return Err(error(libc::EADDRINUSE));
        }
        Ok(Self {
            receive,
            _send: right,
        })
    }
    pub fn receive(&self, timeout: Duration) -> io::Result<Request> {
        let incoming = receive(self.receive.0, timeout)?;
        let reply = Reply(Some(incoming.reply));
        let actor = authenticate_actor(incoming.pid, incoming.pid_version)?;
        Ok(Request {
            frame: incoming.frame,
            actor,
            reply,
        })
    }
}
pub struct Client {
    port: SendRight,
}
pub struct Pending {
    reply: Receive,
    pub request: u64,
}
impl Client {
    pub fn lookup(name: &str) -> io::Result<Self> {
        let name = CString::new(name).map_err(|_| error(libc::EINVAL))?;
        let mut port = 0;
        if unsafe { bootstrap_look_up(bootstrap_port, name.as_ptr(), &mut port) } != 0 {
            return Err(error(libc::ENOENT));
        }
        Ok(Self {
            port: SendRight::adopt(port)?,
        })
    }
    pub fn capability(&self) -> io::Result<SendRight> {
        self.port.try_clone()
    }
    pub fn begin(&self, frame: Frame) -> io::Result<Pending> {
        let reply = Receive::new()?;
        send(self.port.0, reply.0, frame, false)?;
        Ok(Pending {
            reply,
            request: frame.request,
        })
    }
}
impl Pending {
    pub fn wait_authenticated(
        &self,
        timeout: Duration,
        controller: ProcessIdentity,
    ) -> io::Result<Frame> {
        // A signal of the caller's does not end the wait.
        let deadline = Instant::now() + timeout;
        let incoming = loop {
            match receive(
                self.reply.0,
                deadline.saturating_duration_since(Instant::now()),
            ) {
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                received => break received?,
            }
        };
        if authenticate_actor(incoming.pid, incoming.pid_version)? != controller {
            return Err(error(libc::EPERM));
        }
        if incoming.frame.request != self.request {
            return Err(error(libc::EPROTO));
        }
        Ok(incoming.frame)
    }
}
#[cfg(test)]
mod tests;
