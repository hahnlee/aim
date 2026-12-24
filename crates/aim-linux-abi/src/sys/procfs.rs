//! `/proc` and `/sys`, synthesized from Darwin state (after FreeBSD's
//! linprocfs/linsysfs, BSD-2-Clause).
//!
//! - Ordinary proc and sysfs files use shared memory snapshots and typed write handlers.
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
use super::fs::{O_DIRECTORY, O_NOFOLLOW, O_PATH};
use super::vmmap;
use crate::cache::FileStat;
use crate::errno::{self, EACCES, ENOENT, Errno};
use crate::vfs::{self, Area};
use aim_storage::kernfs::KernelMappings;

mod fdinfo;
mod maps;
mod mounts;
mod nodes;
mod process;
mod system;

pub(super) use fdinfo::fdinfo;
pub(super) use maps::{Vma, maps, push_name, vmas, vmas_in};
#[cfg(test)]
use maps::{vmas_with_probe, whole_regions};
#[cfg(test)]
use mounts::mount_table;
use mounts::{mountinfo, mounts, process_mount_points};
pub use nodes::node;
#[cfg(test)]
use nodes::sys_node;
use nodes::{
    PRIVATE, dir_fd, kernfs_path, live_owner, node_listed, proc_entry, recorded, thread_comm,
};
pub(super) use nodes::{entries, pids, private_file, tids};
pub(crate) use process::CPU;
pub use process::fd_guest_path;
#[cfg(test)]
use process::guest_argv;
use process::{comm, now};
pub(super) use process::{fd_guest_path_known, fd_link, host_thread_info, linux_cmdline, own_comm};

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

/// Entries of the auxiliary vector, with AT_NULL.
pub const AUXV_LEN: usize = 21;

/// The main thread's stack and argument areas, recorded by the loader.
#[derive(Clone, Copy, Default)]
pub struct StackInfo {
    pub lo: u64,
    pub hi: u64,
    pub start_stack: u64,
    pub args: (u64, u64),
    pub env: (u64, u64),
    /// The auxiliary vector, up to AT_NULL (`mm->saved_auxv`).
    pub auxv: [[u64; 2]; AUXV_LEN],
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
        ]
        .into_iter()
        .chain(s.auxv.into_iter().flatten())
        {
            w.u64(v);
        }
    });
}

pub(super) fn fork_restore(r: &mut super::fork_state::Reader) {
    if let Some((v, auxv)) = r.opt(|r| {
        let v = [(); 7].map(|_| r.u64());
        (v, [(); AUXV_LEN].map(|_| [r.u64(), r.u64()]))
    }) {
        note_stack(StackInfo {
            lo: v[0],
            hi: v[1],
            start_stack: v[2],
            args: (v[3], v[4]),
            env: (v[5], v[6]),
            auxv,
        });
    }
}

fn pid() -> i32 {
    super::process::getpid() as i32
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

fn slack(p: i32, tid: i32, ns: Option<u64>) -> Result<u64, Errno> {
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
    Ok(value)
}

pub(super) fn write_slack(p: i32, tid: i32, b: &[u8]) -> Result<u64, Errno> {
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
    let snapshot = |data: &[u8]| super::control::snapshot(&canon, data, flags);
    if canon == super::memfd::NOEXEC_SYSCTL {
        return Some(super::memfd::open_noexec(flags));
    }
    if canon == "/proc/kmsg" {
        return Some(super::kmsg::open_proc(flags));
    }
    if let Some(rest) = canon.strip_prefix("/proc/sys/net/ipv6/conf/")
        && let Some(r) = super::ipv6conf::open(rest, flags)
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
                Ok(v) => format!("{v}\n").into_bytes(),
                Err(e) => return Some(-(e as i64)),
            }
        };
        return Some(if write {
            super::control::transaction(
                &canon,
                &value,
                flags,
                Some(super::knob::Knob::TimerSlack(p, tid)),
            )
        } else {
            snapshot(&value)
        });
    }
    // A process's oom_score_adj is its own value, not a recorded file.
    if write && let Some(p) = oom_score_adj_pid(&canon) {
        if !super::cred::may_write_owned_by(p) {
            return Some(-(EACCES as i64));
        }
        let value = super::cred::oom_score_adj_of(p).unwrap_or(0);
        return Some(super::control::transaction(
            &canon,
            format!("{value}\n").as_bytes(),
            flags,
            Some(super::knob::Knob::OomScoreAdj(p)),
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
        return Some(super::control::transaction(
            &canon,
            format!("{name}\n").as_bytes(),
            flags,
            Some(super::knob::Knob::Comm(tid)),
        ));
    }
    if write && let Some(dev) = super::uevent::attribute(&canon) {
        return Some(super::control::transaction(
            &canon,
            &dev.attribute(),
            flags,
            Some(super::knob::Knob::Uevent(dev)),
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
        // An object's own fd is an anon inode, though it can name its pin.
        let on_bpffs = || {
            !super::bpf::is_object(n)
                && fd_guest_path(n)
                    .is_ok_and(|p| matches!(vfs::open_mount(&p), vfs::OpenMount::Bpf))
        };
        if fdtab::path_reference(n).is_some()
            || super::control::shared(fdtab::get(n).as_ref())
            || on_bpffs()
        {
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
                Ok(points) => snapshot(
                    if info {
                        mountinfo(points)
                    } else {
                        mounts(points)
                    }
                    .as_bytes(),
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
                Ok(bytes) => snapshot(&bytes),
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
            snapshot(&data)
        }
        Some(Node::Dir(list)) => dir_fd(&canon, list, cloexec),
        Some(Node::Denied(_)) => -(EACCES as i64),
        Some(Node::Link(_)) if flags & (O_NOFOLLOW | O_PATH) == O_NOFOLLOW => {
            -(if flags & O_DIRECTORY != 0 {
                errno::ENOTDIR
            } else {
                errno::ELOOP
            } as i64)
        }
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
                    Ok(points) => snapshot(
                        if info {
                            mountinfo(points)
                        } else {
                            mounts(points)
                        }
                        .as_bytes(),
                    ),
                    Err(error) => -(error as i64),
                }
            } else if let Some(Node::Dir(list)) = linked {
                dir_fd(&canonical(&target), list, cloexec)
            } else if let Some(Node::File(data)) = linked.filter(|_| !write) {
                // /proc/mounts -> self/mounts.
                snapshot(&data)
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
                let target = CString::new(r.guest).ok()?;
                super::fs::openat([
                    vfs::LINUX_AT_FDCWD as u64,
                    target.as_ptr() as u64,
                    flags,
                    0,
                    0,
                    0,
                ])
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

/// Whether `guest` is `/proc/<pid>` of this process, by number or link, or
/// its `fd` or `task`.
fn own_directory(guest: &str) -> bool {
    let Some(rest) = guest.strip_prefix("/proc/") else {
        return false;
    };
    let (process, tail) = rest.split_once('/').unwrap_or((rest, ""));
    match process {
        "self" => matches!(tail, "" | "fd" | "task"),
        "thread-self" => matches!(tail, "" | "fd"),
        process => matches!(tail, "" | "fd" | "task") && process.parse() == Ok(pid()),
    }
}

/// For directory search only. Uniform execute bits need no peer credentials.
pub(super) fn search_stat(
    guest: &str,
    known: Option<&libc::stat>,
    privileged: bool,
) -> Option<Result<libc::stat, Errno>> {
    // A process may always search its own directories: 0555, but for `fd`,
    // which `proc_fd_permission` allows it.
    if own_directory(guest) && kernfs_path(guest).is_some() {
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        st.st_mode = libc::S_IFDIR | 0o555;
        return Some(Ok(st));
    }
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
        Some(Node::File(_))
            if proc_entry(&canon).is_some()
                && PRIVATE
                    .iter()
                    .any(|name| canon.ends_with(&format!("/{name}"))) =>
        {
            st.st_mode = libc::S_IFREG | 0o400;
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
            if target != super::process::exe_guest_path() {
                return Some(
                    vfs::resolve(vfs::LINUX_AT_FDCWD, target.as_bytes(), true).and_then(|r| {
                        super::fs::stat_resolved(&r, true).map_err(|error| -error as Errno)
                    }),
                );
            }
            let path = CString::new(super::process::exe_host_path()).ok()?;
            // SAFETY: host path, local buffer.
            if unsafe { libc::stat(path.as_ptr(), &mut st) } < 0 {
                return Some(Err(errno::last()));
            }
            super::attrs::apply(super::attrs::Host::Path(&path), || target, &mut st);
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
mod tests;
