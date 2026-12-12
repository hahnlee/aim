//! Native guest fork. Only the calling host thread may
//! exist at fork. Active host modules require spawn.
//! Contended std RwLocks on Darwin can trap in a dispatch semaphore
//! after fork. Runtime reader/writer locks use parking_lot's pthreads.
use super::{
    child_started,
    spawn::{self, ChildSetup},
    state,
};
use crate::{
    context::{self, GuestContext},
    errno::{self, EAGAIN, EIO},
    sys::{cred, fdtab, park, posix_locks, procfs, ptimer, pty_owner, signal, thread, wait},
};
use std::{
    io::{Read, Write},
    os::{fd::AsRawFd, unix::net::UnixStream},
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

static ENABLED: AtomicBool = AtomicBool::new(false);

pub fn enable_native_fork() {
    ENABLED.store(true, Ordering::Relaxed);
}

pub(crate) fn enabled() -> bool {
    ENABLED.load(Ordering::Relaxed)
}

fn host_threads() -> Option<i32> {
    // SAFETY: Darwin fills a local task-info record.
    unsafe {
        let mut info: libc::proc_taskinfo = std::mem::zeroed();
        let size = size_of_val(&info) as i32;
        let n = libc::proc_pidinfo(
            libc::getpid(),
            libc::PROC_PIDTASKINFO,
            0,
            (&raw mut info).cast(),
            size,
        );
        (n == size).then_some(info.pti_threadnum)
    }
}

pub(super) fn blocker(flags: u64, setup: &ChildSetup) -> Option<&'static str> {
    if !enabled() {
        return Some("disabled");
    }
    if setup.traced.is_some() {
        return Some("traced");
    }
    if setup.thread_of.is_some() {
        return Some("own-files-thread");
    }
    let flags = flags & !(super::CLONE_CHILD_SETTID | super::CLONE_CHILD_CLEARTID);
    if flags != 17 && flags != (super::CLONE_VM | super::CLONE_VFORK | 17) {
        return Some("flags");
    }
    if crate::hostcall::used() {
        return Some("host-module");
    }
    if thread::with_table(|t| t.len() != 1) {
        return Some("guest-threads");
    }
    if ptimer::any() {
        return Some("posix-timer");
    }
    if let Some((_, kind)) =
        fdtab::fds_where(|k| matches!(k, fdtab::Kind::Timer(_) | fdtab::Kind::Binder(_))).first()
    {
        return Some(if matches!(kind, fdtab::Kind::Timer(_)) {
            "timerfd"
        } else {
            "binder"
        });
    }
    if pty_owner::connected() {
        return Some("pty");
    }
    if aim_host_gpu::fork_state()[0] != 0 {
        return Some("gpu");
    }
    let expected = 2 + park::worker_count() + crate::started_verity_client().is_some() as i32;
    // clear_child_tid wakes the joiner before pthread_exit retires the
    // Mach thread. Only retry surplus threads after all guest peers left.
    let mut count = host_threads();
    if count.is_some_and(|n| n > expected) {
        let deadline = std::time::Instant::now() + Duration::from_millis(10);
        while count.is_some_and(|n| n > expected) && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_micros(50));
            count = host_threads();
        }
    }
    (count != Some(expected)).then_some("host-threads")
}

fn io(e: std::io::Error) -> i32 {
    errno::from_darwin(e.raw_os_error().unwrap_or(libc::EIO))
}

pub(super) fn fork(ctx: &mut GuestContext, setup: &ChildSetup) -> Result<i32, i64> {
    launch(ctx, setup).map_err(|e| -(e as i64))
}

fn launch(ctx: &mut GuestContext, setup: &ChildSetup) -> Result<i32, i32> {
    let mounts = crate::vfs::fork_mounts_text(false)?;
    let mut w = state::Writer::default();
    procfs::fork_save(&mut w);
    signal::fork_save(&mut w);
    thread::fork_save(&mut w);
    crate::sys::cgroup::fork_save(&mut w);
    let blob = w.into_bytes();
    let mut queues = Vec::new();
    for fd in fdtab::kqueue_fds() {
        // SAFETY: only read descriptor flags.
        let (flags, status) = unsafe {
            (
                libc::fcntl(fd, libc::F_GETFD),
                libc::fcntl(fd, libc::F_GETFL),
            )
        };
        if flags < 0 || status < 0 {
            return Err(errno::last());
        }
        queues.push((
            fd,
            flags & libc::FD_CLOEXEC != 0,
            status & (libc::O_NONBLOCK | libc::O_ASYNC),
        ));
    }
    let (mut parent, mut child) = UnixStream::pair().map_err(io)?;
    for stream in [&parent, &child] {
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .map_err(io)?;
    }
    for (_, kind) in fdtab::fds_where(|k| matches!(k, fdtab::Kind::Event(_))) {
        if let fdtab::Kind::Event(event) = kind {
            crate::sys::event::share_event(&event)?;
        }
    }
    park::retire_idle_worker()?;
    let (lease, epoch) = spawn::mapping_lease().map_err(|e| (-e) as i32)?;
    // Only this guest thread can add mappings. The lease now excludes
    // enables, so release the VM lock before joining the control worker.
    drop(epoch);
    let channel = crate::VERITY_RUNTIME
        .lock()
        .unwrap()
        .as_mut()
        .map(|runtime| runtime.pause())
        .transpose()
        .map_err(io)?;
    let resume = move || {
        if let Some(channel) = channel {
            crate::VERITY_RUNTIME
                .lock()
                .unwrap()
                .as_mut()
                .unwrap()
                .restart(channel)
                .expect("restart verity worker");
        }
        signal::restart_router(false);
    };
    signal::stop_router();
    // pthread_join can return just before Darwin retires the Mach thread.
    let deadline = std::time::Instant::now() + Duration::from_millis(5);
    while host_threads() != Some(1) {
        if std::time::Instant::now() < deadline {
            std::thread::yield_now();
            continue;
        }
        resume();
        return Err(EAGAIN);
    }
    // SAFETY: the signal router has joined and no other host thread
    // remains. Defer delivery until inherited pending signals are reset.
    let mut old = 0;
    let all = !0;
    let err = unsafe { libc::pthread_sigmask(libc::SIG_SETMASK, &all, &mut old) };
    if err != 0 {
        resume();
        return Err(errno::from_darwin(err));
    }
    // Neither process may refill a pooled proc file the other inherited.
    procfs::fork_prepare();
    // SAFETY: only the calling host thread remains after the checks above.
    let pid = unsafe { libc::fork() };
    let error = errno::last();
    if pid == 0 {
        drop(parent);
        drop(resume);
        drop(lease);
        crate::VERITY_RUNTIME.lock().unwrap().take();
        posix_locks::reset_fork();
        let result = restore(ctx, setup, &mut child, &queues, &blob, old);
        if let Err(e) = result {
            crate::diag!("[native-fork] restore {} errno={e}", std::process::id());
            let _ = child.write_all(&e.to_le_bytes());
            unsafe { libc::_exit(127) }
        }
        return Ok(0);
    }
    drop(child);
    // SAFETY: old is the valid mask saved immediately before fork.
    assert_eq!(
        unsafe { libc::pthread_sigmask(libc::SIG_SETMASK, &old, std::ptr::null_mut()) },
        0
    );
    resume();
    if pid < 0 {
        return Err(error);
    }
    let publish = || -> Result<(), i32> {
        crate::vfs::publish_fork_mounts(pid, &mounts)?;
        cred::note_child(pid);
        pty_owner::inherit_child(pid)?;
        parent.write_all(&[1]).map_err(io)?;
        let mut ack = [0; 4];
        parent.read_exact(&mut ack).map_err(io)?;
        match i32::from_le_bytes(ack) {
            0 => {
                let mut member = [0; 8];
                parent.read_exact(&mut member).map_err(io)?;
                if let Some(lease) = lease {
                    lease
                        .child_published(u64::from_le_bytes(member))
                        .map_err(io)?;
                }
                parent.write_all(&[1]).map_err(io)
            }
            e => Err(e),
        }
    };
    if let Err(e) = publish() {
        crate::diag!("[native-fork] publish pid={pid} errno={e}");
        // SAFETY: this child has not been handed to the guest yet.
        unsafe {
            libc::kill(pid, libc::SIGKILL);
            while libc::waitpid(pid, std::ptr::null_mut(), 0) < 0 && errno::last() == errno::EINTR {
            }
        }
        cred::forget(pid);
        return Err(e);
    }
    crate::diag!(
        "[native-fork] ready pid={pid} parent={}",
        std::process::id()
    );
    Ok(pid)
}

fn restore(
    ctx: &mut GuestContext,
    setup: &ChildSetup,
    child: &mut UnixStream,
    queues: &[(i32, bool, i32)],
    blob: &[u8],
    old: libc::sigset_t,
) -> Result<(), i32> {
    // Hold every missing kqueue number before opening any new files.
    for &(fd, _, _) in queues {
        // SAFETY: the guest owned this slot before Darwin discarded its kqueue.
        if unsafe { libc::dup2(child.as_raw_fd(), fd) } < 0 {
            return Err(errno::last());
        }
    }
    // A nested child must not prolong its grandparent's vfork wait.
    super::finish_vfork()?;
    if let Some((rd, wr)) = setup.vfork {
        // SAFETY: the child owns its copies of both pipe ends.
        if unsafe { libc::close(rd) } < 0 {
            return Err(errno::last());
        }
        super::hold_vfork(fdtab::hide(wr));
    }
    crate::patch::realias_after_fork()?;
    child.read_exact(&mut [0]).map_err(io)?;
    context::set_thread_group(unsafe { libc::getpid() });
    let mut reader = state::Reader::new(blob);
    crate::sys::procrec::restore_native_record(&mut reader)?;
    cred::reopen_fork_entry()?;
    thread::rebind_fork_child(ctx);
    signal::fork_restore(&mut reader);
    thread::fork_restore(&mut reader);
    crate::sys::cgroup::fork_restore(&mut reader);
    if !reader.ok() {
        return Err(EIO);
    }
    wait::after_fork_child()?;
    fdtab::after_fork_child()?;
    for &(fd, flags, status) in queues {
        spawn::restore_descriptor_flags(fd, flags, status)?;
    }
    posix_locks::attach_fork()?;
    crate::sys::sharedfile::reset_child();
    crate::sys::binder::reconnect_child()?;
    if crate::VERITY_PENDING.lock().unwrap().is_none() {
        crate::start_verity_runtime().map_err(|_| EIO)?;
    }
    crate::sys::verity_pager::restore_memberships().map_err(io)?;
    let member = crate::started_verity_client().map_or(0, |c| c.member);
    child_started(ctx, setup.stack, setup.set_tid, setup.clear_tid);
    signal::restart_router(true);
    let err = unsafe { libc::pthread_sigmask(libc::SIG_SETMASK, &old, std::ptr::null_mut()) };
    if err != 0 {
        return Err(errno::from_darwin(err));
    }
    child.write_all(&0i32.to_le_bytes()).map_err(io)?;
    child.write_all(&member.to_le_bytes()).map_err(io)?;
    child.read_exact(&mut [0]).map_err(io)
}
