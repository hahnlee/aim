//! `SCM_RIGHTS` of the files that several host descriptors make up (eventfd,
//! timerfd, signalfd): the guest's descriptors go first, then the others of
//! each, then a table that tells which are which. They cannot go inside a
//! socket of their own: Darwin empties a socket in flight whose other
//! descriptors were closed (`unp_gc`).

use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

use super::control::IncomingControl;
use super::*;
use crate::errno::Errno;
use crate::sys::{attrs, control as objects, event, signalfd};

/// `SCM_MAX_FD`, and one more byte to keep words whole.
const MOST: usize = 256;
/// What the table says of a descriptor: 0 when it is the whole file, a tag
/// of `event::export`, or a signalfd's mask, whose O_NONBLOCK no host file
/// keeps.
const SIGNAL: u8 = 0x80;
const SIGNAL_NONBLOCK: u8 = 0x81;

/// The parts of the files of one message being sent.
#[derive(Default)]
pub(super) struct Parts {
    tags: Vec<u8>,
    others: Vec<i32>,
    table: Option<OwnedFd>,
}

impl Parts {
    /// The host descriptor to send for `fd`, the message's next.
    pub(super) fn add(&mut self, fd: i32, kind: Option<&Kind>) -> Result<i32, Errno> {
        if let Some(Kind::Signal(signal)) = kind {
            self.tags.push(if fdtab::nonblocking(fd) {
                SIGNAL_NONBLOCK
            } else {
                SIGNAL
            });
            return Ok(signalfd::shared(signal).as_raw_fd());
        }
        self.tags.push(event::export(kind, &mut self.others)? as u8);
        Ok(fd)
    }

    /// What follows the guest's descriptors.
    pub(super) fn trailer(&mut self) -> Result<Vec<i32>, Errno> {
        if self.tags.iter().all(|&tag| tag == 0) {
            return Ok(Vec::new());
        }
        if self.tags.len() > MOST {
            return Err(EINVAL);
        }
        self.tags.resize(MOST, 0);
        let table =
            objects::identity_object(objects::PARTS, crate::sys::fs::O_CLOEXEC, &self.tags)?;
        // SAFETY: the new object's descriptor.
        self.table = Some(unsafe { OwnedFd::from_raw_fd(table) });
        let mut trailer = std::mem::take(&mut self.others);
        trailer.push(table);
        Ok(trailer)
    }
}

/// Room in a host control buffer for the descriptors a guest's of `cap`
/// bytes holds with their parts.
pub(super) fn room(cap: usize) -> usize {
    if cap == 0 {
        0
    } else {
        cap.min(MOST * 4) * 2 + cap + 64
    }
}

/// How many of the `received` descriptors are the guest's, the first ones,
/// and which of them are still to be adopted, once the others are put to
/// the files they are part of.
pub(super) fn assemble(
    host: &mut IncomingControl,
    received: &[i32],
) -> Result<(usize, Vec<i32>), Errno> {
    let Some((&table, rest)) = received.split_last() else {
        return Ok((0, Vec::new()));
    };
    let Ok(tags) = objects::object_identity::<MOST>(table, objects::PARTS) else {
        return Ok((received.len(), received.to_vec()));
    };
    drop(host.take(table));
    let others = |tag: u8| if tag == 0 || tag & SIGNAL != 0 { 0 } else { 2 };
    let count = (0..=rest.len())
        .find(|&n| n + tags.iter().take(n).map(|&t| others(t)).sum::<usize>() == rest.len())
        .ok_or(EINVAL)?;
    let (files, mut parts) = rest.split_at(count);
    let mut whole = Vec::new();
    for (&fd, &tag) in files.iter().zip(&tags) {
        let (own, left) = parts.split_at(others(tag));
        parts = left;
        let own: Vec<OwnedFd> = own.iter().map(|&fd| host.take(fd)).collect();
        if tag == 0 {
            whole.push(fd);
            continue;
        }
        // Its state is mapped, and only a shared memory object keeps its size.
        let state = own.last().map_or(fd, |state| state.as_raw_fd());
        let st = attrs::host_stat(attrs::Host::Fd(state))?;
        if st.st_mode & libc::S_IFMT != 0 || st.st_size == 0 {
            return Err(EINVAL);
        }
        let kind = if tag & SIGNAL != 0 {
            let signal = signalfd::load(fd)?;
            signalfd::install(fd, &signal)?;
            fdtab::set_flags(fd, tag == SIGNAL_NONBLOCK, true);
            Kind::Signal(signal)
        } else {
            let kind = event::import(tag as u32, own)?;
            event::reopen_shut(fd, &kind)?;
            kind
        };
        fdtab::insert(fd, kind);
    }
    Ok((count, whole))
}
