//! The shared count is authoritative. The anonymous pipe carries only readiness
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
    lock: aim_storage::kernfs::ProcessLock,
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
    aliases: Mutex<std::collections::HashMap<i32, i32>>,
}
impl Drop for EventFd {
    fn drop(&mut self) {
        // SAFETY: the last local reference owns this mapping and both hidden fds.
        unsafe {
            libc::munmap(self.address as *mut _, size_of::<State>());
        }
        for (_, alias) in self.aliases.get_mut().unwrap().drain() {
            close_peer(&AtomicI32::new(alias));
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
            aliases: Mutex::default(),
        }))
    }

    fn state(&self) -> &State {
        // SAFETY: page aligned and zero initialized. All accesses are atomic.
        unsafe { &*(self.address as *const State) }
    }

    /// Its lines of `fdinfo` (`eventfd_show_fdinfo`). Its inode stands in for
    /// Linux's counter of eventfds: one number per eventfd.
    pub(in crate::sys) fn fdinfo(&self, inode: u64) -> String {
        format!(
            "eventfd-count: {:16x}\neventfd-id: {}\neventfd-semaphore: {}\n",
            self.state().count.load(SeqCst),
            inode & i32::MAX as u64,
            self.semaphore as u8
        )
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
            self.refresh(fd);
        }
    }

    pub(in crate::sys) fn writer(&self) -> i32 {
        self.peer.load(Ordering::Relaxed)
    }

    // Darwin keys knotes by descriptor. Duplicated guest slots need distinct
    // write filters even when they share the counter and pipe.
    pub(in crate::sys) fn write_alias(&self, fd: i32) -> Result<i32, i32> {
        let mut aliases = self.aliases.lock().unwrap();
        if let Some(&alias) = aliases.get(&fd) {
            return Ok(alias);
        }
        let alias = unsafe { libc::fcntl(self.writer(), libc::F_DUPFD_CLOEXEC, 0) };
        if alias < 0 {
            return Err(errno::last());
        }
        let alias = fdtab::hide(alias);
        aliases.insert(fd, alias);
        Ok(alias)
    }

    pub(in crate::sys) fn release_alias(&self, fd: i32) {
        let alias = self.aliases.lock().unwrap().remove(&fd);
        if let Some(alias) = alias {
            close_peer(&AtomicI32::new(alias));
        }
    }

    // Only this critical section consumes pipe bytes, so FIONREAD bounds
    // even a blocking read. A full pipe suppresses the write filter.
    fn refresh(&self, fd: i32) {
        let state = self.state();
        let _lock = match state.lock.lock() {
            Ok(lock) => lock,
            Err(error) => {
                crate::diag!("eventfd lock: {error}");
                return;
            }
        };
        let count = state.count.load(SeqCst);
        let full = count == u64::MAX - 1;
        let mut bytes = [0u8; 4096];
        let mut queued = 0i32;
        while unsafe { libc::ioctl(fd, libc::FIONREAD, &mut queued) } < 0 {
            if errno::last() != errno::EINTR {
                crate::diag!("eventfd pipe query: errno {}", errno::last());
                return;
            }
        }
        if !full && (count == 0 || queued > 256) {
            let mut left = queued as usize - usize::from(count != 0);
            while left > 0 {
                let n = unsafe { libc::read(fd, bytes.as_mut_ptr().cast(), left.min(bytes.len())) };
                if n > 0 {
                    left -= n as usize;
                } else if n == 0 || errno::last() != errno::EINTR {
                    break;
                }
            }
        }
        if count != 0 {
            let mut size = if full { bytes.len() } else { 1 };
            loop {
                let n = unsafe { libc::write(self.writer(), bytes.as_ptr().cast(), size) };
                if n < 0 && errno::last() == errno::EINTR {
                    continue;
                }
                if n < 0 && size > 1 && errno::last() == EAGAIN {
                    size = 1;
                    continue;
                }
                if n <= 0 || !full {
                    break;
                }
            }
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
        if old == value && state.observed.load(SeqCst) != 0 || old == u64::MAX - 1 {
            self.refresh(fd);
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
        // Adding nothing never waits.
        if value > 0 {
            loop {
                let epoch = state.reads.load(SeqCst);
                if let Ok(old) = state.count.try_update(SeqCst, SeqCst, |n| {
                    n.checked_add(value).filter(|v| *v < u64::MAX)
                }) {
                    if old + value == u64::MAX - 1 || state.observed.load(SeqCst) != 0 {
                        self.refresh(fd);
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
        }
        trace_event(fd, "write", value, self.semaphore);
        8
    }
}
