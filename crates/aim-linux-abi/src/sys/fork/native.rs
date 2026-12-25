//! Native guest fork. Other guest threads must acknowledge a lock-free
//! wait. Active host modules and unknown workers require spawn.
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
    sys::{
        cred, fdtab, park, posix_locks, procfs, ptimer, ptrace, pty_owner, signal, thread, uplink,
        wait,
    },
};
use std::{
    io::{Read, Write},
    os::{fd::AsRawFd, unix::net::UnixStream},
    sync::atomic::{AtomicBool, AtomicI32, Ordering, Ordering::SeqCst},
    time::Duration,
};
use thread::fork_wait::Peers;

// The interval timer, input and O_ASYNC watchers publish only waits outside all
// runtime locks. A negative count freezes both transitions until fork ends.
static IDLE: AtomicI32 = AtomicI32::new(0);

pub(in crate::sys) fn idle_wait(wait: impl FnOnce()) {
    let change = |delta| {
        while IDLE
            .try_update(SeqCst, SeqCst, |n| (n >= 0).then_some(n + delta))
            .is_err()
        {
            std::thread::sleep(Duration::from_micros(50));
        }
    };
    change(1);
    wait();
    change(-1);
}

struct Workers(i32);

impl Drop for Workers {
    fn drop(&mut self) {
        IDLE.store(self.0, SeqCst);
    }
}

static ENABLED: AtomicBool = AtomicBool::new(false);

pub fn enable_native_fork() {
    ENABLED.store(true, Ordering::Relaxed);
}

static SPAWN_FORKS: AtomicBool = AtomicBool::new(false);

/// Makes this process's own forks fresh processes, which Metal needs
/// (docs/fork.md); its children fork as any process does.
pub fn spawn_forks() {
    SPAWN_FORKS.store(true, Ordering::Relaxed);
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

pub(super) struct Prepared {
    agents: ptrace::IdleAgents,
    workers: Workers,
    peers: Peers,
    network: uplink::Paused,
}

pub(super) fn prepare(flags: u64, setup: &ChildSetup) -> Result<Prepared, &'static str> {
    if !enabled() {
        return Err("disabled");
    }
    if SPAWN_FORKS.load(Ordering::Relaxed) {
        return Err("spawn-forks");
    }
    let untraced = flags & thread::CLONE_UNTRACED != 0;
    let flags =
        flags & !(super::CLONE_CHILD_SETTID | super::CLONE_CHILD_CLEARTID | thread::CLONE_UNTRACED);
    // fork::fork has already stripped the thread-group flags for clones
    // with a private file table.
    let supported = if setup.thread_of.is_some() {
        flags == 0
    } else {
        // The common parent path installs pidfds and writes parent_tid.
        // The child restores its private namespace and TLS before return.
        let process = flags
            & !(super::CLONE_PARENT_SETTID
                | super::CLONE_PIDFD
                | super::CLONE_SETTLS
                | super::CLONE_NEWNS);
        process == 17
            || process == (super::CLONE_VM | super::CLONE_VFORK | 17)
            || process == super::CLONE_FILES
            || process == (super::CLONE_FILES | 17)
    };
    if !supported {
        return Err("flags");
    }
    let peers = Peers::hold().ok_or("guest-threads")?;
    if crate::hostcall::other_called() {
        return Err("host-module");
    }
    if pty_owner::blocks_fork() {
        return Err("pty");
    }
    if crate::hostcall::gpu_called() && !aim_host_gpu::can_reset_child() {
        return Err("gpu");
    }
    let network = uplink::Paused::hold().ok_or("uplink")?;
    let expected = 2
        + network.count()
        + peers.len()
        + park::worker_count()
        + crate::started_verity_client().is_some() as i32;
    // Give agents time to finish a request. Extend only while Darwin
    // still lists a known exiting guest pthread. Both counts must match.
    let start = std::time::Instant::now();
    let mut check = Duration::from_millis(10);
    let (agents, workers) = loop {
        let count = host_threads().ok_or("host-threads")?;
        let idle = IDLE.load(SeqCst);
        if idle >= 0
            && let Some(agents) = ptrace::IdleAgents::hold(count - expected - idle)
            && IDLE.compare_exchange(idle, -1, SeqCst, SeqCst).is_ok()
        {
            let workers = Workers(idle);
            if host_threads() == Some(count) {
                break (agents, workers);
            }
        }
        let elapsed = start.elapsed();
        if elapsed >= check {
            if elapsed >= Duration::from_millis(100) || !thread::retiring() {
                return Err("host-threads");
            }
            check = elapsed + Duration::from_millis(5);
        }
        std::thread::sleep(Duration::from_micros(50));
    };
    if !ptrace::can_fork(setup.traced, untraced) {
        return Err("traced");
    }
    Ok(Prepared {
        agents,
        workers,
        peers,
        network,
    })
}

fn io(e: std::io::Error) -> i32 {
    errno::from_darwin(e.raw_os_error().unwrap_or(libc::EIO))
}

pub(super) fn fork(
    ctx: &mut GuestContext,
    setup: &ChildSetup,
    prepared: Prepared,
) -> Result<i32, i64> {
    launch(ctx, setup, prepared).map_err(|e| -(e as i64))
}

fn launch(ctx: &mut GuestContext, setup: &ChildSetup, prepared: Prepared) -> Result<i32, i32> {
    let Prepared {
        agents,
        workers,
        peers,
        network,
    } = prepared;
    // Ordinary fork inherits the live mount table. Only CLONE_NEWNS
    // needs a serialized view for the child to install.
    let mounts = setup
        .new_mount_namespace
        .then(|| crate::vfs::fork_mounts_text(true))
        .transpose()?;
    let inherited = if mounts.is_none() {
        crate::vfs::mount_namespace_id()
    } else {
        None
    };
    let mut w = state::Writer::default();
    procfs::fork_save(&mut w);
    w.i32(cred::thread_nice(thread::gettid() as i32));
    signal::fork_save_thread(&mut w);
    thread::fork_save(&mut w);
    crate::sys::cgroup::fork_save(&mut w);
    crate::sys::epoll::save_edges(&mut w)?;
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
    for (_, kind) in fdtab::fds_where(|k| matches!(k, fdtab::Kind::Timer(_))) {
        if let fdtab::Kind::Timer(timer) = kind {
            timer.share()?;
        }
    }
    let timer = park::PausedTimer::hold()?;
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
    if thread::group_exiting() {
        resume();
        return Err(EAGAIN);
    }
    // pthread_join can return just before Darwin retires the Mach thread; on
    // a loaded host it takes milliseconds. fork(2) must not fail for that.
    let deadline = std::time::Instant::now() + Duration::from_secs(1);
    while host_threads()
        != Some(1 + agents.0 + workers.0 + network.count() + peers.len() + park::worker_count())
    {
        if std::time::Instant::now() < deadline {
            std::thread::yield_now();
            continue;
        }
        resume();
        return Err(EAGAIN);
    }
    // SAFETY: workers have joined or paused and peers are held. Defer delivery until inherited pending signals are reset.
    let mut old = 0;
    let all = !0;
    let err = unsafe { libc::pthread_sigmask(libc::SIG_SETMASK, &all, &mut old) };
    if err != 0 {
        resume();
        return Err(errno::from_darwin(err));
    }
    // Neither process may refill a pooled proc file the other inherited.
    // SAFETY: every other host thread acknowledged a private wait with
    // signals blocked and no runtime locks. The child discards its copies.
    let pid = unsafe { libc::fork() };
    let error = errno::last();
    if pid == 0 {
        let mut workers = workers;
        workers.0 = 0;
        drop(workers);
        crate::sys::fasync::reset_child();
        crate::sys::space::reset_child();
        wait::discard_reap_watches(&queues);
        crate::sys::itimer::reset_child();
        timer.discard();
        ptimer::reset_child();
        peers.discard();
        drop(parent);
        drop(resume);
        drop(lease);
        crate::VERITY_RUNTIME.lock().unwrap().take();
        // SAFETY: only the caller survived, with the proxy quiescent.
        unsafe { aim_host_gpu::reset_child() };
        aim_host_vulkan::forked();
        posix_locks::reset_fork();
        let result = agents.reset_child().and_then(|_| {
            restore(
                ctx,
                setup,
                &mut child,
                &queues,
                &blob,
                mounts.as_deref(),
                old,
                network,
            )
        });
        if let Err(e) = result {
            crate::diag!("[native-fork] restore {} errno={e}", std::process::id());
            let _ = child.write_all(&e.to_le_bytes());
            unsafe { libc::_exit(127) }
        }
        return Ok(0);
    }
    // Register only in the parent, before peers can resume and exit.
    let _pending = (pid > 0).then(spawn::Pending::begin);
    drop(child);
    // SAFETY: old is the valid mask saved immediately before fork.
    assert_eq!(
        unsafe { libc::pthread_sigmask(libc::SIG_SETMASK, &old, std::ptr::null_mut()) },
        0
    );
    drop(workers);
    drop(agents);
    drop(network);
    resume();
    drop(timer);
    drop(peers);
    if pid < 0 {
        return Err(error);
    }
    let publish = || -> Result<(), i32> {
        if let Some(text) = &mounts {
            crate::vfs::publish_fork_mounts(pid, text)?;
        } else {
            crate::vfs::publish_fork_namespace(pid, inherited.as_deref())?;
        }
        cred::note_child(pid)?;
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
        spawn::reap_unpublished(pid);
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
    mounts: Option<&str>,
    old: libc::sigset_t,
    network: uplink::Paused,
) -> Result<(), i32> {
    // Hold every missing kqueue number before opening any new files.
    for &(fd, _, _) in queues {
        // SAFETY: this slot held a guest kqueue or a private pin.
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
    cred::reopen_fork_entry(reader.i32())?;
    thread::rebind_fork_child(ctx);
    signal::fork_restore_thread(&mut reader);
    thread::fork_restore(&mut reader);
    crate::sys::cgroup::fork_restore(&mut reader);
    let cleared = crate::sys::epoll::load_edges(&mut reader);
    if !reader.ok() {
        return Err(EIO);
    }
    wait::after_fork_child()?;
    pty_owner::reconnect_child()?;
    fdtab::after_fork_child()?;
    crate::sys::epoll::restore_edges(&cleared)?;
    for &(fd, flags, status) in queues {
        // rebind_fork_child has already dropped the vanished peers' pins.
        if fdtab::visible(fd) {
            spawn::restore_descriptor_flags(fd, flags, status)?;
        }
    }
    if let Some(mounts) = mounts {
        // Use the same cloned owner the parent published for admission.
        crate::vfs::load_own_mounts(mounts)?;
    }
    // Prepare the independent transport during the lock broker round trip.
    // Inherit Binder ports only after the broker authenticates the child.
    posix_locks::attach_fork(crate::sys::binder::reconnect_child)?;
    crate::sys::sharedfile::reset_child();
    crate::sys::binder::inherit_child_ports()?;
    if crate::VERITY_CONFIG.get().is_none() {
        crate::start_verity_runtime().map_err(|_| EIO)?;
    }
    crate::sys::verity_pager::restore_memberships().map_err(io)?;
    let member = crate::started_verity_client().map_or(0, |c| c.member);
    if let Some(tp) = setup.tls {
        context::set_guest_tp(tp);
    }
    child_started(
        ctx,
        setup.stack,
        setup.shares_memory,
        setup.set_tid,
        setup.clear_tid,
    )?;
    if let Some(group) = setup.thread_of {
        crate::sys::procrec::set_tgid(group);
    }
    if let Some((tracer, options)) = setup.traced {
        ptrace::born_traced(thread::main_tid(), tracer, options);
    }
    super::super::shared_files::child(setup.shared_files)?;
    network.reset_child()?;
    crate::sys::evdev::restart_child().map_err(io)?;
    signal::restart_router(true);
    let err = unsafe { libc::pthread_sigmask(libc::SIG_SETMASK, &old, std::ptr::null_mut()) };
    if err != 0 {
        return Err(errno::from_darwin(err));
    }
    child.write_all(&0i32.to_le_bytes()).map_err(io)?;
    child.write_all(&member.to_le_bytes()).map_err(io)?;
    child.read_exact(&mut [0]).map_err(io)
}
