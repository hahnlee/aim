//! The wake for a pidfd's hangup.

use super::*;
use std::os::fd::IntoRawFd;

/// `EVFILT_USER` ident of a reap watch's "reaped here" filter.
const REAPED: usize = 0;
/// `NOTE_REAP` (`<sys/event.h>`): deprecated, but xnu still posts it to
/// the process's knotes when its parent reaps it.
const NOTE_REAP: u32 = 0x1000_0000;

/// A hidden kqueue that polls readable once a pidfd's process is reaped,
/// as `pidfd_poll`'s EPOLLHUP; the pidfd itself is readable from the exit.
/// Its `NOTE_REAP` filter sees the reap by whichever process does it, but
/// Darwin attaches none to a zombie. For a process that was one when
/// watched, a "reaped here" user filter, which this process triggers as it
/// reaps the pid or finds it reaped, and [`Self::watch_reaper`].
pub(super) struct ReapWatch {
    queue: i32,
    marker: Option<i32>,
}

impl ReapWatch {
    /// One on the kqueue `fd`, a new one's or an alias of a watch's.
    pub(super) fn of(fd: i32) -> Self {
        let queue = fdtab::hide(fd);
        fdtab::set_flags(queue, false, true);
        Self {
            queue,
            marker: None,
        }
    }

    pub(super) fn fd(&self) -> i32 {
        self.queue
    }

    /// The process was reaped.
    pub(super) fn trigger(&self) {
        apply(
            self.queue,
            &[kev(REAPED, libc::EVFILT_USER, 0, libc::NOTE_TRIGGER)],
        );
    }

    // Darwin already discarded the kqueue. Release only its reservation,
    // before the child can reuse the number for another private descriptor.
    pub(super) fn discard(self) {
        fdtab::unhide(self.queue);
        crate::sys::fd_visibility::private_closed(self.queue);
        self.close_marker();
        std::mem::forget(self);
    }

    fn close_marker(&self) {
        if let Some(marker) = self.marker
            && let Err(error) = fdtab::close_fork_private(marker)
        {
            crate::diag!("pidfd reap marker close: errno {error}");
        }
    }

    /// Watch zombie `pid` for its reap by another process: the reaper
    /// deletes the pid's marker, and Darwin has reaped the zombies of a
    /// parent that exits before it posts the exit.
    fn watch_reaper(&mut self, pid: i32) -> Result<(), errno::Errno> {
        let host = |e: std::io::Error| errno::from_darwin(e.raw_os_error().unwrap_or(libc::EIO));
        let mut changes = Vec::new();
        if let Some(dir) = crate::sys::cred::by_pid_dir() {
            let marker = aim_storage::process_identity::reap_marker(dir, pid).map_err(host)?;
            let marker = fdtab::hide(marker.into_raw_fd());
            self.marker = Some(marker);
            fdtab::set_flags(marker, false, true);
            changes.push(kev(
                marker as usize,
                libc::EVFILT_VNODE,
                libc::EV_ADD,
                libc::NOTE_DELETE,
            ));
        }
        // None once it was reaped, which the watch's maker looks for.
        if let Ok(zombie) = ProcessIdentity::metadata_strict(pid) {
            changes.push(kev(
                zombie.pbi_ppid as usize,
                libc::EVFILT_PROC,
                libc::EV_ADD,
                libc::NOTE_EXIT,
            ));
        }
        for error in apply(self.queue, &changes) {
            // The parent went, and the zombie with it.
            if error != 0 && error != libc::ESRCH as i64 {
                return Err(errno::from_darwin(error as i32));
            }
        }
        Ok(())
    }

    pub(super) fn new(pid: i32) -> Result<Self, i64> {
        // SAFETY: plain kqueue creation.
        let kq = unsafe { libc::kqueue() };
        if kq < 0 {
            return Err(-(errno::last() as i64));
        }
        let mut watch = Self::of(kq);
        let r = apply(
            watch.queue,
            &[
                kev(REAPED, libc::EVFILT_USER, libc::EV_ADD, 0),
                kev(pid as usize, libc::EVFILT_PROC, libc::EV_ADD, NOTE_REAP),
            ],
        );
        // A process filter fails for a zombie or a process gone (ESRCH),
        // or one this process may not watch: as for the pidfd's own
        // (`new_pidfd_kqueue`), the pidfd stays.
        match r[..] {
            [0, 0] => Ok(watch),
            [0, _] => {
                watch.watch_reaper(pid).map_err(|error| -(error as i64))?;
                Ok(watch)
            }
            [e, _] => Err(-(errno::from_darwin(e as i32) as i64)),
            _ => Err(-(EINVAL as i64)),
        }
    }
}

impl Drop for ReapWatch {
    fn drop(&mut self) {
        if let Err(error) = fdtab::close_fork_private(self.queue) {
            crate::diag!("pidfd reap watch close: errno {error}");
        }
        self.close_marker();
    }
}
