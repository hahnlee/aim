//! The files a fork's child must close or restore.

use super::closing::RETIRED;
use super::*;

pub struct ForkPrivateFd {
    held: Option<std::os::fd::OwnedFd>,
    target: i32,
}

impl ForkPrivateFd {
    pub fn source(&self) -> std::os::fd::BorrowedFd<'_> {
        use std::os::fd::AsFd;
        self.held.as_ref().unwrap().as_fd()
    }
    pub fn target(&self) -> i32 {
        self.target
    }
}

impl Drop for ForkPrivateFd {
    fn drop(&mut self) {
        use std::os::fd::AsRawFd;
        let close = |held: std::os::fd::OwnedFd| {
            let fd = held.as_raw_fd();
            unhide(fd);
            drop(held);
            crate::sys::fd_visibility::private_closed(fd);
        };
        let held = self.held.take().unwrap();
        if RETIRED.with(|owners| owners.borrow().is_some()) {
            close(held);
        } else {
            let _guard = lifecycle();
            close(held);
        }
    }
}

thread_local! {pub(super) static RESTORED_PRIVATE:std::cell::RefCell<Vec<i32>>=const{std::cell::RefCell::new(Vec::new())};}

pub(crate) fn take_restored_private_targets() -> Vec<i32> {
    RESTORED_PRIVATE.with(|targets| std::mem::take(&mut *targets.borrow_mut()))
}

pub(crate) fn remember_restored_private(fds: &[i32]) {
    RESTORED_PRIVATE.with(|targets| {
        let mut targets = targets.borrow_mut();
        for fd in fds {
            if !targets.contains(fd) {
                targets.push(*fd);
            }
        }
    });
}

pub(crate) fn close_fork_private(fd: i32) -> Result<(), crate::errno::Errno> {
    fn close(fd: i32) -> Result<(), crate::errno::Errno> {
        if visible(fd) {
            return Err(crate::errno::EBADF);
        }
        unhide(fd);
        let result = unsafe { libc::close(fd) };
        if result < 0 {
            return Err(crate::errno::last());
        }
        crate::sys::fd_visibility::private_closed(fd);
        Ok(())
    }
    if RETIRED.with(|owners| owners.borrow().is_some()) {
        return close(fd);
    }
    let _guard = lifecycle();
    close(fd)
}

pub fn hold_fork_private(
    fd: std::os::fd::BorrowedFd<'_>,
) -> Result<ForkPrivateFd, crate::errno::Errno> {
    if RETIRED.with(|owners| owners.borrow().is_some()) {
        return hold_fork_private_locked(fd);
    }
    let _guard = lifecycle();
    hold_fork_private_locked(fd)
}

fn hold_fork_private_locked(
    fd: std::os::fd::BorrowedFd<'_>,
) -> Result<ForkPrivateFd, crate::errno::Errno> {
    use std::os::fd::{AsRawFd, FromRawFd};
    let target = fd.as_raw_fd();
    let held = unsafe { libc::fcntl(target, libc::F_DUPFD_CLOEXEC, 3) };
    if held < 0 {
        return Err(crate::errno::last());
    }
    // spawn.h accepts only sources below OPEN_MAX; do not relocate these aliases
    // through the general high-slot private registrar.
    if held >= 10240 {
        unsafe {
            libc::close(held);
        }
        return Err(crate::errno::from_darwin(libc::EMFILE));
    }
    if let Err(error) = crate::sys::fd_visibility::hide(held) {
        unsafe {
            libc::close(held);
        }
        return Err(error);
    }
    keep_hidden(held);
    Ok(ForkPrivateFd {
        held: Some(unsafe { std::os::fd::OwnedFd::from_raw_fd(held) }),
        target,
    })
}

/// The same slot list drives inheritance, typed state and publication.
/// A concurrent producer can make a new slot visible after this snapshot
/// but cannot replace a captured one under lifecycle admission.
pub(in crate::sys) struct ForkFiles {
    pub slots: Vec<i32>,
    pub queues: Vec<i32>,
    pub flags: Vec<(i32, bool, i32)>,
    pub owners: Vec<ForkPrivateFd>,
}

pub(in crate::sys) fn fork_guest_snapshot() -> Result<ForkFiles, crate::errno::Errno> {
    let slots = crate::sys::fd_visibility::visible();
    let mut flags = Vec::with_capacity(slots.len());
    let mut owners = Vec::new();
    let mut queues = Vec::new();
    for &fd in &slots {
        let value = unsafe { libc::fcntl(fd, libc::F_GETFD) };
        if value < 0 {
            return Err(crate::errno::last());
        }
        let kqueue = matches!(
            get(fd),
            Some(Kind::Epoll(_) | Kind::Inotify(_) | Kind::PidFd(_))
        );
        let status = if kqueue {
            queues.push(fd);
            // SAFETY: plain fcntl.
            let status = unsafe { libc::fcntl(fd, libc::F_GETFL) };
            if status < 0 {
                return Err(crate::errno::last());
            }
            status & (libc::O_NONBLOCK | libc::O_ASYNC)
        } else {
            0
        };
        flags.push((fd, value & libc::FD_CLOEXEC != 0, status));
        if !kqueue {
            owners.push(hold_fork_private(unsafe {
                std::os::fd::BorrowedFd::borrow_raw(fd)
            })?);
        }
    }
    Ok(ForkFiles {
        slots,
        queues,
        flags,
        owners,
    })
}
