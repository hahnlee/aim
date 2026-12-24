//! ptrace, and what other processes read of a process: its memory
//! (`process_vm_readv`) and its `/proc/<pid>/{maps,fd}`.
//!
//! A guest process is a Darwin process, which no other process may stop,
//! read or write, nor send a real-time signal or a signal Darwin would
//! take for a fault (`signal::signal_process`). Each process runs an agent (`agent`) that does it for
//! its peers on the process's behalf, and the process's threads stop at
//! the points where the layer delivers signals (`tracee`). The tracer's
//! side is here: requests go to the agent of the process a tid belongs
//! to, and its `wait4` for a tracee asks there too.
//!
//! Supported (ptrace(2)): PTRACE_SEIZE, PTRACE_INTERRUPT, PTRACE_CONT,
//! PTRACE_DETACH, PTRACE_SETOPTIONS, PTRACE_GETREGSET (NT_PRSTATUS,
//! NT_PRFPREG, NT_ARM_TLS), PTRACE_GETEVENTMSG and PTRACE_PEEKTEXT/DATA;
//! the options PTRACE_O_TRACEFORK, _TRACEVFORK, _TRACECLONE, _TRACESYSGOOD
//! and _EXITKILL; `wait4` for a tracee by tid. Other requests fail with
//! EIO as unknown ones do on Linux, other options with EINVAL. No
//! signal-delivery-stops are made: a traced thread takes its signals as
//! an untraced one does (#594).

mod agent;
mod signals;
mod tracee;

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{LazyLock, Mutex};

use crate::errno::{EINTR, EINVAL, EIO, EPERM, ESRCH};
use crate::sys::fork_state::{Reader, Writer};
use crate::sys::{cred, pidns, thread};

pub(crate) use agent::answer_request;
pub use agent::{fork_restore, fork_save, socket_path, start};
pub(in crate::sys) use signals::{posted_path, raise, remote_signal, stop_self};
pub(in crate::sys) use tracee::thread_ended;
pub use tracee::{
    born_traced, clone_event, clone_stop, forget, tracer_of, trap_pending, trap_stop,
};

const PTRACE_PEEKTEXT: u64 = 1;
const PTRACE_PEEKDATA: u64 = 2;
const PTRACE_CONT: u64 = 7;
const PTRACE_DETACH: u64 = 17;
const PTRACE_SETOPTIONS: u64 = 0x4200;
const PTRACE_GETEVENTMSG: u64 = 0x4201;
const PTRACE_GETREGSET: u64 = 0x4204;
const PTRACE_SEIZE: u64 = 0x4206;
const PTRACE_INTERRUPT: u64 = 0x4207;

const O_TRACESYSGOOD: u64 = 1;
const O_TRACEFORK: u64 = 2;
const O_TRACEVFORK: u64 = 4;
const O_TRACECLONE: u64 = 8;
pub(super) const O_EXITKILL: u64 = 0x10_0000;
const OPTIONS: u64 = O_TRACESYSGOOD | O_TRACEFORK | O_TRACEVFORK | O_TRACECLONE | O_EXITKILL;
const CAP_SYS_PTRACE: u32 = 19;

/// Connections to other processes' agents, by pid.
static CONNS: LazyLock<Mutex<HashMap<i32, i32>>> = LazyLock::new(Default::default);
/// Set once this process traces: its `wait4`s may be for tracees.
static TRACER: AtomicBool = AtomicBool::new(false);

pub(super) use agent::IdleAgents;

pub(super) fn can_fork(event: Option<(i32, u64)>, untraced: bool) -> bool {
    // All agents are between requests. Check the event again in case
    // the tracer detached or changed options while peers were stopping.
    let state = tracee::lock();
    if !state.ended.is_empty() {
        return false;
    }
    if state.traced.is_empty() {
        return event.is_none();
    }
    state.traced.len() == 1
        && state
            .traced
            .get(&(thread::gettid() as i32))
            .is_some_and(|t| {
                !t.trap
                    && t.stopped.is_none()
                    && if untraced {
                        event.is_none()
                    } else {
                        Some((t.tracer, t.options)) == event
                    }
            })
}

fn request(op: u32, f: impl FnOnce(&mut Writer)) -> Vec<u8> {
    let mut w = Writer::default();
    w.u32(op);
    f(&mut w);
    w.into_bytes()
}

/// Send a request to process `pid`'s agent and read its reply: the result
/// and the rest of the reply. The agent answers at once.
fn call(pid: i32, req: &[u8]) -> Result<(i64, Vec<u8>), i64> {
    call_with_fds(pid, req, &[])
}

/// Whether the process at the other end of the idle connection `fd` ended.
fn hung_up(fd: i32) -> bool {
    let mut poll = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: one local entry; a zero timeout does not wait.
    let ready = unsafe { libc::poll(&mut poll, 1, 0) };
    ready > 0
}

fn call_with_fds(pid: i32, req: &[u8], pass: &[i32]) -> Result<(i64, Vec<u8>), i64> {
    converse(pid, req, pass, |_, result, rest| (result, rest))
}

/// [`call_with_fds`], with `finish` taking the reply while the connection
/// is still this request's: what follows the reply is there to read.
fn converse<T>(
    pid: i32,
    req: &[u8],
    pass: &[i32],
    finish: impl FnOnce(i32, i64, Vec<u8>) -> T,
) -> Result<T, i64> {
    use std::os::fd::BorrowedFd;
    let mut conns = CONNS.lock().unwrap_or_else(|e| e.into_inner());
    // A new process of a reaped one's pid has a new socket.
    if let Some(&fd) = conns.get(&pid)
        && hung_up(fd)
    {
        conns.remove(&pid);
        agent::close(fd);
    }
    let fd = match conns.get(&pid) {
        Some(&fd) => fd,
        None => {
            let fd = agent::connect(pid)?;
            conns.insert(pid, fd);
            fd
        }
    };
    // Only pass file table descriptors to the authenticated process agent.
    let got = if (pass.is_empty() || agent::peer_pid(fd) == pid)
        && agent::send(fd, req)
        && (pass.is_empty() || {
            // SAFETY: the connection is held by CONNS for this entire request.
            aim_host_display::wire::send_fds(unsafe { BorrowedFd::borrow_raw(fd) }, &[0], pass)
                .is_ok()
        }) {
        agent::recv(fd)
    } else {
        None
    };
    let Some(b) = got else {
        // The process is gone.
        conns.remove(&pid);
        agent::close(fd);
        return Err(-(ESRCH as i64));
    };
    let mut r = Reader::new(&b);
    let result = r.i64();
    Ok(finish(fd, result, b[8.min(b.len())..].to_vec()))
}

pub(super) fn file_install(
    pid: i32,
    target: i32,
    flags: i32,
    kind: u32,
    files: &[i32],
) -> Result<(), crate::errno::Errno> {
    let req = request(agent::FILE_INSTALL, |w| {
        w.i32(target);
        w.i32(flags);
        w.u32(kind);
    });
    match call_with_fds(pid, &req, files) {
        Ok((0, _)) => Ok(()),
        Ok((error, _)) | Err(error) => Err(-error as i32),
    }
}

pub(super) fn watch(pid: i32, fd: i32, wd: i32, mask: u32, vnode: i32) -> Result<(), i32> {
    let req = request(agent::WATCH, |w| {
        w.i32(fd);
        w.i32(wd);
        w.u32(mask);
    });
    match call_with_fds(pid, &req, &[vnode]) {
        Ok((0, _)) => Ok(()),
        Ok((error, _)) | Err(error) => Err(-error as i32),
    }
}

pub(super) fn consumed(pid: i32, fd: i32, events: &[u8]) -> Result<(), i32> {
    let req = request(agent::CONSUMED, |w| {
        w.i32(fd);
        w.bytes(events);
    });
    call_result(pid, &req).map(|_| ()).map_err(|e| -e as i32)
}

pub(super) fn inotify_async(pid: i32, id: u64, guest: i32, on: bool) -> Result<(), i32> {
    let req = request(agent::INOTIFY_ASYNC, |w| {
        w.u64(id);
        w.i32(guest);
        w.bool(on);
    });
    call_result(pid, &req).map(|_| ()).map_err(|e| -e as i32)
}

pub(super) fn epoll_edges(
    pid: i32,
    group: u64,
    epfd: i32,
    edges: &[(i32, i16)],
) -> Result<(), i32> {
    let targets = edges
        .iter()
        .map(|&(fd, filter)| {
            let key = if group == 0 {
                (0, 0)
            } else {
                super::epoll::target(fd)?
            };
            Ok::<_, i32>((fd, filter, key))
        })
        .collect::<Result<Vec<_>, _>>()?;
    send_edges(pid, group, epfd, &targets)
}

pub(super) fn send_edges(
    pid: i32,
    group: u64,
    epfd: i32,
    targets: &[(i32, i16, super::epoll::Target)],
) -> Result<(), i32> {
    let req = request(agent::EPOLL_EDGES, |w| {
        w.u64(group);
        w.i32(epfd);
        w.seq(targets.iter(), |w, &(fd, filter, (dev, ino))| {
            w.i32(dev);
            w.u64(ino);
            w.i32(fd);
            w.i32(filter as i32);
        });
    });
    call_result(pid, &req).map(|_| ()).map_err(|e| -e as i32)
}

pub(super) fn epoll_change(
    pid: i32,
    group: u64,
    epfd: i32,
    op: u64,
    fd: i32,
    raw: [u64; 2],
) -> Result<(), i32> {
    let (dev, ino) = if group == 0 {
        (0, 0)
    } else {
        super::epoll::target(fd)?
    };
    send_change(pid, group, epfd, op, fd, raw, (dev, ino))
}

pub(super) fn send_change(
    pid: i32,
    group: u64,
    epfd: i32,
    op: u64,
    fd: i32,
    raw: [u64; 2],
    (dev, ino): super::epoll::Target,
) -> Result<(), i32> {
    let req = request(agent::EPOLL_CHANGE, |w| {
        w.i32(dev);
        w.u64(ino);
        w.u64(group);
        w.i32(epfd);
        w.u64(op);
        w.i32(fd);
        w.u64(raw[0]);
        w.u64(raw[1]);
    });
    call_result(pid, &req).map(|_| ()).map_err(|e| -e as i32)
}

// Keep readiness out of the cached request stream. A timeout, signal or
// local event cancels the peer's wait by dropping this connection.
pub(super) struct EpollWake(i32);

impl EpollWake {
    pub(super) fn arm(pid: i32, group: u64) -> Result<Self, i32> {
        let wake = Self(agent::connect(pid).map_err(|e| -e as i32)?);
        let req = request(agent::EPOLL_ARM, |w| w.u64(group));
        if agent::peer_pid(wake.0) != pid || !agent::send(wake.0, &req) {
            return Err(ESRCH);
        }
        let bytes = agent::recv(wake.0).ok_or(ESRCH)?;
        let mut r = Reader::new(&bytes);
        let result = r.i64();
        if !r.ok() {
            return Err(EIO);
        }
        if result < 0 {
            return Err(-result as i32);
        }
        Ok(wake)
    }

    pub(super) fn fd(&self) -> i32 {
        self.0
    }
}

impl Drop for EpollWake {
    fn drop(&mut self) {
        agent::close(self.0);
    }
}

/// Whether process `pid` finds the epoll of `group` ready, which this one
/// holds the transaction of.
pub(super) fn epoll_peek(pid: i32, group: u64) -> Result<bool, i32> {
    let req = request(agent::EPOLL_PEEK, |w| w.u64(group));
    match call(pid, &req) {
        Ok((result, _)) if result >= 0 => Ok(result != 0),
        Ok((error, _)) | Err(error) => Err(-error as i32),
    }
}

pub(super) fn epoll_take(
    pid: i32,
    group: u64,
    limit: i32,
) -> Result<Vec<super::epoll::Delivery>, i32> {
    let req = request(agent::EPOLL_TAKE, |w| {
        w.u64(group);
        w.i32(limit);
    });
    let bytes = call_result(pid, &req).map_err(|e| -e as i32)?;
    let mut r = Reader::new(&bytes);
    let events = r.seq(|r| super::epoll::Delivery {
        fd: r.i32(),
        bits: r.u32(),
        data: r.u64(),
        key: (r.i32(), r.u64()),
        oneshot: r.u32() != 0,
        filters: r.seq(|r| r.i32() as i16),
    });
    if !r.ok() || events.len() > limit as usize {
        return Err(EIO);
    }
    Ok(events)
}

pub(super) fn pidfd(
    pid: i32,
    target: i32,
    nonblock: bool,
    file: &super::wait::PidFd,
) -> Result<(), i32> {
    let req = request(agent::PIDFD, |w| {
        w.i32(target);
        w.u32(nonblock as u32);
        file.save(w);
    });
    call_result(pid, &req).map(|_| ()).map_err(|e| -e as i32)
}

pub(super) fn memfd_revalidate(pid: i32, k: super::memfd::Key) -> Result<(), i32> {
    let req = request(agent::MEMFD_REVALIDATE, |w| {
        w.u64(k.0);
        w.u64(k.1);
    });
    call_result(pid, &req).map(|_| ()).map_err(|e| -e as i32)
}

pub(super) fn file_change(pid: i32, change: [i32; 3]) -> Result<(), crate::errno::Errno> {
    let req = request(agent::FILE_CHANGE, |w| {
        for v in change {
            w.i32(v);
        }
    });
    call_result(pid, &req).map(|_| ()).map_err(|e| -e as i32)
}

/// A call whose failure is its result.
fn call_result(pid: i32, req: &[u8]) -> Result<Vec<u8>, i64> {
    match call(pid, req)? {
        (r, _) if r < 0 => Err(r),
        (_, rest) => Ok(rest),
    }
}

/// The process of thread `tid` for a request of this process, which
/// cannot trace its own threads.
fn tracee_process(tid: i32, seize: bool) -> Result<i32, i64> {
    let pid = thread::owner(tid);
    // SAFETY: trivial.
    if tid <= 0 || pid == unsafe { libc::getpid() } {
        return Err(-(if seize && tid > 0 { EPERM } else { ESRCH } as i64));
    }
    pidns::check(pid)
}

/// ptrace(request, pid, addr, data).
pub fn ptrace(a: [u64; 6]) -> i64 {
    let mut a = a;
    a[1] = match pidns::syscall_pid(a[1] as i32) {
        Ok(pid) => pid as u64,
        Err(error) => return error,
    };
    let (req, tid, addr, data) = (a[0], a[1] as i32, a[2], a[3]);
    let pid = match tracee_process(tid, req == PTRACE_SEIZE) {
        Ok(p) => p,
        Err(e) => return e,
    };
    let r = match req {
        PTRACE_SEIZE => seize(pid, tid, addr, data),
        PTRACE_INTERRUPT => call_result(pid, &request(agent::INTERRUPT, |w| w.i32(tid))),
        // The tracee checks the attach first, then the argument (EIO for
        // a bad signal, EINVAL for bad options), as `ptrace_check_attach`
        // precedes the request on Linux.
        PTRACE_CONT | PTRACE_DETACH => call_result(
            pid,
            &request(agent::RESUME, |w| {
                w.i32(tid);
                w.bool(req == PTRACE_DETACH);
                w.bool(data <= 64);
            }),
        ),
        PTRACE_SETOPTIONS => call_result(
            pid,
            &request(agent::OPTIONS, |w| {
                w.i32(tid);
                w.u64(data);
                w.bool(data & !OPTIONS == 0);
            }),
        ),
        PTRACE_GETREGSET => getregset(pid, tid, addr as u32, data),
        PTRACE_GETEVENTMSG => {
            call_result(pid, &request(agent::MESSAGE, |w| w.i32(tid))).and_then(|b| {
                // SAFETY: the guest's unsigned long.
                user_write!(data, u64, Reader::new(&b).u64());
                Ok(Vec::new())
            })
        }
        PTRACE_PEEKTEXT | PTRACE_PEEKDATA => call_result(
            pid,
            &request(agent::PEEK, |w| {
                w.i32(tid);
                w.u64(addr);
            }),
        )
        .and_then(|b| {
            // SAFETY: the guest's word (the raw syscall stores the word
            // through `data`).
            user_write!(data, u64, Reader::new(&b).u64());
            Ok(Vec::new())
        }),
        _ => call_result(pid, &request(agent::STOPPED, |w| w.i32(tid))).and(Err(-(EIO as i64))),
    };
    r.map_or_else(|e| e, |_| 0)
}

/// `ptrace_attach` for PTRACE_SEIZE: the options, then `__ptrace_may_access`
/// with the caller's real ids (the tracee checks that it is dumpable).
fn seize(pid: i32, tid: i32, addr: u64, options: u64) -> Result<Vec<u8>, i64> {
    if addr != 0 {
        return Err(-(EIO as i64));
    }
    if options & !OPTIONS != 0 {
        return Err(-(EINVAL as i64));
    }
    if !cred::may_ptrace(pid, false) {
        return Err(-(EPERM as i64));
    }
    TRACER.store(true, Relaxed);
    call_result(
        pid,
        &request(agent::SEIZE, |w| {
            w.i32(tid);
            w.u64(options);
            w.bool(cred::capable(CAP_SYS_PTRACE));
        }),
    )
}

/// PTRACE_GETREGSET(nt, iov): at most `iov_len` bytes of the regset, in
/// whole elements, and the length written back.
fn getregset(pid: i32, tid: i32, nt: u32, iov: u64) -> Result<Vec<u8>, i64> {
    let set = call_result(
        pid,
        &request(agent::REGSET, |w| {
            w.i32(tid);
            w.u32(nt);
        }),
    )?;
    let set = Reader::new(&set).bytes();
    // Element sizes of the regsets (NT_PRFPREG's is a u32).
    let unit = if nt == 2 { 4 } else { 8 };
    // SAFETY: the guest's struct iovec.
    let [base, len] = user_read!(iov, [u64; 2]);
    if len % unit != 0 {
        return Err(-(EINVAL as i64));
    }
    let n = (len as usize).min(set.len());
    // SAFETY: the guest's buffer of `len` bytes and its iovec.
    {
        user_try!(unsafe {
            crate::sys::user_memory::copy_bytes(set.as_ptr() as *const u8, base as *mut u8, n)
        });
        user_write!(iov, [u64; 2], [base, n as u64]);
    }
    Ok(Vec::new())
}

/// `wait4` for thread `tid` by its tracer: the status (None with `nohang`
/// when there is none yet). None when this process does not trace `tid`,
/// or `tid` ended as this process's child, which `wait4` then reaps.
pub fn wait(tid: i32, nohang: bool) -> Option<Result<Option<i32>, i64>> {
    if !TRACER.load(Relaxed) {
        return None;
    }
    let pid = tracee_process(tid, false).ok()?;
    let st = loop {
        let (r, rest) = call(pid, &request(agent::WAIT, |w| w.i32(tid))).ok()?;
        match r {
            1 => break Reader::new(&rest).i32(),
            0 if nohang => return Some(Ok(None)),
            0 => match notify(pid, tid) {
                Ok(()) => {}
                Err(e) if e == -(EINTR as i64) => return Some(Err(e)),
                Err(_) => return None,
            },
            _ => return None,
        }
    };
    // A child's end: reaped by `wait4` itself, with its rusage.
    if tid == pid && pidns::is_child(pid) && st & 0x7f != 0x7f {
        return None;
    }
    Some(Ok(Some(st)))
}

/// Block until thread `tid` has a status for WAIT to take; EINTR when a
/// signal comes first.
fn notify(pid: i32, tid: i32) -> Result<(), i64> {
    let fd = agent::connect(pid)?;
    let got = if agent::send(fd, &request(agent::NOTIFY, |w| w.i32(tid))) {
        let wake = move || {
            // SAFETY: our socket: the blocked read returns.
            unsafe { libc::shutdown(fd, libc::SHUT_RDWR) };
        };
        crate::sys::signal::interruptible(&wake, || agent::recv(fd))
    } else {
        Some(None)
    };
    agent::close(fd);
    let interrupted = || thread::current().is_some_and(crate::sys::signal::interrupted);
    match got {
        None => Err(-(EINTR as i64)),
        Some(None) if interrupted() => Err(-(EINTR as i64)),
        Some(None) => Err(-(ESRCH as i64)),
        Some(Some(b)) => {
            let mut r = Reader::new(&b);
            match r.i64() {
                0 => Ok(()),
                e => Err(e),
            }
        }
    }
}

/// `process_vm_readv`/`writev` of another process `pid`: its ranges
/// `remote`, and our buffers `local`. The count of bytes moved.
pub fn remote_vm(write: bool, pid: i32, local: &[libc::iovec], remote: &[libc::iovec]) -> i64 {
    let pid = match pidns::syscall_pid(pid) {
        Ok(pid) => pid,
        Err(error) => return error,
    };
    if let Err(e) = pidns::check(pid) {
        return e;
    }
    // PTRACE_MODE_ATTACH_REALCREDS.
    if !cred::may_ptrace(pid, false) {
        return -(EPERM as i64);
    }
    // As much of `remote` as `local` holds.
    let mut room = local.iter().map(|l| l.iov_len as u64).sum::<u64>();
    let ranges: Vec<(u64, u64)> = remote
        .iter()
        .map(|v| {
            let n = (v.iov_len as u64).min(room);
            room -= n;
            (v.iov_base as u64, n)
        })
        .filter(|r| r.1 > 0)
        .collect();
    let data = if write {
        user_try!(gather(local))
    } else {
        Vec::new()
    };
    let req = request(agent::VM, |w| {
        w.bool(write);
        w.seq(ranges.iter(), |w, &(a, n)| {
            w.u64(a);
            w.u64(n);
        });
        w.bytes(&data);
    });
    let (done, rest) = match call(pid, &req) {
        Ok(r) => r,
        Err(e) => return e,
    };
    if done == 0 && !ranges.is_empty() {
        return -(libc::EFAULT as i64);
    }
    if !write {
        user_try!(scatter(&Reader::new(&rest).bytes(), local));
    }
    done
}

/// PTRACE_MODE_ATTACH_FSCREDS was checked by procfs; the agent checks
/// dumpability and supplies the identity of its current address space.
pub(super) fn open_mem(pid: i32) -> Result<[u8; 16], i64> {
    let bytes = call_result(
        pid,
        &request(agent::MEM_OPEN, |w| w.bool(cred::capable(CAP_SYS_PTRACE))),
    )?;
    Reader::new(&bytes)
        .bytes()
        .try_into()
        .map_err(|_| -(EIO as i64))
}

pub(super) fn mem_io(
    pid: i32,
    epoch: [u8; 16],
    address: u64,
    count: usize,
    write: bool,
    data: &[u8],
) -> (i64, Vec<u8>) {
    let req = request(agent::MEM_IO, |w| {
        w.bytes(&epoch);
        w.u64(address);
        w.u32(count as u32);
        w.bool(write);
        w.bytes(data);
    });
    let mut result = call(pid, &req);
    if matches!(result, Err(e) if e == -(ESRCH as i64)) {
        // A relaunch closes the old connection. Reconnect once if the host
        // process is still live; the mm identity decides whether it is EOF.
        match aim_storage::process_namespace::ProcessIdentity::running_strict(pid) {
            Ok(process) if process.is_live() => result = call(pid, &req),
            Ok(_) => return (0, Vec::new()),
            Err(error) if matches!(error.raw_os_error(), Some(libc::ESRCH | libc::ENOENT)) => {
                return (0, Vec::new());
            }
            Err(error) => {
                return (
                    -(crate::errno::from_darwin(error.raw_os_error().unwrap_or(libc::EIO)) as i64),
                    Vec::new(),
                );
            }
        }
    }
    match result {
        Ok((n, rest)) if n >= 0 && n as usize <= count => {
            let bytes = Reader::new(&rest).bytes();
            if !write && bytes.len() != n as usize {
                return (-(EIO as i64), Vec::new());
            }
            (n, bytes)
        }
        Ok((n, _)) if n < 0 => (n, Vec::new()),
        Err(e) if e != -(ESRCH as i64) => (e, Vec::new()),
        // A live process whose agent cannot serve the request is an I/O
        // error, not an empty read of an exited address space.
        _ => (-(EIO as i64), Vec::new()),
    }
}

/// Read or set a remote thread's nice value at its owner. The reply uses
/// getpriority's positive `20 - nice` encoding, or zero for a change.
pub fn remote_priority(pid: i32, tid: i32, nice: Option<i32>) -> i64 {
    let req = request(agent::PRIORITY, |w| {
        w.i32(tid);
        w.opt(nice, |w, n| w.i32(n));
    });
    call(pid, &req).map_or_else(|e| e, |(r, _)| r)
}

pub(super) fn remote_slack(
    pid: i32,
    tid: i32,
    ns: Option<u64>,
) -> Result<u64, crate::errno::Errno> {
    let req = request(agent::TIMER_SLACK, |w| {
        w.i32(tid);
        w.opt(ns, |w, n| w.u64(n));
    });
    let rest = call_result(pid, &req).map_err(|e| -e as crate::errno::Errno)?;
    Ok(Reader::new(&rest).u64())
}

/// Read the same guest-thread total as the owner's process CPU clock.
pub(super) fn remote_cpu_times(pid: i32) -> Result<(u64, u64), i64> {
    let rest = call_result(pid, &request(agent::CPU_TIMES, |_| {}))?;
    let mut r = Reader::new(&rest);
    Ok((r.u64(), r.u64()))
}

/// Read or change scheduling at the thread's owner. Getters return the
/// scalar policy/priority so guest pointers stay in the calling process.
pub(super) fn remote_sched(pid: i32, tid: i32, nr: u64, policy: i32, prio: i32) -> i64 {
    let req = request(agent::SCHED, |w| {
        w.i32(tid);
        w.u64(nr);
        w.i32(policy);
        w.i32(prio);
    });
    call(pid, &req).map_or_else(|e| e, |(r, _)| r)
}

/// prlimit64 setting another process's limit `res`, which the process
/// applies (`cred::own_rlimit`): the limit before. The caller has checked
/// `check_prlimit_permission`; `may_raise` is its CAP_SYS_RESOURCE.
pub fn remote_rlimit(pid: i32, res: u32, new: [u64; 2], may_raise: bool) -> Result<[u64; 2], i64> {
    let req = request(agent::RLIMIT, |w| {
        w.u32(res);
        w.u64(new[0]);
        w.u64(new[1]);
        w.bool(may_raise);
    });
    let rest = call_result(pid, &req)?;
    let mut r = Reader::new(&rest);
    Ok([r.u64(), r.u64()])
}

/// The cgroup owner has checked attachment permissions. Only guest-thread
/// policy is sent; the peer never applies policy to an arbitrary host pid.
pub(crate) fn remote_cgroup_policy(
    pid: i32,
    policies: &[(i32, super::cgroup::Policy)],
) -> Result<Vec<(i32, super::cgroup::Policy)>, crate::errno::Errno> {
    let reply = call_result(
        pid,
        &request(agent::CGROUP_POLICY, |w| {
            w.seq(policies.iter(), |w, (tid, p)| {
                w.i32(*tid);
                w.i32(p.min);
                w.i32(p.max);
                w.i32(p.fair_max);
                w.i32(p.io);
            });
        }),
    )
    .map_err(|e| -e as i32)?;
    let mut r = Reader::new(&reply);
    let before = r.seq(|r| {
        (
            r.i32(),
            super::cgroup::Policy {
                min: r.i32(),
                max: r.i32(),
                fair_max: r.i32(),
                io: r.i32(),
            },
        )
    });
    if !r.ok() {
        return Err(EIO);
    }
    Ok(before)
}

fn gather(local: &[libc::iovec]) -> Result<Vec<u8>, i32> {
    let mut v = Vec::new();
    for iov in local {
        // SAFETY: the guest's buffers.
        v.extend_from_slice(&super::user_memory::read_exact(
            iov.iov_base as u64,
            iov.iov_len,
        )?);
    }
    Ok(v)
}

fn scatter(mut data: &[u8], local: &[libc::iovec]) -> Result<(), i32> {
    for iov in local {
        let k = iov.iov_len.min(data.len());
        // SAFETY: the guest's buffer of `n` bytes.
        user_try!(unsafe {
            crate::sys::user_memory::copy_bytes(data.as_ptr() as *const u8, iov.iov_base.cast(), k)
        });
        data = &data[k..];
    }
    Ok(())
}

/// The process ends with wait status `status`: once the signals peers sent
/// it are answered, as `tracee::process_ending` ends its traced threads.
pub fn process_ending(status: i32) {
    signals::answered();
    tracee::process_ending(status);
}

/// Another process's `/proc/<pid>/maps`, for a caller that may read it
/// (PTRACE_MODE_READ_FSCREDS).
pub fn remote_maps(pid: i32) -> Option<String> {
    if !cred::may_ptrace(pid, true) {
        return None;
    }
    let b = call_result(pid, &request(agent::MAPS, |_| {})).ok()?;
    Some(Reader::new(&b).str())
}

/// Another process's `/proc/<pid>/smaps` (or `smaps_rollup`), for a
/// caller that may read it (PTRACE_MODE_READ_FSCREDS).
pub fn remote_smaps(pid: i32, rollup: bool) -> Option<String> {
    if !cred::may_ptrace(pid, true) {
        return None;
    }
    let b = call_result(pid, &request(agent::SMAPS, |w| w.bool(rollup))).ok()?;
    Some(Reader::new(&b).str())
}

/// Another process's `/proc/<pid>/<name>` that only a caller that may read
/// it (PTRACE_MODE_READ_FSCREDS) reads.
pub fn remote_private_file(pid: i32, name: &str) -> Option<Vec<u8>> {
    if !cred::may_ptrace(pid, true) {
        return None;
    }
    let b = call_result(pid, &request(agent::PRIVATE_FILE, |w| w.str(name))).ok()?;
    Some(Reader::new(&b).bytes())
}

/// Another process's open fds, as `/proc/<pid>/fd` lists them.
pub fn remote_fds(pid: i32) -> Option<Vec<i32>> {
    if !cred::may_ptrace(pid, true) {
        return None;
    }
    let b = call_result(pid, &request(agent::FDS, |_| {})).ok()?;
    Some(Reader::new(&b).seq(|r| r.i32()))
}

/// Public netns metadata, not process memory or remote descriptor access.
pub(crate) fn remote_net_sockets(
    pid: i32,
) -> Result<Vec<(super::net::SocketMetadata, super::net::SocketInfo)>, crate::errno::Errno> {
    if !pidns::contains(pid) {
        return Err(crate::errno::ESRCH);
    }
    let bytes = call_result(pid, &request(agent::NET_SOCKET_METADATA, |_| {}))
        .map_err(|error| (-error) as crate::errno::Errno)?;
    Ok(Reader::new(&bytes).seq(|r| {
        let info = r.bytes().try_into().expect("net socket info record");
        let owner = super::net::SocketMetadata {
            fd: r.i32(),
            uid: r.u32(),
            inode: r.u64(),
            cookie: r.u64(),
            local: r.opt(|r| r.bytes().try_into().expect("net local address record")),
            peer: r.opt(|r| r.bytes().try_into().expect("net peer address record")),
            port_zero: r.bool(),
            tcp: r.opt(|r| super::net::TcpMetrics {
                rto: r.u32(),
                cwnd: r.u32(),
                ssthresh: r.i32(),
            }),
        };
        (owner, super::net::SocketInfo(info))
    }))
}

/// Only public abstract-socket inventory from another guest namespace member.
pub(crate) fn remote_unix_sockets(
    pid: i32,
) -> Result<Vec<super::net::UnixMetadata>, crate::errno::Errno> {
    if !pidns::contains(pid) {
        return Err(crate::errno::ESRCH);
    }
    let bytes = call_result(pid, &request(agent::UNIX_SOCKET_METADATA, |_| {}))
        .map_err(|error| (-error) as crate::errno::Errno)?;
    Ok(Reader::new(&bytes).seq(|r| super::net::UnixMetadata {
        inode: r.u64(),
        kind: r.u32(),
        flags: r.u32(),
        state: r.u32(),
        name: r.bytes(),
    }))
}

/// The target of another process's `/proc/<pid>/fd/<fd>`.
pub fn remote_fd_link(pid: i32, fd: i32) -> Option<String> {
    if !cred::may_ptrace(pid, true) {
        return None;
    }
    let b = call_result(pid, &request(agent::FD_LINK, |w| w.i32(fd))).ok()?;
    Some(Reader::new(&b).str())
}

/// Process `pid`'s descriptor `fd`, opened here (`pidfd_getfd`).
pub(super) fn get_file(pid: i32, fd: i32) -> Result<i32, i64> {
    if !cred::may_ptrace(pid, false) {
        return Err(-(EPERM as i64));
    }
    let req = request(agent::GET_FILE, |w| {
        w.i32(fd);
        w.bool(cred::capable(CAP_SYS_PTRACE));
    });
    converse(pid, &req, &[], |connection, result, _| match result {
        0 => crate::sys::net::receive_handover(connection),
        error => Err(error),
    })?
}

/// Another process's `/proc/<pid>/fdinfo/<fd>`.
pub fn remote_fdinfo(pid: i32, fd: i32) -> Option<String> {
    if !cred::may_ptrace(pid, true) {
        return None;
    }
    let b = call_result(pid, &request(agent::FDINFO, |w| w.i32(fd))).ok()?;
    Some(Reader::new(&b).str())
}
