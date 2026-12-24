//! Process identity: user and group ids, supplementary groups,
//! capabilities, securebits and the attributes init sets before `execv`
//! (seclabel, priority, oom_score_adj, rlimits), with Linux semantics.
//!
//! Darwin runs every guest process as the host user, so the guest's
//! credentials are a model of their own. A process starts from the
//! identity supplied by aim-guest-init (`linux-run --identity-text`,
//! `docs/guest-init-contract.md` section 4), or as root with every
//! capability when started without one. The set*id calls, `setgroups`,
//! `capset` and the capability prctls change it under the kernel's rules
//! (`kernel/sys.c`, `security/commoncap.c`).
//!
//! - fork: the parent publishes the child's inherited credentials before
//!   releasing it. Peers read the boot table keyed by PID and start time.
//! - exec: the state after the exec capability transform travels on
//!   `linux-run`'s command line (`--identity-text`).

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

use crate::errno::{EACCES, EFAULT, EINVAL, EPERM, ESRCH};

mod capability;
mod ids;
mod limits;
mod priority;

pub use capability::{capget, capset, prctl};
pub use ids::{getgroups, getresid, getuid, setfsid, setgroups, setid, setreid, setresid};
pub use limits::{own_rlimit, prlimit, rlimit_of};
use priority::THREAD_NICE;
#[cfg(test)]
use priority::renice_permission;
pub(super) use priority::{forget_nice, inherit_nice, own_priority};
pub use priority::{getpriority, setpriority, thread_nice};

/// Highest capability of the kernel we present (CAP_CHECKPOINT_RESTORE).
pub const CAP_LAST_CAP: u32 = 40;
const CAP_FULL: u64 = (1 << (CAP_LAST_CAP + 1)) - 1;
const CAP_KILL: u32 = 5;
const CAP_SETGID: u32 = 6;
const CAP_SETUID: u32 = 7;
const CAP_SETPCAP: u32 = 8;
const CAP_SYS_PTRACE: u32 = 19;
pub(super) const CAP_SYS_ADMIN: u32 = 21;
pub(super) const CAP_IPC_LOCK: u32 = 14;
pub(super) const CAP_SYS_NICE: u32 = 23;
const RLIMIT_NICE: usize = 13;
pub(super) const CAP_DAC_OVERRIDE: u32 = 1;
pub(super) const CAP_DAC_READ_SEARCH: u32 = 2;
const CAP_SYS_RESOURCE: u32 = 24;
/// Capabilities that follow the fsuid (CAP_FS_MASK).
const CAP_FS_MASK: u64 =
    (1 << 0) | (1 << 1) | (1 << 2) | (1 << 3) | (1 << 4) | (1 << 9) | (1 << 27) | (1 << 32);

const SECBIT_NOROOT: u32 = 1 << 0;
const SECBIT_NO_SETUID_FIXUP: u32 = 1 << 2;
const SECBIT_KEEP_CAPS: u32 = 1 << 4;
/// The three flags and their `*_LOCKED` companions.
const SECBITS_MASK: u32 = 0x3f;

const NGROUPS_MAX: usize = 65536;
/// Linux RLIM_NLIMITS.
const RLIM_NLIMITS: usize = 16;
const RLIMIT_NOFILE: usize = 7;
const RLIMIT_DATA: usize = 2;
const RLIMIT_AS: usize = 9;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Identity {
    /// The service (or `exec` name) it was started for.
    pub service: String,
    /// Real, effective, saved and filesystem uid.
    pub uid: [u32; 4],
    /// Real, effective, saved and filesystem gid.
    pub gid: [u32; 4],
    /// Supplementary groups in `setgroups` order.
    pub groups: Vec<u32>,
    pub cap_eff: u64,
    pub cap_perm: u64,
    pub cap_inh: u64,
    pub cap_bset: u64,
    pub cap_amb: u64,
    pub securebits: u32,
    /// SELinux label; empty when init would take it from the file context.
    pub seclabel: String,
    /// Nice value.
    pub priority: i32,
    pub oom_score_adj: i32,
    /// Limits set by init or the guest, per Linux resource (soft, hard);
    /// None: the host's.
    pub rlimits: [Option<(u64, u64)>; RLIM_NLIMITS],
}

impl Default for Identity {
    /// A process started as root: every capability.
    fn default() -> Identity {
        Identity {
            service: String::new(),
            uid: [0; 4],
            gid: [0; 4],
            groups: Vec::new(),
            cap_eff: CAP_FULL,
            cap_perm: CAP_FULL,
            cap_inh: 0,
            cap_bset: CAP_FULL,
            cap_amb: 0,
            securebits: 0,
            seclabel: String::new(),
            priority: 0,
            oom_score_adj: 0,
            rlimits: [None; RLIM_NLIMITS],
        }
    }
}

fn num(v: &str) -> Result<u64, String> {
    match v.strip_prefix("0x") {
        Some(hex) => u64::from_str_radix(hex, 16),
        None => v.parse(),
    }
    .map_err(|e| format!("'{v}': {e}"))
}

fn limit(v: &str) -> Result<u64, String> {
    if v == "unlimited" {
        Ok(u64::MAX)
    } else {
        num(v)
    }
}

fn limit_text(v: u64) -> String {
    if v == u64::MAX {
        "unlimited".into()
    } else {
        v.to_string()
    }
}

impl Identity {
    /// Parse the identity file format (`# aim-guest-init identity v1`).
    /// Besides the contract's keys, `euid`, `egid`, `suid`, `sgid` and
    /// `securebits` carry state a process can reach on its own; unknown
    /// keys are ignored.
    pub fn parse(text: &str) -> Result<Identity, String> {
        let mut id = Identity::default();
        let (mut euid, mut egid, mut suid, mut sgid) = (None, None, None, None);
        let mut caps_given = false;
        for line in text.lines() {
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let (key, value) = line
                .split_once('\t')
                .ok_or_else(|| format!("bad line '{line}'"))?;
            match key {
                "service" => id.service = value.into(),
                "uid" => id.uid = [num(value)? as u32; 4],
                "gid" => id.gid = [num(value)? as u32; 4],
                "euid" => euid = Some(num(value)? as u32),
                "egid" => egid = Some(num(value)? as u32),
                "suid" => suid = Some(num(value)? as u32),
                "sgid" => sgid = Some(num(value)? as u32),
                "groups" => {
                    id.groups = value
                        .split(' ')
                        .filter(|s| !s.is_empty())
                        .map(|g| num(g).map(|g| g as u32))
                        .collect::<Result<_, _>>()?
                }
                "cap_effective" | "cap_permitted" | "cap_inheritable" | "cap_ambient"
                | "cap_bounding" => {
                    if !caps_given {
                        (id.cap_eff, id.cap_perm, id.cap_inh, id.cap_amb) = (0, 0, 0, 0);
                        caps_given = true;
                    }
                    let v = num(value)? & CAP_FULL;
                    match key {
                        "cap_effective" => id.cap_eff = v,
                        "cap_permitted" => id.cap_perm = v,
                        "cap_inheritable" => id.cap_inh = v,
                        "cap_ambient" => id.cap_amb = v,
                        _ => id.cap_bset = v,
                    }
                }
                "securebits" => id.securebits = num(value)? as u32 & SECBITS_MASK,
                "seclabel" => id.seclabel = value.into(),
                "priority" => id.priority = value.parse().map_err(|e| format!("{e}"))?,
                "oom_score_adj" => id.oom_score_adj = value.parse().map_err(|e| format!("{e}"))?,
                "rlimit" => {
                    let f: Vec<&str> = value.split('\t').collect();
                    let [res, soft, hard] = f[..] else {
                        return Err(format!("bad rlimit '{value}'"));
                    };
                    let res = num(res)? as usize;
                    if res < RLIM_NLIMITS {
                        id.rlimits[res] = Some((limit(soft)?, limit(hard)?));
                    }
                }
                _ => {}
            }
        }
        if let Some(e) = euid {
            id.uid[1..].fill(e);
        }
        if let Some(e) = egid {
            id.gid[1..].fill(e);
        }
        if let Some(s) = suid {
            id.uid[2] = s;
        }
        if let Some(s) = sgid {
            id.gid[2] = s;
        }
        if !caps_given && id.uid[1] != 0 {
            // init leaves a non-root service without a `capabilities` line
            // with no capability.
            (id.cap_eff, id.cap_perm) = (0, 0);
        }
        Ok(id)
    }

    /// The identity file text. Filesystem ids are not kept: they follow
    /// the effective ones, as saved ids do after exec.
    pub fn to_text(&self) -> String {
        use std::fmt::Write as _;
        let mut out = String::from("# aim-guest-init identity v1\n");
        let _ = writeln!(out, "service\t{}", self.service);
        let _ = writeln!(out, "uid\t{}", self.uid[0]);
        let _ = writeln!(out, "gid\t{}", self.gid[0]);
        if self.uid[1] != self.uid[0] {
            let _ = writeln!(out, "euid\t{}", self.uid[1]);
        }
        if self.gid[1] != self.gid[0] {
            let _ = writeln!(out, "egid\t{}", self.gid[1]);
        }
        if self.uid[2] != self.uid[1] {
            let _ = writeln!(out, "suid\t{}", self.uid[2]);
        }
        if self.gid[2] != self.gid[1] {
            let _ = writeln!(out, "sgid\t{}", self.gid[2]);
        }
        let groups: Vec<String> = self.groups.iter().map(u32::to_string).collect();
        let _ = writeln!(out, "groups\t{}", groups.join(" "));
        let _ = writeln!(out, "cap_effective\t{:#x}", self.cap_eff);
        let _ = writeln!(out, "cap_permitted\t{:#x}", self.cap_perm);
        let _ = writeln!(out, "cap_inheritable\t{:#x}", self.cap_inh);
        let _ = writeln!(out, "cap_ambient\t{:#x}", self.cap_amb);
        let _ = writeln!(out, "cap_bounding\t{:#x}", self.cap_bset);
        if self.securebits != 0 {
            let _ = writeln!(out, "securebits\t{:#x}", self.securebits);
        }
        let _ = writeln!(out, "seclabel\t{}", self.seclabel);
        let _ = writeln!(out, "priority\t{}", self.priority);
        let _ = writeln!(out, "oom_score_adj\t{}", self.oom_score_adj);
        for (res, l) in self.rlimits.iter().enumerate() {
            if let Some((soft, hard)) = l {
                let _ = writeln!(
                    out,
                    "rlimit\t{res}\t{}\t{}",
                    limit_text(*soft),
                    limit_text(*hard)
                );
            }
        }
        out
    }

    pub(super) fn capable(&self, cap: u32) -> bool {
        self.cap_eff & (1 << cap) != 0
    }

    /// Credentials after execve of a file with no capabilities and no
    /// set-id bits (`cap_bprm_creds_from_file`).
    pub fn exec_transform(&mut self) {
        self.uid[2] = self.uid[1];
        self.uid[3] = self.uid[1];
        self.gid[2] = self.gid[1];
        self.gid[3] = self.gid[1];
        let root = self.securebits & SECBIT_NOROOT == 0 && (self.uid[0] == 0 || self.uid[1] == 0);
        self.cap_amb &= self.cap_perm & self.cap_inh;
        if root {
            self.cap_perm = (self.cap_inh | self.cap_bset | self.cap_amb) & CAP_FULL;
            self.cap_eff = if self.uid[1] == 0 {
                self.cap_perm
            } else {
                self.cap_amb
            };
        } else {
            self.cap_perm = self.cap_amb;
            self.cap_eff = self.cap_amb;
        }
        self.securebits &= !SECBIT_KEEP_CAPS;
    }

    /// `cap_emulate_setxuid`: capability fixups after the uids changed.
    fn fix_setuid(&mut self, old: [u32; 4]) {
        if self.securebits & SECBIT_NO_SETUID_FIXUP != 0 {
            return;
        }
        if (old[0] == 0 || old[1] == 0 || old[2] == 0)
            && self.uid[0] != 0
            && self.uid[1] != 0
            && self.uid[2] != 0
        {
            if self.securebits & SECBIT_KEEP_CAPS == 0 {
                self.cap_perm = 0;
                self.cap_eff = 0;
            }
            self.cap_amb = 0;
        }
        if old[1] == 0 && self.uid[1] != 0 {
            self.cap_eff = 0;
        }
        if old[1] != 0 && self.uid[1] == 0 {
            self.cap_eff = self.cap_perm;
        }
    }

    fn fix_setfsuid(&mut self, old_fs: u32) {
        if self.securebits & SECBIT_NO_SETUID_FIXUP != 0 {
            return;
        }
        if old_fs == 0 && self.uid[3] != 0 {
            self.cap_eff &= !CAP_FS_MASK;
        }
        if old_fs != 0 && self.uid[3] == 0 {
            self.cap_eff |= self.cap_perm & CAP_FS_MASK;
        }
    }
}

static STATE: Mutex<Option<Identity>> = Mutex::new(None);
/// The `by-pid` directory: the identity of each process, by host pid.
static BY_PID: OnceLock<PathBuf> = OnceLock::new();

/// uid, euid, gid and egid, read by the lean syscall path in `trampoline.S`.
pub static IDS: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

// Descriptor publication can hold the lifecycle lock. Avoid taking the
// identity lock in the opposite order to credential publication.
static NOFILE: AtomicU64 = AtomicU64::new(u64::MAX);

pub(super) fn fd_limit() -> u64 {
    // A process agent imports slots allocated by another CLONE_FILES
    // member. Its own soft limit only applies to its guest syscalls.
    if crate::context::current_ctx().is_null() {
        return u64::MAX;
    }
    NOFILE.load(Ordering::Relaxed)
}

fn publish(id: &Identity) {
    NOFILE.store(
        id.rlimits[RLIMIT_NOFILE].map_or(u64::MAX, |l| l.0),
        Ordering::Relaxed,
    );
    for (slot, v) in IDS.iter().zip([id.uid[0], id.uid[1], id.gid[0], id.gid[1]]) {
        slot.store(v as u64, Ordering::Relaxed);
    }
}

use aim_storage::process_identity;
pub(super) fn reopen_fork_entry(nice: i32) -> Result<(), i32> {
    let dir = BY_PID.get().ok_or(crate::errno::ENOENT)?;
    process_identity::publish(dir, unsafe { libc::getpid() }, &current().to_text())
        .map_err(|e| crate::errno::from_darwin(e.raw_os_error().unwrap_or(libc::EIO)))?;
    // The caller becomes the only thread and its nice becomes the leader's.
    THREAD_NICE.lock().unwrap().clear();
    with(|id| id.priority = nice);
    Ok(())
}

fn write_own_entry(id: &Identity) {
    if let Some(dir) = BY_PID.get()
        && let Err(e) = process_identity::publish(dir, unsafe { libc::getpid() }, &id.to_text())
    {
        eprintln!("identity publication: {e}");
    }
}
fn read_entry(pid: i32) -> Option<Identity> {
    let dir = BY_PID.get()?;
    process_identity::with_entry(&dir.join(pid.to_string()), |text| {
        Identity::parse(text).ok()
    })
    .ok()?
}

/// execve in place: the new program's credentials
/// ([`Identity::exec_transform`]).
pub fn exec() {
    let mut g = STATE.lock().unwrap();
    let id = g.get_or_insert_with(Identity::default);
    id.exec_transform();
    publish(id);
    write_own_entry(id);
}

/// Set this process's identity at start-up. `by_pid` is the process table
/// directory, when the process belongs to one; its entry is written there.
pub fn init(id: Identity, by_pid: Option<PathBuf>) {
    publish(&id);
    // init sets a service's value as root, with CAP_SYS_RESOURCE, which
    // makes it the floor too (`__set_oom_adj`).
    super::procrec::set_oom([id.oom_score_adj, id.oom_score_adj]);
    if let Some(d) = by_pid {
        let _ = BY_PID.set(d);
        write_own_entry(&id);
    }
    *STATE.lock().unwrap() = Some(id);
}

pub fn by_pid_dir() -> Option<&'static PathBuf> {
    BY_PID.get()
}
/// Establish an actual kernel roster for standalone native owners, without
/// declaring namespace init or changing this process's credentials.
pub(crate) fn publish_current_for_owner(
    directory: &std::path::Path,
) -> Result<PathBuf, crate::errno::Errno> {
    use std::{
        io,
        os::unix::fs::{DirBuilderExt, MetadataExt},
    };
    let io =
        |error: io::Error| crate::errno::from_darwin(error.raw_os_error().unwrap_or(libc::EIO));
    if BY_PID.get().is_none() {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(directory)
            .map_err(io)?;
        let metadata = std::fs::symlink_metadata(directory).map_err(io)?;
        if !metadata.is_dir()
            || metadata.uid() != unsafe { libc::geteuid() }
            || metadata.mode() & 0o077 != 0
        {
            return Err(crate::errno::EPERM);
        }
        let directory = std::fs::canonicalize(directory).map_err(io)?;
        if crate::vfs::guest_path_of_host(&directory).is_some() {
            return Err(crate::errno::EPERM);
        }
        let _ = BY_PID.set(directory);
    }
    let table = BY_PID.get().ok_or(crate::errno::EIO)?;
    let namespace = crate::vfs::mount_namespace_id().ok_or(crate::errno::ENODEV)?;
    let process =
        aim_storage::process_namespace::ProcessIdentity::running(unsafe { libc::getpid() })
            .map_err(io)?;
    aim_storage::process_namespace::register_mount_namespace(table, process, &namespace)
        .map_err(io)?;
    let identity = current();
    let text = identity.to_text();
    process_identity::publish(table, process.host_pid, &text).map_err(io)?;
    let actual = aim_storage::posix_broker::read_credentials(table, process).map_err(io)?;
    if actual.effective_uid != identity.uid[1] || actual.effective_capabilities != identity.cap_eff
    {
        return Err(crate::errno::EIO);
    }
    Ok(table.clone())
}

/// The soft RLIMIT_AS and the RLIMIT_DATA pair the layer enforces
/// (`vm_account`); an unrecorded limit is unlimited, as getrlimit
/// reports it.
pub(super) fn memory_limits() -> super::vm_account::Limits {
    read(|id| super::vm_account::Limits {
        address_space: id.rlimits[RLIMIT_AS].map_or(u64::MAX, |l| l.0),
        data: id.rlimits[RLIMIT_DATA].unwrap_or((u64::MAX, u64::MAX)),
    })
}

fn read<R>(f: impl FnOnce(&Identity) -> R) -> R {
    f(STATE.lock().unwrap().get_or_insert_with(Identity::default))
}

/// Run a change; a changed identity is republished.
fn with<R>(f: impl FnOnce(&mut Identity) -> R) -> R {
    let mut g = STATE.lock().unwrap();
    let id = g.get_or_insert_with(Identity::default);
    let before = id.clone();
    let r = f(id);
    if *id != before {
        publish(id);
        write_own_entry(id);
    }
    r
}

/// A copy of this process's identity.
pub fn current() -> Identity {
    read(|id| id.clone())
}

/// A new SELinux context for the process (a write to `attr/current`).
pub fn set_seclabel(label: &str) {
    with(|id| id.seclabel = label.to_string());
}

/// Whether the process has capability `cap` in its effective set.
pub fn capable(cap: u32) -> bool {
    read(|id| id.capable(cap))
}

/// Fork: the identity, the process table and the forking thread's nice
/// value (the child's main thread has it).
pub(super) fn fork_save(w: &mut super::fork_state::Writer) {
    w.str(&current().to_text());
    w.opt(BY_PID.get(), |w, d| w.path(d));
    let tid = super::thread::gettid() as i32;
    w.opt(Some(thread_nice(tid)), |w, n| w.i32(n));
    // The child has the parent's signal struct.
    let [adj, min] = super::procrec::oom();
    w.i32(adj);
    w.i32(min);
}

pub(super) fn fork_restore(r: &mut super::fork_state::Reader) {
    let mut id = Identity::parse(&r.str()).unwrap_or_default();
    let by_pid = r.opt(|r| r.path());
    if let Some(nice) = r.opt(|r| r.i32()) {
        id.priority = nice;
    }
    let oom = [r.i32(), r.i32()];
    init(id, by_pid);
    super::procrec::set_oom(oom);
}

/// In the parent of a fork: the child's entry, before the child takes its
/// state, so the pid is in the process table as soon as anyone can know
/// it. The child keeps it and writes it again when it starts.
pub(super) fn note_child(pid: i32) -> Result<(), i32> {
    if let Some(dir) = BY_PID.get() {
        process_identity::publish(dir, pid, &current().to_text())
            .map_err(|e| crate::errno::from_darwin(e.raw_os_error().unwrap_or(libc::EIO)))?;
    }
    Ok(())
}

/// The process `pid` is gone (exited or reaped): drop its entry and
/// record.
pub(super) fn forget(pid: i32) {
    if let Some(dir) = BY_PID.get() {
        if let Err(e) = process_identity::forget(dir, pid) {
            eprintln!("identity retirement: {e}");
        }
    }
    super::procrec::forget(pid);
}

/// Credentials of a peer process, as `SO_PEERCRED` and `SCM_CREDENTIALS`
/// report them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PeerCred {
    pub pid: i32,
    pub uid: u32,
    pub gid: u32,
}

/// The identity of host process `pid`: this process's, or its entry in the
/// process table.
pub(super) fn identity_of(pid: i32) -> Option<Identity> {
    // SAFETY: trivial.
    if pid == unsafe { libc::getpid() } {
        return Some(current());
    }
    read_entry(pid)
}

/// The effective ids of host process `pid` from the process table. A pid
/// with no entry is reported as root.
pub fn peer(pid: i32) -> PeerCred {
    // Datagram credentials need only the current effective IDs, not a
    // copy of all groups, capabilities and the SELinux context.
    if pid == unsafe { libc::getpid() } {
        return read(|id| PeerCred {
            pid,
            uid: id.uid[1],
            gid: id.gid[1],
        });
    }
    let id = read_entry(pid);
    let (uid, gid) = id.map_or((0, 0), |id| (id.uid[1], id.gid[1]));
    PeerCred { pid, uid, gid }
}

/// The real uid of host process `pid` from the process table, as a signal
/// it sends carries it (`si_uid`).
pub fn real_uid_of(pid: i32) -> Option<u32> {
    identity_of(pid).map(|id| id.uid[0])
}

pub(super) fn child_uid(pid: i32) -> Option<u32> {
    let text = process_identity::exit_record(BY_PID.get()?, pid).ok()??;
    Some(Identity::parse(&text).ok()?.uid[0])
}

/// The credentials of process `pid` of the namespace, for a permission
/// check: a pid with no entry is root.
fn target(pid: i32) -> Identity {
    identity_of(pid).unwrap_or_default()
}

/// `kill_ok_by_cred` (kernel/signal.c): the caller's real or effective uid
/// is the target's real or saved uid, or it has CAP_KILL.
pub fn may_signal(pid: i32) -> bool {
    let t = target(pid);
    read(|id| {
        id.capable(CAP_KILL)
            || [id.uid[0], id.uid[1]]
                .iter()
                .any(|u| *u == t.uid[0] || *u == t.uid[2])
    })
}

/// `sigio_perm` (fs/fcntl.c): an O_ASYNC owner set by a caller with real
/// and effective uids `uid` and `euid` may be signalled in process `pid`
/// when that euid is root or either uid is the target's real or saved uid.
pub fn may_signal_io(pid: i32, uid: u32, euid: u32) -> bool {
    let t = target(pid);
    euid == 0 || [uid, euid].iter().any(|u| *u == t.uid[0] || *u == t.uid[2])
}

/// `__ptrace_may_access` (kernel/ptrace.c) but for the dumpable rule: the
/// caller's real ids (with `fs`, its filesystem ids) are each of the
/// target's real, effective and saved ids, or it has CAP_SYS_PTRACE.
pub fn may_ptrace(pid: i32, fs: bool) -> bool {
    let t = target(pid);
    read(|id| {
        let (u, g) = if fs {
            (id.uid[3], id.gid[3])
        } else {
            (id.uid[0], id.gid[0])
        };
        id.capable(CAP_SYS_PTRACE)
            || (t.uid[..3].iter().all(|&x| x == u) && t.gid[..3].iter().all(|&x| x == g))
    })
}

/// `in_group_p` (kernel/groups.c), with the filesystem gid.
pub fn in_group(gid: u32) -> bool {
    read(|id| id.gid[3] == gid || id.groups.contains(&gid))
}

/// `__cgroup1_procs_write`: an opener with effective uid `euid` (root, or
/// the target's real or saved uid) may move process `pid`; CAP_SYS_NICE is
/// the caller's to check.
pub fn may_attach_task(pid: i32, euid: u32) -> bool {
    let t = target(pid);
    euid == 0 || euid == t.uid[0] || euid == t.uid[2]
}

/// `set_one_prio_perm` and the scheduler's `check_same_owner`
/// (kernel/sys.c, kernel/sched/syscalls.c): the caller's effective uid is
/// the target's real or effective uid, or it has CAP_SYS_NICE.
pub fn may_renice(pid: i32) -> bool {
    let t = target(pid);
    read(|id| id.capable(CAP_SYS_NICE) || id.uid[1] == t.uid[0] || id.uid[1] == t.uid[1])
}

/// `check_prlimit_permission` (kernel/sys.c): the caller's real uid and
/// gid are each of the target's real, effective and saved ids, or it has
/// CAP_SYS_RESOURCE.
fn may_prlimit(t: &Identity) -> bool {
    read(|id| {
        id.capable(CAP_SYS_RESOURCE)
            || (t.uid[..3].iter().all(|&u| u == id.uid[0])
                && t.gid[..3].iter().all(|&g| g == id.gid[0]))
    })
}

/// The credential lines of `/proc/<pid>/status`: this process's
/// identity, another's from the process table (root without an entry).
pub fn proc_status(pid: i32) -> String {
    let id = identity_of(pid).unwrap_or_default();
    let ids = |v: [u32; 4]| format!("{}\t{}\t{}\t{}", v[0], v[1], v[2], v[3]);
    let groups: String = id.groups.iter().map(|g| format!("{g} ")).collect();
    format!(
        "Uid:\t{}\nGid:\t{}\nGroups:\t{groups}\nCapInh:\t{:016x}\nCapPrm:\t{:016x}\nCapEff:\t{:016x}\nCapBnd:\t{:016x}\nCapAmb:\t{:016x}\n",
        ids(id.uid),
        ids(id.gid),
        id.cap_inh,
        id.cap_perm,
        id.cap_eff,
        id.cap_bset,
        id.cap_amb
    )
}

/// `/proc/self/attr/current`.
pub fn seclabel() -> String {
    // SAFETY: trivial.
    seclabel_of(unsafe { libc::getpid() })
}

/// `/proc/<pid>/attr/current`: another process's from the process table.
pub fn seclabel_of(pid: i32) -> String {
    let l = identity_of(pid).unwrap_or_default().seclabel;
    if l.is_empty() {
        "u:r:init:s0".into()
    } else {
        l
    }
}

/// `generic_permission` for writing a file of process `pid`'s /proc
/// directory (mode 0644, owned by its effective ids): the owner, or
/// CAP_DAC_OVERRIDE.
pub fn may_write_owned_by(pid: i32) -> bool {
    let owner = peer(pid).uid;
    read(|id| id.uid[3] == owner || id.capable(CAP_DAC_OVERRIDE))
}

/// `/proc/<pid>/oom_score_adj`: this process's, another's from its record
/// (none without one).
pub fn oom_score_adj_of(pid: i32) -> Option<i32> {
    // SAFETY: trivial.
    if pid == unsafe { libc::getpid() } {
        return Some(super::procrec::oom()[0]);
    }
    super::procrec::oom_of(pid).map(|v| v[0])
}

/// A write of `text` to `/proc/<pid>/oom_score_adj` (`proc_oom_score_adj_write`
/// and `__set_oom_adj`): a number in [-1000, 1000] (`kstrtoint` of the
/// stripped text, any base); lowering it below the process's floor needs
/// CAP_SYS_RESOURCE, and a writer with CAP_SYS_RESOURCE moves the floor to
/// it.
pub fn write_oom_score_adj(pid: i32, text: &[u8]) -> Result<(), crate::errno::Errno> {
    const OOM_SCORE_ADJ_MAX: i32 = 1000;
    // PROC_NUMBUF: the first 12 bytes count.
    let text = &text[..text.len().min(12)];
    let value = std::str::from_utf8(text)
        .ok()
        .and_then(|t| kstrtoint(t.trim()))
        .filter(|v| (-OOM_SCORE_ADJ_MAX..=OOM_SCORE_ADJ_MAX).contains(v))
        .ok_or(crate::errno::EINVAL)?;
    // SAFETY: trivial.
    let me = pid == unsafe { libc::getpid() };
    let [_, min] = if me {
        super::procrec::oom()
    } else {
        super::procrec::oom_of(pid).ok_or(crate::errno::ESRCH)?
    };
    let resource = capable(CAP_SYS_RESOURCE);
    if value < min && !resource {
        return Err(crate::errno::EACCES);
    }
    let values = [value, if resource { value } else { min }];
    if me {
        super::procrec::set_oom(values);
    } else if !super::procrec::set_oom_of(pid, values) {
        return Err(crate::errno::ESRCH);
    }
    Ok(())
}

/// `kstrtoint(s, 0)`: an optional sign, then decimal, `0x` hex or `0`
/// octal, within i32.
fn kstrtoint(s: &str) -> Option<i32> {
    let (negative, digits) = match s.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, s.strip_prefix('+').unwrap_or(s)),
    };
    let (radix, digits) = if let Some(hex) = digits
        .strip_prefix("0x")
        .or_else(|| digits.strip_prefix("0X"))
    {
        (16, hex)
    } else if digits.len() > 1 && digits.starts_with('0') {
        (8, &digits[1..])
    } else {
        (10, digits)
    };
    if digits.is_empty() || !digits.chars().all(|c| c.is_digit(radix)) {
        return None;
    }
    let magnitude = i64::from_str_radix(digits, radix).ok()?;
    i32::try_from(if negative { -magnitude } else { magnitude }).ok()
}

#[cfg(test)]
mod tests;
