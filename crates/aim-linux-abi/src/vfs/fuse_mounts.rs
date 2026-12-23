//! The shared table of FUSE and bind mounts and the routes through it.

use super::mount_changes::install_mount;
use super::namespace::{
    NAMESPACE_VIEW, REPLAYING_NAMESPACE, namespace_error, namespace_event, refresh_namespace,
};
use super::*;

#[derive(Clone, PartialEq)]
pub struct MountOrigin {
    pub namespace: String,
    pub id: u64,
    pub parent_shared: u64,
    pub shared: u64,
    pub master: u64,
}

#[derive(Clone, PartialEq)]
pub(super) struct Mount {
    /// Normalized absolute guest path, no trailing `/`.
    pub(super) guest: String,
    pub(super) host: PathBuf,
    pub(super) area: Area,
    /// What `/proc/mounts` shows; None for a plain directory of the path
    /// map (procfs names those).
    pub(super) source: Option<String>,
    pub(super) fstype: Option<String>,
    /// A mount this process made (not a path map entry).
    pub(super) own: bool,
    /// Mount order: 0 for the path map, then increasing.
    pub(super) seq: u64,
    pub(super) fuse: Option<FuseRoute>,
    pub(super) shared_fuse: bool,
    pub(super) bind_source: Option<String>,
    pub(super) projected_fuse: bool,
    pub(super) origin: Option<MountOrigin>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Propagation {
    Private,
    Slave,
    Shared,
}

pub(super) static PROPAGATION_RULES: Mutex<Vec<(String, Propagation)>> = Mutex::new(Vec::new());

pub(super) fn mount_propagation(guest: &str) -> Propagation {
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

pub(super) static PRIVATE_MOUNTS: AtomicBool = AtomicBool::new(false);

pub(super) fn fuse_table() -> Option<PathBuf> {
    runtime_dir().map(|runtime| runtime.join("fuse-mounts"))
}

pub(super) struct FuseTableLock(std::fs::File);

impl Drop for FuseTableLock {
    fn drop(&mut self) {
        unsafe {
            libc::flock(std::os::fd::AsRawFd::as_raw_fd(&self.0), libc::LOCK_UN);
        }
    }
}

pub(super) fn fuse_table_lock() -> Result<FuseTableLock, Errno> {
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
pub(super) fn lock_mount_table(fd: i32) -> Result<(), Errno> {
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

pub(super) fn fuse_table_lines() -> Result<Vec<String>, Errno> {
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

pub(super) fn journal_fields(line: &str) -> Result<(Vec<&str>, Option<MountOrigin>), Errno> {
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

pub(super) fn origin_visible(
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
pub(super) fn publish_fuse_route(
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

pub(super) fn publish_plain_mount(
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

pub(super) fn replace_fuse_table(_lock: &FuseTableLock, lines: &[String]) -> Result<(), Errno> {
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
    pub(super) records: std::sync::Arc<Vec<aim_storage::mount_namespace::MountRecord>>,
    pub(super) rules: Vec<(String, Propagation)>,
    private: bool,
    pub(super) mounts: Vec<Mount>,
    /// The generation of the mount table found to hold `mounts`.
    pub(super) generation: Option<u64>,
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

pub(super) fn project_mounts(mounts: &mut Vec<Mount>, propagation: impl Fn(&str) -> Propagation) {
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

pub(super) fn relative_route(mount: &Mount, rest: &str) -> Option<FuseRoute> {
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
