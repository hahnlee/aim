//! A guest fork as a fresh `linux-run` (`docs/fork.md`).
//!
//! A Darwin `fork()` without exec leaves the child unable to reach XPC
//! services (launchd refuses its lookups), so Metal cannot compile shaders
//! there, among others. A guest fork is therefore made the way Cygwin makes
//! one on Windows: the parent saves its descriptors' state and spawns
//! `linux-run --fork-child` with them, then copies its guest memory and
//! saves the rest of its layer state (the records of that memory among it)
//! while the child starts. The child maps the memory at the same
//! addresses, rebuilds the state and resumes the forking thread's
//! registers with 0 in x0. The child is the parent's real Darwin child, so
//! waitpid, pidfds and SIGCHLD work as for any child.
//!
//! - **Memory.** Every VM entry of the guest range (`arena`) becomes a Mach
//!   memory entry: a copy-on-write copy (`MAP_MEM_VM_COPY`) of private
//!   memory, the memory itself (`MAP_MEM_VM_SHARE`) for shared mappings
//!   (MAP_SHARED files and memory, memfds, ashmem, binder buffers), and
//!   nothing for memory never touched, which the child allocates afresh.
//!   Adjacent copies are taken as one entry, which the child maps once and
//!   protects part by part.
//!   The copies are taken before the parent returns, so what it writes
//!   afterwards stays its own.
//! - **Handover.** The parent gives the child a send right to a port of its
//!   own (the child's registered ports) and serves it on the caller. The
//!   child sends its reply port, gets the memory entries and state blob
//!   (`state`) in one message, and acknowledges that it restored them before
//!   the parent's `fork` returns. When the child dies first, the no-senders
//!   notification ends the wait. A parent that exits or execs first waits
//!   for its handovers ([`wait_handovers`]), since the child cannot start
//!   without it.
//! - **Descriptors** are inherited by `posix_spawn` (all but kqueues, which
//!   Darwin cannot pass; the layer rebuilds its epoll, inotify and pidfd
//!   kqueues from its state), and each fd's close-on-exec flag set again,
//!   with a rebuilt kqueue's O_NONBLOCK and O_ASYNC.
//! - **The thread.** Its registers, thread pointer and shadow call stack (a
//!   host mapping, copied) go in the blob.

use parking_lot::{RwLock, RwLockReadGuard};
use std::collections::HashSet;
use std::ffi::CString;
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

use super::state::{self, Reader, Writer};
use crate::context::{self, GuestContext};
use crate::errno::{self, EAGAIN, ENOMEM};
use crate::sys::{arena, fdtab, vmmap, window};

mod child;
mod snapshot;
mod transfer;

pub(in crate::sys) use child::restore_descriptor_flags;
use child::validate_transfers;
pub use child::{child_main, reserve_fds};
#[cfg(test)]
use child::{confirm_ready, receive};
#[cfg(test)]
use snapshot::map_entry;
use snapshot::{Header, save_regions, snapshot};
use transfer::serve;

type Port = u32;
type Kr = i32;

const MACH_PORT_RIGHT_RECEIVE: u32 = 1;
const MACH_MSG_TYPE_MOVE_SEND: u32 = 17;
const MACH_MSG_TYPE_MOVE_SEND_ONCE: u32 = 18;
const MACH_MSG_TYPE_COPY_SEND: u32 = 19;
const MACH_MSG_TYPE_MAKE_SEND: u32 = 20;
const MACH_MSG_TYPE_MAKE_SEND_ONCE: u32 = 21;
const MACH_MSGH_BITS_COMPLEX: u32 = 0x8000_0000;
const MACH_SEND_MSG: i32 = 1;
const MACH_RCV_MSG: i32 = 2;
const MACH_RCV_TIMEOUT: i32 = 0x100;
const MACH_MSG_OOL_DESCRIPTOR: u8 = 1;
const MACH_MSG_OOL_PORTS_DESCRIPTOR: u8 = 2;
const MACH_MSG_VIRTUAL_COPY: u8 = 1;
const MACH_NOTIFY_NO_SENDERS: i32 = 0o106;
const MAP_MEM_VM_COPY: i32 = 0x20_0000;
const MAP_MEM_VM_SHARE: i32 = 0x40_0000;
const VM_PROT_READ: i32 = 1;
const VM_PROT_EXECUTE: i32 = 4;
const VM_PROT_DEFAULT: i32 = 3;
const VM_PROT_ALL: i32 = 7;
const VM_FLAGS_FIXED: i32 = 0;
const VM_FLAGS_ANYWHERE: i32 = 1;
const VM_FLAGS_OVERWRITE: i32 = 0x4000;
const VM_INHERIT_SHARE: u32 = 0;
const VM_INHERIT_COPY: u32 = 1;

/// The id of the child's request message.
const HELLO: i32 = 0x666f_726b;
const READY: i32 = 0x666f_726c;
const READY_ACK: i32 = 0x666f_726d;
#[repr(C, packed(4))]
#[derive(Default)]
struct ReadyAck {
    header: Header,
    error: i32,
}
#[repr(C, packed(4))]
#[derive(Default)]
struct Ready {
    header: Header,
    member: u64,
}
/// How long the child has to ask for its state.
const HANDOVER_TIMEOUT_MS: u32 = 60_000;

unsafe extern "C" {
    static mach_task_self_: Port;
    fn mach_port_allocate(task: Port, right: u32, name: *mut Port) -> Kr;
    fn mach_port_insert_right(task: Port, name: Port, poly: Port, kind: u32) -> Kr;
    fn mach_port_deallocate(task: Port, name: Port) -> Kr;
    fn mach_port_mod_refs(task: Port, name: Port, right: u32, delta: i32) -> Kr;
    fn mach_port_request_notification(
        task: Port,
        name: Port,
        id: i32,
        sync: u32,
        notify: Port,
        kind: u32,
        previous: *mut Port,
    ) -> Kr;
    fn mach_msg(
        msg: *mut Header,
        option: i32,
        send_size: u32,
        rcv_size: u32,
        rcv_name: Port,
        timeout: u32,
        notify: Port,
    ) -> Kr;
    fn mach_ports_lookup(task: Port, ports: *mut *mut Port, count: *mut u32) -> Kr;
    fn mach_ports_register(task: Port, ports: *mut Port, count: u32) -> Kr;
    fn mach_make_memory_entry_64(
        task: Port,
        size: *mut u64,
        offset: u64,
        permission: i32,
        handle: *mut Port,
        parent: Port,
    ) -> Kr;
    fn mach_vm_map(
        task: Port,
        address: *mut u64,
        size: u64,
        mask: u64,
        flags: i32,
        object: Port,
        offset: u64,
        copy: i32,
        cur: i32,
        max: i32,
        inheritance: u32,
    ) -> Kr;
    fn mach_vm_allocate(task: Port, address: *mut u64, size: u64, flags: i32) -> Kr;
    fn mach_vm_protect(task: Port, address: u64, size: u64, set_max: i32, prot: i32) -> Kr;
    fn mach_vm_deallocate(task: Port, address: u64, size: u64) -> Kr;
    fn posix_spawnattr_set_registered_ports_np(
        attr: *mut libc::posix_spawnattr_t,
        ports: *mut Port,
        count: u32,
    ) -> i32;
    fn posix_spawn_file_actions_addinherit_np(
        actions: *mut libc::posix_spawn_file_actions_t,
        fd: i32,
    ) -> i32;
    fn _NSGetEnviron() -> *const *const *const libc::c_char;
}

fn task() -> Port {
    // SAFETY: reading the task port global.
    unsafe { mach_task_self_ }
}

// ---- descriptors --------------------------------------------------------------------

/// Native operations may hold process-owned lock descriptions while a fork
/// captures its explicit owner receipts. Keep those operations out of that
/// capture; unrelated host descriptors are never selected for inheritance.
static OWN_FDS: RwLock<()> = RwLock::new(());

/// Keep forks out while the layer has a locked fd of its own open.
pub fn own_fds() -> RwLockReadGuard<'static, ()> {
    OWN_FDS.read()
}

// ---- the parent ---------------------------------------------------------------------

/// What the forking `clone` asked for, as the child applies it.
pub struct ChildSetup {
    pub shared_files: Option<i32>,
    pub new_mount_namespace: bool,
    /// New stack pointer (0: the parent's).
    pub stack: u64,
    /// CLONE_VM: on Linux the memory is the parent's own, no copy.
    pub shares_memory: bool,
    /// CLONE_SETTLS's thread pointer.
    pub tls: Option<u64>,
    /// CLONE_CHILD_SETTID's word.
    pub set_tid: u64,
    /// CLONE_CHILD_CLEARTID's word.
    pub clear_tid: u64,
    /// A vfork parent's wait pipe (read end, write end): the child keeps
    /// the write end until it execs or exits.
    pub vfork: Option<(i32, i32)>,
    /// The tracer and options the child starts traced with (a clone event).
    pub traced: Option<(i32, u64)>,
    /// For an own-files thread: the process it is a thread of.
    pub thread_of: Option<i32>,
}

fn save_context(w: &mut Writer, ctx: &GuestContext) {
    for v in ctx.x {
        w.u64(v);
    }
    for v in [ctx.sp, ctx.pc, ctx.nzcv, ctx.fpcr, ctx.fpsr, ctx.stub_ret] {
        w.u64(v);
    }
    for v in ctx.v {
        w.u64(v as u64);
        w.u64((v >> 64) as u64);
    }
}

fn load_context(r: &mut Reader, ctx: &mut GuestContext) {
    for v in &mut ctx.x {
        *v = r.u64();
    }
    for v in [
        &mut ctx.sp,
        &mut ctx.pc,
        &mut ctx.nzcv,
        &mut ctx.fpcr,
        &mut ctx.fpsr,
        &mut ctx.stub_ret,
    ] {
        *v = r.u64();
    }
    for v in &mut ctx.v {
        *v = r.u64() as u128 | (r.u64() as u128) << 64;
    }
}

/// The used part of the calling thread's shadow call stack (a mapping of
/// its own between guard pages, filled upwards).
fn shadow_stack() -> Vec<u8> {
    let scs = context::guest_scs();
    match vmmap::info_at(scs) {
        // SAFETY: the used part of this thread's shadow stack.
        Some(i) if i.start <= scs && scs < i.end => unsafe {
            std::slice::from_raw_parts(i.start as *const u8, (scs - i.start) as usize).to_vec()
        },
        _ => Vec::new(),
    }
}

pub(super) fn mapping_lease() -> Result<
    (
        Option<aim_storage::verity_control::ForkLease>,
        super::super::verity_pager::VmExclusive,
    ),
    i64,
> {
    let io = |error: std::io::Error| {
        -(crate::errno::from_darwin(error.raw_os_error().unwrap_or(libc::EIO)) as i64)
    };
    // From here until the memory and its records are copied, no mapping
    // changes, as Linux holds mmap_lock for writing while it copies the
    // mappings. The lease is taken first: it waits for enables in
    // progress, which hold the epoch; a verified mapping made or removed
    // meanwhile needs another one.
    loop {
        let tracked = super::super::verity_pager::tracked_identities().map_err(io)?;
        let identity_count = tracked.len();
        // Without verified mappings there is nothing to hand over.
        let fork_lease = (!tracked.is_empty())
            .then(crate::verity_client)
            .flatten()
            .map(|client| client.fork_lease(tracked.iter().copied()))
            .transpose()
            .map_err(|error| {
                crate::diag!(
                    "[linux-abi] fork mapping admission ({identity_count} identities): {error}"
                );
                io(error)
            })?;
        let epoch = super::super::verity_pager::exclusive_mutation();
        // The child is registered for exactly what it maps.
        if super::super::verity_pager::tracked_identities().map_err(io)? == tracked {
            return Ok((fork_lease, epoch));
        }
        drop(epoch);
        if let Some(lease) = fork_lease {
            lease.abort().map_err(io)?;
        }
    }
}

fn save_vfork(w: &mut Writer, pipe: Option<(i32, i32)>) {
    w.opt(pipe, |w, (rd, wr)| {
        w.retain_private(rd);
        w.retain_private(wr);
        w.i32(rd);
        w.i32(wr)
    });
}
/// Fork the calling guest thread's process; the child's pid.
pub fn fork(ctx: &GuestContext, setup: &ChildSetup, runtime: &[CString]) -> Result<i32, i64> {
    let exe = super::super::exec::launch_exe().ok_or(-(libc::ENOEXEC as i64))?;
    let mount_text =
        crate::vfs::fork_mounts_text(setup.new_mount_namespace).map_err(|error| -(error as i64))?;
    let mut w = Writer::default();
    w.u64(setup.stack);
    w.bool(setup.shares_memory);
    w.opt(setup.tls, |w, v| w.u64(v));
    w.u64(setup.set_tid);
    w.u64(setup.clear_tid);
    save_vfork(&mut w, setup.vfork);
    w.opt(setup.traced, |w, (tracer, options)| {
        w.i32(tracer);
        w.u64(options);
    });
    w.opt(setup.thread_of, |w, p| w.i32(p));
    w.opt(setup.shared_files, |w, fd| w.i32(fd));
    save_context(&mut w, ctx);
    w.u64(context::guest_tp());
    w.bytes(&shadow_stack());
    let (cwd, host_cwd) = crate::vfs::kept_cwd();
    w.str(&cwd);
    w.bool(host_cwd);
    w.str(&mount_text);
    // The memory regions and the process's state (`state::save_process`)
    // follow the head in the blob. They are taken once the child has been
    // started, so they are put in place last.
    let head = w.written();
    let io = |error: std::io::Error| {
        -(crate::errno::from_darwin(error.raw_os_error().unwrap_or(libc::EIO)) as i64)
    };
    let (fork_lease, epoch) = mapping_lease()?;
    let mut pager = super::super::verity_pager::ForkSnapshot::capture().map_err(io)?;
    let own = OWN_FDS.write();
    let fd_guard = fdtab::lifecycle();
    let files = fdtab::fork_guest_snapshot().map_err(|error| -(error as i64))?;
    state::save_files(&mut w, &mount_text, &files.slots);
    crate::sys::epoll::save_edges(&mut w).map_err(|error| -(error as i64))?;
    let diag = crate::diag::log_fd();
    if !files.slots.contains(&diag) {
        w.retain_private(diag);
    }
    let private_receipts = w.take_private().map_err(|error| -(error as i64))?;
    let mut transfers = pager.private_fds();
    {
        use std::os::fd::AsRawFd;
        let mut targets: HashSet<_> = transfers.iter().map(|&(_, target)| target).collect();
        targets.reserve(private_receipts.len() + files.owners.len());
        for receipt in private_receipts.iter().chain(&files.owners) {
            if targets.insert(receipt.target()) {
                transfers.push((receipt.source().as_raw_fd(), receipt.target()));
            }
        }
    }
    // Exit must see the handover before a child can own our send right.
    let _pending = Pending::begin();
    if super::super::thread::group_exiting() {
        return Err(-(EAGAIN as i64));
    }
    let port = new_port()?;
    let mut inherited = crate::sys::epoll::group_files(&files.slots);
    inherited.extend(setup.shared_files);
    let spawned = spawn(exe, runtime, &files, &transfers, port, &inherited);
    // Its reclaim would wait for the epoch this thread holds.
    debug_assert!(!fdtab::reclaim_pending());
    drop(fd_guard);
    drop(own);

    let pid = match spawned {
        Ok(pid) => {
            if let Err(error) = crate::vfs::publish_fork_mounts(pid, &mount_text) {
                abandon(pid, port);
                return Err(-(error as i64));
            }
            // Before the handover: the child keeps this entry.
            if let Err(error) = crate::sys::cred::note_child(pid) {
                abandon(pid, port);
                return Err(-(error as i64));
            }
            if let Err(error) = crate::sys::pty_owner::inherit_child(pid) {
                abandon(pid, port);
                return Err(-(error as i64));
            }
            if unsafe { libc::kill(pid, libc::SIGCONT) } != 0 {
                let error = errno::last();
                abandon(pid, port);
                return Err(-(error as i64));
            }
            pid
        }
        Err(e) => {
            // SAFETY: our port's send and receive rights.
            unsafe {
                mach_port_deallocate(task(), port);
                mach_port_mod_refs(task(), port, MACH_PORT_RIGHT_RECEIVE, -1);
            }
            return Err(e);
        }
    };
    // The memory is copied while the child starts (exec, dyld, the
    // runtime's own set-up); it asks for its state only after that. The
    // verified mappings' page states are held still meanwhile.
    let snap = pager.freeze().map_err(io).and_then(|frozen| {
        let snap = snapshot();
        drop(frozen);
        snap
    });
    let snap = match snap {
        Ok(snap) => snap,
        Err(error) => {
            drop(epoch);
            abandon(pid, port);
            return Err(error);
        }
    };
    let mut memory = Writer::default();
    save_regions(&mut memory, &snap.regions);
    state::save_process(&mut memory);
    let written = pager.write(&mut w);
    drop(epoch);
    if let Err(error) = written {
        abandon(pid, port);
        return Err(io(error));
    }
    w.seq(files.flags.iter(), |w, (fd, cloexec, status)| {
        w.i32(*fd);
        w.bool(*cloexec);
        w.i32(*status);
    });
    let mut blob = w.into_bytes();
    blob.splice(head..head, memory.into_bytes());
    // The caller cannot return until the child has restored its task.
    // Serve it here so a failed transfer cannot look like a successful fork.
    if let Err(error) = serve(port, snap, blob, fork_lease) {
        reap_unpublished(pid);
        return Err(error);
    }
    Ok(pid)
}

pub(super) struct Pending;

impl Pending {
    pub(super) fn begin() -> Self {
        *lock(&HANDOVERS.0) += 1;
        Self
    }
}

impl Drop for Pending {
    fn drop(&mut self) {
        *lock(&HANDOVERS.0) -= 1;
        HANDOVERS.1.notify_all();
    }
}

/// Handovers in progress, and a wakeup when one ends.
static HANDOVERS: (Mutex<usize>, Condvar) = (Mutex::new(0), Condvar::new());

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Before this process ends or execs: let the children it forked take
/// their state first (each within the handover timeout).
pub fn wait_handovers() {
    let deadline = Instant::now() + Duration::from_millis(HANDOVER_TIMEOUT_MS as u64);
    let mut n = lock(&HANDOVERS.0);
    while *n > 0 {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return;
        }
        n = HANDOVERS
            .1
            .wait_timeout(n, left)
            .map_or_else(|e| e.into_inner().0, |r| r.0);
    }
}

/// Kill and reap a spawned child that is not handed its state, and drop
/// our rights to its port.
fn abandon(pid: i32, port: Port) {
    reap_unpublished(pid);
    // SAFETY: our port's send and receive rights.
    unsafe {
        mach_port_deallocate(task(), port);
        mach_port_mod_refs(task(), port, MACH_PORT_RIGHT_RECEIVE, -1);
    }
}

pub(super) fn reap_unpublished(pid: i32) {
    // Only signal a still-live child. It may already have died while
    // restoring its descriptors, or have been collected by another waiter.
    let mut options = libc::WNOHANG;
    loop {
        // SAFETY: waiting for the child created by this call.
        let result = unsafe { libc::waitpid(pid, std::ptr::null_mut(), options) };
        if result == pid {
            super::super::cred::forget(pid);
            return;
        }
        if result == 0 {
            // SAFETY: this is our unpublished child.
            if unsafe { libc::kill(pid, libc::SIGKILL) } != 0 {
                let error = errno::last();
                if error != errno::ESRCH {
                    crate::diag!("[linux-abi] fork cleanup kill pid={pid} errno={error}");
                    return;
                }
            }
            options = 0;
        } else if errno::last() != errno::EINTR {
            crate::diag!("[linux-abi] fork cleanup pid={pid} errno={}", errno::last());
            return;
        }
    }
}

fn new_port() -> Result<Port, i64> {
    let mut port = 0;
    // SAFETY: a fresh receive right with one send right.
    unsafe {
        if mach_port_allocate(task(), MACH_PORT_RIGHT_RECEIVE, &mut port) != 0 {
            return Err(-(EAGAIN as i64));
        }
        if mach_port_insert_right(task(), port, port, MACH_MSG_TYPE_MAKE_SEND) != 0 {
            mach_port_mod_refs(task(), port, MACH_PORT_RIGHT_RECEIVE, -1);
            return Err(-(EAGAIN as i64));
        }
    }
    Ok(port)
}

/// `posix_spawn` `linux-run --fork-child KQUEUES` with the fds and `port`.
/// KQUEUES are the fd numbers of the guest's kqueues, which the child holds
/// with placeholders from its start until it has rebuilt them.
fn spawn(
    exe: &CString,
    runtime: &[CString],
    files: &fdtab::ForkFiles,
    private_fds: &[(i32, i32)],
    port: Port,
    inherited: &[i32],
) -> Result<i32, i64> {
    let kqueues = reservation_text(&files.queues, &files.flags, private_fds, inherited)?;
    let mut argv: Vec<*const libc::c_char> = vec![exe.as_ptr()];
    argv.extend(runtime.iter().map(|a| a.as_ptr()));
    let fork_child = c"--fork-child";
    argv.extend([fork_child.as_ptr(), kqueues.as_ptr(), std::ptr::null()]);
    spawn_program_suspended(exe, &argv, private_fds, port, true, inherited)
}
fn reservation_text(
    kqueues: &[i32],
    fds: &[(i32, bool, i32)],
    transfers: &[(i32, i32)],
    inherited: &[i32],
) -> Result<CString, i64> {
    // Only format numbers here. spawn_program_suspended validates the
    // transfers under the fd lifecycle lock before installing file actions.
    let guest: HashSet<_> = fds.iter().map(|&(fd, ..)| fd).collect();
    let queues = kqueues
        .iter()
        .map(i32::to_string)
        .collect::<Vec<_>>()
        .join(",");
    let relocations = transfers
        .iter()
        .filter(|(_, target)| *target >= 10240)
        .map(|(source, target)| format!("{source}:{target}"))
        .collect::<Vec<_>>()
        .join(",");
    let private = transfers
        .iter()
        .filter(|(_, target)| !guest.contains(target))
        .map(|(_, target)| target.to_string())
        .chain(inherited.iter().map(i32::to_string))
        .collect::<Vec<_>>()
        .join(",");
    CString::new(format!("{queues};{relocations};{private}"))
        .map_err(|_| -(crate::errno::EINVAL as i64))
}
#[cfg(test)]
fn spawn_program(
    exe: &CString,
    argv: &[*const libc::c_char],
    transfers: &[(i32, i32)],
    port: Port,
) -> Result<i32, i64> {
    spawn_program_suspended(exe, argv, transfers, port, false, &[])
}
fn spawn_program_suspended(
    exe: &CString,
    argv: &[*const libc::c_char],
    transfers: &[(i32, i32)],
    port: Port,
    suspended: bool,
    inherited: &[i32],
) -> Result<i32, i64> {
    validate_transfers(transfers)?;
    if inherited.iter().any(|&fd| {
        !(3..10240).contains(&fd)
            || !fdtab::is_hidden(fd)
            || fdtab::visible(fd)
            || transfers
                .iter()
                .any(|&(source, target)| source == fd || target == fd)
    }) {
        return Err(-(crate::errno::EBADF as i64));
    }
    struct Setup {
        attr: libc::posix_spawnattr_t,
        actions: libc::posix_spawn_file_actions_t,
    }
    impl Drop for Setup {
        fn drop(&mut self) {
            unsafe {
                if !self.actions.is_null() {
                    libc::posix_spawn_file_actions_destroy(&mut self.actions);
                }
                if !self.attr.is_null() {
                    libc::posix_spawnattr_destroy(&mut self.attr);
                }
            }
        }
    }
    let mut setup = Setup {
        attr: std::ptr::null_mut(),
        actions: std::ptr::null_mut(),
    };
    let mut pid = 0;
    let checked = |error: i32| {
        if error == 0 {
            Ok(())
        } else {
            Err(-(errno::from_darwin(error) as i64))
        }
    };
    unsafe {
        checked(libc::posix_spawnattr_init(&mut setup.attr))?;
        aim_process::disclaim(&mut setup.attr).map_err(|error| {
            -(errno::from_darwin(error.raw_os_error().unwrap_or(libc::ENOSYS)) as i64)
        })?;
        checked(libc::posix_spawn_file_actions_init(&mut setup.actions))?;
        let mut all: libc::sigset_t = 0;
        libc::sigfillset(&mut all);
        let none: libc::sigset_t = 0;
        checked(libc::posix_spawnattr_setsigdefault(&mut setup.attr, &all))?;
        checked(libc::posix_spawnattr_setsigmask(&mut setup.attr, &none))?;
        checked(libc::posix_spawnattr_setflags(
            &mut setup.attr,
            (libc::POSIX_SPAWN_CLOEXEC_DEFAULT
                | libc::POSIX_SPAWN_SETSIGDEF
                | libc::POSIX_SPAWN_SETSIGMASK
                | if suspended { 0x80 } else { 0 }) as i16,
        ))?;
        let mut ports = [port];
        checked(posix_spawnattr_set_registered_ports_np(
            &mut setup.attr,
            ports.as_mut_ptr(),
            1,
        ))?;
        // Closing even a temporary duplicate releases the parent's
        // process-scoped record locks on the shared file table.
        for &fd in inherited {
            checked(posix_spawn_file_actions_addinherit_np(
                &mut setup.actions,
                fd,
            ))?;
        }
        for &(source, target) in transfers {
            checked(if target >= 10240 {
                posix_spawn_file_actions_addinherit_np(&mut setup.actions, source)
            } else {
                libc::posix_spawn_file_actions_adddup2(&mut setup.actions, source, target)
            })?;
        }
        checked(libc::posix_spawn(
            &mut pid,
            exe.as_ptr(),
            &setup.actions,
            &setup.attr,
            argv.as_ptr() as *const *mut libc::c_char,
            *_NSGetEnviron() as *const *mut libc::c_char,
        ))?;
    }
    Ok(pid)
}

#[cfg(test)]
mod namespace_receipt_tests;

#[cfg(test)]
mod tests;

#[cfg(test)]
mod fd_owner_tests;
