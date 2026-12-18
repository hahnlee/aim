//! After fork the socket still conveys readiness. Its token and the
//! deadline must change under the same lock in every process.
use super::{Base, MutexGuard, Ordering, TimerFd, TimerState};
use crate::errno::{self, Errno};
use std::ops::{Deref, DerefMut};

type Words = [u64; 3];

fn store(fd: i32, s: &TimerState) -> Result<(), Errno> {
    let words: Words = [
        s.next,
        s.interval,
        u64::from(s.clock.index())
            | (s.token as u64) << 8
            | (s.cancel_on_set as u64) << 9
            | (s.canceled as u64) << 10,
    ];
    loop {
        // SAFETY: a complete initialized record at offset zero.
        let n = unsafe { libc::pwrite(fd, words.as_ptr().cast(), size_of::<Words>(), 0) };
        if n >= 0 {
            return if n as usize == size_of::<Words>() {
                Ok(())
            } else {
                Err(errno::EIO)
            };
        }
        let e = errno::last();
        if e != errno::EINTR {
            return Err(e);
        }
    }
}

fn load(fd: i32) -> Result<TimerState, Errno> {
    let mut words: Words = [0; 3];
    loop {
        // SAFETY: the entire output record is writable.
        let n = unsafe { libc::pread(fd, words.as_mut_ptr().cast(), size_of::<Words>(), 0) };
        if n >= 0 {
            if n as usize != size_of::<Words>() {
                return Err(errno::EIO);
            }
            break;
        }
        let e = errno::last();
        if e != errno::EINTR {
            return Err(e);
        }
    }
    let [next, interval, bits] = words;
    Ok(TimerState {
        next,
        interval,
        clock: Base::from_index((bits & 255) as u32),
        token: bits & 256 != 0,
        cancel_on_set: bits & 512 != 0,
        canceled: bits & 1024 != 0,
    })
}

pub(super) struct Guard<'a> {
    state: MutexGuard<'a, TimerState>,
    fd: i32,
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
    // Only changes write the file. A read-only scan must not trigger a
    // new NOTE_WRITE on every timer queue.
    pub(super) fn commit(self) -> Result<(), Errno> {
        if self.fd >= 0 {
            store(self.fd, &self.state)?;
        }
        Ok(())
    }
}

impl Drop for Guard<'_> {
    fn drop(&mut self) {
        if self.fd >= 0
            && let Err(e) = record_lock(self.fd, libc::F_UNLCK)
        {
            crate::diag!("timerfd unlock: errno {e}");
        }
    }
}

impl TimerFd {
    pub(super) fn locked(&self) -> Result<Guard<'_>, Errno> {
        let state = self.state.lock().unwrap();
        let fd = self.shared.load(Ordering::Relaxed);
        if fd >= 0 {
            record_lock(fd, libc::F_WRLCK)?;
        }
        let mut guard = Guard { state, fd };
        if fd >= 0 {
            *guard = load(fd)?;
        }
        Ok(guard)
    }

    pub(in crate::sys) fn share(&self) -> Result<i32, Errno> {
        let state = self.state.lock().unwrap();
        let fd = self.shared.load(Ordering::Relaxed);
        if fd >= 0 {
            return Ok(fd);
        }
        let fd = lock_file()?;
        if let Err(e) = store(fd, &state).and_then(|_| crate::sys::park::watch_timer(fd)) {
            drop(state);
            super::close_peer(&std::sync::atomic::AtomicI32::new(fd));
            return Err(e);
        }
        self.shared.store(fd, Ordering::Relaxed);
        Ok(fd)
    }
}

/// Takes (F_WRLCK) or drops (F_UNLCK) this process's lock on all of `fd`.
fn record_lock(fd: i32, kind: i16) -> Result<(), crate::errno::Errno> {
    // SAFETY: a zeroed flock is a valid whole-file range.
    let mut range: libc::flock = unsafe { std::mem::zeroed() };
    range.l_type = kind;
    range.l_whence = libc::SEEK_SET as i16;
    loop {
        // SAFETY: fcntl with a flock on our stack.
        if unsafe { libc::fcntl(fd, libc::F_SETLKW, &range) } == 0 {
            return Ok(());
        }
        match errno::last() {
            errno::EINTR => continue,
            error => return Err(error),
        }
    }
}

/// A new unlinked file for shared timer state, hidden.
fn lock_file() -> Result<i32, crate::errno::Errno> {
    Ok(super::fdtab::hide(crate::vfs::unnamed_file("linux-abi-timerfd")?))
}
