//! Peers acknowledge fork in guest code, at syscall exit or at lock-free waits.
//! Retain the parent's pending I/O resources until the caller resumes it.
use super::{Arc, Parker, SeqCst, Thread};
use crate::sys::clock::Deadline;
use std::{
    sync::atomic::AtomicU8,
    time::{Duration, Instant},
};

const POLL: u8 = 5;
const RUNNING: u8 = 0;
const PARKED: u8 = 1;
const BINDER: u8 = 2;
// A canceled claim must leave a blocked peer wakeable by the next caller.
const REQUESTED: u8 = 1 << 7;
const HELD: u8 = 4;

#[derive(Default)]
pub(in crate::sys) struct Wait {
    state: AtomicU8,
    resume: Parker,
    // Pinned aliases must remain valid in the parent even across a
    // concurrent close. The child drops this copy with the vanished peer.
    resources: std::sync::Mutex<Option<Box<dyn std::any::Any + Send>>>,
}

impl Wait {
    // Called at trampoline exit or from a signal frame interrupted in guest
    // code. A nested host dispatcher may still hold runtime resources.
    pub(in crate::sys) fn checkpoint(&self, th: &Thread) {
        if self.state.load(SeqCst) == REQUESTED {
            self.pause(th);
        }
    }

    pub(in crate::sys) fn park(&self, th: &Thread, deadline: Option<Deadline>) {
        if self.enter_wait(PARKED) {
            th.park.park(th.tid, deadline);
        }
        self.finish_wait(th);
    }

    // A caller may have already claimed this thread on its way into
    // a wait. Preserve the request until the waiter can acknowledge it.
    fn enter_wait(&self, kind: u8) -> bool {
        self.state.fetch_or(kind, SeqCst) & REQUESTED == 0
    }

    pub(in crate::sys) fn start_binder(&self) -> bool {
        self.enter_wait(BINDER)
    }

    pub(in crate::sys) fn cancel_poll(&self) {
        self.state.store(RUNNING, SeqCst);
    }

    pub(in crate::sys) fn start_poll(&self) {
        // Poll is interruptible even after entry. The caller retries
        // the wakeup until the waiter leaves the host call.
        self.enter_wait(POLL);
    }

    pub(in crate::sys) fn end_poll(&self) -> bool {
        self.leave_wait()
    }

    pub(in crate::sys) fn hold_resources<T: Send + 'static>(&self, th: &Thread, resources: T) -> T {
        *self.resources.lock().unwrap() = Some(Box::new(resources));
        self.pause(th);
        *self
            .resources
            .lock()
            .unwrap()
            .take()
            .unwrap()
            .downcast::<T>()
            .unwrap()
    }

    // Once the host wait returns, cancellation may no longer restore it.
    fn leave_wait(&self) -> bool {
        self.state.fetch_and(REQUESTED, SeqCst) & REQUESTED != 0
    }

    pub(in crate::sys) fn finish_wait(&self, th: &Thread) {
        if self.leave_wait() {
            self.pause(th);
        }
    }

    fn pause(&self, th: &Thread) {
        aim_binder_host::client::release_placeholders();
        // SAFETY: block signals on this pthread only, preserving its mask.
        let mut old = 0;
        if unsafe { libc::pthread_sigmask(libc::SIG_SETMASK, &!0, &mut old) } != 0 {
            self.state.store(RUNNING, SeqCst);
            return;
        }
        if self
            .state
            .compare_exchange(REQUESTED, HELD, SeqCst, SeqCst)
            .is_ok()
        {
            while self.state.load(SeqCst) == HELD {
                self.resume.park(th.tid, None);
            }
        }
        // SAFETY: restore the saved mask before checking signals and expiry.
        assert_eq!(
            unsafe { libc::pthread_sigmask(libc::SIG_SETMASK, &old, std::ptr::null_mut()) },
            0
        );
    }
}

// Sample only to avoid interrupting host I/O. The signal handler checks
// the actual interrupted context before acknowledging anything.
fn peer_state_locked(th: &Thread) -> Option<(u64, u64)> {
    unsafe extern "C" {
        fn thread_get_state(port: u32, flavor: i32, state: *mut u64, count: *mut u32) -> i32;
    }
    const ARM_THREAD_STATE64: i32 = 6;
    let pthread = th.pthread.load(SeqCst);
    if pthread == 0 || !th.accepts_signals() {
        return None;
    }
    // SAFETY: the thread table pins this pthread. arm_thread_state64 has
    // 68 natural_t words, with pc after x0-x28, fp, lr and sp.
    let (mut state, mut count) = ([0u64; 34], 68);
    let result = unsafe {
        let port = libc::pthread_mach_thread_np(pthread as libc::pthread_t);
        thread_get_state(port, ARM_THREAD_STATE64, state.as_mut_ptr(), &mut count)
    };
    (result == 0 && count == 68).then_some((state[32], state[29]))
}

// A background peer may need CPU time to finish a host syscall. Donate
// the caller's QoS only while collecting this snapshot, never across fork.
struct Donation(std::ptr::NonNull<libc::c_void>);

impl Donation {
    fn start_locked(th: &Thread) -> Option<Self> {
        unsafe extern "C" {
            fn qos_class_self() -> u32;
            fn pthread_override_qos_class_start_np(
                thread: libc::pthread_t,
                class: u32,
                priority: i32,
            ) -> *mut libc::c_void;
        }
        let pthread = th.pthread.load(SeqCst);
        if pthread == 0 || !th.accepts_signals() {
            return None;
        }
        // SAFETY: the thread table pins the live pthread. A refused
        // override leaves the normal acknowledgement protocol unchanged.
        let handle = unsafe {
            pthread_override_qos_class_start_np(pthread as libc::pthread_t, qos_class_self(), 0)
        };
        std::ptr::NonNull::new(handle).map(Self)
    }
}

impl Drop for Donation {
    fn drop(&mut self) {
        unsafe extern "C" {
            fn pthread_override_qos_class_end_np(handle: *mut libc::c_void) -> i32;
        }
        // SAFETY: each successful start has exactly one owner.
        let error = unsafe { pthread_override_qos_class_end_np(self.0.as_ptr()) };
        if error != 0 {
            crate::diag!("[native-fork] ending peer QoS override errno={error}");
        }
    }
}

fn poke_guest_locked(th: &Thread) {
    if peer_state_locked(th).is_some_and(|(pc, _)| crate::sys::arena::contains(pc, 4))
        && th.fork_wait.state.load(SeqCst) == REQUESTED
    {
        th.raise_host_locked(crate::sys::signal::CARRIER);
    }
}

pub(in crate::sys) struct Peers(Vec<Arc<Thread>>);

impl Peers {
    // A background waiter may already be runnable but still waiting for
    // a core. This sample can buy time, never stand in for an acknowledgement.
    fn pending_runnable(&self) -> bool {
        super::with_table(|table| {
            self.0.iter().all(|th| {
                if th.fork_wait.state.load(SeqCst) == HELD {
                    return true;
                }
                let p = th.pthread.load(SeqCst);
                if p == 0 || !table.get(&th.tid).is_some_and(|live| Arc::ptr_eq(th, live)) {
                    return false;
                }
                // SAFETY: the table lock pins this pthread.
                let port = unsafe { libc::pthread_mach_thread_np(p as libc::pthread_t) };
                super::host_running(port) == Some(true) || th.fork_wait.state.load(SeqCst) == HELD
            })
        })
    }

    pub(in crate::sys) fn hold() -> Option<Self> {
        // A pool can be starting or changing wait sites. Check and claim
        // under the same table lock. A peer may still independently finish
        // its wait, so release partial claims before retrying.
        // Bound all snapshots together, including thread creation and
        // cancelled waits. A fresh claim never renews the budget.
        let limit = Instant::now() + Duration::from_millis(50);
        let mut backoff = Duration::from_millis(1);
        'claim: loop {
            let mut peers = Self(Vec::new());
            let claimed = super::with_table(|table| {
                if table.len() == 1 {
                    return true;
                }
                // Two concurrent fork callers must never claim each other.
                if table.values().any(|th| {
                    let state = th.fork_wait.state.load(SeqCst);
                    state == HELD || state & REQUESTED != 0
                }) {
                    return false;
                }
                for th in table.values().filter(|th| !super::is_current(th)) {
                    let state = &th.fork_wait.state;
                    let kind = state.load(SeqCst);
                    if !matches!(kind, RUNNING | PARKED | BINDER | POLL)
                        || state
                            .compare_exchange(kind, kind | REQUESTED, SeqCst, SeqCst)
                            .is_err()
                    {
                        return false;
                    }
                    peers.0.push(th.clone());
                    if kind == PARKED {
                        th.park.unpark();
                    } else if kind == POLL {
                        th.raise_host_locked(crate::sys::signal::CARRIER);
                    } else if kind == BINDER {
                        crate::sys::signal::wake_io(th);
                    } else {
                        // Both assembly and Rust syscalls check attention
                        // on exit. Only poke peers that keep running guest code.
                        th.sig.attn.store(1, SeqCst);
                    }
                }
                true
            });
            if claimed {
                if peers.0.is_empty() {
                    return Some(peers);
                }
                let requested = Instant::now();
                let initial = limit.min(requested + Duration::from_millis(5));
                let mut deadline = initial;
                let mut poke = requested + Duration::from_micros(250);
                let mut donations = Vec::new();
                let mut first_poke = true;
                loop {
                    let mut pending = false;
                    let mut lost = false;
                    for th in &peers.0 {
                        match th.fork_wait.state.load(SeqCst) {
                            HELD => (),
                            state if state & REQUESTED != 0 => pending = true,
                            _ => {
                                lost = true;
                                break;
                            }
                        }
                    }
                    if lost {
                        break;
                    }
                    if !pending {
                        // A running peer could have started another thread
                        // before reaching its next syscall. Recheck membership
                        // once every claimed thread has acknowledged.
                        if super::with_table(|table| {
                            table.len() == peers.0.len() + 1
                                && peers.0.iter().all(|th| {
                                    table.get(&th.tid).is_some_and(|live| Arc::ptr_eq(th, live))
                                })
                        }) {
                            return Some(peers);
                        }
                        break;
                    }
                    if Instant::now() >= poke {
                        // The first signal may have arrived just before poll
                        // or read entered the kernel.
                        poke = Instant::now() + Duration::from_millis(1);
                        super::with_table(|table| {
                            for th in &peers.0 {
                                let state = th.fork_wait.state.load(SeqCst);
                                if state & REQUESTED == 0
                                    || !table.get(&th.tid).is_some_and(|live| Arc::ptr_eq(th, live))
                                {
                                    continue;
                                }
                                if first_poke && let Some(donation) = Donation::start_locked(th) {
                                    donations.push(donation);
                                }
                                if state == REQUESTED {
                                    poke_guest_locked(th);
                                } else if state == (REQUESTED | POLL) {
                                    th.raise_host_locked(crate::sys::signal::CARRIER);
                                }
                            }
                        });
                        first_poke = false;
                    }
                    if Instant::now() >= deadline {
                        if deadline < limit && peers.pending_runnable() {
                            // A runnable peer may subsequently block on a
                            // paused peer. Resample before extending again.
                            deadline = limit.min(Instant::now() + Duration::from_millis(5));
                            continue;
                        }
                        // A host call may need another peer to run before
                        // it can finish. Release the whole group and take
                        // a fresh snapshot without carrying over acks.
                        if Instant::now() + backoff < limit
                            && peers
                                .0
                                .iter()
                                .any(|th| th.fork_wait.state.load(SeqCst) == HELD)
                        {
                            drop(donations);
                            drop(peers);
                            std::thread::sleep(backoff);
                            backoff *= 2;
                            continue 'claim;
                        }
                        let pending: Vec<_> = peers
                            .0
                            .iter()
                            .filter_map(|th| {
                                let state = th.fork_wait.state.load(SeqCst);
                                let kind = match state & !REQUESTED {
                                    PARKED => "park",
                                    POLL => "io",
                                    BINDER => "binder",
                                    _ => "running",
                                };
                                if state & REQUESTED == 0 {
                                    return None;
                                }
                                let stack = super::with_table(|table| {
                                    let live = table.get(&th.tid)?;
                                    if !Arc::ptr_eq(live, th) {
                                        return None;
                                    }
                                    let (pc, fp) = peer_state_locked(th)?;
                                    let mut pcs = vec![pc];
                                    // Only walk host frames on a terminal timeout.
                                    if !crate::sys::arena::contains(pc, 4) {
                                        pcs.extend(crate::diag::frame_returns(fp).take(6));
                                    }
                                    Some(pcs)
                                });
                                Some((th.tid, kind, stack.unwrap_or_default()))
                            })
                            .collect();
                        drop(donations);
                        // Symbol lookup can take locks. Resume peers first.
                        drop(peers);
                        let pending = pending
                            .into_iter()
                            .map(|(tid, kind, pcs)| {
                                (
                                    tid,
                                    kind,
                                    pcs.into_iter()
                                        .map(crate::diag::describe)
                                        .collect::<Vec<_>>(),
                                )
                            })
                            .collect::<Vec<_>>();
                        crate::diag!(
                            "[native-fork] peer acknowledgement timed out pid={} pending={pending:?}",
                            std::process::id()
                        );
                        return None;
                    }
                    if deadline == initial {
                        std::thread::yield_now();
                    } else {
                        std::thread::sleep(Duration::from_micros(100));
                    }
                }
            }
            drop(peers);
            if Instant::now() >= limit {
                let running = super::with_table(|table| {
                    table
                        .values()
                        .filter(|th| {
                            !super::is_current(th) && th.fork_wait.state.load(SeqCst) == RUNNING
                        })
                        .map(|th| th.tid)
                        .collect::<Vec<_>>()
                });
                crate::diag!(
                    "[native-fork] unsettled peers pid={} running={running:?}",
                    std::process::id()
                );
                return None;
            }
            std::thread::sleep(Duration::from_micros(100));
        }
    }

    pub(in crate::sys) fn len(&self) -> i32 {
        self.0.len() as i32
    }

    pub(in crate::sys) fn discard(mut self) {
        self.0.clear();
    }
}

impl Drop for Peers {
    fn drop(&mut self) {
        for th in &self.0 {
            // A canceled poll may already have entered its next wait.
            if th
                .fork_wait
                .state
                .fetch_update(SeqCst, SeqCst, |state| match state {
                    HELD => Some(RUNNING),
                    s if s & REQUESTED != 0 => Some(s & !REQUESTED),
                    _ => None,
                })
                == Ok(HELD)
            {
                th.fork_wait.resume.unpark();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn partial_claims_release_peers_needed_by_a_host_call() {
        if crate::sys::fdtab::isolated_kernel_test(
            "sys::thread::fork_wait::tests::partial_claims_release_peers_needed_by_a_host_call",
        ) {
            return;
        }
        crate::context::init_thread();
        let ready = Arc::new(std::sync::Barrier::new(3));
        let (send, recv) = std::sync::mpsc::channel();
        let mut workers = Vec::new();
        for wait in [None, Some(recv)] {
            let ready = ready.clone();
            let send = send.clone();
            workers.push(std::thread::spawn(move || {
                crate::context::init_thread();
                let th = crate::sys::thread::current().unwrap();
                let acknowledge = || {
                    while th.fork_wait.state.load(SeqCst) != REQUESTED {
                        std::thread::yield_now();
                    }
                    th.fork_wait.checkpoint(th);
                };
                ready.wait();
                if let Some(wait) = wait {
                    // The host call cannot reach a checkpoint until the
                    // other worker has run between two partial claims.
                    wait.recv().unwrap();
                } else {
                    acknowledge();
                    acknowledge();
                    send.send(()).unwrap();
                }
                acknowledge();
            }));
        }
        ready.wait();
        let peers = Peers::hold().unwrap();
        assert_eq!(peers.len(), 2);
        drop(peers);
        for worker in workers {
            worker.join().unwrap();
        }
    }

    #[test]
    fn a_claim_survives_entry_into_a_wait() {
        let wait = Wait::default();
        for kind in [PARKED, POLL, BINDER] {
            wait.state.store(REQUESTED, SeqCst);
            assert!(!wait.enter_wait(kind));
            assert_eq!(wait.state.load(SeqCst), REQUESTED | kind);
            assert!(wait.leave_wait());
            assert_eq!(wait.state.load(SeqCst), REQUESTED);
        }
    }

    #[test]
    fn cancel_preserves_only_waits_still_in_progress() {
        let thread = Arc::new(Thread::new(1, std::ptr::null_mut(), 0, None));
        let wait = &thread.fork_wait;
        for kind in [PARKED, POLL, BINDER] {
            wait.state.store(kind | REQUESTED, SeqCst);
            drop(Peers(vec![thread.clone()]));
            assert_eq!(wait.state.load(SeqCst), kind);
            wait.state
                .compare_exchange(kind, kind | REQUESTED, SeqCst, SeqCst)
                .unwrap();
            assert!(wait.leave_wait());
            drop(Peers(vec![thread.clone()]));
            assert_eq!(wait.state.load(SeqCst), RUNNING);
        }
    }

    #[test]
    fn releasing_a_canceled_request_preserves_the_next_wait() {
        let thread = Arc::new(Thread::new(1, std::ptr::null_mut(), 0, None));
        let wait = &thread.fork_wait;
        for kind in [PARKED, POLL, BINDER] {
            wait.state.store(REQUESTED, SeqCst);
            let peers = Peers(vec![thread.clone()]);
            wait.cancel_poll();
            wait.state.store(kind, SeqCst);
            drop(peers);
            assert_eq!(wait.state.load(SeqCst), kind);
        }
        wait.state.store(REQUESTED, SeqCst);
        drop(Peers(vec![thread.clone()]));
        assert_eq!(wait.state.load(SeqCst), RUNNING);
    }
}
