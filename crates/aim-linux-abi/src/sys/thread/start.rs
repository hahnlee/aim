//! Starting and ending threads.

use super::*;

// ---- clone ----------------------------------------------------------------------

struct Boot {
    pub(super) thread: Arc<Thread>,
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

pub(super) fn spawn(
    ctx: &GuestContext,
    flags: u64,
    newsp: u64,
    ptid: u64,
    tls: u64,
    ctid: u64,
) -> i64 {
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
    let traced = crate::sys::ptrace::clone_event(flags);
    let child_ctx = Box::into_raw(context::copy_regs(ctx));
    // SAFETY: fresh context owned here until the child starts.
    let c = unsafe { &mut *child_ctx };
    c.x[0] = 0;
    if newsp != 0 {
        c.sp = newsp;
    }
    let inherited_nice = crate::sys::cred::thread_nice(parent.tid);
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
        crate::sys::cred::inherit_nice(tid, inherited_nice);
        th.sched.host_stale.store(true, SeqCst);
        t.insert(tid, th.clone());
        crate::sys::procrec::thread(tid, 0, &th.name.lock().unwrap());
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
    if let Err(error) = crate::sys::cgroup::thread_created(parent.tid, tid) {
        with_table_mut(|t| {
            crate::sys::procrec::gone(tid);
            t.remove(&tid);
            crate::sys::cred::forget_nice(tid);
        });
        crate::sys::cgroup::thread_gone(tid);
        // SAFETY: the child context has not been handed to a pthread.
        drop(unsafe { Box::from_raw(child_ctx) });
        return -(error as i64);
    }
    if let Some(e) = &traced {
        crate::sys::ptrace::born_traced(tid, e.tracer, e.options);
    }
    c.tid = tid as u64;
    c.attn = &th.sig.attn;
    c.thread = Arc::into_raw(th.clone());
    // Linux writes both before the child can run.
    // SAFETY: guest tid words.
    unsafe {
        if flags & CLONE_PARENT_SETTID != 0 {
            // Linux ignores a failed TID store during clone/exit.
            let _ = crate::sys::user_memory::write_value(ptid, &(tid as i32));
        }
        if flags & CLONE_CHILD_SETTID != 0 {
            // Linux ignores a failed TID store during clone/exit.
            let _ = crate::sys::user_memory::write_value(ctid, &(tid as i32));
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
            crate::sys::procrec::gone(tid);
            t.remove(&tid);
            crate::sys::cred::forget_nice(tid);
        });
        crate::sys::cgroup::thread_gone(tid);
        crate::sys::ptrace::forget(tid);
        // SAFETY: the child never started; reclaim what it would own.
        unsafe {
            drop(Box::from_raw(boot));
            drop(Arc::from_raw(c.thread));
            drop(Box::from_raw(child_ctx));
        }
        return -(EAGAIN as i64);
    }
    if let Some(e) = &traced {
        crate::sys::ptrace::clone_stop(e, tid, &Cpu::from_ctx(ctx));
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
    crate::sys::procrec::running(th.tid, host_id(th.pthread.load(SeqCst)));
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
    crate::sys::run_deferred_unmaps();
    crate::sys::futex::exit_robust_list(th.robust_list.load(SeqCst), th.tid);
    let main = th.tid == pid();
    // Out of the table before a joiner wakes: its tid is gone for tgkill.
    let left = with_table_mut(|t| {
        let (user, system) = sample_cpu_times(th).expect("exiting thread CPU time");
        let mut exited = EXITED_CPU.lock().unwrap();
        exited.0 += user;
        exited.1 += system;
        crate::sys::procrec::gone(th.tid);
        t.remove(&th.tid);
        if crate::sys::fork::native::enabled() {
            let mut ids = RETIRED.lock().unwrap();
            ids.rotate_right(1);
            ids[0] = host_id(th.pthread.load(SeqCst));
        }
        crate::sys::cred::forget_nice(th.tid);
        t.len()
    });
    crate::sys::cgroup::thread_gone(th.tid);
    if left > 0 {
        crate::sys::ptrace::thread_ended(th.tid, code << 8, th.reservation.lock().unwrap().take());
    }
    let ctid = th.clear_child_tid.load(SeqCst);
    if ctid != 0 {
        // SAFETY: the guest tid word registered with CLONE_CHILD_CLEARTID or
        // set_tid_address.
        // mm_release ignores put_user failure and still wakes the futex.
        let _ = unsafe { crate::sys::user_memory::write_value(ctid, &0u32) };
        crate::sys::futex::wake_one(ctid);
    }
    if main {
        LEADER_EXIT.store(code, SeqCst);
    }
    if left == 0 {
        let leader = LEADER_EXIT.load(SeqCst);
        end_process(if leader >= 0 { leader } else { code });
    }
    crate::sys::signal::reroute_process_pending();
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
