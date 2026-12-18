//! The shared count is authoritative. The socketpair carries only readiness
//! tokens for Darwin poll and kqueue, never a guest-supplied value.
use super::*;
use std::{
    os::fd::IntoRawFd,
    sync::atomic::{AtomicU32, AtomicU64, Ordering::SeqCst},
};

#[repr(C)]
struct State {
    count: AtomicU64,
    reads: AtomicU32,
    observed: AtomicU32,
    // A hint cleared by the next read, even if a waiting writer exits.
    waiters: AtomicU32,
}

const WAIT_SHARED: u32 = 3;
const WAKE_ALL: u32 = 0x100;
const NO_ERRNO: u32 = 0x0100_0000;
unsafe extern "C" {
    fn __ulock_wait2(
        op: u32,
        addr: *mut libc::c_void,
        value: u64,
        timeout: u64,
        value2: u64,
    ) -> i32;
    fn __ulock_wake(op: u32, addr: *mut libc::c_void, value: u64) -> i32;
}

pub struct EventFd {
    pub(super) peer: AtomicI32,
    pub(super) semaphore: bool,
    pub(super) shared: i32,
    address: usize,
}
impl Drop for EventFd {
    fn drop(&mut self) {
        // SAFETY: the last local reference owns this mapping and both hidden fds.
        unsafe {
            libc::munmap(self.address as *mut _, size_of::<State>());
        }
        close_peer(&self.peer);
        if let Err(e) = fdtab::close_fork_private(self.shared) {
            crate::diag!("eventfd counter close: errno {e}");
        }
    }
}

impl EventFd {
    pub(super) fn new(peer: i32, semaphore: bool, init: u64) -> Result<Arc<Self>, i32> {
        let fd = match super::super::shared_object::create(size_of::<State>()) {
            Ok(fd) => fd,
            Err(e) => {
                close_peer(&AtomicI32::new(peer));
                return Err(e);
            }
        };
        let counter = Self::map(peer, semaphore, fdtab::hide(fd.into_raw_fd()))?;
        counter.state().count.store(init, SeqCst);
        Ok(counter)
    }

    pub(super) fn map(peer: i32, semaphore: bool, shared: i32) -> Result<Arc<Self>, i32> {
        // SAFETY: the hidden descriptor is the counter transferred with its peer.
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                size_of::<State>(),
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                shared,
                0,
            )
        };
        if ptr == libc::MAP_FAILED {
            let e = errno::last();
            close_peer(&AtomicI32::new(peer));
            close_peer(&AtomicI32::new(shared));
            return Err(e);
        }
        Ok(Arc::new(Self {
            peer: AtomicI32::new(peer),
            semaphore,
            shared,
            address: ptr as usize,
        }))
    }

    fn state(&self) -> &State {
        // SAFETY: page aligned and zero initialized. All accesses are atomic.
        unsafe { &*(self.address as *const State) }
    }

    #[cfg(test)]
    pub(super) fn waiting(&self) -> bool {
        self.state().waiters.load(SeqCst) != 0
    }

    // Reads and writes need only the shared counter until a blocking reader,
    // poll or epoll needs a Darwin readiness edge. Publish interest first so
    // a concurrent write either signals or is seen in the count below.
    pub(in crate::sys) fn observe(&self, fd: i32) {
        let state = self.state();
        if state.observed.load(SeqCst) == 0
            && state.observed.swap(1, SeqCst) == 0
            && state.count.load(SeqCst) != 0
        {
            self.readable(fd, true);
        }
    }

    // A competing update can finish its socket operation first. Recheck the
    // relevant boundary after each change so the last updater repairs it.
    fn readable(&self, fd: i32, mut ready: bool) {
        let peer = self.peer.load(Ordering::Relaxed);
        loop {
            if ready {
                if !send_record(peer, 1) {
                    // Renew the edge even when repeated writes filled the queue.
                    recv_record(fd);
                    send_record(peer, 1);
                }
            } else {
                // Do not chase tokens from a continuous stream of new writers.
                while self.state().count.load(SeqCst) == 0 && recv_record(fd).is_some() {}
            }
            let current = self.state().count.load(SeqCst) != 0;
            if current == ready {
                return;
            }
            ready = current;
        }
    }

    fn full(&self, fd: i32, mut full: bool) {
        let peer = self.peer.load(Ordering::Relaxed);
        loop {
            if full {
                while send_record(fd, 0) {}
            } else {
                while recv_record(peer).is_some() {}
            }
            let current = self.state().count.load(SeqCst) == u64::MAX - 1;
            if current == full {
                return;
            }
            full = current;
        }
    }

    pub(super) fn try_read(&self, fd: i32, buf: u64, len: usize) -> Option<i64> {
        if len < 8 {
            return Some(-(EINVAL as i64));
        }
        let state = self.state();
        let old = state
            .count
            .try_update(SeqCst, SeqCst, |n| {
                if n == 0 {
                    None
                } else if self.semaphore {
                    Some(n - 1)
                } else {
                    Some(0)
                }
            })
            .ok()?;
        let value = if self.semaphore { 1 } else { old };
        if old == value && state.observed.load(SeqCst) != 0 {
            self.readable(fd, false);
        }
        if old == u64::MAX - 1 {
            self.full(fd, false);
        }
        state.reads.fetch_add(1, SeqCst);
        if state.waiters.swap(0, SeqCst) != 0 {
            // SAFETY: the shared word stays mapped while the description is held.
            unsafe {
                __ulock_wake(
                    WAIT_SHARED | NO_ERRNO | WAKE_ALL,
                    state.reads.as_ptr().cast(),
                    0,
                );
            }
        }
        user_write!(buf, u64, value);
        trace_event(fd, "read", value, self.semaphore);
        Some(8)
    }

    pub(super) fn write(&self, fd: i32, buf: u64, len: usize) -> i64 {
        if len < 8 {
            return -(EINVAL as i64);
        }
        let value = user_read!(buf, u64);
        if value == u64::MAX {
            return -(EINVAL as i64);
        }
        let state = self.state();
        while value > 0 {
            let epoch = state.reads.load(SeqCst);
            if let Ok(old) = state.count.try_update(SeqCst, SeqCst, |n| {
                n.checked_add(value).filter(|v| *v < u64::MAX)
            }) {
                if old + value == u64::MAX - 1 {
                    self.full(fd, true);
                }
                if state.observed.load(SeqCst) != 0 {
                    self.readable(fd, true);
                }
                break;
            }
            if fdtab::nonblocking(fd) {
                return -(EAGAIN as i64);
            }
            // A writer needing more than one unit can block while POLLOUT
            // remains set. Compare the read generation to avoid lost wakeups.
            state.waiters.store(1, SeqCst);
            let r = unsafe {
                __ulock_wait2(
                    WAIT_SHARED | NO_ERRNO,
                    state.reads.as_ptr().cast(),
                    epoch as u64,
                    0,
                    0,
                )
            };
            if r < 0 && -r != libc::EAGAIN {
                return -(errno::from_darwin(-r) as i64);
            }
        }
        trace_event(fd, "write", value, self.semaphore);
        8
    }
}
