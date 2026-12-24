//! Signal-driven I/O (O_ASYNC) that this layer delivers: the watcher
//! thread, and the owners Darwin's fown cannot hold.
//!
//! Darwin keeps a host file's O_ASYNC flag and its group owner, shared by
//! every descriptor of the file as Linux's are, and raises SIGIO itself;
//! a process owner it holds only for a socket (its other files take the
//! process's group in its place). It has no F_SETSIG and no thread owner
//! (F_SETOWN_EX F_OWNER_TID), and its SIGIO does not say which descriptor
//! raised it. A host pipe or socket with an owner Darwin cannot hold keeps
//! it here instead, Darwin's is cleared, and while O_ASYNC is set a private
//! kqueue holds EV_CLEAR read and write knotes on a private reference to
//! the file: a wakeup of the file wakes the watcher thread, which signals
//! the owner as the Linux driver's `kill_fasync` would (POLL_IN, POLL_OUT
//! or POLL_HUP, see [`Fasync`]), with the descriptor that set O_ASYNC as
//! `si_fd`. The knotes report the file's own wakeups, where a readiness
//! check on SIGIO would signal every ready descriptor again; wakeups
//! before the watcher reads them are one signal each way, where Linux
//! queues one real-time signal each. A write knote wakes on every freeing
//! of space of at least 512 bytes, and a pipe writer's also on its own
//! writes, where Linux sends a pipe writer POLL_OUT on each read and a
//! socket or tty POLL_OUT only once a write found the buffer full
//! (SOCKWQ_ASYNC_NOSPACE, TTY_DO_WRITE_WAKEUP). Readiness that is already
//! there when the knotes go in raises nothing, as on Linux. The
//! registration lasts until the last guest fd of the file known here
//! closes (Linux removes the fasync entry at the last reference).
//!
//! The owner, signal and (where the file's status flags cannot keep it)
//! O_ASYNC are a record ([`Fown`]) in a private file that a fork child
//! holds too, as Linux's children share the file; each event is signalled
//! by the one holder the record's lock elects, and only while every
//! holder's view says O_ASYNC is set and Darwin does not hold the owner.
//! An exec that runs linux-run again passes the record's file on its
//! command line ([`exec_text`]), and SCM_RIGHTS beside the file ([`record`]).
//!
//! An evdev (its socket is the layer's transport), a pty (its O_ASYNC is
//! the pty keeper's description's) and a host tty (Darwin's F_SETOWN of a
//! tty is TIOCSPGRP, and its O_ASYNC signals the foreground group) are
//! signalled the same way, with their owner always kept here.
//!
//! The descriptors this layer implements whose Linux files have no fasync
//! (eventfd, timerfd, signalfd, epoll, pidfd, ...) and host files without
//! one (a regular file, a memfd) keep their owner here too, never
//! signalled: Darwin's stand-in for them would raise SIGIO.

use std::collections::HashMap;
use std::os::fd::{BorrowedFd, IntoRawFd, OwnedFd};
use std::sync::{Arc, Mutex, Weak};

use super::fdtab;
use super::fown::{F_GETOWN, F_GETOWN_EX, F_GETSIG, F_SETOWN, F_SETOWN_EX, F_SETSIG, Fown};
use crate::errno::{self, Errno};

/// What the watcher thread wakes when its kqueue reports.
pub trait Arrival: Send + Sync {
    fn arrived(&self);
}

/// The watcher thread's kqueue (an EV_CLEAR read knote on each registered
/// kqueue, with its id), and the targets by id.
struct Watcher {
    kq: i32,
    targets: HashMap<u64, Weak<dyn Arrival>>,
    next: u64,
}

static WATCHER: Mutex<Option<Watcher>> = Mutex::new(None);

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn watch(kq: i32) {
    // SAFETY: this host thread takes no signals, so the kernel never picks
    // it for a process-directed one.
    unsafe {
        let mut all: libc::sigset_t = 0;
        libc::sigfillset(&mut all);
        libc::pthread_sigmask(libc::SIG_BLOCK, &all, std::ptr::null_mut());
    }
    // SAFETY: an all-zero kevent is valid.
    let mut evs: [libc::kevent; 16] = unsafe { std::mem::zeroed() };
    loop {
        let mut n = 0;
        let mut error = 0;
        super::fork::native::idle_wait(|| {
            // SAFETY: the watcher holds no locks or strong targets while asleep.
            n = unsafe {
                libc::kevent(
                    kq,
                    std::ptr::null(),
                    0,
                    evs.as_mut_ptr(),
                    evs.len() as i32,
                    std::ptr::null(),
                )
            };
            if n < 0 {
                error = errno::last();
            }
        });
        if n < 0 && error == errno::EINTR {
            continue;
        }
        if n < 0 {
            crate::diag!("O_ASYNC watcher: errno {error}");
            return;
        }
        for e in &evs[..n as usize] {
            let target = lock(&WATCHER)
                .as_ref()
                .and_then(|w| w.targets.get(&(e.udata as u64)))
                .and_then(Weak::upgrade);
            if let Some(target) = target {
                target.arrived();
            }
        }
    }
}

/// Have the watcher thread, started on first use, wake `target` whenever
/// private kqueue `kq` becomes readable; the registration's id.
pub fn register(kq: i32, target: Weak<dyn Arrival>) -> Result<u64, Errno> {
    let mut watcher = lock(&WATCHER);
    if watcher.is_none() {
        let wkq = private_kqueue(None)?;
        std::thread::Builder::new()
            .name("linux-abi-fasync".into())
            .spawn(move || watch(wkq))
            .map_err(|_| errno::ENOMEM)?;
        *watcher = Some(Watcher {
            kq: wkq,
            targets: HashMap::new(),
            next: 0,
        });
    }
    let w = watcher.as_mut().unwrap();
    w.next += 1;
    let k = libc::kevent {
        ident: kq as usize,
        filter: libc::EVFILT_READ,
        flags: libc::EV_ADD | libc::EV_CLEAR,
        fflags: 0,
        data: 0,
        udata: w.next as usize as *mut _,
    };
    // SAFETY: one change, no events.
    if unsafe { libc::kevent(w.kq, &k, 1, std::ptr::null_mut(), 0, std::ptr::null()) } < 0 {
        return Err(errno::last());
    }
    w.targets.insert(w.next, target);
    Ok(w.next)
}

/// Leave the watcher thread; closing the registered kqueue drops its knote.
pub fn unregister(id: u64) {
    if let Some(w) = lock(&WATCHER).as_mut() {
        w.targets.remove(&id);
    }
}

/// The events a host file's private kqueue `kq` (its read and write
/// knotes) holds now.
fn knotes(kq: i32) -> Vec<libc::kevent> {
    // SAFETY: an all-zero kevent is valid.
    let mut evs: [libc::kevent; 2] = unsafe { std::mem::zeroed() };
    let zero = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: output array we own, no wait.
    let n = unsafe { libc::kevent(kq, std::ptr::null(), 0, evs.as_mut_ptr(), 2, &zero) };
    evs[..n.max(0) as usize].to_vec()
}

/// Discard what kqueue `kq` reports.
pub fn drain(kq: i32) {
    // SAFETY: an all-zero kevent is valid.
    let mut evs: [libc::kevent; 16] = unsafe { std::mem::zeroed() };
    let zero = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: output array we own, no wait.
    while unsafe {
        libc::kevent(
            kq,
            std::ptr::null(),
            0,
            evs.as_mut_ptr(),
            evs.len() as i32,
            &zero,
        )
    } == evs.len() as i32
    {}
}

/// A private kqueue, out of the guest's way: a new one, or a reference to
/// the file of descriptor `source`.
pub fn private_kqueue(source: Option<i32>) -> Result<i32, Errno> {
    // SAFETY: a new kqueue, or our own reference to kqueue `source`.
    let kq = unsafe {
        match source {
            Some(fd) => libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, fdtab::hidden_base()),
            None => libc::kqueue(),
        }
    };
    if kq < 0 {
        return Err(errno::last());
    }
    Ok(fdtab::hide(kq))
}

pub fn close_private(fd: i32) {
    fdtab::unhide(fd);
    // SAFETY: our private kqueue.
    unsafe { libc::close(fd) };
}

/// The owner of an open file that is kept here, shared by its dups.
struct File {
    fown: Fown,
    source: Source,
    armed: Mutex<Option<Armed>>,
}

/// Who holds and signals the owner of an open file.
#[derive(Clone, Copy)]
pub struct Source {
    /// The Linux fasync of the file, which the watcher delivers while
    /// Darwin cannot; None for a file without one, whose owner is kept
    /// here and never signalled.
    fasync: Option<Fasync>,
    /// The host file is the Linux file, whose fown Darwin holds when it
    /// can; else Darwin's fown of it is never used.
    darwin: bool,
    flags: Flags,
}

/// Where a file's O_ASYNC is kept, which every holder of the file sees.
#[derive(Clone, Copy, PartialEq)]
enum Flags {
    /// The host file's status flags.
    Host,
    /// The pty keeper's description.
    Pty,
    /// The owner's record ([`Fown::is_async`]): a host tty's, since
    /// Darwin's O_ASYNC of a tty signals its foreground process group.
    Owner,
}

impl Source {
    /// The source of the open file behind host descriptor `fd`, of `kind`.
    pub fn of(fd: i32, kind: Option<&fdtab::Kind>) -> Result<Source, Errno> {
        use fdtab::Kind;
        let (fasync, darwin) = match kind {
            // `evdev_fasync`; its socket is the layer's transport.
            Some(Kind::Evdev(_)) => (Some(Fasync::Evdev), false),
            // `tty_fasync`; Darwin's F_SETOWN of a tty would set its
            // foreground group, and the description's O_ASYNC is the pty
            // keeper's.
            Some(Kind::Pty(_)) => (Some(Fasync::Tty), false),
            None | Some(Kind::Sock(_) | Kind::Regular(_) | Kind::Memory(_))
                if super::fuse_client::get(fd).is_none() =>
            {
                let fasync = Fasync::of(fd)?;
                // A host tty's owner and O_ASYNC stay here: Darwin's
                // F_SETOWN of a tty is TIOCSPGRP (#2945).
                (fasync, fasync != Some(Fasync::Tty))
            }
            _ => (None, false),
        };
        let flags = match (kind, fasync) {
            (Some(Kind::Pty(_)), _) => Flags::Pty,
            (_, Some(Fasync::Tty)) => Flags::Owner,
            _ => Flags::Host,
        };
        Ok(Source {
            fasync,
            darwin,
            flags,
        })
    }

    /// Whether the owner's record keeps O_ASYNC, which the host file's
    /// status flags must not.
    pub fn keeps_async(&self) -> bool {
        self.flags == Flags::Owner
    }

    /// Whether the file has a Linux fasync, which FIOASYNC may change.
    pub fn has_fasync(&self) -> bool {
        self.fasync.is_some()
    }

    /// Darwin's owner of the file for `owner` when Darwin holds it.
    fn darwin_owner(&self, owner: &super::fown::Owner) -> Option<i32> {
        match self.fasync {
            Some(fasync) if self.darwin => owner.host(fasync == Fasync::Socket),
            _ => None,
        }
    }

    fn save(&self, w: &mut super::fork_state::Writer) {
        w.opt(self.fasync.as_ref(), |w, fasync| w.u32(*fasync as u32));
        w.bool(self.darwin);
        w.u32(self.flags as u32);
    }

    fn load(r: &mut super::fork_state::Reader) -> Source {
        let fasync = r.opt(|r| match r.u32() {
            0 => Fasync::Pipe,
            1 => Fasync::Socket,
            2 => Fasync::Tty,
            _ => Fasync::Evdev,
        });
        Source {
            fasync,
            darwin: r.bool(),
            flags: match r.u32() {
                0 => Flags::Host,
                1 => Flags::Pty,
                _ => Flags::Owner,
            },
        }
    }
}

/// The files with a Linux fasync, by what their wakeups signal.
#[derive(Clone, Copy, PartialEq)]
enum Fasync {
    /// `pipe_fasync`: POLL_IN to readers on a write, POLL_OUT to writers
    /// on a read, and the same when the other side's last end closes.
    Pipe,
    /// `sock_fasync`: POLL_IN on data, POLL_OUT on write space, POLL_HUP
    /// when the peer is gone (`sk_wake_async`).
    Socket,
    /// `tty_fasync`: POLL_IN on input, POLL_OUT on write space; a hangup
    /// drops the registration without a signal.
    Tty,
    /// `evdev_fasync`: POLL_IN on events (`evdev_pass_values`), POLL_HUP
    /// when the device goes away (`evdev_hangup`).
    Evdev,
}

impl Fasync {
    /// The fasync of host descriptor `fd`; None for a file without one (a
    /// regular file, most devices).
    fn of(fd: i32) -> Result<Option<Fasync>, Errno> {
        // SAFETY: an all-zero stat is valid; fstat fills it.
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        // SAFETY: plain fstat into a local.
        if unsafe { libc::fstat(fd, &mut st) } < 0 {
            return Err(errno::last());
        }
        Ok(match st.st_mode & libc::S_IFMT {
            libc::S_IFIFO => Some(Fasync::Pipe),
            libc::S_IFSOCK => Some(Fasync::Socket),
            // SAFETY: plain isatty.
            libc::S_IFCHR if unsafe { libc::isatty(fd) } == 1 => Some(Fasync::Tty),
            _ => None,
        })
    }

    /// The reasons (`signal::POLL_*`) that a knote's event signals, in
    /// order, into `out`, for a file that last had `seen` bytes to read.
    fn reasons(self, held: i32, seen: &mut isize, e: &libc::kevent, out: &mut Vec<i32>) {
        use super::signal::{POLL_HUP, POLL_IN, POLL_OUT};
        let eof = e.flags & libc::EV_EOF != 0;
        let read = e.filter == libc::EVFILT_READ;
        // Data that arrived in the same wakeup as the end is POLL_IN first.
        let arrived = read && e.data > *seen;
        if read {
            *seen = e.data;
        }
        match self {
            Fasync::Pipe => out.push(if read { POLL_IN } else { POLL_OUT }),
            _ if !eof => out.push(if read { POLL_IN } else { POLL_OUT }),
            _ if arrived => {
                out.push(POLL_IN);
                if self == Fasync::Evdev || self == Fasync::Socket && hung_up(held) {
                    out.push(POLL_HUP);
                }
            }
            // A peer gone for good is POLL_HUP; one that only shut down
            // its writing is POLL_IN (`unix_shutdown`, `tcp_fin`).
            Fasync::Socket if read => out.push(if hung_up(held) { POLL_HUP } else { POLL_IN }),
            // `evdev_hangup`.
            Fasync::Evdev => out.push(POLL_HUP),
            // A socket's write side ending, and a tty's hangup, signal
            // nothing.
            Fasync::Socket | Fasync::Tty => {}
        }
    }
}

/// Whether socket `fd` can neither receive nor send any more.
fn hung_up(fd: i32) -> bool {
    let mut p = libc::pollfd {
        fd,
        events: libc::POLLOUT,
        revents: 0,
    };
    // SAFETY: one local pollfd, no wait.
    let ready = unsafe { libc::poll(&mut p, 1, 0) };
    ready == 1 && p.revents & libc::POLLHUP != 0
}

/// A host file's O_ASYNC registration with the watcher thread.
struct Armed {
    /// The guest fd that set O_ASYNC (`fa_fd`).
    fd: i32,
    fasync: Fasync,
    /// The bytes to read when the read knote last reported.
    seen: isize,
    /// The private reference to the file that the knote is on.
    held: i32,
    /// The private kqueue holding the knote.
    kq: i32,
    id: u64,
    /// A pty's description, which keeps its O_ASYNC.
    pty: Option<Arc<super::pty_owner::Description>>,
}

impl Arrival for File {
    fn arrived(&self) {
        let (fd, reasons) = match lock(&self.armed).as_mut() {
            Some(armed) => {
                let mut reasons = Vec::new();
                for e in knotes(armed.kq) {
                    armed
                        .fasync
                        .reasons(armed.held, &mut armed.seen, &e, &mut reasons);
                }
                // Another holder of the file (a fork child) may have
                // cleared O_ASYNC or handed the owner to Darwin since; and
                // one holder signals.
                if reasons.is_empty()
                    || !self.is_async(armed)
                    || self.fown.darwin()
                    || !self.fown.won()
                {
                    return;
                }
                (armed.fd, reasons)
            }
            None => return,
        };
        let owner = self.fown.owner();
        for reason in reasons {
            owner.notify(fd, reason);
        }
    }
}

impl File {
    /// O_ASYNC as every holder of the file sees it now.
    fn is_async(&self, armed: &Armed) -> bool {
        match (self.source.flags, &armed.pty) {
            (_, Some(pty)) => super::fs::open_flags_to_host(pty.flags()) & libc::O_ASYNC != 0,
            (Flags::Owner, None) => self.fown.is_async(),
            _ => {
                // SAFETY: plain fcntl on our reference to the file.
                let flags = unsafe { libc::fcntl(armed.held, libc::F_GETFL) };
                flags & libc::O_ASYNC != 0
            }
        }
    }

    fn disarm(&self) {
        if let Some(armed) = lock(&self.armed).take() {
            unregister(armed.id);
            close_private(armed.kq);
            close_private(armed.held);
            self.fown.abstain();
        }
    }
}

/// The files kept here, by guest fd.
static FILES: Mutex<Option<HashMap<i32, Arc<File>>>> = Mutex::new(None);

fn file(fd: i32) -> Option<Arc<File>> {
    lock(&FILES).as_ref()?.get(&fd).cloned()
}

/// fcntl's owner commands (F_SETOWN, F_SETSIG, ...) on guest fd `guest`,
/// whose host descriptor is `fd` and whose file's owner `source` holds;
/// None for other commands.
pub fn fcntl(fd: i32, guest: i32, source: Source, cmd: u64, arg: u64) -> Option<i64> {
    if !matches!(
        cmd,
        F_SETOWN | F_GETOWN | F_SETOWN_EX | F_GETOWN_EX | F_SETSIG | F_GETSIG
    ) {
        return None;
    }
    // A host file without a Linux fasync keeps its owner here, unsignalled.
    let host = source.darwin && source.fasync.is_some();
    let (file, kept) = match file(guest) {
        Some(file) => (file, true),
        None if host
            && (cmd == F_GETOWN
                || cmd == F_SETOWN
                    && (arg as i32 <= 0 || source.fasync == Some(Fasync::Socket))) =>
        {
            return Some(host_fcntl(fd, cmd, arg));
        }
        None => {
            let fown = if host {
                match host_owner(fd) {
                    Ok(owner) => Fown::from_host(owner),
                    Err(error) => return Some(-(error as i64)),
                }
            } else {
                Fown::default()
            };
            let file = Arc::new(File {
                fown,
                source,
                armed: Mutex::new(None),
            });
            (file, false)
        }
    };
    let result = file.fown.fcntl(cmd, arg)?;
    if result != 0 || !matches!(cmd, F_SETOWN | F_SETOWN_EX | F_SETSIG) {
        return Some(result);
    }
    if !kept {
        lock(&FILES)
            .get_or_insert_default()
            .insert(guest, file.clone());
    }
    if source.fasync.is_some()
        && let Err(error) = project(fd, guest, &file)
    {
        return Some(-(error as i64));
    }
    Some(0)
}

/// Darwin's owner of host descriptor `fd`: a pid, or a negated group.
fn host_owner(fd: i32) -> Result<i32, Errno> {
    // SAFETY: plain fcntl; F_GETOWN's -1 can be a group, so errno decides.
    unsafe {
        *libc::__error() = 0;
        let owner = libc::fcntl(fd, libc::F_GETOWN);
        if owner == -1 && *libc::__error() != 0 {
            return Err(errno::last());
        }
        Ok(owner)
    }
}

/// F_SETOWN and F_GETOWN of a host file whose owner Darwin holds.
fn host_fcntl(fd: i32, cmd: u64, arg: u64) -> i64 {
    if cmd == F_GETOWN {
        return match host_owner(fd) {
            Ok(0) => 0,
            Ok(owner) => match super::pidns::guest_pid(owner.abs()) {
                Ok(pid) => (pid * owner.signum()) as i64,
                Err(error) => error,
            },
            Err(error) => -(error as i64),
        };
    }
    let target = match arg as i32 {
        0 => 0,
        i32::MIN => return -(errno::EINVAL as i64),
        pid => match super::pidns::syscall_pid(pid.abs()) {
            Ok(target) => target * pid.signum(),
            Err(error) => return error,
        },
    };
    // SAFETY: plain fcntl.
    errno::check(unsafe { libc::fcntl(fd, libc::F_SETOWN, target) } as i64)
}

/// After the owner changed: Darwin takes an owner it can signal; otherwise
/// Darwin's is cleared and the watcher delivers while O_ASYNC is set.
fn project(fd: i32, guest: i32, file: &Arc<File>) -> Result<(), Errno> {
    let host = file.source.darwin_owner(&file.fown.owner());
    // SAFETY: plain fcntl.
    if file.source.darwin && unsafe { libc::fcntl(fd, libc::F_SETOWN, host.unwrap_or(0)) } < 0 {
        return Err(errno::last());
    }
    // The other holders of the file (a fork child) leave it to Darwin too.
    file.fown.set_darwin(host.is_some())?;
    if host.is_some() {
        file.disarm();
        return Ok(());
    }
    refresh(fd, guest, file)
}

/// The status flags of host descriptor `fd`, as Darwin's F_GETFL gives
/// them: a pty's are its keeper's.
fn status(fd: i32, file: &File) -> Result<i32, Errno> {
    if let Some(fdtab::Kind::Pty(description)) = fdtab::get(fd) {
        return Ok(super::fs::open_flags_to_host(description.flags()));
    }
    // SAFETY: plain fcntl.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 {
        return Err(errno::last());
    }
    if file.source.flags == Flags::Owner && file.fown.is_async() {
        return Ok(flags | libc::O_ASYNC);
    }
    Ok(flags)
}

/// Arm or disarm file `file` (descriptor `fd`, guest fd `guest`) as its
/// O_ASYNC flag now says.
fn refresh(fd: i32, guest: i32, file: &Arc<File>) -> Result<(), Errno> {
    let flags = status(fd, file)?;
    let fasync = match file.source.fasync {
        Some(fasync) if flags & libc::O_ASYNC != 0 => fasync,
        _ => {
            file.disarm();
            return Ok(());
        }
    };
    let mut armed = lock(&file.armed);
    if armed.is_some() {
        return Ok(());
    }
    file.fown.set_signal_fd(guest)?;
    let held = private_kqueue(Some(fd))?;
    let kq = match private_kqueue(None) {
        Ok(kq) => kq,
        Err(error) => {
            close_private(held);
            return Err(error);
        }
    };
    let registered = (|| {
        let mode = flags & libc::O_ACCMODE;
        let filters = [
            (libc::EVFILT_READ, mode != libc::O_WRONLY),
            (
                libc::EVFILT_WRITE,
                mode != libc::O_RDONLY && fasync != Fasync::Evdev,
            ),
        ];
        for (filter, _) in filters.into_iter().filter(|(_, wanted)| *wanted) {
            let k = libc::kevent {
                ident: held as usize,
                filter,
                flags: libc::EV_ADD | libc::EV_CLEAR,
                fflags: 0,
                data: 0,
                udata: std::ptr::null_mut(),
            };
            // SAFETY: one change, no events.
            if unsafe { libc::kevent(kq, &k, 1, std::ptr::null_mut(), 0, std::ptr::null()) } < 0 {
                return Err(errno::last());
            }
        }
        // What is there already raises nothing.
        let seen = knotes(kq)
            .iter()
            .find(|e| e.filter == libc::EVFILT_READ)
            .map_or(0, |e| e.data);
        let target: Weak<File> = Arc::downgrade(file);
        register(kq, target).map(|id| (id, seen))
    })();
    match registered {
        Ok((id, seen)) => {
            *armed = Some(Armed {
                fd: guest,
                fasync,
                seen,
                held,
                kq,
                id,
                pty: match fdtab::get(fd) {
                    Some(fdtab::Kind::Pty(description)) => Some(description),
                    _ => None,
                },
            });
            Ok(())
        }
        Err(error) => {
            close_private(kq);
            close_private(held);
            Err(error)
        }
    }
}

/// F_SETFL's O_ASYNC `on` for guest fd `guest`, of `source`, whose
/// owner's record keeps it ([`Source::keeps_async`]).
pub fn set_kept_async(guest: i32, source: Source, on: bool) -> Result<(), Errno> {
    let file = match file(guest) {
        Some(file) => file,
        None => {
            let file = Arc::new(File {
                fown: Fown::default(),
                source,
                armed: Mutex::new(None),
            });
            lock(&FILES)
                .get_or_insert_default()
                .insert(guest, file.clone());
            file
        }
    };
    file.fown.set_async(on)
}

/// The O_ASYNC that guest fd `guest`'s owner's record keeps.
pub fn kept_async(guest: i32) -> bool {
    file(guest).is_some_and(|file| file.fown.is_async())
}

/// F_SETFL changed host descriptor `fd` (guest fd `guest`): a file kept
/// here follows its O_ASYNC flag.
pub fn status_changed(fd: i32, guest: i32) -> Result<(), Errno> {
    match file(guest) {
        Some(file)
            if file.source.fasync.is_some()
                && file.source.darwin_owner(&file.fown.owner()).is_none() =>
        {
            refresh(fd, guest, &file)
        }
        _ => Ok(()),
    }
}

/// Guest fd `fd` closed: it leaves the table, and its file's O_ASYNC
/// registration ends with the file's last guest fd here.
pub fn on_close(fd: i32) {
    let mut files = lock(&FILES);
    let Some(file) = files.as_mut().and_then(|files| files.remove(&fd)) else {
        return;
    };
    let last = !files
        .iter()
        .flat_map(|files| files.values())
        .any(|other| Arc::ptr_eq(other, &file));
    drop(files);
    if last {
        file.disarm();
    }
}

/// Guest fd `new` now refers to `old`'s open file.
pub fn on_dup(old: i32, new: i32) {
    let mut files = lock(&FILES);
    if let Some(files) = files.as_mut()
        && let Some(file) = files.get(&old).cloned()
    {
        files.insert(new, file);
    }
}

/// Fork: each file's guest fds, owner, kind and O_ASYNC registration's fd
/// (Linux children share the file; here each process has a copy, which
/// signals the owner too).
pub(super) fn fork_save_slots(w: &mut super::fork_state::Writer, slots: &[i32]) {
    let files = lock(&FILES);
    let mut groups: Vec<(Vec<i32>, &Arc<File>)> = Vec::new();
    for (fd, file) in files.iter().flatten() {
        if !slots.contains(fd) {
            continue;
        }
        match groups
            .iter_mut()
            .find(|(_, other)| Arc::ptr_eq(other, file))
        {
            Some((fds, _)) => fds.push(*fd),
            None => groups.push((vec![*fd], file)),
        }
    }
    w.seq(groups.iter(), |w, (fds, file)| {
        w.seq(fds.iter(), |w, fd| w.i32(*fd));
        file.fown.save(w);
        file.source.save(w);
        w.opt(lock(&file.armed).as_ref(), |w, armed| w.i32(armed.fd));
    });
}

/// The registrations [`fork_restore`] read, armed by [`after_fork_child`].
static RESTORED: Mutex<Vec<(i32, i32, Arc<File>)>> = Mutex::new(Vec::new());

pub(super) fn fork_restore(r: &mut super::fork_state::Reader) {
    let groups = r.seq(|r| {
        let fds = r.seq(|r| r.i32());
        let file = Arc::new(File {
            fown: Fown::load(r),
            source: Source::load(r),
            armed: Mutex::new(None),
        });
        (fds, file, r.opt(|r| r.i32()))
    });
    let mut files = lock(&FILES);
    let files = files.get_or_insert_default();
    for (fds, file, armed) in groups {
        if let (Some(si_fd), Some(fd)) = (armed, fds.first()) {
            lock(&RESTORED).push((*fd, si_fd, file.clone()));
        }
        for fd in fds {
            files.insert(fd, file.clone());
        }
    }
}

// Darwin drops kqueues at fork. Forget their numbers before any new
// descriptor can reuse them. Only the pinned ordinary file survived.
pub(super) fn reset_child() {
    let Some(watcher) = lock(&WATCHER).take() else {
        return;
    };
    fdtab::unhide(watcher.kq);
    for (&fd, file) in lock(&FILES).iter().flatten() {
        if let Some(armed) = lock(&file.armed).take() {
            fdtab::unhide(armed.kq);
            close_private(armed.held);
            lock(&RESTORED).push((fd, armed.fd, file.clone()));
        }
    }
    for (_, kind) in fdtab::fds_where(|k| matches!(k, fdtab::Kind::Inotify(_))) {
        if let fdtab::Kind::Inotify(ino) = kind {
            ino.discard_watcher();
        }
    }
}

/// Fork child: arm each registration again on its inherited file.
pub fn after_fork_child() -> Result<(), Errno> {
    for (fd, si_fd, file) in std::mem::take(&mut *lock(&RESTORED)) {
        refresh(fd, si_fd, &file)?;
    }
    Ok(())
}

/// The owner records an exec carries: they lose close-on-exec until the
/// exec happens, and get it back if it fails.
pub(crate) struct ExecRecords(Vec<i32>);

impl Drop for ExecRecords {
    fn drop(&mut self) {
        for fd in &self.0 {
            // SAFETY: plain fcntl on our private file.
            unsafe { libc::fcntl(*fd, libc::F_SETFD, libc::FD_CLOEXEC) };
        }
    }
}

/// Exec: each file kept here with a guest fd that survives the exec, one
/// line each: those fds, the descriptor of its owner's record, and the
/// guest fd that set O_ASYNC, or `-`. The records survive the exec as long
/// as the returned guard lives.
pub(crate) fn exec_text() -> Result<(String, ExecRecords), Errno> {
    let files = lock(&FILES);
    let mut groups: Vec<(Vec<i32>, &Arc<File>)> = Vec::new();
    for (fd, file) in files.iter().flatten() {
        // SAFETY: plain fcntl.
        let flags = unsafe { libc::fcntl(*fd, libc::F_GETFD) };
        if flags < 0 {
            return Err(errno::last());
        }
        if flags & libc::FD_CLOEXEC != 0 {
            continue;
        }
        match groups
            .iter_mut()
            .find(|(_, other)| Arc::ptr_eq(other, file))
        {
            Some((fds, _)) => fds.push(*fd),
            None => groups.push((vec![*fd], file)),
        }
    }
    let mut records = ExecRecords(Vec::new());
    let mut text = String::new();
    for (fds, file) in groups {
        // A record that was never shared has never been set: nothing to
        // carry.
        let Some(record) = file.fown.shared_fd() else {
            continue;
        };
        // SAFETY: plain fcntl on our private file.
        if unsafe { libc::fcntl(record, libc::F_SETFD, 0) } < 0 {
            return Err(errno::last());
        }
        records.0.push(record);
        let fds: Vec<String> = fds.iter().map(i32::to_string).collect();
        let armed = match lock(&file.armed).as_ref() {
            Some(armed) => armed.fd.to_string(),
            None => "-".into(),
        };
        text += &format!("{}\t{record}\t{armed}\n", fds.join(","));
    }
    Ok((text, records))
}

/// After exec: the files [`exec_text`] described, on the owner records
/// they share with the other processes that hold them, armed again.
pub fn exec_restore(text: &str) -> Result<(), Errno> {
    for line in text.lines() {
        let fields: Vec<&str> = line.split('\t').collect();
        let [fds, record, armed] = fields[..] else {
            return Err(errno::EINVAL);
        };
        let fds = fds
            .split(',')
            .map(|fd| fd.parse::<i32>().ok())
            .collect::<Option<Vec<_>>>()
            .ok_or(errno::EINVAL)?;
        let record = record.parse::<i32>().map_err(|_| errno::EINVAL)?;
        let armed = match armed {
            "-" => None,
            fd => Some(fd.parse::<i32>().map_err(|_| errno::EINVAL)?),
        };
        let first = *fds.first().ok_or(errno::EINVAL)?;
        let file = Arc::new(File {
            fown: Fown::adopt(record)?,
            source: Source::of(first, fdtab::get(first).as_ref())?,
            armed: Mutex::new(None),
        });
        let mut table = lock(&FILES);
        for fd in &fds {
            table.get_or_insert_default().insert(*fd, file.clone());
        }
        drop(table);
        if let Some(si_fd) = armed {
            refresh(first, si_fd, &file)?;
        }
    }
    Ok(())
}

/// `SCM_RIGHTS`: a descriptor of the owner's record of guest fd `fd`'s file,
/// for [`receive`]. None: a file not kept here, or whose record was never set.
pub(super) fn record(fd: i32) -> Result<Option<OwnedFd>, Errno> {
    let Some(record) = file(fd).and_then(|file| file.fown.shared_fd()) else {
        return Ok(None);
    };
    // SAFETY: the record's descriptor lives as long as the file, held above.
    let record = unsafe { BorrowedFd::borrow_raw(record) };
    match record.try_clone_to_owned() {
        Ok(record) => Ok(Some(record)),
        Err(error) => Err(errno::from_darwin(
            error.raw_os_error().unwrap_or(libc::EIO),
        )),
    }
}

/// `fd` is a file received with the owner's `record` of its sender.
pub(super) fn receive(fd: i32, record: OwnedFd) -> Result<(), Errno> {
    let fown = Fown::adopt(record.into_raw_fd())?;
    let source = Source::of(fd, fdtab::get(fd).as_ref())?;
    let mut table = lock(&FILES);
    let files = table.get_or_insert_default();
    // The process may have the file already: it signals once.
    if let Some(file) = files.values().find(|file| file.fown.same(&fown)).cloned() {
        files.insert(fd, file);
        return Ok(());
    }
    let file = Arc::new(File {
        fown,
        source,
        armed: Mutex::new(None),
    });
    files.insert(fd, file.clone());
    drop(table);
    if file.source.fasync.is_some() && !file.fown.darwin() {
        refresh(fd, file.fown.signal_fd(), &file)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests;
