//! What Linux keeps in a socket's `struct sock` and Darwin has no place for,
//! shared by every process that holds the socket. Its slot is the one of the
//! socket's inode record (`socket_inode`) and is empty in a new record.
use crate::kernfs::{InodeLock, InodeState, ProcessLock};
use std::{
    cell::UnsafeCell,
    io,
    ops::Deref,
    path::Path,
    sync::atomic::{
        AtomicBool, AtomicI32, AtomicU8, AtomicU32,
        Ordering::{Acquire, Relaxed, Release},
    },
};

/// All zeroes in a new socket's slot.
#[derive(Default)]
#[repr(C)]
pub struct SocketState {
    /// Whether a holder of the socket has filled the slot: guest-init, which
    /// only allocates inode records, does not.
    filled: AtomicBool,
    /// Whether the last sweep of the records found no holder.
    pub(crate) suspect: AtomicBool,
    /// SO_PASSCRED: attach SCM_CREDENTIALS to received messages.
    pub passcred: AtomicBool,
    /// The receive timestamps asked for (SO_TIMESTAMP and SO_TIMESTAMPNS,
    /// old or new): `STAMP_*`.
    pub stamp: AtomicU8,
    /// Listening (`TCP_LISTEN`): what SO_ACCEPTCONN reports, which Darwin
    /// does not answer for AF_UNIX.
    pub listening: AtomicBool,
    /// A TCP, AF_UNIX stream or AF_UNIX seqpacket socket that may still
    /// be unconnected: `TCP_CLOSE` with no shutdown, which `tcp_poll`,
    /// `unix_poll` and `unix_dgram_poll` report as EPOLLOUT | EPOLLHUP and
    /// Darwin as nothing. Cleared once its host socket is in another
    /// state, which it never returns to: a closed connection stays shut.
    pub unconnected: AtomicBool,
    /// The shutdowns Darwin's socket does not have: of a socket where its
    /// `shutdown` fails with ENOTCONN and Linux's records it, and
    /// `SEND_SHUTDOWN` of one whose AF_UNIX peer is shut for receiving
    /// (`unix_shutdown`). Linux's `sk_shutdown` in the low two bits, above
    /// them a count of the changes, each of which wakes its waiters.
    pub shutdown: AtomicU32,
    /// An error, a Linux errno, for the next receive, send, SO_ERROR or
    /// poll to report (`sk_err`): of a recvmmsg that had received messages
    /// already (`do_recvmmsg`), or ECONNRESET of an AF_UNIX datagram socket
    /// whose peer disconnected (`unix_dgram_disconnected`).
    pub kept_error: AtomicI32,
    /// An AF_UNIX datagram socket whose connected peer closed, which
    /// Darwin reports as an ECONNRESET socket error and Linux as no error
    /// at all: the next send without an address fails with ECONNREFUSED
    /// and disconnects it (`unix_dgram_sendmsg`).
    pub peer_gone: AtomicBool,
    /// An AF_UNIX stream or seqpacket socket's host send buffer size, 0
    /// once its peer's reset was reported or for any other socket.
    /// Darwin takes the bytes its peer has not read off the size, and
    /// leaves them off when the peer closes.
    pub send_space: AtomicU32,
    /// SO_MARK.
    pub mark: AtomicU32,
    /// IP_MULTICAST_ALL cleared (Linux sets it on a new socket).
    pub multicast_own: AtomicBool,
    /// TCP_USER_TIMEOUT in milliseconds, as set.
    pub user_timeout: AtomicU32,
    /// TCP_MAXSEG as set (`user_mss`; 0: none).
    pub user_mss: AtomicU32,
    /// Connected to port 0.
    pub port_zero: AtomicBool,
    /// Connected to the virtual DHCP server.
    pub router: AtomicBool,
    /// A UDP receive queue on the virtual link, rather than the host network.
    pub link_udp: AtomicBool,
    /// SO_REUSEPORT as requested (host SO_REUSEADDR also enables it).
    pub reuseport: AtomicBool,
    /// An IPv4 ping socket.
    pub icmp4: AtomicBool,
    /// Linux's `SS_CONNECTING`: a connect started (EINPROGRESS, or a
    /// blocking one interrupted) whose result no connect has reported yet.
    pub connecting: AtomicBool,
    /// Linux sockaddr of the local and peer names, when known.
    pub local: Value<128>,
    pub peer: Value<128>,
    /// SO_BINDTODEVICE.
    pub device: Value<16>,
    /// The file an AF_UNIX socket is bound to, whatever its name since.
    pub file: Value<16>,
}

/// The first `N` bytes of a value, or none. A writer fills the inactive copy and then
/// publishes its length and index in one store, so one that dies leaves the
/// old value.
#[repr(C)]
pub struct Value<const N: usize> {
    lock: ProcessLock,
    /// 0: none; else the length plus one, above the copy's index.
    active: AtomicU32,
    copies: UnsafeCell<[[u8; N]; 2]>,
}
// SAFETY: the copies are only accessed under the lock.
unsafe impl<const N: usize> Sync for Value<N> {}

impl<const N: usize> Default for Value<N> {
    fn default() -> Self {
        Self {
            lock: ProcessLock::default(),
            active: AtomicU32::new(0),
            copies: UnsafeCell::new([[0; N]; 2]),
        }
    }
}

impl<const N: usize> Value<N> {
    fn lock(&self) -> InodeLock<'_> {
        self.lock.lock().expect("lock of a socket's state")
    }

    pub fn get(&self) -> Option<Vec<u8>> {
        let _lock = self.lock();
        let active = self.active.load(Acquire);
        // SAFETY: as for the type; `set` published a length of at most N.
        (active != 0).then(|| unsafe {
            (&(*self.copies.get())[(active & 1) as usize])[..(active >> 1) as usize - 1].to_vec()
        })
    }

    pub fn set(&self, value: Option<&[u8]>) {
        let _lock = self.lock();
        let Some(value) = value else {
            return self.active.store(0, Release);
        };
        let value = &value[..value.len().min(N)];
        let next = self.active.load(Relaxed) & 1 ^ 1;
        // SAFETY: as for the type; no reader uses the inactive copy.
        unsafe { (&mut (*self.copies.get())[next as usize])[..value.len()].copy_from_slice(value) };
        self.active
            .store((value.len() as u32 + 1) << 1 | next, Release);
    }
}

/// A plain field of [`SocketState`].
trait Field {
    fn get(&self) -> u32;
    fn set(&self, value: u32);
}
macro_rules! field {
    ($($atomic:ty, $value:ident => $from:expr;)*) => { $(impl Field for $atomic {
        fn get(&self) -> u32 {
            self.load(Relaxed) as u32
        }
        fn set(&self, $value: u32) {
            self.store($from, Relaxed);
        }
    })* };
}
field! {
    AtomicBool, value => value != 0;
    AtomicU8, value => value as u8;
    AtomicU32, value => value;
    AtomicI32, value => value as i32;
}

const FIELDS: usize = 18;
pub const NAMES: usize = 4;

/// A copy, for a fork child of a socket that has no slot.
pub struct Values {
    pub fields: [u32; FIELDS],
    /// `local`, `peer`, `device` and `file`.
    pub names: [Option<Vec<u8>>; NAMES],
}

impl SocketState {
    fn fields(&self) -> [&dyn Field; FIELDS] {
        [
            &self.passcred,
            &self.stamp,
            &self.listening,
            &self.unconnected,
            &self.shutdown,
            &self.kept_error,
            &self.peer_gone,
            &self.send_space,
            &self.mark,
            &self.multicast_own,
            &self.user_timeout,
            &self.user_mss,
            &self.port_zero,
            &self.router,
            &self.link_udp,
            &self.reuseport,
            &self.icmp4,
            &self.connecting,
        ]
    }

    pub fn values(&self) -> Values {
        Values {
            fields: self.fields().map(|field| field.get()),
            names: [
                self.local.get(),
                self.peer.get(),
                self.device.get(),
                self.file.get(),
            ],
        }
    }

    pub fn set(&self, values: &Values) {
        for (field, value) in self.fields().into_iter().zip(values.fields) {
            field.set(value);
        }
        let [local, peer, device, file] = &values.names;
        self.local.set(local.as_deref());
        self.peer.set(peer.as_deref());
        self.device.set(device.as_deref());
        self.file.set(file.as_deref());
    }
}

/// The state in a socket's slot. The socket's holder keeps the slot taken.
pub struct Slot {
    region: InodeState,
    index: usize,
}

impl Slot {
    /// Slot `index` of the runtime directory `dir`, which a holder of the
    /// socket passed on.
    pub fn at(dir: &Path, index: usize) -> io::Result<Self> {
        Self::of(InodeState::open(dir)?, index)
    }

    pub(crate) fn of(region: InodeState, index: usize) -> io::Result<Self> {
        if index >= region.sockets().len() {
            return Err(io::Error::from_raw_os_error(libc::EINVAL));
        }
        Ok(Self { region, index })
    }

    pub(crate) fn region(&self) -> &InodeState {
        &self.region
    }

    pub fn index(&self) -> usize {
        self.index
    }

    /// For a new socket's slot, under its record's lock.
    pub(crate) fn clear(&self) {
        self.filled.store(false, Relaxed);
        self.suspect.store(false, Relaxed);
        self.set(&SocketState::default().values());
    }

    /// Fills a slot no holder has yet, under its record's lock.
    pub(crate) fn fill(&self, state: &SocketState) {
        if !self.filled.load(Relaxed) {
            self.set(&state.values());
            self.filled.store(true, Relaxed);
        }
    }
}

impl Deref for Slot {
    type Target = SocketState;
    fn deref(&self) -> &SocketState {
        &self.region.sockets()[self.index]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_value_survives_a_writer_that_died() {
        let value = Value::<4>::default();
        assert_eq!(value.get(), None);
        value.set(Some(b""));
        assert_eq!(value.get().as_deref(), Some(&b""[..]));
        value.set(Some(b"abcd"));
        // The copy a dead writer left unpublished.
        let inactive = (value.active.load(Relaxed) & 1 ^ 1) as usize;
        unsafe { (*value.copies.get())[inactive] = *b"????" };
        assert_eq!(value.get().as_deref(), Some(&b"abcd"[..]));
        value.set(Some(b"efgh?"));
        assert_eq!(value.get().as_deref(), Some(&b"efgh"[..]));
        value.set(Some(b"ef"));
        assert_eq!(value.get().as_deref(), Some(&b"ef"[..]));
        value.set(None);
        assert_eq!(value.get(), None);
    }
}
