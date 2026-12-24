//! `sendmsg`, `recvmsg` and their many-message forms.

use super::control::control_to_guest;
use super::send::linux_msg_flags;
use super::*;

/// Linux arm64 `struct msghdr`.
#[repr(C)]
#[derive(Clone, Copy)]
pub(super) struct LinuxMsghdr {
    pub(super) name: u64,
    pub(super) namelen: u32,
    pub(super) _pad: u32,
    pub(super) iov: u64,
    pub(super) iovlen: u64,
    pub(super) control: u64,
    pub(super) controllen: u64,
    pub(super) flags: i32,
    pub(super) _pad2: u32,
}

const _: () = assert!(std::mem::size_of::<LinuxMsghdr>() == 56);

impl LinuxMsghdr {
    /// The buffers of a message, checked as `copy_msghdr_from_user` checks
    /// it.
    fn iovs(&self) -> Result<smallvec::SmallVec<[libc::iovec; 8]>, i64> {
        const UIO_MAXIOV: u64 = 1024;
        if (self.namelen as i32) < 0 {
            return Err(-(EINVAL as i64));
        }
        if self.iovlen > UIO_MAXIOV {
            return Err(-(errno::from_darwin(libc::EMSGSIZE) as i64));
        }
        crate::sys::user_memory::iovs(self.iov, self.iovlen)
    }
}

fn sendmsg_one(input: &SocketInput, m: &LinuxMsghdr, flags: u64) -> i64 {
    let iov = match m.iovs() {
        Ok(v) => v,
        Err(e) => return e,
    };
    send(
        &input,
        &iov,
        (m.name != 0).then_some((m.name, m.namelen.min(SOCKADDR_STORAGE))),
        Some((m.control, m.controllen as usize)),
        flags,
    )
}

pub(super) fn recvmsg_one(input: &SocketInput, mp: u64, flags: u64) -> i64 {
    // SAFETY: guest struct msghdr.
    let mut m = user_read!(mp, LinuxMsghdr);
    let iov = match m.iovs() {
        Ok(v) => v,
        Err(e) => return e,
    };
    let mut r = match recv(&input, &iov, m.name != 0, m.controllen as usize, flags) {
        Ok(r) => r,
        Err(e) => return e,
    };
    let stamp = any_sock(input).map_or(0, |s| s.stamp.load(Ordering::Relaxed));
    let (cl, ctrunc) = match control_to_guest(
        &mut r.ctrl,
        r.cred,
        stamp,
        flags & L_MSG_CMSG_CLOEXEC != 0,
        m.control,
        m.controllen as usize,
    ) {
        Ok(value) => value,
        Err(error) => return error,
    };
    m.controllen = cl as u64;
    m.flags = linux_msg_flags(r.flags) | ctrunc;
    if m.name != 0 {
        match &r.name {
            Some(n) => {
                let k = n.len().min(m.namelen as usize);
                // SAFETY: guest name buffer of namelen bytes.
                user_try!(unsafe {
                    crate::sys::user_memory::copy_bytes(
                        n.as_ptr() as *const u8,
                        m.name as *mut u8,
                        k,
                    )
                });
                m.namelen = n.len() as u32;
            }
            None => m.namelen = 0,
        }
    }
    // SAFETY: guest struct msghdr.
    user_write!(mp, LinuxMsghdr, m);
    r.n
}

pub fn sendmsg(a: [u64; 6]) -> i64 {
    crate::sys::close_effects::run(|| {
        let input = match SocketInput::capture(a[0] as i32) {
            Ok(input) => input,
            Err(error) => return error,
        };
        // SAFETY: guest struct msghdr.
        let m = user_read!(a[1], LinuxMsghdr);
        sendmsg_one(&input, &m, a[2])
    })
}

pub fn recvmsg(a: [u64; 6]) -> i64 {
    crate::sys::close_effects::run(|| {
        let input = match SocketInput::capture(a[0] as i32) {
            Ok(input) => input,
            Err(error) => return error,
        };
        recvmsg_one(&input, a[1], a[2])
    })
}

/// Linux `struct mmsghdr`: a msghdr and the byte count, 64 bytes.
const MMSG: u64 = 64;

pub fn sendmmsg(a: [u64; 6]) -> i64 {
    crate::sys::close_effects::run(|| {
        let input = match SocketInput::capture(a[0] as i32) {
            Ok(input) => input,
            Err(error) => return error,
        };
        let (vec, n, flags) = (a[1], a[2].min(1024), a[3]);
        for i in 0..n {
            let p = vec + i * MMSG;
            // SAFETY: guest mmsghdr array.
            let m = user_read!(p, LinuxMsghdr);
            let r = sendmsg_one(&input, &m, flags);
            if r < 0 {
                return if i > 0 { i as i64 } else { r };
            }
            // SAFETY: msg_len follows the msghdr.
            user_write!(p + 56, u32, r as u32);
        }
        n as i64
    })
}

/// recvmmsg(2). The timeout ends the call only after a message, as Linux
/// looks at it nowhere else, and what is left of it is written back.
pub fn recvmmsg(a: [u64; 6]) -> i64 {
    const NS: i64 = 1_000_000_000;
    let now = || crate::sys::clock::Base::Monotonic.now() as i64;
    let end = if a[4] == 0 {
        None
    } else {
        let [sec, nsec] = user_read!(a[4], [i64; 2]);
        if sec < 0 || !(0..NS).contains(&nsec) {
            return -(EINVAL as i64);
        }
        Some(now().saturating_add(sec.saturating_mul(NS).saturating_add(nsec)))
    };
    let left = || end.map(|end| (end - now()).max(0));
    let received = receive_many(a, || left() == Some(0));
    if received > 0
        && let Some(left) = left()
    {
        user_write!(a[4], [i64; 2], [left / NS, left % NS]);
    }
    received
}

fn receive_many(a: [u64; 6], timed_out: impl Fn() -> bool) -> i64 {
    crate::sys::close_effects::run(|| {
        let input = match SocketInput::capture(a[0] as i32) {
            Ok(input) => input,
            Err(error) => return error,
        };
        const L_MSG_WAITFORONE: u64 = 0x10000;
        let (vec, n, mut flags) = (a[1], a[2].min(1024), a[3]);
        for i in 0..n {
            let p = vec + i * MMSG;
            let r = recvmsg_one(&input, p, flags & !L_MSG_WAITFORONE);
            if r < 0 {
                if i == 0 {
                    return r;
                }
                if r != -(crate::errno::EAGAIN as i64)
                    && let Some(s) = any_sock(&input)
                {
                    s.kept_error.store(-r as i32, Ordering::Relaxed);
                }
                return i as i64;
            }
            // SAFETY: msg_len follows the msghdr.
            user_write!(p + 56, u32, r as u32);
            if flags & L_MSG_WAITFORONE != 0 {
                flags |= L_MSG_DONTWAIT;
            }
            if timed_out() {
                return i as i64 + 1;
            }
        }
        n as i64
    })
}
