//! fork and vfork: `clone` without CLONE_VM, and CLONE_VFORK.
//!
//! Eligible headless and GPU proxy callers use Darwin fork. Otherwise
//! a fresh linux-run takes over a copy-on-write snapshot
//! of guest memory and runtime state ([`spawn`], [`state`], docs/fork.md).
//! Direct Metal needs spawn for access to XPC shader compilation.
//! The child resumes the forking thread's registers with 0 in x0, as its main thread
//! ([`child_started`] applies the clone flags there).
//!
//! `vfork` (CLONE_VM | CLONE_VFORK) is a fork whose parent waits until the
//! child execs or exits, which is all POSIX lets a vfork child do. The
//! wait is a close-on-exec pipe the child holds.
//!
//! CLONE_FILES without CLONE_VM uses a process and synchronizes guest
//! descriptor changes through the process agents (shared_files, #595).

pub(crate) mod native;
pub(crate) mod spawn;
pub(crate) mod state;

use super::sigframe::Cpu;
use crate::context::GuestContext;
use crate::errno::{self, EINVAL};

const CSIGNAL: u64 = 0xff;
const CLONE_VM: u64 = 0x100;
const CLONE_FS: u64 = 0x200;
const CLONE_SYSVSEM: u64 = 0x40000;
const CLONE_FILES: u64 = 0x400;
const CLONE_SIGHAND: u64 = 0x800;
const CLONE_PIDFD: u64 = 0x1000;
const CLONE_VFORK: u64 = 0x4000;
const CLONE_PARENT: u64 = 0x8000;
const CLONE_THREAD: u64 = 0x10000;
const CLONE_NEWNS: u64 = 0x20000;
const CAP_SYS_ADMIN: u32 = 21;
const CLONE_SETTLS: u64 = 0x80000;
const CLONE_PARENT_SETTID: u64 = 0x10_0000;
const CLONE_CHILD_CLEARTID: u64 = 0x20_0000;
const CLONE_CHILD_SETTID: u64 = 0x100_0000;
const CLONE_NEWCGROUP: u64 = 0x200_0000;
const CLONE_NEWUTS: u64 = 0x400_0000;
const CLONE_NEWIPC: u64 = 0x800_0000;
const CLONE_NEWUSER: u64 = 0x1000_0000;
const CLONE_NEWPID: u64 = 0x2000_0000;
const CLONE_NEWNET: u64 = 0x4000_0000;
const CLONE_NEWTIME: u64 = 0x80;

/// Sharing a process cannot do with another Darwin process, and namespaces
/// (answered unsupported, ADR 0012).
const UNSUPPORTED: u64 = CLONE_FS
    | CLONE_SIGHAND
    | CLONE_THREAD
    | CLONE_PARENT
    | CLONE_NEWCGROUP
    | CLONE_NEWUTS
    | CLONE_NEWIPC
    | CLONE_NEWUSER
    | CLONE_NEWPID
    | CLONE_NEWNET;

/// Whether a `clone` with these flags creates a process (handled here)
/// rather than a thread.
pub fn is_fork(flags: u64) -> bool {
    flags & CLONE_VM == 0
        || flags & (CLONE_VFORK | CLONE_THREAD) == CLONE_VFORK
        || is_own_files_thread(flags)
}

/// A thread with its own file table (CLONE_THREAD without CLONE_FILES):
/// bionic's debuggerd handler runs its dispatch "pseudothread" so, and
/// the pseudothread closes every fd it has. Darwin threads share one
/// table, so it runs as a forked process instead: its file table is its
/// own, its writes to memory stay its own (the handler reads none back),
/// and the parent sees the tid handshake the handler waits on
/// (CLONE_CHILD_SETTID, then CLONE_CHILD_CLEARTID with a futex wake when
/// it ends). It is a thread of the parent's in `/proc/<pid>/task`, and
/// its children's parent is the parent's process, as crash_dump checks.
fn is_own_files_thread(flags: u64) -> bool {
    flags & (CLONE_THREAD | CLONE_VM | CLONE_FILES) == CLONE_THREAD | CLONE_VM
}

/// The parent's side of an own-files thread's tid handshake: `tid` at
/// `child_tid` now, and 0 plus a futex wake once the process `pid` ends.
/// The layer reaps it; the guest never forked it.
fn own_files_thread_started(pid: i32, r: &Request) {
    super::procrec::foreign(pid, &super::thread::name());
    if r.flags & CLONE_CHILD_CLEARTID == 0 || r.child_tid == 0 {
        std::thread::spawn(move || {
            reap(pid);
            super::procrec::gone(pid);
        });
    }
    if r.child_tid == 0 {
        return;
    }
    // SAFETY: guest word named by CLONE_CHILD_SETTID/CLEARTID.
    unsafe {
        if r.flags & CLONE_CHILD_SETTID != 0 {
            // Linux ignores a failed TID store during clone/exit.
            let _ = super::user_memory::write_value(r.child_tid, &(pid as i32));
        }
    }
    if r.flags & CLONE_CHILD_CLEARTID == 0 {
        return;
    }
    let addr = r.child_tid;
    std::thread::spawn(move || {
        reap(pid);
        super::procrec::gone(pid);
        // SAFETY: the guest's tid word; the guest waits on it.
        // mm_release ignores put_user failure and still wakes the futex.
        let _ = unsafe { super::user_memory::write_value(addr, &0i32) };
        super::futex::wake_one(addr);
    });
}

/// Reap the process that stands for an own-files thread.
fn reap(pid: i32) {
    let mut status = 0;
    // SAFETY: waiting for our child.
    while unsafe { libc::waitpid(pid, &mut status, 0) } < 0 && errno::last() == errno::EINTR {}
}

/// `struct clone_args` flags of a `clone3` call, for [`is_fork`].
pub fn clone3_flags(a: [u64; 6]) -> Result<u64, i64> {
    if a[1] < 64 {
        return Ok(0);
    }
    // SAFETY: guest struct clone_args of at least 64 bytes.
    Ok(user_read!(a[0], u64))
}

struct Request {
    flags: u64,
    stack: u64,
    parent_tid: u64,
    child_tid: u64,
    tls: u64,
    /// Where CLONE_PIDFD stores the pidfd.
    pidfd: u64,
}

/// clone(flags, stack, parent_tid, tls, child_tid) (arm64 argument order).
pub fn clone(ctx: &mut GuestContext, a: [u64; 6]) -> i64 {
    let flags = a[0];
    // clone() reports the pidfd through parent_tid, so both cannot be used.
    if flags & CLONE_PIDFD != 0 && flags & CLONE_PARENT_SETTID != 0 {
        return -(EINVAL as i64);
    }
    fork(
        ctx,
        Request {
            flags,
            stack: a[1],
            parent_tid: a[2],
            tls: a[3],
            child_tid: a[4],
            pidfd: a[2],
        },
    )
}

/// clone3(args, size): struct clone_args { flags, pidfd, child_tid,
/// parent_tid, exit_signal, stack, stack_size, tls, ... }.
pub fn clone3(ctx: &mut GuestContext, a: [u64; 6]) -> i64 {
    if a[1] < 64 {
        return -(EINVAL as i64);
    }
    // SAFETY: guest struct clone_args of at least 64 bytes.
    let f = user_read!(a[0], [u64; 8]);
    if f[0] & CSIGNAL != 0 || f[4] > 64 {
        return -(EINVAL as i64);
    }
    fork(
        ctx,
        Request {
            flags: f[0] | f[4],
            stack: if f[5] != 0 { f[5] + f[6] } else { 0 },
            parent_tid: f[3],
            child_tid: f[2],
            tls: f[7],
            pidfd: f[1],
        },
    )
}

// Darwin closes this private writer on exec or exit. In-place exec
// commits within the same host process and must release it explicitly.
static VFORK_WRITER: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(-1);

fn hold_vfork(fd: i32) {
    VFORK_WRITER.store(fd, std::sync::atomic::Ordering::Relaxed);
}

pub(super) fn finish_vfork() -> Result<(), errno::Errno> {
    let fd = VFORK_WRITER.swap(-1, std::sync::atomic::Ordering::Relaxed);
    if fd >= 0 {
        super::fdtab::close_fork_private(fd)?;
    }
    Ok(())
}

fn fork(ctx: &mut GuestContext, mut r: Request) -> i64 {
    if r.flags & CLONE_NEWNS != 0 {
        if r.flags & CLONE_FS != 0 {
            return -(EINVAL as i64);
        }
        if !super::cred::capable(CAP_SYS_ADMIN) {
            return -(crate::errno::EPERM as i64);
        }
    }
    let shares_memory = r.flags & CLONE_VM != 0;
    let own_files_thread = is_own_files_thread(r.flags);
    if own_files_thread {
        r.flags &= !(CLONE_THREAD | CLONE_SIGHAND | CLONE_VM | CLONE_FS | CLONE_SYSVSEM);
    }
    // The exit signal (CSIGNAL) is always SIGCHLD on Darwin.
    if r.flags & (UNSUPPORTED | CLONE_NEWTIME) != 0 {
        return -(EINVAL as i64);
    }
    if r.flags & CLONE_PIDFD != 0 {
        user_try!(super::user_memory::prepare_write(r.pidfd, 4));
    }
    let Some(runtime) = super::exec::launch_args() else {
        return -(libc::ENOEXEC as i64);
    };
    if let Err(error) = super::posix_locks::check_fork_namespace() {
        return -(error as i64);
    }
    let share_files = r.flags & CLONE_FILES != 0;
    let files = match super::shared_files::begin(share_files) {
        Ok(files) => files,
        Err(e) => return -(e as i64),
    };
    let queues = match super::epoll::fork_groups(!share_files) {
        Ok(queues) => queues,
        Err(error) => return -(error as i64),
    };
    let vfork = r.flags & CLONE_VFORK != 0;
    let mut done = [-1i32; 2];
    // SAFETY: plain pipe creation; both ends close on exec.
    if vfork && unsafe { libc::pipe(done.as_mut_ptr()) } < 0 {
        return -(errno::last() as i64);
    }
    for fd in done.into_iter().filter(|&fd| fd >= 0) {
        // SAFETY: our pipe.
        unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) };
    }
    let traced = super::ptrace::clone_event(r.flags);
    let setup = spawn::ChildSetup {
        shared_files: files.as_ref().filter(|_| share_files).map(|f| f.fd()),
        stack: r.stack,
        shares_memory,
        new_mount_namespace: r.flags & CLONE_NEWNS != 0,
        tls: (r.flags & CLONE_SETTLS != 0).then_some(r.tls),
        set_tid: if r.flags & CLONE_CHILD_SETTID != 0 {
            r.child_tid
        } else {
            0
        },
        clear_tid: if r.flags & CLONE_CHILD_CLEARTID != 0 {
            r.child_tid
        } else {
            0
        },
        vfork: vfork.then_some((done[0], done[1])),
        traced: traced.as_ref().map(|e| (e.tracer, e.options)),
        // SAFETY: trivial.
        thread_of: own_files_thread.then(|| unsafe { libc::getpid() }),
    };
    let (result, blocker) = match native::prepare(r.flags, &setup) {
        Ok(prepared) => (native::fork(ctx, &setup, prepared), None),
        Err(reason) => {
            // A signal or a failed handover can interrupt spawn before
            // there is a child PID to report.
            if native::enabled() {
                crate::diag!(
                    "[native-fork] fallback parent={} reason={reason} flags={:#x}",
                    std::process::id(),
                    r.flags
                );
            }
            (spawn::fork(ctx, &setup, runtime), Some(reason))
        }
    };
    drop(queues);
    drop(files);
    let pid = match result {
        Ok(0) => return 0,
        Ok(pid) => pid,
        Err(e) => {
            if native::enabled() {
                let path = if blocker.is_some() { "spawn" } else { "native" };
                crate::diag!(
                    "[native-fork] failed parent={} path={path} flags={:#x} errno={}",
                    std::process::id(),
                    r.flags,
                    -e
                );
            }
            for fd in done.into_iter().filter(|&fd| fd >= 0) {
                // SAFETY: our pipe.
                unsafe { libc::close(fd) };
            }
            return e;
        }
    };
    if let Some(reason) = blocker.filter(|_| native::enabled()) {
        crate::diag!(
            "[native-fork] spawn pid={pid} parent={} reason={reason} flags={:#x}",
            std::process::id(),
            r.flags
        );
    }
    if own_files_thread {
        own_files_thread_started(pid, &r);
    }
    // SAFETY: guest pointers named by the caller's flags.
    unsafe {
        if r.flags & CLONE_PARENT_SETTID != 0 && r.parent_tid != 0 {
            // copy_process does not fail a created child for parent_tid.
            let _ = super::user_memory::write_value(r.parent_tid, &pid);
        }
        if r.flags & CLONE_PIDFD != 0 {
            let fd = super::wait::open_pidfd(pid, false);
            if fd < 0 {
                return fd;
            }
            if let Err(error) = super::user_memory::write_value(r.pidfd, &(fd as i32)) {
                super::fs::close([fd as u64, 0, 0, 0, 0, 0]);
                return -(error as i64);
            }
        }
    }
    if let Some(e) = &traced {
        super::ptrace::clone_stop(e, pid, &Cpu::from_ctx(ctx));
    }
    if vfork {
        // SAFETY: our pipe: read until the child's end closes.
        unsafe {
            libc::close(done[1]);
            let mut b = 0u8;
            while libc::read(done[0], (&mut b as *mut u8).cast(), 1) < 0
                && errno::last() == errno::EINTR
            {}
            libc::close(done[0]);
        }
    }
    pid as i64
}

/// In the child, on its main thread before it resumes: what the clone
/// flags ask of a new process. It returns 0.
fn child_started(
    ctx: &mut GuestContext,
    stack: u64,
    shares_memory: bool,
    set_tid: u64,
    clear_tid: u64,
) -> Result<(), errno::Errno> {
    if !shares_memory {
        super::mem::at_fork()?;
    }
    // SAFETY: trivial.
    let pid = unsafe { libc::getpid() };
    // A new process has no clear_child_tid unless it asked for one.
    super::thread::set_tid_address([clear_tid, 0, 0, 0, 0, 0]);
    if set_tid != 0 {
        // SAFETY: guest pointer in the child's copy of memory.
        // Linux ignores a failed child TID store after creating the child.
        let _ = unsafe { super::user_memory::write_value(set_tid, &pid) };
    }
    if stack != 0 {
        ctx.sp = stack;
    }
    ctx.x[0] = 0;
    Ok(())
}
