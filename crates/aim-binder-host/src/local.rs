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
    ClearedIdentity(CallingIdentity(CALLER.replace(None)))
}

/// The caller `clear_calling_identity` restores when dropped.
pub struct ClearedIdentity(CallingIdentity);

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

/// What a thread waits for in [`LocalProcess::wait`].
#[derive(Clone, Copy, PartialEq, Eq)]
enum Until {
    /// A looper: never returns.
    Forever,
    /// `BR_TRANSACTION_COMPLETE` (a one-way call or a reply went out).
    Complete,
    /// `BR_REPLY`.
    Reply,
}

impl LocalProcess {
    /// Opens `device` as a process with `credentials` (`ProcessState`).
    pub fn open(driver: &Arc<Driver>, device: Device, credentials: Credentials) -> Arc<Self> {
        let handle = driver.open(device, credentials.clone());
        let memory = HeapReceiveMemory::new(VM_SIZE);
        let process = Arc::new_cyclic(|this| Self {
            driver: driver.clone(),
            handle,
            credentials,
            services: Mutex::new(HashMap::new()),
            callbacks: Mutex::new(HashMap::new()),
            deaths: Mutex::new(HashMap::new()),
            next_cookie: AtomicU64::new(1),
            files: Mutex::new(FileTable {
                files: HashMap::new(),
                next: 3,
            }),
            this: this.clone(),
            _memory: memory.clone(),
            stopping: AtomicBool::new(false),
            loopers: Mutex::new(Loopers::default()),
            stopped: Condvar::new(),
        });
        let tid = process.tid();
        process
            .ioctl(tid, BINDER_SET_MAX_THREADS, &mut MAX_THREADS.to_le_bytes())
            .expect("BINDER_SET_MAX_THREADS");
        driver
            .mmap(handle, memory.address(), VM_SIZE, false, memory)
            .expect("binder mmap");
        process
    }

    /// `ProcessState::setThreadPoolMaxThreadCount`.
    pub fn set_max_threads(&self, threads: u32) {
        self.ioctl(
            self.tid(),
            BINDER_SET_MAX_THREADS,
            &mut threads.to_le_bytes(),
        )
        .expect("BINDER_SET_MAX_THREADS");
    }

    fn arc(&self) -> Arc<Self> {
        self.this.upgrade().expect("a live process")
    }

    /// This thread's driver thread id, registering it for its exit.
    fn tid(&self) -> i32 {
        THREAD.with(|t| t.join(self))
    }

    /// This thread's queue of unhandled returns from this process.
    fn input<R>(&self, f: impl FnOnce(&mut VecDeque<DriverReturn>) -> R) -> R {
        self.tid();
        THREAD.with(|t| {
            let mut joined = t.joined.borrow_mut();
            let joined = joined.iter_mut().find(|j| j.process.ptr_eq(&self.this));
            f(&mut joined.unwrap().input)
        })
    }

    fn ioctl(&self, tid: i32, cmd: u32, arg: &mut [u8]) -> Result<(), Errno> {
        let mut local = Local { files: &self.files };
        self.driver.ioctl(self.handle, tid, cmd, arg, &mut local)
    }

    /// One `BINDER_WRITE_READ`: returns what was consumed and read.
    fn talk(&self, write: &[u8], read: &mut [u8]) -> Result<(usize, usize), Errno> {
        self.talk_on(self.tid(), write, read)
    }

    fn talk_on(&self, tid: i32, write: &[u8], read: &mut [u8]) -> Result<(usize, usize), Errno> {
        let bwr = WriteRead {
            write_size: write.len() as u64,
            write_consumed: 0,
            write_buffer: write.as_ptr() as u64,
            read_size: read.len() as u64,
            read_consumed: 0,
            read_buffer: read.as_mut_ptr() as u64,
        };
        let mut arg = bwr.encode();
        loop {
            match self.ioctl(tid, BINDER_WRITE_READ, &mut arg) {
                Err(errno::EINTR) if !self.stopping.load(Ordering::Acquire) => continue,
                Err(e) => return Err(e),
                Ok(()) => {
                    let bwr = WriteRead::decode(&arg);
                    return Ok((bwr.write_consumed as usize, bwr.read_consumed as usize));
                }
            }
        }
    }

    /// Commands that need no answer (reference counts, freed buffers).
    fn write(&self, commands: &[u8]) {
        match THREAD.try_with(|t| t.join(self)) {
            Ok(tid) => {
                let _ = self.talk_on(tid, commands, &mut []);
            }
            Err(_) => {
                // Strong/Received can outlive THREAD in another TLS slot.
                // Their commands still need sending; own this temporary
                // driver thread through its BINDER_THREAD_EXIT.
                let thread = ThreadState::new();
                let _ = self.talk_on(thread.join(self), commands, &mut []);
            }
        }
    }

    /// This native Binder process's guest PID.
    pub fn pid(&self) -> i32 {
        self.credentials.pid
    }

    /// Its open binder file description, for the driver's own calls.
    pub fn proc_handle(&self) -> ProcHandle {
        self.handle
    }

    /// Serves `service` as a node; the binder to hand out for it. The node
    /// lives as long as the process.
    pub fn add_service(&self, service: Arc<dyn Service>) -> Binder {
        let ptr = self.next_cookie.fetch_add(1, Ordering::Relaxed) << 4;
        self.services.lock().unwrap().insert(ptr, service);
        Binder::Local(ptr)
    }

    /// Serves `service` as a node held only by the references other
    /// processes take to it (a callback handed out with one call): it goes
    /// when the driver reports the last one gone (`BR_DECREFS`), as a
    /// `BBinder` no one else holds does. One never sent is kept.
    pub fn add_callback(&self, service: Arc<dyn Service>) -> Binder {
        let binder = self.add_service(service);
        if let Binder::Local(ptr) = binder {
            self.callbacks.lock().unwrap().insert(ptr, 0);
        }
        binder
    }

    /// Stops serving callback node `binder` now unless the driver
    /// reported a reference to it, as when the call that was to send it
    /// failed; a referenced one still goes with its last reference.
    pub fn drop_callback(&self, binder: Binder) {
        let Binder::Local(ptr) = binder else {
            return;
        };
        let mut callbacks = self.callbacks.lock().unwrap();
        if callbacks.get(&ptr) != Some(&0) {
            return;
        }
        callbacks.remove(&ptr);
        drop(callbacks);
        let service = self.services.lock().unwrap().remove(&ptr);
        drop(service);
    }

    /// The driver's weak references to callback node `ptr` changed by
    /// `delta` (`BR_INCREFS`, `BR_DECREFS`); the last one releases it.
    fn callback_refs(&self, ptr: u64, delta: i32) {
        let mut callbacks = self.callbacks.lock().unwrap();
        let Some(refs) = callbacks.get_mut(&ptr) else {
            return;
        };
        *refs = refs.saturating_add_signed(delta);
        if *refs == 0 && delta < 0 {
            callbacks.remove(&ptr);
            drop(callbacks);
            // Dropped outside the lock: a service's drop may call back.
            let service = self.services.lock().unwrap().remove(&ptr);
            drop(service);
        }
    }

    /// Retain a local object returned by the driver to its owning process.
    pub fn local_service(&self, ptr: u64) -> Option<LocalService> {
        let service = self.services.lock().unwrap().get(&ptr).cloned()?;
        Some(LocalService {
            process: self.arc(),
            service,
        })
    }

    fn owned_reply(&self, parcel: &Parcel) -> Received {
        let (bytes, owned_fds) = self.install_files(parcel);
        Received {
            process: self.arc(),
            buffer: 0,
            data: bytes.into_owned().into(),
            objects: parcel.objects().to_vec(),
            owned_fds,
            _keepers: parcel.keepers(),
        }
    }

    /// Starts the thread pool: one looper now, more as the driver asks.
    pub fn start(&self) {
        self.spawn_looper(false);
    }

    fn spawn_looper(&self, registered: bool) {
        let mut loopers = self.loopers.lock().unwrap();
        if self.stopping.load(Ordering::Acquire) {
            return;
        }
        let process = self.arc();
        if let Ok(worker) = std::thread::Builder::new()
            .name("binder-local".into())
            .spawn(move || {
                let mut out = Commands::default();
                out.u32(if registered {
                    BC_REGISTER_LOOPER
                } else {
                    BC_ENTER_LOOPER
                });
                // Register before publishing the tid: interrupt must find a
                // driver thread even if shutdown precedes its first read.
                process.write(&out.0);
                out.0.clear();
                {
                    let mut loopers = process.loopers.lock().unwrap();
                    if process.stopping.load(Ordering::Acquire) {
                        return;
                    }
                    loopers.tids.push(process.tid());
                }
                let _ = process.wait(&mut out.0, Until::Forever);
            })
        {
            loopers.ids.push(worker.thread().id());
            loopers.workers.push(worker);
        }
    }

    /// Stop this native Binder process and release its owned keepers (#1266).
    /// Borrowed transaction buffers remain mapped until their receivers drop.
    pub fn shutdown(&self) -> std::io::Result<()> {
        let current = std::thread::current().id();
        let mut loopers = self.loopers.lock().unwrap();
        if loopers.ids.contains(&current) || loopers.owner == Some(current) {
            return Err(std::io::Error::from_raw_os_error(libc::EDEADLK));
        }
        while self.stopping.load(Ordering::Acquire) && !loopers.finished {
            loopers = self.stopped.wait(loopers).unwrap();
        }
        if loopers.finished {
            return if loopers.failed {
                Err(std::io::Error::other("native Binder looper panicked"))
            } else {
                Ok(())
            };
        }
        self.stopping.store(true, Ordering::Release);
        loopers.owner = Some(current);
        let workers = std::mem::take(&mut loopers.workers);
        let tids = std::mem::take(&mut loopers.tids);
        drop(loopers);
        for tid in tids {
            self.driver.interrupt(self.handle, tid);
        }
        let mut failed = false;
        for worker in workers {
            failed |= worker.join().is_err();
        }
        // Release only after callbacks finish; release invalidates the
        // driver's receive allocator while callbacks may still read it.
        self.driver.release(self.handle);
        let services = std::mem::take(&mut *self.services.lock().unwrap());
        let files = std::mem::take(&mut self.files.lock().unwrap().files);
        let deaths = std::mem::take(&mut *self.deaths.lock().unwrap());
        drop((services, files, deaths));
        let mut loopers = self.loopers.lock().unwrap();
        loopers.failed = failed;
        loopers.finished = true;
        loopers.owner = None;
        loopers.ids.clear();
        self.stopped.notify_all();
        if failed {
            Err(std::io::Error::other("native Binder looper panicked"))
        } else {
            Ok(())
        }
    }

    /// Takes a strong reference to a received handle, so that it outlives
    /// the buffer it came in (`BpBinder`).
    pub fn strong(&self, handle: u32) -> Strong {
        let mut out = Commands::default();
        out.u32(BC_INCREFS).u32(handle);
        out.u32(BC_ACQUIRE).u32(handle);
        self.write(&out.0);
        Strong {
            process: self.arc(),
            handle,
        }
    }

    /// Calls `on_death` once when `strong`'s process dies; the returned
    /// cookie clears it ([`LocalProcess::clear_death`]).
    pub fn link_to_death(&self, strong: &Strong, on_death: Box<dyn FnOnce() + Send>) -> u64 {
        let cookie = self.next_cookie.fetch_add(1, Ordering::Relaxed);
        self.deaths.lock().unwrap().insert(cookie, on_death);
        let mut out = Commands::default();
        out.u32(BC_REQUEST_DEATH_NOTIFICATION)
            .u32(strong.handle)
            .u64(cookie);
        self.write(&out.0);
        cookie
    }

    pub fn clear_death(&self, strong: &Strong, cookie: u64) {
        let removed = { self.deaths.lock().unwrap().remove(&cookie) };
        if removed.is_some() {
            let mut out = Commands::default();
            out.u32(BC_CLEAR_DEATH_NOTIFICATION)
                .u32(strong.handle)
                .u64(cookie);
            self.write(&out.0);
        }
    }

    /// Calls `code` on `handle` (0 is the context manager) and waits for
    /// the reply, serving calls routed to this thread meanwhile.
    pub fn transact(
        &self,
        handle: u32,
        code: u32,
        data: &Parcel,
        oneway: bool,
    ) -> Result<Received, StatusCode> {
        self.transact_inner(handle, code, data, oneway, false)
    }

    /// Calls an original owner as the authenticated inbound Binder caller.
    /// The driver verifies the live incoming transaction; no UID/PID is accepted.
    /// Identity of this process's live driver-dispatched inbound call. Local
    /// synthetic calls and another process's dispatch do not establish provenance.
    pub fn authenticated_inbound_identity(&self) -> Option<(i32, u32)> {
        AUTHENTICATED_INBOUND
            .get()
            .filter(|(process, _)| *process == self.handle)
            .and_then(|_| CALLER.get())
    }

    pub fn transact_preserving_inbound(
        &self,
        handle: u32,
        code: u32,
        data: &Parcel,
    ) -> Result<Received, StatusCode> {
        self.transact_inner(handle, code, data, false, true)
    }

    fn transact_inner(
        &self,
        handle: u32,
        code: u32,
        data: &Parcel,
        oneway: bool,
        forward: bool,
    ) -> Result<Received, StatusCode> {
        let (bytes, fds) = self.install_files(data);
        let tr = TransactionData {
            target: u64::from(handle),
            cookie: 0,
            code,
            flags: TF_ACCEPT_FDS | if oneway { TF_ONE_WAY } else { 0 },
            sender_pid: 0,
            sender_euid: 0,
            data_size: bytes.len() as u64,
            offsets_size: 8 * data.objects().len() as u64,
            buffer: bytes.as_ptr() as u64,
            offsets: data.objects().as_ptr() as u64,
        };
        let mut out = Commands::default();
        if forward {
            let inbound = AUTHENTICATED_INBOUND
                .get()
                .filter(|(process, _)| *process == self.handle)
                .ok_or(FAILED_TRANSACTION);
            let result = inbound.and_then(|(_, buffer)| {
                let mut local = Local { files: &self.files };
                self.driver
                    .forward_inbound_transaction(self.handle, self.tid(), buffer, &tr, &mut local)
                    .map_err(|_| FAILED_TRANSACTION)
            });
            if let Err(error) = result {
                self.close(fds);
                return Err(error);
            }
        } else {
            out.u32(BC_TRANSACTION).bytes(&tr.encode());
        }
        let reply = self.wait(
            &mut out.0,
            if oneway {
                Until::Complete
            } else {
                Until::Reply
            },
        );
        self.close(fds);
        let reply = reply?;
        let Some(tr) = reply else {
            return Ok(Received {
                process: self.arc(),
                buffer: 0,
                data: (&[][..]).into(),
                objects: Vec::new(),
                owned_fds: Vec::new(),
                _keepers: Default::default(),
            });
        };
        // SAFETY: the driver wrote the reply into the receive buffer at
        // `tr.buffer`, which stays allocated until BC_FREE_BUFFER.
        let data: &'static [u8] =
            unsafe { std::slice::from_raw_parts(tr.buffer as *const u8, tr.data_size as usize) };
        let objects = self.offsets(&tr);
        let received = Received {
            process: self.arc(),
            buffer: tr.buffer,
            data: data.into(),
            objects,
            owned_fds: Vec::new(),
            _keepers: Default::default(),
        };
        if tr.flags & TF_STATUS_CODE != 0 {
            let status = data.get(..4).map_or(FAILED_TRANSACTION, |s| {
                i32::from_le_bytes(s.try_into().unwrap())
            });
            if status != OK {
                return Err(status);
            }
        }
        Ok(received)
    }

    fn offsets(&self, tr: &TransactionData) -> Vec<u64> {
        (0..tr.offsets_size as usize / 8)
            .map(|i| {
                // SAFETY: the offsets array of a received buffer.
                unsafe { (tr.offsets as *const u64).add(i).read_unaligned() }
            })
            .collect()
    }

    /// `waitForResponse` and `executeCommand`: handles the thread's
    /// returns one at a time, talking to the driver (and sending `out`)
    /// when it has none, until `until`. A failed call ends any wait but a
    /// looper's.
    fn wait(&self, out: &mut Vec<u8>, until: Until) -> Result<Option<TransactionData>, StatusCode> {
        loop {
            if self.stopping.load(Ordering::Acquire) {
                return Err(DEAD_OBJECT);
            }
            let Some(item) = self.input(|input| input.pop_front()) else {
                self.read(out).map_err(|e| -e)?;
                continue;
            };
            match (item, until) {
                (DriverReturn::Command(BR_TRANSACTION_COMPLETE), Until::Complete) => {
                    return Ok(None);
                }
                (DriverReturn::Reply(tr), Until::Reply) => return Ok(Some(tr)),
                (DriverReturn::Command(BR_DEAD_REPLY), Until::Complete | Until::Reply) => {
                    return Err(DEAD_OBJECT);
                }
                (
                    DriverReturn::Command(BR_FAILED_REPLY | BR_FROZEN_REPLY),
                    Until::Complete | Until::Reply,
                ) => return Err(FAILED_TRANSACTION),
                (item, _) => self.execute_command(item, out),
            }
        }
    }

    /// Writes `out` and queues what the driver returns.
    fn read(&self, out: &mut Vec<u8>) -> Result<(), Errno> {
        let mut read = [0u8; READ_SIZE];
        let (consumed, n) = self.talk(out, &mut read)?;
        out.drain(..consumed);
        self.input(|input| {
            let mut at = 0;
            while at + 4 <= n {
                let cmd = u32::from_le_bytes(read[at..at + 4].try_into().unwrap());
                at += 4;
                let payload = &read[at..at + ioc_size(cmd)];
                at += payload.len();
                input.push_back(match cmd {
                    BR_NOOP => continue,
                    BR_TRANSACTION | BR_TRANSACTION_SEC_CTX => {
                        DriverReturn::Call(TransactionData::decode(payload))
                    }
                    BR_REPLY => DriverReturn::Reply(TransactionData::decode(payload)),
                    BR_DECREFS | BR_INCREFS | BR_ACQUIRE => {
                        DriverReturn::Reference(cmd, payload.try_into().unwrap())
                    }
                    BR_DEAD_BINDER => {
                        DriverReturn::Death(u64::from_le_bytes(payload.try_into().unwrap()))
                    }
                    _ => DriverReturn::Command(cmd),
                });
            }
        });
        Ok(())
    }

    fn execute_command(&self, item: DriverReturn, out: &mut Vec<u8>) {
        match item {
            DriverReturn::Call(tr) => self.execute(tr, out),
            DriverReturn::Reference(cmd, payload) => {
                let ptr = u64::from_le_bytes(payload[..8].try_into().unwrap());
                if cmd == BR_DECREFS {
                    self.callback_refs(ptr, -1);
                    return;
                }
                let done = if cmd == BR_INCREFS {
                    self.callback_refs(ptr, 1);
                    BC_INCREFS_DONE
                } else {
                    BC_ACQUIRE_DONE
                };
                out.extend_from_slice(&done.to_le_bytes());
                out.extend_from_slice(&payload);
            }
            DriverReturn::Death(cookie) => {
                let on_death = { self.deaths.lock().unwrap().remove(&cookie) };
                if let Some(on_death) = on_death {
                    on_death();
                }
                out.extend_from_slice(&BC_DEAD_BINDER_DONE.to_le_bytes());
                out.extend_from_slice(&cookie.to_le_bytes());
            }
            DriverReturn::Command(BR_SPAWN_LOOPER) => self.spawn_looper(true),
            _ => {} // OK, RELEASE, death cleared, a looper's results
        }
    }

    /// The file behind `fd` of a call or reply being read, to keep past
    /// its close.
    pub fn file(&self, fd: u32) -> Option<File> {
        self.files.lock().unwrap().files.get(&fd).cloned()
    }

    /// `parcel`'s bytes with an fd of this process in each fd object, and
    /// those fds, to close once the driver has taken the files.
    fn install_files<'p>(&self, parcel: &'p Parcel) -> (std::borrow::Cow<'p, [u8]>, Vec<u32>) {
        if parcel.files().is_empty() {
            return (parcel.data().into(), Vec::new());
        }
        let mut bytes = parcel.data().to_vec();
        let mut fds = Vec::new();
        let mut table = self.files.lock().unwrap();
        for (at, file) in parcel.files() {
            let fd = table.install(file.clone());
            // flat_binder_object.handle, which holds the fd.
            let at = *at as usize + 8;
            bytes[at..at + 4].copy_from_slice(&fd.to_le_bytes());
            fds.push(fd);
        }
        (bytes.into(), fds)
    }

    fn close(&self, fds: Vec<u32>) {
        if fds.is_empty() {
            return;
        }
        let mut files = self.files.lock().unwrap();
        for fd in fds {
            files.files.remove(&fd);
        }
    }

    /// The file descriptors the driver installed for a received call:
    /// its fd objects and the fds of its fd arrays.
    fn received_fds(&self, data: &[u8], objects: &[u64]) -> Vec<u32> {
        let u32_at = |at: usize| u32::from_le_bytes(data[at..at + 4].try_into().unwrap());
        let mut fds = Vec::new();
        for &at in objects {
            let at = at as usize;
            match u32_at(at) {
                BINDER_TYPE_FD => fds.push(u32_at(at + 8)),
                BINDER_TYPE_FDA => {
                    let array = FdArrayObject::decode(&data[at..at + FD_ARRAY_OBJECT_SIZE]);
                    let parent = objects[array.parent as usize] as usize;
                    let parent = BufferObject::decode(&data[parent..parent + BUFFER_OBJECT_SIZE]);
                    let base = (parent.buffer + array.parent_offset) as *const u32;
                    for i in 0..array.num_fds as usize {
                        // SAFETY: the driver placed the parent buffer, with
                        // the array's fds, in this call's receive buffer.
                        fds.push(unsafe { base.add(i).read_unaligned() });
                    }
                }
                _ => {}
            }
        }
        fds
    }

    /// Serves one incoming call and sends its reply.
    fn execute(&self, tr: TransactionData, out: &mut Vec<u8>) {
        // SAFETY: the call's data in the receive buffer, alive until the
        // BC_FREE_BUFFER queued below.
        let data =
            unsafe { std::slice::from_raw_parts(tr.buffer as *const u8, tr.data_size as usize) };
        let objects = self.offsets(&tr);
        let service = self.services.lock().unwrap().get(&tr.cookie).cloned();
        let mut call = Call {
            code: tr.code,
            flags: tr.flags,
            sender_pid: tr.sender_pid,
            sender_euid: tr.sender_euid,
            data: Reader::new(data, &objects),
        };
        let fds = self.received_fds(data, &objects);
        let _identity = CallingIdentity::enter(tr.sender_pid, tr.sender_euid);
        let _inbound = AuthenticatedInbound::enter(self.handle, tr.buffer);
        let reply = match (&service, tr.code) {
            (None, _) => Err(UNKNOWN_TRANSACTION),
            (Some(s), code) if !fds.is_empty() && !s.accepts_fds() && code != DUMP_TRANSACTION => {
                Err(FAILED_TRANSACTION)
            }
            (Some(s), INTERFACE_TRANSACTION) => {
                let mut p = Parcel::new();
                p.write_string16(s.has_descriptor().then(|| s.descriptor()));
                Ok(p)
            }
            (Some(_), PING_TRANSACTION) => Ok(Parcel::new()),
            (Some(_), DEBUG_PID_TRANSACTION) => Ok(debug_pid_reply(self.credentials.pid)),
            // Ops noted for a caller that asks for them go back with the
            // reply (`Binder.execTransactInternal`).
            (Some(s), _) => {
                let collect = tr.flags & crate::appops::FLAG_COLLECT_NOTED_APP_OPS != 0;
                let uid = collect.then_some(tr.sender_euid);
                crate::appops::collecting(uid, || s.transact(&mut call))
            }
        };
        self.close(fds);
        out.extend_from_slice(&BC_FREE_BUFFER.to_le_bytes());
        out.extend_from_slice(&tr.buffer.to_le_bytes());
        if call.is_oneway() {
            return;
        }
        let status;
        let ((bytes, fds), offsets, flags) = match &reply {
            Ok(p) => (self.install_files(p), p.objects(), 0),
            Err(s) => {
                status = s.to_le_bytes();
                (
                    (status.as_slice().into(), Vec::new()),
                    &[][..],
                    TF_STATUS_CODE,
                )
            }
        };
        let tr = TransactionData {
            target: 0,
            cookie: 0,
            code: 0,
            flags,
            sender_pid: 0,
            sender_euid: 0,
            data_size: bytes.len() as u64,
            offsets_size: 8 * offsets.len() as u64,
            buffer: bytes.as_ptr() as u64,
            offsets: offsets.as_ptr() as u64,
        };
        out.extend_from_slice(&BC_REPLY.to_le_bytes());
        out.extend_from_slice(&tr.encode());
        // The reply's bytes must live until the driver copied them.
        let _ = self.wait(out, Until::Complete);
        self.close(fds);
    }
}

#[cfg(test)]
mod tests;
