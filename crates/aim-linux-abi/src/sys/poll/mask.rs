//! The signal mask a wait installs.

/// Install `mask` (a guest sigset pointer, 0 for none) for the duration of a
/// wait; returns the mask to restore.
fn swap_sigmask(mask: u64) -> Result<Option<u64>, i32> {
    if mask == 0 {
        return Ok(None);
    }
    let mut old = 0u64;
    let result =
        crate::sys::signal::rt_sigprocmask([2, mask, &mut old as *mut u64 as u64, 8, 0, 0]);
    if result < 0 {
        return Err(-result as i32);
    }
    Ok(Some(old))
}

fn restore_sigmask(old: Option<u64>) {
    if let Some(o) = old {
        crate::sys::signal::rt_sigprocmask([2, &o as *const u64 as u64, 0, 8, 0, 0]);
    }
}

/// Read the guest mask once. A fork carrier can interrupt the host call
/// several times without ending the guest wait.
pub(in crate::sys) struct WaitMask(Option<u64>);

impl WaitMask {
    pub(in crate::sys) fn install(mask: u64) -> Result<Self, i32> {
        swap_sigmask(mask).map(Self)
    }

    pub(in crate::sys) fn installed(&self) -> bool {
        self.0.is_some()
    }

    /// Whether a signal the wait's own mask lets through is due.
    pub(in crate::sys) fn pending(&self) -> bool {
        self.0.is_some()
            && crate::sys::thread::current().is_some_and(crate::sys::signal::interrupted)
    }

    pub(in crate::sys) fn finish_error(&mut self, n: i64) -> i64 {
        if n == -(crate::errno::EINTR as i64)
            && self.pending()
            && let Some(old) = self.0.take()
        {
            crate::sys::signal::save_wait_mask(old);
        }
        n
    }
}

impl Drop for WaitMask {
    fn drop(&mut self) {
        restore_sigmask(self.0);
    }
}
