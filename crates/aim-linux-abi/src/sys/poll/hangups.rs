//! Waiting for a hangup the host does not report by itself.

use super::*;

/// The sockets and pipes polled for no event, as EVFILT_READ knotes of a
/// kqueue of the call, polled with the others: their low-water mark out of
/// reach, they fire for the EOF and the pending error that `sock_poll` and
/// `pipe_poll` report whatever was asked (filt_soread, filt_piperead, a
/// write end's at its readers' close), and for a full socket buffer, which
/// Darwin caps the mark at. They are edge-triggered, so that a firing that
/// reports nothing (a full buffer, a half-close) is waited past, not
/// spun on, while a later one (the reset that follows) still wakes.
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
            filter: libc::EVFILT_READ,
            flags: libc::EV_ADD | libc::EV_CLEAR | libc::EV_RECEIPT,
            fflags: libc::NOTE_LOWAT,
            data: isize::MAX,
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
    /// revents of each entry of a socket or pipe at EOF: what Darwin's poll
    /// reports for it.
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
                if event.flags & libc::EV_EOF == 0 {
                    continue;
                }
                for &index in &self.entries {
                    if host[index].fd as usize == event.ident {
                        host[index].revents |= POLLHUP;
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
