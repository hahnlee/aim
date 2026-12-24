//! Deadlines live in anonymous shared memory. A reverse datagram wakes
//! every holder's kqueue without making the guest end readable.
use super::{Base, MutexGuard, Ordering, TimerFd, TimerState};
use crate::errno::{self, Errno};
use aim_storage::kernfs::{InodeLock, ProcessLock};
use std::{
    ops::{Deref, DerefMut},
    os::fd::IntoRawFd,
    sync::atomic::{
        AtomicU32, AtomicU64,
        Ordering::{Acquire, Release},
    },
};

#[repr(C)]
struct Page {
    lock: ProcessLock,
    active: AtomicU32,
    banks: [[AtomicU64; 3]; 2],
}
impl Page {
    fn store(&self, s: &TimerState) {
        let bits = u64::from(s.clock.index())
            | (s.token as u64) << 8
            | (s.cancel_on_set as u64) << 9
            | (s.canceled as u64) << 10
            | (s.alarm as u64) << 11
            | s.flags << 12;
        let next = 1 - self.active.load(Acquire);
        for (word, value) in self.banks[next as usize]
            .iter()
            .zip([s.next, s.interval, bits])
        {
            word.store(value, Ordering::Relaxed);
        }
        self.active.store(next, Release);
    }
    fn load(&self) -> TimerState {
        let [next, interval, bits] = self.banks[self.active.load(Acquire) as usize]
            .each_ref()
            .map(|v| v.load(Ordering::Relaxed));
        TimerState {
            next,
            interval,
            clock: Base::from_index((bits & 255) as u32),
            token: bits & 256 != 0,
            cancel_on_set: bits & 512 != 0,
            canceled: bits & 1024 != 0,
            alarm: bits & 2048 != 0,
            flags: bits >> 12,
        }
    }
}
pub(super) struct Mapping(usize);
impl Mapping {
    fn map(fd: i32) -> Result<Self, Errno> {
        let p = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                size_of::<Page>(),
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd,
                0,
            )
        };
        if p == libc::MAP_FAILED {
            return Err(errno::last());
        }
        Ok(Self(p as usize))
    }
    fn page(&self) -> &Page {
        // A new region is zeroed and all shared fields are atomic.
        unsafe { &*(self.0 as *const Page) }
    }
}
impl Drop for Mapping {
    fn drop(&mut self) {
        unsafe {
            libc::munmap(self.0 as *mut _, size_of::<Page>());
        }
    }
}

pub(super) struct Guard<'a> {
    state: MutexGuard<'a, TimerState>,
    shared: Option<(&'a Page, InodeLock<'a>)>,
}
impl Deref for Guard<'_> {
    type Target = TimerState;
    fn deref(&self) -> &TimerState {
        &self.state
    }
}
impl DerefMut for Guard<'_> {
    fn deref_mut(&mut self) -> &mut TimerState {
        &mut self.state
    }
}
impl Guard<'_> {
    pub(super) fn commit(self) {
        if let Some((page, _)) = &self.shared {
            page.store(&self.state)
        }
    }
    pub(super) fn changed(self, fd: i32, peer: i32) -> Result<(), Errno> {
        if self.shared.is_some() {
            // Leave one datagram queued for every EV_CLEAR subscriber.
            // Replacing it under the lock generates a fresh edge. A woken
            // holder cannot load the record until publication completes.
            super::drain(peer);
            if !super::send_record(fd, 1) {
                return Err(errno::last());
            }
        }
        self.commit();
        Ok(())
    }
}
impl TimerFd {
    pub(super) fn locked(&self) -> Result<Guard<'_>, Errno> {
        let mut state = self.state.lock().unwrap();
        let fd = self.shared.load(Ordering::Relaxed);
        let shared = if fd >= 0 {
            if self.mapping.get().is_none() {
                let _ = self.mapping.set(Mapping::map(fd)?);
            }
            let page = self.mapping.get().unwrap().page();
            let lock = page
                .lock
                .lock()
                .map_err(|e| errno::from_darwin(e.raw_os_error().unwrap_or(libc::EIO)))?;
            *state = page.load();
            Some((page, lock))
        } else {
            None
        };
        Ok(Guard { state, shared })
    }
    pub(in crate::sys) fn share(&self) -> Result<i32, Errno> {
        let state = self.state.lock().unwrap();
        let fd = self.shared.load(Ordering::Relaxed);
        if fd >= 0 {
            return Ok(fd);
        }
        let file = super::super::shared_object::create(size_of::<Page>())?;
        let fd = super::fdtab::hide(file.into_raw_fd());
        let init = Mapping::map(fd).and_then(|map| {
            map.page().store(&state);
            crate::sys::park::watch_timer(self.peer.load(Ordering::Relaxed))?;
            Ok(map)
        });
        match init {
            Ok(map) => {
                let _ = self.mapping.set(map);
                self.shared.store(fd, Ordering::Relaxed);
                Ok(fd)
            }
            Err(e) => {
                drop(state);
                super::close_peer(&std::sync::atomic::AtomicI32::new(fd));
                Err(e)
            }
        }
    }
}
