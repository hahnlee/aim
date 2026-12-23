//! Guest threads: `clone` for threads, thread exit, tids, and the per-thread
//! records other threads reach (signals, futex wakes, timers, scheduling).
//!
//! Each guest thread is a Darwin pthread (ADR 0012, "Platform probes"). Its
//! host stack is the pthread's own; the child resumes the parent's copied
//! registers on the guest stack through the trampoline's exit path, so it
//! starts exactly as Linux starts a clone child and takes pending signals
//! first.
//!
//! The main thread's tid is its pid; other tids come from the namespace's
//! cyclic allocator (`pidns::tids`), below its advertised pid_max.

use parking_lot::RwLock;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, AtomicUsize, Ordering::SeqCst};
use std::sync::{Arc, LazyLock, Mutex};

use super::park::Parker;
use super::sigframe::Cpu;
use super::signal::ThreadSignals;
use crate::context::{self, GuestContext, HostStacks};
use crate::errno::{EAGAIN, EINVAL, ENOSYS, ESRCH};

/// Host stack of a clone thread (the syscall layer runs on it).
const HOST_STACK: usize = 512 << 10;

pub const CLONE_VM: u64 = 0x100;
const CLONE_FS: u64 = 0x200;
const CLONE_FILES: u64 = 0x400;
const CLONE_SIGHAND: u64 = 0x800;
const CLONE_PIDFD: u64 = 0x1000;
const CLONE_PTRACE: u64 = 0x2000;
const CLONE_VFORK: u64 = 0x4000;
const CLONE_PARENT: u64 = 0x8000;
pub const CLONE_THREAD: u64 = 0x1_0000;
const CLONE_SYSVSEM: u64 = 0x4_0000;
const CLONE_SETTLS: u64 = 0x8_0000;
const CLONE_PARENT_SETTID: u64 = 0x10_0000;
const CLONE_CHILD_CLEARTID: u64 = 0x20_0000;
const CLONE_DETACHED: u64 = 0x40_0000;
pub(super) const CLONE_UNTRACED: u64 = 0x80_0000;
const CLONE_CHILD_SETTID: u64 = 0x100_0000;
const CLONE_IO: u64 = 0x8000_0000;
/// What a thread clone may carry besides the exit-signal byte.
const THREAD_FLAGS: u64 = CLONE_VM
    | CLONE_FS
    | CLONE_FILES
    | CLONE_SIGHAND
    | CLONE_THREAD
    | CLONE_SYSVSEM
    | CLONE_SETTLS
    | CLONE_PARENT_SETTID
    | CLONE_CHILD_CLEARTID
    | CLONE_DETACHED
    | CLONE_UNTRACED
    | CLONE_CHILD_SETTID
    | CLONE_IO
    | CLONE_PTRACE
    | CLONE_PARENT;

/// Scheduling attributes Linux keeps per thread.
pub struct Sched {
    pub nice: AtomicI32,
    pub policy: AtomicI32,
    pub priority: AtomicI32,
    /// Another thread changed this one's scheduling: Darwin lets only a
    /// thread set its own QoS, so it applies the change at its next syscall.
    pub host_stale: AtomicBool,
    pub cgroup_min: AtomicI32,
    pub cgroup_max: AtomicI32,
    pub cgroup_fair_max: AtomicI32,
    pub cgroup_io: AtomicI32,
}

pub struct Thread {
    pub tid: i32,
    exiting: AtomicBool,
    reservation: Mutex<Option<super::pidns::tids::Reservation>>,
    /// The host pthread_t; 0 until the thread runs.
    pthread: AtomicUsize,
    cpu_user: AtomicU64,
    cpu_total: AtomicU64,
    ctx: *mut GuestContext,
    pub sig: ThreadSignals,
    pub park: Parker,
    host_wait: AtomicBool,
    pub(super) fork_wait: fork_wait::Wait,
    clear_child_tid: AtomicU64,
    robust_list: AtomicU64,
    pub(super) tagged_addr: AtomicBool,
    slack: AtomicU64,
    default_slack: AtomicU64,
    /// `comm`, as PR_SET_NAME sets it.
    pub name: Mutex<[u8; 16]>,
    pub sched: Sched,
    stacks: Mutex<Option<HostStacks>>,
}

// SAFETY: `ctx` is only dereferenced by the owning thread (and read-only
// through its atomics by others); everything else is synchronized.
unsafe impl Send for Thread {}
// SAFETY: as above.
unsafe impl Sync for Thread {}

impl Thread {
    fn inherit_slack(&self, ns: u64) {
        self.default_slack.store(ns, SeqCst);
        self.slack.store(ns, SeqCst);
    }

    pub(super) fn timer_slack(&self, ns: Option<u64>) -> u64 {
        if let Some(ns) = ns {
            let ns = if ns == 0 {
                self.default_slack.load(SeqCst)
            } else {
                ns
            };
            self.slack.store(ns, SeqCst);
            ns
        } else {
            self.slack.load(SeqCst)
        }
    }

    fn new(
        tid: i32,
        ctx: *mut GuestContext,
        mask: u64,
        reservation: Option<super::pidns::tids::Reservation>,
    ) -> Self {
        Thread {
            tid,
            exiting: AtomicBool::new(false),
            reservation: Mutex::new(reservation),
            pthread: AtomicUsize::new(0),
            cpu_user: AtomicU64::new(0),
            cpu_total: AtomicU64::new(0),
            ctx,
            sig: ThreadSignals::new(mask),
            park: Parker::default(),
            host_wait: AtomicBool::new(false),
            fork_wait: fork_wait::Wait::default(),
            clear_child_tid: AtomicU64::new(0),
            robust_list: AtomicU64::new(0),
            tagged_addr: AtomicBool::new(false),
            slack: AtomicU64::new(50_000),
            default_slack: AtomicU64::new(50_000),
            name: Mutex::new([0; 16]),
            sched: Sched {
                nice: AtomicI32::new(0),
                policy: AtomicI32::new(0),
                priority: AtomicI32::new(0),
                host_stale: AtomicBool::new(false),
                cgroup_min: AtomicI32::new(0),
                cgroup_max: AtomicI32::new(libc::qos_class_t::QOS_CLASS_USER_INTERACTIVE as i32),
                cgroup_fair_max: AtomicI32::new(
                    libc::qos_class_t::QOS_CLASS_USER_INTERACTIVE as i32,
                ),
                cgroup_io: AtomicI32::new(0),
            },
            stacks: Mutex::new(None),
        }
    }

    /// Use only at waits with no runtime locks or resources to transfer.
    /// The parent rechecks the original deadline and signal state on resume.
    pub(super) fn park_for_fork(&self, deadline: Option<super::clock::Deadline>) {
        if super::fork::native::enabled() {
            self.fork_wait.park(self, deadline);
            return;
        }
        self.park.park(self.tid, deadline);
    }

    /// Raise a host signal on this thread. The caller holds the table lock,
    /// so the host thread cannot finish exiting meanwhile.
    pub fn raise_host_locked(&self, sig: i32) {
        let p = self.pthread.load(SeqCst);
        if p != 0 && self.accepts_signals() {
            // SAFETY: the pthread is alive while it is in the table.
            unsafe { libc::pthread_kill(p as libc::pthread_t, sig) };
        }
    }

    pub fn accepts_signals(&self) -> bool {
        !self.retiring() && !group_exiting()
    }

    pub(super) fn retiring(&self) -> bool {
        self.exiting.load(SeqCst)
    }

    pub fn begin_exit(&self) {
        self.exiting.store(true, SeqCst);
    }
}

/// Lookups and signal sends share it; a sender holds it across the host
/// pthread_kill, so an exclusive lock let a signal flood starve the
/// target's own lookups (sched_getscheduler) for good (#219).
static THREADS: LazyLock<RwLock<HashMap<i32, Arc<Thread>>>> = LazyLock::new(Default::default);
// A joiner can wake before pthread_exit finishes. Remember a bounded
// batch of host IDs only to decide whether to wait longer. Missing an
// older ID can cause spawn but never authorizes fork.
static RETIRED: Mutex<[u64; 32]> = Mutex::new([0; 32]);

pub(super) fn retiring() -> bool {
    let ids = *RETIRED.lock().unwrap();
    ids.into_iter().any(still_running)
}

fn still_running(host: u64) -> bool {
    host != 0 && super::procfs::host_thread_info(pid(), host).is_some()
}

#[cfg(test)]
#[test]
fn retiring_threads_are_identified_by_kernel_id() {
    // SAFETY: this pthread is still running.
    let id = host_id(unsafe { libc::pthread_self() } as usize);
    assert!(still_running(id));
    assert!(!still_running(0));
}

// Transferred under the thread table's write lock, before a joiner wakes.
static EXITED_CPU: Mutex<(u64, u64)> = Mutex::new((0, 0));
/// The main thread's exit code once it has called `exit` (the process
/// exits with it when the last thread does), else -1.
static LEADER_EXIT: AtomicI32 = AtomicI32::new(-1);
// The host pthread finishing the process, possibly the signal router.
static GROUP_EXIT: AtomicUsize = AtomicUsize::new(0);

pub fn group_exiting() -> bool {
    GROUP_EXIT.load(SeqCst) != 0
}

pub(super) fn exiting_peer() -> bool {
    let owner = GROUP_EXIT.load(SeqCst);
    // SAFETY: the current pthread remains live throughout teardown.
    owner != 0 && owner != unsafe { libc::pthread_self() } as usize
}

pub(super) fn await_group_exit() -> ! {
    loop {
        // SAFETY: only the exit owner completes teardown and reports status.
        unsafe { libc::pause() };
    }
}

/// The first fatal signal or exit_group owns the final status.
pub fn begin_group_exit() {
    // SAFETY: the owner remains live until process death.
    let owner = unsafe { libc::pthread_self() } as usize;
    if GROUP_EXIT
        .compare_exchange(0, owner, SeqCst, SeqCst)
        .is_err()
    {
        await_group_exit();
    }
    // A fatal host fault can interrupt a table writer. Never wait for
    // that lock here. Request a stop at the next guest boundary. Sending
    // a carrier to every peer can race synchronous faults in _sigtramp.
    // The final host _exit also stops pure guest loops and blocked calls.
    if let Some(table) = THREADS.try_read() {
        for th in table.values() {
            let p = th.pthread.load(SeqCst);
            if p == owner || th.exiting.load(SeqCst) {
                continue;
            }
            th.sig.attn.store(1, SeqCst);
        }
    }
}

pub fn with_table<R>(f: impl FnOnce(&HashMap<i32, Arc<Thread>>) -> R) -> R {
    f(&THREADS.read())
}

pub(super) fn with_table_mut<R>(f: impl FnOnce(&mut HashMap<i32, Arc<Thread>>) -> R) -> R {
    f(&mut THREADS.write())
}

/// Stop only registered guest pthreads while their table prevents exit or new
/// admission. The caller must acquire VM and placement leases before entering;
/// the stopped closure may only publish already prepared memory bytes.
pub fn with_guest_threads_quiescent<T>(operation: impl FnOnce() -> T) -> Result<T, i32> {
    unsafe extern "C" {
        fn thread_suspend(port: u32) -> i32;
        fn thread_resume(port: u32) -> i32;
    }
    struct Stopped(Vec<u32>);
    impl Stopped {
        fn finish(&mut self) -> Result<(), i32> {
            let mut failure = None;
            self.0.retain(|&port| {
                let result = unsafe { thread_resume(port) };
                if result != 0 {
                    failure = Some(result);
                    true
                } else {
                    false
                }
            });
            if let Some(error) = failure {
                Err(error)
            } else {
                Ok(())
            }
        }
    }
    impl Drop for Stopped {
        fn drop(&mut self) {
            if self.finish().is_err() {
                std::process::abort();
            }
        }
    }
    with_table(|table| {
        let current = unsafe { libc::pthread_mach_thread_np(libc::pthread_self()) };
        let mut ports = Vec::with_capacity(table.len());
        for thread in table.values() {
            let pthread = thread.pthread.load(SeqCst);
            if pthread == 0 {
                return Err(crate::errno::EAGAIN);
            }
            let port = unsafe { libc::pthread_mach_thread_np(pthread as libc::pthread_t) };
            if port == 0 {
                return Err(crate::errno::ESRCH);
            }
            if port != current {
                ports.push(port);
            }
        }
        let mut stopped = Stopped(Vec::with_capacity(ports.len()));
        for &port in &ports {
            let result = unsafe { thread_suspend(port) };
            if result != 0 {
                stopped.finish()?;
                return Err(result);
            }
            stopped.0.push(port);
        }
        let result = operation();
        stopped.finish()?;
        Ok(result)
    })
}

pub fn find(tid: i32) -> Option<Arc<Thread>> {
    with_table(|t| t.get(&tid).cloned())
}

/// User and system CPU time of thread `tid` of this process, in
/// nanoseconds; zero for a thread whose host thread has not started.
pub fn cpu_times(tid: i32) -> Option<(u64, u64)> {
    with_table(|t| sample_cpu_times(t.get(&tid)?))
}

/// Publish the exact calling-thread clock so a later remote sample, which
/// Mach rounds to microseconds, cannot put the thread or process behind it.
pub(super) fn note_cpu_time(total: u64) {
    if let Some(th) = current() {
        th.cpu_total.fetch_max(total, SeqCst);
    }
}

// The table lock keeps the sampled pthread alive.
fn sample_cpu_times(th: &Thread) -> Option<(u64, u64)> {
    let p = th.pthread.load(SeqCst);
    if p == 0 {
        return Some((0, 0));
    }
    // SAFETY: the caller holds the table lock.
    let (user, system) =
        super::clock::thread_times(unsafe { libc::pthread_mach_thread_np(p as libc::pthread_t) })?;
    let user = th.cpu_user.fetch_max(user, SeqCst).max(user);
    let total = if is_current(th) {
        super::clock::calling_thread_ns()
    } else {
        user + system
    };
    let total = th.cpu_total.fetch_max(total, SeqCst).max(total).max(user);
    Some((user, total - user))
}

/// Linux process CPU time is the sum of its guest threads, including those
/// that exited. Sample the caller last, without subtracting samples taken
/// at different times; every other contribution is nondecreasing.
pub(super) fn process_cpu_times() -> Option<(u64, u64)> {
    with_table(|threads| {
        let (mut user, mut system) = *EXITED_CPU.lock().unwrap();
        for th in threads.values().filter(|th| !is_current(th)) {
            let (u, s) = sample_cpu_times(th)?;
            user += u;
            system += s;
        }
        if let Some(th) = current() {
            let (u, s) = sample_cpu_times(th)?;
            user += u;
            system += s;
        }
        Some((user, system))
    })
}

// The table lock pins the pthread while its Mach port is in use.
fn host_running(port: libc::mach_port_t) -> Option<bool> {
    // SAFETY: THREAD_BASIC_INFO into a local of its size.
    unsafe {
        let mut info: libc::thread_basic_info = std::mem::zeroed();
        let mut count = libc::THREAD_BASIC_INFO_COUNT;
        let kr = libc::thread_info(
            port,
            libc::THREAD_BASIC_INFO as u32,
            (&mut info as *mut libc::thread_basic_info).cast(),
            &mut count,
        );
        (kr == 0).then_some(info.run_state == libc::TH_STATE_RUNNING)
    }
}

/// Publish a wait that accesses only host buffers. The exit swap acquires
/// every intervening barrier before the next guest memory access.
pub(super) fn host_wait<R>(wait: impl FnOnce() -> R) -> R {
    let Some(th) = current() else { return wait() };
    th.host_wait.store(true, SeqCst);
    let result = wait();
    th.host_wait.swap(false, SeqCst);
    result
}

/// For a memory-only barrier, first try synchronizing through a wait word.
/// Call `f` with the Mach port of every remaining guest peer that is
/// running (on a core or waiting for one), under the table lock, so none
/// can finish exiting meanwhile. A thread whose state cannot be read
/// counts as running.
pub fn each_running_other(sync_core: bool, mut f: impl FnMut(libc::mach_port_t)) {
    with_table(|t| {
        for th in t.values() {
            let p = th.pthread.load(SeqCst);
            if p == 0
                || is_current(th)
                || (!sync_core
                    && (th.park.barrier_if_parked()
                        || th
                            .host_wait
                            .compare_exchange(true, true, SeqCst, SeqCst)
                            .is_ok()))
            {
                continue;
            }
            // SAFETY: the table lock pins the pthread.
            let port = unsafe { libc::pthread_mach_thread_np(p as libc::pthread_t) };
            if host_running(port).unwrap_or(true) {
                f(port);
            }
        }
    });
}

pub fn unpark(tid: i32) {
    if let Some(th) = find(tid) {
        th.park.unpark();
    }
}

fn pid() -> i32 {
    // SAFETY: trivial.
    unsafe { libc::getpid() }
}

pub fn main_tid() -> i32 {
    pid()
}

/// The calling thread's record, if it runs guest code.
pub fn current() -> Option<&'static Thread> {
    let ctx = context::current_ctx();
    // SAFETY: a live context points at its thread, which outlives it.
    unsafe { ctx.as_ref().and_then(|c| c.thread.as_ref()) }
}

pub fn is_current(th: &Thread) -> bool {
    current().is_some_and(|c| std::ptr::eq(c, th))
}

/// Linux tid of the calling thread (the pid before it runs guest code).
pub fn host_tid() -> i64 {
    current().map_or(pid(), |t| t.tid) as i64
}

pub fn gettid() -> i64 {
    host_tid()
}

/// Set the calling thread's `comm` (PR_SET_NAME).
pub fn set_name(name: [u8; 16]) {
    if let Some(t) = current() {
        *t.name.lock().unwrap_or_else(|e| e.into_inner()) = name;
        super::procrec::named(t.tid, &name);
    }
}

/// The `comm` of this process's thread `tid`.
pub fn name_of(tid: i32) -> Option<[u8; 16]> {
    find(tid).map(|t| *t.name.lock().unwrap_or_else(|e| e.into_inner()))
}

/// Set the `comm` of this process's thread `tid` (a write to its
/// `/proc/<pid>/task/<tid>/comm`). Darwin names only the calling host
/// thread, so another thread's host name stays.
pub fn set_name_of(tid: i32, name: [u8; 16]) -> bool {
    let Some(t) = find(tid) else {
        return false;
    };
    *t.name.lock().unwrap_or_else(|e| e.into_inner()) = name;
    super::procrec::named(tid, &name);
    if is_current(&t) {
        let len = name.iter().position(|&b| b == 0).unwrap_or(15);
        if let Ok(c) = std::ffi::CString::new(&name[..len]) {
            // SAFETY: naming the calling thread.
            unsafe { libc::pthread_setname_np(c.as_ptr()) };
        }
    }
    true
}

/// The process a tid belongs to (a pid is its own main thread's tid).
pub fn owner(tid: i32) -> i32 {
    super::pidns::tids::owner(tid).unwrap_or(0)
}

/// The `comm` of a new program, the base name of the file it was executed
/// by (Linux's `begin_new_exec`), for the calling thread.
pub fn name_program(filename: &[u8]) {
    let base = filename.rsplit(|&b| b == b'/').next().unwrap_or_default();
    let mut name = [0u8; 16];
    let n = base.len().min(15);
    name[..n].copy_from_slice(&base[..n]);
    set_name_of(host_tid() as i32, name);
}

/// Host thread id of a running pthread.
fn host_id(p: usize) -> u64 {
    let mut id = 0u64;
    if p != 0 {
        // SAFETY: a live pthread of this process.
        unsafe { libc::pthread_threadid_np(p as libc::pthread_t, &mut id) };
    }
    id
}

/// Host thread id of this process's thread `tid`, 0 until it runs.
pub fn host_thread_id(tid: i32) -> Option<u64> {
    find(tid).map(|t| host_id(t.pthread.load(SeqCst)))
}

/// Write every thread into this process's new record.
pub fn publish_threads() {
    with_table(|t| {
        for th in t.values() {
            let name = *th.name.lock().unwrap_or_else(|e| e.into_inner());
            super::procrec::thread(th.tid, host_id(th.pthread.load(SeqCst)), &name);
            super::procrec::traced(th.tid, super::ptrace::tracer_of(th.tid));
        }
    });
}

/// Every tid of this process, in order.
pub fn tids() -> Vec<i32> {
    let mut v: Vec<i32> = with_table(|t| t.keys().copied().collect());
    v.sort_unstable();
    v
}

pub fn name() -> [u8; 16] {
    current().map_or([0; 16], |t| {
        *t.name.lock().unwrap_or_else(|e| e.into_inner())
    })
}

fn alloc_tid(
    t: &HashMap<i32, Arc<Thread>>,
) -> Result<super::pidns::tids::Reservation, crate::errno::Errno> {
    // The process record has a bounded number of thread slots. Like a host
    // pthread resource limit, exhausting them makes clone return EAGAIN.
    if t.len() >= super::procrec::SLOTS {
        return Err(EAGAIN);
    }
    super::pidns::tids::allocate()
}

/// Make the calling host thread a guest thread with context `ctx` (which
/// has no thread yet): the first becomes the main thread (tid = pid).
pub fn register_current(ctx: *mut GuestContext, stacks: HostStacks) {
    let th = with_table_mut(|t| {
        let reservation = t
            .contains_key(&pid())
            .then(|| alloc_tid(t).expect("no free tid"));
        let tid = reservation.as_ref().map_or(pid(), |r| r.tid);
        let th = Arc::new(Thread::new(tid, ctx, 0, reservation));
        t.insert(tid, th.clone());
        super::procrec::thread(tid, 0, &[0; 16]);
        th
    });
    th.sched.host_stale.store(true, SeqCst);
    *th.stacks.lock().unwrap() = Some(stacks);
    // SAFETY: pthread_self is always valid.
    th.pthread
        .store(unsafe { libc::pthread_self() } as usize, SeqCst);
    super::procrec::running(th.tid, host_id(th.pthread.load(SeqCst)));
    // SAFETY: `ctx` is the caller's fresh context.
    unsafe {
        (*ctx).tid = th.tid as u64;
        (*ctx).attn = &th.sig.attn;
        (*ctx).thread = Arc::into_raw(th);
    }
}

pub(super) mod fork_wait;

pub(super) fn rebind_fork_child(ctx: &mut GuestContext) {
    let stacks = current().unwrap().stacks.lock().unwrap().take().unwrap();
    stacks.install_altstack();
    with_table_mut(|table| {
        if table.len() > 1 {
            super::futex::discard_parent_waiters();
            for th in table.values().filter(|th| th.ctx != ctx) {
                // SAFETY: each peer's context came from Box::into_raw
                // in init_thread or clone, and its pthread
                // did not survive fork. Never run guest exit actions here.
                unsafe {
                    drop(Arc::from_raw((*th.ctx).thread));
                    drop(Box::from_raw(th.ctx));
                    if let Some(stacks) = th.stacks.lock().unwrap().take() {
                        stacks.discard_peer();
                    }
                }
            }
        }
        table.clear();
    });
    *EXITED_CPU.lock().unwrap() = (0, 0);
    LEADER_EXIT.store(-1, SeqCst);
    GROUP_EXIT.store(0, SeqCst);
    // SAFETY: register_current stored one strong reference for this
    // context. No other host thread survived the fork.
    unsafe {
        drop(Arc::from_raw(ctx.thread));
    }
    ctx.thread = std::ptr::null();
    register_current(ctx, stacks);
}

// ---- clone ----------------------------------------------------------------------

struct Boot {
    thread: Arc<Thread>,
    tp: u64,
}

/// clone(flags, newsp, parent_tid, tls, child_tid) for threads.
pub fn clone(ctx: &GuestContext, a: [u64; 6]) -> i64 {
    spawn(ctx, a[0], a[1], a[2], a[3], a[4])
}

/// clone3(args, size) for threads.
pub fn clone3(ctx: &GuestContext, a: [u64; 6]) -> i64 {
    if a[1] < 64 {
        return -(EINVAL as i64);
    }
    // SAFETY: guest struct clone_args (at least the version-0 64 bytes).
    let c = user_read!(a[0], [u64; 8]);
    let [
        flags,
        pidfd,
        child_tid,
        parent_tid,
        exit_signal,
        stack,
        stack_size,
        tls,
    ] = c;
    if flags & CLONE_THREAD != 0 && (pidfd != 0 || exit_signal != 0) {
        return -(EINVAL as i64);
    }
    let sp = if stack == 0 { 0 } else { stack + stack_size };
    spawn(ctx, flags | exit_signal, sp, parent_tid, tls, child_tid)
}

fn spawn(ctx: &GuestContext, flags: u64, newsp: u64, ptid: u64, tls: u64, ctid: u64) -> i64 {
    if flags & CLONE_THREAD == 0 {
        crate::diag!(
            "[linux-abi] clone({flags:#x}) of a process is not implemented; only threads are"
        );
        return -(ENOSYS as i64);
    }
    // Linux: THREAD needs SIGHAND, which needs VM.
    if flags & CLONE_SIGHAND == 0 || flags & CLONE_VM == 0 || flags & !(THREAD_FLAGS | 0xff) != 0 {
        return -(EINVAL as i64);
    }
    if flags & (CLONE_VFORK | CLONE_PIDFD) != 0 {
        return -(EINVAL as i64);
    }
    let Some(parent) = current() else {
        return -(EINVAL as i64);
    };
    let traced = super::ptrace::clone_event(flags);
    let child_ctx = Box::into_raw(context::copy_regs(ctx));
    // SAFETY: fresh context owned here until the child starts.
    let c = unsafe { &mut *child_ctx };
    c.x[0] = 0;
    if newsp != 0 {
        c.sp = newsp;
    }
    let inherited_nice = super::cred::thread_nice(parent.tid);
    let th = with_table_mut(|t| {
        if group_exiting() {
            return Err(EAGAIN);
        }
        let reservation = alloc_tid(t)?;
        let tid = reservation.tid;
        let th = Arc::new(Thread::new(
            tid,
            child_ctx,
            parent.sig.mask(),
            Some(reservation),
        ));
        th.tagged_addr
            .store(parent.tagged_addr.load(SeqCst), SeqCst);
        th.inherit_slack(parent.timer_slack(None));
        *th.name.lock().unwrap() = *parent.name.lock().unwrap();
        for (d, s) in [
            (&th.sched.nice, &parent.sched.nice),
            (&th.sched.policy, &parent.sched.policy),
            (&th.sched.priority, &parent.sched.priority),
        ] {
            d.store(s.load(SeqCst), SeqCst);
        }
        if flags & CLONE_CHILD_CLEARTID != 0 {
            th.clear_child_tid.store(ctid, SeqCst);
        }
        super::cred::inherit_nice(tid, inherited_nice);
        th.sched.host_stale.store(true, SeqCst);
        t.insert(tid, th.clone());
        super::procrec::thread(tid, 0, &th.name.lock().unwrap());
        Ok::<_, crate::errno::Errno>(th)
    });
    let th = match th {
        Ok(th) => th,
        Err(error) => {
            // SAFETY: never handed out.
            drop(unsafe { Box::from_raw(child_ctx) });
            return -(error as i64);
        }
    };
    let tid = th.tid;
    if let Err(error) = super::cgroup::thread_created(parent.tid, tid) {
        with_table_mut(|t| {
            super::procrec::gone(tid);
            t.remove(&tid);
            super::cred::forget_nice(tid);
        });
        super::cgroup::thread_gone(tid);
        // SAFETY: the child context has not been handed to a pthread.
        drop(unsafe { Box::from_raw(child_ctx) });
        return -(error as i64);
    }
    if let Some(e) = &traced {
        super::ptrace::born_traced(tid, e.tracer, e.options);
    }
    c.tid = tid as u64;
    c.attn = &th.sig.attn;
    c.thread = Arc::into_raw(th.clone());
    // Linux writes both before the child can run.
    // SAFETY: guest tid words.
    unsafe {
        if flags & CLONE_PARENT_SETTID != 0 {
            // Linux ignores a failed TID store during clone/exit.
            let _ = super::user_memory::write_value(ptid, &(tid as i32));
        }
        if flags & CLONE_CHILD_SETTID != 0 {
            // Linux ignores a failed TID store during clone/exit.
            let _ = super::user_memory::write_value(ctid, &(tid as i32));
        }
    }
    let tp = if flags & CLONE_SETTLS != 0 {
        tls
    } else {
        context::guest_tp()
    };
    let boot = Box::into_raw(Box::new(Boot {
        thread: th.clone(),
        tp,
    }));
    // The child may run, exit and be freed before pthread_create returns:
    // nothing of it is touched afterwards (ADR 0012, "Platform probes").
    let ok = {
        // SAFETY: standard pthread creation with a detached attribute.
        unsafe {
            let mut attr: libc::pthread_attr_t = std::mem::zeroed();
            libc::pthread_attr_init(&mut attr);
            libc::pthread_attr_setstacksize(&mut attr, HOST_STACK);
            libc::pthread_attr_setdetachstate(&mut attr, libc::PTHREAD_CREATE_DETACHED);
            let mut pt: libc::pthread_t = std::mem::zeroed();
            let r = libc::pthread_create(&mut pt, &attr, thread_start, boot as *mut _);
            libc::pthread_attr_destroy(&mut attr);
            r == 0
        }
    };
    if !ok {
        with_table_mut(|t| {
            super::procrec::gone(tid);
            t.remove(&tid);
            super::cred::forget_nice(tid);
        });
        super::cgroup::thread_gone(tid);
        super::ptrace::forget(tid);
        // SAFETY: the child never started; reclaim what it would own.
        unsafe {
            drop(Box::from_raw(boot));
            drop(Arc::from_raw(c.thread));
            drop(Box::from_raw(child_ctx));
        }
        return -(EAGAIN as i64);
    }
    if let Some(e) = &traced {
        super::ptrace::clone_stop(e, tid, &Cpu::from_ctx(ctx));
    }
    tid as i64
}

extern "C" fn thread_start(arg: *mut libc::c_void) -> *mut libc::c_void {
    // SAFETY: `arg` is the Boot handed over by `spawn`.
    let boot = unsafe { Box::from_raw(arg as *mut Boot) };
    let th = &boot.thread;
    let ctx = th.ctx;
    let anchor = 0u8;
    let host_sp = (&anchor as *const u8 as u64 - 256) & !15;
    // SAFETY: the child's own context, now bound to this host thread.
    unsafe {
        (*ctx).host_sp = host_sp;
        *th.stacks.lock().unwrap() = Some(context::bind(ctx, boot.tp));
        th.pthread.store(libc::pthread_self() as usize, SeqCst);
    }
    super::procrec::running(th.tid, host_id(th.pthread.load(SeqCst)));
    drop(boot);
    // A clone admitted before group exit may only now have a pthread.
    if group_exiting() {
        await_group_exit();
    }
    // SAFETY: the context holds the child's registers.
    unsafe { context::resume(ctx) }
}

// ---- exit -----------------------------------------------------------------------

/// exit(code): end the calling thread. The process ends with the last one
/// (with the main thread's code if it exited earlier, as Linux reports).
pub fn exit(a: [u64; 6]) -> ! {
    let code = a[0] as i32 & 0xff;
    let Some(th) = current() else { exit_group(a) };
    th.begin_exit();
    // No host signal handler may run on this thread from here on.
    // SAFETY: blocking signals for the calling thread.
    unsafe {
        let mut all: libc::sigset_t = 0;
        libc::sigfillset(&mut all);
        libc::pthread_sigmask(libc::SIG_BLOCK, &all, std::ptr::null_mut());
    }
    // Now off the guest stack: its deferred munmap (bionic's
    // _exit_with_stack_teardown) can run.
    super::run_deferred_unmaps();
    super::futex::exit_robust_list(th.robust_list.load(SeqCst), th.tid);
    let main = th.tid == pid();
    // Out of the table before a joiner wakes: its tid is gone for tgkill.
    let left = with_table_mut(|t| {
        let (user, system) = sample_cpu_times(th).expect("exiting thread CPU time");
        let mut exited = EXITED_CPU.lock().unwrap();
        exited.0 += user;
        exited.1 += system;
        super::procrec::gone(th.tid);
        t.remove(&th.tid);
        if super::fork::native::enabled() {
            let mut ids = RETIRED.lock().unwrap();
            ids.rotate_right(1);
            ids[0] = host_id(th.pthread.load(SeqCst));
        }
        super::cred::forget_nice(th.tid);
        t.len()
    });
    super::cgroup::thread_gone(th.tid);
    if left > 0 {
        super::ptrace::thread_ended(th.tid, code << 8, th.reservation.lock().unwrap().take());
    }
    let ctid = th.clear_child_tid.load(SeqCst);
    if ctid != 0 {
        // SAFETY: the guest tid word registered with CLONE_CHILD_CLEARTID or
        // set_tid_address.
        // mm_release ignores put_user failure and still wakes the futex.
        let _ = unsafe { super::user_memory::write_value(ctid, &0u32) };
        super::futex::wake_one(ctid);
    }
    if main {
        LEADER_EXIT.store(code, SeqCst);
    }
    if left == 0 {
        let leader = LEADER_EXIT.load(SeqCst);
        end_process(if leader >= 0 { leader } else { code });
    }
    super::signal::reroute_process_pending();
    let ctx = th.ctx;
    let stacks = th.stacks.lock().unwrap().take();
    // SAFETY: nothing runs on this thread's context, stacks or record after
    // this; the main thread's record stays.
    unsafe {
        context::unbind(stacks);
        if !main {
            drop(Arc::from_raw((*ctx).thread));
            drop(Box::from_raw(ctx));
        }
        libc::pthread_exit(std::ptr::null_mut())
    }
}

pub fn exit_group(a: [u64; 6]) -> ! {
    end_process(a[0] as i32 & 0xff)
}

fn end_process(code: i32) -> ! {
    begin_group_exit();
    if let Err(error) = super::fuse_cache::shutdown_writeback() {
        crate::diag!("FUSE exit writeback failed: Linux errno {error}");
    }
    super::tty::drain_on_exit();
    super::ptrace::process_ending(code << 8);
    super::fork::spawn::wait_handovers();
    // A parent in the namespace reaps this process and drops its entry
    // then: until then it is a zombie there, whose credentials SIGCHLD
    // and waitid report.
    // SAFETY: trivial.
    if !super::pidns::contains(unsafe { libc::getppid() }) {
        super::cred::forget(pid());
    }
    super::pidns::leave();
    // SAFETY: ending the process without host atexit handlers, as Linux's
    // exit_group.
    unsafe { libc::_exit(code) }
}

pub fn set_tid_address(a: [u64; 6]) -> i64 {
    match current() {
        Some(th) => {
            th.clear_child_tid.store(a[0], SeqCst);
            th.tid as i64
        }
        None => gettid(),
    }
}

/// set_robust_list(head, len): the list is walked when the thread exits.
pub fn set_robust_list(a: [u64; 6]) -> i64 {
    if a[1] != 24 {
        return -(EINVAL as i64);
    }
    if let Some(th) = current() {
        th.robust_list.store(a[0], SeqCst);
    }
    0
}

/// get_robust_list(tid, head_ptr, len_ptr).
pub fn get_robust_list(a: [u64; 6]) -> i64 {
    let th = if a[0] == 0 {
        current().and_then(|c| find(c.tid))
    } else {
        find(a[0] as i32)
    };
    let Some(th) = th else {
        return -(ESRCH as i64);
    };
    // SAFETY: guest out-pointers.
    {
        user_write!(a[1], u64, th.robust_list.load(SeqCst));
        user_write!(a[2], u64, 24);
    }
    0
}

/// Whether the calling thread is the process's only guest thread, its
/// main thread.
pub fn alone() -> bool {
    with_table(|t| t.len() == 1) && current().is_some_and(|th| th.tid == pid())
}

/// A signal frame may unwind the guest shadow stack, but cannot redirect
/// the runtime's shadow stack slot outside this thread's allocation.
pub(super) fn restore_scs(th: &Thread, cursor: u64) -> bool {
    let stacks = th.stacks.lock().unwrap();
    let Some(stacks) = stacks.as_ref() else {
        return false;
    };
    if !stacks.contains_scs_cursor(cursor) {
        return false;
    }
    context::set_guest_scs(cursor);
    true
}

/// execve in place, on the process's only thread: no clear_child_tid or
/// robust list, no thread pointer and an empty shadow call stack (the
/// loader names the new program, [`name_program`]).
pub(super) fn exec_reset() {
    let th = current().expect("exec from a thread without a guest context");
    th.tagged_addr.store(false, SeqCst);
    th.clear_child_tid.store(0, SeqCst);
    th.robust_list.store(0, SeqCst);
    context::set_guest_tp(0);
    if let Some(st) = th.stacks.lock().unwrap().as_ref() {
        context::set_guest_scs(st.scs());
    }
}

// ---- fork -------------------------------------------------------------------------

/// Fork: the forking thread's name and scheduling attributes, which the
/// child's main thread takes.
pub(super) fn fork_save(w: &mut super::fork_state::Writer) {
    let th = current().expect("fork from a thread without a guest context");
    w.bool(th.tagged_addr.load(SeqCst));
    w.u64(th.timer_slack(None));
    w.bytes(&*th.name.lock().unwrap_or_else(|e| e.into_inner()));
    for v in [&th.sched.nice, &th.sched.policy, &th.sched.priority] {
        w.i32(v.load(SeqCst));
    }
}

pub(super) fn fork_restore(r: &mut super::fork_state::Reader) {
    let th = current().expect("fork child without a guest context");
    let mut name = [0u8; 16];
    th.tagged_addr.store(r.bool(), SeqCst);
    th.inherit_slack(r.u64());
    let saved = r.bytes();
    let n = saved.len().min(16);
    name[..n].copy_from_slice(&saved[..n]);
    set_name_of(th.tid, name);
    for v in [&th.sched.nice, &th.sched.policy, &th.sched.priority] {
        v.store(r.i32(), SeqCst);
    }
    th.sched.host_stale.store(true, SeqCst);
}

#[cfg(test)]
mod startup_test;

#[cfg(test)]
#[path = "startup_bench.rs"]
mod startup_bench;
