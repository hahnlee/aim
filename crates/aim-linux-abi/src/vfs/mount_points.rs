//! The mount points a process can see, as procfs lists them.

use super::fuse_mounts::{
    MountOrigin, Propagation, fuse_table_lines, journal_fields, origin_visible, project_mounts,
};
use super::namespace::{NAMESPACE_VIEW, namespace_error};
use super::setup::{PathMap, parse_map};
use super::*;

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

/// Whether the names `a` and `b` are in directories of one mount.
pub fn same_mount(a: &str, b: &str) -> bool {
    let mounts = vfs().mounts.read();
    let of = |name: &str| {
        let directory = name.rsplit_once('/').map_or("", |(directory, _)| directory);
        holder_index(&mounts, if directory.is_empty() { "/" } else { directory })
            .map(|(index, _)| index)
    };
    of(a) == of(b)
}

/// Whether file `fd`, open at `host`, is in the mount that `name` is in.
pub fn opened_in_mount(fd: i32, host: &Path, name: &str) -> bool {
    if crate::sys::fdtab::path_mount(fd).is_some() {
        return guest_path_of_opened(fd, host).is_some_and(|opened| same_mount(&opened, name));
    }
    // A plain descriptor does not say which mount it came through: any that
    // reaches the file will do.
    let mounts = vfs().mounts.read();
    let root = match holder(&mounts, name) {
        Some((mount, _)) => &mount.host,
        None => root(),
    };
    super::host_path::canonical_host(root).is_some_and(|root| host.starts_with(root))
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
