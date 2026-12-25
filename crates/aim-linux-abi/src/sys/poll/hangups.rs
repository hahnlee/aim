//! Waiting for what the host's poll does not report by itself: a hangup, and
//! a pipe's room for a page.

use super::*;

/// The sockets and pipes polled for no event, as EVFILT_READ knotes of a
/// kqueue of the call, polled with the others: their low-water mark out of
/// reach, they fire for the EOF and the pending error that `sock_poll` and
/// `pipe_poll` report whatever was asked (filt_soread, filt_piperead, a
/// write end's at its readers' close), and for a full socket buffer, which
/// Darwin caps the mark at. They are edge-triggered, so that a firing that
/// reports nothing (a full buffer, a half-close) is waited past, not
/// spun on, while a later one (the reset that follows) still wakes. The
/// [`full`](Pipe::full) pipes of a poll for writing join them, as
/// EVFILT_WRITE knotes whose mark is the room a pipe is writable from.
pub(super) struct Hangups {
    kq: std::os::fd::OwnedFd,
    /// The poll set's entries watched, one knote for those of one socket.
    pub(super) entries: Vec<usize>,
}

impl Hangups {
    /// Watch host socket or pipe `fd`, the poll set's `index`th entry.
    pub(super) fn watch(
        hangups: &mut Option<Self>,
        fd: i32,
        index: usize,
    ) -> Result<(), crate::errno::Errno> {
        Self::add(hangups, fd, index, libc::EVFILT_READ, isize::MAX)
    }

    /// Take the writability of each of `pipes`, polled as `host`, that is
    /// [`full`](Pipe::full) and, if this is to `wait`, watch for its room
    /// instead of `host`'s poll, which has the kqueue from here on.
    pub(super) fn rooms(
        hangups: &mut Option<Self>,
        host: &mut Vec<libc::pollfd>,
        pipes: &[Option<Pipe>],
        wait: bool,
    ) -> Result<(), crate::errno::Errno> {
        let polled = hangups.is_some();
        for (index, pipe) in pipes.iter().enumerate() {
            let h = &mut host[index];
            if pipe.is_some_and(|pipe| pipe.full(h)) && wait {
                h.events &= !libc::POLLOUT;
                let mark = PIPE_BUF as isize;
                Self::add(hangups, h.fd, index, libc::EVFILT_WRITE, mark)?;
            }
        }
        if !polled {
            host.extend(hangups.as_ref().map(Self::pollfd));
        }
        Ok(())
    }

    fn add(
        hangups: &mut Option<Self>,
        fd: i32,
        index: usize,
        filter: i16,
        mark: isize,
    ) -> Result<(), crate::errno::Errno> {
        let this = match hangups {
            Some(hangups) => hangups,
            None => {
                // SAFETY: a new kqueue, owned from here.
                let kq = unsafe { libc::kqueue() };
                if kq < 0 {
                    return Err(errno::last());
                }
                use std::os::fd::FromRawFd;
                // SAFETY: the kqueue just created.
                hangups.insert(Self {
                    kq: unsafe { std::os::fd::OwnedFd::from_raw_fd(kq) },
                    entries: Vec::new(),
                })
            }
        };
        this.entries.push(index);
        let change = libc::kevent {
            ident: fd as usize,
            filter,
            flags: libc::EV_ADD | libc::EV_CLEAR | libc::EV_RECEIPT,
            fflags: libc::NOTE_LOWAT,
            data: mark,
            udata: std::ptr::null_mut(),
        };
        // SAFETY: one change, its receipt into a local event.
        let mut receipt: libc::kevent = unsafe { std::mem::zeroed() };
        let n = unsafe {
            libc::kevent(
                this.kq.as_raw_fd(),
                &change,
                1,
                &mut receipt,
                1,
                std::ptr::null(),
            )
        };
        if n < 0 {
            return Err(errno::last());
        }
        match receipt.data {
            0 => Ok(()),
            error => Err(errno::from_darwin(error as i32)),
        }
    }

    /// Take the knotes fired since the last pass, adding HUP to the host
    /// revents of each entry of a socket or pipe at EOF, as Darwin's poll
    /// does, and OUT to those of a pipe with room.
    pub(super) fn fired(&self, host: &mut [libc::pollfd]) -> Result<(), crate::errno::Errno> {
        let zero = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        loop {
            // SAFETY: an event array we own.
            let mut events: [libc::kevent; 16] = unsafe { std::mem::zeroed() };
            let n = unsafe {
                libc::kevent(
                    self.kq.as_raw_fd(),
                    std::ptr::null(),
                    0,
                    events.as_mut_ptr(),
                    events.len() as i32,
                    &zero,
                )
            };
            if n < 0 {
                return Err(errno::last());
            }
            for event in &events[..n as usize] {
                let revents = if event.flags & libc::EV_EOF != 0 {
                    POLLHUP
                } else if event.filter == libc::EVFILT_WRITE && event.data >= PIPE_BUF as isize {
                    // A named FIFO's fires for less than its mark.
                    libc::POLLOUT
                } else {
                    continue;
                };
                for &index in &self.entries {
                    if host[index].fd as usize == event.ident {
                        host[index].revents |= revents;
                    }
                }
            }
            if (n as usize) < events.len() {
                return Ok(());
            }
        }
    }

    pub(super) fn pollfd(&self) -> libc::pollfd {
        libc::pollfd {
            fd: self.kq.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        }
    }
}
