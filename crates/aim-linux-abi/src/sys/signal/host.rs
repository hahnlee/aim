//! The host's handlers: guest faults, external signals and the ptrace
//! agent.

use super::deliver::{act_now, deliver_to_mc, frame};
use super::route::{EXTERNAL, record_external, route_external};
use super::*;

struct VerityFaultSlot {
    busy: AtomicBool,
    intent: std::cell::UnsafeCell<Option<crate::sys::verity_pager::FaultIntent>>,
    pub(super) esr: std::cell::Cell<u64>,
}

thread_local! {
    static VERITY_FAULT: VerityFaultSlot = const { VerityFaultSlot {
        busy: AtomicBool::new(false), intent: std::cell::UnsafeCell::new(None),
        esr: std::cell::Cell::new(0),
    } };
}

/// Every main, clone, and spawned fork thread binds before running guest code.
pub(crate) fn initialize_verity_fault_slot() {
    VERITY_FAULT.with(|_| {});
    crate::sys::user_memory::initialize_fault_slot();
}

fn defer_verity_fault(ctx: *mut GuestContext, si_addr: u64, m: &mut DarwinMcontext) -> bool {
    let Some(ctx) = (unsafe { ctx.as_mut() }) else {
        return false;
    };
    if ctx.in_host != 0 || context::region(m.pc) != context::Region::Other {
        return false;
    }
    let ec = m.esr >> 26;
    let address = if matches!(ec, 0x20 | 0x21 | 0x24 | 0x25) {
        m.far
    } else {
        si_addr
    };
    let access = if matches!(ec, 0x20 | 0x21) || address == m.pc {
        crate::sys::verity_pager::Access::Execute
    } else if matches!(ec, 0x24 | 0x25) && m.esr & (1 << 6) != 0 {
        crate::sys::verity_pager::Access::Write
    } else {
        crate::sys::verity_pager::Access::Read
    };
    let Some(intent) = crate::sys::verity_pager::fault_intent(address, access) else {
        return false;
    };
    let accepted = VERITY_FAULT.with(|slot| {
        if slot.busy.swap(true, SeqCst) {
            return false;
        }
        unsafe {
            *slot.intent.get() = Some(intent);
        }
        slot.esr.set(m.esr as u64);
        true
    });
    if !accepted {
        return false;
    }
    Cpu::from_mc(m).to_ctx(ctx);
    ctx.in_host = 1;
    m.pc = finish_verity_fault as *const () as usize as u64;
    m.sp = ctx.host_sp;
    m.fp = 0;
    m.lr = 0;
    true
}

extern "C" fn finish_verity_fault() -> ! {
    let (intent, esr) = VERITY_FAULT.with(|slot| {
        (
            unsafe { (*slot.intent.get()).take().expect("retained verity fault") },
            slot.esr.get(),
        )
    });
    let address = intent.address();
    let result = match intent.jit_request() {
        Ok(Some(request)) => {
            drop(intent);
            crate::sys::verity_pager::resolve_jit(request)
        }
        Ok(None) => {
            let result = crate::sys::verity_pager::resolve(&intent);
            drop(intent);
            result
        }
        Err(_) => {
            drop(intent);
            crate::sys::verity_pager::FaultResult::Bus { address }
        }
    };
    VERITY_FAULT.with(|slot| slot.busy.store(false, SeqCst));
    let ctx = unsafe { &mut *context::current_ctx() };
    let info = match result {
        crate::sys::verity_pager::FaultResult::Verified
        | crate::sys::verity_pager::FaultResult::Retry => context::resume_trap(),
        crate::sys::verity_pager::FaultResult::Bus { address } => {
            Siginfo::fault(sigframe::SIGBUS, 2, address)
        }
        crate::sys::verity_pager::FaultResult::Permission => {
            Siginfo::fault(sigframe::SIGSEGV, 2, address)
        }
        crate::sys::verity_pager::FaultResult::Unowned => {
            Siginfo::fault(sigframe::SIGSEGV, 1, address)
        }
    };
    let Some(th) = thread_of(ctx) else {
        die(info.signo);
    };
    let act = action(info.signo);
    let mask = th.sig.mask();
    if act.handler == SIG_DFL || act.handler == SIG_IGN || mask & bit(info.signo) != 0 {
        die(info.signo);
    }
    let cpu = Cpu::from_ctx(ctx);
    let Some(entry) = frame(th, cpu, &Taken { info, act }, mask, esr, address) else {
        die(info.signo);
    };
    entry.to_ctx(ctx);
    context::resume_trap()
}

// ---- host signal handler --------------------------------------------------------

pub(super) struct HostErrno(i32);

impl HostErrno {
    pub(super) fn save() -> Self {
        Self(unsafe { *libc::__error() })
    }
}

impl Drop for HostErrno {
    fn drop(&mut self) {
        unsafe {
            *libc::__error() = self.0;
        }
    }
}

/// The host handler for every signal the layer takes. `patch` handles its
/// `brk` sites first. A fault nothing takes is reported by `diag`, then
/// kills the process with the signal, as Linux's default action.
extern "C" fn host_handler(sig: i32, info: *mut libc::siginfo_t, uc: *mut libc::c_void) {
    // A signal can arrive between a host syscall and its errno read.
    let _errno = HostErrno::save();
    if sig == libc::SIGINFO {
        AGENT_REQUEST.store(true, SeqCst);
        EXTERNAL_ROUTER.unpark();
        return;
    }
    // SAFETY: SA_SIGINFO handler arguments from the kernel.
    unsafe {
        let mut info = *info;
        let uc = interrupted_context(uc);
        if matches!(sig, libc::SIGILL | libc::SIGTRAP) {
            info.si_addr = sigframe::mcontext(uc).pc as *mut _;
        }
        if sig == libc::SIGTRAP && crate::patch::handle_brk(uc as *mut libc::ucontext_t) {
            return;
        }
        if let Some(fatal) = host_signal(sig, &info, uc) {
            crate::diag::report(sig, &mut info, uc);
            die(fatal);
        }
    }
}

/// The context a signal interrupted. Darwin delivers the pending signals of
/// a thread lowest number first, so a fault that meets a carrier or a forwarded
/// signal of a lower number has that one's handler, not yet begun, as its
/// interrupted context. Its arguments lead to the code that faulted, and it
/// begins with what this signal's handler makes of that code.
///
/// # Safety
/// A handler's context argument from the kernel.
unsafe fn interrupted_context(mut uc: *mut libc::c_void) -> *mut libc::c_void {
    // SAFETY: caller contract. `_sigtramp` begins with the handler in x0 and
    // the context in x4; nothing faults with this handler in x0 later on.
    unsafe {
        while sigframe::mcontext(uc).x[0] == host_handler as *const () as u64 {
            uc = sigframe::mcontext(uc).x[4] as *mut _;
        }
    }
    uc
}

/// Returns the Linux signal to die of for a fault nothing takes.
///
/// # Safety
/// Handler arguments from the kernel.
unsafe fn host_signal(hsig: i32, si: &libc::siginfo_t, uc: *mut libc::c_void) -> Option<i32> {
    // SAFETY: caller contract.
    let m = unsafe { sigframe::mcontext(uc) };
    let ctx = context::current_ctx();
    if hsig == CARRIER {
        if !ctx.is_null() {
            // SAFETY: this thread's context and interrupted state.
            unsafe { act_now(ctx, m) };
        }
        return None;
    }
    let fault = matches!(
        hsig,
        libc::SIGSEGV | libc::SIGBUS | libc::SIGILL | libc::SIGTRAP | libc::SIGFPE
    ) && si.si_code > 0
        && si.si_code < 0x10000;
    if fault {
        // A resident MAP_JIT page may fault only to switch its per-thread
        // write/execute view; PROT_NONE demand reservations are not JIT pages.
        if matches!(hsig, libc::SIGSEGV | libc::SIGBUS) && crate::sys::jit::fault(ctx, m) {
            return None;
        }
        // A copy can also fault while this handler builds a guest frame;
        // its pager continuation must preserve the interrupted host stack.
        if matches!(hsig, libc::SIGSEGV | libc::SIGBUS)
            && crate::sys::user_memory::recover_fault(m, si.si_addr as u64)
        {
            return None;
        }
        if matches!(hsig, libc::SIGSEGV | libc::SIGBUS)
            && defer_verity_fault(ctx, si.si_addr as u64, m)
        {
            return None;
        }
        let host_fault = Some(from_host(hsig));
        if ctx.is_null() {
            return host_fault;
        }
        // SAFETY: this thread's context.
        let ctx = unsafe { &mut *ctx };
        if hsig == libc::SIGILL && m.pc == context::resume_trap_pc() {
            resume_exact(ctx, m);
            return None;
        }
        if context::region(m.pc) != context::Region::Other || ctx.in_host != 0 {
            return host_fault;
        }
        if hsig == libc::SIGILL && crate::patch::emulate_ctr_read(m) {
            return None;
        }
        return guest_fault(ctx, hsig, si.si_code, si.si_addr as u64, m);
    }
    let sig = from_host(hsig);
    if sig == 0 {
        return None;
    }
    if thread::group_exiting() {
        return None;
    }
    // SAFETY: this thread's context, if any.
    let th = unsafe { ctx.as_ref() }.and_then(thread_of);
    match th {
        // What a thread's own syscall raised (a write to a broken pipe, a
        // file too large) is directed at that thread, as on Linux.
        Some(th) if THREAD_DIRECTED & bit(sig) != 0 => {
            th.sig.own.fetch_or(bit(sig), SeqCst);
        }
        _ => {
            record_external(sig, si);
            EXTERNAL_ROUTER.unpark();
        }
    }
    // Interrupted in guest code, this thread takes it at once.
    if let Some(th) = th {
        th.sig.attn.store(1, SeqCst);
        // The thread may be about to park (after its last check).
        th.park.unpark();
        // SAFETY: this thread's context and interrupted state.
        unsafe { act_now(ctx, m) };
    }
    None
}

/// A synchronous fault in guest code. Some(signal) when the guest has no
/// handler that can run (Linux then kills the process with the signal).
pub(super) fn guest_fault(
    ctx: &GuestContext,
    hsig: i32,
    code: i32,
    si_addr: u64,
    m: &mut DarwinMcontext,
) -> Option<i32> {
    let f = sigframe::translate_fault(hsig, code, si_addr, m);
    let sig = f.info.signo;
    // macOS maps nothing below 4 GiB, so an access there beyond the null
    // pages (which implicit null checks use) is a stray pointer, such as a
    // heap reference that was not decoded: name the code that made it.
    // So is an access to the first page of ART's heap window
    // (`window::BASE`), which the guest sees as its null page: a null heap
    // reference decoded as if it were not.
    let window_null =
        sig == sigframe::SIGSEGV && (window::BASE..window::BASE + 0x1000).contains(&m.far);
    if (0x10000..1 << 32).contains(&f.fault_address) || window_null {
        crate::diag!(
            "[linux-abi] signal {sig}: access to {:#x} at pc {:#x} ({}), lr {:#x} ({})",
            if window_null { m.far } else { f.fault_address },
            m.pc,
            crate::diag::describe(m.pc),
            m.lr,
            crate::diag::describe(m.lr)
        );
    }
    let th = thread_of(ctx)?;
    if th.retiring() {
        return Some(sig);
    }
    let act = if thread::group_exiting() {
        // Teardown must not wait for an interrupted disposition writer.
        let Ok(actions) = ACTIONS.try_lock() else {
            return Some(sig);
        };
        actions[sig as usize - 1]
    } else {
        action(sig)
    };
    let mask = th.sig.mask();
    if act.handler == SIG_DFL || act.handler == SIG_IGN || mask & bit(sig) != 0 {
        return Some(sig);
    }
    // A synchronous exception can beat the exit carrier to a running
    // guest. Stop at this boundary without entering its installed handler.
    if thread::group_exiting() {
        if thread::exiting_peer() && crate::sys::arena::contains(m.pc, 4) {
            crate::diag!(
                "[linux-abi] group exit interrupted guest fault pid={} tid={} sig={sig} pc={:#x} addr={:#x} handler={:#x}",
                libc_getpid(),
                th.tid,
                m.pc,
                f.fault_address,
                act.handler
            );
            thread::await_group_exit();
        }
        return Some(sig);
    }
    crate::diag::note_fault(crate::diag::Fault {
        sig,
        pc: m.pc,
        lr: m.lr,
        fp: m.fp,
        sp: m.sp,
        addr: f.fault_address,
        esr: f.esr as u32,
    });
    let cpu = Cpu::from_mc(m);
    let mut info = f.info;
    if matches!(sig, sigframe::SIGSEGV | sigframe::SIGBUS)
        && act.flags & sigframe::SA_EXPOSE_TAGBITS == 0
    {
        info.fields[0] = f.fault_address;
    }
    let t = Taken { info, act };
    let Some(entry) = frame(th, cpu, &t, mask, f.esr, f.fault_address) else {
        return Some(sig);
    };
    entry.to_mc(m);
    None
}

/// The `rt_sigreturn` trap: load the complete context into the host state.
fn resume_exact(ctx: &mut GuestContext, m: &mut DarwinMcontext) {
    Cpu::from_ctx(ctx).to_mc(m);
    ctx.in_host = 0;
    if let Some(th) = thread_of(ctx)
        && th.sig.attn.load(SeqCst) != 0
    {
        deliver_to_mc(th, m);
    }
}

pub(super) fn host_action(hsig: i32, handler: libc::sighandler_t, flags: i32) {
    // SAFETY: installing a process-wide host disposition.
    unsafe {
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = handler;
        sa.sa_flags = flags;
        libc::sigfillset(&mut sa.sa_mask);
        // Building a guest signal frame uses fault-contained user copies too.
        // Let their synchronous faults reach the exception table recursively.
        // A fault of the interrupted code that is still pending comes before
        // this handler changes what it belongs to (`interrupted_context`).
        for fault in [libc::SIGSEGV, libc::SIGBUS, libc::SIGILL, libc::SIGTRAP] {
            libc::sigdelset(&mut sa.sa_mask, fault);
        }
        if matches!(hsig, libc::SIGSEGV | libc::SIGBUS) {
            sa.sa_flags |= libc::SA_NODEFER;
        }
        libc::sigaction(hsig, &sa, std::ptr::null_mut());
    }
}

pub(super) fn forward(hsig: i32, extra: i32) {
    host_action(
        hsig,
        host_handler as *const () as usize,
        libc::SA_SIGINFO | libc::SA_ONSTACK | extra,
    );
}

// Dispatch sources do not survive fork. Route SIGINFO to the same
// listener from the signal router, outside the signal handler.
pub(crate) fn watch_agent() {
    forward(libc::SIGINFO, 0);
}

pub(super) static AGENT_REQUEST: AtomicBool = AtomicBool::new(false);

pub(super) static STOP_ROUTER: AtomicBool = AtomicBool::new(false);

static ROUTER: Mutex<Option<std::thread::JoinHandle<()>>> = Mutex::new(None);

fn start_router() {
    let handle = std::thread::Builder::new()
        .name("linux-abi-signals".into())
        .spawn(route_external)
        .expect("the external signal router thread");
    {
        *ROUTER.lock().unwrap() = Some(handle);
    }
}

pub(in crate::sys) fn stop_router() {
    STOP_ROUTER.store(true, SeqCst);
    EXTERNAL_ROUTER.unpark();
    ROUTER.lock().unwrap().take().unwrap().join().unwrap();
}

pub(in crate::sys) fn restart_router(child: bool) {
    if child {
        *process() = Pending::new();
        EXTERNAL.store(0, SeqCst);
        GROUP_FATAL.store(0, SeqCst);
        AGENT_REQUEST.store(false, SeqCst);
    }
    STOP_ROUTER.store(false, SeqCst);
    start_router();
    EXTERNAL_ROUTER.unpark();
}

/// Install the host handlers: faults, the carrier, and a forwarder for
/// every signal whose Linux default is not "ignore" (a forwarded signal the
/// guest blocks must stay pending instead of taking the host default), and
/// start the thread that routes forwarded ones.
/// Handlers run on each thread's host alternate stack and never restart
/// host syscalls, so a blocked thread notices the guest signal. Default-ignored
/// signals still need forwarding: a guest blocked SIGCHLD is synchronously
/// consumed by sigtimedwait/signalfd before its default disposition applies.
pub fn install_host_handlers() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        start_router();
        forward(CARRIER, 0);
        for sig in 1..32 {
            let h = to_host(sig);
            if h != 0 && sig != SIGKILL && sig != SIGSTOP {
                forward(h, 0);
            }
        }
    });
}
