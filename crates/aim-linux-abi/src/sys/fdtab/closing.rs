//! Closing descriptors, and the lifecycle lock a close is admitted under.

use super::borrow::{Draining, drain_borrows};
use super::*;

/// Receipt-owned reserved descriptors may still be unpublished. Hidden storage
/// descriptors never belong to a Binder receipt or a guest close operation.
pub fn close_owned_guest(fd: i32, allow_reserved: bool) -> Result<(), crate::errno::Errno> {
    close_owned(fd, allow_reserved)
}

/// Commit a validated exec close set. All slow owner acknowledgements finish
/// before the first native descriptor is closed, and typed owners stay pinned
/// through the native close loop so their retirement cannot publish early.
pub(in crate::sys) fn close_exec_batch(mut targets: Vec<i32>) -> Result<(), crate::errno::Errno> {
    targets.sort_unstable();
    if targets.windows(2).any(|pair| pair[0] == pair[1]) {
        return Err(crate::errno::EINVAL);
    }
    let mut closed = Vec::with_capacity(targets.len());
    for fd in targets {
        let mut guard = close_admission(fd)?;
        // The native exec close loop runs later and can still be aborted.
        let last_socket = guard.last_socket.take();
        if is_hidden(fd) || !visible(fd) {
            return Err(crate::errno::EBADF);
        }
        let retained = get(fd);
        let file = crate::sys::fuse_client::get(fd);
        let posix = guest_close_owner(fd)?;
        let socket = matches!(retained, Some(Kind::Sock(_)));
        withdraw_guest(fd)?;
        on_close(fd);
        let binder_flush = guard.finish(true);
        let flush = file.as_ref().map(|file| {
            crate::sys::fuse_cache::flush_file(file)
                .and_then(|_| crate::sys::fuse_client::flush(file))
        });
        finish_guest_close(posix)?;
        binder_flush?;
        flush.unwrap_or(Ok(()))?;
        closed.push((fd, socket, retained, file, last_socket));
    }
    #[cfg(test)]
    BEFORE_EXEC_NATIVE_CLOSE.with(|hook| {
        if let Some(hook) = hook.borrow_mut().take() {
            hook();
        }
    });
    // Socket retirement is only observed by later guest socket operations.
    // Admit it before native close so the close loop itself contains no lock,
    // IPC, file-system operation, or owner drop between observable closes.
    for (_, socket, ..) in &closed {
        if *socket {
            crate::sys::close_effects::note_socket_close();
        }
    }
    let mut error = None;
    for (fd, _, _, _, last_socket) in &mut closed {
        if unsafe { libc::close(*fd) } < 0 {
            *last_socket = None;
            error.get_or_insert_with(crate::errno::last);
        }
    }
    for receipt in closed.iter().filter_map(|entry| entry.4) {
        reclaim_socket(receipt);
    }
    drop(closed);
    error.map_or(Ok(()), Err)
}

#[cfg(test)]
thread_local! {pub(in crate::sys) static BEFORE_EXEC_NATIVE_CLOSE:std::cell::RefCell<Option<Box<dyn FnOnce()>>>=const{std::cell::RefCell::new(None)};}

fn close_owned(fd: i32, allow_reserved: bool) -> Result<(), crate::errno::Errno> {
    let guard = close_admission(fd)?;
    if is_hidden(fd) || (!allow_reserved && !visible(fd)) {
        return Err(crate::errno::EBADF);
    }
    let retained = get(fd);
    let file = crate::sys::fuse_client::get(fd);
    let posix = guest_close_owner(fd)?;
    let socket = matches!(retained, Some(Kind::Sock(_)));
    if visible(fd) {
        withdraw_guest(fd)?;
    }
    on_close(fd);
    let result = unsafe { libc::close(fd) };
    let error = if result < 0 {
        let error = crate::errno::last();
        if allow_reserved && error == crate::errno::EBADF {
            None
        } else {
            Some(error)
        }
    } else {
        None
    };
    let binder_flush = guard.finish(result >= 0);
    let flush = if error.is_none() {
        file.as_ref().map(|file| {
            crate::sys::fuse_cache::flush_file(file)
                .and_then(|_| crate::sys::fuse_client::flush(file))
        })
    } else {
        None
    };
    drop(retained);
    drop(file);
    if result >= 0 && socket {
        crate::sys::close_effects::note_socket_close();
    }
    match error {
        Some(error) => Err(error),
        None => {
            finish_guest_close(posix)?;
            binder_flush?;
            flush.unwrap_or(Ok(()))
        }
    }
}

pub(in crate::sys) type CloseOwner = Option<(
    std::sync::Arc<crate::sys::posix_locks::Client>,
    aim_storage::inode_lease::Identity,
)>;

pub(in crate::sys) fn guest_close_owner(fd: i32) -> Result<CloseOwner, crate::errno::Errno> {
    let client = match crate::sys::posix_locks::current() {
        // As Linux's locks_remove_posix: there is nothing to release.
        Ok(client) if !client.holds_locks() => return Ok(None),
        Ok(client) => client,
        Err(37) => return Ok(None),
        Err(error) => return Err(error),
    };
    let identity = match aim_storage::inode_lease::Identity::from_fd(unsafe {
        std::os::fd::BorrowedFd::borrow_raw(fd)
    }) {
        Ok(identity) => identity,
        Err(error) if error.raw_os_error() == Some(libc::EBADF) => return Ok(None),
        Err(error) => {
            return Err(crate::errno::from_darwin(
                error.raw_os_error().unwrap_or(libc::EIO),
            ));
        }
    };
    Ok(Some((client, identity)))
}

pub(in crate::sys) fn finish_guest_close(owner: CloseOwner) -> Result<(), crate::errno::Errno> {
    if let Some((client, identity)) = owner {
        client.close_inode(identity)?;
    }
    Ok(())
}

static LIFECYCLE: Mutex<()> = Mutex::new(());

thread_local! {pub(super) static RETIRED:std::cell::RefCell<Option<Vec<Kind>>>=const{std::cell::RefCell::new(None)};}

// A memfd's last descriptor closed under the lifecycle lock: reclaimed
// once it is released (`memfd::reclaim_closed` takes the VM epoch, which
// comes before this lock).
thread_local! {static RECLAIM_MEMFDS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };}

pub(crate) struct Lifecycle {
    pub(super) guard: Option<std::sync::MutexGuard<'static, ()>>,
}

impl Drop for Lifecycle {
    fn drop(&mut self) {
        let retired = RETIRED.with(|owners| owners.borrow_mut().take());
        drop(self.guard.take());
        drop(retired);
        if RECLAIM_MEMFDS.take() {
            memfd::reclaim_closed();
        }
    }
}

pub(crate) fn lifecycle() -> Lifecycle {
    let guard = LIFECYCLE.lock().unwrap_or_else(|error| error.into_inner());
    RETIRED.with(|owners| {
        assert!(owners.borrow().is_none());
        *owners.borrow_mut() = Some(Vec::new());
    });
    Lifecycle { guard: Some(guard) }
}

pub(super) fn retire(kind: Option<Kind>) {
    if let Some(k) = kind.as_ref().and_then(memfd::kind_key)
        && memfd::closed(k)
    {
        if RETIRED.with(|owners| owners.borrow().is_some()) {
            RECLAIM_MEMFDS.set(true);
        } else {
            memfd::reclaim_closed();
        }
    }
    let mut kind = kind;
    RETIRED.with(|owners| {
        if let Some(retired) = owners.borrow_mut().as_mut() {
            if let Some(owner) = kind.take() {
                retired.push(owner);
            }
        }
    });
    drop(kind);
}

/// Whether this thread has a memfd reclaim waiting for its lifecycle lock.
pub(in crate::sys) fn reclaim_pending() -> bool {
    RECLAIM_MEMFDS.get()
}

/// Keep the retired Binder open description through its close flush, without
/// nesting private allocation or performing IPC under the lifecycle lock.
pub(crate) struct CloseAdmission {
    guard: Option<Lifecycle>,
    pin: Option<Pinned>,
    _draining: Draining,
    last_socket: Option<aim_storage::socket_inode::Receipt>,
}

impl Drop for CloseAdmission {
    fn drop(&mut self) {
        drop(self.guard.take());
        drop(self.pin.take());
    }
}

fn reclaim_socket(receipt: aim_storage::socket_inode::Receipt) {
    if let Err(error) = net::socket_inode::reclaim(receipt) {
        eprintln!("socket inode retirement failed: errno {error}");
    }
}

impl CloseAdmission {
    pub(crate) fn finish(mut self, closed: bool) -> Result<(), crate::errno::Errno> {
        drop(self.guard.take());
        if closed {
            if let Some(receipt) = self.last_socket {
                reclaim_socket(receipt);
            }
            if let Some(Kind::Binder(file)) = self.pin.as_ref().and_then(|pin| pin.kind()) {
                file.flush()?;
            }
        }
        Ok(())
    }
}

pub(crate) fn close_admission(fd: i32) -> Result<CloseAdmission, crate::errno::Errno> {
    // Before the lifecycle lock, which a borrower's I/O may take.
    let draining = drain_borrows(fd);
    loop {
        let pin = if visible(fd) && matches!(get(fd), Some(Kind::Binder(_))) {
            Some(pin_guest(fd)?)
        } else {
            None
        };
        let guard = lifecycle();
        let current = if visible(fd) { get(fd) } else { None };
        let same = match (current.as_ref(), pin.as_ref().and_then(|pin| pin.kind())) {
            (Some(Kind::Binder(current)), Some(Kind::Binder(captured))) => {
                current.port == captured.port
            }
            (Some(Kind::Binder(_)), _) | (_, Some(Kind::Binder(_))) => false,
            _ => true,
        };
        if same {
            let last_socket = match current {
                Some(Kind::Sock(socket)) => net::socket_inode::final_receipt(fd, &socket),
                _ => None,
            };
            return Ok(CloseAdmission {
                last_socket,
                guard: Some(guard),
                pin,
                _draining: draining,
            });
        }
        drop(guard);
        drop(pin);
    }
}
