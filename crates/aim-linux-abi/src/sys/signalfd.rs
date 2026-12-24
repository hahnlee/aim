//! signalfd: a descriptor that reads the reader's pending signals in its
//! mask as Linux's `signalfd_siginfo` records (signalfd(2), `fs/signalfd.c`).
//!
//! Pending state belongs to the signal owner. The mask is the open file's,
//! so it lives in an anonymous shared memory object every process holding the file
//! shares (fork passes it, exec keeps it): a `signalfd4(fd, …)` update in
//! one is what the others read and poll, as Linux's share the `struct
//! file`. The guest end is a Darwin datagram socket, so it polls like an
//! eventfd: the description keeps one token record in it exactly while a
//! signal in the mask is pending for the process ([`refresh`], called by
//! the signal owner whenever a pending set changes; [`ready`], whenever a
//! poll looks at it, as `signalfd_poll` reads the mask then). That much is
//! readable for every thread. `signalfd_poll` also counts the polling
//! thread's own queue, so a thread waiting in poll, select or epoll on
//! signalfds registers as a [`Polling`] and waits on its own wake token as
//! well, which holds a record while one of them is readable for it; a
//! signal pending on another thread wakes neither. A blocked read reads the
//! mask whenever a signal is sent to the process (`signalfd_notify`). It
//! reports POLLIN only. Each process has its own socket for a
//! description, so a forked child or a relaunched exec image sees only its
//! own signals: [`install`] puts a fresh one under every guest fd that
//! shares the description, keeping its flags.

use std::os::fd::{BorrowedFd, IntoRawFd};
use std::sync::atomic::{AtomicU64, Ordering::SeqCst};
use std::sync::{Arc, Mutex, Weak};

use super::{
    fdtab::{self, Kind},
    sigframe::Siginfo,
    signal,
    thread::{self, Thread},
    user_memory,
};
use crate::errno::{self, EINVAL, Errno};

const NONBLOCK: u64 = 0o4000;
const CLOEXEC: u64 = 0o2000000;
const RECORD: usize = 128;

fn close(fds: &[i32]) {
    for &fd in fds {
        if let Err(error) = fdtab::close_fork_private(fd) {
            crate::diag!("signalfd private end close: errno {error}");
        }
    }
}

/// A hidden datagram pair that holds one record exactly while set: `peer`
/// sends it, `reader` polls and drains it.
pub(super) struct Token {
    peer: i32,
    reader: i32,
    set: Mutex<bool>,
}

impl Token {
    /// A thread's wake token.
    fn new() -> Result<Token, Errno> {
        let (fd, peer) = super::event::pair(0).map_err(|error| (-error) as Errno)?;
        Ok(Token {
            peer,
            reader: fdtab::hide(fd),
            set: Mutex::new(false),
        })
    }

    /// Keep the record iff `ready()`, and say whether it is. The lock
    /// orders the snapshots, so the last change is the one that stays.
    fn update(&self, ready: impl FnOnce() -> bool) -> bool {
        let mut set = self.set.lock().unwrap();
        let ready = ready();
        if ready && !*set {
            *set = super::event::send_record(self.peer, 1);
        } else if !ready && *set {
            super::event::recv_record(self.reader);
            *set = false;
        }
        ready
    }
}

impl Drop for Token {
    fn drop(&mut self) {
        close(&[self.peer, self.reader]);
    }
}

pub struct SignalFd {
    shared: SharedMask,
    /// The token for the process's pending signals; its reader is a
    /// hidden twin of the guest end, installed again after fork or exec.
    token: Token,
}

static DESCRIPTIONS: Mutex<Vec<Weak<SignalFd>>> = Mutex::new(Vec::new());

/// Counts the signals sent and the masks changed, each of which wakes the
/// waiters (`signalfd_notify`, `do_signalfd4`); a dequeue or a delivery
/// does not. An edge-triggered epoll reports a readable signalfd again only
/// after a newer one.
static NOTIFIED: AtomicU64 = AtomicU64::new(1);

struct SharedMask {
    fd: i32,
    address: usize,
}

impl SharedMask {
    fn word(&self) -> &AtomicU64 {
        // SAFETY: the mapping remains live for the duration of this borrow.
        unsafe { &*(self.address as *const AtomicU64) }
    }

    fn new(mask: u64) -> Result<Self, Errno> {
        let fd = super::shared_object::create(size_of::<AtomicU64>())?;
        let shared = Self::map(fdtab::hide(fd.into_raw_fd()))?;
        shared.word().store(mask, SeqCst);
        Ok(shared)
    }

    // Takes ownership of the hidden descriptor, including on failure.
    fn map(fd: i32) -> Result<Self, Errno> {
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                size_of::<AtomicU64>(),
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd,
                0,
            )
        };
        if ptr == libc::MAP_FAILED {
            let error = errno::last();
            close(&[fd]);
            return Err(error);
        }
        // SAFETY: page aligned, initially zero, accessed only atomically.
        Ok(Self {
            fd,
            address: ptr as usize,
        })
    }
}

impl Drop for SharedMask {
    fn drop(&mut self) {
        // SAFETY: the last description releases its own mapping.
        unsafe { libc::munmap(self.address as *mut _, size_of::<AtomicU64>()) };
        close(&[self.fd]);
    }
}

impl SignalFd {
    fn open(shared: SharedMask, flags: u64) -> Result<(i32, Arc<SignalFd>), Errno> {
        let (fd, peer) = super::event::pair(flags).map_err(|error| (-error) as Errno)?;
        // SAFETY: duplicating the socket just created.
        let reader = unsafe { libc::dup(fd) };
        if reader < 0 {
            let error = errno::last();
            // SAFETY: closing the unpublished socket.
            unsafe { libc::close(fd) };
            close(&[peer]);
            return Err(error);
        }
        let description = Arc::new(SignalFd {
            shared,
            token: Token {
                peer,
                reader: fdtab::hide(reader),
                set: Mutex::new(false),
            },
        });
        let mut all = DESCRIPTIONS.lock().unwrap();
        all.retain(|weak| weak.strong_count() > 0);
        all.push(Arc::downgrade(&description));
        drop(all);
        description.sync();
        Ok((fd, description))
    }

    /// Its line of `fdinfo` (`signalfd_show_fdinfo`).
    pub(super) fn fdinfo(&self) -> String {
        format!("sigmask:\t{:016x}\n", self.mask())
    }

    fn mask(&self) -> u64 {
        self.shared.word().load(SeqCst)
    }

    fn sync(&self) {
        self.token
            .update(|| self.mask() & signal::process_pending() != 0);
    }

    /// Whether a poll in `thread` finds it readable (`signalfd_poll`).
    fn readable(&self, thread: Option<&Thread>) -> bool {
        self.mask() & signal::pending_for(thread) != 0
    }
}

/// A thread waiting on signalfds, each readable for it only once
/// [`NOTIFIED`] is past the count given with it. It holds the thread's
/// record, and with it the wake token.
struct Poller {
    thread: Arc<Thread>,
    watched: Vec<(Arc<SignalFd>, u64)>,
}

/// The registered pollers. [`refresh`] syncs them under the lock, so one
/// whose [`Polling`] has ended, which a newer wait of its thread may have
/// replaced, never writes the token again.
static POLLERS: Mutex<Vec<Arc<Poller>>> = Mutex::new(Vec::new());

impl Poller {
    fn wake(&self) -> &Token {
        self.thread
            .sig
            .signalfd_wake
            .get()
            .expect("a poller's wake token")
    }

    fn sync(&self) {
        self.wake().update(|| {
            let notified = NOTIFIED.load(SeqCst);
            self.watched.iter().any(|(description, after)| {
                notified > *after && description.readable(Some(&self.thread))
            })
        });
    }
}

/// The calling thread waits on signalfds while this lives: its wake token,
/// polled beside them, holds a record while one is readable for it.
pub(super) struct Polling(Arc<Poller>);

impl Polling {
    /// Register the calling thread for `watched`, descriptions each with
    /// the [`notified`] count it is readable only after (0 for always).
    /// None on a thread with no guest context, which has no queue of its
    /// own.
    pub(super) fn begin(watched: Vec<(Arc<SignalFd>, u64)>) -> Result<Option<Polling>, Errno> {
        let Some(thread) = thread::current().and_then(|thread| thread::find(thread.tid)) else {
            return Ok(None);
        };
        if thread.sig.signalfd_wake.get().is_none() {
            let token = Token::new()?;
            thread.sig.signalfd_wake.get_or_init(|| token);
        }
        let poller = Arc::new(Poller { thread, watched });
        POLLERS.lock().unwrap().push(Arc::clone(&poller));
        Ok(Some(Polling(poller)))
    }

    /// The host fd to poll for readiness.
    pub(super) fn fd(&self) -> i32 {
        self.0.wake().reader
    }

    /// Bring the wake token up to date before each wait, for a mask
    /// another process changed.
    pub(super) fn sync(&self) {
        self.0.sync();
    }
}

impl Drop for Polling {
    fn drop(&mut self) {
        POLLERS
            .lock()
            .unwrap()
            .retain(|poller| !Arc::ptr_eq(poller, &self.0));
    }
}

/// The signal owner: a signal was sent to the process or one of its
/// threads, or a signalfd's mask changed here, which wakes the waiters
/// (`signalfd_notify`, `do_signalfd4`).
pub(super) fn notify() {
    NOTIFIED.fetch_add(1, SeqCst);
    refresh();
}

/// The signal owner: a pending set changed.
pub(super) fn refresh() {
    let all: Vec<_> = {
        let all = DESCRIPTIONS.lock().unwrap();
        all.iter().filter_map(Weak::upgrade).collect()
    };
    for description in all {
        description.sync();
    }
    for poller in POLLERS.lock().unwrap().iter() {
        poller.sync();
    }
}

/// The current count of [`notify`]s.
pub(super) fn notified() -> u64 {
    NOTIFIED.load(SeqCst)
}

/// A poll in the calling thread looks at `description`: whether it is
/// readable now, with its token brought up to date for a mask another
/// process changed.
pub(super) fn ready(description: &SignalFd) -> bool {
    description.sync();
    description.readable(thread::current())
}

pub fn signalfd4(a: [u64; 6]) -> i64 {
    if a[2] != 8 {
        return -(EINVAL as i64);
    }
    // SAFETY: guest sigset.
    let mask = user_read!(a[1], u64) & !signal::UNBLOCKABLE;
    // The syscall's flags argument is a Linux int.
    let flags = a[3] as u32 as u64;
    if flags & !(NONBLOCK | CLOEXEC) != 0 {
        return -(EINVAL as i64);
    }
    let fd = a[0] as i32;
    if fd != -1 {
        let pin = match fdtab::pin_guest(fd) {
            Ok(pin) => pin,
            Err(error) => return -(error as i64),
        };
        let Some(Kind::Signal(description)) = pin.kind() else {
            return -(EINVAL as i64);
        };
        description.shared.word().store(mask, SeqCst);
        signal::wake_readers();
        return fd as i64;
    }
    let opened = SharedMask::new(mask).and_then(|shared| SignalFd::open(shared, flags));
    let (fd, description) = match opened {
        Ok(open) => open,
        Err(error) => return -(error as i64),
    };
    fdtab::insert(fd, Kind::Signal(description));
    if let Err(error) = fdtab::publish_guest(fd) {
        fdtab::on_close(fd);
        // SAFETY: closing the unpublished socket.
        unsafe { libc::close(fd) };
        return -(error as i64);
    }
    fd as i64
}

/// Read whole records: the first may block, as `signalfd_dequeue`; the
/// rest take only what is already pending. A record that cannot be copied
/// out ends the read with the ones before it, or EFAULT, as
/// `signalfd_read_iter` (the signal it held is gone).
pub fn read(fd: i32, description: &SignalFd, iov: &[libc::iovec]) -> i64 {
    let len: usize = iov.iter().map(|v| v.iov_len).sum();
    if len < RECORD {
        return -(EINVAL as i64);
    }
    let mut done = 0;
    while done + RECORD <= len {
        let nonblock = done != 0 || fdtab::nonblocking(fd);
        let info = match signal::read_signal(|| description.mask(), nonblock) {
            Ok(info) => info,
            Err(_) if done != 0 => break,
            Err(error) => return error,
        };
        if let Err(error) = place(iov, done, &record(&info)) {
            return if done != 0 {
                done as i64
            } else {
                -(error as i64)
            };
        }
        done += RECORD;
    }
    done as i64
}

/// Copy `bytes` into the vectors from byte `offset` on.
fn place(iov: &[libc::iovec], mut offset: usize, mut bytes: &[u8]) -> Result<(), Errno> {
    for vector in iov {
        if offset >= vector.iov_len {
            offset -= vector.iov_len;
            continue;
        }
        let count = (vector.iov_len - offset).min(bytes.len());
        user_memory::write_exact(vector.iov_base as u64 + offset as u64, &bytes[..count])?;
        bytes = &bytes[count..];
        offset = 0;
        if bytes.is_empty() {
            break;
        }
    }
    Ok(())
}

/// Fork and host exec: the mask's shared object, which a fork child or the new
/// image receives under the same number.
pub(super) fn shared(description: &SignalFd) -> BorrowedFd<'_> {
    // SAFETY: the description's own open fd.
    unsafe { BorrowedFd::borrow_raw(description.shared.fd) }
}

/// A new description of this process for the mask object received as
/// `shared`, which the caller closes once restored.
pub(super) fn load(shared: i32) -> Result<Arc<SignalFd>, Errno> {
    // SAFETY: duplicating the received fd.
    let copy = unsafe { libc::fcntl(shared, libc::F_DUPFD_CLOEXEC, 0) };
    if copy < 0 {
        return Err(errno::last());
    }
    let (fd, description) = SignalFd::open(SharedMask::map(fdtab::hide(copy))?, 0)?;
    // SAFETY: the unpublished socket; `reader` keeps it open.
    unsafe { libc::close(fd) };
    Ok(description)
}

/// Put this process's socket of `description` under guest `fd`, keeping
/// the fd's FD_CLOEXEC and the file's O_NONBLOCK.
pub(super) fn install(fd: i32, description: &SignalFd) -> Result<(), Errno> {
    // SAFETY: fcntl and dup2 on the inherited guest fd and our hidden end.
    unsafe {
        let (fd_flags, fl) = (
            libc::fcntl(fd, libc::F_GETFD),
            libc::fcntl(fd, libc::F_GETFL),
        );
        if fd_flags < 0
            || fl < 0
            || libc::dup2(description.token.reader, fd) < 0
            || libc::fcntl(fd, libc::F_SETFD, fd_flags) < 0
            || libc::fcntl(fd, libc::F_SETFL, fl & libc::O_NONBLOCK) < 0
        {
            return Err(errno::last());
        }
    }
    Ok(())
}

// signalfd_copyinfo over siginfo_layout: each layout copies its fields;
// every other byte, padding included, is zero.
fn record(info: &Siginfo) -> [u8; RECORD] {
    let mut out = [0; RECORD];
    let mut put =
        |offset: usize, bytes: &[u8]| out[offset..offset + bytes.len()].copy_from_slice(bytes);
    let f = info.fields;
    put(0, &info.signo.to_le_bytes());
    put(4, &info.errno.to_le_bytes());
    put(8, &info.code.to_le_bytes());
    // _kill / _rt / _sigchld: pid, uid.
    let sender = |put: &mut dyn FnMut(usize, &[u8])| {
        put(12, &(f[0] as u32).to_le_bytes());
        put(16, &((f[0] >> 32) as u32).to_le_bytes());
    };
    // sigval: ssi_int and ssi_ptr.
    let value = |put: &mut dyn FnMut(usize, &[u8])| {
        put(44, &(f[1] as u32).to_le_bytes());
        put(48, &f[1].to_le_bytes());
    };
    let (sig, code) = (info.signo, info.code);
    // NSIGILL, NSIGFPE, NSIGSEGV, NSIGBUS, NSIGTRAP, NSIGCHLD, NSIGSYS.
    let limit = match sig {
        4 => 11,
        8 => 15,
        11 => 10,
        7 => 5,
        5 => 6,
        17 => 6,
        31 => 2,
        _ => 0,
    };
    match code {
        1..0x80 if code <= limit && sig == 17 => {
            sender(&mut put);
            put(40, &(f[1] as u32).to_le_bytes());
            put(56, &f[2].to_le_bytes());
            put(64, &f[3].to_le_bytes());
        }
        1..0x80 if code <= limit && sig == 31 => {
            put(88, &f[0].to_le_bytes());
            put(84, &(f[1] as u32).to_le_bytes());
            put(96, &((f[1] >> 32) as u32).to_le_bytes());
        }
        1..0x80 if code <= limit => {
            put(72, &f[0].to_le_bytes());
            // BUS_MCEERR_AR, BUS_MCEERR_AO: si_addr_lsb.
            if sig == 7 && matches!(code, 4 | 5) {
                put(80, &(f[1] as u16).to_le_bytes());
            }
        }
        // NSIGPOLL, or SI_SIGIO: band, fd.
        1..=6 | -5 => {
            put(28, &(f[0] as u32).to_le_bytes());
            put(20, &(f[1] as u32).to_le_bytes());
        }
        // SI_TIMER: tid, overrun, sigval.
        -2 => {
            put(24, &(f[0] as u32).to_le_bytes());
            put(32, &((f[0] >> 32) as u32).to_le_bytes());
            value(&mut put);
        }
        ..=-1 => {
            sender(&mut put);
            value(&mut put);
        }
        _ => sender(&mut put),
    }
    out
}

#[cfg(test)]
mod tests;
