//! The process record in the shared by-pid arena. Peers read it
//! for `/proc/<pid>` (`docs/guest-init-contract.md` section 4).
//!
//! Linux reads another process's threads and their `comm` from its tasks,
//! and its command line from its memory. Darwin lets no process read
//! another's memory, so the record holds
//! - a table of the process's threads: tid, host thread id (for their CPU
//!   times), `comm` and tracer, written as they change, with the threads
//!   that run as processes of their own (`fork`'s own-files threads);
//! - the thread group id, for such a process;
//! - the process's `oom_score_adj` and `oom_score_adj_min` (Linux keeps
//!   them in its signal struct), which another process writes there
//!   through `/proc/<pid>/oom_score_adj` and this one reads from its
//!   mapping;
//! - the process's `total_vm`, `data_vm` and `hiwater_vm` as the layer
//!   counts them (`vm_account`), for `/proc/<pid>/status` and `stat`;
//! - whether it began to exit, when a stop no longer takes effect
//!   (`ptrace::raise`);
//! - the signal that killed it, when Darwin cannot carry it and the
//!   process exits instead (`signal::die`), for its parent's wait;
//! - the pages of the main thread's stack that hold its argument and
//!   environment strings. The process maps those pages from the record,
//!   shared: the record is that memory, so a program that rewrites its
//!   argv (zygote names its children so) shows it to readers at once.
//!
//! The record is made when the program's stack is noted (start, execve,
//! fork child) and goes with the `by-pid` entry. A fork copies the string
//! pages (`fork::spawn`) and the child maps its copy from its own record.

use aim_storage::process_record::Record;

use std::sync::atomic::{AtomicI32, AtomicPtr, AtomicU8, AtomicU64, Ordering::*};

use super::procfs::StackInfo;

/// Local thread slots, independent of the namespace-wide task IDs.
pub(super) const SLOTS: usize = 2048;
/// Then slots for threads that run as processes of their own.
const FOREIGN: usize = 16;
/// Offset of the string pages in the record.
const STRINGS: u64 = 128 << 10;
const PAGE: u64 = super::mem::PAGE;

#[repr(C)]
struct Header {
    /// Guest address and length of the string pages.
    lo: AtomicU64,
    len: AtomicU64,
    args: [AtomicU64; 2],
    env: [AtomicU64; 2],
    /// The thread group of a process that is another's thread, else 0.
    tgid: AtomicU64,
    oom_score_adj: AtomicI32,
    oom_score_adj_min: AtomicI32,
    /// `total_vm`, `data_vm` and `hiwater_vm` in bytes (`vm_account`).
    vm: [AtomicU64; 3],
    /// The Linux signal that killed the process, when it exited 128 + it
    /// because Darwin cannot carry it; else 0.
    fatal: AtomicI32,
    /// Not 0 once the process began to exit.
    exiting: AtomicI32,
}

#[repr(C)]
struct Slot {
    /// 0 for a free slot.
    tid: AtomicI32,
    /// The tracer's pid, or 0.
    tracer: AtomicI32,
    host: AtomicU64,
    name: [AtomicU8; 16],
}

#[repr(C)]
struct Table {
    header: Header,
    slots: [Slot; SLOTS + FOREIGN],
}

const TABLE: usize = std::mem::size_of::<Table>();
const HEADER: usize = std::mem::size_of::<Header>();
const SLOT: usize = std::mem::size_of::<Slot>();
const _: () = assert!(TABLE as u64 <= STRINGS && STRINGS % PAGE == 0);

/// This process's table, mapped from its record.
static OWN: AtomicPtr<Table> = AtomicPtr::new(std::ptr::null_mut());

pub(super) fn restore_native_record(reader: &mut super::fork_state::Reader) -> Result<(), i32> {
    let old = OWN.load(Acquire);
    MAPPED[1].store(0, Relaxed);
    // A process forked by a private-files thread starts a new group.
    // Do not update the still-mapped parent record.
    TGID.store(0, Relaxed);
    super::procfs::fork_restore(reader);
    if OWN.load(Acquire) == old || MAPPED[1].load(Relaxed) == 0 {
        return Err(crate::errno::EIO);
    }
    // init published the sole inherited thread into the new table.
    gone(super::thread::gettid() as i32);
    Ok(())
}
/// This process's `oom_score_adj` and `oom_score_adj_min` while it has no
/// record (outside a pid namespace, or before its first stack is noted).
static OOM: [AtomicI32; 2] = [const { AtomicI32::new(0) }; 2];
/// The process this one is a thread of, or 0, whether or not it has a
/// record.
static TGID: AtomicI32 = AtomicI32::new(0);
/// Offset of `oom_score_adj` in the header; `oom_score_adj_min` follows.
const OOM_AT: u64 = 56;
const _: () = assert!(std::mem::offset_of!(Header, oom_score_adj) as u64 == OOM_AT);
/// This process's memory totals while it has no record.
static VM: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];
/// Offset of the memory totals in the header.
const VM_AT: u64 = 64;
const _: () = assert!(std::mem::offset_of!(Header, vm) as u64 == VM_AT);
/// Offset of the fatal signal in the header.
const FATAL_AT: u64 = 88;
const _: () = assert!(std::mem::offset_of!(Header, fatal) as u64 == FATAL_AT);
/// Offset of the exit mark in the header.
const EXITING_AT: u64 = 92;
const _: () = assert!(std::mem::offset_of!(Header, exiting) as u64 == EXITING_AT);

/// The string pages mapped from the record: start and end.
static MAPPED: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// Make this process's record for the program whose stack is `s`, when the
/// process belongs to a pid namespace, replacing the one it had before
/// execve (or a process of the same pid left).
pub fn init(s: &StackInfo) {
    let Some(dir) = super::cred::by_pid_dir() else {
        return;
    };
    let spans = [s.args, s.env].into_iter().filter(|(a, b)| b > a);
    let lo = spans.clone().map(|(a, _)| a).min().unwrap_or(0) & !(PAGE - 1);
    let hi = spans
        .map(|(_, b)| b)
        .max()
        .unwrap_or(0)
        .next_multiple_of(PAGE);
    let (lo, hi) = if lo >= s.lo && hi <= s.hi && hi > lo {
        (lo, hi)
    } else {
        (0, 0)
    };
    let Ok(record) = Record::reserve(dir, STRINGS + (hi - lo)) else {
        return;
    };

    let strings: &[u8] = if hi > lo {
        // SAFETY: the string pages are this process's stack.
        unsafe { std::slice::from_raw_parts(lo as *const u8, (hi - lo) as usize) }
    } else {
        &[]
    };
    if record.write(STRINGS, strings).is_err() {
        return;
    }
    let Some(addr) = crate::patch::vm::alias(
        record.address(),
        STRINGS,
        None,
        libc::PROT_READ | libc::PROT_WRITE,
    ) else {
        return;
    };
    let table = addr as *mut Table;
    // SAFETY: just mapped, for the life of the record.
    let t = unsafe { &*(table as *const Table) };
    let h = &t.header;
    // The values the process had (Linux keeps the signal struct across
    // execve).
    let [adj, min] = oom();
    h.oom_score_adj.store(adj, Relaxed);
    h.oom_score_adj_min.store(min, Relaxed);
    for (slot, value) in h.vm.iter().zip(&VM) {
        slot.store(value.load(Relaxed), Relaxed);
    }
    h.tgid.store(TGID.load(Relaxed) as u64, Relaxed);
    for (slot, v) in [&h.lo, &h.len, &h.args[0], &h.args[1], &h.env[0], &h.env[1]]
        .into_iter()
        .zip([lo, hi - lo, s.args.0, s.args.1, s.env.0, s.env.1])
    {
        slot.store(v, Relaxed);
    }
    let old = OWN.swap(table.cast(), AcqRel);
    if !old.is_null() {
        // SAFETY: the previous program's table, no longer reachable.
        unsafe { libc::munmap(old.cast(), STRINGS as usize) };
    }
    super::thread::publish_threads();
    // SAFETY: replacing the string pages of our own stack with the same
    // bytes, from the record; no other thread runs yet.
    let mapped =
        hi == lo || super::mem::remap_known_shared(lo, record.address() + STRINGS, hi - lo).is_ok();
    if mapped {
        MAPPED[0].store(lo, Relaxed);
        MAPPED[1].store(hi, Relaxed);
    }
    if let Err(error) = record.publish() {
        crate::diag!("process record publication: {error}");
    }
}

/// This process's `oom_score_adj` and `oom_score_adj_min`: from its record
/// (where another process's write lands), else as last set here.
pub fn oom() -> [i32; 2] {
    let t = OWN.load(Acquire);
    if t.is_null() {
        return [OOM[0].load(Relaxed), OOM[1].load(Relaxed)];
    }
    // SAFETY: our own table, mapped for the life of the record.
    let h = unsafe { &(*t).header };
    [
        h.oom_score_adj.load(Relaxed),
        h.oom_score_adj_min.load(Relaxed),
    ]
}

/// Set this process's `oom_score_adj` and `oom_score_adj_min` (start-up,
/// fork, or a write of its own).
pub fn set_oom(values: [i32; 2]) {
    OOM[0].store(values[0], Relaxed);
    OOM[1].store(values[1], Relaxed);
    let t = OWN.load(Acquire);
    if !t.is_null() {
        // SAFETY: our own table, mapped for the life of the record.
        let h = unsafe { &(*t).header };
        h.oom_score_adj.store(values[0], Relaxed);
        h.oom_score_adj_min.store(values[1], Relaxed);
    }
}

/// Show this process's `total_vm`, `data_vm` and `hiwater_vm` (bytes) to
/// the others.
pub fn set_vm(values: [u64; 3]) {
    for (slot, value) in VM.iter().zip(values) {
        slot.store(value, Relaxed);
    }
    let t = OWN.load(Acquire);
    if !t.is_null() {
        // SAFETY: our own table, mapped for the life of the record.
        let h = unsafe { &(*t).header };
        for (slot, value) in h.vm.iter().zip(values) {
            slot.store(value, Relaxed);
        }
    }
}

/// The `total_vm`, `data_vm` and `hiwater_vm` of process `pid`, this one's
/// as last set; none without a record.
pub fn vm_of(pid: i32) -> Option<[u64; 3]> {
    // SAFETY: trivial.
    if pid == unsafe { libc::getpid() } {
        return Some(VM.each_ref().map(|value| value.load(Relaxed)));
    }
    let b = read_at(&open(pid)?, VM_AT, 24);
    (b.len() == 24).then(|| [u64_at(&b, 0), u64_at(&b, 8), u64_at(&b, 16)])
}

/// The `oom_score_adj` and `oom_score_adj_min` of process `pid`; none
/// without a record.
pub fn oom_of(pid: i32) -> Option<[i32; 2]> {
    let b = read_at(&open(pid)?, OOM_AT, 8);
    let at = |i: usize| {
        b.get(i..i + 4)
            .map(|w| i32::from_le_bytes(w.try_into().unwrap()))
    };
    Some([at(0)?, at(4)?])
}

/// Write the `oom_score_adj` and `oom_score_adj_min` of process `pid` into
/// its record, which it maps shared; false without a record.
pub fn set_oom_of(pid: i32, values: [i32; 2]) -> bool {
    let Some(f) = open(pid) else {
        return false;
    };
    let mut b = [0u8; 8];
    b[..4].copy_from_slice(&values[0].to_le_bytes());
    b[4..].copy_from_slice(&values[1].to_le_bytes());
    f.write(OOM_AT, &b).is_ok()
}

/// Record that this process dies of Linux signal `sig`, which Darwin
/// cannot carry, by exiting 128 + `sig`.
pub fn set_fatal(sig: i32) {
    if let Some(t) = table() {
        t.header.fatal.store(sig, SeqCst);
    }
}

/// The Linux signal that killed process `pid` by its exit, if it recorded
/// one.
pub fn fatal_of(pid: i32) -> Option<i32> {
    let b = read_at(&open(pid)?, FATAL_AT, 4);
    let sig = i32::from_le_bytes(b.get(..4)?.try_into().unwrap());
    (sig != 0).then_some(sig)
}

/// Record that this process began to exit; async-signal-safe.
pub fn set_exiting() {
    if let Some(t) = table() {
        t.header.exiting.store(1, SeqCst);
    }
}

/// Whether process `pid` began to exit, or left the namespace since.
pub fn exiting(pid: i32) -> bool {
    match open(pid) {
        Some(record) => read_at(&record, EXITING_AT, 4).iter().any(|&b| b != 0),
        None => !super::pidns::contains(pid),
    }
}

/// Whether the mapping at `addr` is the string pages, which a fork copies.
pub fn is_strings(addr: u64) -> bool {
    (MAPPED[0].load(Relaxed)..MAPPED[1].load(Relaxed)).contains(&addr)
}

fn table() -> Option<&'static Table> {
    // SAFETY: mapped for the life of the process (or until execve, which
    // runs on the only thread).
    unsafe { OWN.load(Acquire).as_ref() }
}

fn slot(tid: i32) -> Option<&'static Slot> {
    let t = table()?;
    t.slots.iter().find(|s| s.tid.load(Acquire) == tid)
}

/// Process `tid` is a thread of this one, named `name` (a fork's own-files
/// thread); false when all slots for such are taken.
pub fn foreign(tid: i32, name: &[u8; 16]) -> bool {
    let Some(t) = table() else {
        return false;
    };
    let Some(s) = t.slots[SLOTS..]
        .iter()
        .find(|s| s.tid.compare_exchange(0, tid, AcqRel, Relaxed).is_ok())
    else {
        return false;
    };
    for (d, &b) in s.name.iter().zip(name) {
        d.store(b, Relaxed);
    }
    true
}

/// This process's threads that are processes of their own.
pub fn foreign_tids() -> Vec<i32> {
    table().map_or(Vec::new(), |t| {
        t.slots[SLOTS..]
            .iter()
            .map(|s| s.tid.load(Acquire))
            .filter(|&tid| tid != 0)
            .collect()
    })
}

/// This process is a thread of process `tgid`.
pub fn set_tgid(tgid: i32) {
    TGID.store(tgid, Relaxed);
    crate::context::set_thread_group(tgid);
    if let Some(t) = table() {
        t.header.tgid.store(tgid as u64, Relaxed);
    }
}

/// Thread `tid` is traced by `tracer` (0: no longer).
pub fn traced(tid: i32, tracer: i32) {
    if let Some(s) = slot(tid) {
        s.tracer.store(tracer, Relaxed);
    }
}

/// Thread `tid` exists, named `name`, on host thread `host` (0 until it
/// runs).
pub fn thread(tid: i32, host: u64, name: &[u8; 16]) {
    // Called under the thread table lock, including when republishing at
    // exec: a new local slot cannot be claimed by two threads concurrently.
    if let Some(s) = slot(tid).or_else(|| {
        table()?.slots[..SLOTS]
            .iter()
            .find(|s| s.tid.load(Acquire) == 0)
    }) {
        s.host.store(host, Relaxed);
        for (d, &b) in s.name.iter().zip(name) {
            d.store(b, Relaxed);
        }
        s.tid.store(tid, Release);
    }
}

pub fn running(tid: i32, host: u64) {
    if let Some(s) = slot(tid) {
        s.host.store(host, Relaxed);
    }
}

pub fn named(tid: i32, name: &[u8; 16]) {
    if let Some(s) = slot(tid) {
        for (d, &b) in s.name.iter().zip(name) {
            d.store(b, Relaxed);
        }
    }
}

pub fn gone(tid: i32) {
    if let Some(s) = slot(tid) {
        s.tracer.store(0, Relaxed);
        s.tid.store(0, Release);
    }
}

/// The process `pid` is gone: drop its record, its agent's socket and the
/// signals posted to it.
pub fn forget(pid: i32) {
    if let Some(dir) = super::cred::by_pid_dir()
        && let Err(e) = aim_storage::process_record::retire(dir, pid)
    {
        crate::diag!("process record retirement: {e}");
    }
    for path in [
        super::ptrace::socket_path(pid),
        super::ptrace::posted_path(pid),
    ]
    .into_iter()
    .flatten()
    {
        let _ = std::fs::remove_file(path);
    }
}

/// A thread of another process.
pub struct ThreadInfo {
    pub tid: i32,
    /// Host thread id (`pthread_threadid_np`), 0 until it runs.
    pub host: u64,
    pub name: [u8; 16],
    /// The tracer's pid, or 0.
    pub tracer: i32,
}

fn open(pid: i32) -> Option<Record> {
    Record::open(super::cred::by_pid_dir()?, pid).ok()
}

fn read_at(f: &Record, off: u64, len: usize) -> Vec<u8> {
    let len = len.min(f.length().saturating_sub(off) as usize);
    if len == 0 {
        return Vec::new();
    }
    let mut v = vec![0u8; len];
    if f.read(off, &mut v).is_err() {
        v.clear();
    }
    v
}

fn u64_at(b: &[u8], i: usize) -> u64 {
    b.get(i..i + 8)
        .map_or(0, |w| u64::from_le_bytes(w.try_into().unwrap()))
}

fn thread_slots(b: &[u8]) -> impl Iterator<Item = ThreadInfo> + '_ {
    b.chunks_exact(SLOT).filter_map(|s| {
        let tid = i32::from_le_bytes(s[..4].try_into().unwrap());
        (tid != 0).then(|| ThreadInfo {
            tid,
            host: u64_at(s, 8),
            name: s[16..32].try_into().unwrap(),
            tracer: i32::from_le_bytes(s[4..8].try_into().unwrap()),
        })
    })
}

/// Most single-thread queries find the leader near the start. Keep
/// enumeration and sorting for callers that actually need every thread.
pub fn thread_info(pid: i32, tid: i32) -> Option<ThreadInfo> {
    let f = open(pid)?;
    const FIRST: usize = 64 * SLOT;
    let first = read_at(&f, HEADER as u64, FIRST);
    if let Some(info) = thread_slots(&first).find(|t| t.tid == tid) {
        return Some(info);
    }
    let rest = read_at(
        &f,
        (HEADER + FIRST) as u64,
        (SLOTS + FOREIGN) * SLOT - FIRST,
    );
    thread_slots(&rest).find(|t| t.tid == tid)
}

/// The threads of process `pid`, by tid; none without a record.
pub fn threads(pid: i32) -> Option<Vec<ThreadInfo>> {
    let f = open(pid)?;
    let b = read_at(&f, HEADER as u64, (SLOTS + FOREIGN) * SLOT);
    let mut v: Vec<_> = thread_slots(&b).collect();
    v.sort_unstable_by_key(|t| t.tid);
    Some(v)
}

/// This process's thread group: another process when it is one of its
/// threads, else none.
pub fn own_tgid() -> Option<i32> {
    match TGID.load(Relaxed) {
        0 => None,
        g => Some(g),
    }
}

/// The thread group of process `pid`: another process when `pid` is one of
/// its threads, else `pid`.
pub fn tgid(pid: i32) -> i32 {
    let h = open(pid).map(|f| read_at(&f, 0, HEADER));
    match h.map_or(0, |h| u64_at(&h, 48)) {
        0 => pid,
        g => g as i32,
    }
}

/// The command line of process `pid`, read from its string pages as
/// Linux reads it from its memory; none without a record.
pub fn cmdline(pid: i32) -> Option<Vec<u8>> {
    let f = open(pid)?;
    let h = read_at(&f, 0, HEADER);
    let (lo, len) = (u64_at(&h, 0), u64_at(&h, 8));
    let args = (u64_at(&h, 16), u64_at(&h, 24));
    let env = (u64_at(&h, 32), u64_at(&h, 40));
    let read = |a: u64, b: u64| {
        let (a, b) = (a.max(lo), b.min(lo + len));
        if b > a {
            read_at(&f, STRINGS + a - lo, (b - a) as usize)
        } else {
            Vec::new()
        }
    };
    Some(super::procfs::linux_cmdline(args, env, read))
}
