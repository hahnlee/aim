//! `/proc` and `/sys`, synthesized from Darwin state (after FreeBSD's
//! linprocfs/linsysfs, BSD-2-Clause).
//!
//! - Files are generated when opened and handed to the guest as an unlinked
//!   temporary file, so reads, seeks and fstat behave like a regular file.
//! - Directories are directory streams with fixed entries (see `dir`).
//! - Values init wrote under `<runtime>/kernfs/...`
//!   (`docs/guest-init-contract.md` section 7) take precedence over the
//!   synthesized ones and may be rewritten by the guest, but for sysfs's
//!   device trees, which hold only the modeled devices (`device_tree`).
//! - `/proc/<pid>` for another process is read from Darwin's process info,
//!   the process's record (`procrec`: threads, names, tracers, command
//!   line) and its agent (`ptrace`: memory maps and fds).

use parking_lot::RwLock;
use std::ffi::CString;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use super::dir::{self, DirStream, Entry};
use super::fdtab::{self, Kind};
use super::vmmap;
use crate::cache::FileStat;
use crate::errno::{self, EACCES, ENOENT, Errno};
use crate::vfs::{self, Area};

/// What a synthesized path is.
pub enum Node {
    File(Vec<u8>),
    NetTable(String),
    Mem(i32),
    MountTable {
        host_pid: i32,
        info: bool,
    },
    Dir(Vec<Entry>),
    Link(String),
    /// Another process's node the caller may not read
    /// (PTRACE_MODE_READ_FSCREDS): with the mode `stat` shows, else
    /// refused at lookup (`proc_fd_permission` on the `fd` directory).
    Denied(Option<u32>),
}

/// The main thread's stack and argument areas, recorded by the loader.
#[derive(Clone, Copy, Default)]
pub struct StackInfo {
    pub lo: u64,
    pub hi: u64,
    pub start_stack: u64,
    pub args: (u64, u64),
    pub env: (u64, u64),
}

/// The current program's; replaced when the process execs in place.
static STACK: RwLock<Option<StackInfo>> = RwLock::new(None);

/// Note the program's stack and make the process's record of it
/// (`procrec`).
pub fn note_stack(s: StackInfo) {
    *STACK.write() = Some(s);
    super::procrec::init(&s);
}

fn stack() -> Option<StackInfo> {
    *STACK.read()
}

/// Fork: the main thread's stack areas (the child's memory has them at
/// the same addresses).
/// Fork, before the child is spawned: the pool stays with this process,
/// so its hidden fds go before the child inherits the fd table.
pub(super) fn fork_prepare() {
    POOL.drain();
    CONTROL_WRITERS.drain();
}

pub(super) fn fork_save(w: &mut super::fork_state::Writer) {
    w.opt(stack(), |w, s| {
        for v in [
            s.lo,
            s.hi,
            s.start_stack,
            s.args.0,
            s.args.1,
            s.env.0,
            s.env.1,
        ] {
            w.u64(v);
        }
    });
}

pub(super) fn fork_restore(r: &mut super::fork_state::Reader) {
    if let Some(v) = r.opt(|r| [(); 7].map(|_| r.u64())) {
        note_stack(StackInfo {
            lo: v[0],
            hi: v[1],
            start_stack: v[2],
            args: (v[3], v[4]),
            env: (v[5], v[6]),
        });
    }
}

fn pid() -> i32 {
    super::process::getpid() as i32
}

/// Guest path of an open host fd.
pub fn fd_guest_path(fd: i32) -> Result<String, Errno> {
    fd_guest_path_known(fd, None)
}

/// A pinned mapping already has both the file identity and the host path.
pub(super) fn fd_guest_path_known(
    fd: i32,
    known: Option<(&FileStat, &Path)>,
) -> Result<String, Errno> {
    if let Some(host) = super::control::path(fd)? {
        return vfs::guest_path_of_host(&host).ok_or(ENOENT);
    }
    if let Some(Kind::TracePipe(open)) = fdtab::get(fd) {
        return Ok(open.path.clone());
    }
    if let Some(reference) = fdtab::character_reference(fd) {
        reference
            .stat(fd)
            .map_err(|error| errno::from_darwin(error.raw_os_error().unwrap_or(libc::EIO)))?;
        return Ok(reference.guest);
    }
    backing_path(fd, known.map(|(key, _)| key), known.map(|(_, path)| path))
}

fn backing_path(fd: i32, key: Option<&FileStat>, known: Option<&Path>) -> Result<String, Errno> {
    if let Some(Kind::ProcMem(open)) = fdtab::get(fd) {
        return Ok(format!("/proc/{}/mem", open.guest_pid));
    }
    let translated = match key {
        Some(key) => crate::xrt::original_guest_path_for(key),
        None => crate::xrt::original_guest_path(fd),
    };
    if let Some(p) = translated {
        return Ok(p);
    }
    let path;
    let host = match known {
        Some(host) => host,
        None => {
            path = crate::xrt::fd_path(fd).ok_or_else(errno::last)?;
            &path
        }
    };
    let text = host.to_string_lossy();
    Ok(vfs::guest_path_of_host(Path::new(text.as_ref())).unwrap_or_else(|| text.into_owned()))
}

/// Target of `/proc/self/fd/N`.
pub(super) fn fd_link(fd: i32) -> Option<String> {
    if !fdtab::visible(fd) {
        return None;
    }
    if let Some(Kind::TracePipe(open)) = fdtab::get(fd) {
        return Some(open.path.clone());
    }
    if fdtab::path_reference(fd).is_some() || super::control::path(fd).transpose().is_some() {
        return fd_guest_path(fd).ok();
    }
    if let Some((inode, _)) = super::net::proc_socket_identity(fd) {
        return Some(format!("socket:[{inode}]"));
    }
    if let Some(n) = fdtab::anon_name(fd) {
        return Some(n);
    }
    // A synthesized /proc or /sys directory: its host fd is the root.
    if let Some(p) = super::dir::synthesized_path(fd) {
        return Some(p);
    }
    // The translation lookup and the special inode checks share one fstat.
    let (key, st) = crate::cache::FileStat::of_fd(fd).ok()?;
    if let Some(n) = super::memfd::fd_link(fd, &st) {
        return Some(n);
    }
    if let Some(n) = super::ashmem::link_name(&st) {
        return Some(n);
    }
    if let Some(n) = super::dma_heap::link_name(fd, &st) {
        return Some(n);
    }
    match st.st_mode & libc::S_IFMT {
        libc::S_IFSOCK => return Some(format!("socket:[{}]", st.st_ino)),
        libc::S_IFIFO => return Some(format!("pipe:[{}]", st.st_ino)),
        _ => {}
    }
    let path = backing_path(fd, Some(&key), None).ok()?;
    super::tmpfile::fd_link(&path, &st).or(Some(path))
}

// ---- process information ---------------------------------------------------

fn task_info(pid: i32) -> Option<libc::proc_taskallinfo> {
    let mut t: libc::proc_taskallinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_taskallinfo>() as i32;
    // SAFETY: proc_pidinfo writes at most `size` bytes.
    let n = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTASKALLINFO,
            0,
            (&mut t as *mut libc::proc_taskallinfo).cast(),
            size,
        )
    };
    (n == size).then_some(t)
}

/// argv of a host process running `linux-run`, without its own options.
fn host_argv(pid: i32) -> Vec<Vec<u8>> {
    let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid];
    let mut buf = vec![0u8; 256 << 10];
    let mut len = buf.len();
    // SAFETY: sysctl into our buffer.
    if unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            3,
            buf.as_mut_ptr().cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    } < 0
        || len < 4
    {
        return Vec::new();
    }
    let argc = i32::from_le_bytes(buf[..4].try_into().unwrap()) as usize;
    let mut rest = &buf[4..len];
    // exec path, then NUL padding, then argv.
    let skip = rest.iter().position(|&c| c == 0).unwrap_or(rest.len());
    rest = &rest[skip..];
    let start = rest.iter().position(|&c| c != 0).unwrap_or(rest.len());
    rest = &rest[start..];
    let argv: Vec<Vec<u8>> = rest
        .split(|&c| c == 0)
        .take(argc)
        .map(<[u8]>::to_vec)
        .collect();
    guest_argv(argv)
}

/// A `linux-run` command line's guest program and arguments, after its
/// own options (`src/bin/linux-run.rs`); any other argv as it is.
fn guest_argv(argv: Vec<Vec<u8>>) -> Vec<Vec<u8>> {
    if !argv.first().is_some_and(|a| a.ends_with(b"linux-run")) {
        return argv;
    }
    let mut i = 1;
    while i < argv.len() && argv[i].starts_with(b"--") {
        let takes_value = !matches!(
            &argv[i][..],
            b"--trace" | b"--inherit-env" | b"--stdio-null" | b"--no-cache"
        );
        i += if takes_value { 2 } else { 1 };
    }
    argv[i.min(argv.len())..].to_vec()
}

fn read_guest(lo: u64, hi: u64) -> Vec<u8> {
    let mut v = vec![0u8; hi.saturating_sub(lo) as usize];
    let mut got = 0u64;
    // SAFETY: a fault-safe copy from our own task.
    unsafe {
        mach_vm_read_overwrite(
            mach_task_self_,
            lo,
            v.len() as u64,
            v.as_mut_ptr() as u64,
            &mut got,
        )
    };
    v.truncate(got as usize);
    v
}

unsafe extern "C" {
    static mach_task_self_: libc::mach_port_t;
    fn mach_vm_read_overwrite(t: libc::mach_port_t, a: u64, s: u64, d: u64, o: *mut u64) -> i32;
}

/// A command line as Linux's `get_mm_cmdline` reads it from the memory
/// `read` reads: the argument area `args`; or, when its last byte is no
/// longer NUL (setproctitle(3) wrote past argv, into the environment area
/// `env` if that follows), the title from the start up to its first NUL,
/// within the two areas and a page.
pub(super) fn linux_cmdline(
    args: (u64, u64),
    env: (u64, u64),
    read: impl Fn(u64, u64) -> Vec<u8>,
) -> Vec<u8> {
    let (lo, hi) = args;
    if hi <= lo || read(hi - 1, hi).first().is_none_or(|&c| c == 0) {
        return read(lo, hi);
    }
    let end = if env.0 == hi && env.1 >= env.0 {
        env.1
    } else {
        hi
    };
    let mut title = read(lo, end.min(lo + super::mem::PAGE));
    if let Some(n) = title.iter().position(|&c| c == 0) {
        title.truncate(n + 1);
    }
    title
}

fn cmdline(p: i32) -> Vec<u8> {
    if p == pid()
        && let Some(s) = stack()
    {
        return linux_cmdline(s.args, s.env, read_guest);
    }
    if let Some(c) = super::procrec::cmdline(p) {
        return c;
    }
    let mut out = Vec::new();
    for a in host_argv(p) {
        out.extend_from_slice(&a);
        out.push(0);
    }
    out
}

/// This process's `comm`.
pub(super) fn own_comm() -> String {
    comm(pid())
}

/// The `comm` of process `p`: its main thread's.
fn comm(p: i32) -> String {
    if let Some(n) = thread_comm(p, p) {
        return n;
    }
    let argv0 = if p == pid() {
        super::process::exe_guest_path()
    } else {
        host_argv(p)
            .first()
            .map(|a| String::from_utf8_lossy(a).into_owned())
            .unwrap_or_default()
    };
    let base = argv0.rsplit('/').next().unwrap_or("").to_string();
    base.chars().take(15).collect()
}

/// When the host booted on the wall clock (CLOCK_REALTIME minus
/// CLOCK_BOOTTIME), as (seconds, microseconds).
fn boot_time() -> (i64, i64) {
    use super::clock::Base;
    let ns = Base::Realtime.now() - Base::Boottime.now();
    (
        (ns / 1_000_000_000) as i64,
        (ns % 1_000_000_000 / 1000) as i64,
    )
}

fn now() -> f64 {
    let mut tv = libc::timeval {
        tv_sec: 0,
        tv_usec: 0,
    };
    // SAFETY: local timeval.
    unsafe { libc::gettimeofday(&mut tv, std::ptr::null_mut()) };
    tv.tv_sec as f64 + tv.tv_usec as f64 / 1e6
}

pub(crate) static CPU: aim_hostcall::HostModule = aim_hostcall::HostModule {
    id: aim_hostcall::module::CPU,
    name: "cpu",
    version: aim_hostcall::cpu::VERSION,
    call: cpu_call,
};

unsafe fn cpu_call(func: u32, args: u64, len: u64) -> i64 {
    let name = match func {
        aim_hostcall::cpu::FN_POSSIBLE => "/sys/devices/system/cpu/possible",
        aim_hostcall::cpu::FN_ONLINE => "/sys/devices/system/cpu/online",
        _ => return -(errno::ENOSYS as i64),
    };
    if args != 0 || len != 0 {
        return -(errno::EINVAL as i64);
    }
    // Only replace the synthesized cpu_range() file. Keep bionic's
    // fopen fallback for redirected mounts and exhausted fd tables.
    let id = super::cred::current();
    let path = vfs::resolve_checked(vfs::LINUX_AT_FDCWD, name.as_bytes(), true, |dir, stat| {
        super::attrs::search(dir, &id, super::attrs::FS, stat)
    });
    if path.is_ok_and(|r| r.area == Area::Kernfs && r.guest == name)
        && vfs::fuse_route(name).is_none()
        && fdtab::check_capacity().is_ok()
    {
        ncpu() as i64
    } else {
        -(errno::ENOSYS as i64)
    }
}

fn ncpu() -> usize {
    std::thread::available_parallelism().map_or(1, |n| n.get())
}

const TICKS: u64 = 100;

/// `PROC_PIDTHREADID64INFO` (sys/proc_info.h): a thread by its host id.
const PROC_PIDTHREADID64INFO: i32 = 15;

pub(super) fn host_thread_info(p: i32, host: u64) -> Option<libc::proc_threadinfo> {
    let mut ti: libc::proc_threadinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_threadinfo>() as i32;
    // SAFETY: proc_pidinfo writes at most `size` bytes.
    let n = unsafe {
        libc::proc_pidinfo(
            p,
            PROC_PIDTHREADID64INFO,
            host,
            (&mut ti as *mut libc::proc_threadinfo).cast(),
            size,
        )
    };
    (n == size).then_some(ti)
}

/// User and system CPU time of thread `tid` of process `p`, in
/// nanoseconds, and its state, from its host thread.
fn thread_times(p: i32, tid: i32) -> Option<(u64, u64, char)> {
    let host = if p == pid() {
        super::thread::host_thread_id(tid)?
    } else {
        super::procrec::thread_info(p, tid)?.host
    };
    let Some(ti) = host_thread_info(p, host) else {
        return Some((0, 0, 'S'));
    };
    // TH_STATE_* (mach/thread_info.h).
    let state = match ti.pth_run_state {
        1 => 'R',
        2 => 'T',
        4 => 'D',
        _ => 'S',
    };
    Some((ti.pth_user_time, ti.pth_system_time, state))
}

/// `/proc/<p>/stat`, or with `thread` its thread's
/// `/proc/<p>/task/<tid>/stat`: the thread's id, `comm`, state and CPU
/// times.
fn stat_line(p: i32, thread: Option<i32>) -> Option<String> {
    let t = task_info(p)?;
    let b = &t.pbsd;
    let ti = &t.ptinfo;
    let state = match b.pbi_status {
        2 => 'R',
        4 => 'T',
        5 => 'Z',
        _ => 'S',
    };
    let (boot, _) = boot_time();
    let start = (b.pbi_start_tvsec as i64 - boot).max(0) as u64 * TICKS
        + b.pbi_start_tvusec as u64 * TICKS / 1_000_000;
    let ns_to_ticks = |ns: u64| ns / (1_000_000_000 / TICKS);
    let s = if p == pid() {
        stack().unwrap_or_default()
    } else {
        StackInfo::default()
    };
    let rss_pages = ti.pti_resident_size / super::mem::PAGE;
    let (id, name, user, system, state) = match thread {
        Some(tid) => {
            let (user, system, state) = thread_times(p, tid).unwrap_or((0, 0, state));
            let name = thread_comm(p, tid).unwrap_or_else(|| comm(p));
            (tid, name, user, system, state)
        }
        None => (p, comm(p), ti.pti_total_user, ti.pti_total_system, state),
    };
    let id = super::pidns::guest_pid(id).ok()?;
    Some(format!(
        "{id} ({name}) {state} {} {} {} 0 -1 4194560 {} 0 {} 0 {} {} 0 0 20 {} {} 0 {start} {} {rss_pages} 18446744073709551615 0 0 {} 0 0 0 0 0 0 0 0 0 17 0 0 0 0 0 0 0 0 0 {} {} {} {} 0\n",
        super::process::linux_ppid(b.pbi_ppid as i32),
        super::pidns::id_in_ns(b.pbi_pgid as i32),
        super::pidns::id_in_ns(unsafe { libc::getsid(p) }),
        ti.pti_faults,
        ti.pti_pageins,
        ns_to_ticks(user),
        ns_to_ticks(system),
        b.pbi_nice,
        if p == pid() {
            tids(p).len() as i32
        } else {
            ti.pti_threadnum
        },
        vm(p, ti.pti_virtual_size)[0],
        s.start_stack,
        s.args.0,
        s.args.1,
        s.env.0,
        s.env.1,
    ))
}

/// The credential lines of `/proc/<p>/status`, from the process's
/// identity (another's from the process table).
fn cred_lines(p: i32) -> String {
    super::cred::proc_status(p)
}

/// Process `p`'s `total_vm`, `data_vm` and `hiwater_vm` in bytes, as the
/// layer counts its mappings; `host` for all three without a record.
fn vm(p: i32, host: u64) -> [u64; 3] {
    super::procrec::vm_of(p).unwrap_or([host; 3])
}

/// `/proc/<p>/status`, or with `thread` its thread's: the thread's `comm`
/// and id.
fn status(p: i32, thread: Option<i32>) -> Option<String> {
    let t = task_info(p)?;
    let state = match t.pbsd.pbi_status {
        2 => "R (running)",
        4 => "T (stopped)",
        5 => "Z (zombie)",
        _ => "S (sleeping)",
    };
    let kb = |b: u64| b / 1024;
    let n = ncpu();
    let tid = thread.unwrap_or(p);
    let (name, tracer) = if p == pid() {
        (thread_comm(p, tid), super::ptrace::tracer_of(tid))
    } else {
        super::procrec::thread_info(p, tid).map_or((None, 0), |t| (comm_name(t.name), t.tracer))
    };
    let guest_tgid = super::pidns::guest_pid(super::procrec::tgid(p)).ok()?;
    // task_mem: the guest's own mappings (Darwin's virtual size counts the
    // whole address space it reserved), Darwin's without a record.
    let [total, data, peak] = vm(p, t.ptinfo.pti_virtual_size);
    Some(format!(
        "Name:\t{}\nUmask:\t0022\nState:\t{state}\nTgid:\t{guest_tgid}\nNgid:\t0\nPid:\t{}\nPPid:\t{}\nTracerPid:\t{}\n\
         {}FDSize:\t256\n\
         VmPeak:\t{} kB\nVmSize:\t{} kB\nVmLck:\t0 kB\nVmPin:\t0 kB\nVmHWM:\t{} kB\nVmRSS:\t{} kB\n\
         RssAnon:\t{} kB\nRssFile:\t0 kB\nRssShmem:\t0 kB\nVmData:\t{} kB\nVmStk:\t8192 kB\nVmExe:\t0 kB\n\
         VmLib:\t0 kB\nVmPTE:\t0 kB\nVmSwap:\t0 kB\nThreads:\t{}\nSigQ:\t0/0\nSigPnd:\t0000000000000000\n\
         ShdPnd:\t0000000000000000\nSigBlk:\t0000000000000000\nSigIgn:\t0000000000000000\n\
         SigCgt:\t0000000000000000\nNoNewPrivs:\t0\nSeccomp:\t0\n\
         Cpus_allowed:\t{:x}\nCpus_allowed_list:\t0-{}\nvoluntary_ctxt_switches:\t{}\nnonvoluntary_ctxt_switches:\t0\n",
        name.unwrap_or_else(|| comm(p)),
        super::pidns::guest_pid(tid).ok()?,
        super::process::linux_ppid(t.pbsd.pbi_ppid as i32),
        super::pidns::guest_pid(tracer).ok()?,
        cred_lines(p),
        kb(peak),
        kb(total),
        kb(t.ptinfo.pti_resident_size),
        kb(t.ptinfo.pti_resident_size),
        kb(t.ptinfo.pti_resident_size),
        kb(data),
        if p == pid() {
            tids(p).len() as i32
        } else {
            t.ptinfo.pti_threadnum
        },
        (1u64 << n) - 1,
        n - 1,
        t.ptinfo.pti_csw,
    ))
}

/// In pages of the guest's page size (`AT_PAGESZ`), as `rss` in `stat`.
fn statm(p: i32) -> Option<String> {
    let t = task_info(p)?;
    let pg = |b: u64| b / super::mem::PAGE;
    Some(format!(
        "{} {} 0 0 0 {} 0\n",
        pg(t.ptinfo.pti_virtual_size),
        pg(t.ptinfo.pti_resident_size),
        pg(t.ptinfo.pti_resident_size)
    ))
}

/// A mapping as `maps` and `smaps` show it.
pub(super) struct Vma {
    pub region: vmmap::Region,
    /// Its `maps` line, with the newline.
    pub line: String,
    /// Its name in the line, if any.
    pub name: String,
    /// Mapped from a file of the guest.
    pub file: bool,
    /// A memfd's memory.
    pub shmem: bool,
}

/// Linux-format `/proc/self/maps` from the VM map.
pub(super) fn maps() -> String {
    vmas().into_iter().map(|v| v.line).collect()
}

/// This process's mappings, from the VM map.
pub(super) fn vmas() -> Vec<Vma> {
    // First-fit allocation concentrates small mappings near the arena base.
    vmas_with_probe(super::arena::LO + (1 << 30))
}

fn vmas_with_probe(probe: u64) -> Vec<Vma> {
    // Darwin returns a vnode path one region at a time. Walk the guest
    // arena while decoding the lower host mappings. Never split a mapping
    // and count its resident pages on both sides of the boundary.
    let split = super::arena::LO;
    if vmmap::info_at(split).is_none_or(|r| r.start < split) {
        return vmas_in(0, u64::MAX);
    }
    std::thread::scope(|scope| {
        let Ok(worker) = std::thread::Builder::new().spawn_scoped(scope, move || {
            let serial = || [vmmap::regions(split, u64::MAX).collect(), Vec::new()];
            let Some(r) = vmmap::info_at(probe).filter(|r| r.start < super::arena::HI) else {
                return serial();
            };
            let at = if r.start < probe { r.end } else { r.start };
            let Ok(tail) = std::thread::Builder::new()
                .spawn_scoped(scope, move || whole_regions(at, u64::MAX))
            else {
                return serial();
            };
            let head = whole_regions(split, at);
            match (head, tail.join().expect("upper VM map")) {
                (Some(head), Some(tail)) => [head, tail],
                _ => serial(),
            }
        }) else {
            return vmas_in(0, u64::MAX);
        };
        let upper = std::iter::once_with(|| worker.join().expect("guest VM map"))
            .flatten()
            .flatten();
        describe_regions(vmmap::regions(0, split).chain(upper))
    })
}

// A concurrent remap can move an entry across the chosen boundary.
// Darwin reports counts for the entire entry, so retry without the split.
fn whole_regions(mut lo: u64, hi: u64) -> Option<Vec<vmmap::Region>> {
    let mut regions = Vec::new();
    while lo < hi {
        let Some(r) = vmmap::region_at(lo) else { break };
        if r.start >= hi {
            break;
        }
        if r.start < lo || r.end <= lo || r.end > hi {
            return None;
        }
        lo = r.end;
        regions.push(r);
    }
    Some(regions)
}

/// This process's mappings in `[lo, hi)`, cut to it.
pub(super) fn vmas_in(lo: u64, hi: u64) -> Vec<Vma> {
    describe_regions(vmmap::regions(lo, hi))
}

fn describe_regions(regions: impl Iterator<Item = vmmap::Region>) -> Vec<Vma> {
    let paths = vfs::HostPathView::capture();
    let stack = stack().unwrap_or_default();
    let mut out = Vec::new();
    let mut regions = regions.peekable();
    while let Some(mut r) = regions.next() {
        // The string pages are the top of the stack, mapped from the
        // process record (`procrec`): one `[stack]` with the rest.
        if super::procrec::is_strings(r.start) {
            r.shared = false;
            r.file = None;
        }
        while let Some(n) = regions.next_if(|n| {
            n.start == r.end && n.prot == r.prot && super::procrec::is_strings(n.start)
        }) {
            r.end = n.end;
            r.usage.merge(&n.usage);
        }
        let prot = r.prot;
        let perms = [
            if prot & 1 != 0 { 'r' } else { '-' },
            if prot & 2 != 0 { 'w' } else { '-' },
            if prot & 4 != 0 { 'x' } else { '-' },
            if r.shared { 's' } else { 'p' },
        ];
        let (mut offset, mut dev, mut ino, mut name) = (0u64, 0u64, 0u64, String::new());
        // A host file outside the guest's view (linux-run, dyld, host
        // libraries, the process record) reads as anonymous memory: its
        // path is the Mac's, not a file of the guest.
        let shmem_file = r.file.as_ref().and_then(|(path, st)| {
            super::memfd::link_name(path, st.dev, st.ino)
                .or_else(|| super::ashmem::map_name(st.dev, st.ino))
        });
        let mut shmem = shmem_file.is_some();
        let guest_file = r.file.as_ref().and_then(|(path, st)| {
            shmem_file
                .or_else(|| crate::xrt::original_guest_path_for(st))
                .or_else(|| paths.as_ref().and_then(|view| view.guest_path(path)))
                .map(|n| (n, st.dev, st.ino))
        });
        if let Some((n, d, i)) = guest_file {
            // A fork child's copy of a private file mapping reports
            // offset 0 (`copies`).
            offset = super::copies::offset(r.start).unwrap_or(r.offset);
            dev = d;
            ino = i;
            name = n;
        } else if let Some((c, off)) = super::copies::find(r.start) {
            offset = off;
            dev = c.dev;
            ino = c.ino;
            name = c.guest;
        } else if r.start < stack.hi && stack.lo < r.end && prot != 0 {
            name = "[stack]".into();
        } else if let Some(n) = crate::vdso::name_of(r.start) {
            name = n.into();
        } else if let Some(n) = super::memfd::anon_name(r.start) {
            name = n;
            shmem = true;
        }
        let line = |r: &vmmap::Region, name: &str| {
            use std::fmt::Write;
            let mut line = String::with_capacity(80 + name.len());
            let [read, write, exec, sharing] = perms;
            write!(
                line,
                "{:08x}-{:08x} {read}{write}{exec}{sharing} {offset:08x} {:02x}:{:02x} {ino}",
                r.start,
                r.end,
                (dev >> 24) & 0xff,
                dev & 0xff_ffff
            )
            .unwrap();
            if !name.is_empty() {
                push_name(&mut line, name);
            }
            line.push('\n');
            line
        };
        // `get_vma_name`: an anonymous mapping that is no stack or vDSO
        // shows its name, and Linux's VMAs end where the name changes.
        let pieces = if name.is_empty() && !shmem {
            super::vma_names::pieces(r.start, r.end)
        } else {
            Vec::new()
        };
        if pieces.iter().all(|(_, _, n)| n.is_none()) {
            out.push(Vma {
                line: line(&r, &name),
                region: r,
                name,
                file: ino != 0,
                shmem,
            });
            continue;
        }
        let pages = (r.end - r.start) / super::mem::PAGE;
        for (start, end, n) in pieces {
            let piece = vmmap::Region {
                start,
                end,
                prot: r.prot,
                shared: r.shared,
                offset: r.offset,
                file: r.file.clone(),
                usage: r.usage.share((end - start) / super::mem::PAGE, pages),
            };
            let name = match n {
                Some(n) if r.shared => format!("[anon_shmem:{n}]"),
                Some(n) => format!("[anon:{n}]"),
                None => String::new(),
            };
            out.push(Vma {
                line: line(&piece, &name),
                region: piece,
                name,
                file: false,
                shmem: false,
            });
        }
    }
    out
}

/// A mapping's name after its `maps` line, from column 73 on.
pub(super) fn push_name(line: &mut String, name: &str) {
    line.extend(std::iter::repeat_n(
        ' ',
        73usize.saturating_sub(line.len()).max(1),
    ));
    line.push_str(name);
}

fn sysctl_u64(name: &str) -> u64 {
    let c = CString::new(name).unwrap();
    let mut v = 0u64;
    let mut len = 8usize;
    // SAFETY: sysctlbyname into a u64.
    unsafe {
        libc::sysctlbyname(
            c.as_ptr(),
            (&mut v as *mut u64).cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    v
}

fn sysctl_string(name: &str) -> String {
    let c = CString::new(name).unwrap();
    let mut buf = [0u8; 256];
    let mut len = buf.len();
    // SAFETY: sysctlbyname into our buffer.
    unsafe {
        libc::sysctlbyname(
            c.as_ptr(),
            buf.as_mut_ptr().cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    String::from_utf8_lossy(&buf[..len.min(buf.len())])
        .trim_end_matches('\0')
        .to_string()
}

unsafe extern "C" {
    fn mach_host_self() -> u32;
    fn host_statistics64(host: u32, flavor: i32, info: *mut i32, count: *mut u32) -> i32;
    fn host_processor_info(
        host: u32,
        flavor: i32,
        count: *mut u32,
        info: *mut *mut i32,
        n: *mut u32,
    ) -> i32;
    fn mach_vm_deallocate(t: libc::mach_port_t, a: u64, s: u64) -> i32;
}

fn meminfo() -> String {
    let total = sysctl_u64("hw.memsize");
    let page = 16384u64;
    // vm_statistics64: free, active, inactive, wire, ... (natural_t counts).
    let mut v = [0i32; 64];
    let mut count = 38u32;
    // SAFETY: HOST_VM_INFO64 (4) into a large enough buffer.
    unsafe { host_statistics64(mach_host_self(), 4, v.as_mut_ptr(), &mut count) };
    let pages = |i: usize| v[i] as u32 as u64 * page / 1024;
    let (free, active, inactive, wired) = (pages(0), pages(1), pages(2), pages(3));
    // external_page_count (file-backed) is word 34 of vm_statistics64.
    let cached = pages(34);
    let avail = aim_host_memory::available() / 1024;
    let kb = total / 1024;
    format!(
        "MemTotal:       {kb:>8} kB\nMemFree:        {free:>8} kB\nMemAvailable:   {avail:>8} kB\n\
         Buffers:               0 kB\nCached:         {cached:>8} kB\nSwapCached:            0 kB\n\
         Active:         {active:>8} kB\nInactive:       {inactive:>8} kB\nUnevictable:    {wired:>8} kB\n\
         Mlocked:               0 kB\nSwapTotal:             0 kB\nSwapFree:              0 kB\n\
         Dirty:                 0 kB\nWriteback:             0 kB\nAnonPages:      {active:>8} kB\n\
         Mapped:         {cached:>8} kB\nShmem:                 0 kB\nSlab:                  0 kB\n\
         SReclaimable:          0 kB\nSUnreclaim:            0 kB\nKernelStack:           0 kB\n\
         PageTables:            0 kB\nCommitLimit:    {kb:>8} kB\nCommitted_AS:   {:>8} kB\n\
         VmallocTotal:   {:>8} kB\nVmallocUsed:           0 kB\nVmallocChunk:          0 kB\n",
        kb - free,
        1u64 << 37,
    )
}

const HWCAP_NAMES: [&str; 32] = [
    "fp", "asimd", "evtstrm", "aes", "pmull", "sha1", "sha2", "crc32", "atomics", "fphp",
    "asimdhp", "cpuid", "asimdrdm", "jscvt", "fcma", "lrcpc", "dcpop", "sha3", "sm3", "sm4",
    "asimddp", "sha512", "sve", "asimdfhm", "dit", "uscat", "ilrcpc", "flagm", "ssbs", "sb",
    "paca", "pacg",
];
const HWCAP2_NAMES: [&str; 38] = [
    "dcpodp",
    "sve2",
    "sveaes",
    "svepmull",
    "svebitperm",
    "svesha3",
    "svesm4",
    "flagm2",
    "frint",
    "svei8mm",
    "svef32mm",
    "svef64mm",
    "svebf16",
    "i8mm",
    "bf16",
    "dgh",
    "rng",
    "bti",
    "mte",
    "ecv",
    "afp",
    "rpres",
    "mte3",
    "sme",
    "smei16i64",
    "smef64f64",
    "smei8i32",
    "smef16f32",
    "smeb16f32",
    "smef32f32",
    "smefa64",
    "wfxt",
    "ebf16",
    "sveebf16",
    "cssc",
    "rprfm",
    "sve2p1",
    "sme2",
];

fn cpuinfo() -> String {
    let (h, h2) = crate::hwcap::host_hwcaps();
    let mut feats: Vec<&str> = (0..32)
        .filter(|b| h & (1 << b) != 0)
        .map(|b| HWCAP_NAMES[b])
        .collect();
    feats.extend(
        (0..HWCAP2_NAMES.len())
            .filter(|b| h2 & (1 << b) != 0)
            .map(|b| HWCAP2_NAMES[b]),
    );
    let feats = feats.join(" ");
    let mut out = String::new();
    for i in 0..ncpu() {
        out.push_str(&format!(
            "processor\t: {i}\nBogoMIPS\t: 48.00\nFeatures\t: {feats}\nCPU implementer\t: 0x61\n\
             CPU architecture: 8\nCPU variant\t: 0x0\nCPU part\t: 0x000\nCPU revision\t: 0\n\n"
        ));
    }
    out
}

fn proc_stat() -> String {
    let mut n = 0u32;
    let mut info: *mut i32 = std::ptr::null_mut();
    let mut cnt = 0u32;
    // SAFETY: PROCESSOR_CPU_LOAD_INFO (2): per-CPU [user, system, idle, nice]
    // tick counts in a vm_allocated array we release below.
    let ok = unsafe { host_processor_info(mach_host_self(), 2, &mut n, &mut info, &mut cnt) } == 0;
    let mut cpus = Vec::new();
    if ok {
        for i in 0..n as usize {
            // SAFETY: n entries of 4 ints.
            let t = unsafe { std::slice::from_raw_parts(info.add(i * 4), 4) };
            cpus.push([
                t[0] as u32 as u64,
                t[3] as u32 as u64,
                t[1] as u32 as u64,
                t[2] as u32 as u64,
            ]);
        }
        // SAFETY: releasing the kernel's array.
        unsafe { mach_vm_deallocate(mach_task_self_, info as u64, cnt as u64 * 4) };
    }
    let mut total = [0u64; 4];
    for c in &cpus {
        for k in 0..4 {
            total[k] += c[k];
        }
    }
    let line = |name: &str, c: &[u64; 4]| {
        format!("{name} {} {} {} {} 0 0 0 0 0 0\n", c[0], c[1], c[2], c[3])
    };
    let mut out = line("cpu ", &total);
    for (i, c) in cpus.iter().enumerate() {
        out.push_str(&line(&format!("cpu{i}"), c));
    }
    out.push_str(&format!(
        "intr 0\nctxt 0\nbtime {}\nprocesses 0\nprocs_running 1\nprocs_blocked 0\nsoftirq 0\n",
        boot_time().0
    ));
    out
}

fn uptime() -> String {
    let (s, us) = boot_time();
    let up = now() - (s as f64 + us as f64 / 1e6);
    format!("{up:.2} {:.2}\n", up * ncpu() as f64 * 0.9)
}

/// `/proc/config.gz`: the configuration of the kernel the layer plays, as
/// libvintf's `RuntimeInfo` reads it (system_server's `Debug.isVmapStack`
/// aborts when it cannot). Options the layer does not provide are absent.
const KERNEL_CONFIG: &str = "\
# Linux/arm64 6.6.0 Kernel Configuration (aim-linux-abi)
CONFIG_ARM64=y
CONFIG_64BIT=y
CONFIG_MMU=y
CONFIG_SMP=y
CONFIG_ARM64_4K_PAGES=y
CONFIG_ANDROID_BINDER_IPC=y
CONFIG_ASHMEM=y
CONFIG_MEMFD_CREATE=y
CONFIG_BPF_SYSCALL=y
CONFIG_CGROUPS=y
CONFIG_INOTIFY_USER=y
CONFIG_EPOLL=y
CONFIG_EVENTFD=y
CONFIG_SIGNALFD=y
CONFIG_TIMERFD=y
CONFIG_FUTEX=y
CONFIG_POSIX_TIMERS=y
CONFIG_INPUT_EVDEV=y
CONFIG_UNIX=y
CONFIG_INET=y
CONFIG_IPV6=y
CONFIG_SECCOMP=y
CONFIG_SECCOMP_FILTER=y
CONFIG_SECURITY_SELINUX=y
CONFIG_VMAP_STACK=y
";

/// `data` as a gzip file of stored (uncompressed) deflate blocks.
fn gzip_stored(data: &[u8]) -> Vec<u8> {
    let mut out = vec![0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 3];
    let mut chunks = data.chunks(0xffff).peekable();
    if chunks.peek().is_none() {
        out.extend([1, 0, 0, 0xff, 0xff]);
    }
    while let Some(c) = chunks.next() {
        let len = c.len() as u16;
        out.push(chunks.peek().is_none() as u8);
        out.extend(len.to_le_bytes());
        out.extend((!len).to_le_bytes());
        out.extend(c);
    }
    let mut crc = !0u32;
    for &b in data {
        crc ^= b as u32;
        for _ in 0..8 {
            crc = (crc >> 1) ^ (0xedb8_8320 & (crc & 1).wrapping_neg());
        }
    }
    out.extend((!crc).to_le_bytes());
    out.extend((data.len() as u32).to_le_bytes());
    out
}

fn loadavg() -> String {
    let mut l = [0f64; 3];
    // SAFETY: three doubles.
    unsafe { libc::getloadavg(l.as_mut_ptr(), 3) };
    format!("{:.2} {:.2} {:.2} 1/1 {}\n", l[0], l[1], l[2], pid())
}

fn uuid(bytes: [u8; 16]) -> String {
    let h: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    format!(
        "{}-{}-{}-{}-{}\n",
        &h[..8],
        &h[8..12],
        &h[12..16],
        &h[16..20],
        &h[20..]
    )
}

fn random_uuid() -> String {
    let mut b = [0u8; 16];
    // SAFETY: local buffer.
    unsafe { libc::getentropy(b.as_mut_ptr().cast(), 16) };
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    uuid(b)
}

fn cpu_range() -> String {
    format!("0-{}\n", ncpu() - 1)
}

/// The processes `/proc` lists: the guest's pid namespace (`pidns`), not
/// the Mac's; every host process without one.
pub(super) fn pids() -> Vec<i32> {
    let mut v = match super::pidns::members() {
        Some(mut v) => {
            v.retain(|&p| task_info(p).is_some());
            v
        }
        // SAFETY: sizing call then a buffer of that size.
        None => unsafe {
            let n = libc::proc_listallpids(std::ptr::null_mut(), 0);
            let mut v = vec![0i32; n.max(0) as usize + 64];
            let n = libc::proc_listallpids(v.as_mut_ptr().cast(), (v.len() * 4) as i32);
            v.truncate(n.max(0) as usize);
            v
        },
    };
    v = v
        .into_iter()
        .filter_map(|host| super::pidns::guest_pid(host).ok())
        .collect();
    v.retain(|&p| p > 0);
    v.sort_unstable();
    v.dedup();
    v
}

/// The tids of process `p`: its guest threads, another process's from its
/// record.
pub(super) fn tids(p: i32) -> Vec<i32> {
    let t = if p == pid() {
        let mut t = super::thread::tids();
        t.extend(super::procrec::foreign_tids());
        t
    } else {
        super::procrec::threads(p).map_or(Vec::new(), |v| v.into_iter().map(|t| t.tid).collect())
    };
    if t.is_empty() { vec![p] } else { t }
}

pub(super) fn entries(names: &[(&str, u8)]) -> Vec<Entry> {
    names
        .iter()
        .map(|(n, t)| Entry::new(1, *t, n.as_bytes()))
        .collect()
}

const PID_ENTRIES: &[(&str, u8)] = &[
    ("attr", dir::DT_DIR),
    ("cgroup", dir::DT_REG),
    ("cmdline", dir::DT_REG),
    ("mem", dir::DT_REG),
    ("comm", dir::DT_REG),
    ("cwd", dir::DT_LNK),
    ("environ", dir::DT_REG),
    ("exe", dir::DT_LNK),
    ("fd", dir::DT_DIR),
    ("net", dir::DT_DIR),
    ("maps", dir::DT_REG),
    ("mountinfo", dir::DT_REG),
    ("mounts", dir::DT_REG),
    ("timerslack_ns", dir::DT_REG),
    ("oom_score_adj", dir::DT_REG),
    ("root", dir::DT_LNK),
    ("smaps", dir::DT_REG),
    ("smaps_rollup", dir::DT_REG),
    ("stat", dir::DT_REG),
    ("statm", dir::DT_REG),
    ("status", dir::DT_REG),
    ("task", dir::DT_DIR),
];

/// The persistent areas of the guest-init contract (docs/guest-init-contract.md,
/// section 2), which Android mounts from block devices; the other `rw` areas
/// are per boot, as tmpfs.
const BLOCK_MOUNTS: &[&str] = &["/data", "/metadata", "/cache"];

/// The mount table: the read-only image at `/` and the path map's areas.
/// Each is `(source, target, fstype, options)`.
fn mount_table(points: Vec<vfs::MountPoint>) -> Vec<(String, String, String, String)> {
    let blocks = block_hosts(&points);
    points
        .into_iter()
        .filter_map(|mp| mount_entry(mp, &blocks))
        .collect()
}

/// The hosts of the block areas, with their guest paths.
fn block_hosts(points: &[vfs::MountPoint]) -> Vec<(std::path::PathBuf, String)> {
    points
        .iter()
        .filter(|mp| {
            mp.area == vfs::Area::Writable
                && mp.source.is_none()
                && BLOCK_MOUNTS.contains(&mp.guest.as_str())
        })
        .map(|mp| (mp.host.clone(), mp.guest.clone()))
        .collect()
}

fn mount_entry(
    mp: vfs::MountPoint,
    blocks: &[(std::path::PathBuf, String)],
) -> Option<(String, String, String, String)> {
    let guest = mp.guest;
    // A cgroup v1 hierarchy: a `cgroup` filesystem with its controller
    // (`cgroup1_show_options`).
    if let Some(c) = mp
        .fstype
        .as_deref()
        .and_then(aim_storage::cgroup_v1::Controller::from_map_kind)
    {
        let options = format!("rw,nosuid,nodev,noexec,relatime,{}", c.mount_options());
        return Some(("none".into(), guest, "cgroup".into(), options));
    }
    // A kernel filesystem of the path map (cgroup2, bpf) or a mount the
    // process made.
    if let (Some(source), Some(fstype)) = (mp.source, mp.fstype) {
        let options = if mp.area == vfs::Area::Image {
            "ro,relatime"
        } else {
            "rw,nosuid,nodev,noexec,relatime"
        };
        return Some((source, guest, fstype, options.to_string()));
    }
    // A bind of a block area's directory (the `/data_mirror` binds of
    // `/data`) is that filesystem, as `show_vfsmnt` shows a bind mount's
    // superblock: its device, type and options.
    let block = blocks
        .iter()
        .find(|(host, _)| mp.area == vfs::Area::Writable && mp.host.starts_with(host))
        .map(|(_, block)| block.as_str());
    let (source, fstype, options) = match (mp.area, guest.as_str(), block) {
        (vfs::Area::Image, _, _) => ("/dev/root".into(), "erofs", "ro,relatime"),
        (vfs::Area::Kernfs, "/proc", _) => {
            ("proc".into(), "proc", "rw,nosuid,nodev,noexec,relatime")
        }
        (vfs::Area::Kernfs, "/sys", _) => {
            ("sysfs".into(), "sysfs", "rw,nosuid,nodev,noexec,relatime")
        }
        (vfs::Area::Writable, _, Some(block)) => (
            format!("/dev/block/by-name{block}"),
            "ext4",
            "rw,nosuid,nodev,noatime",
        ),
        (vfs::Area::Writable, _, None) => ("tmpfs".into(), "tmpfs", "rw,nosuid,relatime"),
        _ => return None,
    };
    Some((source, guest, fstype.to_string(), options.to_string()))
}

/// `/proc/<pid>/mounts`, as fstab(5) lines.
fn mounts(points: Vec<vfs::MountPoint>) -> String {
    mount_table(points)
        .into_iter()
        .map(|(source, target, fstype, options)| {
            format!("{source} {target} {fstype} {options} 0 0\n")
        })
        .collect()
}

/// The actual mount objects of the target process, including cloned IDs.
fn mountinfo(points: Vec<vfs::MountPoint>) -> String {
    use std::os::unix::fs::MetadataExt;
    let blocks = block_hosts(&points);
    points.into_iter().filter_map(|point|{
        let id=point.id;let parent=point.parent;let root=point.root.clone();
        let mut propagation=String::new();if point.shared!=0{propagation.push_str(&format!(" shared:{}",point.shared));}if point.master!=0{propagation.push_str(&format!(" master:{}",point.master));}
        let device=std::fs::metadata(&point.host).map(|stat|stat.dev()).unwrap_or(0);
        mount_entry(point, &blocks).map(|(source,target,fstype,options)|{
            let rw=options.split(',').next().unwrap_or("rw");
            format!("{id} {parent} {}:{} {root} {target} {options}{propagation} - {fstype} {source} {rw}\n",(device>>24)&0xff,device&0xffffff)
        })
    }).collect()
}

fn process_mount_points(host_pid: i32) -> Result<Vec<vfs::MountPoint>, Errno> {
    if host_pid == pid() {
        vfs::refresh_fuse_mounts()?;
        return vfs::mount_points();
    }
    let table = super::cred::by_pid_dir().ok_or(errno::ESRCH)?;
    let process = aim_storage::process_namespace::ProcessIdentity::running(host_pid)
        .map_err(|error| errno::from_darwin(error.raw_os_error().unwrap_or(libc::EIO)))?;
    let id = aim_storage::process_namespace::mount_namespace_of(table, process)
        .map_err(|error| errno::from_darwin(error.raw_os_error().unwrap_or(libc::EIO)))?;
    vfs::namespace_mount_points(&id)
}

/// The `comm` of thread `tid` of process `p`, once it has been named.
fn thread_comm(p: i32, tid: i32) -> Option<String> {
    let n = if p == pid() {
        super::thread::name_of(tid)?
    } else {
        super::procrec::thread_info(p, tid)?.name
    };
    comm_name(n)
}

fn comm_name(n: [u8; 16]) -> Option<String> {
    let len = n.iter().position(|&b| b == 0).unwrap_or(16);
    (len > 0).then(|| String::from_utf8_lossy(&n[..len]).into_owned())
}

const NET_FILES: [&str; 6] = ["dev", "tcp", "tcp6", "udp", "udp6", "unix"];

/// Nodes under `/proc/<p>/` (`rest` is the path after it); `thread` is the
/// tid for `/proc/<p>/task/<tid>/` (and `/proc/<tid>/`).
fn pid_node(p: i32, rest: &str, thread: Option<i32>, listed: bool) -> Option<Node> {
    let me = p == pid();
    if !me && (!super::pidns::contains(p) || task_info(p).is_none()) {
        return None;
    }
    Some(match rest {
        "" if !listed => Node::Dir(Vec::new()),
        "" => {
            let e = PID_ENTRIES
                .iter()
                .filter(|(n, _)| thread.is_none() || *n != "task");
            Node::Dir(e.map(|(n, t)| Entry::new(1, *t, n.as_bytes())).collect())
        }
        "net" => Node::Dir(
            NET_FILES
                .iter()
                .map(|name| Entry::new(1, dir::DT_REG, name.as_bytes()))
                .collect(),
        ),
        name if name.starts_with("net/") => {
            let kind = name.strip_prefix("net/")?;
            if !NET_FILES.contains(&kind) {
                return None;
            }
            Node::NetTable(kind.to_owned())
        }
        "mem" => Node::Mem(p),
        "cmdline" => Node::File(cmdline(p)),
        "cgroup" => Node::File(super::cgroup::proc_cgroup(p, thread.unwrap_or(p)).into_bytes()),
        "comm" => {
            let named = thread.and_then(|t| thread_comm(p, t));
            Node::File(format!("{}\n", named.unwrap_or_else(|| comm(p))).into_bytes())
        }
        "environ" if me => Node::File(stack().map_or(Vec::new(), |s| read_guest(s.env.0, s.env.1))),
        "stat" => Node::File(stat_line(p, thread)?.into_bytes()),
        "status" => Node::File(status(p, thread)?.into_bytes()),
        "statm" => Node::File(statm(p)?.into_bytes()),
        "maps" if me => Node::File(maps().into_bytes()),
        "maps" | "smaps" | "smaps_rollup" if !me && !super::cred::may_ptrace(p, true) => {
            Node::Denied(Some(libc::S_IFREG as u32 | 0o444))
        }
        "maps" => Node::File(super::ptrace::remote_maps(p)?.into_bytes()),
        "smaps" | "smaps_rollup" if me => {
            Node::File(super::smaps::smaps(rest == "smaps_rollup").into_bytes())
        }
        "smaps" | "smaps_rollup" => {
            Node::File(super::ptrace::remote_smaps(p, rest == "smaps_rollup")?.into_bytes())
        }
        "mounts" => Node::MountTable {
            host_pid: p,
            info: false,
        },
        "mountinfo" => Node::MountTable {
            host_pid: p,
            info: true,
        },
        "timerslack_ns" => Node::File(Vec::new()),
        "oom_score_adj" => {
            Node::File(format!("{}\n", super::cred::oom_score_adj_of(p).unwrap_or(0)).into_bytes())
        }
        "attr" => Node::Dir(entries(&[("current", dir::DT_REG)])),
        "attr/current" => Node::File(attr_current(p)),
        "exe" if me => Node::Link(super::process::exe_guest_path()),
        "cwd" if me => Node::Link(vfs::cwd()),
        "root" => Node::Link("/".into()),
        "fd" if me && !listed => Node::Dir(Vec::new()),
        "fd" if me => Node::Dir(
            super::fd_visibility::visible()
                .into_iter()
                .map(|fd| Entry::new(fd as u64 + 1, dir::DT_LNK, fd.to_string()))
                .collect(),
        ),
        "fd" if !super::cred::may_ptrace(p, true) => {
            Node::Denied(Some(libc::S_IFDIR as u32 | 0o500))
        }
        "fd" => Node::Dir(
            super::ptrace::remote_fds(p)?
                .into_iter()
                .map(|fd| Entry::new(fd as u64 + 1, dir::DT_LNK, fd.to_string()))
                .collect(),
        ),
        "task" if thread.is_none() => Node::Dir(
            tids(p)
                .into_iter()
                .filter_map(|t| super::pidns::guest_pid(t).ok())
                .map(|t| Entry::new(t as u64, dir::DT_DIR, t.to_string()))
                .collect(),
        ),
        _ => {
            if let Some(n) = rest.strip_prefix("fd/") {
                let fd: i32 = n.parse().ok()?;
                if !me && !super::cred::may_ptrace(p, true) {
                    return Some(Node::Denied(None));
                }
                return if me {
                    fd_link(fd)
                } else {
                    super::ptrace::remote_fd_link(p, fd)
                }
                .map(Node::Link);
            }
            let t = rest.strip_prefix("task/").filter(|_| thread.is_none())?;
            let (tid, sub) = t.split_once('/').unwrap_or((t, ""));
            let tid: i32 = tid.parse().ok()?;
            let tid = super::pidns::syscall_pid(tid).ok()?;
            if !tids(p).contains(&tid) {
                return None;
            }
            return pid_node(p, sub, Some(tid), listed);
        }
    })
}

/// The synthesized node at a normalized guest path under /proc or /sys.
pub fn node(guest: &str) -> Option<Node> {
    node_listed(guest, true)
}

/// A stat or existence check needs the directory kind without its entries.
/// A walk through `/proc/self/fd/N` checks the root, process and fd directories.
fn node_listed(guest: &str, listed: bool) -> Option<Node> {
    if let Some(node) = super::fuse_sysfs::node(guest) {
        return node.ok();
    }
    if let Some(rest) = guest.strip_prefix("/proc") {
        let rest = rest.trim_start_matches('/');
        let (first, tail) = rest.split_once('/').unwrap_or((rest, ""));
        let me = pid();
        return Some(match first {
            "" if !listed => Node::Dir(Vec::new()),
            "" => {
                let mut e = entries(&[
                    ("self", dir::DT_LNK),
                    ("thread-self", dir::DT_LNK),
                    ("config.gz", dir::DT_REG),
                    ("cpuinfo", dir::DT_REG),
                    ("filesystems", dir::DT_REG),
                    ("loadavg", dir::DT_REG),
                    ("meminfo", dir::DT_REG),
                    ("mounts", dir::DT_LNK),
                    ("net", dir::DT_LNK),
                    ("stat", dir::DT_REG),
                    ("sys", dir::DT_DIR),
                    ("uptime", dir::DT_REG),
                    ("version", dir::DT_REG),
                ]);
                e.extend(
                    pids()
                        .into_iter()
                        .map(|p| Entry::new(p as u64, dir::DT_DIR, p.to_string())),
                );
                Node::Dir(e)
            }
            "self" if tail.is_empty() => Node::Link(me.to_string()),
            "mounts" if tail.is_empty() => Node::Link("self/mounts".into()),
            "net" if tail.is_empty() => Node::Link("self/net".into()),
            "net" => return pid_node(me, &format!("net/{tail}"), None, listed),
            "thread-self" if tail.is_empty() => {
                Node::Link(format!("{me}/task/{}", super::process::gettid()))
            }
            "self" => return pid_node(me, tail, None, listed),
            "thread-self" => {
                return pid_node(me, tail, Some(super::process::gettid() as i32), listed);
            }
            "config.gz" => Node::File(gzip_stored(KERNEL_CONFIG.as_bytes())),
            "cpuinfo" => Node::File(cpuinfo().into_bytes()),
            "meminfo" => Node::File(meminfo().into_bytes()),
            "stat" => Node::File(proc_stat().into_bytes()),
            "uptime" => Node::File(uptime().into_bytes()),
            "loadavg" => Node::File(loadavg().into_bytes()),
            // linux_banner: `Linux version <release> (<builder>) <version>`.
            "version" => Node::File(
                format!(
                    "Linux version {} (aim-linux-abi) {}\n",
                    super::pstate::kernel_release(),
                    super::pstate::KERNEL_VERSION
                )
                .into_bytes(),
            ),
            "filesystems" => {
                Node::File(b"nodev\tsysfs\nnodev\tproc\nnodev\ttmpfs\n\text4\n".to_vec())
            }
            "sys" => return sys_node(tail),
            n => {
                // `/proc/<tid>` of a thread other than a main thread: the
                // thread's view of its process, as on Linux, with the
                // process's tasks.
                let guest: i32 = n.parse().ok()?;
                let n = super::pidns::syscall_pid(guest).ok()?;
                let p = super::thread::owner(n);
                if p == n {
                    return pid_node(p, tail, None, listed);
                }
                if !tids(p).contains(&n) {
                    return None;
                }
                if tail == "task" || tail.starts_with("task/") {
                    return pid_node(p, tail, None, listed);
                }
                return pid_node(p, tail, Some(n), listed);
            }
        });
    }
    let rest = guest.strip_prefix("/sys")?.trim_start_matches('/');
    if let Some(t) = rest.strip_prefix("fs/selinux")
        && (t.is_empty() || t.starts_with('/'))
    {
        return super::selinuxfs::node(t, listed);
    }
    if guest == "/sys/kernel/debug/tracing" {
        return Some(Node::Link("/sys/kernel/tracing".to_string()));
    }
    if let Some(tail) = super::tracefs::tail(guest) {
        return super::tracefs::node(tail);
    }
    let directory =
        |names: &[(&str, u8)]| Node::Dir(if listed { entries(names) } else { Vec::new() });
    Some(match rest {
        "" => directory(&[
            ("class", dir::DT_DIR),
            ("dev", dir::DT_DIR),
            ("devices", dir::DT_DIR),
            ("fs", dir::DT_DIR),
            ("kernel", dir::DT_DIR),
        ]),
        "fs" => directory(&[("selinux", dir::DT_DIR)]),
        "kernel" => directory(&[
            ("debug", dir::DT_DIR),
            ("tracing", dir::DT_DIR),
            ("uevent_seqnum", dir::DT_REG),
        ]),
        // `uevent_seqnum_show`.
        "kernel/uevent_seqnum" => Node::File(format!("{}\n", super::uevent::seqnum()).into_bytes()),
        "kernel/debug" => directory(&[("tracing", dir::DT_DIR)]),
        "devices" => directory(&[("system", dir::DT_DIR), ("virtual", dir::DT_DIR)]),
        "devices/system" => directory(&[("cpu", dir::DT_DIR)]),
        "devices/system/cpu" if !listed => Node::Dir(Vec::new()),
        "devices/system/cpu" => {
            let mut e = entries(&[
                ("kernel_max", dir::DT_REG),
                ("online", dir::DT_REG),
                ("possible", dir::DT_REG),
                ("present", dir::DT_REG),
            ]);
            e.extend((0..ncpu()).map(|i| Entry::new(1, dir::DT_DIR, format!("cpu{i}"))));
            Node::Dir(e)
        }
        "devices/system/cpu/possible"
        | "devices/system/cpu/present"
        | "devices/system/cpu/online" => Node::File(cpu_range().into_bytes()),
        "devices/system/cpu/kernel_max" => Node::File(format!("{}\n", ncpu() - 1).into_bytes()),
        _ => {
            let Some(c) = rest.strip_prefix("devices/system/cpu/cpu") else {
                return super::evdev::sys_node(rest);
            };
            let (n, tail) = c.split_once('/').unwrap_or((c, ""));
            if n.parse::<usize>().ok()? >= ncpu() {
                return None;
            }
            match tail {
                "" => directory(&[("online", dir::DT_REG)]),
                "online" => Node::File(b"1\n".to_vec()),
                _ => return None,
            }
        }
    })
}

fn sys_node(tail: &str) -> Option<Node> {
    if tail == "net" || tail.starts_with("net/") {
        return super::ipv6conf::node(tail.strip_prefix("net").unwrap().trim_start_matches('/'));
    }
    Some(match tail {
        "" => Node::Dir(entries(&[
            ("fs", dir::DT_DIR),
            ("kernel", dir::DT_DIR),
            ("net", dir::DT_DIR),
            ("vm", dir::DT_DIR),
        ])),
        "fs" => Node::Dir(entries(&[("inotify", dir::DT_DIR)])),
        "fs/inotify" => Node::Dir(entries(&[("max_queued_events", dir::DT_REG)])),
        "fs/inotify/max_queued_events" => {
            Node::File(format!("{}\n", super::inotify::MAX_QUEUED_EVENTS).into_bytes())
        }
        "vm" => Node::Dir(entries(&[("memfd_noexec", dir::DT_REG)])),
        "vm/memfd_noexec" => {
            Node::File(format!("{}\n", super::memfd::noexec_scope().ok()?).into_bytes())
        }
        "kernel" => Node::Dir(entries(&[
            ("hostname", dir::DT_REG),
            ("osrelease", dir::DT_REG),
            ("ostype", dir::DT_REG),
            ("pid_max", dir::DT_REG),
            ("random", dir::DT_DIR),
        ])),
        "kernel/random" => Node::Dir(entries(&[("boot_id", dir::DT_REG), ("uuid", dir::DT_REG)])),
        "kernel/random/boot_id" => {
            let s = match vfs::runtime_dir().map(aim_storage::boot_id::BootId::read) {
                Some(Ok(boot_id)) => boot_id.uuid,
                Some(Err(error)) if error.kind() == std::io::ErrorKind::NotFound => {
                    let runtime = vfs::runtime_dir().unwrap();
                    match aim_storage::process_namespace::InitRegistration::read(
                        &runtime.join("identity/by-pid"),
                    ) {
                        Ok(_) => return None,
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                        Err(_) => return None,
                    }
                    sysctl_string("kern.bootsessionuuid").to_lowercase()
                }
                Some(Err(_)) => return None,
                _ => sysctl_string("kern.bootsessionuuid").to_lowercase(),
            };
            Node::File(format!("{s}\n").into_bytes())
        }
        "kernel/random/uuid" => Node::File(random_uuid().into_bytes()),
        "kernel/pid_max" => Node::File(format!("{}\n", super::pidns::tids::PID_MAX).into_bytes()),
        "kernel/ostype" => Node::File(b"Linux\n".to_vec()),
        "kernel/osrelease" => {
            Node::File(format!("{}\n", super::pstate::kernel_release()).into_bytes())
        }
        "kernel/hostname" => {
            Node::File(format!("{}\n", sysctl_string("kern.hostname")).into_bytes())
        }
        _ => return None,
    })
}

/// Under /proc or /sys, and not in a writable area mapped there (the cgroup
/// v2 hierarchy).
fn kernfs_path(guest: &str) -> Option<(PathBuf, Area)> {
    (guest == "/proc"
        || guest.starts_with("/proc/")
        || guest == "/sys"
        || guest.starts_with("/sys/"))
    .then(|| vfs::lookup(guest))
    .filter(|(_, area)| *area != Area::Writable)
}

/// Per-task controls expire when their owner exits.
fn live_owner(guest: &str) -> bool {
    !guest.starts_with("/proc/")
        || proc_entry(&canonical(guest))
            .is_none_or(|n| node_listed(&format!("/proc/{n}"), false).is_some())
}

fn recorded(
    guest: &str,
    (host, area): (PathBuf, Area),
    known: Option<&libc::stat>,
) -> Option<(PathBuf, libc::stat)> {
    if area != Area::Kernfs || device_tree(guest) {
        return None;
    }
    // Only the current walk can supply a non-symlink directory stat.
    let st = if let Some(st) = known {
        *st
    } else {
        let c = CString::new(host.as_os_str().as_encoded_bytes()).ok()?;
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        // SAFETY: host path, local buffer.
        if unsafe { libc::stat(c.as_ptr(), &mut st) } != 0 {
            return None;
        }
        st
    };
    if st.st_mode & libc::S_IFMT != libc::S_IFDIR || !live_owner(guest) {
        return None;
    }
    Some((host, st))
}

/// The pid or tid of the `/proc/<n>` directory a canonical path is in.
fn proc_entry(canon: &str) -> Option<i32> {
    canon
        .strip_prefix("/proc/")?
        .split('/')
        .next()?
        .parse()
        .ok()
}

/// Files of content fds the guest closed while nothing else referred to
/// them, kept as hidden fds for the next content fd: creating and removing
/// a file takes over 100 µs of kernel time on a Mac, rewriting one a few
/// (#446). A fork child does not get them ([`fork_save`]).
static POOL: Pool = Pool(Mutex::new(Vec::new()));
const POOL_MAX: usize = 8;
// A control's value lives on its directory. Keep empty write-only
// carriers separate from content fds, whose access mode is read-write.
static CONTROL_WRITERS: Pool = Pool(Mutex::new(Vec::new()));

pub(super) fn reuse_control(flags: i32) -> Option<i32> {
    // Match the flags scratch_fd actually applies when reopening a carrier.
    let open = flags & !(libc::O_CREAT | libc::O_EXCL | libc::O_TRUNC | libc::O_SYMLINK);
    if open & !libc::O_CLOEXEC != libc::O_WRONLY {
        return None;
    }
    CONTROL_WRITERS.take(open & libc::O_CLOEXEC != 0, |_| true)
}

pub(super) fn recycle_control(fd: i32) {
    if unsafe { libc::fcntl(fd, libc::F_GETFL) } == libc::O_WRONLY {
        CONTROL_WRITERS.recycle_if(fd, |size| size == 0);
    }
}

struct Pool(Mutex<Vec<i32>>);

/// A file holding `data`, positioned at 0. Closing it gives the file back
/// to the pool ([`recycle`]).
pub(super) fn content_fd(data: &[u8], cloexec: bool) -> i64 {
    content_fd_unpublished(data, cloexec, Kind::Content)
}

/// Install the final kind before openat publishes the descriptor under
/// the shared file table and lifecycle locks.
pub(super) fn content_fd_unpublished(data: &[u8], cloexec: bool, kind: Kind) -> i64 {
    let fd = match POOL.reuse(data, cloexec) {
        Some(fd) => fd,
        None => match fresh(data) {
            Ok(fd) => {
                fdtab::set_flags(fd, false, cloexec);
                fd
            }
            Err(e) => return e,
        },
    };
    fdtab::insert(fd, kind);
    fd as i64
}

/// A new unlinked file holding `data`.
fn fresh(data: &[u8]) -> Result<i32, i64> {
    let fd = crate::vfs::unnamed_file("linux-abi-proc").map_err(|error| -(error as i64))?;
    // mkstemp returns an empty file at offset zero. pwrite leaves it there.
    if let Err(error) = write_contents(fd, data) {
        // SAFETY: the fresh descriptor has not been published.
        unsafe { libc::close(fd) };
        return Err(-(error as i64));
    }
    Ok(fd)
}

fn write_contents(fd: i32, data: &[u8]) -> Result<(), Errno> {
    let mut off = 0;
    // SAFETY: writing our own file from a local buffer.
    unsafe {
        while off < data.len() {
            let n = libc::pwrite(
                fd,
                data[off..].as_ptr().cast(),
                data.len() - off,
                off as i64,
            );
            if n < 0 {
                return Err(errno::last());
            }
            if n == 0 {
                return Err(errno::EIO);
            }
            off += n as usize;
        }
    }
    Ok(())
}

impl Pool {
    /// A pooled file holding `data`, on the lowest free fd.
    fn reuse(&self, data: &[u8], cloexec: bool) -> Option<i32> {
        self.take(cloexec, |h| {
            write_contents(h, data).is_ok() && unsafe { libc::ftruncate(h, data.len() as i64) } == 0
        })
    }

    fn take(&self, cloexec: bool, prepare: impl FnOnce(i32) -> bool) -> Option<i32> {
        let h = self.0.lock().unwrap().pop()?;
        let cmd = if cloexec {
            libc::F_DUPFD_CLOEXEC
        } else {
            libc::F_DUPFD
        };
        // SAFETY: plain fcntls on our hidden fd; its status flags (O_NONBLOCK,
        // O_APPEND) are the last user's, so they are cleared.
        let fd = unsafe {
            if libc::fcntl(h, libc::F_SETFL, 0) < 0
                || !prepare(h)
                || libc::lseek(h, 0, libc::SEEK_SET) < 0
            {
                -1
            } else {
                libc::fcntl(h, cmd, 0)
            }
        };
        fdtab::unhide(h);
        // SAFETY: our hidden fd; `fd`, if any, keeps the file open.
        unsafe { libc::close(h) };
        (fd >= 0).then_some(fd)
    }

    /// The guest is closing content fd `fd`: its file goes back to the pool
    /// unless another fd, a process, a message or a mapping still refers to it.
    fn recycle(&self, fd: i32) {
        self.recycle_if(fd, |_| true);
    }

    fn recycle_if(&self, fd: i32, accept: impl FnOnce(i64) -> bool) {
        let mut pool = self.0.lock().unwrap();
        if pool.len() >= POOL_MAX {
            return;
        }
        let Some((_, stat)) = super::private_offset::unshared_vnode(fd) else {
            return;
        };
        if !accept(stat.vst_size) {
            return;
        }
        let id = (stat.vst_dev as i32 as u64, stat.vst_ino);
        if MAPPED.lock().unwrap().contains(&id) {
            return;
        }
        // SAFETY: duplicating the guest's fd before it closes it.
        let h = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, fdtab::hidden_base()) };
        if h >= 0 {
            fdtab::keep_hidden(h);
            pool.push(h);
        }
    }

    /// Close the pooled files.
    fn drain(&self) {
        for h in self.0.lock().unwrap().drain(..) {
            fdtab::unhide(h);
            // SAFETY: our hidden fd.
            unsafe { libc::close(h) };
        }
    }
}

/// Content files that were mapped, by (dev, ino): a mapping holds the file
/// without an fd (libselinux maps `/sys/fs/selinux/status`), so they never
/// go back to the pool.
static MAPPED: Mutex<Vec<(u64, u64)>> = Mutex::new(Vec::new());

fn file_id(fd: i32) -> Option<(u64, u64)> {
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: fstat into a local buffer.
    (unsafe { libc::fstat(fd, &mut st) } == 0).then_some((st.st_dev as u64, st.st_ino))
}

/// `fd` is being mapped.
pub fn on_mmap(fd: i32) {
    if matches!(
        fdtab::get(fd),
        Some(Kind::Content | Kind::Knob(_) | Kind::Cgroup(_))
    ) && let Some(id) = file_id(fd)
    {
        MAPPED.lock().unwrap().push(id);
    }
}

/// The guest is closing content fd `fd` ([`Pool::recycle`]).
pub fn recycle(fd: i32) {
    POOL.recycle(fd);
}

/// A directory fd for a synthesized directory.
fn dir_fd(guest: &str, list: Vec<Entry>, cloexec: bool) -> i64 {
    let mut list = list;
    if !guest.starts_with("/sys/fs/fuse")
        && let Some((host, _)) = recorded(guest, vfs::lookup(guest), None)
        && let Ok(rd) = std::fs::read_dir(&host)
    {
        if let Ok(file) = std::fs::File::open(&host) {
            use std::os::fd::AsRawFd;
            if let Err(e) = dir::controls(file.as_raw_fd(), &mut list) {
                return -(e as i64);
            }
        }
        for e in rd.flatten() {
            let name = e.file_name().as_encoded_bytes().to_vec();
            // Only the namespace's processes are directories of /proc.
            let process = guest == "/proc" && name.iter().all(u8::is_ascii_digit);
            if !process && !list.iter().any(|x| x.name == name) {
                let t = if e.file_type().is_ok_and(|t| t.is_dir()) {
                    dir::DT_DIR
                } else {
                    dir::DT_REG
                };
                list.push(Entry::new(1, t, name));
            }
        }
    }
    // A real directory backs the fd so fstat and fchdir behave.
    let c = CString::new(vfs::root().as_os_str().as_encoded_bytes()).unwrap_or_default();
    // SAFETY: opening the root directory read-only.
    let fd = unsafe { libc::open(c.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY) };
    if fd < 0 {
        return -(errno::last() as i64);
    }
    fdtab::set_flags(fd, false, cloexec);
    let mut all = vec![
        Entry::new(1, dir::DT_DIR, "."),
        Entry::new(1, dir::DT_DIR, ".."),
    ];
    all.extend(list);
    fdtab::insert(
        fd,
        Kind::Dir(Arc::new(Mutex::new(DirStream::synthesized(
            guest.to_string(),
            all,
        )))),
    );
    if let Err(error) = fdtab::publish_guest(fd) {
        fdtab::on_close(fd);
        unsafe {
            libc::close(fd);
        }
        return -(error as i64);
    }
    fd as i64
}

/// Canonical form: `self` and `thread-self` become the pid path.
/// `/proc/self/...` below the link itself: `/proc/self` alone stays a link.
fn canonical(guest: &str) -> String {
    let me = pid();
    if let Some(t) = guest.strip_prefix("/proc/self/") {
        return format!("/proc/{me}/{t}");
    }
    if let Some(t) = guest.strip_prefix("/proc/thread-self/") {
        return format!("/proc/{me}/task/{}/{t}", super::process::gettid());
    }
    super::evdev::canonical(guest).unwrap_or_else(|| guest.to_string())
}

/// The current process's procfs descriptor magic link. Callers must retain the
/// referenced descriptor before changing its inode, rather than reopen its name.
pub(super) fn current_fd_link(guest: &str) -> Option<Result<i32, Errno>> {
    let canon = canonical(guest);
    let tail = canon
        .strip_prefix(&format!("/proc/{}/fd/", pid()))
        .or_else(|| {
            canon.strip_prefix(&format!(
                "/proc/{}/task/{}/fd/",
                pid(),
                super::process::gettid()
            ))
        })?;
    let fd: i32 = tail.parse().ok()?;
    if !fdtab::visible(fd) {
        return Some(Err(ENOENT));
    }
    if unsafe { libc::fcntl(fd, libc::F_GETFD) } < 0 {
        return Some(Err(ENOENT));
    }
    Some(Ok(fd))
}

/// The thread of this process whose `comm` a canonical path names.
fn comm_tid(canon: &str) -> Option<i32> {
    let rest = canon.strip_prefix("/proc/")?.strip_suffix("/comm")?;
    let (p, tid) = match rest.split_once("/task/") {
        Some((p, t)) => (p.parse().ok()?, t.parse().ok()?),
        None => {
            let t: i32 = rest.parse().ok()?;
            (super::thread::owner(t), t)
        }
    };
    (p == pid() && super::thread::find(tid).is_some()).then_some(tid)
}

/// The process of `/proc/<pid>/oom_score_adj` or
/// `/proc/<pid>/task/<tid>/oom_score_adj`, when it exists.
fn oom_score_adj_pid(canon: &str) -> Option<i32> {
    let rest = canon
        .strip_prefix("/proc/")?
        .strip_suffix("/oom_score_adj")?;
    let p: i32 = rest.split('/').next()?.parse().ok()?;
    node(canon).is_some().then_some(p)
}

const O_ACCMODE: u64 = 3;
const O_CREAT: u64 = 0o100;
const O_CLOEXEC: u64 = 0o2000000;

/// openat of a guest path under /proc or /sys. None: not ours.
fn publish_plain_open(fd: i32) -> i64 {
    if fd < 0 {
        return -(errno::last() as i64);
    }
    if let Err(error) = fdtab::publish_guest(fd) {
        unsafe {
            libc::close(fd);
        }
        return -(error as i64);
    }
    fd as i64
}

fn slack(p: i32, tid: i32, ns: Option<u64>) -> Result<Vec<u8>, Errno> {
    let value = if p == pid() {
        let th = super::thread::find(tid).ok_or(errno::ESRCH)?;
        if tid != super::thread::host_tid() as i32
            && !super::cred::capable(super::cred::CAP_SYS_NICE)
        {
            return Err(errno::EPERM);
        }
        th.timer_slack(ns)
    } else {
        super::ptrace::remote_slack(p, tid, ns)?
    };
    Ok(format!("{value}\n").into_bytes())
}

pub(super) fn write_slack(p: i32, tid: i32, b: &[u8]) -> Result<Vec<u8>, Errno> {
    let s = std::str::from_utf8(b).map_err(|_| errno::EINVAL)?;
    let ns = s
        .strip_suffix('\n')
        .unwrap_or(s)
        .parse()
        .map_err(|_| errno::EINVAL)?;
    slack(p, tid, Some(ns))
}

pub(super) fn write_comm(tid: i32, b: &[u8]) -> Result<(), errno::Errno> {
    // Linux takes up to 15 bytes as they are, newline included.
    let mut name = [0u8; 16];
    let len = b
        .iter()
        .take(15)
        .position(|&c| c == 0)
        .unwrap_or(b.len().min(15));
    name[..len].copy_from_slice(&b[..len]);
    if !super::thread::set_name_of(tid, name) {
        // proc_pid_comm refuses a task outside the writer's thread group.
        return Err(errno::EINVAL);
    }
    Ok(())
}

pub fn open(guest: &str, flags: u64, host_flags: i32) -> Option<i64> {
    if let Some(result) = super::fuse_sysfs::open(guest, flags) {
        return Some(result);
    }
    let kernfs = kernfs_path(guest)?;
    if let Some(node) = super::fuse_sysfs::node(guest) {
        return Some(match node {
            Ok(Node::Dir(entries)) => dir_fd(guest, entries, flags & O_CLOEXEC != 0),
            Ok(Node::File(_) | Node::NetTable(_) | Node::MountTable { .. } | Node::Mem(_)) => {
                -(errno::EACCES as i64)
            }
            Ok(Node::Link(_)) => -(errno::EINVAL as i64),
            Ok(Node::Denied(_)) => -(errno::EACCES as i64),
            Err(error) => -(error as i64),
        });
    }
    if let Some(result) = super::tracefs::open(guest, flags) {
        return Some(result);
    }
    let cloexec = flags & O_CLOEXEC != 0;
    let write = flags & O_ACCMODE != 0;
    let canon = canonical(guest);
    if canon == super::memfd::NOEXEC_SYSCTL {
        return Some(super::memfd::open_noexec(write, cloexec));
    }
    if canon == "/proc/kmsg" {
        return Some(super::kmsg::open_proc(flags));
    }
    if let Some(rest) = canon.strip_prefix("/proc/sys/net/ipv6/conf/")
        && let Some(r) = super::ipv6conf::open(rest, flags & O_ACCMODE != 1, write, cloexec)
    {
        return Some(r);
    }
    if canon.starts_with("/proc/") && canon.ends_with("/timerslack_ns") {
        if node(&canon).is_none() {
            return Some(-(ENOENT as i64));
        }
        let Some(tid) = canon
            .split('/')
            .rev()
            .nth(1)
            .and_then(|v| v.parse().ok())
            .and_then(|v| super::pidns::syscall_pid(v).ok())
        else {
            return Some(-(ENOENT as i64));
        };
        let p = super::thread::owner(tid);
        let value = if flags & O_ACCMODE == 1 {
            Vec::new()
        } else {
            match slack(p, tid, None) {
                Ok(v) => v,
                Err(e) => return Some(-(e as i64)),
            }
        };
        return Some(if write {
            super::knob::open(&value, cloexec, super::knob::Knob::TimerSlack(p, tid))
        } else {
            content_fd(&value, cloexec)
        });
    }
    // A process's oom_score_adj is its own value, not a recorded file.
    if write && let Some(p) = oom_score_adj_pid(&canon) {
        if !super::cred::may_write_owned_by(p) {
            return Some(-(EACCES as i64));
        }
        let value = super::cred::oom_score_adj_of(p).unwrap_or(0);
        return Some(super::knob::open(
            format!("{value}\n").as_bytes(),
            cloexec,
            super::knob::Knob::OomScoreAdj(p),
        ));
    }
    if !device_tree(guest)
        && kernfs.1 == Area::Kernfs
        && aim_storage::kernfs::attrs(&kernfs.0).is_ok()
        && live_owner(guest)
    {
        if flags & O_CREAT != 0 && flags & 0o200 != 0 {
            return Some(-(errno::EEXIST as i64));
        }
        if host_flags & libc::O_TRUNC != 0
            && let Err(e) = aim_storage::kernfs::write(&kernfs.0, [])
        {
            return Some(-(super::control::error(e) as i64));
        }
        return Some(super::control::open(&kernfs.0, flags));
    }
    if canon.ends_with("/tracing/trace_marker") && node(&canon).is_some() {
        // Trace events are not collected: writes are discarded.
        // SAFETY: opening the host's null device.
        return Some(publish_plain_open(unsafe {
            libc::open(c"/dev/null".as_ptr(), host_flags)
        }));
    }
    if let Some(tid) = comm_tid(&canon) {
        let name = thread_comm(pid(), tid).unwrap_or_else(|| comm(pid()));
        return Some(super::knob::open(
            format!("{name}\n").as_bytes(),
            cloexec,
            super::knob::Knob::Comm(tid),
        ));
    }
    if write && let Some(dev) = super::uevent::attribute(&canon) {
        return Some(super::knob::open(
            &dev.attribute(),
            cloexec,
            super::knob::Knob::Uevent(dev),
        ));
    }
    // /proc/<pid>/fd/N reopens the file behind fd N.
    if let Some(n) = canon
        .strip_prefix(&format!("/proc/{}/fd/", pid()))
        .and_then(|n| n.parse::<i32>().ok())
    {
        if !fdtab::visible(n) {
            return Some(-(ENOENT as i64));
        }
        if fdtab::path_reference(n).is_some() {
            let guest = match fd_guest_path(n) {
                Ok(path) => path,
                Err(e) => return Some(-(e as i64)),
            };
            let path = std::ffi::CString::new(guest).ok()?;
            return Some(super::fs::openat_as(
                [
                    vfs::LINUX_AT_FDCWD as u64,
                    path.as_ptr() as u64,
                    flags,
                    0,
                    0,
                    0,
                ],
                &super::cred::current(),
            ));
        }
        if let Some(r) = super::memfd::reopen(n, host_flags) {
            return Some(r);
        }
        // A bpf object is an anon inode, which no open reopens.
        if super::bpf::is_object(n) {
            return Some(-(errno::ENXIO as i64));
        }
        // The link leads to the file itself, which may_open checks for
        // this open's access as any open of it (proc_fd_link, then
        // inode_permission).
        let want = match host_flags & libc::O_ACCMODE {
            libc::O_RDONLY => 4,
            libc::O_WRONLY => 2,
            _ => 6,
        };
        match super::fs::stat_fd_kernel(n) {
            Ok(st)
                if !super::attrs::permits(&st, want, &super::cred::current(), super::attrs::FS) =>
            {
                return Some(-(EACCES as i64));
            }
            Ok(_) => {}
            Err(error) => return Some(error),
        }
        let mut path = [0u8; libc::PATH_MAX as usize];
        // SAFETY: F_GETPATH into a local buffer; then open or dup.
        return Some(unsafe {
            if libc::fcntl(n, libc::F_GETPATH, path.as_mut_ptr()) == 0 {
                errno::check(
                    libc::open(path.as_ptr().cast(), host_flags & !libc::O_CREAT, 0) as i64,
                )
            } else {
                let r = libc::fcntl(
                    n,
                    if cloexec {
                        libc::F_DUPFD_CLOEXEC
                    } else {
                        libc::F_DUPFD
                    },
                    0,
                );
                if r >= 0 {
                    fdtab::on_dup(n, r);
                }
                errno::check(r as i64)
            }
        });
    }
    Some(match node(&canon) {
        Some(Node::Mem(pid)) => super::proc_mem::open(pid, flags),
        Some(Node::MountTable { host_pid, info }) => {
            if write {
                return Some(-(EACCES as i64));
            }
            match process_mount_points(host_pid) {
                Ok(points) => content_fd(
                    if info {
                        mountinfo(points)
                    } else {
                        mounts(points)
                    }
                    .as_bytes(),
                    cloexec,
                ),
                Err(error) => -(error as i64),
            }
        }
        Some(Node::NetTable(kind)) => {
            if write {
                return Some(-(EACCES as i64));
            }
            let table = if kind == "dev" {
                super::netif::proc_dev()
            } else {
                super::net::proc_table(&kind)
            };
            match table {
                Ok(bytes) => content_fd(&bytes, cloexec),
                Err(error) => -(error as i64),
            }
        }
        Some(Node::File(data)) => {
            if write && (device_tree(&canon) || READ_ONLY.contains(&canon.as_str())) {
                // An attribute with no store method (`kernfs_fop_open`).
                return Some(-(EACCES as i64));
            }
            if write {
                // Kernel knobs the layer does not emulate: record the value
                // under kernfs like init's writes, or refuse.
                return Some(record_write(guest, flags));
            }
            content_fd(&data, cloexec)
        }
        Some(Node::Dir(list)) => dir_fd(&canon, list, cloexec),
        Some(Node::Denied(_)) => -(EACCES as i64),
        Some(Node::Link(t)) => {
            let target = if t.starts_with('/') {
                t
            } else {
                format!("/proc/{t}")
            };
            let linked = node(&canonical(&target));
            if let Some(Node::MountTable { host_pid, info }) = linked {
                if write {
                    return Some(-(EACCES as i64));
                }
                match process_mount_points(host_pid) {
                    Ok(points) => content_fd(
                        if info {
                            mountinfo(points)
                        } else {
                            mounts(points)
                        }
                        .as_bytes(),
                        cloexec,
                    ),
                    Err(error) => -(error as i64),
                }
            } else if let Some(Node::Dir(list)) = linked {
                dir_fd(&canonical(&target), list, cloexec)
            } else if let Some(Node::File(data)) = linked.filter(|_| !write) {
                // /proc/mounts -> self/mounts.
                content_fd(&data, cloexec)
            } else {
                let r = match vfs::resolve(vfs::LINUX_AT_FDCWD, target.as_bytes(), true) {
                    Ok(r) => r,
                    Err(e) => return Some(-(e as i64)),
                };
                if r.guest == super::process::exe_guest_path() {
                    let c = CString::new(super::process::exe_host_path()).ok()?;
                    // SAFETY: opening the program file.
                    return Some(errno::check(
                        unsafe { libc::open(c.as_ptr(), host_flags) } as i64
                    ));
                }
                // SAFETY: opening the link target.
                errno::check(unsafe { libc::open(r.host.as_ptr(), host_flags, 0) } as i64)
            }
        }
        // sysfs creates no files: a missing device attribute stays missing.
        None if device_tree(&canon) || super::tracefs::tail(&canon).is_some() => {
            let parent = canon.rsplit_once('/').map_or("", |(p, _)| p);
            if flags & O_CREAT != 0 && matches!(node(parent), Some(Node::Dir(_))) {
                -(EACCES as i64)
            } else {
                -(ENOENT as i64)
            }
        }
        None if flags & O_CREAT != 0 || write => record_write(guest, flags),
        None => -(ENOENT as i64),
    })
}

/// sysfs attributes outside the device trees that have no store method
/// (mode 0444).
const READ_ONLY: &[&str] = &["/sys/kernel/uevent_seqnum"];

/// Whether `guest` is in sysfs's device trees, which hold only the devices
/// the layer models and their attributes. Values init wrote there are not
/// served: on Linux such a write fails for a device that does not exist
/// (`/sys/class/android_usb` on a device without a USB gadget), and the
/// modeled attributes answer for themselves.
fn device_tree(guest: &str) -> bool {
    ["block", "bus", "class", "dev", "devices"].iter().any(|t| {
        guest
            .strip_prefix("/sys/")
            .and_then(|r| r.strip_prefix(t))
            .is_some_and(|r| r.is_empty() || r.starts_with('/'))
    })
}

/// A guest write to a /proc or /sys value: kept under kernfs when there is
/// a path map, else refused.
fn record_write(guest: &str, flags: u64) -> i64 {
    let (host, area) = vfs::lookup(guest);
    if area != Area::Kernfs {
        return -(EACCES as i64);
    }
    if let Some(p) = host.parent()
        && let Err(e) = std::fs::create_dir_all(p)
    {
        return -(super::control::error(e) as i64);
    }
    if let Err(e) = aim_storage::kernfs::create(&host, 0o644, []) {
        return -(super::control::error(e) as i64);
    }
    super::control::open(&host, flags)
}

/// stat of a guest path under /proc or /sys (links followed when
/// `follow`). None: not ours.
pub fn stat(guest: &str, follow: bool) -> Option<Result<libc::stat, Errno>> {
    stat_known(guest, follow, None, StatUse::Metadata)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum StatUse {
    Metadata,
    Search,
    PrivilegedSearch,
}

/// For directory search only. Uniform execute bits need no peer credentials.
pub(super) fn search_stat(
    guest: &str,
    known: Option<&libc::stat>,
    privileged: bool,
) -> Option<Result<libc::stat, Errno>> {
    stat_known(
        guest,
        true,
        known,
        if privileged {
            StatUse::PrivilegedSearch
        } else {
            StatUse::Search
        },
    )
}

fn stat_known(
    guest: &str,
    follow: bool,
    known: Option<&libc::stat>,
    usage: StatUse,
) -> Option<Result<libc::stat, Errno>> {
    let kernfs = kernfs_path(guest)?;
    // These links belong to procfs. A directory used to store controls
    // below an alias cannot replace the link or its target's attributes.
    let alias = matches!(guest, "/proc/self" | "/proc/thread-self");
    let canon = canonical(guest);
    // A process's files belong to its effective ids, the rest to root.
    let owner = || match proc_entry(&canon).map(super::thread::owner) {
        Some(p) if p == pid() => super::attrs::ids(super::attrs::EFFECTIVE),
        Some(p) => {
            let c = super::cred::peer(p);
            (c.uid, c.gid)
        }
        None => (0, 0),
    };
    if let Some(node) = super::fuse_sysfs::node(&canon) {
        return Some(node.map(|node| {
            let mut stat: libc::stat = unsafe { std::mem::zeroed() };
            stat.st_ino = canon.bytes().fold(1469598103934665603u64, |hash, byte| {
                (hash ^ u64::from(byte)).wrapping_mul(1099511628211)
            });
            stat.st_blksize = 4096;
            match node {
                Node::Dir(_) => {
                    stat.st_mode = libc::S_IFDIR | 0o555;
                    stat.st_nlink = 2;
                }
                _ => {
                    stat.st_mode = libc::S_IFREG | 0o200;
                    stat.st_nlink = 1;
                }
            }
            stat
        }));
    }
    let conf6 = canon
        .strip_prefix("/proc/sys/net/ipv6/conf/")
        .and_then(super::ipv6conf::file_mode);
    // These kernel directories can contain controls but cannot
    // themselves be regular control files. Keep recorded directory modes.
    let kernel_dir = matches!(
        canon.as_str(),
        "/proc" | "/sys" | "/sys/fs" | "/sys/fs/selinux"
    ) || canon.strip_prefix("/proc/").is_some_and(|rest| {
        let (pid, tail) = rest.split_once('/').unwrap_or((rest, ""));
        matches!(tail, "" | "fd" | "task") && pid.parse::<u32>().is_ok()
    });
    if !alias
        && !kernel_dir
        && conf6.is_none()
        && !device_tree(guest)
        && kernfs.1 == Area::Kernfs
        && let Ok(st) = super::control::stat(&kernfs.0)
        && live_owner(guest)
    {
        return Some(Ok(st));
    }
    // A recorded directory can supply different permissions, but cannot
    // change the type of the proc root or the current process's directories.
    // Still resolve the node and let the caller enforce directory search.
    let intrinsic = usage == StatUse::PrivilegedSearch
        && kernel_dir
        && (canon == "/proc" || proc_entry(&canon) == Some(pid()));
    if !alias
        && !intrinsic
        && conf6.is_none()
        && let Some((host, mut st)) = recorded(guest, kernfs, known)
    {
        if super::tracefs::tail(guest).is_some() {
            super::attrs::apply(
                super::attrs::Host::Path(&CString::new(host.as_os_str().as_encoded_bytes()).ok()?),
                || guest.to_string(),
                &mut st,
            );
        } else {
            (st.st_uid, st.st_gid) = owner();
        }
        return Some(Ok(st));
    }
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    let me = pid();
    st.st_blksize = 1024;
    st.st_ino = canon.bytes().fold(1469598103934665603u64, |h, b| {
        (h ^ b as u64).wrapping_mul(1099511628211)
    });
    let now = now() as i64;
    st.st_atime = now;
    st.st_mtime = now;
    st.st_ctime = now;
    match node_listed(&canon, false) {
        Some(Node::File(_)) if canon.ends_with("/timerslack_ns") => {
            st.st_mode = libc::S_IFREG | 0o666;
            st.st_nlink = 1;
        }
        Some(Node::Mem(_)) => {
            st.st_mode = libc::S_IFREG | 0o600;
            st.st_nlink = 1;
        }
        Some(Node::File(_)) if canon == super::memfd::NOEXEC_SYSCTL => {
            st.st_mode = libc::S_IFREG | 0o644;
            st.st_nlink = 1;
        }
        Some(Node::File(_)) if conf6.is_some() => {
            st.st_mode = libc::S_IFREG as u16 | conf6.unwrap() as u16;
            st.st_nlink = 1;
        }
        Some(Node::File(_) | Node::NetTable(_) | Node::MountTable { .. }) => {
            st.st_mode = libc::S_IFREG | 0o444;
            st.st_nlink = 1;
        }
        Some(Node::Dir(_)) => {
            st.st_mode = libc::S_IFDIR | 0o555;
            st.st_nlink = 2;
        }
        Some(Node::Denied(Some(mode))) => {
            st.st_mode = mode as libc::mode_t;
            st.st_nlink = if st.st_mode & libc::S_IFMT == libc::S_IFDIR {
                2
            } else {
                1
            };
        }
        Some(Node::Denied(None)) => return Some(Err(EACCES)),
        Some(Node::Link(t)) if follow => {
            let fd_n = canon
                .strip_prefix(&format!("/proc/{me}/fd/"))
                .and_then(|n| n.parse::<i32>().ok());
            if let Some(n) = fd_n {
                return Some(super::fs::stat_fd_kernel(n).map_err(|error| (-error) as Errno));
            }
            let target = if t.starts_with('/') {
                t
            } else {
                format!("/proc/{t}")
            };
            if let Some(r) = stat_known(&target, true, None, usage) {
                return Some(r);
            }
            let path = if target == super::process::exe_guest_path() {
                CString::new(super::process::exe_host_path()).ok()?
            } else {
                match vfs::resolve(vfs::LINUX_AT_FDCWD, target.as_bytes(), true) {
                    Ok(r) => r.host,
                    Err(e) => return Some(Err(e)),
                }
            };
            // SAFETY: host path, local buffer.
            if unsafe { libc::stat(path.as_ptr(), &mut st) } < 0 {
                return Some(Err(errno::last()));
            }
            return Some(Ok(st));
        }
        Some(Node::Link(t)) => {
            st.st_mode = libc::S_IFLNK | 0o777;
            st.st_nlink = 1;
            st.st_size = t.len() as i64;
        }
        None => return Some(Err(ENOENT)),
    }
    if usage == StatUse::Metadata
        || st.st_mode & libc::S_IFMT != libc::S_IFDIR
        || st.st_mode & 0o111 != 0o111
    {
        (st.st_uid, st.st_gid) = owner();
    }
    Some(Ok(st))
}

/// Target of a `/proc` link, or None when `path` is not one we synthesize.
pub fn readlink(path: &[u8]) -> Option<Result<Vec<u8>, Errno>> {
    let guest = std::str::from_utf8(path).ok()?;
    if !guest.starts_with("/proc/") {
        return None;
    }
    let canon = canonical(guest);
    Some(match node(&canon) {
        Some(Node::Link(t)) => Ok(t.into_bytes()),
        Some(Node::Denied(_)) => Err(EACCES),
        Some(_) => Err(crate::errno::EINVAL),
        None => Err(ENOENT),
    })
}

/// `attr/current`: the identity's context, NUL-terminated.
fn attr_current(p: i32) -> Vec<u8> {
    let mut v = super::cred::seclabel_of(p).into_bytes();
    v.push(0);
    v
}

/// Whether `path` names `/proc/self/exe`.
pub fn is_self_exe(path: &[u8]) -> bool {
    path == b"/proc/self/exe" || path == format!("/proc/{}/exe", pid()).as_bytes()
}

#[cfg(test)]
mod tests {
    #[test]
    fn full_map_keeps_a_region_crossing_the_arena_probe_whole() {
        use crate::sys::{arena, mem::PAGE};
        let (_view, _) = crate::vfs::test_view();
        let start = arena::map_anon(2 * PAGE, libc::PROT_READ).unwrap();
        let probe = start + PAGE;
        let left = super::whole_regions(start, probe);
        let right = super::whole_regions(probe, start + 2 * PAGE);
        let regions = super::vmas_with_probe(probe);
        // SAFETY: release only our two-page mapping.
        unsafe { libc::munmap(start as *mut _, (2 * PAGE) as usize) };
        assert!(left.is_none() && right.is_none());
        let mut overlapping = regions
            .iter()
            .map(|v| &v.region)
            .filter(|r| r.start < probe + PAGE && start < r.end);
        let region = overlapping.next().unwrap();
        assert!(region.start <= start && region.end >= probe + PAGE);
        assert!(overlapping.next().is_none());
    }

    #[test]
    fn full_map_keeps_host_and_guest_regions_in_address_order() {
        use crate::sys::{arena, mem::PAGE};
        let (_view, _) = crate::vfs::test_view();
        let local = 0u8;
        let host = std::ptr::addr_of!(local) as u64;
        let guest = arena::map_anon(PAGE, libc::PROT_READ).unwrap();
        let regions = super::vmas();
        // SAFETY: release only the test mapping.
        unsafe { libc::munmap(guest as *mut _, PAGE as usize) };
        assert!(
            regions
                .windows(2)
                .all(|w| w[0].region.end <= w[1].region.start)
        );
        for address in [host, guest] {
            assert!(
                regions
                    .iter()
                    .any(|v| (v.region.start..v.region.end).contains(&address))
            );
        }
    }

    #[test]
    fn mapping_uses_the_captured_path_while_fd_links_follow_renames() {
        use std::os::fd::AsRawFd;
        let (_view, dir) = crate::vfs::test_view();
        let old = dir.join("data/mapping-original");
        let new = dir.join("data/mapping-renamed");
        let file = std::fs::File::create(&old).unwrap();
        let fd = file.as_raw_fd();
        let (key, _) = super::FileStat::of_fd(fd).unwrap();
        let host = crate::xrt::fd_path(fd).unwrap();
        let original = super::fd_guest_path(fd).unwrap();
        std::fs::rename(&old, &new).unwrap();
        assert_eq!(
            super::fd_guest_path_known(fd, Some((&key, &host))).unwrap(),
            original
        );
        assert!(
            super::fd_guest_path(fd)
                .unwrap()
                .ends_with("/mapping-renamed")
        );
        std::fs::remove_file(new).unwrap();
    }

    /// /proc/sys/fs/inotify/max_queued_events is the limit the queue keeps.
    #[test]
    fn inotify_max_queued_events_is_the_queue_limit() {
        assert!(matches!(
            super::sys_node("fs/inotify/max_queued_events"),
            Some(super::Node::File(bytes)) if bytes == b"16384\n"
        ));
    }

    #[test]
    fn boot_id_uses_the_authenticated_generation_record() {
        if super::super::fdtab::isolated_kernel_test(
            "sys::procfs::tests::boot_id_uses_the_authenticated_generation_record",
        ) {
            return;
        }
        let (_view, _root) = crate::vfs::test_view();
        let runtime = crate::vfs::runtime_dir().unwrap();
        let table = runtime.join("identity/by-pid");
        std::fs::create_dir_all(&table).unwrap();
        let owner = aim_storage::process_namespace::ProcessIdentity::running_strict(
            std::process::id() as i32,
        )
        .unwrap();
        let registration = aim_storage::process_namespace::InitRegistration::register(
            &table,
            owner,
            "boot-id-test",
        )
        .unwrap();
        let boot_id = aim_storage::boot_id::BootId::generate(owner).unwrap();
        boot_id.publish(runtime).unwrap();
        let expected = format!("{}\n", boot_id.uuid).into_bytes();
        assert!(
            matches!(super::sys_node("kernel/random/boot_id"), Some(super::Node::File(bytes)) if bytes == expected)
        );
        assert!(
            matches!(super::sys_node("kernel/random/boot_id"), Some(super::Node::File(bytes)) if bytes == expected)
        );
        std::fs::remove_file(runtime.join("boot-id")).unwrap();
        assert!(super::sys_node("kernel/random/boot_id").is_none());
        registration.remove(&table).unwrap();
        assert!(matches!(
            super::sys_node("kernel/random/boot_id"),
            Some(super::Node::File(_))
        ));
    }
    #[test]
    fn real_registered_process_mountinfo_uses_current_namespace_and_stable_clone_ids() {
        if super::super::fdtab::isolated_kernel_test(
            "sys::procfs::tests::real_registered_process_mountinfo_uses_current_namespace_and_stable_clone_ids",
        ) {
            return;
        }
        let (_view, root) = crate::vfs::test_view();
        let runtime = crate::vfs::runtime_dir().unwrap();
        let table = runtime.join("identity/by-pid");
        std::fs::create_dir_all(&table).unwrap();
        let bootstrap_id = crate::vfs::mount_namespace_id().unwrap();
        let bootstrap =
            aim_storage::mount_namespace::Namespace::open(runtime, &bootstrap_id).unwrap();
        let default = bootstrap.clone_to("actual-default-render").unwrap();
        let process =
            aim_storage::process_namespace::ProcessIdentity::running(unsafe { libc::getpid() })
                .unwrap();
        aim_storage::process_namespace::InitRegistration::register(&table, process, &bootstrap_id)
            .unwrap();
        aim_storage::process_namespace::register_init_signals(&table, process, 0).unwrap();
        aim_storage::process_namespace::InitRegistration::read(&table)
            .unwrap()
            .activate_pid_mapping(&table)
            .unwrap();
        super::super::cred::init(Default::default(), Some(table.clone()));
        aim_storage::process_namespace::register_mount_namespace(&table, process, default.id())
            .expect("actual current namespace receipt");
        crate::vfs::load_own_mounts(&format!("namespace-owner\t{}\n", default.id()))
            .expect("actual current namespace view");
        let child = std::process::Command::new("/bin/sleep")
            .arg("5")
            .spawn()
            .unwrap();
        struct Child(std::process::Child);
        impl Drop for Child {
            fn drop(&mut self) {
                if self.0.try_wait().ok().flatten().is_none() {
                    let _ = self.0.kill();
                }
                let _ = self.0.wait();
            }
        }
        let child = Child(child);
        let child_identity =
            aim_storage::process_namespace::ProcessIdentity::running(child.0.id() as i32).unwrap();
        std::fs::write(
            table.join(child.0.id().to_string()),
            b"service\tactual-child\nuid\t0\ngid\t0\n",
        )
        .unwrap();
        aim_storage::process_namespace::register_mount_namespace(
            &table,
            child_identity,
            &bootstrap_id,
        )
        .unwrap();
        let read_root = |pid: i32| {
            let path = std::ffi::CString::new(format!("/proc/{pid}/mountinfo")).unwrap();
            let fd = super::super::fs::openat([
                crate::vfs::LINUX_AT_FDCWD as u64,
                path.as_ptr() as u64,
                0,
                0,
                0,
                0,
            ]);
            assert!(fd >= 0, "actual mountinfo open {fd}");
            let mut bytes = vec![0u8; 65536];
            let n = super::super::fs::read([
                fd as u64,
                bytes.as_mut_ptr() as u64,
                bytes.len() as u64,
                0,
                0,
                0,
            ]);
            assert!(n > 0);
            assert_eq!(super::super::fs::close([fd as u64, 0, 0, 0, 0, 0]), 0);
            let text = std::str::from_utf8(&bytes[..n as usize]).unwrap();
            let fields = text
                .lines()
                .find_map(|line| {
                    let fields: Vec<_> = line.split(' ').collect();
                    (fields[4] == "/").then_some(fields)
                })
                .unwrap();
            (
                fields[0].parse::<u64>().unwrap(),
                fields[1].parse::<u64>().unwrap(),
            )
        };
        let init = read_root(1);
        let early = read_root(child.0.id() as i32);
        assert_ne!(init.0, early.0);
        assert_eq!(init.0, init.1);
        assert_eq!(early.0, early.1);
        assert_eq!(init, read_root(1));
        assert!(root.is_dir());
        drop(child);
    }
    use std::io::Write;
    use std::process::{Command, Stdio};

    /// A bind of `/data`'s directories (`/data_mirror`) shows `/data`'s
    /// filesystem, not a tmpfs (#455); `/data_mirror` itself is a tmpfs.
    #[test]
    fn binds_of_a_block_area_show_its_filesystem() {
        let (_view, _) = crate::vfs::test_view();
        let table = super::mount_table(crate::vfs::mount_points().unwrap());
        let entry = |target: &str| {
            table
                .iter()
                .find(|(_, t, _, _)| t == target)
                .map(|(source, _, fstype, _)| (source.as_str(), fstype.as_str()))
        };
        assert_eq!(entry("/data"), Some(("/dev/block/by-name/data", "ext4")));
        assert_eq!(
            entry("/data_mirror/data_ce/null/0"),
            Some(("/dev/block/by-name/data", "ext4"))
        );
        assert_eq!(entry("/data_mirror"), Some(("tmpfs", "tmpfs")));
    }

    #[test]
    fn mounts_symlink_opens_the_same_live_namespace_as_self_mounts() {
        let (_view, root) = crate::vfs::test_view();
        let read = |path: &str| {
            let fd =
                crate::sys::shared_files::opened(super::open(path, 0, libc::O_RDONLY).unwrap());
            assert!(fd >= 0, "{path}: errno {}", -fd);
            let mut bytes = vec![0u8; 65536];
            let length =
                unsafe { libc::pread(fd as i32, bytes.as_mut_ptr().cast(), bytes.len(), 0) };
            assert!(length >= 0);
            bytes.truncate(length as usize);
            assert_eq!(crate::sys::fs::close([fd as u64, 0, 0, 0, 0, 0]), 0);
            bytes
        };
        let before = read("/proc/mounts");
        assert_eq!(before, read("/proc/self/mounts"));
        let host = root.join("proc-mount-link-test");
        std::fs::create_dir_all(&host).unwrap();
        crate::vfs::add_mount(
            "/mnt/proc-link-test",
            host.clone(),
            crate::vfs::Area::Writable,
            "tmpfs",
            "tmpfs",
        )
        .unwrap();
        let after = read("/proc/mounts");
        assert_eq!(after, read("/proc/self/mounts"));
        assert_ne!(before, after);
        assert!(
            String::from_utf8(after)
                .unwrap()
                .contains(" /mnt/proc-link-test tmpfs ")
        );
        assert_eq!(
            super::readlink(b"/proc/mounts").unwrap().unwrap(),
            b"self/mounts"
        );
        assert_eq!(
            super::open("/proc/mounts", 1, libc::O_WRONLY),
            Some(-(crate::errno::EACCES as i64))
        );
        crate::vfs::remove_mount("/mnt/proc-link-test").unwrap();
        assert_eq!(read("/proc/mounts"), before);
        std::fs::remove_dir(host).unwrap();
    }

    #[test]
    fn recorded_directory_stat_is_local_to_one_walk() {
        let (_guard, root) = crate::vfs::test_view();
        let host = root.join("recorded-directory");
        std::fs::create_dir(&host).unwrap();
        let lookup = |known| super::recorded("/sys/fs", (host.clone(), super::Area::Kernfs), known);
        let (_, stat) = lookup(None).unwrap();
        std::fs::remove_dir(&host).unwrap();
        assert_eq!(lookup(Some(&stat)).unwrap().1.st_ino, stat.st_ino);
        assert!(lookup(None).is_none());
        assert!(super::recorded("/sys/fs", (host, super::Area::Writable), Some(&stat)).is_none());
    }

    #[test]
    fn sysfs_metadata_skips_listings_but_directory_reads_keep_them() {
        for path in [
            "/sys",
            "/sys/fs",
            "/sys/fs/selinux",
            "/sys/devices/system/cpu",
        ] {
            assert!(
                matches!(super::node_listed(path, false), Some(super::Node::Dir(entries)) if entries.is_empty()),
                "{path}"
            );
            assert!(
                matches!(super::node(path), Some(super::Node::Dir(entries)) if !entries.is_empty()),
                "{path}"
            );
        }
        assert!(super::node_listed("/sys/devices/system/cpu/cpu999999", false).is_none());
    }

    #[test]
    fn proc_search_respects_recorded_modes_and_credential_selection() {
        use super::super::{attrs, cred};
        use std::os::unix::fs::PermissionsExt;
        let (_guard, root) = crate::vfs::test_view();
        let host = root.join("proc-search");
        let process = host.join(super::pid().to_string());
        let fds = host.join("self/fd");
        std::fs::create_dir_all(&fds).unwrap();
        std::fs::create_dir(&process).unwrap();
        for dir in [&host, &process, &fds] {
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        crate::vfs::add_mount("/proc", host.clone(), super::Area::Kernfs, "proc", "proc").unwrap();
        let id = cred::Identity {
            uid: [10101; 4],
            gid: [10101; 4],
            cap_eff: 1 << cred::CAP_DAC_READ_SEARCH,
            ..Default::default()
        };
        for path in ["/proc", "/proc/self", "/proc/self/fd"] {
            assert_eq!(
                super::stat(path, true).unwrap().unwrap().st_mode & 0o777,
                0o700
            );
            assert_eq!(
                attrs::search(path, &id, attrs::REAL, None),
                Err(crate::errno::EACCES)
            );
            assert_eq!(attrs::search(path, &id, attrs::FS, None), Ok(()));
        }
        assert_eq!(
            attrs::search("/proc/self/comm", &id, attrs::FS, None),
            Err(crate::errno::ENOTDIR)
        );
        crate::vfs::remove_mount("/proc").unwrap();
        std::fs::remove_dir_all(host).unwrap();
    }

    #[test]
    fn stat_through_proc_fd_builds_no_directory_entries() {
        let (_view, _) = crate::vfs::test_view();
        let file = std::fs::File::open("/dev/null").unwrap();
        let fd = std::os::fd::AsRawFd::as_raw_fd(&file);
        super::super::fd_visibility::publish(fd, false).unwrap();
        let me = super::pid();
        let names = |node: Option<super::Node>| match node {
            Some(super::Node::Dir(entries)) => entries
                .iter()
                .map(|e| String::from_utf8_lossy(&e.name).into_owned())
                .collect::<Vec<_>>(),
            _ => panic!("not a directory"),
        };
        let link = super::stat("/proc/self", false).unwrap().unwrap();
        assert_eq!(link.st_mode & libc::S_IFMT, libc::S_IFLNK);
        let target = super::stat(&format!("/proc/{me}"), true).unwrap().unwrap();
        let followed = super::stat("/proc/self", true).unwrap().unwrap();
        assert_eq!(followed.st_ino, target.st_ino);
        assert_eq!(followed.st_mode, target.st_mode);
        let fds = format!("/proc/{me}/fd");
        assert!(names(super::node(&fds)).contains(&fd.to_string()));
        assert!(names(super::node("/proc")).contains(&me.to_string()));
        let process = format!("/proc/{me}");
        assert!(names(super::node(&process)).contains(&"fd".to_string()));
        for path in ["/proc", process.as_str(), fds.as_str()] {
            assert!(names(super::node_listed(path, false)).is_empty());
            let st = super::stat(path, true).unwrap().unwrap();
            assert_eq!(st.st_mode, libc::S_IFDIR | 0o555, "{path}");
        }
        super::super::fd_visibility::withdraw(fd).unwrap();
    }

    fn read_all(fd: i32) -> Vec<u8> {
        let mut b = vec![0u8; 64];
        // SAFETY: a local buffer.
        let n = unsafe { libc::pread(fd, b.as_mut_ptr().cast(), b.len(), 0) };
        b.truncate(n.max(0) as usize);
        b
    }

    #[test]
    fn content_write_reports_a_failed_descriptor() {
        assert_eq!(super::write_contents(-1, b"data"), Err(crate::errno::EBADF));
    }

    #[test]
    fn a_closed_content_file_is_reused_only_when_nothing_else_holds_it() {
        // Its own process: a child another test spawns or forks meanwhile
        // inherits the file and rightly keeps it out of the pool.
        if super::super::fdtab::isolated_kernel_test(
            "sys::procfs::tests::a_closed_content_file_is_reused_only_when_nothing_else_holds_it",
        ) {
            return;
        }
        let pool = super::Pool(std::sync::Mutex::new(Vec::new()));
        let ino = |fd: i32| {
            let mut st: libc::stat = unsafe { std::mem::zeroed() };
            // SAFETY: a local buffer.
            unsafe { libc::fstat(fd, &mut st) };
            st.st_ino
        };
        // SAFETY: plain fd calls on our own fds.
        let close = |fd: i32| unsafe { libc::close(fd) };
        let a = super::fresh(b"a longer first content\n").unwrap();
        let first = ino(a);
        // SAFETY: plain dup of our fd.
        let dup = unsafe { libc::dup(a) };
        // Still held by `dup`: not pooled.
        pool.recycle(a);
        close(a);
        assert!(pool.reuse(b"b\n", true).is_none());
        assert_eq!(read_all(dup), b"a longer first content\n");
        // The last fd: pooled and reused, holding exactly its new contents,
        // at offset 0, visible and not close-on-exec as asked.
        // SAFETY: set the previous user's status flags and position.
        unsafe {
            assert_eq!(
                libc::fcntl(dup, libc::F_SETFL, libc::O_APPEND | libc::O_NONBLOCK),
                0
            );
            assert_eq!(libc::lseek(dup, 3, libc::SEEK_SET), 3);
        }
        pool.recycle(dup);
        close(dup);
        let c = pool.reuse(b"c\n", false).unwrap();
        assert_eq!(ino(c), first);
        assert_eq!(read_all(c), b"c\n");
        // SAFETY: plain fcntl/lseek on our fd.
        unsafe {
            assert_eq!(libc::lseek(c, 0, libc::SEEK_CUR), 0);
            assert_eq!(libc::fcntl(c, libc::F_GETFD) & libc::FD_CLOEXEC, 0);
            assert_eq!(
                libc::fcntl(c, libc::F_GETFL) & (libc::O_APPEND | libc::O_NONBLOCK),
                0
            );
        }
        assert!(!crate::sys::fdtab::is_hidden(c));
        // A mapped one is not reused: the mapping still shows its contents.
        crate::sys::fdtab::insert(c, crate::sys::fdtab::Kind::Content);
        super::on_mmap(c);
        crate::sys::fdtab::on_close(c);
        pool.recycle(c);
        close(c);
        assert!(pool.reuse(b"d\n", true).is_none());
    }

    #[test]
    fn guest_argv_skips_linux_run_options() {
        let argv = |s: &str| {
            s.split(' ')
                .map(|a| a.as_bytes().to_vec())
                .collect::<Vec<_>>()
        };
        let run = "/t/linux-run --root /r --path-map /m --inherit-env --binder b --stdio-null \
                   --no-cache --trace /system/bin/servicemanager -v";
        assert_eq!(
            super::guest_argv(argv(run)),
            argv("/system/bin/servicemanager -v")
        );
        assert!(super::guest_argv(argv("/t/linux-run --root /r --fork-child 7")).is_empty());
        assert_eq!(
            super::guest_argv(argv("/bin/sh -c x")),
            argv("/bin/sh -c x")
        );
    }

    /// The host's gzip reads `/proc/config.gz` back verbatim.
    #[test]
    fn config_gz_is_gzip() {
        let big: String = super::KERNEL_CONFIG.repeat(200);
        for data in ["", super::KERNEL_CONFIG, big.as_str()] {
            let mut child = Command::new("gzip")
                .arg("-dc")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            let gz = super::gzip_stored(data.as_bytes());
            child.stdin.take().unwrap().write_all(&gz).unwrap();
            let out = child.wait_with_output().unwrap();
            assert!(out.status.success());
            assert_eq!(out.stdout, data.as_bytes());
        }
    }
}
