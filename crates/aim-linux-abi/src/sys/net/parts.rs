//! `SCM_RIGHTS` of the files that several host descriptors make up (eventfd,
//! timerfd, signalfd, one whose owner `fasync` keeps): the guest's
//! descriptors go first, then the others of each, then a table that tells
//! which are which. They cannot go inside a socket of their own: Darwin
//! empties a socket in flight whose other descriptors were closed
//! (`unp_gc`).

use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

use super::control::IncomingControl;
use super::*;
use crate::errno::Errno;
use crate::sys::{attrs, control as objects, event, fasync, signalfd};

/// `SCM_MAX_FD`, and one more byte to keep words whole.
const MOST: usize = 256;
/// What the table says of a descriptor: 0 when it is the whole file, a tag
/// of `event::export`, or a signalfd's mask, whose O_NONBLOCK no host file
/// keeps.
const SIGNAL: u8 = 0x80;
const SIGNAL_NONBLOCK: u8 = 0x81;
/// Added to any of these: the file's owner's record is the last of its parts.
const OWNED: u8 = 0x40;

/// The parts of the files of one message being sent.
#[derive(Default)]
pub(super) struct Parts {
    tags: Vec<u8>,
    others: Vec<i32>,
    records: Vec<OwnedFd>,
    table: Option<OwnedFd>,
}

impl Parts {
    /// The host descriptor to send for guest `fd`, the message's next, whose
    /// own is `host`.
    pub(super) fn add(&mut self, fd: i32, host: i32, kind: Option<&Kind>) -> Result<i32, Errno> {
        let (mut tag, sent) = match kind {
            Some(Kind::Signal(signal)) => {
                let nonblocking = fdtab::nonblocking(host);
                let tag = if nonblocking { SIGNAL_NONBLOCK } else { SIGNAL };
                (tag, signalfd::shared(signal).as_raw_fd())
            }
            _ => (event::export(kind, &mut self.others)? as u8, host),
        };
        if let Some(record) = fasync::record(fd)? {
            tag |= OWNED;
            self.others.push(record.as_raw_fd());
            self.records.push(record);
        }
        self.tags.push(tag);
        Ok(sent)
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
        cap.min(MOST * 4) * 3 + cap + 64
    }
}

/// What [`assemble`] made of the descriptors of a message.
#[derive(Default)]
pub(super) struct Assembled {
    /// How many are the guest's, the first ones.
    pub(super) guests: usize,
    /// Those still to be adopted.
    pub(super) whole: Vec<i32>,
    /// Those whose owner is to be taken over then, with its record.
    pub(super) owned: Vec<(i32, OwnedFd)>,
}

/// Shared memory, the only file that keeps the size it was mapped with.
fn check_state(fd: i32) -> Result<(), Errno> {
    let st = attrs::host_stat(attrs::Host::Fd(fd))?;
    if st.st_mode & libc::S_IFMT != 0 || st.st_size == 0 {
        return Err(EINVAL);
    }
    Ok(())
}

/// Put the parts among the `received` descriptors to the files they are
/// part of.
pub(super) fn assemble(host: &mut IncomingControl, received: &[i32]) -> Result<Assembled, Errno> {
    let Some((&table, rest)) = received.split_last() else {
        return Ok(Assembled::default());
    };
    let Ok(tags) = objects::object_identity::<MOST>(table, objects::PARTS) else {
        return Ok(Assembled {
            guests: received.len(),
            whole: received.to_vec(),
            owned: Vec::new(),
        });
    };
    drop(host.take(table));
    let others = |tag: u8| match tag & !OWNED {
        0 | SIGNAL | SIGNAL_NONBLOCK => usize::from(tag & OWNED != 0),
        _ => 2 + usize::from(tag & OWNED != 0),
    };
    let count = (0..=rest.len())
        .find(|&n| n + tags.iter().take(n).map(|&t| others(t)).sum::<usize>() == rest.len())
        .ok_or(EINVAL)?;
    let (files, mut parts) = rest.split_at(count);
    let mut assembled = Assembled {
        guests: count,
        ..Default::default()
    };
    for (&fd, &tag) in files.iter().zip(&tags) {
        let (own, left) = parts.split_at(others(tag));
        parts = left;
        let mut own: Vec<OwnedFd> = own.iter().map(|&fd| host.take(fd)).collect();
        if tag & OWNED != 0 {
            let record = own.pop().ok_or(EINVAL)?;
            check_state(record.as_raw_fd())?;
            assembled.owned.push((fd, record));
        }
        let tag = tag & !OWNED;
        if tag == 0 {
            assembled.whole.push(fd);
            continue;
        }
        check_state(own.last().map_or(fd, |state| state.as_raw_fd()))?;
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
    Ok(assembled)
}
