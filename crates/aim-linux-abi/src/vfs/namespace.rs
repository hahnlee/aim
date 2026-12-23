//! Mount namespaces and the events that keep their members current.

use super::fuse_mounts::{PRIVATE_MOUNTS, PROPAGATION_RULES, Propagation};
use super::setup::{PathMap, input_mount, parse_map};
use super::*;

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

pub(super) struct NamespaceView {
    pub(super) owner: aim_storage::mount_namespace::Namespace,
    pub(super) generation: u64,
    pub(super) page: aim_storage::mount_namespace::Generation,
    pub(super) records: std::sync::Arc<Vec<aim_storage::mount_namespace::MountRecord>>,
}

pub(super) static NAMESPACE_VIEW: Mutex<Option<NamespaceView>> = Mutex::new(None);

static NAMESPACE_REFRESH: Mutex<()> = Mutex::new(());

thread_local! {pub(super) static REPLAYING_NAMESPACE:std::cell::Cell<bool>=const{std::cell::Cell::new(false)};}

/// A new mount namespace's id: the process, the time, and a count of this
/// process's own, so two clones made within the clock's resolution (a
/// microsecond) differ, as do those of a later process with the same pid
/// (#2117).
pub(super) fn namespace_id(kind: &str) -> Result<String, Errno> {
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

pub(super) fn namespace_error(error: std::io::Error) -> Errno {
    errno::from_darwin(error.raw_os_error().unwrap_or(libc::EIO))
}

pub(super) fn namespace_event(event: &str) -> Result<(), Errno> {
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

pub(super) fn publish_mount_policy(guest: &str) -> Result<(), Errno> {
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

pub(super) fn refresh_namespace() -> Result<(), Errno> {
    refresh_namespace_after(None)
}

pub(super) fn refresh_namespace_after(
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
