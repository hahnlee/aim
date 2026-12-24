//! Which node a path names, and what a directory lists.

use super::mounts::READPROC;
use super::process::{cmdline, cpu_times, ncpu, read_guest, stat_line, statm, status, task_info};
use super::system::{
    KERNEL_CONFIG, cpu_range, cpuinfo, gzip_stored, loadavg, meminfo, proc_stat, random_uuid,
    sysctl_string, uptime,
};
use super::*;

/// The processes `/proc` lists: the guest's pid namespace (`pidns`), not
/// the Mac's; every host process without one.
pub(in crate::sys) fn pids() -> Vec<i32> {
    let mut v = match crate::sys::pidns::members() {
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
        .filter_map(|host| crate::sys::pidns::guest_pid(host).ok())
        .collect();
    v.retain(|&p| p > 0);
    v.sort_unstable();
    v.dedup();
    v
}

/// `has_pid_permissions` with [`PROC_OPTIONS`](super::mounts::PROC_OPTIONS):
/// `/proc` shows process `p` to those in the group, or that may ptrace it.
fn shown(p: i32) -> bool {
    p == pid()
        || vfs::lookup("/proc").1 != Area::Kernfs
        || crate::sys::cred::in_group(READPROC)
        || crate::sys::cred::may_ptrace(p, true)
}

/// The tids of process `p`: its guest threads, another process's from its
/// record.
pub(in crate::sys) fn tids(p: i32) -> Vec<i32> {
    let t = if p == pid() {
        let mut t = crate::sys::thread::tids();
        t.extend(crate::sys::procrec::foreign_tids());
        t
    } else {
        crate::sys::procrec::threads(p)
            .map_or(Vec::new(), |v| v.into_iter().map(|t| t.tid).collect())
    };
    if t.is_empty() { vec![p] } else { t }
}

pub(in crate::sys) fn entries(names: &[(&str, u8)]) -> Vec<Entry> {
    names
        .iter()
        .map(|(n, t)| Entry::new(1, *t, n.as_bytes()))
        .collect()
}

const PID_ENTRIES: &[(&str, u8)] = &[
    ("attr", dir::DT_DIR),
    ("auxv", dir::DT_REG),
    ("cgroup", dir::DT_REG),
    ("cmdline", dir::DT_REG),
    ("mem", dir::DT_REG),
    ("comm", dir::DT_REG),
    ("cpuset", dir::DT_REG),
    ("cwd", dir::DT_LNK),
    ("environ", dir::DT_REG),
    ("exe", dir::DT_LNK),
    ("fd", dir::DT_DIR),
    ("fdinfo", dir::DT_DIR),
    ("limits", dir::DT_REG),
    ("net", dir::DT_DIR),
    ("maps", dir::DT_REG),
    ("mountinfo", dir::DT_REG),
    ("mounts", dir::DT_REG),
    ("timerslack_ns", dir::DT_REG),
    ("oom_score_adj", dir::DT_REG),
    ("personality", dir::DT_REG),
    ("root", dir::DT_LNK),
    ("schedstat", dir::DT_REG),
    ("smaps", dir::DT_REG),
    ("smaps_rollup", dir::DT_REG),
    ("stat", dir::DT_REG),
    ("statm", dir::DT_REG),
    ("status", dir::DT_REG),
    ("task", dir::DT_DIR),
    ("wchan", dir::DT_REG),
];

/// The persistent areas of the guest-init contract (docs/guest-init-contract.md,
/// section 2), which Android mounts from block devices; the other `rw` areas
/// are per boot, as tmpfs.
pub(super) const BLOCK_MOUNTS: &[&str] = &["/data", "/metadata", "/cache"];

/// The `comm` of thread `tid` of process `p`, once it has been named.
pub(super) fn thread_comm(p: i32, tid: i32) -> Option<String> {
    let n = if p == pid() {
        crate::sys::thread::name_of(tid)?
    } else {
        crate::sys::procrec::thread_info(p, tid)?.name
    };
    comm_name(n)
}

pub(super) fn comm_name(n: [u8; 16]) -> Option<String> {
    let len = n.iter().position(|&b| b == 0).unwrap_or(16);
    (len > 0).then(|| String::from_utf8_lossy(&n[..len]).into_owned())
}

const NET_FILES: [&str; 6] = ["dev", "tcp", "tcp6", "udp", "udp6", "unix"];

/// `/proc/<p>/schedstat`: time on a CPU, time waiting for one (ns) and
/// times switched in. Darwin counts the wait of a process, not of each
/// thread, so this is the main thread's file with the process's values.
fn schedstat(p: i32) -> Option<String> {
    let [user, system, runnable] = cpu_times(p)?;
    let run = user + system;
    let switches = task_info(p)?.ptinfo.pti_csw;
    Some(format!(
        "{run} {} {switches}\n",
        runnable.saturating_sub(run)
    ))
}

/// `/proc/<p>/limits` (`proc_pid_limits`).
fn limits(p: i32) -> Option<String> {
    const NAMES: [(&str, &str); 16] = [
        ("Max cpu time", "seconds"),
        ("Max file size", "bytes"),
        ("Max data size", "bytes"),
        ("Max stack size", "bytes"),
        ("Max core file size", "bytes"),
        ("Max resident set", "bytes"),
        ("Max processes", "processes"),
        ("Max open files", "files"),
        ("Max locked memory", "bytes"),
        ("Max address space", "bytes"),
        ("Max file locks", "locks"),
        ("Max pending signals", "signals"),
        ("Max msgqueue size", "bytes"),
        ("Max nice priority", ""),
        ("Max realtime priority", ""),
        ("Max realtime timeout", "us"),
    ];
    let mut out = format!(
        "{:<25} {:<20} {:<20} {:<10}\n",
        "Limit", "Soft Limit", "Hard Limit", "Units"
    );
    for (res, (name, unit)) in NAMES.into_iter().enumerate() {
        let [soft, hard] = crate::sys::cred::rlimit_of(p, res as u32)
            .ok()?
            .map(|v| match v {
                u64::MAX => "unlimited".to_owned(),
                v => v.to_string(),
            });
        out.push_str(&format!("{name:<25} {soft:<20} {hard:<20} "));
        if !unit.is_empty() {
            out.push_str(&format!("{unit:<10}"));
        }
        out.push('\n');
    }
    Some(out)
}

/// The `/proc/<pid>` files only a process that may ptrace it reads, with
/// mode 0400.
pub(super) const PRIVATE: [&str; 3] = ["auxv", "environ", "personality"];

/// This process's file of [`PRIVATE`].
pub(in crate::sys) fn private_file(name: &str) -> Vec<u8> {
    match name {
        "auxv" => stack().map_or(Vec::new(), |s| {
            s.auxv
                .into_iter()
                .flatten()
                .flat_map(u64::to_le_bytes)
                .collect()
        }),
        "environ" => stack().map_or(Vec::new(), |s| read_guest(s.env.0, s.env.1)),
        "personality" => format!("{:08x}\n", crate::sys::pstate::personality_value()).into_bytes(),
        _ => Vec::new(),
    }
}

/// Nodes under `/proc/<p>/` (`rest` is the path after it); `thread` is the
/// tid for `/proc/<p>/task/<tid>/` (and `/proc/<tid>/`).
fn pid_node(p: i32, rest: &str, thread: Option<i32>, listed: bool) -> Option<Node> {
    let me = p == pid();
    if !me && (!crate::sys::pidns::contains(p) || task_info(p).is_none()) {
        return None;
    }
    Some(match rest {
        "" if !listed => Node::Dir(Vec::new()),
        "" => {
            let e = PID_ENTRIES.iter().filter(|(n, _)| match *n {
                "task" => thread.is_none(),
                "schedstat" => thread.is_none_or(|t| t == p),
                _ => true,
            });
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
        "cgroup" => {
            Node::File(crate::sys::cgroup::proc_cgroup(p, thread.unwrap_or(p)).into_bytes())
        }
        "comm" => {
            let named = thread.and_then(|t| thread_comm(p, t));
            Node::File(format!("{}\n", named.unwrap_or_else(|| comm(p))).into_bytes())
        }
        name if PRIVATE.contains(&name) => {
            if me {
                Node::File(private_file(name))
            } else if !crate::sys::cred::may_ptrace(p, true) {
                Node::Denied(Some(libc::S_IFREG as u32 | 0o400))
            } else if !listed {
                Node::File(Vec::new())
            } else {
                Node::File(crate::sys::ptrace::remote_private_file(p, name)?)
            }
        }
        "cpuset" => Node::File(
            format!("{}\n", crate::sys::cgroup::proc_cpuset(thread.unwrap_or(p))).into_bytes(),
        ),
        "limits" => Node::File(limits(p)?.into_bytes()),
        "schedstat" if thread.is_none_or(|t| t == p) => Node::File(schedstat(p)?.into_bytes()),
        // `proc_pid_wchan` of a task with no kernel stack to name.
        "wchan" => Node::File(b"0".to_vec()),
        "stat" => Node::File(stat_line(p, thread)?.into_bytes()),
        "status" => Node::File(status(p, thread)?.into_bytes()),
        "statm" => Node::File(statm(p)?.into_bytes()),
        "maps" if me => Node::File(maps().into_bytes()),
        "maps" | "smaps" | "smaps_rollup" if !me && !crate::sys::cred::may_ptrace(p, true) => {
            Node::Denied(Some(libc::S_IFREG as u32 | 0o444))
        }
        "maps" => Node::File(crate::sys::ptrace::remote_maps(p)?.into_bytes()),
        "smaps" | "smaps_rollup" if me => {
            Node::File(crate::sys::smaps::smaps(rest == "smaps_rollup").into_bytes())
        }
        "smaps" | "smaps_rollup" => {
            Node::File(crate::sys::ptrace::remote_smaps(p, rest == "smaps_rollup")?.into_bytes())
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
        "oom_score_adj" => Node::File(
            format!("{}\n", crate::sys::cred::oom_score_adj_of(p).unwrap_or(0)).into_bytes(),
        ),
        "attr" => Node::Dir(entries(&[("current", dir::DT_REG)])),
        "attr/current" => Node::File(attr_current(p)),
        "exe" if me => Node::Link(crate::sys::process::exe_guest_path()),
        "cwd" if me => Node::Link(vfs::cwd_link()),
        "cwd" if !crate::sys::cred::may_ptrace(p, true) => Node::Denied(None),
        "cwd" => Node::Link(crate::sys::ptrace::remote_fd_link(p, vfs::LINUX_AT_FDCWD)?),
        "root" => Node::Link("/".into()),
        "fd" | "fdinfo" if me && !listed => Node::Dir(Vec::new()),
        "fd" | "fdinfo" if !me && !crate::sys::cred::may_ptrace(p, true) => {
            let mode = if rest == "fd" { 0o500 } else { 0o555 };
            Node::Denied(Some(libc::S_IFDIR as u32 | mode))
        }
        "fd" | "fdinfo" => {
            let ty = if rest == "fd" {
                dir::DT_LNK
            } else {
                dir::DT_REG
            };
            let fds = if me {
                crate::sys::fd_visibility::visible()
            } else {
                crate::sys::ptrace::remote_fds(p)?
            };
            let entry = |fd: i32| Entry::new(fd as u64 + 1, ty, fd.to_string());
            Node::Dir(fds.into_iter().map(entry).collect())
        }
        "task" if thread.is_none() => Node::Dir(
            tids(p)
                .into_iter()
                .filter_map(|t| crate::sys::pidns::guest_pid(t).ok())
                .map(|t| Entry::new(t as u64, dir::DT_DIR, t.to_string()))
                .collect(),
        ),
        _ => {
            if let Some(n) = rest.strip_prefix("fd/") {
                let fd: i32 = n.parse().ok()?;
                if !me && !crate::sys::cred::may_ptrace(p, true) {
                    return Some(Node::Denied(None));
                }
                return if me {
                    fd_link(fd)
                } else {
                    crate::sys::ptrace::remote_fd_link(p, fd)
                }
                .map(Node::Link);
            }
            if let Some(n) = rest.strip_prefix("fdinfo/") {
                let fd: i32 = n.parse().ok()?;
                if !me && !crate::sys::cred::may_ptrace(p, true) {
                    return Some(Node::Denied(None));
                }
                return if me {
                    fdinfo(fd)
                } else {
                    crate::sys::ptrace::remote_fdinfo(p, fd)
                }
                .map(|text| Node::File(text.into_bytes()));
            }
            let t = rest.strip_prefix("task/").filter(|_| thread.is_none())?;
            let (tid, sub) = t.split_once('/').unwrap_or((t, ""));
            let tid: i32 = tid.parse().ok()?;
            let tid = crate::sys::pidns::syscall_pid(tid).ok()?;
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
pub(super) fn node_listed(guest: &str, listed: bool) -> Option<Node> {
    if let Some(node) = crate::sys::fuse_sysfs::node(guest) {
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
                        .filter(|&p| crate::sys::pidns::syscall_pid(p).is_ok_and(shown))
                        .map(|p| Entry::new(p as u64, dir::DT_DIR, p.to_string())),
                );
                Node::Dir(e)
            }
            "self" if tail.is_empty() => Node::Link(me.to_string()),
            "mounts" if tail.is_empty() => Node::Link("self/mounts".into()),
            "net" if tail.is_empty() => Node::Link("self/net".into()),
            "net" => return pid_node(me, &format!("net/{tail}"), None, listed),
            "thread-self" if tail.is_empty() => {
                Node::Link(format!("{me}/task/{}", crate::sys::process::gettid()))
            }
            "self" => return pid_node(me, tail, None, listed),
            "thread-self" => {
                return pid_node(me, tail, Some(crate::sys::process::gettid() as i32), listed);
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
                    crate::sys::pstate::kernel_release(),
                    crate::sys::pstate::KERNEL_VERSION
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
                let n = crate::sys::pidns::syscall_pid(guest).ok()?;
                let p = crate::sys::thread::owner(n);
                if !shown(p) {
                    return None;
                }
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
        return crate::sys::selinuxfs::node(t, listed);
    }
    if guest == "/sys/kernel/debug/tracing" {
        return Some(Node::Link("/sys/kernel/tracing".to_string()));
    }
    if let Some(tail) = crate::sys::tracefs::tail(guest) {
        return crate::sys::tracefs::node(tail);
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
        "kernel/uevent_seqnum" => {
            Node::File(format!("{}\n", crate::sys::uevent::seqnum()).into_bytes())
        }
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
                return crate::sys::evdev::sys_node(rest);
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

pub(super) fn sys_node(tail: &str) -> Option<Node> {
    if tail == "net" || tail.starts_with("net/") {
        return crate::sys::ipv6conf::node(
            tail.strip_prefix("net").unwrap().trim_start_matches('/'),
        );
    }
    Some(match tail {
        "" => Node::Dir(entries(&[
            ("fs", dir::DT_DIR),
            ("kernel", dir::DT_DIR),
            ("net", dir::DT_DIR),
            ("vm", dir::DT_DIR),
        ])),
        "fs" => Node::Dir(entries(&[
            ("inotify", dir::DT_DIR),
            ("pipe-max-size", dir::DT_REG),
        ])),
        "fs/pipe-max-size" => Node::File(format!("{}\n", crate::sys::fs::PIPE_SIZE).into_bytes()),
        "fs/inotify" => Node::Dir(entries(&[("max_queued_events", dir::DT_REG)])),
        "fs/inotify/max_queued_events" => {
            Node::File(format!("{}\n", crate::sys::inotify::MAX_QUEUED_EVENTS).into_bytes())
        }
        "vm" => Node::Dir(entries(&[("memfd_noexec", dir::DT_REG)])),
        "vm/memfd_noexec" => {
            Node::File(format!("{}\n", crate::sys::memfd::noexec_scope().ok()?).into_bytes())
        }
        "kernel" => Node::Dir(entries(&[
            ("hostname", dir::DT_REG),
            ("osrelease", dir::DT_REG),
            ("ostype", dir::DT_REG),
            ("pid_max", dir::DT_REG),
            ("random", dir::DT_DIR),
            ("tainted", dir::DT_REG),
        ])),
        "kernel/tainted" => Node::File(b"0\n".to_vec()),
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
        "kernel/pid_max" => {
            Node::File(format!("{}\n", crate::sys::pidns::tids::PID_MAX).into_bytes())
        }
        "kernel/ostype" => Node::File(b"Linux\n".to_vec()),
        "kernel/osrelease" => {
            Node::File(format!("{}\n", crate::sys::pstate::kernel_release()).into_bytes())
        }
        "kernel/hostname" => {
            Node::File(format!("{}\n", sysctl_string("kern.hostname")).into_bytes())
        }
        _ => return None,
    })
}

/// Under /proc or /sys, and not in a writable area mapped there (the cgroup
/// v2 hierarchy).
pub(super) fn kernfs_path(guest: &str) -> Option<(PathBuf, Area)> {
    (guest == "/proc"
        || guest.starts_with("/proc/")
        || guest == "/sys"
        || guest.starts_with("/sys/"))
    .then(|| vfs::lookup(guest))
    .filter(|(_, area)| *area != Area::Writable)
}

/// Per-task controls expire when their owner exits.
pub(super) fn live_owner(guest: &str) -> bool {
    !guest.starts_with("/proc/")
        || proc_entry(&canonical(guest))
            .is_none_or(|n| node_listed(&format!("/proc/{n}"), false).is_some())
}

pub(super) fn recorded(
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
pub(super) fn proc_entry(canon: &str) -> Option<i32> {
    canon
        .strip_prefix("/proc/")?
        .split('/')
        .next()?
        .parse()
        .ok()
}

/// A directory fd for a synthesized directory.
pub(super) fn dir_fd(guest: &str, list: Vec<Entry>, cloexec: bool) -> i64 {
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
