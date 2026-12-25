//! A listening TCP socket's receive shutdown, which `inet_shutdown` answers
//! by disconnecting it (`tcp_disconnect`).
use super::query_options::{SO_ACCEPTCONN, SOI_OPTIONS, SOI_STATE, SS_CANTRCVMORE, socket_info};
use super::*;

/// Whether host socket `fd` is a listener that [`disconnect`] ended, for
/// every process that shares it: Darwin keeps SO_ACCEPTCONN set.
pub(super) fn disconnected(fd: i32) -> bool {
    socket_info(fd).is_some_and(|info| ended(&info))
}

pub(super) fn ended(info: &[u8]) -> bool {
    let field = |at: usize| i16::from_ne_bytes(info[at..at + 2].try_into().unwrap());
    field(SOI_OPTIONS) & SO_ACCEPTCONN != 0 && field(SOI_STATE) & SS_CANTRCVMORE != 0
}

/// Ends listening on `s`, host socket `fd`: later connects are refused, an
/// `accept` waiting on it fails and the queued connections are reset
/// (`inet_csk_listen_stop`). The socket is in `TCP_CLOSE` again, with no
/// shutdown.
pub(super) fn disconnect(s: &Sock, fd: i32) -> i64 {
    // SAFETY: no pointers.
    let r =
        errno::check(
            unsafe { libc::disconnectx(fd, libc::SAE_ASSOCID_ANY, libc::SAE_CONNID_ANY) } as i64,
        );
    if r < 0 {
        return r;
    }
    loop {
        // SAFETY: accept without an address; it no longer waits.
        let queued = unsafe { libc::accept(fd, std::ptr::null_mut(), std::ptr::null_mut()) };
        if queued < 0 {
            if errno::last() == errno::EINTR {
                continue;
            }
            break;
        }
        let reset = libc::linger {
            l_onoff: 1,
            l_linger: 0,
        };
        // SAFETY: a socket of this call's own.
        unsafe {
            libc::setsockopt(
                queued,
                libc::SOL_SOCKET,
                libc::SO_LINGER,
                (&raw const reset).cast(),
                size_of::<libc::linger>() as u32,
            );
            libc::close(queued);
        }
    }
    s.listening.store(false, Ordering::Relaxed);
    closed(s);
    0
}

/// `s` is in `TCP_CLOSE` with no shutdown again, as `tcp_disconnect` leaves
/// it.
pub(super) fn closed(s: &Sock) {
    s.unconnected.store(true, Ordering::Relaxed);
    let _ = s
        .shutdown
        .try_update(Ordering::Relaxed, Ordering::Relaxed, |word| {
            Some((word & !3).wrapping_add(4))
        });
}
