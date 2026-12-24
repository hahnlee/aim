//! SO_RCVTIMEO and SO_SNDTIMEO where Darwin's calls do not keep them.
use super::*;
use std::time::{Duration, Instant};

/// Host socket `fd`'s timeout `option`; zero: none.
pub(super) fn of(fd: i32, option: i32) -> Duration {
    let mut timeout = libc::timeval {
        tv_sec: 0,
        tv_usec: 0,
    };
    let mut len = std::mem::size_of::<libc::timeval>() as u32;
    // SAFETY: a timeval of ours, of its length.
    unsafe {
        libc::getsockopt(
            fd,
            libc::SOL_SOCKET,
            option,
            (&mut timeout as *mut libc::timeval).cast(),
            &mut len,
        )
    };
    Duration::new(timeout.tv_sec as u64, timeout.tv_usec as u32 * 1000)
}

/// When a call that starts now is to stop waiting.
#[derive(Clone, Copy)]
pub(super) struct Deadline(Option<Instant>);

impl Deadline {
    pub(super) fn of(fd: i32, option: i32) -> Self {
        let timeout = of(fd, option);
        Self(
            (!timeout.is_zero())
                .then(|| Instant::now().checked_add(timeout))
                .flatten(),
        )
    }

    pub(super) fn timed(&self) -> bool {
        self.0.is_some()
    }

    /// Whether host socket `fd` is ready for `events` in time, or EINTR.
    pub(super) fn poll(&self, fd: i32, events: i16) -> Result<bool, errno::Errno> {
        let ns = self.0.map_or(-1, |end| {
            let left = end.saturating_duration_since(Instant::now());
            left.as_nanos().min(i64::MAX as u128) as i64
        });
        let mut ready = libc::pollfd {
            fd,
            events,
            revents: 0,
        };
        // SAFETY: one pollfd of ours.
        match unsafe { blocking::poll(&mut ready, 1, ns) } {
            n if n < 0 => Err(errno::last()),
            n => Ok(n > 0),
        }
    }

    /// Whether the guest is to see the EINTR of a wait: only if a signal of
    /// its own is due, for which a timed call is not restarted
    /// (`sock_intr_errno`).
    pub(super) fn interrupted(&self) -> bool {
        let due = crate::sys::signal::due();
        if due && self.timed() {
            crate::sys::signal::not_restarted();
        }
        due
    }

    /// Sleeps for `time`, but not past the end: whether there is time left, or
    /// EINTR.
    pub(super) fn sleep(&self, time: Duration) -> Result<bool, errno::Errno> {
        let start = Instant::now();
        let left = |end: Instant| end.saturating_duration_since(Instant::now());
        loop {
            let rest = left(start + time).min(self.0.map_or(time, left));
            if rest.is_zero() {
                return Ok(self.0.is_none_or(|end| !left(end).is_zero()));
            }
            // SAFETY: no pollfds.
            let n = unsafe { blocking::poll(std::ptr::null_mut(), 0, rest.as_nanos() as i64) };
            if n < 0 && self.interrupted() {
                return Err(errno::EINTR);
            }
        }
    }

    /// [`poll`](Self::poll), past the host's own signals.
    pub(super) fn wait(&self, fd: i32, events: i16) -> Result<bool, errno::Errno> {
        loop {
            match self.poll(fd, events) {
                Err(errno::EINTR) if !self.interrupted() => {}
                result => return result,
            }
        }
    }
}
