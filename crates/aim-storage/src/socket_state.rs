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
        AtomicBool, AtomicI32, AtomicU8, AtomicU32, AtomicU64,
        Ordering::{Acquire, Relaxed, Release, SeqCst},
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
    holders: Holders,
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
    /// A TCP socket whose failed connection a connect reported, which leaves
    /// it in `TCP_CLOSE` with no shutdown (`tcp_disconnect`): Darwin's stays
    /// shut both ways, for good.
    pub connect_failed: AtomicBool,
    /// Of an `accept` with a timeout, from its look for a connection until it
    /// took it: Darwin's waits without one if another was faster.
    pub accepting: ProcessLock,
    /// Linux sockaddr of the local and peer names, when known.
    pub local: Value<128>,
    pub peer: Value<128>,
    /// SO_BINDTODEVICE.
    pub device: Value<16>,
    /// The file an AF_UNIX socket is bound to, whatever its name since.
    pub file: Value<16>,
}

/// The processes that hold a socket, which each notes itself: Darwin tells
/// of another process's sockets only through its descriptors, and a socket
/// whose descriptor is closed meanwhile never blocks again (`soo_drain`).
#[derive(Default)]
#[repr(C)]
struct Holders {
    /// Tells the slot's socket from those that had it before.
    tag: AtomicU32,
    /// Whether there were too many to note.
    more: AtomicBool,
    /// A process's id above the tag, for each time it took the slot, or 0.
    /// One that died stays until its place is needed.
    noted: [AtomicU64; 8],
}

fn process(noted: u64) -> i32 {
    (noted >> 32) as i32
}

fn lives(noted: u64) -> bool {
    // SAFETY: signal 0 only asks for the process.
    noted != 0
        && (unsafe { libc::kill(process(noted), 0) } == 0
            || io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH))
}

impl Holders {
    fn clear(&self, tag: u32) {
        for noted in &self.noted {
            noted.store(0, SeqCst);
        }
        self.more.store(false, SeqCst);
        self.tag.store(tag, SeqCst);
    }

    /// Notes this process: what to [`forget`](Self::forget).
    fn note(&self) -> u64 {
        let own = u64::from(std::process::id()) << 32 | u64::from(self.tag.load(SeqCst));
        let noted = self.noted.iter().any(|place| {
            let old = place.load(SeqCst);
            !lives(old) && place.compare_exchange(old, own, SeqCst, SeqCst).is_ok()
        });
        if !noted {
            self.more.store(true, SeqCst);
        }
        own
    }

    fn has(&self, own: u64) -> bool {
        self.noted.iter().any(|place| place.load(SeqCst) == own)
    }

    fn forget(&self, own: u64) {
        let _ = self
            .noted
            .iter()
            .any(|place| place.compare_exchange(own, 0, SeqCst, SeqCst).is_ok());
    }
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

const FIELDS: usize = 19;
pub const NAMES: usize = 4;

/// A copy, for a fork child of a socket that has no slot.
pub struct Values {
    pub fields: [u32; FIELDS],
    /// `local`, `peer`, `device` and `file`.
    pub names: [Option<Vec<u8>>; NAMES],
}

impl SocketState {
    /// The processes that hold the socket, and some that did; None if they
    /// are too many to tell.
    pub fn holders(&self) -> Option<Vec<i32>> {
        let mut holders: Vec<i32> = self
            .holders
            .noted
            .iter()
            .map(|place| place.load(SeqCst))
            .filter(|&noted| lives(noted))
            .map(process)
            .collect();
        holders.sort_unstable();
        holders.dedup();
        (!self.holders.more.load(SeqCst)).then_some(holders)
    }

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
            &self.connect_failed,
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
    /// This process as [`Holders`] notes it, 0 for a socket of others.
    noted: AtomicU64,
}

impl Slot {
    /// Slot `index` of the runtime directory `dir`, which a holder of the
    /// socket passed on.
    pub fn at(dir: &Path, index: usize) -> io::Result<Self> {
        let slot = Self::of(InodeState::open(dir)?, index)?;
        slot.inherit();
        Ok(slot)
    }

    /// Notes that this process holds the socket.
    pub(crate) fn hold(self) -> Self {
        self.noted.store(self.holders.note(), Relaxed);
        self
    }

    /// Notes that this process holds the socket, as a fork's child does or
    /// what it executes, for which it may be noted already.
    pub fn inherit(&self) {
        let own = u64::from(std::process::id()) << 32 | u64::from(self.holders.tag.load(SeqCst));
        if !self.holders.has(own) {
            self.holders.note();
        }
        self.noted.store(own, Relaxed);
    }

    pub(crate) fn of(region: InodeState, index: usize) -> io::Result<Self> {
        if index >= region.sockets().len() {
            return Err(io::Error::from_raw_os_error(libc::EINVAL));
        }
        Ok(Self {
            region,
            index,
            noted: AtomicU64::new(0),
        })
    }

    pub(crate) fn region(&self) -> &InodeState {
        &self.region
    }

    pub fn index(&self) -> usize {
        self.index
    }

    /// For a new socket's slot, under its record's lock. `tag` is the
    /// record's.
    pub(crate) fn clear(&self, tag: u32) {
        self.holders.clear(tag);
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

impl Drop for Slot {
    fn drop(&mut self) {
        let noted = *self.noted.get_mut();
        // Not what a fork's child inherited of its parent's.
        if noted != 0 && process(noted) == std::process::id() as i32 {
            self.holders.forget(noted);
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
    fn the_holders_of_a_socket_are_those_that_live_and_kept_it() {
        let own = std::process::id() as i32;
        let state = SocketState::default();
        state.holders.clear(7);
        let first = state.holders.note();
        let second = state.holders.note();
        assert_eq!(state.holders(), Some(vec![own]));
        state.holders.forget(first);
        assert_eq!(state.holders(), Some(vec![own]));
        state.holders.forget(second);
        assert_eq!(state.holders(), Some(vec![]));
        // The dead make room.
        let mut dead = std::process::Command::new("/usr/bin/true").spawn().unwrap();
        dead.wait().unwrap();
        for noted in &state.holders.noted {
            noted.store(u64::from(dead.id()) << 32 | 7, Relaxed);
        }
        assert_eq!(state.holders(), Some(vec![]));
        for _ in &state.holders.noted {
            state.holders.note();
        }
        assert_eq!(state.holders(), Some(vec![own]));
        state.holders.note();
        assert_eq!(state.holders(), None);
        // A later socket's slot is not the earlier one's to leave.
        state.holders.clear(8);
        state.holders.note();
        state.holders.forget(first);
        assert_eq!(state.holders(), Some(vec![own]));
    }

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
