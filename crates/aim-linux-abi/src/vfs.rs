//! Guest path view: the guest's `/` is a host directory (`--root`), with
//! writable areas mapped over it by a path map (`--path-map`,
//! `docs/guest-init-contract.md` section 2).
//!
//! - The longest matching guest prefix wins, on whole components; the host
//!   device nodes in [`HOST_DEVICES`] and the pty slaves `/dev/pts/N`
//!   (`sys::tty`) take precedence over any `/dev` entry.
//! - Paths are resolved component by component with symlinks interpreted
//!   relative to the guest root, the way a chroot would, so absolute links
//!   inside the image (for example `/bin -> /system/bin`) stay inside it.
//!   Each intermediate result goes through the map again. Links under
//!   `/proc` are synthesized and not followed here.
//! - The inverse map (host path -> guest path) uses the same table.
//! - With a path map, the image root is read-only to the guest.
//! - `/dev/input` is the display server's device directory
//!   ([`set_input_dir`], `sys::evdev`).
//! - The process's own mounts (`mount(2)` with `MS_BIND` or `tmpfs`,
//!   `sys/mount.rs`) are entries over the same table. They belong to this
//!   process and its children, as after `unshare(CLONE_NEWNS)`. A mount
//!   hides the older ones at and below its mount point, as mounting over a
//!   directory does (zygote's tmpfs over `/data/user` hides the path map's
//!   `/data/user/0`).

use parking_lot::RwLock;
use std::borrow::Cow;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::ffi::{CString, OsStr, OsString};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use crate::errno::{self, Errno};
use crate::sys::fscrypt::Lock;

pub const LINUX_AT_FDCWD: i32 = -100;
const MAX_SYMLINKS: usize = 40;

/// Host device nodes the guest sees at the same path.
pub const HOST_DEVICES: &[&str] = &[
    "/dev/null",
    "/dev/zero",
    "/dev/random",
    "/dev/urandom",
    "/dev/tty",
    "/dev/ptmx",
];

/// Where a guest path lives.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Area {
    /// The image root: read-only when a path map is in use.
    Image,
    /// A writable host directory or file (`rw`).
    Writable,
    /// `/proc` or `/sys`: synthesized; the host tree holds values init wrote.
    Kernfs,
    /// A host device node passed through.
    HostDevice,
    /// `/dev/input`: the display server's input devices.
    Input,
}

#[derive(Clone, PartialEq)]
pub struct MountOrigin {
    pub namespace: String,
    pub id: u64,
    pub parent_shared: u64,
    pub shared: u64,
    pub master: u64,
}
#[derive(Clone, PartialEq)]
struct Mount {
    /// Normalized absolute guest path, no trailing `/`.
    guest: String,
    host: PathBuf,
    area: Area,
    /// What `/proc/mounts` shows; None for a plain directory of the path
    /// map (procfs names those).
    source: Option<String>,
    fstype: Option<String>,
    /// A mount this process made (not a path map entry).
    own: bool,
    /// Mount order: 0 for the path map, then increasing.
    seq: u64,
    fuse: Option<FuseRoute>,
    shared_fuse: bool,
    bind_source: Option<String>,
    projected_fuse: bool,
    origin: Option<MountOrigin>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Propagation {
    Private,
    Slave,
    Shared,
}
static PROPAGATION_RULES: Mutex<Vec<(String, Propagation)>> = Mutex::new(Vec::new());
fn mount_propagation(guest: &str) -> Propagation {
    PROPAGATION_RULES
        .lock()
        .unwrap()
        .iter()
        .filter(|(root, _)| root == "/" || below(root, guest).is_some())
        .max_by_key(|(root, _)| root.len())
        .map(|(_, kind)| *kind)
        .unwrap_or(if PRIVATE_MOUNTS.load(Ordering::Acquire) {
            Propagation::Private
        } else {
            Propagation::Shared
        })
}
pub fn set_mount_propagation(guest: &str, flags: u64) -> Result<(), Errno> {
    if !REPLAYING_NAMESPACE.with(std::cell::Cell::get) && mount_namespace_id().is_some() {
        return namespace_event(&format!("propagation-flags\t{guest}\t{flags}"));
    }
    let kind = if flags & (1 << 19) != 0 {
        Propagation::Slave
    } else if flags & (1 << 20) != 0 {
        Propagation::Shared
    } else {
        Propagation::Private
    };
    let mut rules = PROPAGATION_RULES.lock().unwrap();
    rules.retain(|(root, _)| {
        root != guest && (!(flags & 0x4000 != 0) || (guest != "/" && below(guest, root).is_none()))
    });
    rules.push((guest.into(), kind));
    drop(rules);
    refresh_fuse_mounts()
}
static PRIVATE_MOUNTS: AtomicBool = AtomicBool::new(false);
fn fuse_table() -> Option<PathBuf> {
    runtime_dir().map(|runtime| runtime.join("fuse-mounts"))
}
struct FuseTableLock(std::fs::File);
impl Drop for FuseTableLock {
    fn drop(&mut self) {
        unsafe {
            libc::flock(std::os::fd::AsRawFd::as_raw_fd(&self.0), libc::LOCK_UN);
        }
    }
}
fn fuse_table_lock() -> Result<FuseTableLock, Errno> {
    let path = fuse_table()
        .ok_or(errno::ENODEV)?
        .with_extension("generation");
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .mode(0o600)
        .open(path)
        .map_err(|error| errno::from_darwin(error.raw_os_error().unwrap_or(libc::EIO)))?;
    lock_mount_table(std::os::fd::AsRawFd::as_raw_fd(&file))?;
    Ok(FuseTableLock(file))
}
// This lock belongs to the kernel's namespace journal. A guest signal must
// not interrupt it and turn an unrelated path lookup into an I/O error.
fn lock_mount_table(fd: i32) -> Result<(), Errno> {
    loop {
        if unsafe { libc::flock(fd, libc::LOCK_EX) } == 0 {
            return Ok(());
        }
        let error = errno::last();
        if error != errno::EINTR {
            return Err(error);
        }
    }
}
fn fuse_table_lines() -> Result<Vec<String>, Errno> {
    match std::fs::read_to_string(fuse_table().ok_or(errno::ENODEV)?) {
        Ok(text) => Ok(text.lines().map(str::to_owned).collect()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(_) => Err(errno::EIO),
    }
}
fn published_mount(guest: &str, host: &Path) -> Result<MountOrigin, Errno> {
    let owner = NAMESPACE_VIEW
        .lock()
        .unwrap()
        .as_ref()
        .map(|view| view.owner.clone())
        .ok_or(errno::ENODEV)?;
    let state = owner.read().map_err(namespace_error)?;
    let record = state
        .mounts
        .iter()
        .filter(|mount| mount.guest == guest && Path::new(&mount.host) == host)
        .max_by_key(|mount| mount.id)
        .ok_or(errno::ENOENT)?;
    let parent = state
        .mounts
        .iter()
        .find(|mount| mount.id == record.parent)
        .ok_or(errno::EIO)?;
    Ok(MountOrigin {
        namespace: owner.id().into(),
        id: record.id,
        parent_shared: parent.shared,
        shared: record.shared,
        master: record.master,
    })
}
fn journal_fields(line: &str) -> Result<(Vec<&str>, Option<MountOrigin>), Errno> {
    let mut fields = line.split('\t').collect::<Vec<_>>();
    if !matches!(fields.len(), 11 | 12) {
        return Err(errno::EIO);
    }
    let mut number = || fields.pop().unwrap().parse::<u64>().map_err(|_| errno::EIO);
    let master = number()?;
    let shared = number()?;
    let parent_shared = number()?;
    let id = number()?;
    let namespace = fields.pop().unwrap();
    if id == 0
        || [id, shared, master, parent_shared]
            .iter()
            .any(|id| *id > i32::MAX as u64)
    {
        return Err(errno::EIO);
    }
    Ok((
        fields,
        Some(MountOrigin {
            namespace: namespace.into(),
            id,
            parent_shared,
            shared,
            master,
        }),
    ))
}
fn origin_visible(
    id: &str,
    receiving: &[aim_storage::mount_namespace::MountRecord],
    guest: &str,
    origin: &Option<MountOrigin>,
) -> Result<bool, Errno> {
    let Some(origin) = origin else {
        return Err(errno::EIO);
    };
    if origin.namespace == id {
        return Ok(receiving
            .iter()
            .any(|mount| mount.id == origin.id && mount.guest == guest));
    }
    let target = receiving
        .iter()
        .filter(|mount| {
            mount.guest != guest && (mount.guest == "/" || below(&mount.guest, guest).is_some())
        })
        .max_by_key(|mount| (mount.guest.len(), mount.id))
        .ok_or(errno::EIO)?;
    Ok(origin.parent_shared != 0
        && (target.shared == origin.parent_shared || target.master == origin.parent_shared))
}
/// The mount table lives in the boot's runtime directory, which no boot
/// outlives: the rename publishes it whole and nothing is flushed to disk.
fn publish_fuse_route(
    guest: &str,
    host: &Path,
    source: &str,
    route: Option<&FuseRoute>,
) -> Result<(), Errno> {
    // Unmount propagation belongs to the containing mount, even when the
    // detached mount itself has become slave/private (mount_namespaces(7)).
    let propagation_path = if route.is_some() {
        guest
    } else {
        guest.rsplit_once('/').map_or(
            "/",
            |(parent, _)| {
                if parent.is_empty() { "/" } else { parent }
            },
        )
    };
    if mount_propagation(propagation_path) != Propagation::Shared {
        return Ok(());
    }
    let lock = fuse_table_lock()?;
    let lines = fuse_table_lines()?;
    let namespace = mount_namespace_id().ok_or(errno::ENODEV)?;
    let mut retained = Vec::new();
    for line in lines {
        let (fields, origin) = journal_fields(&line)?;
        if fields[0] != guest
            || route.is_none()
                && origin
                    .as_ref()
                    .is_none_or(|origin| origin.namespace != namespace)
        {
            retained.push(line);
        }
    }
    let mut lines = retained;
    if let Some(route) = route {
        let origin = published_mount(guest, host)?;
        let fields = [
            guest.to_owned(),
            host.display().to_string(),
            source.to_owned(),
            route.session.display().to_string(),
            route.relative.clone(),
            format!(
                "{},{},{},{},{}",
                route.uid,
                route.gid,
                u8::from(route.allow_other),
                u8::from(route.default_permissions),
                u8::from(route.read_only)
            ),
            origin.namespace,
            origin.id.to_string(),
            origin.parent_shared.to_string(),
            origin.shared.to_string(),
            origin.master.to_string(),
        ];
        if fields.iter().any(|field| field.contains(['\t', '\n'])) {
            return Err(errno::EINVAL);
        }
        lines.push(fields.join("\t"));
    }
    replace_fuse_table(&lock, &lines)
}
fn publish_plain_mount(
    guest: &str,
    host: &Path,
    area: Area,
    source: &str,
    fstype: &str,
    bind_source: Option<&str>,
) -> Result<(), Errno> {
    if mount_propagation(guest) != Propagation::Shared {
        return Ok(());
    }
    let origin = published_mount(guest, host)?;
    let fields = [
        guest.to_owned(),
        host.display().to_string(),
        source.to_owned(),
        "plain".into(),
        match area {
            Area::Image => "ro",
            Area::Writable => "rw",
            Area::Kernfs => "kernfs",
            Area::HostDevice => "host-device",
            Area::Input => "input",
        }
        .into(),
        fstype.to_owned(),
        bind_source.unwrap_or("").to_owned(),
        origin.namespace,
        origin.id.to_string(),
        origin.parent_shared.to_string(),
        origin.shared.to_string(),
        origin.master.to_string(),
    ];
    if fields.iter().any(|field| field.contains(['\t', '\n'])) {
        return Err(errno::EINVAL);
    }
    let lock = fuse_table_lock()?;
    let mut lines = fuse_table_lines()?;
    lines.retain(|line| line.split('\t').next() != Some(guest));
    lines.push(fields.join("\t"));
    replace_fuse_table(&lock, &lines)
}
fn replace_fuse_table(_lock: &FuseTableLock, lines: &[String]) -> Result<(), Errno> {
    let path = fuse_table().ok_or(errno::ENODEV)?;
    let temporary = path.with_extension(format!("{}.new", std::process::id()));
    use std::io::Write as _;
    let mut output = std::fs::OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .mode(0o600)
        .open(&temporary)
        .map_err(|_| errno::EIO)?;
    output
        .write_all(lines.join("\n").as_bytes())
        .map_err(|_| errno::EIO)?;
    // Invalidate before rename. Readers seeing a new generation take the
    // same lock, so even a publisher dying after rename cannot hide an update.
    vfs().journal.invalidate();
    std::fs::rename(&temporary, &path).map_err(|_| errno::EIO)
}
/// What the last refresh read and made: while the shared table (replaced
/// whole by rename), the namespace records and this process's mounts and
/// propagation are unchanged, a refresh would make the same mounts again.
struct FuseRefresh {
    table: u64,
    records: std::sync::Arc<Vec<aim_storage::mount_namespace::MountRecord>>,
    rules: Vec<(String, Propagation)>,
    private: bool,
    mounts: Vec<Mount>,
    /// The generation of the mount table found to hold `mounts`.
    generation: Option<u64>,
}
static LAST_FUSE_REFRESH: Mutex<Option<FuseRefresh>> = Mutex::new(None);
pub fn refresh_fuse_mounts() -> Result<(), Errno> {
    refresh_namespace()?;
    if runtime_dir().is_none() {
        return Ok(());
    }
    let mut last = LAST_FUSE_REFRESH.lock().unwrap();
    let table = vfs().journal.current();
    // Borrow the current records for the common unchanged case. Release the
    // namespace lock before taking any propagation or mount table locks.
    let changed = {
        let view = NAMESPACE_VIEW.lock().unwrap();
        let view = view.as_ref().ok_or(errno::ENODEV)?;
        !last
            .as_ref()
            .is_some_and(|last| std::sync::Arc::ptr_eq(&last.records, &view.records))
    };
    if last.as_mut().is_some_and(|last| {
        !changed
            && last.table == table
            && last.private == PRIVATE_MOUNTS.load(Ordering::Acquire)
            && *PROPAGATION_RULES.lock().unwrap() == last.rules
            && {
                // The same generation is the same table; another one may
                // still hold the same mounts.
                let mounts = vfs().mounts.read();
                let same = last.generation == Some(mounts.generation()) || *mounts == last.mounts;
                if same {
                    last.generation = Some(mounts.generation());
                }
                same
            }
    }) {
        return Ok(());
    }
    let (namespace, receiving) = NAMESPACE_VIEW
        .lock()
        .unwrap()
        .as_ref()
        .map(|view| (view.owner.id().to_owned(), view.records.clone()))
        .ok_or(errno::ENODEV)?;
    *last = None;
    let _lock = fuse_table_lock()?;
    let table = vfs().journal.current();
    let lines = fuse_table_lines()?;
    let mut mounts = vfs().mounts.write();
    let old = mounts
        .iter()
        .filter(|mount| mount.shared_fuse)
        .map(|mount| (mount.guest.clone(), mount.seq))
        .collect::<HashMap<_, _>>();
    mounts.retain(|mount| {
        (!mount.shared_fuse && !mount.projected_fuse)
            || mount_propagation(&mount.guest) == Propagation::Private
    });
    let mut seq = mounts.iter().map(|mount| mount.seq).max().unwrap_or(0);
    for line in lines {
        let (fields, origin) = journal_fields(&line)?;
        if !fields[0].starts_with('/') {
            return Err(errno::EIO);
        }
        if mount_propagation(fields[0]) == Propagation::Private
            || !origin_visible(&namespace, receiving.as_slice(), fields[0], &origin)?
        {
            continue;
        }
        let mount_seq = match old.get(fields[0]) {
            Some(seq) => *seq,
            None => {
                seq += 1;
                seq
            }
        };
        if fields.len() == 7 {
            if fields[3] != "plain" {
                return Err(errno::EIO);
            }
            mounts.push(Mount {
                guest: fields[0].into(),
                host: PathBuf::from(fields[1]),
                area: match fields[4] {
                    "ro" => Area::Image,
                    "rw" => Area::Writable,
                    "kernfs" => Area::Kernfs,
                    "host-device" => Area::HostDevice,
                    "input" => Area::Input,
                    _ => return Err(errno::EIO),
                },
                source: Some(fields[2].into()),
                fstype: Some(fields[5].into()),
                own: true,
                seq: mount_seq,
                fuse: None,
                shared_fuse: true,
                bind_source: (!fields[6].is_empty()).then(|| fields[6].into()),
                projected_fuse: false,
                origin: origin.clone(),
            });
        } else {
            let policy = fields[5]
                .split(',')
                .map(|value| value.parse::<u32>().map_err(|_| errno::EIO))
                .collect::<Result<Vec<_>, _>>()?;
            if policy.len() != 5 {
                return Err(errno::EIO);
            }
            mounts.push(Mount {
                guest: fields[0].into(),
                host: PathBuf::from(fields[1]),
                area: Area::Writable,
                source: Some(fields[2].into()),
                fstype: Some("fuse".into()),
                own: true,
                seq: mount_seq,
                fuse: Some(FuseRoute {
                    session: PathBuf::from(fields[3]),
                    relative: fields[4].into(),
                    uid: policy[0],
                    gid: policy[1],
                    allow_other: policy[2] != 0,
                    default_permissions: policy[3] != 0,
                    read_only: policy[4] != 0,
                }),
                shared_fuse: true,
                bind_source: None,
                projected_fuse: false,
                origin: origin.clone(),
            });
        }
    }
    project_mounts(&mut mounts, mount_propagation);
    mounts.sort_by(|a, b| b.guest.len().cmp(&a.guest.len()).then(b.seq.cmp(&a.seq)));
    *last = Some(FuseRefresh {
        table,
        records: receiving,
        rules: PROPAGATION_RULES.lock().unwrap().clone(),
        private: PRIVATE_MOUNTS.load(Ordering::Acquire),
        mounts: mounts.clone(),
        generation: None,
    });
    Ok(())
}
fn project_mounts(mounts: &mut Vec<Mount>, propagation: impl Fn(&str) -> Propagation) {
    let mut seq = mounts.iter().map(|mount| mount.seq).max().unwrap_or(0);
    // Propagated parent events retain the bind mount's actual source subtree.
    // Iterate to cover installer -> storage aliases; no host path inference.
    for _ in 0..16 {
        let aliases = mounts
            .iter()
            .filter(|mount| mount.bind_source.is_some() && !hidden(&mounts, mount))
            .cloned()
            .collect::<Vec<_>>();
        let routes = mounts
            .iter()
            .filter(|mount| mount.own && !hidden(&mounts, mount))
            .cloned()
            .collect::<Vec<_>>();
        let mut added = false;
        for alias in aliases {
            let source = alias.bind_source.as_ref().unwrap();
            if propagation(&alias.guest) == Propagation::Private {
                continue;
            }
            for route in &routes {
                if below(&alias.guest, &route.guest).is_some() {
                    continue;
                }
                let Some(relative) = below(source, &route.guest) else {
                    continue;
                };
                if relative.is_empty() {
                    continue;
                }
                let guest = format!("{}/{relative}", alias.guest.trim_end_matches('/'));
                if mounts
                    .iter()
                    .any(|mount| mount.guest == guest && !hidden(&mounts, mount))
                {
                    continue;
                }
                // A newer explicit child mount hides inherited events beneath it.
                if mounts.iter().any(|mount| {
                    mount.seq > alias.seq
                        && !mount.projected_fuse
                        && mount.guest != alias.guest
                        && below(&alias.guest, &mount.guest).is_some()
                        && below(&mount.guest, &guest).is_some()
                }) {
                    continue;
                }
                seq += 1;
                let mut projected = route.clone();
                projected.guest = guest;
                projected.seq = seq;
                projected.shared_fuse = false;
                projected.projected_fuse = true;
                projected.bind_source = None;
                if alias.area == Area::Image {
                    if let Some(route) = projected.fuse.as_mut() {
                        route.read_only = true;
                    }
                    projected.area = Area::Image;
                }
                mounts.push(projected);
                added = true;
            }
        }
        if !added {
            break;
        }
    }
}
pub fn private_mount_namespace() -> Result<(), Errno> {
    refresh_fuse_mounts()?;
    // CLONE_NEWNS copies propagation relationships; MS_PRIVATE/MS_SLAVE
    // subsequently changes them at the guest's explicit mount operation.
    if PROPAGATION_RULES.lock().unwrap().is_empty() {
        PROPAGATION_RULES
            .lock()
            .unwrap()
            .push(("/".into(), Propagation::Shared));
    }
    let inherited = NAMESPACE_VIEW
        .lock()
        .unwrap()
        .as_ref()
        .map(|view| view.owner.clone());
    if let Some(owner) = inherited {
        let id = namespace_id("ns")?;
        let owner = owner.clone_to(&id).map_err(namespace_error)?;
        let mut inheritance = "namespace\tprivate\n".to_owned();
        for (root, kind) in PROPAGATION_RULES.lock().unwrap().iter() {
            inheritance.push_str(&format!(
                "propagation\t{root}\t{}\n",
                match kind {
                    Propagation::Private => "private",
                    Propagation::Slave => "slave",
                    Propagation::Shared => "shared",
                }
            ));
        }
        let state = owner.append(&inheritance).map_err(namespace_error)?;
        let generation = state.generation;
        *NAMESPACE_VIEW.lock().unwrap() = Some(NamespaceView {
            page: owner.generation().map_err(namespace_error)?,
            owner,
            generation,
            records: std::sync::Arc::new(state.mounts),
        });
        publish_process_namespace()?;
    }
    PRIVATE_MOUNTS.store(true, Ordering::Release);
    Ok(())
}

struct NamespaceView {
    owner: aim_storage::mount_namespace::Namespace,
    generation: u64,
    page: aim_storage::mount_namespace::Generation,
    records: std::sync::Arc<Vec<aim_storage::mount_namespace::MountRecord>>,
}
static NAMESPACE_VIEW: Mutex<Option<NamespaceView>> = Mutex::new(None);
static NAMESPACE_REFRESH: Mutex<()> = Mutex::new(());
thread_local! {static REPLAYING_NAMESPACE:std::cell::Cell<bool>=const{std::cell::Cell::new(false)};}
/// A new mount namespace's id: the process, the time, and a count of this
/// process's own, so two clones made within the clock's resolution (a
/// microsecond) differ, as do those of a later process with the same pid
/// (#2117).
fn namespace_id(kind: &str) -> Result<String, Errno> {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    Ok(format!(
        "{kind}-{}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_err(|_| errno::EIO)?
            .as_nanos(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ))
}
fn namespace_error(error: std::io::Error) -> Errno {
    errno::from_darwin(error.raw_os_error().unwrap_or(libc::EIO))
}
fn namespace_event(event: &str) -> Result<(), Errno> {
    if REPLAYING_NAMESPACE.with(std::cell::Cell::get) {
        return Ok(());
    }
    let owner = NAMESPACE_VIEW
        .lock()
        .unwrap()
        .as_ref()
        .map(|view| view.owner.clone());
    if let Some(owner) = owner {
        let state = owner.append(event).map_err(namespace_error)?;
        refresh_namespace_after(Some((&owner, state)))?;
    }
    Ok(())
}
fn apply_namespace_state(
    base_map: &str,
    events: Vec<String>,
    records: &[aim_storage::mount_namespace::MountRecord],
) -> Result<(), Errno> {
    struct Replay;
    impl Drop for Replay {
        fn drop(&mut self) {
            REPLAYING_NAMESPACE.with(|value| value.set(false));
        }
    }
    REPLAYING_NAMESPACE.with(|value| value.set(true));
    let _replay = Replay;
    let PathMap {
        mounts: base,
        rules,
        ..
    } = parse_map(base_map, input_mount()).map_err(|_| errno::EIO)?;
    let old_rules = std::mem::replace(&mut *PROPAGATION_RULES.lock().unwrap(), rules);
    let private = PRIVATE_MOUNTS.swap(false, Ordering::AcqRel);
    let mounts = std::mem::replace(&mut *vfs().mounts.write(), base);
    if let Err(error) = replay_namespace_events(events, records) {
        *vfs().mounts.write() = mounts;
        *PROPAGATION_RULES.lock().unwrap() = old_rules;
        PRIVATE_MOUNTS.store(private, Ordering::Release);
        return Err(error);
    }
    Ok(())
}

fn replay_namespace_events(
    events: Vec<String>,
    records: &[aim_storage::mount_namespace::MountRecord],
) -> Result<(), Errno> {
    for event in events {
        if let Some(guest) = event.strip_prefix("remove\t") {
            remove_mount(guest)?;
        } else if let Some(guest) = event.strip_prefix("detach\t") {
            detach_mount(guest)?;
        } else if let Some(rest) = event.strip_prefix("propagation-flags\t") {
            let (guest, flags) = rest.rsplit_once('\t').ok_or(errno::EIO)?;
            set_mount_propagation(guest, flags.parse().map_err(|_| errno::EIO)?)?;
        } else if let Some(rest) = event.strip_prefix("move\t") {
            let (from, to) = rest.split_once('\t').ok_or(errno::EIO)?;
            move_mount(from, to)?;
        } else if let Some(rest) = event.strip_prefix("policy\t") {
            let fields = rest.split('\t').collect::<Vec<_>>();
            if fields.len() != 7 {
                return Err(errno::EINVAL);
            }
            let mut mounts = vfs().mounts.write();
            let mount = mounts
                .iter_mut()
                .find(|mount| mount.guest == fields[0] && mount.own)
                .ok_or(errno::ENOENT)?;
            mount.bind_source = (!fields[1].is_empty()).then(|| fields[1].into());
            if !fields[2].is_empty() {
                let policy = fields[4]
                    .split(',')
                    .map(str::parse::<u32>)
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(|_| errno::EINVAL)?;
                if policy.len() != 5 {
                    return Err(errno::EINVAL);
                }
                mount.fuse = Some(FuseRoute {
                    session: fields[2].into(),
                    relative: fields[3].into(),
                    uid: policy[0],
                    gid: policy[1],
                    allow_other: policy[2] != 0,
                    default_permissions: policy[3] != 0,
                    read_only: policy[4] != 0,
                });
            }
            mount.shared_fuse = fields[5] == "1";
            mount.projected_fuse = fields[6] == "1";
        } else {
            load_own_mounts(&event)?;
        }
    }
    // Propagation replay can already have lost a detached parent from the
    // live table. The owner records still determine its surviving attachments.
    vfs().mounts.write().retain(|mount| {
        !mount.own
            || mount.origin.is_some()
            || mount.projected_fuse
            || records
                .iter()
                .any(|record| record.guest == mount.guest && Path::new(&record.host) == mount.host)
    });
    Ok(())
}
fn publish_mount_policy(guest: &str) -> Result<(), Errno> {
    if REPLAYING_NAMESPACE.with(std::cell::Cell::get) || mount_namespace_id().is_none() {
        return Ok(());
    }
    let mount = vfs()
        .mounts
        .read()
        .iter()
        .find(|mount| mount.guest == guest && mount.own)
        .cloned()
        .ok_or(errno::ENOENT)?;
    let (route, relative, policy) = mount
        .fuse
        .as_ref()
        .map(|route| {
            (
                route.session.display().to_string(),
                route.relative.clone(),
                format!(
                    "{},{},{},{},{}",
                    route.uid,
                    route.gid,
                    u8::from(route.allow_other),
                    u8::from(route.default_permissions),
                    u8::from(route.read_only)
                ),
            )
        })
        .unwrap_or_default();
    namespace_event(&format!(
        "policy\t{}\t{}\t{}\t{}\t{}\t{}\t{}",
        mount.guest,
        mount.bind_source.as_deref().unwrap_or(""),
        route,
        relative,
        policy,
        u8::from(mount.shared_fuse),
        u8::from(mount.projected_fuse)
    ))
}

fn refresh_namespace() -> Result<(), Errno> {
    refresh_namespace_after(None)
}

fn refresh_namespace_after(
    published: Option<(
        &aim_storage::mount_namespace::Namespace,
        aim_storage::mount_namespace::State,
    )>,
) -> Result<(), Errno> {
    if REPLAYING_NAMESPACE.with(std::cell::Cell::get) {
        return Ok(());
    }
    let _refresh = NAMESPACE_REFRESH.lock().unwrap();
    let owner = NAMESPACE_VIEW.lock().unwrap().as_ref().and_then(|view| {
        let current = view.page.current();
        (current != view.generation).then(|| (view.owner.clone(), view.generation, current))
    });
    if let Some((owner, generation, current)) = owner {
        // Another writer may have advanced the journal since append released its lock.
        let state = match published {
            Some((writer, state))
                if writer.id() == owner.id()
                    && writer.runtime() == owner.runtime()
                    && state.generation == current =>
            {
                state
            }
            _ => owner.read().map_err(namespace_error)?,
        };
        if state.generation != generation {
            let next = state.generation;
            let records = std::sync::Arc::new(state.mounts);
            let previous = {
                let mut view = NAMESPACE_VIEW.lock().unwrap();
                let view = view.as_mut().ok_or(errno::ENODEV)?;
                std::mem::replace(&mut view.records, records.clone())
            };
            // Replay can import shared routes while applying propagation flags.
            // Authenticate them against this same complete owner generation.
            if let Err(error) = apply_namespace_state(&state.base, state.events, &records) {
                if let Some(view) = NAMESPACE_VIEW.lock().unwrap().as_mut() {
                    view.records = previous;
                }
                return Err(error);
            }
            if let Some(view) = NAMESPACE_VIEW.lock().unwrap().as_mut() {
                if view.owner.id() == owner.id() {
                    view.generation = next;
                }
            }
        }
    }
    Ok(())
}
pub fn mount_namespace_id() -> Option<String> {
    NAMESPACE_VIEW
        .lock()
        .unwrap()
        .as_ref()
        .map(|view| view.owner.id().to_owned())
}

pub(crate) fn publish_process_namespace() -> Result<(), Errno> {
    if let (Some(id), Some(table)) = (mount_namespace_id(), crate::sys::cred::by_pid_dir()) {
        let process =
            aim_storage::process_namespace::ProcessIdentity::running(unsafe { libc::getpid() })
                .map_err(namespace_error)?;
        aim_storage::process_namespace::register_mount_namespace(table, process, &id)
            .map_err(namespace_error)?;
    }
    Ok(())
}

/// A FUSE mount owns a daemon session transport, never a raw-media path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FuseRoute {
    pub session: PathBuf,
    pub relative: String,
    pub uid: u32,
    pub gid: u32,
    pub allow_other: bool,
    pub default_permissions: bool,
    pub read_only: bool,
}
/// The cgroup filesystem owning `guest`: a v1 controller or the unified
/// hierarchy. Select the holding mount, so nested ordinary mounts stay out.
pub fn cgroup(guest: &str) -> Option<(Option<aim_storage::cgroup_v1::Controller>, PathBuf)> {
    let mounts = VFS.get()?.mounts.read();
    let (mount, _) = holder(&mounts, guest)?;
    let fstype = mount.fstype.as_deref()?;
    if fstype == "cgroup2" {
        return Some((None, mount.host.clone()));
    }
    Some((
        Some(aim_storage::cgroup_v1::Controller::from_map_kind(fstype)?),
        mount.host.clone(),
    ))
}

/// The host directory of the root of the mounted kernel filesystem
/// `fstype` (`cgroup2`, `bpf`).
pub fn kernel_fs_root(fstype: &str) -> Option<PathBuf> {
    let mounts = VFS.get()?.mounts.read();
    mounts
        .iter()
        .enumerate()
        .find(|(index, m)| mounts.visible(*index) && m.fstype.as_deref() == Some(fstype))
        .map(|(_, m)| m.host.clone())
}

/// The cgroup v1 hierarchies mounted: each one's controller and the host
/// directory of its root.
pub fn cgroup_v1_hierarchies() -> Vec<(aim_storage::cgroup_v1::Controller, PathBuf)> {
    let Some(v) = VFS.get() else {
        return Vec::new();
    };
    let mounts = v.mounts.read();
    let mut out: Vec<_> = mounts
        .iter()
        .enumerate()
        .filter(|(index, _)| mounts.visible(*index))
        .filter_map(|(_, m)| {
            let c = aim_storage::cgroup_v1::Controller::from_map_kind(m.fstype.as_deref()?)?;
            Some((c, m.host.clone()))
        })
        .collect();
    out.sort_by_key(|(c, _)| *c);
    out.dedup_by_key(|(c, _)| *c);
    out
}

pub fn fuse_route(guest: &str) -> Option<FuseRoute> {
    let mounts = vfs().mounts.read();
    if !*mounts
        .0
        .has_fuse
        .get_or_init(|| mounts.iter().any(|m| m.fuse.is_some()))
    {
        return None;
    }
    let (mount, rest) = holder(&mounts, guest)?;
    relative_route(mount, rest)
}

pub(crate) enum OpenMount {
    Fuse(FuseRoute),
    Cgroup,
    Bpf,
    Other,
}

/// Resolve the route and kernel filesystem against one mount snapshot.
pub(crate) fn open_mount(guest: &str) -> OpenMount {
    let mounts = vfs().mounts.read();
    let Some((index, rest)) = holder_index(&mounts, guest) else {
        return OpenMount::Other;
    };
    let mount = &mounts[index];
    if let Some(route) = relative_route(mount, rest) {
        return OpenMount::Fuse(route);
    }
    mounts.opened(index);
    match mount.fstype.as_deref() {
        Some("bpf") => OpenMount::Bpf,
        Some("cgroup2") => OpenMount::Cgroup,
        Some(t) if aim_storage::cgroup_v1::Controller::from_map_kind(t).is_some() => {
            OpenMount::Cgroup
        }
        _ => OpenMount::Other,
    }
}

fn relative_route(mount: &Mount, rest: &str) -> Option<FuseRoute> {
    let mut route = mount.fuse.clone()?;
    route.relative = if rest.is_empty() {
        route.relative
    } else if route.relative.is_empty() {
        rest.to_owned()
    } else {
        format!("{}/{rest}", route.relative)
    };
    Some(route)
}
pub fn add_fuse_mount(
    guest: &str,
    session: PathBuf,
    host_anchor: PathBuf,
    source: &str,
    options: &crate::sys::fuse_mount::Options,
    read_only: bool,
) -> Result<(), Errno> {
    let route = FuseRoute {
        session,
        relative: String::new(),
        uid: options.uid,
        gid: options.gid,
        allow_other: options.allow_other,
        default_permissions: options.default_permissions,
        read_only,
    };
    install_mount(
        guest,
        host_anchor,
        Area::Writable,
        source,
        "fuse",
        Some(route),
        None,
    )
}
pub fn fuse_route_for_session(session: &Path) -> Option<(String, FuseRoute)> {
    let mounts = vfs().mounts.read();
    mounts
        .iter()
        .filter(|mount| !hidden(&mounts, mount))
        .find_map(|mount| {
            mount
                .fuse
                .as_ref()
                .filter(|route| route.session == session)
                .map(|route| (mount.guest.clone(), route.clone()))
        })
}
/// A bind aliases the same FUSE session and mount-relative node tree.
pub fn bind_mount(
    source_guest: &str,
    target_guest: &str,
    host: PathBuf,
    area: Area,
    source: &str,
    fstype: &str,
) -> Result<(), Errno> {
    refresh_fuse_mounts()?;
    let mut route = fuse_route(source_guest);
    if area == Area::Image {
        if let Some(route) = &mut route {
            route.read_only = true;
        }
    }
    install_mount(
        target_guest,
        host,
        area,
        source,
        fstype,
        route,
        Some(source_guest.into()),
    )?;
    Ok(())
}

/// MS_REC clones the currently visible mount tree, not its host directories.
/// Nonrecursive bind clones only the source mount's selected subtree.
pub fn bind_mount_recursive(
    source_guest: &str,
    target_guest: &str,
    host: PathBuf,
    area: Area,
    recursive: bool,
) -> Result<(), Errno> {
    refresh_fuse_mounts()?;
    let children = if recursive {
        let mounts = vfs().mounts.read();
        let mut children = mounts
            .iter()
            .filter(|mount| {
                mount.guest != source_guest
                    && below(source_guest, &mount.guest).is_some()
                    && !hidden(&mounts, mount)
            })
            .cloned()
            .collect::<Vec<_>>();
        children.sort_by_key(|mount| (mount.guest.len(), mount.seq));
        children
    } else {
        Vec::new()
    };
    bind_mount(source_guest, target_guest, host, area, source_guest, "bind")?;
    {
        let mut mounts = vfs().mounts.write();
        if let Some(mount) = mounts
            .iter_mut()
            .find(|mount| mount.guest == target_guest && mount.own)
        {
            mount.bind_source = Some(source_guest.into());
        }
    }
    for child in children {
        let relative = below(source_guest, &child.guest).ok_or(errno::EINVAL)?;
        let guest = format!("{}/{relative}", target_guest.trim_end_matches('/'));
        let child_area = if area == Area::Image {
            Area::Image
        } else {
            child.area
        };
        let mut route = child.fuse.clone();
        if child_area == Area::Image {
            if let Some(route) = &mut route {
                route.read_only = true;
            }
        }
        install_mount(
            &guest,
            child.host,
            child_area,
            child.source.as_deref().unwrap_or("bind"),
            child.fstype.as_deref().unwrap_or("bind"),
            route,
            child.bind_source,
        )?;
    }
    Ok(())
}

struct Vfs {
    root: PathBuf,
    /// Whether a path map is in use (the image is then read-only).
    mapped: bool,
    /// The root inode on a read-only volume.
    read_only_stat: Option<libc::stat>,
    image_attrs: Option<aim_storage::image_attrs::Index>,
    /// Longest guest prefix first; among equal prefixes the latest mount.
    mounts: MountTable,
    journal: aim_storage::mount_namespace::Generation,
    /// Directory holding the path map (the guest-init runtime directory).
    runtime: Option<PathBuf>,
    cwd: Mutex<String>,
}

/// The mount table, with which of its mounts no later one hides (found
/// at the first lookup after a change) and a count of its changes:
/// lookups ask visibility for every path, and the table changes far less
/// often.
struct MountTable(RwLock<Table>);
struct Table {
    mounts: Vec<Mount>,
    visible: OnceLock<Vec<bool>>,
    has_fuse: OnceLock<bool>,
    by_prefix: OnceLock<[Vec<usize>; 64]>,
    attr_roots: OnceLock<Vec<usize>>,
    canonical: OnceLock<Vec<OnceLock<bool>>>,
    /// Whether [`OPENED`] has the mount.
    opened: OnceLock<Vec<OnceLock<()>>>,
    generation: u64,
}
/// The mount points this process opened files through. A file names the
/// mount it was opened through on Linux (d_path); the host names only the
/// file, which binds show at several paths.
static OPENED: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());
impl MountTable {
    fn new(mounts: Vec<Mount>) -> Self {
        Self(RwLock::new(Table {
            mounts,
            visible: OnceLock::new(),
            has_fuse: OnceLock::new(),
            by_prefix: OnceLock::new(),
            attr_roots: OnceLock::new(),
            canonical: OnceLock::new(),
            opened: OnceLock::new(),
            generation: 0,
        }))
    }
    fn read(&self) -> MountsRead<'_> {
        MountsRead(self.0.read())
    }
    fn write(&self) -> MountsWrite<'_> {
        MountsWrite(self.0.write())
    }
}
impl Table {
    /// A write ended: what was derived from the table is found again when
    /// next asked, so a write that changed nothing costs nothing more.
    fn changed(&mut self) {
        self.visible = OnceLock::new();
        self.has_fuse = OnceLock::new();
        self.by_prefix = OnceLock::new();
        self.attr_roots = OnceLock::new();
        self.canonical = OnceLock::new();
        self.opened = OnceLock::new();
        self.generation += 1;
    }
}
struct MountsRead<'a>(parking_lot::RwLockReadGuard<'a, Table>);
impl MountsRead<'_> {
    /// Whether no later mount hides the `index`th.
    fn visible(&self, index: usize) -> bool {
        let table = &self.0;
        table.visible.get_or_init(|| {
            table
                .mounts
                .iter()
                .map(|m| !hidden(&table.mounts, m))
                .collect()
        })[index]
    }
    fn attr_roots(&self) -> &[usize] {
        // Prefer the shortest host root, then the shortest guest alias.
        // Stable ordering keeps the original table's tie break.
        self.0.attr_roots.get_or_init(|| {
            let mut roots: Vec<_> = (0..self.len()).filter(|&i| !self[i].own).collect();
            roots.sort_by_key(|&i| {
                let m = &self[i];
                (m.host.as_os_str().len(), m.guest.len())
            });
            roots
        })
    }
    fn opened(&self, index: usize) {
        self.0
            .opened
            .get_or_init(|| (0..self.len()).map(|_| OnceLock::new()).collect())[index]
            .get_or_init(|| {
                OPENED.lock().unwrap().insert(self[index].guest.clone());
            });
    }
    fn generation(&self) -> u64 {
        self.0.generation
    }
}
impl std::ops::Deref for MountsRead<'_> {
    type Target = Vec<Mount>;
    fn deref(&self) -> &Vec<Mount> {
        &self.0.mounts
    }
}
struct MountsWrite<'a>(parking_lot::RwLockWriteGuard<'a, Table>);
impl std::ops::Deref for MountsWrite<'_> {
    type Target = Vec<Mount>;
    fn deref(&self) -> &Vec<Mount> {
        &self.0.mounts
    }
}
impl std::ops::DerefMut for MountsWrite<'_> {
    fn deref_mut(&mut self) -> &mut Vec<Mount> {
        &mut self.0.mounts
    }
}
impl Drop for MountsWrite<'_> {
    fn drop(&mut self) {
        self.0.changed();
    }
}

static VFS: OnceLock<Vfs> = OnceLock::new();
static INPUT: OnceLock<PathBuf> = OnceLock::new();

/// Show host directory `dir` as the guest's `/dev/input`. Before [`init`].
pub fn set_input_dir(dir: &Path) {
    let _ = INPUT.set(dir.to_owned());
}

/// The host directory behind `/dev/input`, if any.
pub fn input_dir() -> Option<&'static Path> {
    INPUT.get().map(PathBuf::as_path)
}

/// The window's input devices at /dev/input (`--display`): this process's,
/// whatever namespace state it applies.
fn input_mount() -> Option<Mount> {
    let dir = input_dir()?;
    Some(Mount {
        guest: "/dev/input".into(),
        host: dir.to_owned(),
        area: Area::Input,
        source: None,
        fstype: None,
        own: false,
        seq: 0,
        fuse: None,
        shared_fuse: false,
        bind_source: None,
        projected_fuse: false,
        origin: None,
    })
}

struct PathMap {
    root: Option<PathBuf>,
    mounts: Vec<Mount>,
    rules: Vec<(String, Propagation)>,
}

// Preserve equal-length mount order, including a process-local input mount.
fn parse_map(text: &str, input: Option<Mount>) -> Result<PathMap, String> {
    let mut rules = Vec::new();
    let mut root = None;
    let mut mounts: Vec<Mount> = Vec::new();
    for (n, line) in text.lines().enumerate() {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut fields = line.split('\t');
        let (Some(kind), Some(guest), Some(host), None) =
            (fields.next(), fields.next(), fields.next(), fields.next())
        else {
            return Err(format!("line {}: expected 3 tab-separated fields", n + 1));
        };
        if kind == "bind-source" {
            let mount = mounts
                .iter_mut()
                .find(|mount| mount.guest == guest)
                .ok_or_else(|| format!("line {}: bind source has no map owner", n + 1))?;
            if !host.starts_with('/') {
                return Err(format!("line {}: invalid bind source", n + 1));
            }
            mount.bind_source = Some(host.into());
            continue;
        }
        if kind == "propagation" {
            let propagation = match host {
                "slave" => Propagation::Slave,
                "private" => Propagation::Private,
                "shared" => Propagation::Shared,
                _ => return Err(format!("line {}: invalid propagation", n + 1)),
            };
            rules.push((guest.into(), propagation));
            continue;
        }
        let area = match kind {
            "root" => {
                root = Some(PathBuf::from(host));
                continue;
            }
            "ro" => Area::Image,
            "rw" | "cgroup2" | "bpf" => Area::Writable,
            "kernfs" => Area::Kernfs,
            other if aim_storage::cgroup_v1::Controller::from_map_kind(other).is_some() => {
                Area::Writable
            }
            other => return Err(format!("line {}: unknown kind '{other}'", n + 1)),
        };
        let guest = guest.trim_end_matches('/');
        if !guest.starts_with('/') {
            return Err(format!("line {}: guest path must be absolute", n + 1));
        }
        // Cgroup filesystems are served by sys::cgroup; v1's fstype names
        // its controller, and cgroup2 is the unified membership hierarchy.
        let fstype = (matches!(kind, "cgroup2" | "bpf") || kind.starts_with("cgroup:"))
            .then(|| kind.to_string());
        mounts.push(Mount {
            guest: guest.to_string(),
            host: PathBuf::from(host),
            area,
            source: fstype
                .as_deref()
                .map(|t| if t == "bpf" { "bpf" } else { "none" }.to_string()),
            fstype,
            own: false,
            seq: 0,
            fuse: None,
            shared_fuse: false,
            bind_source: None,
            projected_fuse: false,
            origin: None,
        });
    }
    mounts.extend(input);
    mounts.sort_by(|a, b| b.guest.len().cmp(&a.guest.len()));
    Ok(PathMap {
        root,
        mounts,
        rules,
    })
}

/// Explicit external entry, equivalent to selecting an authenticated namespace
/// handle before loading guest code. Path-map access alone grants no membership.
pub(crate) fn enter_init_namespace(
    map: Option<&Path>,
    by_pid: Option<&Path>,
) -> Result<aim_storage::mount_namespace::Namespace, String> {
    let map = map.ok_or("--mount-namespace-from-init requires --path-map")?;
    let map = map
        .canonicalize()
        .map_err(|error| format!("mount namespace path-map: {error}"))?;
    let runtime = map
        .parent()
        .ok_or("mount namespace path-map has no runtime")?;
    let table = runtime.join("identity/by-pid");
    if let Some(requested) = by_pid {
        if requested
            .canonicalize()
            .map_err(|error| error.to_string())?
            != table.canonicalize().map_err(|error| error.to_string())?
        {
            return Err("mount namespace PID table belongs to another runtime".into());
        }
    }
    std::fs::read_to_string(&map)
        .and_then(|text| {
            parse_map(&text, None)
                .map(|_| ())
                .map_err(std::io::Error::other)
        })
        .map_err(|error| error.to_string())?;
    let process =
        aim_storage::process_namespace::ProcessIdentity::running(unsafe { libc::getpid() })
            .map_err(|error| error.to_string())?;
    aim_storage::process_namespace::InitNamespaceEntry::capture(&table, process)
        .map_err(|error| format!("mount namespace init entry: {error}"))
}

/// Native fork startup precedes VM restore. Inherit only the actual XNU
/// parent's authenticated current namespace, never the init origin fallback.
pub(crate) fn inherit_fork_namespace(map: Option<&Path>) -> Result<(), String> {
    let Some(runtime) = map.and_then(Path::parent) else {
        return Ok(());
    };
    let table = runtime.join("identity/by-pid");
    match std::fs::symlink_metadata(table.join("namespace-init")) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.to_string()),
        Ok(_) => {}
    }
    aim_storage::process_namespace::InitRegistration::read(&table)
        .map_err(|error| error.to_string())?;
    let child = aim_storage::process_namespace::ProcessIdentity::running(unsafe { libc::getpid() })
        .map_err(|error| error.to_string())?;
    match aim_storage::process_namespace::mount_namespace_of(&table, child) {
        Ok(_) => return Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.to_string()),
    }
    let parent =
        aim_storage::process_namespace::ProcessIdentity::running(unsafe { libc::getppid() })
            .map_err(|error| error.to_string())?;
    let namespace = aim_storage::process_namespace::mount_namespace_of(&table, parent)
        .map_err(|error| error.to_string())?;
    aim_storage::process_namespace::register_mount_namespace(&table, child, &namespace)
        .map_err(|error| error.to_string())
}

/// Without a path map, the processes of one run share a runtime directory
/// in the temporary directory, as the processes of one boot share
/// guest-init's: the first makes it and passes it on with `--runtime`.
static STANDALONE_RUNTIME: OnceLock<PathBuf> = OnceLock::new();
const STANDALONE_PREFIX: &str = "aim-mount-";
/// Use `dir` as this run's runtime directory (`--runtime`).
pub fn use_runtime(dir: PathBuf) {
    let _ = STANDALONE_RUNTIME.set(dir);
}
/// The run's runtime directory to pass on, when there is no path map.
pub fn standalone_runtime() -> Option<&'static Path> {
    STANDALONE_RUNTIME.get().map(PathBuf::as_path)
}
/// Every process of a run holds a shared lock on its directory's `holders`
/// for its lifetime; the kernel drops it however the process ends.
fn hold_standalone_runtime(directory: &Path) -> Result<(), String> {
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW)
        .open(directory.join("holders"))
        .map_err(|error| format!("{}: {error}", directory.display()))?;
    if unsafe { libc::flock(std::os::fd::AsRawFd::as_raw_fd(&file), libc::LOCK_SH) } < 0 {
        return Err(format!(
            "{}: {}",
            directory.display(),
            std::io::Error::last_os_error()
        ));
    }
    crate::sys::fdtab::hide(std::os::fd::IntoRawFd::into_raw_fd(file));
    Ok(())
}
/// Remove the runtime directories of runs that have ended: nothing holds
/// their `holders` lock any more.
fn sweep_standalone_runtimes() {
    let Ok(entries) = std::fs::read_dir(std::env::temp_dir()) else {
        return;
    };
    for entry in entries.flatten() {
        if !entry
            .file_name()
            .to_string_lossy()
            .starts_with(STANDALONE_PREFIX)
        {
            continue;
        }
        let directory = entry.path();
        let Ok(file) = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW)
            .open(directory.join("holders"))
        else {
            // Made before runs held their directory: stale once its maker,
            // named pid-seconds-microseconds, is gone.
            let name = entry.file_name().to_string_lossy().into_owned();
            let fields = name[STANDALONE_PREFIX.len()..]
                .split('-')
                .map(str::parse::<u64>)
                .collect::<Result<Vec<_>, _>>()
                .unwrap_or_default();
            if let [pid, start_seconds, start_microseconds] = fields[..]
                && !(aim_storage::process_namespace::ProcessIdentity {
                    host_pid: pid as i32,
                    start_seconds,
                    start_microseconds,
                })
                .is_live()
            {
                let _ = std::fs::remove_dir_all(&directory);
            }
            continue;
        };
        if unsafe {
            libc::flock(
                std::os::fd::AsRawFd::as_raw_fd(&file),
                libc::LOCK_EX | libc::LOCK_NB,
            )
        } == 0
        {
            let _ = std::fs::remove_dir_all(&directory);
        }
    }
}

/// Initialize from `--root` and, when given, a `--path-map` file (whose
/// `root` line overrides `root`).
pub fn init(root: &Path, map: Option<&Path>) -> Result<(), String> {
    let (map_root, mounts, mut runtime) = match map {
        Some(map) => {
            let text =
                std::fs::read_to_string(map).map_err(|e| format!("{}: {e}", map.display()))?;
            let parsed =
                parse_map(&text, input_mount()).map_err(|e| format!("{}: {e}", map.display()))?;
            *PROPAGATION_RULES.lock().unwrap() = parsed.rules;
            (
                parsed.root,
                parsed.mounts,
                map.parent().map(Path::to_path_buf),
            )
        }
        None => (None, input_mount().into_iter().collect(), None),
    };
    let root = map_root.as_deref().unwrap_or(root);
    let root = root
        .canonicalize()
        .map_err(|e| format!("--root {}: {e}", root.display()))?;
    if runtime.is_none() {
        let directory = match STANDALONE_RUNTIME.get() {
            Some(directory) => directory.clone(),
            None => {
                sweep_standalone_runtimes();
                let process = aim_storage::process_namespace::ProcessIdentity::running(unsafe {
                    libc::getpid()
                })
                .map_err(|error| error.to_string())?;
                let directory = std::env::temp_dir().join(format!(
                    "{STANDALONE_PREFIX}{}-{}-{}",
                    process.host_pid, process.start_seconds, process.start_microseconds
                ));
                std::fs::create_dir_all(&directory).map_err(|error| error.to_string())?;
                let _ = STANDALONE_RUNTIME.set(directory.clone());
                directory
            }
        };
        hold_standalone_runtime(&directory)?;
        runtime = Some(directory);
    }
    let read_only_stat = read_only_stat(&root);
    let journal =
        aim_storage::mount_namespace::Generation::propagation(runtime.as_deref().unwrap())
            .map_err(|error| format!("mount propagation generation: {error}"))?;
    let _ = VFS.set(Vfs {
        journal,
        image_attrs: read_only_stat
            .and_then(|st| aim_storage::image_attrs::Index::open(&root, st.st_dev)),
        root,
        mapped: map.is_some(),
        read_only_stat,
        mounts: MountTable::new(mounts),
        runtime,
        cwd: Mutex::new("/".into()),
    });
    if let Some(runtime) = runtime_dir() {
        let table = crate::sys::cred::by_pid_dir()
            .cloned()
            .unwrap_or_else(|| runtime.join("identity/by-pid"));
        if let Ok(_init) = aim_storage::process_namespace::InitRegistration::read(&table) {
            let process =
                aim_storage::process_namespace::ProcessIdentity::running(unsafe { libc::getpid() })
                    .map_err(|error| error.to_string())?;
            let id = aim_storage::process_namespace::mount_namespace_of(&table, process)
                .map_err(|error| format!("current process mount owner: {error}"))?;
            let owner = aim_storage::mount_namespace::Namespace::open(runtime, &id)
                .map_err(|error| error.to_string())?;
            *NAMESPACE_VIEW.lock().unwrap() = Some(NamespaceView {
                page: owner.generation().map_err(|error| error.to_string())?,
                owner,
                generation: 0,
                records: Default::default(),
            });
            refresh_namespace().map_err(|error| format!("mount namespace: errno {error}"))?;
        } else if !matches!(std::fs::symlink_metadata(table.join("namespace-init")),Err(error)if error.kind()==std::io::ErrorKind::NotFound)
        {
            return Err("invalid native init registration".into());
        } else {
            let process =
                aim_storage::process_namespace::ProcessIdentity::running(unsafe { libc::getpid() })
                    .map_err(|error| error.to_string())?;
            let id = format!(
                "standalone-{}-{}-{}",
                process.host_pid, process.start_seconds, process.start_microseconds
            );
            let owner = aim_storage::mount_namespace::Namespace::open(runtime, &id)
                .map_err(|error| error.to_string())?;
            let mut base = match map {
                Some(path) => std::fs::read_to_string(path).map_err(|error| error.to_string())?,
                None => String::new(),
            };
            if !base.lines().any(|line| line.starts_with("root\t")) {
                base = format!("root\t/\t{}\n{base}", vfs().root.display());
            }
            // The kernel's mounts start private; a path map is Android's
            // view, whose init makes the root shared.
            if !base
                .lines()
                .any(|line| line.starts_with("propagation\t/\t"))
            {
                base.push_str(if map.is_some() {
                    "propagation\t/\tshared\n"
                } else {
                    "propagation\t/\tprivate\n"
                });
            }
            owner.initialize(&base).map_err(|error| error.to_string())?;
            *NAMESPACE_VIEW.lock().unwrap() = Some(NamespaceView {
                page: owner.generation().map_err(|error| error.to_string())?,
                owner,
                generation: 0,
                records: Default::default(),
            });
            refresh_namespace()
                .map_err(|error| format!("standalone mount namespace: errno {error}"))?;
        }
    }
    Ok(())
}

/// The inode of `root`, if it is mounted read-only.
fn read_only_stat(root: &Path) -> Option<libc::stat> {
    let c = CString::new(root.as_os_str().as_bytes()).ok()?;
    let mut fs: libc::statfs = unsafe { std::mem::zeroed() };
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: NUL-terminated path, local buffers.
    let ok =
        unsafe { libc::statfs(c.as_ptr(), &mut fs) == 0 && libc::stat(c.as_ptr(), &mut st) == 0 };
    (ok && fs.f_flags & libc::MNT_RDONLY as u32 != 0).then_some(st)
}

/// Absolute walks have no preceding component to supply the root stat.
/// Recheck the mount view on each search, including after setns.
pub(crate) fn image_root_stat() -> Option<&'static libc::stat> {
    let v = VFS.get()?;
    let stat = v.read_only_stat.as_ref()?;
    (v.mapped && holder(&v.mounts.read(), "/").is_none()).then_some(stat)
}

pub(crate) fn image_attributes(st: &libc::stat) -> Option<&'static [u8]> {
    VFS.get()?.image_attrs.as_ref()?.get(st)
}

/// Whether host device `dev` is the read-only volume of the root: nothing
/// on it can have been changed by a guest.
pub fn on_read_only_root(dev: i32) -> bool {
    VFS.get()
        .and_then(|v| v.read_only_stat.as_ref())
        .is_some_and(|st| st.st_dev == dev)
}

/// Whether the root is the read-only image: a path map's root, or a
/// read-only volume, rather than a writable directory given as `--root`.
pub fn read_only_root() -> bool {
    VFS.get()
        .is_some_and(|v| v.mapped || v.read_only_stat.is_some())
}

/// Whether the guest's view has been set up.
pub fn initialized() -> bool {
    VFS.get().is_some()
}

fn vfs() -> &'static Vfs {
    VFS.get().expect("vfs not initialized")
}

pub fn root() -> &'static Path {
    &vfs().root
}

/// The guest-init runtime directory (`sockets`,
/// `identity`), when running under a path map.
pub fn runtime_dir() -> Option<&'static Path> {
    VFS.get()?.runtime.as_deref()
}

/// The host directory of the guest's `/dev`, which only the guest and
/// guest-init change, and its device.
pub(crate) fn dev_root() -> Option<(&'static [u8], i32)> {
    use std::os::unix::fs::MetadataExt;
    static ROOT: OnceLock<Option<(PathBuf, i32)>> = OnceLock::new();
    ROOT.get_or_init(|| {
        let dir = runtime_dir()?.join("dev");
        let device = std::fs::metadata(&dir).ok()?.dev() as i32;
        Some((dir, device))
    })
    .as_ref()
    .map(|(dir, device)| (dir.as_os_str().as_bytes(), *device))
}

/// One-way publication by guest-init. A process started before mount_all
/// must not cache missing storage owners or expose the host mount point.
pub(crate) fn data_pending() -> bool {
    static READY: OnceLock<()> = OnceLock::new();
    if READY.get().is_some() {
        return false;
    }
    let Some(runtime) = runtime_dir() else {
        return false;
    };
    if runtime.join("data-pending").try_exists().unwrap_or(true) {
        return true;
    }
    let _ = READY.set(());
    false
}

/// A mount as `/proc/mounts` lists it.
pub struct MountPoint {
    pub id: u64,
    pub parent: u64,
    pub shared: u64,
    pub master: u64,
    pub root: String,
    pub host: PathBuf,
    pub origin: Option<MountOrigin>,
    pub guest: String,
    pub area: Area,
    /// None for a plain directory of the path map.
    pub source: Option<String>,
    pub fstype: Option<String>,
}

/// The path map's directory entries (its "mounts"), shortest guest path
/// first (single-file entries are left out), then this process's own
/// mounts in mount order.
fn record_points(records: &[aim_storage::mount_namespace::MountRecord]) -> Vec<MountPoint> {
    records
        .iter()
        .map(|record| MountPoint {
            id: record.id,
            parent: record.parent,
            shared: record.shared,
            master: record.master,
            root: record.root.clone(),
            host: PathBuf::from(&record.host),
            origin: None,
            guest: record.guest.clone(),
            area: match record.kind.as_str() {
                "root" | "ro" => Area::Image,
                "kernfs" => Area::Kernfs,
                "input" => Area::Input,
                "host-device" => Area::HostDevice,
                _ => Area::Writable,
            },
            source: if record.kind == "root" {
                Some("/dev/root".into())
            } else if record.source.is_empty() {
                // Three-field path-map records carry the filesystem in
                // kind. Preserve parse_map's source as well as its type,
                // or procfs reports these kernel mounts as tmpfs/ext4.
                match record.kind.as_str() {
                    "bpf" => Some("bpf".into()),
                    "cgroup2" => Some("none".into()),
                    _ => None,
                }
            } else {
                Some(record.source.clone())
            },
            fstype: if record.kind == "root" {
                Some("erofs".into())
            } else if matches!(record.kind.as_str(), "bpf" | "cgroup2")
                || record.kind.starts_with("cgroup:")
            {
                Some(record.kind.clone())
            } else if record.fstype.is_empty() {
                None
            } else {
                Some(record.fstype.clone())
            },
        })
        .collect()
}
pub fn mount_points() -> Result<Vec<MountPoint>, Errno> {
    let id = mount_namespace_id().ok_or(errno::ENODEV)?;
    namespace_mount_points(&id)
}

/// Read another authenticated process's actual mount object inventory.
pub fn namespace_mount_points(id: &str) -> Result<Vec<MountPoint>, Errno> {
    let runtime = NAMESPACE_VIEW
        .lock()
        .unwrap()
        .as_ref()
        .map(|view| view.owner.runtime().to_path_buf())
        .or_else(|| runtime_dir().map(Path::to_path_buf))
        .ok_or(errno::ENODEV)?;
    let owner =
        aim_storage::mount_namespace::Namespace::open(&runtime, id).map_err(namespace_error)?;
    let backend = namespace_backend_points(id)?;
    let receiving = owner.read().map_err(namespace_error)?;
    let mut projected = Vec::new();
    for point in backend {
        let (mut origin, mut shared, mut master) = (0, 0, 0);
        if let Some(source) = &point.origin {
            let receiving_parent = receiving
                .mounts
                .iter()
                .filter(|candidate| {
                    candidate.guest != point.guest
                        && (candidate.guest == "/"
                            || below(&candidate.guest, &point.guest).is_some())
                })
                .max_by_key(|candidate| (candidate.guest.len(), candidate.id))
                .ok_or(errno::EIO)?;
            origin = source.id;
            if source.namespace == id
                || receiving_parent.shared != 0 && receiving_parent.shared == source.parent_shared
            {
                shared = source.shared;
                master = source.master;
            } else if source.parent_shared != 0 && receiving_parent.master == source.parent_shared {
                master = source.shared;
                if receiving_parent.shared != 0 {
                    shared = owner
                        .propagated_group(source.id, receiving_parent.shared)
                        .map_err(namespace_error)?;
                }
            } else {
                continue;
            }
        }
        projected.push(aim_storage::mount_namespace::MountRecord {
            id: 0,
            origin,
            parent: 0,
            shared,
            master,
            kind: "projected".into(),
            guest: point.guest.clone(),
            host: point.host.display().to_string(),
            source: point.source.clone().unwrap_or_default(),
            fstype: point.fstype.clone().unwrap_or_default(),
            root: point.root.clone(),
            own: true,
        });
    }
    let state = owner
        .sync_projections(&projected)
        .map_err(namespace_error)?;
    Ok(record_points(&state.mounts))
}
fn namespace_backend_points(id: &str) -> Result<Vec<MountPoint>, Errno> {
    let runtime = NAMESPACE_VIEW
        .lock()
        .unwrap()
        .as_ref()
        .map(|view| view.owner.runtime().to_path_buf())
        .or_else(|| runtime_dir().map(Path::to_path_buf))
        .ok_or(errno::ENODEV)?;
    let owner =
        aim_storage::mount_namespace::Namespace::open(&runtime, id).map_err(namespace_error)?;
    let state = owner.read().map_err(namespace_error)?;
    let receiving = state.clone();
    let PathMap {
        mut mounts,
        mut rules,
        ..
    } = parse_map(&state.base, None).map_err(|_| errno::EIO)?;
    let mut private = false;
    for event in state.events {
        if let Some(guest) = event.strip_prefix("remove\t") {
            if let Some(index) = mounts
                .iter()
                .position(|mount| mount.own && mount.guest == guest)
            {
                mounts.remove(index);
            }
        } else if let Some(guest) = event.strip_prefix("detach\t") {
            if let Some(target) = mounts
                .iter()
                .find(|mount| mount.own && mount.guest == guest)
                .cloned()
            {
                mounts.retain(|mount| {
                    !mount.own
                        || (mount.seq != target.seq
                            && (mount.seq <= target.seq || below(guest, &mount.guest).is_none()))
                });
            }
        } else if let Some(rest) = event.strip_prefix("move\t") {
            let (from, to) = rest.split_once('\t').ok_or(errno::EINVAL)?;
            for mount in mounts.iter_mut().filter(|mount| {
                mount.own && (mount.guest == from || below(from, &mount.guest).is_some())
            }) {
                mount.guest = format!("{to}{}", &mount.guest[from.len()..]);
            }
        } else if let Some(rest) = event.strip_prefix("propagation-flags\t") {
            let (guest, flags) = rest.rsplit_once('\t').ok_or(errno::EINVAL)?;
            let flags = flags.parse::<u64>().map_err(|_| errno::EINVAL)?;
            let kind = if flags & (1 << 19) != 0 {
                Propagation::Slave
            } else if flags & (1 << 20) != 0 {
                Propagation::Shared
            } else {
                Propagation::Private
            };
            rules.retain(|(root, _)| {
                root != guest
                    && (flags & 0x4000 == 0 || guest != "/" && below(guest, root).is_none())
            });
            rules.push((guest.into(), kind));
        } else if event.starts_with("policy\t") {
            continue;
        } else {
            for line in event.lines() {
                if line == "namespace\tprivate" {
                    private = true;
                    continue;
                }
                if let Some(rest) = line.strip_prefix("propagation\t") {
                    let (guest, kind) = rest.split_once('\t').ok_or(errno::EINVAL)?;
                    rules.push((
                        guest.into(),
                        match kind {
                            "private" => Propagation::Private,
                            "slave" => Propagation::Slave,
                            "shared" => Propagation::Shared,
                            _ => return Err(errno::EINVAL),
                        },
                    ));
                    continue;
                }
                if let Some(guest) = line.strip_prefix("mount-shared\t") {
                    if let Some(mount) = mounts
                        .iter_mut()
                        .find(|mount| mount.guest == guest && mount.own)
                    {
                        mount.shared_fuse = true;
                    }
                    continue;
                }
                let fields = line.split('\t').collect::<Vec<_>>();
                if fields.len() == 3 && fields[0] == "bind-source" {
                    if let Some(mount) = mounts
                        .iter_mut()
                        .find(|mount| mount.guest == fields[1] && mount.own)
                    {
                        mount.bind_source = Some(fields[2].into());
                    }
                    continue;
                }
                if !matches!(fields.len(), 5 | 8) {
                    return Err(errno::EINVAL);
                }
                let area = match fields[0] {
                    "ro" => Area::Image,
                    "rw" => Area::Writable,
                    "kernfs" => Area::Kernfs,
                    "host-device" => Area::HostDevice,
                    "input" => Area::Input,
                    _ => return Err(errno::EINVAL),
                };
                let seq = mounts.iter().map(|mount| mount.seq).max().unwrap_or(0) + 1;
                let mount = Mount {
                    guest: fields[1].into(),
                    host: fields[2].into(),
                    area,
                    source: Some(fields[3].into()),
                    fstype: Some(fields[4].into()),
                    own: true,
                    seq,
                    fuse: None,
                    shared_fuse: false,
                    bind_source: None,
                    projected_fuse: false,
                    origin: None,
                };
                let at = mounts
                    .iter()
                    .position(|known| known.guest.len() <= mount.guest.len())
                    .unwrap_or(mounts.len());
                mounts.insert(at, mount);
            }
        }
    }
    let propagation = |guest: &str| {
        rules
            .iter()
            .filter(|(root, _)| root == "/" || below(root, guest).is_some())
            .max_by_key(|(root, _)| root.len())
            .map(|(_, kind)| *kind)
            .unwrap_or(if private {
                Propagation::Private
            } else {
                Propagation::Shared
            })
    };
    mounts.retain(|mount| !mount.shared_fuse || propagation(&mount.guest) == Propagation::Private);
    for line in fuse_table_lines()? {
        let (fields, origin) = journal_fields(&line)?;
        if propagation(fields[0]) == Propagation::Private
            || !origin_visible(id, &receiving.mounts, fields[0], &origin)?
        {
            continue;
        }
        let (area, fstype) = if fields.len() == 7 {
            (
                match fields[4] {
                    "ro" => Area::Image,
                    "rw" => Area::Writable,
                    "kernfs" => Area::Kernfs,
                    "host-device" => Area::HostDevice,
                    "input" => Area::Input,
                    _ => return Err(errno::EIO),
                },
                fields[5],
            )
        } else {
            (Area::Writable, "fuse")
        };
        let seq = mounts.iter().map(|mount| mount.seq).max().unwrap_or(0) + 1;
        mounts.push(Mount {
            guest: fields[0].into(),
            host: fields[1].into(),
            area,
            source: Some(fields[2].into()),
            fstype: Some(fstype.into()),
            own: true,
            seq,
            fuse: None,
            shared_fuse: true,
            bind_source: if fields.len() == 7 && !fields[6].is_empty() {
                Some(fields[6].into())
            } else {
                None
            },
            projected_fuse: false,
            origin: origin.clone(),
        });
    }
    project_mounts(&mut mounts, propagation);
    mounts.sort_by(|a, b| b.guest.len().cmp(&a.guest.len()).then(b.seq.cmp(&a.seq)));
    let (mut map, mut own): (Vec<_>, Vec<_>) = mounts
        .iter()
        .filter(|mount| mount.own || mount.host.is_dir())
        .partition(|mount| !mount.own);
    map.reverse();
    own.reverse();
    Ok(map
        .into_iter()
        .chain(own)
        .map(|mount| MountPoint {
            id: 0,
            parent: 0,
            shared: 0,
            master: 0,
            root: "/".into(),
            host: mount.host.clone(),
            origin: mount.origin.clone(),
            guest: mount.guest.clone(),
            area: mount.area,
            source: mount.source.clone(),
            fstype: mount.fstype.clone(),
        })
        .collect())
}

/// Active guest mount roots, including file binds and mapped directory roots.
pub fn is_mountpoint(guest: &str) -> bool {
    let mounts = vfs().mounts.read();
    mounts.iter().any(|mount| {
        mount.guest == guest && !hidden(&mounts, mount) && (mount.own || mount.host.is_dir())
    })
}

/// The host paths the guest writes to: the path map's writable entries,
/// or the root without a path map. None before [`init`].
pub fn writable_hosts() -> Option<Vec<PathBuf>> {
    let v = VFS.get()?;
    if !v.mapped {
        return Some(vec![v.root.clone()]);
    }
    let mounts = v.mounts.read();
    Some(
        mounts
            .iter()
            .filter(|m| !m.own && m.area == Area::Writable)
            .map(|m| m.host.clone())
            .collect(),
    )
}

pub fn cwd() -> String {
    vfs().cwd.lock().unwrap().clone()
}

pub fn set_cwd(guest: String) {
    *vfs().cwd.lock().unwrap() = guest;
}

/// The rest of `path` below the mount point `at`, if it is there.
fn below<'a>(at: &str, path: &'a str) -> Option<&'a str> {
    if path == at {
        Some("")
    } else {
        path.strip_prefix(at).and_then(|r| r.strip_prefix('/'))
    }
}

/// Whether a later mount at or above the mount point of `m` hides it.
fn hidden(mounts: &[Mount], m: &Mount) -> bool {
    mounts
        .iter()
        .any(|n| n.seq > m.seq && below(&n.guest, &m.guest).is_some())
}

/// The mount that holds the normalized guest path, and the path below it:
/// the deepest one not hidden. `mounts` is ordered longest mount point
/// first, the latest first among equal ones.
fn holder<'a, 'p>(mounts: &'a MountsRead<'_>, guest: &'p str) -> Option<(&'a Mount, &'p str)> {
    holder_index(mounts, guest).map(|(i, rest)| (&mounts[i], rest))
}

fn holder_index<'p>(mounts: &MountsRead<'_>, guest: &'p str) -> Option<(usize, &'p str)> {
    // Index the first two bytes of the top component. Collisions keep
    // mount precedence and below() still checks the full path boundary.
    fn bucket(path: &str) -> usize {
        let bytes = path.strip_prefix('/').unwrap_or(path).as_bytes();
        let first = bytes.first().copied().unwrap_or(0);
        let second = bytes.get(1).copied().filter(|&b| b != b'/').unwrap_or(0);
        usize::from(first.wrapping_mul(31).wrapping_add(second) % 64)
    }
    let groups = mounts.0.by_prefix.get_or_init(|| {
        let mut groups = std::array::from_fn(|_| Vec::new());
        for (index, mount) in mounts.iter().enumerate() {
            if mounts.visible(index) {
                groups[bucket(&mount.guest)].push(index);
            }
        }
        groups
    });
    let path = guest.strip_prefix('/').unwrap_or(guest);
    if ["data", "metadata", "cache"]
        .iter()
        .any(|dir| below(dir, path).is_some())
        && data_pending()
    {
        return None;
    }
    groups[bucket(guest)].iter().find_map(|&index| {
        let mount = &mounts[index];
        Some((index, below(&mount.guest, guest)?))
    })
}

/// Host path and area of a normalized absolute guest path, without
/// following symlinks.
pub fn lookup(guest: &str) -> (PathBuf, Area) {
    let mut host = PathBuf::new();
    let area = lookup_into(guest, &mut host);
    (host, area)
}

// Reuse the walk's storage, but select the mount anew at each component.
fn lookup_into(guest: &str, host: &mut PathBuf) -> Area {
    host.clear();
    if HOST_DEVICES.contains(&guest) {
        host.push(guest);
        return Area::HostDevice;
    }
    if let Some(pts) = crate::sys::tty::pts_host(guest) {
        host.push(pts);
        return Area::HostDevice;
    }
    mounted_path(guest, host, holder(&vfs().mounts.read(), guest))
}

fn mounted_path(guest: &str, host: &mut PathBuf, mount: Option<(&Mount, &str)>) -> Area {
    if let Some((m, rest)) = mount {
        host.push(&m.host);
        if !rest.is_empty() {
            host.push(rest);
        }
        return m.area;
    }
    host.push(root());
    host.push(guest.trim_start_matches('/'));
    Area::Image
}

/// The path fs-attrs knows a normalized guest path by, so that a file has
/// one owner and mode through whichever mount it is reached (a bind shows
/// its source's): its path through the path map entry with the shortest
/// host prefix (the area itself rather than a bind into it), or through
/// the image root; in a tmpfs of this process, the host path (private to
/// the process and its children).
/// `path` below `prefix`, as `Path::strip_prefix`; a byte comparison first
/// rules out most of the mounts a lookup goes through.
fn strip_host_prefix<'p>(path: &'p Path, prefix: &Path) -> Option<&'p Path> {
    let bytes = prefix.as_os_str().as_bytes();
    let trimmed = if bytes.len() > 1 {
        bytes.strip_suffix(b"/").unwrap_or(bytes)
    } else {
        bytes
    };
    if !path.as_os_str().as_bytes().starts_with(trimmed) {
        return None;
    }
    path.strip_prefix(prefix).ok()
}

pub fn attr_key(guest: &str) -> Cow<'_, str> {
    if !guest.starts_with('/') {
        return Cow::Borrowed(guest);
    }
    let v = vfs();
    let device = HOST_DEVICES.contains(&guest) || guest.starts_with("/dev/pts/");
    let mounts = v.mounts.read();
    let roots = mounts.attr_roots();
    // A path map entry is itself a candidate for every descendant.
    // Only an earlier root containing the entry can beat it. Cache that
    // decision until the mount table changes, never the file's attributes.
    if !device
        && let Some((i, rest)) = holder_index(&mounts, guest)
        && !mounts[i].own
        && !rest.starts_with('/')
        && *mounts
            .0
            .canonical
            .get_or_init(|| (0..mounts.len()).map(|_| OnceLock::new()).collect())[i]
            .get_or_init(|| {
                roots
                    .iter()
                    .find(|&&j| strip_host_prefix(&mounts[i].host, &mounts[j].host).is_some())
                    == Some(&i)
            })
    {
        return Cow::Borrowed(guest);
    }
    drop(mounts);
    Cow::Owned(mapped_attr_key(guest))
}

fn mapped_attr_key(guest: &str) -> String {
    let (host, _) = lookup(guest);
    let v = vfs();
    let mounts = v.mounts.read();
    let roots = mounts.attr_roots();
    let area = roots.iter().find_map(|&i| {
        let m = &mounts[i];
        Some((m, strip_host_prefix(&host, &m.host)?))
    });
    if let Some((m, rest)) = area {
        return if rest.as_os_str().is_empty() {
            m.guest.clone()
        } else {
            format!("{}/{}", m.guest, rest.display())
        };
    }
    match host.strip_prefix(&v.root) {
        Ok(rel) => format!("/{}", rel.display()),
        Err(_) => host.display().to_string(),
    }
}

/// Mount `host` (with `area`) at the normalized guest path `guest`, over
/// whatever is there. `source` and `fstype` are what `/proc/mounts` shows.
pub fn add_mount(
    guest: &str,
    host: PathBuf,
    area: Area,
    source: &str,
    fstype: &str,
) -> Result<(), Errno> {
    install_mount(guest, host, area, source, fstype, None, None)
}
fn install_mount(
    guest: &str,
    host: PathBuf,
    area: Area,
    source: &str,
    fstype: &str,
    route: Option<FuseRoute>,
    bind_source: Option<String>,
) -> Result<(), Errno> {
    if !REPLAYING_NAMESPACE.with(std::cell::Cell::get) && mount_namespace_id().is_some() {
        let kind = match area {
            Area::Image => "ro",
            Area::Writable => "rw",
            Area::Kernfs => "kernfs",
            Area::HostDevice => "host-device",
            Area::Input => "input",
        };
        let shared = mount_propagation(guest) == Propagation::Shared;
        let mut event = format!("{kind}\t{guest}\t{}\t{source}\t{fstype}", host.display());
        if let Some(route) = &route {
            event.push_str(&format!(
                "\t{}\t{}\t{},{},{},{},{}",
                route.session.display(),
                route.relative,
                route.uid,
                route.gid,
                u8::from(route.allow_other),
                u8::from(route.default_permissions),
                u8::from(route.read_only)
            ));
        }
        event.push('\n');
        if shared {
            event.push_str(&format!("mount-shared\t{guest}\n"));
        }
        if let Some(source) = &bind_source {
            event.push_str(&format!("bind-source\t{guest}\t{source}\n"));
        }
        namespace_event(&event)?;
        if let Some(route) = &route {
            publish_fuse_route(guest, &host, source, Some(route))?;
        } else {
            publish_plain_mount(guest, &host, area, source, fstype, bind_source.as_deref())?;
        }
        return Ok(());
    }
    let guest = if guest == "/" {
        guest
    } else {
        guest.trim_end_matches('/')
    };
    let mut mounts = vfs().mounts.write();
    let seq = mounts.iter().map(|m| m.seq).max().unwrap_or(0) + 1;
    let at = mounts
        .iter()
        .position(|m| m.guest.len() <= guest.len())
        .unwrap_or(mounts.len());
    mounts.insert(
        at,
        Mount {
            guest: guest.to_string(),
            host,
            area,
            source: Some(source.to_string()),
            fstype: Some(fstype.to_string()),
            own: true,
            seq,
            fuse: route.clone(),
            shared_fuse: (route.is_some() || bind_source.is_some())
                && mount_propagation(guest) == Propagation::Shared,
            bind_source: bind_source.clone(),
            projected_fuse: false,
            origin: None,
        },
    );
    drop(mounts);
    if !REPLAYING_NAMESPACE.with(std::cell::Cell::get) {
        if let Some(route) = &route {
            let mount = vfs()
                .mounts
                .read()
                .iter()
                .find(|mount| mount.guest == guest && mount.own)
                .cloned()
                .ok_or(errno::ENOENT)?;
            publish_fuse_route(guest, &mount.host, source, Some(route))?;
        } else if bind_source.is_some() {
            let mount = vfs()
                .mounts
                .read()
                .iter()
                .find(|mount| mount.guest == guest && mount.own)
                .cloned()
                .ok_or(errno::ENOENT)?;
            publish_plain_mount(
                guest,
                &mount.host,
                area,
                source,
                fstype,
                bind_source.as_deref(),
            )?;
        }
    }
    Ok(())
}

/// The filesystem type of the mount that holds the normalized guest path.
pub fn fstype(guest: &str) -> Option<String> {
    let mounts = VFS.get()?.mounts.read();
    holder(&mounts, guest).and_then(|(m, _)| m.fstype.clone())
}

/// The kernel filesystem `guest` is on, and the path below its root, for
/// the mounts that name one (bpffs, cgroup2).
pub fn fs_path(guest: &str) -> Option<(String, String)> {
    let mounts = vfs().mounts.read();
    mounts
        .iter()
        .filter(|m| m.fstype.is_some())
        .filter_map(|m| {
            let rest = guest.strip_prefix(m.guest.as_str())?;
            (rest.is_empty() || rest.starts_with('/')).then_some((m, rest))
        })
        .max_by_key(|(m, _)| m.guest.len())
        .map(|(m, rest)| {
            let rest = if rest.is_empty() { "/" } else { rest };
            // A cgroup v1 hierarchy is a `cgroup` filesystem.
            let fstype = m.fstype.clone().unwrap();
            let fstype = if fstype.starts_with("cgroup:") {
                "cgroup".to_string()
            } else {
                fstype
            };
            (fstype, rest.to_string())
        })
}

pub fn remount_fuse(guest: &str, read_only: bool) -> Result<bool, Errno> {
    refresh_fuse_mounts()?;
    let mount = {
        let mounts = vfs().mounts.read();
        mounts
            .iter()
            .find(|mount| mount.guest == guest && mount.fuse.is_some())
            .cloned()
    };
    let Some(mount) = mount else { return Ok(false) };
    let seq = mount.seq;
    let mut route = mount.fuse.unwrap();
    route.read_only = read_only;
    publish_fuse_route(
        guest,
        &mount.host,
        mount.source.as_deref().unwrap_or("fuse"),
        Some(&route),
    )?;
    let mut mounts = vfs().mounts.write();
    if let Some(mount) = mounts
        .iter_mut()
        .find(|mount| mount.guest == guest && mount.seq == seq)
    {
        mount.fuse = Some(route);
    }
    drop(mounts);
    publish_mount_policy(guest)?;
    Ok(true)
}

/// Remove the latest mount this process made at `guest`.
pub fn remove_mount(guest: &str) -> Result<bool, Errno> {
    refresh_namespace()?;
    if !REPLAYING_NAMESPACE.with(std::cell::Cell::get) && mount_namespace_id().is_some() {
        if !vfs()
            .mounts
            .read()
            .iter()
            .any(|mount| mount.guest == guest && mount.own)
        {
            return Ok(false);
        }
        namespace_event(&format!("remove\t{guest}"))?;
        publish_fuse_route(guest, Path::new(""), "", None)?;
        return Ok(true);
    }
    if !REPLAYING_NAMESPACE.with(std::cell::Cell::get)
        && vfs()
            .mounts
            .read()
            .iter()
            .any(|mount| mount.guest == guest && mount.shared_fuse)
    {
        publish_fuse_route(guest, Path::new(""), "", None)?;
    }
    let mut mounts = vfs().mounts.write();
    match mounts.iter().position(|m| m.guest == guest && m.own) {
        Some(i) => {
            mounts.remove(i);
            Ok(true)
        }
        None => Ok(false),
    }
}

/// Whether the latest visible mount at `guest` has mounts attached below it.
pub fn mount_has_children(guest: &str) -> Result<bool, Errno> {
    refresh_namespace()?;
    let mounts = vfs().mounts.read();
    let Some(target) = mounts
        .iter()
        .find(|mount| mount.guest == guest && mount.own)
    else {
        return Ok(false);
    };
    Ok(mounts
        .iter()
        .any(|mount| mount.own && mount.seq > target.seq && below(guest, &mount.guest).is_some()))
}

/// Detach the latest mount at `guest` and every mount attached below that
/// visible mount. Older descendants hidden before the target was mounted stay
/// with the underlying mount tree.
pub fn detach_mount(guest: &str) -> Result<bool, Errno> {
    refresh_namespace()?;
    let detached = {
        let mounts = vfs().mounts.read();
        let Some(target) = mounts
            .iter()
            .find(|mount| mount.guest == guest && mount.own)
        else {
            return Ok(false);
        };
        mounts
            .iter()
            .filter(|mount| {
                mount.own
                    && (mount.guest == target.guest && mount.seq == target.seq
                        || mount.seq > target.seq && below(guest, &mount.guest).is_some())
            })
            .cloned()
            .collect::<Vec<_>>()
    };
    if !REPLAYING_NAMESPACE.with(std::cell::Cell::get) && mount_namespace_id().is_some() {
        namespace_event(&format!("detach\t{guest}"))?;
        for mount in detached.iter().filter(|mount| mount.shared_fuse) {
            publish_fuse_route(&mount.guest, Path::new(""), "", None)?;
        }
        return Ok(true);
    }
    if !REPLAYING_NAMESPACE.with(std::cell::Cell::get) {
        for mount in detached.iter().filter(|mount| mount.shared_fuse) {
            publish_fuse_route(&mount.guest, Path::new(""), "", None)?;
        }
    }
    let identities = detached
        .iter()
        .map(|mount| (mount.guest.as_str(), mount.seq))
        .collect::<Vec<_>>();
    vfs().mounts.write().retain(|mount| {
        !identities
            .iter()
            .any(|(guest, seq)| mount.guest == *guest && mount.seq == *seq)
    });
    Ok(true)
}

/// Move the latest mount at `from`, and this process's mounts below it, to
/// `to`.
pub fn move_mount(from: &str, to: &str) -> Result<bool, Errno> {
    refresh_namespace()?;
    if !REPLAYING_NAMESPACE.with(std::cell::Cell::get) && mount_namespace_id().is_some() {
        let moved = vfs()
            .mounts
            .read()
            .iter()
            .filter(|mount| {
                mount.own && (mount.guest == from || below(from, &mount.guest).is_some())
            })
            .cloned()
            .collect::<Vec<_>>();
        if !moved.iter().any(|mount| mount.guest == from) {
            return Ok(false);
        }
        namespace_event(&format!("move\t{from}\t{to}"))?;
        for mount in moved {
            if mount.shared_fuse {
                publish_fuse_route(&mount.guest, Path::new(""), "", None)?;
            }
            let guest = format!("{to}{}", &mount.guest[from.len()..]);
            if let Some(route) = &mount.fuse {
                publish_fuse_route(
                    &guest,
                    &mount.host,
                    mount.source.as_deref().unwrap_or("fuse"),
                    Some(route),
                )?;
            } else {
                publish_plain_mount(
                    &guest,
                    &mount.host,
                    mount.area,
                    mount.source.as_deref().unwrap_or(""),
                    mount.fstype.as_deref().unwrap_or(""),
                    mount.bind_source.as_deref(),
                )?;
            }
        }
        return Ok(true);
    }
    let mut mounts = vfs().mounts.write();
    let Some(i) = mounts.iter().position(|m| m.guest == from && m.own) else {
        return Ok(false);
    };
    let mut moved = vec![mounts.remove(i)];
    let below = format!("{from}/");
    while let Some(j) = mounts
        .iter()
        .position(|m| m.own && m.guest.starts_with(&below))
    {
        moved.push(mounts.remove(j));
    }
    drop(mounts);
    for m in moved {
        let guest = format!("{to}{}", &m.guest[from.len()..]);
        let (source, fstype) = (m.source.unwrap_or_default(), m.fstype.unwrap_or_default());
        let shared = m.shared_fuse;
        let projected = m.projected_fuse;
        install_mount(
            &guest,
            m.host,
            m.area,
            &source,
            &fstype,
            m.fuse,
            m.bind_source,
        )?;
        let mut mounts = vfs().mounts.write();
        if let Some(mount) = mounts
            .iter_mut()
            .find(|mount| mount.guest == guest && mount.own)
        {
            mount.shared_fuse = shared;
            mount.projected_fuse = projected;
        }
    }
    Ok(true)
}

/// This process's own mounts, oldest first, as `--mounts` text for the
/// program it execs: `ro|rw<TAB>guest<TAB>host<TAB>source<TAB>fstype`
/// lines.
pub(crate) fn fork_mounts_text(private: bool) -> Result<String, Errno> {
    let text = own_mounts_text();
    if !private {
        return Ok(text);
    }
    let owner = NAMESPACE_VIEW
        .lock()
        .unwrap()
        .as_ref()
        .map(|view| view.owner.clone())
        .ok_or(errno::ENODEV)?;
    let id = namespace_id("fork")?;
    let child = owner.clone_to(&id).map_err(namespace_error)?;
    child
        .append("namespace\tprivate\n")
        .map_err(namespace_error)?;
    Ok(text.replace(
        &format!("namespace-owner\t{}\n", owner.id()),
        &format!("namespace-owner\t{id}\n"),
    ))
}
pub(crate) fn publish_fork_mounts(pid: i32, text: &str) -> Result<(), Errno> {
    let id = text
        .lines()
        .find_map(|line| line.strip_prefix("namespace-owner\t"));
    publish_fork_namespace(pid, id)
}

pub(crate) fn publish_fork_namespace(pid: i32, id: Option<&str>) -> Result<(), Errno> {
    let Some(table) = crate::sys::cred::by_pid_dir() else {
        return Ok(());
    };
    let id = id.ok_or(errno::ENODEV)?;
    let process =
        aim_storage::process_namespace::ProcessIdentity::running(pid).map_err(namespace_error)?;
    aim_storage::process_namespace::register_mount_namespace(table, process, id)
        .map_err(namespace_error)
}

pub fn own_mounts_text() -> String {
    let mounts = vfs().mounts.read();
    let namespace = mount_namespace_id();
    let mut out = if PRIVATE_MOUNTS.load(Ordering::Acquire) {
        "namespace\tprivate\n".to_owned()
    } else {
        String::new()
    };
    if let Some(id) = namespace {
        out.push_str(&format!("namespace-owner\t{id}\n"));
        if let Some(runtime) = runtime_dir() {
            out.push_str(&format!("namespace-runtime\t{}\n", runtime.display()));
        }
    }
    for (root, kind) in PROPAGATION_RULES.lock().unwrap().iter() {
        out.push_str(&format!(
            "propagation\t{root}\t{}\n",
            match kind {
                Propagation::Private => "private",
                Propagation::Slave => "slave",
                Propagation::Shared => "shared",
            }
        ));
    }
    let mut own: Vec<&Mount> = mounts.iter().filter(|m| m.own).collect();
    own.reverse();
    for m in own {
        let area = match m.area {
            Area::Image => "ro",
            Area::Writable => "rw",
            Area::Kernfs => "kernfs",
            Area::HostDevice => "host-device",
            Area::Input => "input",
        };
        out.push_str(&format!(
            "{area}\t{}\t{}\t{}\t{}",
            m.guest,
            m.host.display(),
            m.source.as_deref().unwrap_or_default(),
            m.fstype.as_deref().unwrap_or_default()
        ));
        if let Some(route) = &m.fuse {
            out.push_str(&format!(
                "\t{}\t{}\t{},{},{},{},{}",
                route.session.display(),
                route.relative,
                route.uid,
                route.gid,
                u8::from(route.allow_other),
                u8::from(route.default_permissions),
                u8::from(route.read_only)
            ));
        }
        out.push('\n');
        if m.shared_fuse {
            out.push_str(&format!("mount-shared\t{}\n", m.guest));
        }
        if m.projected_fuse {
            out.push_str(&format!("mount-projected\t{}\n", m.guest));
        }
        if let Some(source) = &m.bind_source {
            out.push_str(&format!("bind-source\t{}\t{}\n", m.guest, source));
        }
    }
    out
}

/// Restore the mounts [`own_mounts_text`] described.
pub fn load_own_mounts(text: &str) -> Result<(), Errno> {
    if !REPLAYING_NAMESPACE.with(std::cell::Cell::get) {
        if let Some(id) = text
            .lines()
            .find_map(|line| line.strip_prefix("namespace-owner\t"))
        {
            if let Some(runtime) = text
                .lines()
                .find_map(|line| line.strip_prefix("namespace-runtime\t"))
                .map(PathBuf::from)
                .or_else(|| runtime_dir().map(Path::to_path_buf))
            {
                let owner = aim_storage::mount_namespace::Namespace::open(&runtime, id)
                    .map_err(namespace_error)?;
                let page = owner.generation().map_err(namespace_error)?;
                *NAMESPACE_VIEW.lock().unwrap() = Some(NamespaceView {
                    owner,
                    generation: 0,
                    page,
                    records: Default::default(),
                });
                refresh_namespace()?;
                publish_process_namespace()?;
                return Ok(());
            }
        }
    }
    if text.lines().any(|line| line == "namespace\tprivate") {
        PRIVATE_MOUNTS.store(true, Ordering::Release);
    }
    for line in text.lines() {
        let f: Vec<&str> = line.split('\t').collect();
        if let ["propagation", root, kind] = f.as_slice() {
            let kind = match *kind {
                "slave" => Propagation::Slave,
                "shared" => Propagation::Shared,
                _ => Propagation::Private,
            };
            PROPAGATION_RULES
                .lock()
                .unwrap()
                .push(((*root).into(), kind));
            continue;
        }
        if let ["mount-shared", guest] = f.as_slice() {
            let mut mounts = vfs().mounts.write();
            if let Some(mount) = mounts
                .iter_mut()
                .find(|mount| mount.guest == *guest && mount.own)
            {
                mount.shared_fuse = true;
            }
            continue;
        }
        if let ["mount-projected", guest] = f.as_slice() {
            let mut mounts = vfs().mounts.write();
            if let Some(mount) = mounts
                .iter_mut()
                .find(|mount| mount.guest == *guest && mount.own)
            {
                mount.projected_fuse = true;
            }
            continue;
        }
        if let ["bind-source", guest, source] = f.as_slice() {
            let mut mounts = vfs().mounts.write();
            if let Some(mount) = mounts
                .iter_mut()
                .find(|mount| mount.guest == *guest && mount.own)
            {
                mount.bind_source = Some((*source).into());
            }
            continue;
        }
        if f.len() == 5 || f.len() == 8 {
            let (area, guest, host, source, fstype) = (f[0], f[1], f[2], f[3], f[4]);
            let area = match area {
                "ro" => Area::Image,
                "rw" => Area::Writable,
                "kernfs" => Area::Kernfs,
                "host-device" => Area::HostDevice,
                "input" => Area::Input,
                _ => return Err(errno::EINVAL),
            };
            add_mount(guest, PathBuf::from(host), area, source, fstype)?;
            if f.len() == 8 {
                let policy = f[7]
                    .split(',')
                    .map(str::parse::<u32>)
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(|_| errno::EINVAL)?;
                if policy.len() != 5 || policy[2..].iter().any(|value| *value > 1) {
                    return Err(errno::EINVAL);
                }
                let mut mounts = vfs().mounts.write();
                if let Some(mount) = mounts
                    .iter_mut()
                    .find(|mount| mount.guest == guest && mount.own)
                {
                    mount.fuse = Some(FuseRoute {
                        session: PathBuf::from(f[5]),
                        relative: f[6].into(),
                        uid: policy[0],
                        gid: policy[1],
                        allow_other: policy[2] != 0,
                        default_permissions: policy[3] != 0,
                        read_only: policy[4] != 0,
                    });
                }
            }
        }
    }
    Ok(())
}

/// One inverse namespace view for a generated procfs read. Host aliases are
/// resolved once per view; a later read observes mount and symlink changes.
pub(crate) struct HostPathView {
    visible: Arc<Visible>,
    root: &'static Path,
    canonical_mounts: std::cell::OnceCell<Vec<(String, PathBuf)>>,
    canonical_root: std::cell::OnceCell<Cow<'static, Path>>,
}

/// The visible mounts of a mount table, by guest and host path.
struct Visible {
    mounts: Vec<(String, PathBuf)>,
    /// Those whose host path is not canonical when the table is first
    /// seen (an alias through a symlink, or not there yet): each view
    /// resolves them again. A canonical one stays so (`canonical_host`).
    aliases: Vec<(String, PathBuf)>,
}

impl HostPathView {
    pub(crate) fn capture() -> Option<Self> {
        /// The visible mounts of the last mount table seen, by its
        /// generation: the table changes far less often than a stat asks.
        static VISIBLE: Mutex<Option<(u64, Arc<Visible>)>> = Mutex::new(None);
        let v = VFS.get()?;
        let mounts = v.mounts.read();
        let mut visible = VISIBLE.lock().unwrap();
        let current = match visible.as_ref() {
            Some((generation, current)) if *generation == mounts.generation() => current.clone(),
            _ => {
                let all: Vec<_> = mounts
                    .iter()
                    .enumerate()
                    .filter(|(index, _)| mounts.visible(*index))
                    .map(|(_, m)| (m.guest.clone(), m.host.clone()))
                    .collect();
                let aliases = all
                    .iter()
                    .filter(|(_, host)| canonical_host(host).as_deref() != Some(host.as_path()))
                    .cloned()
                    .collect();
                let current = Arc::new(Visible {
                    mounts: all,
                    aliases,
                });
                *visible = Some((mounts.generation(), current.clone()));
                current
            }
        };
        drop(visible);
        Some(Self {
            visible: current,
            root: &v.root,
            canonical_mounts: std::cell::OnceCell::new(),
            canonical_root: std::cell::OnceCell::new(),
        })
    }

    pub(crate) fn guest_path(&self, host: &Path) -> Option<String> {
        let s = host.to_str()?;
        if HOST_DEVICES.contains(&s) {
            return Some(s.to_owned());
        }
        if let Some(guest) = crate::sys::tty::pts_guest(s) {
            return Some(guest);
        }
        let mut best: Option<(usize, &str, &Path)> = None;
        let canonical = self.canonical_mounts.get_or_init(|| {
            self.visible
                .aliases
                .iter()
                .filter_map(|(guest, path)| {
                    canonical_host(path).map(|path| (guest.clone(), path.into_owned()))
                })
                .collect()
        });
        // The implicit root competes with bind aliases of the same host tree;
        // a later alias cannot rename ordinary paths already rooted at `/`.
        let root = self
            .canonical_root
            .get_or_init(|| canonical_host(self.root).unwrap_or(Cow::Borrowed(self.root)));
        let mounts = || {
            self.visible
                .mounts
                .iter()
                .chain(canonical)
                .map(|(guest, host)| (guest.as_str(), host.as_path()))
        };
        let alias = (root.as_os_str() != self.root.as_os_str()).then_some(("/", root.as_ref()));
        for (guest, prefix) in mounts().chain([("/", self.root)]).chain(alias) {
            let len = prefix.as_os_str().len();
            if best.is_none_or(|(n, name, _)| len > n || (len == n && guest.len() < name.len()))
                && let Some(rest) = strip_host_prefix(host, prefix)
            {
                best = Some((len, guest, rest));
            }
        }
        // A bind this process opened nothing through gives way to a mount it
        // did, unless it is mounted below that one.
        let opened = OPENED.lock().unwrap();
        if best.is_some_and(|(_, guest, _)| guest != "/" && !opened.contains(guest)) {
            let showing: Vec<_> = mounts()
                .filter_map(|(guest, prefix)| {
                    let rest = strip_host_prefix(host, prefix)?;
                    Some((prefix.as_os_str().len(), guest, rest))
                })
                .collect();
            let reached = |guest: &str| {
                showing
                    .iter()
                    .any(|(_, at, _)| opened.contains(*at) && below(at, guest).is_some())
            };
            best = showing
                .iter()
                .filter(|(_, guest, _)| reached(guest))
                .max_by_key(|(len, guest, _)| (*len, std::cmp::Reverse(guest.len())))
                .copied()
                .or(best);
        }
        drop(opened);
        let (_, guest, rest) = best?;
        Some(if rest.as_os_str().is_empty() {
            guest.to_owned()
        } else {
            format!("{}/{}", guest.trim_end_matches('/'), rest.display())
        })
    }
}

/// Darwin can confirm an already canonical mount in one lookup. Only
/// accept an exact match. Aliases and incomplete replies still use realpath.
fn host_path_is_canonical(path: &Path) -> bool {
    let Ok(name) = CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    let mut attrs = libc::attrlist {
        bitmapcount: libc::ATTR_BIT_MAP_COUNT,
        reserved: 0,
        commonattr: libc::ATTR_CMN_FULLPATH,
        volattr: 0,
        dirattr: 0,
        fileattr: 0,
        forkattr: 0,
    };
    #[repr(C)]
    struct Reply {
        size: u32,
        path: libc::attrreference_t,
        bytes: [u8; libc::PATH_MAX as usize],
    }
    // SAFETY: plain integer fields, a NUL-terminated name and a sized local buffer.
    let mut reply: Reply = unsafe { std::mem::zeroed() };
    let status = unsafe {
        libc::getattrlist(
            name.as_ptr(),
            (&raw mut attrs).cast(),
            (&raw mut reply).cast(),
            size_of::<Reply>(),
            libc::FSOPT_REPORT_FULLSIZE,
        )
    };
    let len = reply.path.attr_length as usize;
    status == 0
        && (reply.size as usize) <= size_of::<Reply>()
        && reply.path.attr_dataoffset as usize == size_of::<libc::attrreference_t>()
        && (reply.size as usize) >= std::mem::offset_of!(Reply, bytes) + len
        && reply.bytes.get(..len) == Some(name.as_bytes_with_nul())
}

/// The canonical form of a mount's host path. A path that was already
/// canonical stays so and is resolved once per process; one through a
/// symlink is resolved again each time, so a retargeted alias is seen.
fn canonical_host(path: &Path) -> Option<Cow<'_, Path>> {
    // Hashed as bytes: Path's own ordering compares component by component.
    static CANONICAL: std::sync::LazyLock<Mutex<HashSet<std::ffi::OsString>>> =
        std::sync::LazyLock::new(Default::default);
    if CANONICAL.lock().unwrap().contains(path.as_os_str()) {
        return Some(Cow::Borrowed(path));
    }
    let canonical = if host_path_is_canonical(path) {
        Cow::Borrowed(path)
    } else {
        Cow::Owned(path.canonicalize().ok()?)
    };
    if canonical.as_ref() == path {
        CANONICAL
            .lock()
            .unwrap()
            .insert(canonical.as_os_str().to_owned());
    }
    Some(canonical)
}

/// Guest path of a host path, if it lies inside the root or a mapped area.
pub fn guest_path_of_host(host: &Path) -> Option<String> {
    HostPathView::capture()?.guest_path(host)
}

/// Guest path of an open directory fd, and whether it is by host names
/// (one the host knows it by, which [`visible`] maps), not as the guest
/// names it already (a FUSE file's, a synthesized directory's).
fn guest_path_of_fd(fd: i32) -> Result<(String, bool), Errno> {
    use std::os::fd::AsRawFd;
    let pin = crate::sys::fdtab::pin_guest(fd)?;
    let fd = pin.descriptor().as_raw_fd();
    if let Some(file) = crate::sys::fuse_client::get(fd) {
        if !file.directory {
            return Err(errno::ENOTDIR);
        }
        return Ok((file.guest.clone(), false));
    }
    if crate::sys::fdtab::path_reference(fd).is_some() {
        return Err(errno::ENOTDIR);
    }
    let mut stat: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(fd, &mut stat) } < 0 {
        return Err(errno::last());
    }
    if stat.st_mode & libc::S_IFMT != libc::S_IFDIR {
        return Err(errno::ENOTDIR);
    }
    if let Some(p) = crate::sys::synthesized_dir_path(fd) {
        return Ok((p, false));
    }
    let mut buf = [0u8; libc::PATH_MAX as usize];
    // SAFETY: F_GETPATH writes at most PATH_MAX bytes.
    if unsafe { libc::fcntl(fd, libc::F_GETPATH, buf.as_mut_ptr()) } < 0 {
        return Err(errno::last());
    }
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    let host = Path::new(OsStr::from_bytes(&buf[..len]));
    Ok((
        guest_path_of_host(host).unwrap_or_else(|| host.display().to_string()),
        true,
    ))
}

/// `guest`, a path of host names, as the guest names it: an entry of a
/// locked directory by its no-key name (fscrypt).
pub(crate) fn visible(guest: String) -> Result<String, Errno> {
    if !crate::sys::fscrypt::locking()? {
        return Ok(guest);
    }
    Ok(Walk::of(&guest, true, 0)?.guest)
}

pub struct Resolved {
    pub host: CString,
    pub guest: String,
    pub area: Area,
    /// Whether the walk passed an encrypted directory whose key is present
    /// that holds it, so that it is not locked (fscrypt, [`dir_lock`]).
    pub unlocked: bool,
}

impl Resolved {
    /// Whether the guest may not modify this path (the image under a path
    /// map): writes fail with EROFS.
    pub fn read_only(&self) -> bool {
        self.area == Area::Image && vfs().mapped
    }

    /// Reuse a walk's non-symlink lstat only on the read-only system
    /// volume. A read-only bind may have writable backing elsewhere.
    pub(crate) fn image_stat(&self) -> Option<libc::stat> {
        if !self.read_only() {
            return None;
        }
        let dev = vfs().read_only_stat.as_ref()?.st_dev;
        let host = OsStr::from_bytes(self.host.as_bytes());
        // An alias outside the image could be retargeted to another inode.
        strip_host_prefix(Path::new(host), root())?;
        let stat = image_node(host)?.1?;
        (stat.st_dev == dev && matches!(stat.st_mode & libc::S_IFMT, libc::S_IFREG | libc::S_IFDIR))
            .then_some(stat)
    }
}

/// Prove a path needs no canonicalization without following aliases, magic
/// links or mutable mounts. A read-only final inode alone is insufficient.
pub(crate) fn canonical_image_path(
    path: &str,
    search: impl FnMut(&str, Option<&libc::stat>) -> bool,
) -> bool {
    vfs().mapped
        && vfs()
            .read_only_stat
            .as_ref()
            .is_some_and(|st| image_walk(path, st.st_dev, search))
}

fn image_walk(
    path: &str,
    dev: i32,
    mut search: impl FnMut(&str, Option<&libc::stat>) -> bool,
) -> bool {
    if !path.starts_with('/') || !path.is_ascii() {
        return false;
    }
    let mut parent = "/";
    let mut known = None;
    for part in path[1..].split('/') {
        if matches!(part, "" | "." | "..") || !search(parent, known.as_ref()) {
            return false;
        }
        let end = parent.len().max(1) + usize::from(parent != "/") + part.len();
        let prefix = &path[..end];
        let (host, area) = lookup(prefix);
        if area != Area::Image || host != root().join(&prefix[1..]) || fuse_route(prefix).is_some()
        {
            return false;
        }
        let (_, Some(stat)) = link_target(&host, area) else {
            return false;
        };
        if stat.st_dev != dev {
            return false;
        }
        let kind = stat.st_mode & libc::S_IFMT;
        if end == path.len() {
            return matches!(kind, libc::S_IFREG | libc::S_IFDIR)
                && guest_path_of_host(&host).as_deref() == Some(path);
        }
        if kind != libc::S_IFDIR {
            return false;
        }
        known = Some(stat);
        parent = prefix;
    }
    false
}

#[derive(Clone)]
enum LinkTarget {
    Owned(Vec<u8>),
    Image(Arc<[u8]>),
}

impl std::ops::Deref for LinkTarget {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        match self {
            Self::Owned(bytes) => bytes,
            Self::Image(bytes) => bytes,
        }
    }
}

/// [`link_target`]'s answers for the read-only image (a symlink's target,
/// else the lstat of what is there), which never change: resolving walks
/// every component, and the image's paths are the most walked.
type ImageNode = (Option<LinkTarget>, Option<libc::stat>);
static IMAGE_LINKS: RwLock<Option<HashMap<OsString, ImageNode>>> = RwLock::new(None);
const IMAGE_LINKS_MAX: usize = 1 << 14;

fn image_node(host: &OsStr) -> Option<ImageNode> {
    IMAGE_LINKS.read().as_ref()?.get(host).cloned()
}

/// Borrow the caller's buffer for short paths. Never truncate long names
/// or accept embedded NULs.
pub(crate) fn host_name<'a>(path: &Path, buf: &'a mut [u8]) -> Option<Cow<'a, std::ffi::CStr>> {
    let bytes = path.as_os_str().as_bytes();
    if bytes.len() >= buf.len() {
        return CString::new(bytes).ok().map(Cow::Owned);
    }
    buf[..bytes.len()].copy_from_slice(bytes);
    buf[bytes.len()] = 0;
    std::ffi::CStr::from_bytes_with_nul(&buf[..=bytes.len()])
        .ok()
        .map(Cow::Borrowed)
}

/// The target of `host` if it is a symlink, else (where an lstat found it)
/// its stat: a walk's check of the directory it is then needs no stat of
/// its own.
fn link_target(host: &Path, area: Area) -> ImageNode {
    let cache = area == Area::Image && vfs().mapped;
    let node = |host: &Path| {
        let mut buf = [0; 256];
        let Some(name) = host_name(host, &mut buf) else {
            return (None, None);
        };
        let mut stat: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::lstat(name.as_ptr(), &mut stat) } < 0 {
            return (None, None);
        }
        if stat.st_mode & libc::S_IFMT != libc::S_IFLNK {
            return (None, Some(stat));
        }
        let target = std::fs::read_link(host).ok().map(|path| {
            let bytes = path.into_os_string().into_vec();
            if cache {
                LinkTarget::Image(bytes.into())
            } else {
                LinkTarget::Owned(bytes)
            }
        });
        (target, None)
    };
    if !cache {
        return node(host);
    }
    if let Some(known) = image_node(host.as_os_str()) {
        return known;
    }
    let known = node(host);
    let mut links = IMAGE_LINKS.write();
    let map = links.get_or_insert_with(HashMap::new);
    if map.len() >= IMAGE_LINKS_MAX {
        map.clear();
    }
    map.insert(host.as_os_str().to_owned(), known.clone());
    known
}

/// Resolve a guest path relative to a Linux dirfd into a host path.
pub fn resolve(dirfd: i32, path: &[u8], follow_last: bool) -> Result<Resolved, Errno> {
    resolve_inner(dirfd, path, follow_last, false, false, None, |_, _| Ok(()))
}
/// Resolve from the actual cwd/dirfd and check each searched directory, including
/// directories visited before a symlink or dot-dot changes the resolved path.
/// `check` gets the directory's path by its host names, as [`lookup`] maps
/// it ([`visible`] gives the guest's).
pub fn resolve_checked(
    dirfd: i32,
    path: &[u8],
    follow_last: bool,
    check: impl FnMut(&str, Option<&libc::stat>) -> Result<(), Errno>,
) -> Result<Resolved, Errno> {
    resolve_inner(dirfd, path, follow_last, true, false, None, check)
}
/// The last non-link lstat on a writable mount, for an immediate metadata
/// query only. Image paths have their own volume checks in `image_stat`.
pub(crate) fn resolve_for_stat(
    dirfd: i32,
    path: &[u8],
    follow_last: bool,
    check: impl FnMut(&str, Option<&libc::stat>) -> Result<(), Errno>,
) -> Result<(Resolved, Option<libc::stat>), Errno> {
    resolve_for_open(dirfd, path, follow_last, check, &mut |_| {})
}

/// Sample the searched directory before the final writable inode lookup.
/// A link may restart the walk, so only the last sample can be used.
pub(crate) fn resolve_for_open(
    dirfd: i32,
    path: &[u8],
    follow_last: bool,
    check: impl FnMut(&str, Option<&libc::stat>) -> Result<(), Errno>,
    before: &mut dyn FnMut(Option<&libc::stat>),
) -> Result<(Resolved, Option<libc::stat>), Errno> {
    let mut stat = None;
    let resolved = resolve_inner(
        dirfd,
        path,
        follow_last,
        true,
        false,
        Some((&mut stat, before)),
        check,
    )?;
    Ok((resolved, stat))
}

/// [`resolve_checked`] of a path whose last component may be created: in a
/// locked directory (fscrypt) that is ENOKEY, unless it names an entry.
pub fn resolve_checked_new(
    dirfd: i32,
    path: &[u8],
    follow_last: bool,
    check: impl FnMut(&str, Option<&libc::stat>) -> Result<(), Errno>,
) -> Result<Resolved, Errno> {
    resolve_inner(dirfd, path, follow_last, true, true, None, check)
}

/// The lock (fscrypt) of the directory with the guest path `dir` (by its
/// host names). Nothing off the data filesystem
/// ([`off_data`](crate::sys::fscrypt::off_data)) or below an encrypted
/// directory whose key is present is locked: `unlocked` keeps the host
/// path of the last such directory a walk passed, so that the directories
/// below it are not asked.
/// `stat` is the directory's host lstat where the walk took one. Returns
/// the lock and host path only when names need translation.
fn dir_lock(
    dir: &str,
    host: &mut PathBuf,
    unlocked: &mut Option<PathBuf>,
    stat: Option<&libc::stat>,
) -> Result<Option<(Lock, CString)>, Errno> {
    let area = lookup_into(dir, host);
    if unlocked.as_ref().is_some_and(|root| host.starts_with(root))
        || crate::sys::fscrypt::off_data(host, area)?
    {
        return Ok(None);
    }
    let mut buf = [0; 256];
    let path = host_name(host, &mut buf).ok_or(errno::EINVAL)?;
    match crate::sys::fscrypt::path_lock(&path, stat)? {
        lock @ Lock::Locked(..) => Ok(Some((lock, path.into_owned()))),
        Lock::Unlocked => {
            *unlocked = Some(std::mem::take(host));
            Ok(None)
        }
        Lock::Plain => Ok(None),
    }
}

/// The components a walk has passed: as the guest names them and, once a
/// locked directory's no-key name stands for an entry (fscrypt), as the
/// host does.
struct Walk {
    guest: String,
    host: Option<String>,
    /// The host path of the last encrypted directory passed whose key is
    /// present ([`dir_lock`]).
    unlocked: Option<PathBuf>,
    lock_path: PathBuf,
}

impl Walk {
    fn root(path_len: usize) -> Self {
        let mut guest = String::with_capacity(path_len + 1);
        guest.push('/');
        Self {
            guest,
            host: None,
            unlocked: None,
            lock_path: PathBuf::new(),
        }
    }

    /// The walk that passed `dir`, a path of host names, naming its
    /// components as the guest does ([`visible`]).
    fn of(dir: &str, locking: bool, suffix_len: usize) -> Result<Self, Errno> {
        let mut walk = Self::root(dir.len() + suffix_len);
        for name in dir.split('/').filter(|name| !name.is_empty()) {
            let name = name.as_bytes();
            if locking && let Some((lock, _)) = walk.lock(None)? {
                let shown = crate::sys::fscrypt::guest_name(&lock, name);
                walk.append(&shown, name);
            } else {
                walk.append(name, name);
            }
        }
        Ok(walk)
    }

    fn lock(&mut self, stat: Option<&libc::stat>) -> Result<Option<(Lock, CString)>, Errno> {
        dir_lock(
            self.host.as_deref().unwrap_or(&self.guest),
            &mut self.lock_path,
            &mut self.unlocked,
            stat,
        )
    }

    /// Keep both prefixes incrementally. They diverge only for no-key names.
    fn append(&mut self, shown: &[u8], actual: &[u8]) {
        fn add(path: &mut String, name: &[u8]) {
            if path.len() > 1 {
                path.push('/');
            }
            path.push_str(&String::from_utf8_lossy(name));
        }
        if shown != actual && self.host.is_none() {
            self.host = Some(self.guest.clone());
        }
        if let Some(host) = &mut self.host {
            add(host, actual);
        }
        add(&mut self.guest, shown);
    }

    fn push(
        &mut self,
        name: &[u8],
        locking: bool,
        new: bool,
        directory: Option<&libc::stat>,
    ) -> Result<(), Errno> {
        let host = if locking && let Some((lock, dir)) = self.lock(directory)? {
            crate::sys::fscrypt::host_name(&lock, &dir, name, new)?
        } else {
            None
        };
        self.append(name, host.as_deref().unwrap_or(name));
        Ok(())
    }

    fn pop(&mut self) {
        fn parent(path: &mut String) {
            path.truncate(path.rfind('/').unwrap().max(1));
        }
        parent(&mut self.guest);
        if let Some(host) = &mut self.host {
            parent(host);
        }
    }
    fn clear(&mut self) {
        self.guest.truncate(1);
        self.host = None;
    }
    fn finish(self, host: PathBuf, area: Area) -> Result<Resolved, Errno> {
        Ok(Resolved {
            unlocked: self
                .unlocked
                .as_ref()
                .is_some_and(|root| host.starts_with(root)),
            host: host_cstring(host)?,
            guest: self.guest,
            area,
        })
    }

    // Select a component's FUSE route and backing path from one mount
    // snapshot. Encrypted names and host devices have distinct routing rules.
    fn component(&self, host: &mut PathBuf) -> Result<Area, FuseRoute> {
        let guest = self.guest.as_str();
        if self.host.is_some() || HOST_DEVICES.contains(&guest) || guest.starts_with("/dev/pts/") {
            if let Some(route) = fuse_route(guest) {
                return Err(route);
            }
            return Ok(lookup_into(self.host_path(), host));
        }
        let mounts = vfs().mounts.read();
        let mount = holder(&mounts, guest);
        if let Some(route) = mount.and_then(|(m, rest)| relative_route(m, rest)) {
            return Err(route);
        }
        host.clear();
        Ok(mounted_path(guest, host, mount))
    }

    fn host_path(&self) -> &str {
        self.host.as_deref().unwrap_or(&self.guest)
    }
}

fn host_cstring(path: PathBuf) -> Result<CString, Errno> {
    CString::new(path.into_os_string().into_vec()).map_err(|_| errno::EINVAL)
}

fn resolve_inner(
    dirfd: i32,
    path: &[u8],
    follow_last: bool,
    relative_base: bool,
    new: bool,
    mut last: Option<(&mut Option<libc::stat>, &mut dyn FnMut(Option<&libc::stat>))>,
    mut check: impl FnMut(&str, Option<&libc::stat>) -> Result<(), Errno>,
) -> Result<Resolved, Errno> {
    refresh_fuse_mounts()?;
    if path.is_empty() {
        return Err(errno::ENOENT);
    }
    let locking = crate::sys::fscrypt::locking()?;
    let data_device = crate::sys::fscrypt::data_device()?;
    fn parts(path: &[u8]) -> impl DoubleEndedIterator<Item = &[u8]> {
        path.split(|&b| b == b'/').filter(|part| !part.is_empty())
    }
    // Keep one buffer and a cursor per active link. A nested link runs
    // before the unconsumed suffix of its parent.
    let mut pending: Vec<(LinkTarget, usize)> = Vec::new();
    let mut base = String::new();
    // A checked walk relative to a directory fd starts where that
    // directory's path, by host names, leaves it: it is walked once.
    let mut done = if path[0] == b'/' {
        Walk::root(path.len())
    } else {
        let (dir, host_names) = if dirfd == LINUX_AT_FDCWD {
            (cwd(), false)
        } else {
            guest_path_of_fd(dirfd)?
        };
        if !relative_base {
            base = if host_names { visible(dir)? } else { dir };
            Walk::root(base.len() + path.len())
        } else if host_names {
            Walk::of(&dir, locking, path.len())?
        } else {
            let mut walk = Walk::root(dir.len() + path.len());
            for part in parts(dir.as_bytes()) {
                walk.push(part, locking, false, None)?;
            }
            walk
        }
    };
    let mut input = parts(base.as_bytes()).chain(parts(path)).peekable();
    let mut host = PathBuf::with_capacity(root().as_os_str().len() + done.guest.capacity());
    let mut links = 0;
    let mut fuse_walk = None;
    // The host lstat of the walk's last component, where one was taken;
    // for a checked walk's start, its directory's (on the image, kept).
    let mut known = if relative_base {
        let area = lookup_into(done.host_path(), &mut host);
        link_target(&host, area).1
    } else {
        None
    };
    loop {
        let depth = pending.len();
        let (c, exhausted) = if let Some((target, pos)) = pending.last_mut() {
            let start = *pos;
            while *pos < target.len() && target[*pos] != b'/' {
                *pos += 1;
            }
            let part = &target[start..*pos];
            while target.get(*pos) == Some(&b'/') {
                *pos += 1;
            }
            if part.is_empty() {
                if *pos == target.len() {
                    pending.pop();
                }
                continue;
            }
            (part, *pos == target.len())
        } else if let Some(part) = input.next() {
            (part, false)
        } else {
            break;
        };
        // The checks stat the directory by its host names.
        check(done.host_path(), known.as_ref())?;
        match c {
            b"." => continue,
            b".." => {
                fuse_walk = None;
                known = None;
                done.pop();
                continue;
            }
            _ => {}
        }
        let directory = known.take();
        let is_last = depth == usize::from(exhausted) && input.peek().is_none();
        done.push(c, locking, new && is_last, directory.as_ref())?;
        if exhausted {
            pending.pop();
        }
        if is_last && !follow_last {
            break;
        }
        if done.guest == "/proc" || done.guest.starts_with("/proc/") {
            continue;
        }
        let area = match done.component(&mut host) {
            Ok(area) => area,
            Err(route) => {
                let next = match crate::sys::fuse_client::Walk::advance(&route, fuse_walk.as_ref())
                {
                    Ok(next) => next,
                    Err(errno::ENOENT) if is_last => {
                        fuse_walk = None;
                        continue;
                    }
                    Err(error) => return Err(error),
                };
                if next.mode & libc::S_IFMT as u32 != libc::S_IFLNK as u32 {
                    if !is_last && next.mode & libc::S_IFMT as u32 != libc::S_IFDIR as u32 {
                        return Err(errno::ENOTDIR);
                    }
                    fuse_walk = Some(next);
                    continue;
                }
                fuse_walk = None;
                links += 1;
                if links > MAX_SYMLINKS {
                    return Err(errno::ELOOP);
                }
                done.pop();
                let target = crate::sys::fuse_client::readlink_node(&route, next.node())?;
                if target.first() == Some(&b'/') {
                    done.clear();
                }
                pending.push((LinkTarget::Owned(target), 0));
                continue;
            }
        };
        fuse_walk = None;
        if is_last
            && area == Area::Writable
            && let Some((_, before)) = &mut last
        {
            before(directory.as_ref());
        }
        // Below an encrypted directory whose key is present nothing is locked
        // ([`dir_lock`]). A directory whose lock the walk asks for is looked up
        // each time: another may be at its path.
        let unlocked = !locking
            || done
                .unlocked
                .as_ref()
                .is_some_and(|root| host.starts_with(root));
        let device = data_device.filter(|_| unlocked);
        let parent = directory.map(|directory| (directory.st_dev, directory.st_ino));
        let on = match (parent, device) {
            _ if is_last || area != Area::Writable => None,
            (Some(parent), Some(device)) if parent.0 == device => Some((parent, device)),
            _ => dev_root()
                .and_then(|(root, device)| {
                    let rest = host.as_os_str().as_bytes().strip_prefix(root)?;
                    match rest.first() {
                        // The root of the mount: its host path is the mount's.
                        None => Some(((device, 0), device)),
                        Some(b'/') => parent.zip(Some(device)),
                        Some(_) => None,
                    }
                })
                .or(parent.zip(device)),
        };
        let (target, stat) = match on {
            Some((parent, device)) => {
                crate::sys::attrs::walked_directory(&host, parent, device, || {
                    link_target(&host, area)
                })
            }
            None => link_target(&host, area),
        };
        let Some(target) = target else {
            if is_last {
                if area == Area::Writable
                    && let Some((out, _)) = last
                {
                    *out = stat;
                }
                return done.finish(host, area);
            }
            known = stat;
            continue;
        };
        let mut target = target;
        // Nor is a symlink off the data filesystem locked.
        if !unlocked && !crate::sys::fscrypt::off_data(&host, area)? {
            let mut buf = [0; 256];
            let link = host_name(&host, &mut buf).ok_or(errno::EINVAL)?;
            let bytes = match target {
                LinkTarget::Owned(bytes) => bytes,
                LinkTarget::Image(bytes) => bytes.to_vec(),
            };
            target = LinkTarget::Owned(crate::sys::fscrypt::link_target(&link, bytes)?);
        }
        links += 1;
        if links > MAX_SYMLINKS {
            return Err(errno::ELOOP);
        }
        done.pop();
        if target.first() == Some(&b'/') {
            done.clear();
        }
        pending.push((target, 0));
    }
    let area = lookup_into(done.host_path(), &mut host);
    done.finish(host, area)
}

#[cfg(test)]
static TEST_VIEW: OnceLock<PathBuf> = OnceLock::new();

/// The process-wide view the unit tests share (it is initialized once):
/// `/data` and the data mirrors as guest-init maps them. The guard keeps
/// tests that mount from running at the same time. Its directory goes
/// when the test process exits.
#[cfg(test)]
pub(crate) fn test_view() -> (std::sync::MutexGuard<'static, ()>, &'static Path) {
    static LOCK: Mutex<()> = Mutex::new(());
    // Only the process that made it: a fork child's exit leaves it.
    extern "C" fn remove_test_view() {
        if let Some(dir) = TEST_VIEW.get()
            && dir.ends_with(format!("vfs-view-{}", std::process::id()))
            && let Err(error) = std::fs::remove_dir_all(dir)
        {
            eprintln!("{}: {error}", dir.display());
        }
    }
    let guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let dir = TEST_VIEW.get_or_init(|| {
        let dir = std::env::temp_dir().join(format!("vfs-view-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        // SAFETY: registering a function of this process for its exit.
        unsafe { libc::atexit(remove_test_view) };
        let (root, data) = (dir.join("root"), dir.join("data"));
        let metadata = dir.join("metadata");
        for d in [
            &root,
            &data,
            &metadata,
            &dir.join("run/data_mirror"),
            &dir.join("run/dev"),
        ] {
            std::fs::create_dir_all(d).unwrap();
        }
        // Named as the verity locator below names its directory.
        let metadata = std::fs::canonicalize(metadata).unwrap();
        let map = dir.join("run/path-map");
        let d = data.display();
        std::fs::write(
            &map,
            format!(
                "rw\t/data\t{d}\n\
                 rw\t/data/user/0\t{d}/data\n\
                 rw\t/data_mirror\t{}\n\
                 rw\t/data_mirror/data_ce/null\t{d}/user\n\
                 rw\t/data_mirror/data_ce/null/0\t{d}/data\n\
                 rw\t/data_mirror/data_de/null\t{d}/user_de\n\
                 rw\t/metadata\t{}\n\
                 rw\t/dev\t{}\n",
                dir.join("run/data_mirror").display(),
                metadata.display(),
                dir.join("run/dev").display()
            ),
        )
        .unwrap();
        let proofs = dir.join("fs-verity");
        std::fs::create_dir(&proofs).unwrap();
        let proofs = std::fs::canonicalize(proofs).unwrap();
        let mut locator = b"AIMVRTROOT01\0".to_vec();
        locator.extend_from_slice(proofs.as_os_str().as_bytes());
        std::fs::write(dir.join("run/fs-verity-root"), locator).unwrap();
        aim_storage::fscrypt::Owner::prepare(&dir.join("run"), &dir).unwrap();
        init(&root, Some(&map)).unwrap();
        dir
    });
    // What an earlier test opened names no file of this one.
    OPENED.lock().unwrap().clear();
    drop(vfs().mounts.write());
    (guard, dir)
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod fuse_route_tests;

#[cfg(test)]
mod external_namespace_entry_tests;
