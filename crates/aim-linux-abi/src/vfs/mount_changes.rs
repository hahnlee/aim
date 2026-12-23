//! Adding, remounting, moving and removing mounts, and handing them to a
//! child.

use super::fuse_mounts::{
    PRIVATE_MOUNTS, PROPAGATION_RULES, Propagation, mount_propagation, publish_fuse_route,
    publish_plain_mount,
};
use super::namespace::{
    NAMESPACE_VIEW, NamespaceView, REPLAYING_NAMESPACE, namespace_error, namespace_event,
    namespace_id, publish_mount_policy, refresh_namespace,
};
use super::*;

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

pub(super) fn install_mount(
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

/// The type of the filesystem that holds the normalized guest path: below
/// a bind mount, its source's when it was bound.
pub fn fstype(guest: &str) -> Option<String> {
    let mounts = VFS.get()?.mounts.read();
    let (mut mount, rest) = holder(&mounts, guest)?;
    let mut rest = rest.to_owned();
    while mount.fstype.as_deref() == Some("bind")
        && let Some(source) = &mount.bind_source
    {
        let path = format!("{}/{rest}", source.trim_end_matches('/'));
        let path = path.trim_end_matches('/');
        let earlier = mounts.iter().filter(|m| m.seq < mount.seq);
        let (next, below) = earlier
            .filter_map(|m| Some((m, below(&m.guest, path)?)))
            .max_by_key(|(m, _)| (m.guest.len(), m.seq))?;
        rest = below.to_owned();
        mount = next;
    }
    mount.fstype.clone()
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
