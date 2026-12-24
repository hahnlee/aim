//! A process's `cmdline`, `stat`, `status` and descriptor links.

use super::nodes::comm_name;
use super::*;

/// What d_path adds to the path of a file that has no name any more.
pub(super) const DELETED: &str = " (deleted)";

/// Guest path of an open host fd.
pub fn fd_guest_path(fd: i32) -> Result<String, Errno> {
    fd_guest_path_known(fd, None)
}

/// A pinned mapping already has both the file identity and the host path.
pub(in crate::sys) fn fd_guest_path_known(
    fd: i32,
    known: Option<(&FileStat, &Path)>,
) -> Result<String, Errno> {
    if let Some(Kind::Snapshot(open)) = fdtab::get(fd) {
        return Ok(open.name.to_string());
    }
    if let Some(host) = crate::sys::control::path(fd)? {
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
            // F_GETPATH does not name a file whose last-used name is gone.
            path = crate::xrt::fd_path(fd)
                .or_else(|| vfs::last_path(fd))
                .ok_or(ENOENT)?;
            &path
        }
    };
    let text = host.to_string_lossy();
    Ok(
        vfs::guest_path_of_opened(fd, Path::new(text.as_ref()))
            .unwrap_or_else(|| text.into_owned()),
    )
}

/// Target of `/proc/self/fd/N`; of `/proc/self/cwd` for AT_FDCWD.
pub(in crate::sys) fn fd_link(fd: i32) -> Option<String> {
    if fd == vfs::LINUX_AT_FDCWD {
        return Some(vfs::cwd_link());
    }
    if !fdtab::visible(fd) {
        return None;
    }
    if let Some(Kind::TracePipe(open)) = fdtab::get(fd) {
        return Some(open.path.clone());
    }
    if matches!(fdtab::get(fd), Some(Kind::Snapshot(_)))
        || fdtab::path_reference(fd).is_some()
        || crate::sys::control::path(fd).transpose().is_some()
    {
        return fd_guest_path(fd).ok();
    }
    // Its host file is a connection to the FUSE server.
    if let Some(file) = crate::sys::fuse_client::get(fd) {
        return Some(file.guest.clone());
    }
    if let Some((inode, _)) = crate::sys::net::proc_socket_identity(fd) {
        return Some(format!("socket:[{inode}]"));
    }
    if let Some(n) = fdtab::anon_name(fd) {
        return Some(n);
    }
    if let Some(fdtab::Kind::Ashmem(_)) = fdtab::get(fd) {
        return Some("/dev/ashmem".into());
    }
    // A synthesized /proc or /sys directory: its host fd is the root.
    if let Some(p) = crate::sys::dir::synthesized_path(fd) {
        return Some(p);
    }
    // The translation lookup and the special inode checks share one fstat.
    let (key, mut st) = crate::cache::FileStat::of_fd(fd).ok()?;
    crate::sys::dma_heap::describe(fd, &mut st);
    if let Some(n) = crate::sys::dma_heap::link_name(fd, &st) {
        return Some(n);
    }
    match st.st_mode & libc::S_IFMT {
        libc::S_IFSOCK => return Some(format!("socket:[{}]", st.st_ino)),
        libc::S_IFIFO => return Some(format!("pipe:[{}]", st.st_ino)),
        _ => {}
    }
    let mut path = backing_path(fd, Some(&key), None).ok()?;
    if let Some(link) = crate::sys::tmpfile::fd_link(&path, &st) {
        return Some(link);
    }
    let deleted = match st.st_mode & libc::S_IFMT {
        // A directory keeps its link count, and a locked one, or a link in
        // it, shows the name it has without the key; other files are open
        // from when it was there.
        libc::S_IFDIR => crate::xrt::fd_path(fd)
            .is_some_and(|host| vfs::removed(&host, st.st_dev as u64, st.st_ino)),
        _ => st.st_nlink == 0,
    };
    if deleted {
        return Some(path + DELETED);
    }
    if matches!(st.st_mode & libc::S_IFMT, libc::S_IFDIR | libc::S_IFLNK) {
        path = vfs::visible(path.clone()).unwrap_or(path);
    }
    Some(path)
}

// ---- process information ---------------------------------------------------

pub(super) fn task_info(pid: i32) -> Option<libc::proc_taskallinfo> {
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

/// Process `pid`'s user, system and runnable (running or waiting for a CPU)
/// time in ns, all threads together. `proc_taskinfo` and rusage count in
/// Mach time units.
pub(super) fn cpu_times(pid: i32) -> Option<[u64; 3]> {
    // SAFETY: local buffers.
    unsafe {
        let mut info: libc::rusage_info_v4 = std::mem::zeroed();
        if libc::proc_pid_rusage(pid, libc::RUSAGE_INFO_V4, (&raw mut info).cast()) != 0 {
            return None;
        }
        let times = [
            info.ri_user_time,
            info.ri_system_time,
            info.ri_runnable_time,
        ];
        Some(times.map(|t| aim_hostcall::clock::ticks_to_ns(t) as u64))
    }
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
pub(super) fn guest_argv(argv: Vec<Vec<u8>>) -> Vec<Vec<u8>> {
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

pub(super) fn read_guest(lo: u64, hi: u64) -> Vec<u8> {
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
    pub(super) static mach_task_self_: libc::mach_port_t;
    fn mach_vm_read_overwrite(t: libc::mach_port_t, a: u64, s: u64, d: u64, o: *mut u64) -> i32;
}

/// A command line as Linux's `get_mm_cmdline` reads it from the memory
/// `read` reads: the argument area `args`; or, when its last byte is no
/// longer NUL (setproctitle(3) wrote past argv, into the environment area
/// `env` if that follows), the title from the start up to its first NUL,
/// within the two areas and a page.
pub(in crate::sys) fn linux_cmdline(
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
    let mut title = read(lo, end.min(lo + crate::sys::mem::PAGE));
    if let Some(n) = title.iter().position(|&c| c == 0) {
        title.truncate(n + 1);
    }
    title
}

pub(super) fn cmdline(p: i32) -> Vec<u8> {
    if p == pid()
        && let Some(s) = stack()
    {
        return linux_cmdline(s.args, s.env, read_guest);
    }
    if let Some(c) = crate::sys::procrec::cmdline(p) {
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
pub(in crate::sys) fn own_comm() -> String {
    comm(pid())
}

/// The `comm` of process `p`: its main thread's.
pub(super) fn comm(p: i32) -> String {
    if let Some(n) = thread_comm(p, p) {
        return n;
    }
    let argv0 = if p == pid() {
        crate::sys::process::exe_guest_path()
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
pub(super) fn boot_time() -> (i64, i64) {
    use crate::sys::clock::Base;
    let ns = Base::Realtime.now() - Base::Boottime.now();
    (
        (ns / 1_000_000_000) as i64,
        (ns % 1_000_000_000 / 1000) as i64,
    )
}

pub(super) fn now() -> f64 {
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
    let id = crate::sys::cred::current();
    let path = vfs::resolve_checked(vfs::LINUX_AT_FDCWD, name.as_bytes(), true, |dir, stat| {
        crate::sys::attrs::search(dir, &id, crate::sys::attrs::FS, stat)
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

pub(super) fn ncpu() -> usize {
    std::thread::available_parallelism().map_or(1, |n| n.get())
}

const TICKS: u64 = 100;

/// `PROC_PIDTHREADID64INFO` (sys/proc_info.h): a thread by its host id.
const PROC_PIDTHREADID64INFO: i32 = 15;

pub(in crate::sys) fn host_thread_info(p: i32, host: u64) -> Option<libc::proc_threadinfo> {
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
        crate::sys::thread::host_thread_id(tid)?
    } else {
        crate::sys::procrec::thread_info(p, tid)?.host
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

/// The state of thread `tid` of process `p`, whose Darwin status is
/// `status`: Darwin tells a live process's (SRUN) of its threads only.
fn state_of(p: i32, tid: i32, status: u32) -> char {
    match status {
        libc::SSTOP => 'T',
        libc::SZOMB => 'Z',
        _ => thread_times(p, tid).map_or('S', |(.., state)| state),
    }
}

/// `/proc/<p>/stat`, or with `thread` its thread's
/// `/proc/<p>/task/<tid>/stat`: the thread's id, `comm`, state and CPU
/// times.
pub(super) fn stat_line(p: i32, thread: Option<i32>) -> Option<String> {
    let t = task_info(p)?;
    let b = &t.pbsd;
    let ti = &t.ptinfo;
    let state = state_of(p, thread.unwrap_or(p), b.pbi_status);
    let (boot, _) = boot_time();
    let start = (b.pbi_start_tvsec as i64 - boot).max(0) as u64 * TICKS
        + b.pbi_start_tvusec as u64 * TICKS / 1_000_000;
    let ns_to_ticks = |ns: u64| ns / (1_000_000_000 / TICKS);
    let s = if p == pid() {
        stack().unwrap_or_default()
    } else {
        StackInfo::default()
    };
    let rss_pages = ti.pti_resident_size / crate::sys::mem::PAGE;
    let (id, name, user, system) = match thread {
        Some(tid) => {
            let (user, system, _) = thread_times(p, tid).unwrap_or((0, 0, state));
            let name = thread_comm(p, tid).unwrap_or_else(|| comm(p));
            (tid, name, user, system)
        }
        None => {
            let [user, system, _] = cpu_times(p)?;
            (p, comm(p), user, system)
        }
    };
    let id = crate::sys::pidns::guest_pid(id).ok()?;
    Some(format!(
        "{id} ({name}) {state} {} {} {} 0 -1 4194560 {} 0 {} 0 {} {} 0 0 20 {} {} 0 {start} {} {rss_pages} 18446744073709551615 0 0 {} 0 0 0 0 0 0 0 0 0 17 0 0 0 0 0 0 0 0 0 {} {} {} {} 0\n",
        crate::sys::process::linux_ppid(b.pbi_ppid as i32),
        crate::sys::pidns::id_in_ns(b.pbi_pgid as i32),
        crate::sys::pidns::id_in_ns(unsafe { libc::getsid(p) }),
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
    crate::sys::cred::proc_status(p)
}

/// Process `p`'s `total_vm`, `data_vm` and `hiwater_vm` in bytes, as the
/// layer counts its mappings; `host` for all three without a record.
pub(super) fn vm(p: i32, host: u64) -> [u64; 3] {
    crate::sys::procrec::vm_of(p).unwrap_or([host; 3])
}

/// `/proc/<p>/status`, or with `thread` its thread's: the thread's `comm`
/// and id.
pub(super) fn status(p: i32, thread: Option<i32>) -> Option<String> {
    let t = task_info(p)?;
    let state = match state_of(p, thread.unwrap_or(p), t.pbsd.pbi_status) {
        'R' => "R (running)",
        'D' => "D (disk sleep)",
        'T' => "T (stopped)",
        'Z' => "Z (zombie)",
        _ => "S (sleeping)",
    };
    let kb = |b: u64| b / 1024;
    let n = ncpu();
    let tid = thread.unwrap_or(p);
    let (name, tracer) = if p == pid() {
        (thread_comm(p, tid), crate::sys::ptrace::tracer_of(tid))
    } else {
        crate::sys::procrec::thread_info(p, tid)
            .map_or((None, 0), |t| (comm_name(t.name), t.tracer))
    };
    let guest_tgid = crate::sys::pidns::guest_pid(crate::sys::procrec::tgid(p)).ok()?;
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
        crate::sys::pidns::guest_pid(tid).ok()?,
        crate::sys::process::linux_ppid(t.pbsd.pbi_ppid as i32),
        crate::sys::pidns::guest_pid(tracer).ok()?,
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
pub(super) fn statm(p: i32) -> Option<String> {
    let t = task_info(p)?;
    let pg = |b: u64| b / crate::sys::mem::PAGE;
    Some(format!(
        "{} {} 0 0 0 {} 0\n",
        pg(t.ptinfo.pti_virtual_size),
        pg(t.ptinfo.pti_resident_size),
        pg(t.ptinfo.pti_resident_size)
    ))
}
