//! Building the process's view of the image at start and after a fork.

use super::fuse_mounts::{PROPAGATION_RULES, Propagation};
use super::namespace::{NAMESPACE_VIEW, NamespaceView, refresh_namespace};
use super::*;

/// The window's input devices at /dev/input (`--display`): this process's,
/// whatever namespace state it applies.
pub(super) fn input_mount() -> Option<Mount> {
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

pub(super) struct PathMap {
    pub(super) root: Option<PathBuf>,
    pub(super) mounts: Vec<Mount>,
    pub(super) rules: Vec<(String, Propagation)>,
}

// Preserve equal-length mount order, including a process-local input mount.
pub(super) fn parse_map(text: &str, input: Option<Mount>) -> Result<PathMap, String> {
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

/// Remove the runtime directories of runs that have ended: their maker,
/// named pid-seconds-microseconds, is gone, and with it, as the init of the
/// run's pid namespace, every other process of the run.
fn sweep_standalone_runtimes() {
    let Ok(entries) = std::fs::read_dir(std::env::temp_dir()) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some(maker) = name.strip_prefix(STANDALONE_PREFIX) else {
            continue;
        };
        let fields = maker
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
            let _ = std::fs::remove_dir_all(entry.path());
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
        cwd: Mutex::new(Cwd {
            guest: "/".into(),
            host: false,
        }),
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
pub(super) fn read_only_stat(root: &Path) -> Option<libc::stat> {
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

pub(super) fn vfs() -> &'static Vfs {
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
