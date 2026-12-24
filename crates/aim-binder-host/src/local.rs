//! A binder process on the host (ADR 0013): native system services join
//! the guest's binder context as one more process of the driver, inside the
//! process that hosts the driver, so a call to them crosses no Mach hop
//! after the caller's own.
//!
//! [`LocalProcess`] plays libbinder's `ProcessState` and `IPCThreadState`
//! over [`Driver`] directly: host threads are its binder threads (each with
//! its own driver thread id), guest addresses are host addresses, and the
//! receive buffer is heap memory. It serves [`Service`]s as nodes, calls
//! other processes' nodes, holds references to them and learns of their
//! death, following the protocol as libbinder uses it.
//!
//! Its nodes accept file descriptors, as libbinder's do: they are closed
//! after the call, which may take a file it keeps ([`LocalProcess::file`]),
//! and a call that carries some to a service that takes none fails as the
//! driver fails it for a node that does not accept them. Replies may carry
//! fds too (`TF_ACCEPT_FDS`, as libbinder asks), closed with the reply.
//! The files of a parcel this process sends get fds for the send, closed
//! once the driver has taken them, as a libbinder parcel owns the fds it
//! writes.

use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, Weak};

use aim_binder_driver::uapi::*;
use aim_binder_driver::{
    Credentials, Device, Driver, Errno, File, GuestProcess, HeapReceiveMemory, ProcHandle, errno,
};

use crate::parcel::{
    Binder, DEAD_OBJECT, FAILED_TRANSACTION, OK, Parcel, Reader, StatusCode, UNKNOWN_TRANSACTION,
};

mod process;

#[cfg(test)]
use process::Until;

/// libbinder's `BINDER_VM_SIZE` with 16 KiB pages.
const VM_SIZE: usize = 1024 * 1024 - 2 * 16 * 1024;
/// libbinder's `DEFAULT_MAX_BINDER_THREADS`.
const MAX_THREADS: u32 = 15;
const READ_SIZE: usize = 4096;

/// Intrinsic libbinder transactions, dispatched before service AIDL bodies.
const INTERFACE_TRANSACTION: u32 = u32::from_be_bytes(*b"_NTF");
const PING_TRANSACTION: u32 = u32::from_be_bytes(*b"_PNG");
/// `IBinder.DUMP_TRANSACTION`: every binder takes its output's descriptor
/// (`Binder.onTransact`), whatever its other calls accept.
pub const DUMP_TRANSACTION: u32 = u32::from_be_bytes(*b"_DMP");
const DEBUG_PID_TRANSACTION: u32 = u32::from_be_bytes(*b"_PID");

/// BBinder::transact writes its owning process PID directly, without an
/// exception header, interface token or caller permission check.
fn debug_pid_reply(pid: i32) -> Parcel {
    let mut reply = Parcel::new();
    reply.write_i32(pid);
    reply
}

/// What a service answers a call with: the reply, or a status that the
/// caller receives instead of one (`TF_STATUS_CODE`).
pub type Reply = Result<Parcel, StatusCode>;

/// A binder node served on the host.
pub trait Service: Send + Sync + std::any::Any {
    /// Its interface descriptor (`INTERFACE_TRANSACTION`).
    fn descriptor(&self) -> &str;
    /// A plain Binder has no attached interface descriptor.
    fn has_descriptor(&self) -> bool {
        true
    }
    /// Handles one call; a one-way call's reply is dropped.
    fn transact(&self, call: &mut Call<'_>) -> Reply;
    /// Whether its calls may carry file descriptors (closed after the
    /// call).
    fn accepts_fds(&self) -> bool {
        false
    }
}

/// An incoming call, with the caller's identity from the driver.
pub struct Call<'a> {
    pub code: u32,
    pub flags: u32,
    pub sender_pid: i32,
    pub sender_euid: u32,
    pub data: Reader<'a>,
}

impl Call<'_> {
    pub fn is_oneway(&self) -> bool {
        self.flags & TF_ONE_WAY != 0
    }
}

/// Driver thread ids of this process's host threads.
static NEXT_TID: AtomicI32 = AtomicI32::new(1);

thread_local! {
    static THREAD: ThreadState = ThreadState::new();
}

/// A host thread's binder identity; on exit it leaves every process it
/// used (`BINDER_THREAD_EXIT`, as `IPCThreadState`'s destructor does).
struct ThreadState {
    tid: i32,
    joined: RefCell<Vec<Joined>>,
}

/// A process the thread used, with the returns it read from it but has
/// not handled yet (`IPCThreadState::mIn`): a wait ends at its result and
/// leaves what follows for the thread's next wait.
struct Joined {
    process: Weak<LocalProcess>,
    input: VecDeque<DriverReturn>,
}

/// Keep decoded returns inline. A callback can reenter the same queue,
/// so no borrow of the queue or the read buffer survives dispatch.
enum DriverReturn {
    Call(TransactionData),
    Reply(TransactionData),
    Reference(u32, [u8; PTR_COOKIE_SIZE]),
    Death(u64),
    Command(u32),
}

impl ThreadState {
    fn new() -> Self {
        Self {
            tid: NEXT_TID.fetch_add(1, Ordering::Relaxed),
            joined: RefCell::new(Vec::new()),
        }
    }

    fn join(&self, process: &LocalProcess) -> i32 {
        let mut joined = self.joined.borrow_mut();
        if !joined.iter().any(|j| j.process.ptr_eq(&process.this)) {
            joined.push(Joined {
                process: process.this.clone(),
                input: VecDeque::new(),
            });
        }
        self.tid
    }
}

impl Drop for ThreadState {
    fn drop(&mut self) {
        for process in self
            .joined
            .borrow()
            .iter()
            .filter_map(|j| j.process.upgrade())
        {
            let mut arg = [0u8; 4];
            let _ = process.ioctl(self.tid, BINDER_THREAD_EXIT, &mut arg);
        }
    }
}

#[derive(Default)]
struct FileTable {
    files: HashMap<u32, File>,
    next: u32,
}

impl FileTable {
    fn install(&mut self, file: File) -> u32 {
        let fd = self.next;
        self.next += 1;
        self.files.insert(fd, file);
        fd
    }
}

/// The process as the driver sees it in one ioctl: its memory is this
/// address space.
struct Local<'a> {
    files: &'a Mutex<FileTable>,
}

impl GuestProcess for Local<'_> {
    fn copy_from_user(&mut self, address: u64, out: &mut [u8]) -> Result<(), Errno> {
        if out.is_empty() {
            return Ok(());
        }
        if address == 0 {
            return Err(errno::EFAULT);
        }
        // SAFETY: the driver reads only what this process handed it: its
        // command buffer and the parcels it sends, alive for the ioctl.
        unsafe { std::ptr::copy_nonoverlapping(address as *const u8, out.as_mut_ptr(), out.len()) };
        Ok(())
    }

    fn copy_to_user(&mut self, address: u64, data: &[u8]) -> Result<(), Errno> {
        if data.is_empty() {
            return Ok(());
        }
        if address == 0 {
            return Err(errno::EFAULT);
        }
        // SAFETY: as above: the read buffer and argument of this ioctl.
        unsafe { std::ptr::copy_nonoverlapping(data.as_ptr(), address as *mut u8, data.len()) };
        Ok(())
    }

    fn get_file(&mut self, fd: u32) -> Result<File, Errno> {
        let table = self.files.lock().unwrap();
        table.files.get(&fd).cloned().ok_or(errno::EBADF)
    }

    fn install_file(&mut self, file: File) -> Result<u32, Errno> {
        Ok(self.files.lock().unwrap().install(file))
    }

    fn close_fd(&mut self, fd: u32) {
        self.files.lock().unwrap().files.remove(&fd);
    }
}

pub struct LocalProcess {
    driver: Arc<Driver>,
    handle: ProcHandle,
    credentials: Credentials,
    services: Mutex<HashMap<u64, Arc<dyn Service>>>,
    /// The weak references the driver reports to each node held only by
    /// them ([`LocalProcess::add_callback`]).
    callbacks: Mutex<HashMap<u64, u32>>,
    deaths: Mutex<HashMap<u64, Box<dyn FnOnce() + Send>>>,
    next_cookie: AtomicU64,
    files: Mutex<FileTable>,
    this: Weak<LocalProcess>,
    _memory: Arc<HeapReceiveMemory>,
    stopping: AtomicBool,
    loopers: Mutex<Loopers>,
    stopped: Condvar,
}

#[derive(Default)]
struct Loopers {
    workers: Vec<std::thread::JoinHandle<()>>,
    ids: Vec<std::thread::ThreadId>,
    tids: Vec<i32>,
    owner: Option<std::thread::ThreadId>,
    finished: bool,
    failed: bool,
}

/// A received reply; its buffer goes back to the driver when dropped.
pub struct Received {
    process: Arc<LocalProcess>,
    buffer: u64,
    data: std::borrow::Cow<'static, [u8]>,
    objects: Vec<u64>,
    owned_fds: Vec<u32>,
    _keepers: crate::parcel::Keepers,
}

impl Received {
    pub fn reader(&self) -> Reader<'_> {
        Reader::new(&self.data, &self.objects)
    }

    /// Copy a received payload for another outgoing transaction while retaining
    /// its Binder objects, file descriptors and receive buffer until consumption.
    pub fn into_parcel(self) -> Parcel {
        let mut parcel = Parcel::new();
        parcel.write_raw(&self.data, &self.objects);
        parcel.keep_alive(Arc::new(self));
        parcel
    }

    /// Append the payload from `start` to its end to `parcel`, its Binder
    /// objects and file descriptors with it, as [`Received::into_parcel`]
    /// does for the whole payload.
    pub fn append_from(self, start: usize, parcel: &mut Parcel) -> Result<(), StatusCode> {
        if start > self.data.len() || start % 4 != 0 {
            return Err(crate::parcel::BAD_VALUE);
        }
        let objects: Vec<u64> = self
            .objects
            .iter()
            .filter(|&&at| at >= start as u64)
            .map(|at| at - start as u64)
            .collect();
        if self
            .objects
            .iter()
            .any(|&at| at < start as u64 && at + 24 > start as u64)
        {
            return Err(crate::parcel::BAD_VALUE);
        }
        parcel.write_raw(&self.data[start..], &objects);
        parcel.keep_alive(Arc::new(self));
        Ok(())
    }

    /// A node of the process that received this reply, as a reply carries
    /// it when the process answered itself.
    pub fn local_service(&self, ptr: u64) -> Option<LocalService> {
        self.process.local_service(ptr)
    }

    /// Retain a remote node in the process that received this reply.
    pub fn retain_remote_binder(&self, binder: Binder) -> Result<Strong, StatusCode> {
        match binder {
            Binder::Handle(handle) => Ok(self.process.strong(handle)),
            _ => Err(crate::parcel::BAD_VALUE),
        }
    }
}

impl Drop for Received {
    fn drop(&mut self) {
        self.process.close(std::mem::take(&mut self.owned_fds));
        if self.buffer != 0 {
            self.process
                .close(self.process.received_fds(&self.data, &self.objects));
            let mut out = Commands::default();
            out.u32(BC_FREE_BUFFER).u64(self.buffer);
            self.process.write(&out.0);
        }
    }
}

thread_local! {
    static CALLER: std::cell::Cell<Option<(i32, u32)>> = const { std::cell::Cell::new(None) };
    static AUTHENTICATED_INBOUND: std::cell::Cell<Option<(ProcHandle, u64)>> = const { std::cell::Cell::new(None) };
}

struct AuthenticatedInbound(Option<(ProcHandle, u64)>);
impl AuthenticatedInbound {
    fn enter(process: ProcHandle, buffer: u64) -> Self {
        Self(AUTHENTICATED_INBOUND.replace(Some((process, buffer))))
    }
}
impl Drop for AuthenticatedInbound {
    fn drop(&mut self) {
        AUTHENTICATED_INBOUND.set(self.0);
    }
}

struct CallingIdentity(Option<(i32, u32)>);
impl CallingIdentity {
    fn enter(pid: i32, uid: u32) -> Self {
        Self(CALLER.replace(Some((pid, uid))))
    }
}
impl Drop for CallingIdentity {
    fn drop(&mut self) {
        CALLER.set(self.0);
    }
}

/// `Binder.clearCallingIdentity`: until the guard is dropped, this thread's
/// calls to this process's own services come from the process itself.
pub fn clear_calling_identity() -> ClearedIdentity {
    ClearedIdentity {
        _restore: CallingIdentity(CALLER.replace(None)),
    }
}

/// The caller `clear_calling_identity` restores when dropped.
pub struct ClearedIdentity {
    _restore: CallingIdentity,
}

/// A retained node of this process, dispatched like libbinder's BBinder.
pub struct LocalService {
    process: Arc<LocalProcess>,
    service: Arc<dyn Service>,
}
impl LocalService {
    /// Whether this node implements the concrete local service `T`.
    pub fn is<T: Service>(&self) -> bool {
        self.service.as_ref().type_id() == std::any::TypeId::of::<T>()
    }

    pub fn transact(&self, code: u32, data: &Parcel, oneway: bool) -> Result<Received, StatusCode> {
        if self.process.stopping.load(Ordering::Acquire) {
            return Err(DEAD_OBJECT);
        }
        let request = self.process.owned_reply(data);
        if !request.owned_fds.is_empty() && !self.service.accepts_fds() && code != DUMP_TRANSACTION
        {
            return Err(FAILED_TRANSACTION);
        }
        let (pid, uid) = CALLER
            .get()
            .unwrap_or((self.process.credentials.pid, self.process.credentials.euid));
        let _identity = CallingIdentity::enter(pid, uid);
        let mut call = Call {
            code,
            flags: TF_ACCEPT_FDS | if oneway { TF_ONE_WAY } else { 0 },
            sender_pid: pid,
            sender_euid: uid,
            data: request.reader(),
        };
        let reply = match code {
            INTERFACE_TRANSACTION => {
                let mut reply = Parcel::new();
                reply.write_string16(
                    self.service
                        .has_descriptor()
                        .then(|| self.service.descriptor()),
                );
                Ok(reply)
            }
            PING_TRANSACTION => Ok(Parcel::new()),
            DEBUG_PID_TRANSACTION => Ok(debug_pid_reply(self.process.credentials.pid)),
            _ => self.service.transact(&mut call),
        }?;
        if oneway {
            Ok(self.process.owned_reply(&Parcel::new()))
        } else {
            Ok(self.process.owned_reply(&reply))
        }
    }
}

/// A strong reference to another process's node, released when dropped.
pub struct Strong {
    process: Arc<LocalProcess>,
    pub handle: u32,
}

impl Strong {
    pub fn binder(&self) -> Binder {
        Binder::Handle(self.handle)
    }

    pub fn transact(&self, code: u32, data: &Parcel, oneway: bool) -> Result<Received, StatusCode> {
        self.process.transact(self.handle, code, data, oneway)
    }
}

impl Drop for Strong {
    fn drop(&mut self) {
        let mut out = Commands::default();
        out.u32(BC_RELEASE).u32(self.handle);
        out.u32(BC_DECREFS).u32(self.handle);
        self.process.write(&out.0);
    }
}

#[derive(Default)]
struct Commands(Vec<u8>);

impl Commands {
    fn u32(&mut self, v: u32) -> &mut Self {
        self.0.extend_from_slice(&v.to_le_bytes());
        self
    }
    fn u64(&mut self, v: u64) -> &mut Self {
        self.0.extend_from_slice(&v.to_le_bytes());
        self
    }
    fn bytes(&mut self, v: &[u8]) -> &mut Self {
        self.0.extend_from_slice(v);
        self
    }
}

#[cfg(test)]
mod tests;
