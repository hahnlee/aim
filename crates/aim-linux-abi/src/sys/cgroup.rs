//! The cgroup v1 hierarchies (`aim_storage::cgroup_v1`) for the guest, as
//! `kernel/cgroup/cgroup-v1.c` serves them: a hierarchy is a host directory
//! the path map mounts (`cgroup:<controller>`), whose control files are read
//! and written as the kernel's (`Kind::Cgroup`); a new group gets its files
//! and only an empty one can be removed.
//!
//! Which group each task is in is kernel state shared by the processes of a
//! boot: a snapshot on the hierarchy directory,
//! changed under `flock`, naming the groups
//! of processes that left the root and of threads moved alone. A thread
//! is in its process's group
//! unless it was moved alone; a new thread is in its creator's, a fork
//! child in its forking thread's. Entries name the process by its start
//! time too, so that a reused pid is not taken for one that exited; exited
//! tasks leave when the state is next changed.
//!
//! Controller values constrain Darwin scheduling through `host`; see
//! docs/cgroups.md for the vendor mapping and host limitations.

mod host;
mod state;
pub(super) use host::qos as clamp_qos;
pub(crate) use host::{Policy, apply as apply_policy};

use std::collections::{HashMap, HashSet};

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use aim_storage::cgroup_v1::{self, Controller, File, Membership, Start};
use aim_storage::process_namespace::ProcessIdentity;

use super::fdtab::{self, Kind};
use crate::errno::{EACCES, EBUSY, EINVAL, ENOSPC, ENOTDIR, EPERM, ESRCH, Errno};
use crate::vfs;

const CAP_SYS_NICE: u32 = 23;
const CAP_SYS_ADMIN: u32 = 21;
/// `cgroup1_rename`: a group moves only within its parent.
const EIO: Errno = 5;

/// An open control file: what it is, and the opener's effective uid, which
/// a task move checks (`of->file->f_cred`).
pub struct Open {
    controller: Option<Controller>,
    root: PathBuf,
    dir: PathBuf,
    file: File,
    name: String,
    opener: super::cred::Identity,
    io: Mutex<()>,
}

impl Open {
    pub(super) fn host(&self) -> PathBuf {
        self.dir.join(&self.name)
    }
    fn new(
        controller: Option<Controller>,
        root: PathBuf,
        host: &Path,
        opener: super::cred::Identity,
    ) -> Option<Self> {
        let dir = host.parent()?.to_path_buf();
        let name = host.file_name()?.to_string_lossy().into_owned();
        let file = match controller {
            Some(c) => cgroup_v1::file(c, dir == root, &name),
            None => aim_storage::cgroup_v2::file(dir == root, &name),
        }?;
        Some(Open {
            controller,
            root,
            dir,
            file,
            name,
            opener,
            io: Mutex::new(()),
        })
    }
}

fn io_error(e: std::io::Error) -> Errno {
    crate::errno::from_darwin(e.raw_os_error().unwrap_or(libc::EIO))
}

fn hierarchies() -> Vec<(Option<Controller>, PathBuf)> {
    let mut all: Vec<_> = vfs::cgroup_v1_hierarchies()
        .into_iter()
        .map(|(c, root)| (Some(c), root))
        .collect();
    if let Some(root) = vfs::kernel_fs_root("cgroup2") {
        all.push((None, root));
    }
    all
}

fn controller_name(c: Option<Controller>) -> &'static str {
    c.map_or("cgroup2", Controller::name)
}

fn me() -> i32 {
    // SAFETY: trivial.
    unsafe { libc::getpid() }
}

/// The calling process's identity in membership entries.
fn own_start() -> Option<Start> {
    ProcessIdentity::running(me())
        .ok()
        .map(|p| (p.start_seconds, p.start_microseconds))
}

fn live(pid: i32, start: Start) -> bool {
    ProcessIdentity {
        host_pid: pid,
        start_seconds: start.0,
        start_microseconds: start.1,
    }
    .is_live()
}

/// The tids of process `pid` (host).
fn tids(pid: i32) -> Vec<i32> {
    super::procfs::tids(pid)
}

/// A process's start time, if it is in the guest's pid namespace.
fn start_of(pid: i32) -> Option<Start> {
    if !super::pidns::contains(pid) || !super::pidns::running(pid) {
        return None;
    }
    ProcessIdentity::running(pid)
        .ok()
        .map(|p| (p.start_seconds, p.start_microseconds))
}

/// Drops entries of tasks that exited.
fn prune(m: &mut Membership) {
    let mut known = HashMap::new();
    let mut live = |pid, start| {
        *known
            .entry((pid, start))
            .or_insert_with(|| live(pid, start))
    };
    m.processes.retain(|(pid, start, _)| live(*pid, *start));
    // One task snapshot per process incarnation, confined to this transaction.
    // Avoid rereading the whole remote thread record for every tid under the lock.
    let mut tasks: HashMap<(i32, Start), HashSet<i32>> = HashMap::new();
    m.threads.retain(|(tid, start, _)| {
        let Some(owner) = super::pidns::tids::holder(*tid) else {
            return false;
        };
        tasks
            .entry((owner, *start))
            .or_insert_with(|| {
                if live(owner, *start) {
                    tids(owner).into_iter().collect()
                } else {
                    HashSet::new()
                }
            })
            .contains(tid)
    });
}

/// The group of thread `tid`: its own, else its process's, else the root.
fn group_of(m: &Membership, tid: i32) -> String {
    group_for_owner(m, tid, super::thread::owner(tid)).to_owned()
}

fn group_for_owner(m: &Membership, tid: i32, owner: i32) -> &str {
    m.threads
        .iter()
        .find(|(t, ..)| *t == tid)
        .or_else(|| m.processes.iter().find(|(p, ..)| *p == owner))
        .map_or("/", |(.., g)| g.as_str())
}

/// The group of thread `tid` in the hierarchy at `root`.
pub(crate) fn group_in(root: &Path, tid: i32) -> String {
    group_of(&snapshot(root), tid)
}

/// The membership of the hierarchy at `root`.
fn snapshot(root: &Path) -> Membership {
    let _own = super::fork::spawn::own_fds();
    state::read(root).unwrap_or_default()
}

/// Runs `f` on the membership of the hierarchy at `root` under its lock,
/// with exited tasks dropped, and writes back what changed.
fn transact<R>(
    controller: Option<Controller>,
    root: &Path,
    f: impl FnOnce(&mut Membership) -> Result<R, Errno>,
) -> Result<R, Errno> {
    let _own = super::fork::spawn::own_fds();
    let _migration = state::Migration::begin(root)?;
    let text = state::text(root)?;
    let mut m = Membership::parse(&text);
    prune(&mut m);
    let old = m.clone();
    let r = f(&mut m)?;
    let new = m.text();
    if new != text {
        let apply = |from, to| {
            if host::affects_policy(controller) {
                host::update(root, from, to, None)?;
            }
            Ok::<_, Errno>(())
        };
        apply(&old, &m)?;
        if let Err(error) = state::update(root, |_| Some(new)) {
            apply(&m, &old)?;
            return Err(error);
        }
    }
    Ok(r)
}

/// The live tasks of the guest, with their process: `(pid, tid)`.
fn all_tasks() -> Vec<(i32, i32)> {
    super::procfs::pids()
        .into_iter()
        .filter_map(|guest| super::pidns::host_pid(guest).ok())
        .flat_map(|pid| tids(pid).into_iter().map(move |tid| (pid, tid)))
        .collect()
}

/// The live tasks of the guest whose group `old` and `new` may give
/// differently, with their process: those with a thread entry in one and
/// not the other, and the threads of a process with such a process entry.
/// A superset of the tasks whose group changed, found without listing every
/// task of the guest.
fn changed_tasks(old: &Membership, new: &Membership) -> Vec<(i32, i32)> {
    // The ids whose first entry (the one group_of finds) differs.
    fn differing(a: &[(i32, Start, String)], b: &[(i32, Start, String)]) -> HashSet<i32> {
        fn first(entries: &[(i32, Start, String)]) -> HashMap<i32, &str> {
            let mut first = HashMap::new();
            for (id, _, group) in entries {
                first.entry(*id).or_insert(group.as_str());
            }
            first
        }
        let (a, b) = (first(a), first(b));
        a.keys()
            .chain(b.keys())
            .filter(|id| a.get(*id) != b.get(*id))
            .copied()
            .collect()
    }
    let threads = differing(&old.threads, &new.threads);
    let processes = differing(&old.processes, &new.processes);
    let pids: std::collections::BTreeSet<i32> = threads
        .iter()
        .map(|tid| super::thread::owner(*tid))
        .chain(processes.iter().copied())
        .filter(|pid| *pid > 0 && super::pidns::contains(*pid))
        .collect();
    let mut tasks = Vec::new();
    for pid in pids {
        let whole = processes.contains(&pid);
        tasks.extend(
            tids(pid)
                .into_iter()
                .filter(|tid| whole || threads.contains(tid))
                .map(|tid| (pid, tid)),
        );
    }
    tasks
}

/// A tid as the guest numbers it (the main thread's is its pid's).
fn guest_tid(pid: i32, tid: i32) -> i32 {
    if tid == pid {
        super::pidns::guest_pid(pid).unwrap_or(tid)
    } else {
        tid
    }
}

/// The live tasks whose group `within` accepts, with their process. Only
/// the root has tasks that the membership does not list, so another
/// group's are found without listing every task of the guest.
fn tasks_within(m: &Membership, within: impl Fn(&str) -> bool) -> Vec<(i32, i32)> {
    let mut tasks = if within("/") {
        all_tasks()
    } else {
        let listed = |entries: &[(i32, Start, String)]| {
            let entries = entries.iter().filter(|(.., group)| within(group));
            entries.cloned().collect()
        };
        let mut tasks = changed_tasks(
            &Membership::default(),
            &Membership {
                processes: listed(&m.processes),
                threads: listed(&m.threads),
            },
        );
        let mut running = HashMap::new();
        tasks.retain(|&(pid, _)| {
            *running
                .entry(pid)
                .or_insert_with(|| super::pidns::running(pid))
        });
        tasks
    };
    tasks.retain(|&(_, tid)| within(&group_of(m, tid)));
    tasks
}

/// The tasks in group `group`, as `(guest pid, guest tid)`.
fn members(m: &Membership, group: &str) -> Vec<(i32, i32)> {
    let mut v: Vec<(i32, i32)> = tasks_within(m, |of| of == group)
        .into_iter()
        .map(|(pid, tid)| (guest_tid(pid, pid), guest_tid(pid, tid)))
        .collect();
    v.sort_unstable();
    v
}

/// Whether the group at `dir` has tasks (`cgroup_is_populated`, here
/// counting the group itself).
fn populated(root: &Path, dir: &Path) -> bool {
    !members(&snapshot(root), &cgroup_v1::group_path(dir, root)).is_empty()
}

/// What reading the file shows now.
fn content(open: &Open) -> Result<Vec<u8>, Errno> {
    let group = cgroup_v1::group_path(&open.dir, &open.root);
    match open.file {
        File::Tasks | File::Procs => {
            let tasks = members(&snapshot(&open.root), &group);
            let mut ids: Vec<i32> = tasks
                .into_iter()
                .map(|(pid, tid)| if open.file == File::Procs { pid } else { tid })
                .collect();
            ids.dedup();
            Ok(ids
                .iter()
                .map(|id| format!("{id}\n"))
                .collect::<String>()
                .into_bytes())
        }
        File::ResetStats => Err(EINVAL),
        File::Events => {
            let below = format!("{group}/");
            let tasks = tasks_within(&snapshot(&open.root), |of| {
                of == group || group == "/" || of.starts_with(&below)
            });
            Ok(format!("populated {}\n", u8::from(!tasks.is_empty())).into_bytes())
        }
        File::Controllers | File::SubtreeControl => Ok(Vec::new()),
        _ => aim_storage::kernfs::read(open.dir.join(&open.name))
            .map_err(|e| crate::errno::from_darwin(e.raw_os_error().unwrap_or(libc::EIO))),
    }
}

fn may_write(id: &super::cred::Identity, stat: &libc::stat) -> bool {
    let shift = if id.uid[3] == stat.st_uid {
        6
    } else if id.gid[3] == stat.st_gid || id.groups.contains(&stat.st_gid) {
        3
    } else {
        0
    };
    (stat.st_mode as u32 >> shift) & 2 != 0 || id.cap_eff & (1 << 1) != 0
}

/// `cgroup_procs_write_start` and `__cgroup1_procs_write`: the task `text`
/// names (0 for the caller) moves to the group, alone or with its thread
/// group.
fn move_task(open: &Open, text: &str) -> Result<(), Errno> {
    let id: i32 = text.trim().parse().map_err(|_| EINVAL)?;
    let procs = open.file == File::Procs;
    let tid = match id {
        0 if procs => me(),
        0 => super::thread::gettid() as i32,
        1 => super::pidns::host_pid(1).map_err(|e| -e as Errno)?,
        id if id < 0 => return Err(ESRCH),
        id => id,
    };
    let owner = super::thread::owner(tid);
    let start = start_of(owner).ok_or(ESRCH)?;
    if !tids(owner).contains(&tid) {
        return Err(ESRCH);
    }
    if open.controller.is_some()
        && !super::cred::may_attach_task(owner, open.opener.uid[1])
        && !super::cred::capable(CAP_SYS_NICE)
    {
        return Err(EACCES);
    }
    // cpuset_can_attach_check: a cpuset with no cpus or mems takes no task.
    if open.controller == Some(Controller::Cpuset)
        && ["cpus", "mems"].iter().any(|f| {
            aim_storage::kernfs::read_to_string(open.dir.join(f)).is_ok_and(|v| v.trim().is_empty())
        })
    {
        return Err(ENOSPC);
    }
    let group = cgroup_v1::group_path(&open.dir, &open.root);
    // A Linux thread group can span multiple Darwin processes (a clone
    // with its own file table). cgroup.procs migrates every such task.
    let process = if procs {
        super::procrec::tgid(owner)
    } else {
        owner
    };
    let hosts: std::collections::BTreeSet<_> = if procs {
        tids(process)
            .into_iter()
            .map(super::thread::owner)
            // 0: the thread exited since, and is left out
            // (cgroup_migrate_add_task).
            .filter(|pid| *pid != 0)
            .collect()
    } else {
        [owner].into_iter().collect()
    };
    let starts = hosts
        .iter()
        .map(|pid| Ok((*pid, start_of(*pid).ok_or(ESRCH)?)))
        .collect::<Result<Vec<_>, Errno>>()?;
    transact(open.controller, &open.root, |m| {
        if open.controller.is_none() {
            // cgroup_procs_write_permission uses the opener's credentials
            // at the common ancestor, not the migrating process's uid.
            let mut ancestor = open.root.join(group_of(m, owner).trim_start_matches('/'));
            while !open.dir.starts_with(&ancestor) {
                if !ancestor.pop() {
                    return Err(EINVAL);
                }
            }
            let path = ancestor.join("cgroup.procs");
            let guest = vfs::guest_path_of_host(&path).ok_or(EACCES)?;
            let stat = super::attrs::path_stat(&guest)?;
            if !may_write(&open.opener, &stat) {
                return Err(EACCES);
            }
        }
        if procs {
            // Of live processes: the transaction dropped the others.
            m.threads.retain(|(t, ..)| {
                super::pidns::tids::holder(*t).is_none_or(|owner| !hosts.contains(&owner))
            });
            m.processes.retain(|(p, ..)| !hosts.contains(p));
            if group != "/" {
                for (pid, start) in &starts {
                    m.processes.push((*pid, *start, group.clone()));
                }
            }
        } else {
            m.threads.retain(|(t, ..)| *t != tid);
            let process = m
                .processes
                .iter()
                .find(|(p, ..)| *p == owner)
                .map_or("/", |(.., g)| g.as_str());
            if process != group {
                m.threads.push((tid, start, group));
            }
        }
        Ok(())
    })
}

fn write_at(open: &Open, input: &[u8], offset: u64) -> i64 {
    let result = match open.file {
        File::Tasks | File::Procs => std::str::from_utf8(input)
            .map_err(|_| EINVAL)
            .and_then(|t| move_task(open, t)),
        File::SubtreeControl => {
            let text = std::str::from_utf8(input).map_err(|_| EINVAL);
            text.and_then(|t| {
                // cgroup_subtree_control_write: no v2 controller is
                // available (the resource controllers are bound to v1).
                match t.split_whitespace().next() {
                    None => Ok(()),
                    Some(word) if !word.starts_with(['+', '-']) || word.len() == 1 => Err(EINVAL),
                    Some(_) => Err(crate::errno::ENOENT),
                }
            })
        }
        File::Events | File::Controllers => Err(EACCES),
        // cgroup_release_agent_write: the agent runs with every capability.
        File::ReleaseAgent if !super::cred::capable(CAP_SYS_ADMIN) => Err(EPERM),
        file => transact(open.controller, &open.root, |m| {
            let path = open.dir.join(&open.name);
            let before = aim_storage::kernfs::read(&path).map_err(io_error)?;
            let effective = match file {
                File::Cpus => Some(open.dir.join("effective_cpus")),
                File::Mems => Some(open.dir.join("effective_mems")),
                _ => None,
            };
            let effective_before = effective
                .as_ref()
                .map(aim_storage::kernfs::read)
                .transpose()
                .map_err(io_error)?;
            cgroup_v1::write(
                file,
                &open.dir,
                &open.root,
                input,
                offset,
                matches!(
                    file,
                    File::Cpus | File::Mems | File::CpuExclusive | File::MemExclusive
                ) && !members(m, &cgroup_v1::group_path(&open.dir, &open.root)).is_empty(),
            )?;
            let affects_policy = matches!(
                file,
                File::Shares
                    | File::Idle
                    | File::UclampMin
                    | File::UclampMax
                    | File::UclampLatencySensitive
                    | File::PrioClass
            );
            if affects_policy && let Err(error) = host::update(&open.root, m, m, Some(&open.dir)) {
                aim_storage::kernfs::write(path, before).map_err(io_error)?;
                if let Some((path, before)) = effective.zip(effective_before) {
                    aim_storage::kernfs::write(path, before).map_err(io_error)?;
                }
                host::update(&open.root, m, m, Some(&open.dir))?;
                return Err(error);
            }
            Ok(())
        }),
    };
    match result {
        Ok(()) => input.len() as i64,
        Err(e) => -(e as i64),
    }
}

fn gather(iov: &[libc::iovec]) -> Result<Vec<u8>, i32> {
    super::user_memory::gather(iov)
}

fn scatter(iov: &[libc::iovec], bytes: &[u8]) -> Result<usize, i32> {
    super::user_memory::scatter(iov, bytes)
}

/// A read at `pos` (the file's position when None).
pub fn read(fd: i32, open: &Open, iov: &[libc::iovec], pos: Option<u64>) -> i64 {
    let bytes = user_try!(content(open));
    let _guard = open.io.lock().unwrap();
    super::control::at_offset(fd, pos, |at| {
        let at = at.min(bytes.len() as u64) as usize;
        user_try!(scatter(iov, &bytes[at..])) as i64
    })
}

/// Each write is a value of its own (`cgroup_file_write`).
pub fn write(fd: i32, open: &Open, iov: &[libc::iovec], pos: Option<u64>) -> i64 {
    let input = user_try!(gather(iov));
    let _guard = open.io.lock().unwrap();
    super::control::at_offset(fd, pos, |offset| write_at(open, &input, offset))
}

/// `seq_lseek`: SEEK_SET and SEEK_CUR.
pub fn lseek(fd: i32, open: &Open, offset: i64, whence: i32) -> i64 {
    let _guard = open.io.lock().unwrap();
    super::control::seek(fd, None, offset, whence)
}

/// Makes `fd`, a file `open` just opened at `host` in the hierarchy of
/// `controller` rooted at `root`, a control file.
pub(super) fn opened(fd: i32, host: &Path, controller: Option<Controller>, root: PathBuf) {
    let opener = super::cred::current();
    if let Some(open) = Open::new(controller, root, host, opener) {
        fdtab::insert(fd, Kind::Cgroup(Arc::new(open)));
    }
}

/// After a mkdir at `host` (guest `guest`) in the hierarchy: the new
/// group's control files, owned by the creator unless it is root
/// (`cgroup_kn_set_ugid`).
pub(super) fn made_group(host: &Path, guest: &str) -> Result<(), Errno> {
    let Some((controller, root)) = vfs::cgroup(guest) else {
        return Ok(());
    };
    let parent = host.parent().filter(|_| host != root);
    let made = match controller {
        Some(c) => cgroup_v1::populate(c, host, parent),
        None => aim_storage::cgroup_v2::populate(host, host == root),
    }
    .map_err(|e| crate::errno::from_darwin(e.raw_os_error().unwrap_or(libc::EIO)))?;
    let id = super::cred::current();
    let (uid, gid) = (id.uid[3], id.gid[3]);
    if uid != 0 || gid != 0 {
        for (file, _) in made {
            aim_storage::kernfs::change(
                &file,
                aim_storage::guest_inode::GuestInode {
                    uid: Some(uid),
                    gid: Some(gid),
                    mode: None,
                },
            )
            .map_err(io_error)?;
        }
    }
    Ok(())
}

/// An unlink or rmdir in a hierarchy (`cgroup_rmdir`): a control file
/// cannot go; a group goes with its files unless it is the root or has
/// children or tasks. None outside a hierarchy.
pub(super) fn remove(guest: &str, host: &Path, directory: bool) -> Option<i64> {
    let (_, root) = vfs::cgroup(guest)?;
    if !host.is_dir() {
        return Some(-(if directory { ENOTDIR } else { EPERM } as i64));
    }
    if !directory {
        return Some(-(libc::EISDIR as i64));
    }
    if host == root || !cgroup_v1::children(host).is_empty() || populated(&root, host) {
        return Some(-(EBUSY as i64));
    }
    Some(match aim_storage::kernfs::remove_group(host) {
        Ok(()) => 0,
        Err(e) => -(crate::errno::from_darwin(e.raw_os_error().unwrap_or(libc::EIO)) as i64),
    })
}

/// A rename in a hierarchy (`cgroup1_rename`): a group to a new name in
/// its parent; the tasks in it and below it stay with it. None outside a
/// hierarchy.
pub(super) fn rename(old_guest: &str, old: &Path, new_guest: &str, new: &Path) -> Option<i64> {
    let from = vfs::cgroup(old_guest);
    let to = vfs::cgroup(new_guest);
    let (controller, root) = match (from, to) {
        (None, None) => return None,
        (Some(f), Some(t)) if f == t => f,
        _ => return Some(-(libc::EXDEV as i64)),
    };
    if !old.is_dir() {
        return Some(-(ENOTDIR as i64));
    }
    // cgroup_rename: unified hierarchies cannot be renamed.
    if controller.is_none() {
        return Some(-(EIO as i64));
    }
    if old.parent() != new.parent() {
        return Some(-(EIO as i64));
    }
    if new.exists() {
        return Some(-(libc::EEXIST as i64));
    }
    let (was, now) = (
        cgroup_v1::group_path(old, &root),
        cgroup_v1::group_path(new, &root),
    );
    let result = transact(controller, &root, |m| {
        std::fs::rename(old, new)
            .map_err(|e| crate::errno::from_darwin(e.raw_os_error().unwrap_or(libc::EIO)))?;
        for (.., g) in m.processes.iter_mut().chain(m.threads.iter_mut()) {
            if *g == was {
                *g = now.clone();
            } else if let Some(rest) = g.strip_prefix(&format!("{was}/")) {
                *g = format!("{now}/{rest}");
            }
        }
        Ok(())
    });
    Some(result.map_or_else(|e| -(e as i64), |()| 0))
}

/// `/proc/<pid>/cgroup` of thread `tid` of process `pid` (host): each v1
/// hierarchy, newest first, then the v2 one (`proc_cgroup_show`).
pub fn proc_cgroup(_pid: i32, tid: i32) -> String {
    let mut out = String::new();
    for (controller, root) in vfs::cgroup_v1_hierarchies().into_iter().rev() {
        out.push_str(&format!(
            "{}:{}:{}\n",
            controller.hierarchy_id(),
            controller.name(),
            group_in(&root, tid)
        ));
    }
    let v2 = vfs::kernel_fs_root("cgroup2")
        .map(|root| group_in(&root, tid))
        .unwrap_or_else(|| "/".into());
    out.push_str(&format!("0::{v2}\n"));
    out
}

/// `/proc/<pid>/cpuset`: the task's group in the cpuset hierarchy, the root
/// when none is mounted.
pub fn proc_cpuset(tid: i32) -> String {
    vfs::cgroup_v1_hierarchies()
        .into_iter()
        .find(|(controller, _)| *controller == Controller::Cpuset)
        .map_or_else(|| "/".into(), |(_, root)| group_in(&root, tid))
}

/// A new thread `tid` is in its creator's group (`cgroup_post_fork`).
pub fn thread_created(creator: i32, tid: i32) -> Result<(), Errno> {
    let _own = super::fork::spawn::own_fds();
    let roots = hierarchies();
    let Some((_, first)) = roots.first() else {
        return Ok(());
    };
    let start = own_start().ok_or(ESRCH)?;
    state::beside_moves(first, || {
        for (_, root) in &roots {
            state::inherit(root, creator, tid, start)?;
        }
        if roots.iter().any(|(controller, _)| controller.is_some()) {
            // Writers publish the creator's constraints during a move. The
            // child belongs to exactly the same groups.
            let parent = super::thread::find(creator).ok_or(ESRCH)?;
            host::refresh(&[(tid, host::Policy::of(&parent))])?;
        }
        Ok(())
    })
}

/// Thread `tid` exited: its tid may be given to a new thread of this
/// process, which must not inherit its group.
pub fn thread_gone(tid: i32) {
    for (_, root) in hierarchies() {
        if let Err(error) = state::remove_thread(&root, tid) {
            eprintln!("cgroup thread removal failed for tid {tid}: errno={error}");
        }
    }
}

/// execve: the program's other threads are gone, and with them their own
/// groups; the main thread's (its tid is the pid) stays.
pub fn exec_reset() {
    let pid = me();
    let other = |t: i32| t != pid && super::thread::owner(t) == pid;
    for (controller, root) in hierarchies() {
        if snapshot(&root).threads.iter().any(|(t, ..)| other(*t)) {
            let _ = transact(controller, &root, |m| {
                m.threads.retain(|(t, ..)| !other(*t));
                Ok(())
            });
        }
    }
}

/// Fork: the child is in the forking thread's groups. The fork keeps
/// other forks out.
pub(super) fn fork_save(w: &mut super::fork_state::Writer) {
    let tid = super::thread::gettid() as i32;
    let groups: Vec<(Option<Controller>, String)> = hierarchies()
        .into_iter()
        .map(|(c, root)| (c, group_of(&state::read(&root).unwrap_or_default(), tid)))
        .filter(|(_, g)| g != "/")
        .collect();
    w.seq(groups.into_iter(), |w, (c, g)| {
        w.str(controller_name(c));
        w.str(&g);
    });
}

pub(super) fn fork_restore(r: &mut super::fork_state::Reader) {
    let groups = r.seq(|r| (r.str(), r.str()));
    if groups.is_empty() {
        return;
    }
    let Some(start) = own_start() else {
        return;
    };
    let pid = me();
    for (c, root) in hierarchies() {
        let Some((_, group)) = groups.iter().find(|(name, _)| name == controller_name(c)) else {
            continue;
        };
        if let Err(error) = transact(c, &root, |m| {
            m.processes.retain(|(p, ..)| *p != pid);
            m.threads.retain(|(t, ..)| super::thread::owner(*t) != pid);
            m.processes.push((pid, start, group.clone()));
            Ok(())
        }) {
            r.invalidate();
            eprintln!("cgroup fork restore: errno {error}");
        }
    }
}

/// Rebuild host policy at process startup and on scheduler changes.
/// The membership remains the owner; these cache fields are not fork state.
pub fn refresh_own() -> Result<(), Errno> {
    let Some((_, root)) = vfs::cgroup_v1_hierarchies().into_iter().next() else {
        return Ok(());
    };
    let _own = super::fork::spawn::own_fds();
    // A full refresh must not publish a snapshot taken partway through
    // another thread's inheritance across hierarchies.
    let _migration = state::Migration::begin(&root)?;
    let state = state::read(&root)?;
    host::refresh(&host::policies(&root, &state, me())?)
}

/// Fork carries the opener's credentials. The inherited descriptor owns the offset.
pub(super) fn save_open(w: &mut super::fork_state::Writer, open: &Open) {
    w.str(controller_name(open.controller));
    w.path(&open.root);
    w.path(&open.dir.join(&open.name));
    w.str(&open.opener.to_text());
}

pub(super) fn restore_open(r: &mut super::fork_state::Reader) -> Option<Arc<Open>> {
    let name = r.str();
    let controller = if name == "cgroup2" {
        None
    } else {
        Some(Controller::from_name(&name)?)
    };
    let root = r.path();
    let host = r.path();
    let opener = super::cred::Identity::parse(&r.str()).ok()?;
    let open = Open::new(controller, root, &host, opener)?;
    Some(Arc::new(open))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_thread_is_in_its_own_group_else_its_processes() {
        let owner = me();
        let m = Membership {
            processes: vec![(owner, (0, 0), "/background".into())],
            threads: vec![(owner, (0, 0), "/top-app".into())],
        };
        assert_eq!(group_of(&m, owner), "/top-app");
        assert_eq!(group_of(&Membership::default(), owner), "/");
        let only_process = Membership {
            processes: m.processes.clone(),
            threads: Vec::new(),
        };
        assert_eq!(group_of(&only_process, owner), "/background");
    }

    #[test]
    fn verified_owner_supplies_the_group_only_without_a_thread_override() {
        let m = Membership {
            processes: vec![
                (10, (0, 0), "/background".into()),
                (20, (0, 0), "/other".into()),
            ],
            threads: vec![(21, (0, 0), "/".into())],
        };
        assert_eq!(group_for_owner(&m, 23, 10), "/background");
        assert_eq!(group_for_owner(&m, 21, 10), "/");
        assert_eq!(group_for_owner(&m, 22, 30), "/");
    }

    #[test]
    fn a_groups_tasks_are_the_live_ones_whose_first_entry_names_it() {
        let start = own_start().unwrap();
        let mut m = Membership {
            processes: vec![
                (me(), start, "/a/b".into()),
                (me(), start, "/shadowed".into()),
                (i32::MAX, (1, 1), "/exited".into()),
            ],
            threads: Vec::new(),
        };
        let own = |m: &Membership, group: &str| {
            let mut tasks = tasks_within(m, |of| of == group);
            tasks.retain(|&(pid, _)| pid == me());
            tasks
        };
        assert!(own(&m, "/a/b").contains(&(me(), me())));
        assert!(tasks_within(&m, |of| of.starts_with("/a/")).contains(&(me(), me())));
        assert!(tasks_within(&m, |of| of == "/shadowed").is_empty());
        assert!(tasks_within(&m, |of| of == "/exited").is_empty());
        assert!(!own(&m, "/").contains(&(me(), me())));
        m.threads.push((me(), start, "/".into()));
        assert!(!own(&m, "/a/b").contains(&(me(), me())));
        assert!(own(&m, "/").contains(&(me(), me())));
    }

    /// A membership change affects the tasks whose first entry it changes,
    /// and only live ones of the guest.
    #[test]
    fn a_membership_change_names_the_tasks_it_may_move() {
        let start = own_start().unwrap();
        let base = Membership {
            processes: vec![(me(), start, "/a".into())],
            threads: Vec::new(),
        };
        assert!(changed_tasks(&base, &base).is_empty());
        let moved = Membership {
            processes: base.processes.clone(),
            threads: vec![(me(), start, "/b".into())],
        };
        assert_eq!(changed_tasks(&base, &moved), vec![(me(), me())]);
        // A later entry of a thread is not the one its group comes from.
        let mut shadowed = moved.clone();
        shadowed.threads.push((me(), start, "/c".into()));
        assert!(changed_tasks(&moved, &shadowed).is_empty());
        let other = Membership {
            processes: vec![(me(), start, "/c".into())],
            threads: Vec::new(),
        };
        assert_eq!(changed_tasks(&base, &other), vec![(me(), me())]);
        let mut foreign = base.clone();
        foreign.processes.push((i32::MAX, (1, 1), "/x".into()));
        assert!(changed_tasks(&base, &foreign).is_empty());
    }

    #[test]
    fn exited_tasks_leave_the_membership() {
        let start = own_start().unwrap();
        let mut m = Membership {
            processes: vec![(me(), start, "/a".into()), (me(), (1, 1), "/b".into())],
            threads: vec![
                (me(), start, "/live".into()),
                (me(), (1, 1), "/reused".into()),
            ],
        };
        prune(&mut m);
        assert_eq!(m.processes, vec![(me(), start, "/a".to_string())]);
        assert_eq!(m.threads, vec![(me(), start, "/live".to_string())]);
    }
}
