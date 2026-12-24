//! Signals to another process that Darwin cannot carry
//! (`signal::signal_process`): a request to its agent, on a connection of
//! its own.
//!
//! Darwin stops the agent with its process, and Linux queues a signal for a
//! stopped process at once. Such a signal is posted: appended to
//! `<pid>.signals` in the `by-pid` directory, which the process takes when
//! the ring that follows reaches it, on SIGCONT, and before any later
//! request. A post has no reply, so a queue that turns out to be full
//! (RLIMIT_SIGPENDING) is not the EAGAIN Linux returns.

use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::sync::{Condvar, Mutex};

use aim_storage::{private_fd::PrivateFile, process_namespace::ProcessIdentity};

use super::agent;
use crate::errno::ESRCH;
use crate::sys::fork_state::{Reader, Writer};
use crate::sys::sigframe::Siginfo;
use crate::sys::{pidns, procrec, thread};

const SIGKILL: i32 = 9;
const SIGCONT: i32 = 18;
const SIGSTOP: i32 = 19;
const SIGTTOU: i32 = 22;
/// How often a sender without a reply looks whether the target stopped.
const REPLY_POLL: i32 = 20;

/// Signals taken and not yet answered ([`answered`]).
static TAKEN: Answers = Answers::new();

fn write_signal(w: &mut Writer, tid: i32, info: &Siginfo) {
    w.i32(tid);
    w.i32(info.signo);
    w.i32(info.code);
    for &f in &info.fields {
        w.u64(f);
    }
}

fn read_signal(r: &mut Reader) -> (i32, Siginfo) {
    let tid = r.i32();
    let mut info = Siginfo::new(r.i32(), r.i32());
    for f in &mut info.fields {
        *f = r.u64();
    }
    (tid, info)
}

// ---- the sender ---------------------------------------------------------------

/// Queue `info` for thread `tid` (0: the process) of another process `pid`,
/// whose permission the caller checked.
pub(in crate::sys) fn remote_signal(pid: i32, tid: i32, info: &Siginfo) -> i64 {
    // A process that is ending, or ended and is not reaped, keeps its pid,
    // and a signal to it succeeds (Linux's kill of a zombie): its agent is
    // gone, or went before it replied. Its other threads are released at
    // exit (`release_task`), so one sent to them fails.
    let zombie = |e: i64| e == -(ESRCH as i64) && (tid == 0 || tid == pid) && pidns::ending(pid);
    let result = if pidns::stopped(pid) {
        to_stopped(pid, tid, info)
    } else {
        match ask(pid, tid, info) {
            Err(e) if e == -(ESRCH as i64) && pidns::stopped(pid) => to_stopped(pid, tid, info),
            Ok(r) | Err(r) => r,
        }
    };
    if zombie(result) { 0 } else { result }
}

/// Have the agent of `pid` queue the signal, and raise the SIGKILL or
/// SIGSTOP that it cannot raise and still reply: pending before this
/// returns, as Linux has it.
fn ask(pid: i32, tid: i32, info: &Siginfo) -> Result<i64, i64> {
    let fd = agent::connect(pid)?;
    let req = super::request(agent::SIGNAL, |w| write_signal(w, tid, info));
    let sent = agent::send(fd, &req);
    // Stopped before it replied: it has the request, and takes it on
    // SIGCONT. Only what SIGCONT would undo or not wait for is left to do.
    let stopped = sent && !replied(fd, pid);
    let reply = (sent && !stopped).then(|| agent::recv(fd)).flatten();
    agent::close(fd);
    if stopped {
        return Ok(match info.signo {
            SIGKILL | SIGCONT => raise(pid, info.signo),
            _ => 0,
        });
    }
    let reply = reply.ok_or(-(ESRCH as i64))?;
    let mut r = Reader::new(&reply);
    match (r.i64(), r.i32()) {
        (result, 0) => Ok(result),
        (_, signo) => Ok(raise(pid, signo)),
    }
}

/// Wait for the reply on `fd`; false once `pid` is stopped without one.
fn replied(fd: i32, pid: i32) -> bool {
    let mut poll = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: one local entry.
    while unsafe { libc::poll(&mut poll, 1, REPLY_POLL) } <= 0 {
        if pidns::stopped(pid) {
            return false;
        }
    }
    true
}

/// Signal a stopped process: SIGKILL ends it and SIGCONT resumes it, which
/// also discards the stop signals sent meanwhile (`prepare_signal`). The
/// others wait for its SIGCONT.
fn to_stopped(pid: i32, tid: i32, info: &Siginfo) -> i64 {
    match info.signo {
        // The namespace's init drops it ([`crate::sys::signal::from_peer`]).
        SIGKILL if pidns::is_private_init(pid) => 0,
        SIGKILL | SIGCONT => raise(pid, info.signo),
        SIGSTOP..=SIGTTOU => 0,
        _ => match post(pid, tid, info) {
            Ok(()) => 0,
            Err(e) => -(crate::errno::from_darwin(e.raw_os_error().unwrap_or(libc::EIO)) as i64),
        },
    }
}

/// Raise `signo` on process `pid` through Darwin. A process that began to
/// exit takes no stop (`prepare_signal` with SIGNAL_GROUP_EXIT): it would
/// stay half exited until a SIGCONT, which may no longer reach it.
pub(in crate::sys) fn raise(pid: i32, signo: i32) -> i64 {
    // SAFETY: plain kill of a process of the namespace.
    let kill = |sig| crate::errno::check(unsafe { libc::kill(pid, sig) } as i64);
    let result = kill(crate::sys::signal::to_host(signo));
    if signo == SIGSTOP && result == 0 && procrec::exiting(pid) {
        return kill(libc::SIGCONT);
    }
    result
}

// ---- posted signals -----------------------------------------------------------

/// The signals posted to process `pid`, removed with its record.
pub(in crate::sys) fn posted_path(pid: i32) -> Option<std::path::PathBuf> {
    Some(crate::sys::cred::by_pid_dir()?.join(format!("{pid}.signals")))
}

/// The locked file of the signals posted to `pid`.
fn posted(pid: i32, create: bool) -> std::io::Result<PrivateFile> {
    use std::os::unix::fs::OpenOptionsExt;
    let path = posted_path(pid).ok_or(std::io::ErrorKind::NotFound)?;
    let file = PrivateFile::allocate(|| {
        std::fs::OpenOptions::new()
            .read(true)
            .append(true)
            .create(create)
            .custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW)
            .open(path)
    })?;
    // SAFETY: a lock on our file, released as it closes.
    crate::errno::retry_host(|| unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) })
        .map_err(|_| std::io::Error::last_os_error())?;
    Ok(file)
}

fn post(pid: i32, tid: i32, info: &Siginfo) -> std::io::Result<()> {
    let target = ProcessIdentity::running_strict(pid)?;
    let mut w = Writer::default();
    w.u64(target.start_seconds);
    w.u64(target.start_microseconds);
    write_signal(&mut w, tid, info);
    posted(pid, true)?.write_all(&w.into_bytes())?;
    // SAFETY: the ring ([`agent::connect`]), pending until its SIGCONT.
    if unsafe { libc::kill(pid, libc::SIGINFO) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// Queue the signals posted to this process while it was stopped.
pub(super) fn take_posted() {
    // SAFETY: trivial.
    let pid = unsafe { libc::getpid() };
    let taken = posted(pid, false).and_then(|mut file| {
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;
        file.set_len(0)?;
        // Queued under the lock: a request that finds none posted follows.
        queue_posted(ProcessIdentity::running_strict(pid)?, &bytes);
        Ok(())
    });
    match taken {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            crate::diag!("[linux-abi] posted signals: {e}");
        }
        _ => {}
    }
}

fn queue_posted(me: ProcessIdentity, bytes: &[u8]) {
    let mut r = Reader::new(bytes);
    loop {
        let start = (r.u64(), r.u64());
        let (tid, info) = read_signal(&mut r);
        if !r.intact() {
            return;
        }
        // Else posted to an earlier process of this pid.
        if start == (me.start_seconds, me.start_microseconds) {
            let (result, _) = crate::sys::signal::from_peer(tid, info);
            if result < 0 {
                crate::diag!(
                    "[linux-abi] posted signal {}: errno {}",
                    info.signo,
                    -result
                );
            }
        }
    }
}

// ---- the target ---------------------------------------------------------------

/// Answer a SIGNAL request on `fd`: the result, then the SIGKILL or SIGSTOP
/// (or 0) the sender raises on this process ([`ask`]).
pub(super) fn serve(fd: i32, r: &mut Reader) {
    // Once the group is exiting the signal is dropped, as Linux drops it
    // then, and kill succeeds.
    let answering = TAKEN.begin();
    let (result, raise) = if answering.is_some() {
        take_posted();
        let (tid, info) = read_signal(r);
        crate::sys::signal::from_peer(tid, info)
    } else {
        (0, None)
    };
    let mut w = Writer::default();
    w.i64(result);
    w.i32(raise.unwrap_or(0));
    agent::send(fd, &w.into_bytes());
}

/// Stop this process, unless it is exiting: once a thread is in
/// `do_group_exit`, a pending stop never takes effect. The exit waits for
/// a stop that came first ([`answered`]).
pub(in crate::sys) fn stop_self() {
    let stopping = TAKEN.begin();
    if stopping.is_some() && !thread::group_exiting() {
        // SAFETY: stopping our own process.
        unsafe { libc::kill(libc::getpid(), libc::SIGSTOP) };
    }
}

/// Wait until every signal a peer sent before this process began to end
/// is answered. A signal's default action can end this process while its
/// agent replies, and Linux's kill still returns 0 to the sender then, not
/// the ESRCH a lost reply reads. A reply lost after this (a request taken
/// as the process ends) is the caller's to read as delivery
/// ([`remote_signal`]).
pub(super) fn answered() {
    TAKEN.end();
}

/// Requests taken and not yet answered, until this process ends.
struct Answers {
    /// The requests being answered, and whether the process is ending.
    state: Mutex<(usize, bool)>,
    done: Condvar,
}
/// A request from its taking until its reply is sent.
struct Answering<'a>(&'a Answers);
impl Answers {
    const fn new() -> Self {
        Answers {
            state: Mutex::new((0, false)),
            done: Condvar::new(),
        }
    }
    /// None once the process is ending: what arrives then is not waited
    /// for, so a stream of requests cannot hold the exit back.
    fn begin(&self) -> Option<Answering<'_>> {
        let mut state = agent::lock(&self.state);
        if state.1 {
            return None;
        }
        state.0 += 1;
        Some(Answering(self))
    }
    fn end(&self) {
        let mut state = agent::lock(&self.state);
        state.1 = true;
        while state.0 != 0 {
            state = self.done.wait(state).unwrap_or_else(|e| e.into_inner());
        }
    }
}
impl Drop for Answering<'_> {
    fn drop(&mut self) {
        agent::lock(&self.0.state).0 -= 1;
        self.0.done.notify_all();
    }
}

#[cfg(test)]
mod tests;
