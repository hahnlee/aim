//! The guest filesystem view: the read-only derived image plus the
//! writable areas init and the services write to.
//!
//! The mapping table is the contract with the syscall layer
//! (`docs/guest-init-contract.md`, "Path map"): `linux-run --path-map FILE`
//! must resolve guest paths through the same table, so what init creates at
//! `/dev/socket/logd` is what `logd` finds there.
//!
//! | Guest | Host | Kind | Lifetime |
//! | --- | --- | --- | --- |
//! | `/dev` | `<runtime>/dev` | writable | per boot (tmpfs on a device) |
//! | `/mnt`, `/tmp`, `/storage`, `/config`, `/data_mirror`, `/linkerconfig` | `<runtime>/<name>` | writable | per boot |
//! | `/apex/apex-info-list.xml` | `<runtime>/apex/apex-info-list.xml` | writable | per boot |
//! | `/bootstrap-apex` | `<runtime>/bootstrap-apex` | writable | per boot: apexd's bootstrap APEXes |
//! | `/data`, `/metadata`, `/cache` | `<data>/<name>` | writable | persistent |
//! | `/data/user/0` | `<data>/data/data` | writable | persistent (vold's bind of `/data/data`) |
//! | `/proc`, `/sys` | `<runtime>/kernfs/{proc,sys}` | kernfs | per boot: values init wrote |
//! | `/sys/fs/cgroup` | `<runtime>/cgroup` | cgroup2 | per boot: unified cgroup core |
//! | `/dev/blkio`, `/dev/cpuctl`, `/dev/cpuset` | `<runtime>/cgroup-v1/<controller>` | `cgroup:<controller>` | per boot, from `SetupCgroups`: cgroup v1 hierarchies |
//! | `/sys/fs/bpf` | `<runtime>/bpf` | bpf | per boot: pinned eBPF objects |
//! | everything else | `<image>/...` | read-only image | |
//!
//! Host device nodes (`/dev/null`, `/dev/zero`, `/dev/random`,
//! `/dev/urandom`, `/dev/hw_random`, `/dev/tty`) keep the syscall layer's passthrough and take
//! precedence over the `/dev` entry.

use std::fs;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

/// Guest device nodes the syscall layer serves with a host one.
pub const HOST_DEVICES: &[&str] = &[
    "/dev/null",
    "/dev/zero",
    "/dev/random",
    "/dev/urandom",
    "/dev/hw_random",
    "/dev/tty",
];

/// The host node behind guest device `guest`. The hardware random number
/// generator is macOS's own generator, which its hardware sources seed.
fn host_device(guest: &str) -> Option<&'static str> {
    let device = *HOST_DEVICES.iter().find(|device| **device == guest)?;
    Some(match device {
        "/dev/hw_random" => "/dev/random",
        device => device,
    })
}

/// Marks a runtime directory this crate created, so a new boot may wipe it.
const RUNTIME_MARKER: &str = ".aim-guest-init-runtime";

const MAX_SYMLINKS: usize = 40;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MapKind {
    ReadOnly,
    /// Reads and writes go to the host directory or file.
    Writable,
    /// `/proc` and `/sys`: the syscall layer synthesizes them; this tree
    /// only holds the values init wrote, for the layer to report.
    Kernfs,
    /// The unified cgroup hierarchy, served by linux-abi's cgroup core. zygote cannot start a process without making
    /// its group (`createProcessGroup`).
    Cgroup2,
    /// bpffs: where the syscall layer's eBPF maps and programs are pinned
    /// (hard links to their object files).
    Bpf,
    /// A cgroup v1 hierarchy of one controller (`aim_storage::cgroup_v1`):
    /// its groups and control files, written as the kernel's.
    Cgroup(aim_storage::cgroup_v1::Controller),
}

impl MapKind {
    pub fn keyword(self) -> String {
        match self {
            MapKind::ReadOnly => "ro".into(),
            MapKind::Writable => "rw".into(),
            MapKind::Kernfs => "kernfs".into(),
            MapKind::Cgroup2 => "cgroup2".into(),
            MapKind::Bpf => "bpf".into(),
            MapKind::Cgroup(c) => c.map_kind(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MapEntry {
    /// Normalized absolute guest path (no trailing `/`).
    pub guest: String,
    pub host: PathBuf,
    pub kind: MapKind,
}

/// Where a resolved guest path lives.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Area {
    Writable {
        prefix: String,
    },
    Kernfs {
        prefix: String,
    },
    /// A host device node passed through by the syscall layer.
    HostDevice,
    ReadOnlyImage,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Resolved {
    /// The guest path after symlink resolution.
    pub guest: String,
    pub host: PathBuf,
    pub area: Area,
}

/// Guest path → host path table (longest prefix wins) over the image root.
#[derive(Clone, Debug)]
pub struct PathMap {
    image: PathBuf,
    entries: Vec<MapEntry>,
    bind_sources: std::collections::BTreeMap<String, String>,
    propagation: std::collections::BTreeMap<String, String>,
}

impl PathMap {
    pub fn new(image: impl Into<PathBuf>, mut entries: Vec<MapEntry>) -> Self {
        entries.sort_by(|a, b| {
            b.guest
                .len()
                .cmp(&a.guest.len())
                .then(a.guest.cmp(&b.guest))
        });
        Self {
            image: image.into(),
            entries,
            bind_sources: Default::default(),
            propagation: Default::default(),
        }
    }

    pub fn bind_source_of(&self, target: &str) -> Option<&str> {
        self.bind_sources.get(target).map(String::as_str)
    }
    pub fn bind_source(&mut self, target: &str, source: &str) {
        self.bind_sources.insert(target.into(), source.into());
    }
    pub fn propagation(&mut self, target: &str, kind: &str, recursive: bool) {
        if recursive {
            let prefix = format!("{}/", target.trim_end_matches('/'));
            self.propagation
                .retain(|root, _| root != target && !(target == "/" || root.starts_with(&prefix)));
        }
        self.propagation.insert(target.into(), kind.into());
    }
    pub fn image(&self) -> &Path {
        &self.image
    }

    /// Add `entry`, replacing one at the same guest path.
    pub fn add(&mut self, entry: MapEntry) {
        self.bind_sources.remove(&entry.guest);
        self.entries.retain(|e| e.guest != entry.guest);
        let mut entries = std::mem::take(&mut self.entries);
        entries.push(entry);
        let bind_sources = std::mem::take(&mut self.bind_sources);
        let propagation = std::mem::take(&mut self.propagation);
        *self = Self::new(std::mem::take(&mut self.image), entries);
        self.bind_sources = bind_sources;
        self.propagation = propagation;
    }

    pub fn retain_entries(&mut self, mut keep: impl FnMut(&MapEntry) -> bool) {
        self.entries.retain(|entry| keep(entry));
        self.bind_sources
            .retain(|target, _| self.entries.iter().any(|entry| entry.guest == *target));
    }

    pub fn entries(&self) -> &[MapEntry] {
        &self.entries
    }

    /// Host path and area of a normalized guest path, without following
    /// symlinks.
    pub fn lookup(&self, guest: &str) -> (PathBuf, Area) {
        if let Some(device) = host_device(guest) {
            return (PathBuf::from(device), Area::HostDevice);
        }
        for entry in &self.entries {
            let rest = if guest == entry.guest {
                Some("")
            } else {
                guest
                    .strip_prefix(entry.guest.as_str())
                    .and_then(|r| r.strip_prefix('/'))
            };
            if let Some(rest) = rest {
                let host = if rest.is_empty() {
                    entry.host.clone()
                } else {
                    entry.host.join(rest)
                };
                let area = match entry.kind {
                    MapKind::Writable | MapKind::Cgroup2 | MapKind::Bpf | MapKind::Cgroup(_) => {
                        Area::Writable {
                            prefix: entry.guest.clone(),
                        }
                    }
                    MapKind::ReadOnly => Area::ReadOnlyImage,
                    MapKind::Kernfs => Area::Kernfs {
                        prefix: entry.guest.clone(),
                    },
                };
                return (host, area);
            }
        }
        (
            self.image.join(guest.trim_start_matches('/')),
            Area::ReadOnlyImage,
        )
    }

    /// Resolves a guest path component by component, interpreting symlinks
    /// relative to the guest root (as `linux-run`'s vfs does), through the
    /// map. `/proc/self/...` links are not followed.
    pub fn resolve(&self, guest: &str, follow_last: bool) -> Result<Resolved, String> {
        if !guest.starts_with('/') {
            return Err(format!("{guest}: not an absolute guest path"));
        }
        let mut pending: Vec<String> = guest
            .split('/')
            .filter(|c| !c.is_empty())
            .rev()
            .map(str::to_string)
            .collect();
        let mut done: Vec<String> = Vec::new();
        let mut links = 0;
        while let Some(component) = pending.pop() {
            match component.as_str() {
                "." => continue,
                ".." => {
                    done.pop();
                    continue;
                }
                _ => {}
            }
            done.push(component);
            if pending.is_empty() && !follow_last {
                break;
            }
            let current = join_guest(&done);
            if current.starts_with("/proc/") || current == "/proc" {
                continue;
            }
            let (host, _) = self.lookup(&current);
            let Ok(target) = fs::read_link(&host) else {
                continue;
            };
            links += 1;
            if links > MAX_SYMLINKS {
                return Err(format!("{guest}: too many levels of symbolic links"));
            }
            done.pop();
            let target = String::from_utf8_lossy(target.as_os_str().as_bytes()).into_owned();
            if target.starts_with('/') {
                done.clear();
            }
            for part in target.split('/').rev() {
                if !part.is_empty() {
                    pending.push(part.to_string());
                }
            }
        }
        let guest = join_guest(&done);
        let (host, area) = self.lookup(&guest);
        Ok(Resolved { guest, host, area })
    }

    /// The host file of guest path `guest` (symlinks followed) if a
    /// process that neither owns it nor is in its group may read it: each
    /// directory on the way searchable by others and the file readable by
    /// them, by its guest mode (`guest_inode`, else the host's). The
    /// read-only image is readable throughout.
    pub fn readable_by_others(&self, guest: &str) -> Option<PathBuf> {
        let resolved = self.resolve(guest, true).ok()?;
        let parts: Vec<&str> = resolved
            .guest
            .split('/')
            .filter(|c| !c.is_empty())
            .collect();
        let mut at = String::new();
        for (i, part) in parts.iter().enumerate() {
            at.push('/');
            at.push_str(part);
            // Others' read for the file, search for a directory.
            let need = if i + 1 == parts.len() { 0o004 } else { 0o001 };
            match self.lookup(&at) {
                (_, Area::ReadOnlyImage) => {}
                (host, Area::Writable { .. }) => {
                    let recorded = crate::guest_inode::read(&host).ok().flatten();
                    let mode = match recorded.and_then(|a| a.mode) {
                        Some(m) => m,
                        None => fs::metadata(&host).ok()?.permissions().mode(),
                    };
                    if mode & need == 0 {
                        return None;
                    }
                }
                _ => return None,
            }
        }
        Some(resolved.host)
    }

    /// The table in the `--path-map` file format (see the contract).
    pub fn to_file_text(&self) -> String {
        let mut out = String::from("# aim-guest-init path map v1\n");
        out.push_str(&format!("root\t/\t{}\n", self.image.display()));
        for entry in &self.entries {
            out.push_str(&format!(
                "{}\t{}\t{}\n",
                entry.kind.keyword(),
                entry.guest,
                entry.host.display()
            ));
            if let Some(source) = self.bind_sources.get(&entry.guest) {
                out.push_str(&format!("bind-source\t{}\t{}\n", entry.guest, source));
            }
        }
        for (target, kind) in &self.propagation {
            out.push_str(&format!("propagation\t{target}\t{kind}\n"));
        }
        out
    }

    /// Parses the `--path-map` format back (for the contract's round trip).
    pub fn parse_file_text(text: &str) -> Result<Self, String> {
        let mut image = None;
        let mut entries = Vec::new();
        let mut binds = std::collections::BTreeMap::new();
        let mut propagation = std::collections::BTreeMap::new();
        for (number, line) in text.lines().enumerate() {
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let fields: Vec<&str> = line.split('\t').collect();
            if let ["bind-source", guest, source] = fields.as_slice() {
                binds.insert((*guest).into(), (*source).into());
                continue;
            }
            if let ["propagation", guest, kind] = fields.as_slice() {
                if !matches!(*kind, "shared" | "slave" | "private") {
                    return Err("invalid mount propagation".into());
                }
                propagation.insert((*guest).into(), (*kind).into());
                continue;
            }
            let [kind, guest, host] = fields[..] else {
                return Err(format!(
                    "line {}: expected 3 tab-separated fields",
                    number + 1
                ));
            };
            match kind {
                "root" => image = Some(PathBuf::from(host)),
                "ro" | "rw" | "kernfs" | "cgroup2" | "bpf" => entries.push(MapEntry {
                    guest: guest.to_string(),
                    host: PathBuf::from(host),
                    kind: match kind {
                        "ro" => MapKind::ReadOnly,
                        "rw" => MapKind::Writable,
                        "kernfs" => MapKind::Kernfs,
                        "cgroup2" => MapKind::Cgroup2,
                        _ => MapKind::Bpf,
                    },
                }),
                other => match aim_storage::cgroup_v1::Controller::from_map_kind(other) {
                    Some(c) => entries.push(MapEntry {
                        guest: guest.to_string(),
                        host: PathBuf::from(host),
                        kind: MapKind::Cgroup(c),
                    }),
                    None => return Err(format!("line {}: unknown kind '{other}'", number + 1)),
                },
            }
        }
        let image = image.ok_or("missing root line")?;
        let mut map = Self::new(image, entries);
        map.bind_sources = binds;
        map.propagation = propagation;
        Ok(map)
    }
}

fn join_guest(components: &[String]) -> String {
    if components.is_empty() {
        return "/".to_string();
    }
    let mut out = String::new();
    for component in components {
        out.push('/');
        out.push_str(component);
    }
    out
}

/// Host directories of one boot.
#[derive(Clone, Debug)]
pub struct Layout {
    /// The derived image root (read-only).
    pub image: PathBuf,
    /// Persistent writable root (`/data`, `/metadata`, `/cache`).
    pub data: PathBuf,
    /// Per-boot runtime directory (`/dev`, sockets, identities, logs).
    pub runtime: PathBuf,
}

/// Per-boot guest directories backed by `<runtime>/<name>`.
const RUNTIME_DIRS: &[&str] = &[
    "dev",
    "mnt",
    "tmp",
    "storage",
    "config",
    "data_mirror",
    "linkerconfig",
    "bootstrap-apex",
];
/// Persistent guest directories backed by `<data>/<name>`.
const DATA_DIRS: &[&str] = &["data", "metadata", "cache"];

impl Layout {
    /// `runtime` defaults to `<data>.run`, beside the data directory
    /// (`aim_storage::data::runtime_of`).
    pub fn new(image: PathBuf, data: PathBuf, runtime: Option<PathBuf>) -> Self {
        let runtime = runtime.unwrap_or_else(|| aim_storage::data::runtime_of(&data));
        Self {
            image,
            data,
            runtime,
        }
    }

    pub fn dev_dir(&self) -> PathBuf {
        self.runtime.join("dev")
    }
    /// Host directory the guest sees as `/dev/__properties__`.
    pub fn properties_dir(&self) -> PathBuf {
        self.dev_dir().join("__properties__")
    }
    /// Host directory the guest sees as `/dev/socket`.
    pub fn socket_dir(&self) -> PathBuf {
        self.dev_dir().join("socket")
    }
    pub fn kernfs_dir(&self) -> PathBuf {
        self.runtime.join("kernfs")
    }
    /// Host directory the guest sees as the cgroup v2 hierarchy.
    pub fn cgroup_dir(&self) -> PathBuf {
        self.runtime.join("cgroup")
    }
    /// Host directory of the cgroup v1 hierarchy of `controller`.
    pub fn cgroup_v1_dir(&self, controller: aim_storage::cgroup_v1::Controller) -> PathBuf {
        self.runtime.join("cgroup-v1").join(controller.name())
    }
    /// Host directory the guest sees as bpffs.
    pub fn bpf_dir(&self) -> PathBuf {
        self.runtime.join("bpf")
    }
    /// The layer's network state and its test hook (`kernel_dir("net")`).
    pub fn net_dir(&self) -> PathBuf {
        self.runtime.join("net")
    }
    pub fn identity_dir(&self) -> PathBuf {
        self.runtime.join("identity")
    }
    pub fn logs_dir(&self) -> PathBuf {
        self.runtime.join("logs")
    }
    pub fn path_map_file(&self) -> PathBuf {
        self.runtime.join("path-map")
    }
    pub fn sockets_file(&self) -> PathBuf {
        self.runtime.join("sockets")
    }
    /// init's global environment, one `NAME=value` per line: what shells
    /// (adbd's, here `aimctl shell`) inherit.
    pub fn environ_file(&self) -> PathBuf {
        self.runtime.join("environ")
    }
    /// The `linux-run` options of the host devices a service gets, one
    /// argument per line: what shells get too.
    pub fn devices_file(&self) -> PathBuf {
        self.runtime.join("devices")
    }
    pub fn apex_info_list(&self) -> PathBuf {
        self.runtime.join("apex").join("apex-info-list.xml")
    }
    /// Host directory the guest sees as `/bootstrap-apex`.
    pub fn bootstrap_apex_dir(&self) -> PathBuf {
        self.runtime.join("bootstrap-apex")
    }

    pub fn path_map(&self) -> PathMap {
        let mut entries = Vec::new();
        for name in RUNTIME_DIRS {
            entries.push(MapEntry {
                guest: format!("/{name}"),
                host: self.runtime.join(name),
                kind: MapKind::Writable,
            });
        }
        entries.push(MapEntry {
            guest: "/apex/apex-info-list.xml".to_string(),
            host: self.apex_info_list(),
            kind: MapKind::Writable,
        });
        for name in DATA_DIRS {
            entries.push(MapEntry {
                guest: format!("/{name}"),
                host: self.data.join(name),
                kind: MapKind::Writable,
            });
        }
        // vold binds /data/data onto /data/user/0 (prepare_special_dirs), a
        // mount /data's shared propagation shows every process, and init's
        // data mirror of /data/user; the syscall layer's mounts are per
        // process, so it is an entry here.
        entries.push(MapEntry {
            guest: "/data/user/0".to_string(),
            host: self.data.join("data/data"),
            kind: MapKind::Writable,
        });
        for name in ["proc", "sys"] {
            entries.push(MapEntry {
                guest: format!("/{name}"),
                host: self.kernfs_dir().join(name),
                kind: MapKind::Kernfs,
            });
        }
        entries.push(MapEntry {
            guest: "/sys/fs/cgroup".to_string(),
            host: self.cgroup_dir(),
            kind: MapKind::Cgroup2,
        });
        entries.push(MapEntry {
            guest: "/sys/fs/bpf".to_string(),
            host: self.bpf_dir(),
            kind: MapKind::Bpf,
        });
        PathMap::new(self.image.clone(), entries)
    }

    /// Moves the runtime directory a previous boot created aside, next to
    /// it, and removes it on another thread, as a new boot gets an empty
    /// tmpfs without waiting for the old one's pages. [`Layout::prepare`]
    /// then finds no runtime directory to wipe.
    pub fn sweep_runtime(&self) -> io::Result<Sweep> {
        if !self.runtime.join(RUNTIME_MARKER).exists() {
            return Ok(Sweep(None));
        }
        let name = self
            .runtime
            .file_name()
            .unwrap_or_default()
            .to_string_lossy();
        // A SIGKILLed boot's watcher is still killing its processes, which
        // would otherwise run beside this boot's.
        aim_storage::process_namespace::wait_for_watcher(&self.identity_dir().join("by-pid"))?;
        aim_storage::kernfs::retire(&self.runtime)?;
        let swept = self.runtime.with_file_name(format!(".{name}.swept"));
        fs::create_dir_all(&swept)?;
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        fs::rename(&self.runtime, swept.join(stamp.to_string()))?;
        // Also what an interrupted sweep left.
        remove_in_background(swept)
    }

    /// Creates the runtime and the persistent directories.
    pub fn prepare(&self) -> io::Result<()> {
        self.prepare_runtime()?;
        self.prepare_data().map(drop)
    }

    /// Creates the runtime directories. The runtime directory is wiped
    /// first when a previous boot created it; a non-empty foreign
    /// directory is refused.
    pub fn prepare_runtime(&self) -> io::Result<()> {
        if self.runtime.exists() {
            let ours = self.runtime.join(RUNTIME_MARKER).exists();
            let empty = fs::read_dir(&self.runtime)?.next().is_none();
            if !ours && !empty {
                return Err(io::Error::other(format!(
                    "{}: exists and was not created by guest-init; refusing to wipe it",
                    self.runtime.display()
                )));
            }
            if ours {
                remove_runtime(&self.runtime)?;
            }
        }
        fs::create_dir_all(&self.runtime)?;
        fs::write(self.runtime.join(RUNTIME_MARKER), b"")?;
        for name in RUNTIME_DIRS {
            fs::create_dir_all(self.runtime.join(name))?;
        }
        for dir in [
            self.properties_dir(),
            self.socket_dir(),
            // The PTY owner maps numeric slaves to actual host terminals;
            // their guest namespace directory must exist for DAC traversal.
            self.dev_dir().join("pts"),
            // The DMA-BUF heaps' directory, as devtmpfs makes it; the
            // syscall layer serves its `system` node.
            self.dev_dir().join("dma_heap"),
            self.kernfs_dir().join("proc"),
            self.kernfs_dir().join("sys"),
            self.cgroup_dir(),
            self.bpf_dir(),
            self.identity_dir().join("by-pid"),
            self.logs_dir(),
            self.runtime.join("apex"),
        ] {
            fs::create_dir_all(dir)?;
        }
        // Init owns the namespace for the lifetime of this boot.
        aim_storage::kernfs::InodeState::open(&self.identity_dir().join("by-pid"))?;
        // The kernel log: the syscall layer keeps its ring in /dev/kmsg,
        // and knows /proc/kmsg by this file (`sys/kmsg.rs`).
        fs::write(self.dev_dir().join("kmsg"), b"")?;
        let proc_kmsg = self.kernfs_dir().join("proc/kmsg");
        aim_storage::kernfs::create(&proc_kmsg, 0o400, [])?;
        Ok(())
    }

    /// Creates the persistent directories, once the data directory is
    /// mounted. Removes, in the background, the runtime directory earlier
    /// layouts kept in it (`<data>/run`).
    pub fn prepare_data(&self) -> io::Result<(Sweep, aim_storage::fscrypt::Owner)> {
        for name in DATA_DIRS {
            fs::create_dir_all(self.data.join(name))?;
        }
        // Kernel inode proofs live on the persistent volume outside mapped /data.
        let verity = self.data.join("fs-verity");
        fs::create_dir_all(&verity)?;
        if fs::symlink_metadata(&verity)?.file_type().is_symlink() {
            return Err(io::Error::from_raw_os_error(libc::ELOOP));
        }
        let verity = fs::canonicalize(verity)?;
        use std::os::unix::ffi::OsStrExt;
        let mut locator = b"AIMVRTROOT01\0".to_vec();
        locator.extend_from_slice(verity.as_os_str().as_bytes());
        fs::write(self.runtime.join("fs-verity-root"), locator)?;
        // The data filesystem's fscrypt keyring and policy roots (ADR 0016).
        let owner = aim_storage::fscrypt::Owner::prepare(&self.runtime, &self.data)?;
        // The mount point of /data/user/0, a symlink to /data/data in
        // earlier layouts (#221).
        let user0 = self.data.join("data/user/0");
        if fs::symlink_metadata(&user0).is_ok_and(|m| m.file_type().is_symlink()) {
            fs::remove_file(&user0)?;
        }
        fs::create_dir_all(&user0)?;
        let old = self.data.join("run");
        if old != self.runtime && old.join(RUNTIME_MARKER).exists() {
            return Ok((remove_in_background(old)?, owner));
        }
        Ok((Sweep(None), owner))
    }
}

fn remove_in_background(dir: PathBuf) -> io::Result<Sweep> {
    let thread = std::thread::Builder::new()
        .name("runtime-sweep".into())
        .spawn(move || {
            // Cleanup shares the host volume with DATA attachment and boot I/O.
            let error = unsafe {
                libc::pthread_set_qos_class_self_np(libc::qos_class_t::QOS_CLASS_UTILITY, 0)
            };
            if error != 0 {
                eprintln!(
                    "guest-init: sweep QoS: {}",
                    io::Error::from_raw_os_error(error)
                );
            }
            if let Err(error) = remove_runtime(&dir) {
                eprintln!("guest-init: sweeping {}: {error}", dir.display());
            }
        })?;
    Ok(Sweep(Some(thread)))
}

/// A previous boot's runtime directory being removed; dropping it waits
/// for the removal.
pub struct Sweep(Option<std::thread::JoinHandle<()>>);

impl Drop for Sweep {
    fn drop(&mut self) {
        if let Some(thread) = self.0.take() {
            let _ = thread.join();
        }
    }
}

// Darwin checks the parent directory on unlink. A file can have another
// name outside the retired tree, so never change its permissions.
fn remove_runtime(path: &Path) -> io::Result<()> {
    aim_storage::kernfs::retire(path)?;
    match fs::remove_dir_all(path) {
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
            allow_directory_removal(path)?;
            fs::remove_dir_all(path)
        }
        result => result,
    }
}

fn allow_directory_removal(path: &Path) -> io::Result<()> {
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.is_dir() {
        return Ok(());
    }
    let mode = metadata.permissions().mode();
    if mode & 0o700 != 0o700 {
        fs::set_permissions(path, fs::Permissions::from_mode(mode | 0o700))?;
    }
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            allow_directory_removal(&entry.path())?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn map() -> PathMap {
        Layout::new("/img".into(), "/w".into(), Some("/r".into())).path_map()
    }

    #[test]
    fn verity_locator_is_persistent_private_and_rejects_foreign_symlink() {
        use std::os::unix::{ffi::OsStrExt, fs::symlink};
        let dir = std::env::temp_dir().join(format!("aim-verity-layout-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let layout = Layout::new(
            dir.join("image"),
            dir.join("data"),
            Some(dir.join("custom-runtime")),
        );
        layout.prepare().unwrap();
        let store = fs::canonicalize(layout.data.join("fs-verity")).unwrap();
        fs::write(store.join("retained-proof"), b"proof").unwrap();
        let locator = fs::read(layout.runtime.join("fs-verity-root")).unwrap();
        assert_eq!(&locator[..13], b"AIMVRTROOT01\0");
        assert_eq!(&locator[13..], store.as_os_str().as_bytes());
        assert_ne!(layout.path_map().lookup("/data/fs-verity").0, store);
        layout.prepare().unwrap();
        assert_eq!(fs::read(store.join("retained-proof")).unwrap(), b"proof");
        assert_eq!(
            fs::read(layout.runtime.join("fs-verity-root")).unwrap(),
            locator
        );
        fs::remove_dir_all(&store).unwrap();
        let foreign = dir.join("foreign");
        fs::create_dir(&foreign).unwrap();
        symlink(&foreign, layout.data.join("fs-verity")).unwrap();
        assert_eq!(
            layout.prepare_data().err().unwrap().raw_os_error(),
            Some(libc::ELOOP)
        );
        assert!(fs::read_dir(foreign).unwrap().next().is_none());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn runtime_cleanup_preserves_linked_files_and_handles_restricted_directories() {
        let dir = std::env::temp_dir().join(format!("aim-runtime-cleanup-{}", std::process::id()));
        let runtime = dir.join("runtime");
        let nested = runtime.join("restricted");
        fs::create_dir_all(&nested).unwrap();
        let original = dir.join("original");
        fs::write(&original, b"keep").unwrap();
        fs::set_permissions(&original, fs::Permissions::from_mode(0o400)).unwrap();
        fs::hard_link(&original, nested.join("alias")).unwrap();
        std::os::unix::fs::symlink(&dir, nested.join("outside")).unwrap();
        fs::set_permissions(&nested, fs::Permissions::from_mode(0o000)).unwrap();
        remove_runtime(&runtime).unwrap();
        assert!(!runtime.exists());
        assert_eq!(fs::read(&original).unwrap(), b"keep");
        assert_eq!(
            fs::metadata(&original).unwrap().permissions().mode() & 0o777,
            0o400
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn prepared_runtime_contains_the_actual_pty_namespace_directory() {
        let dir = std::env::temp_dir().join(format!("aim-runtime-pts-{}", std::process::id()));
        let layout = Layout::new(
            dir.join("image"),
            dir.join("data"),
            Some(dir.join("runtime")),
        );
        layout.prepare_runtime().unwrap();
        let pts = layout.dev_dir().join("pts");
        assert!(fs::metadata(&pts).unwrap().is_dir());
        assert!(!layout.runtime.join("scratch").exists());
        assert_eq!(layout.path_map().lookup("/dev/pts/3").0, pts.join("3"));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn longest_prefix_wins() {
        let map = map();
        assert_eq!(
            map.lookup("/apex/apex-info-list.xml").0,
            PathBuf::from("/r/apex/apex-info-list.xml")
        );
        assert_eq!(
            map.lookup("/apex/com.android.art/lib64").0,
            PathBuf::from("/img/apex/com.android.art/lib64")
        );
        assert_eq!(
            map.lookup("/dev/socket/logd"),
            (
                PathBuf::from("/r/dev/socket/logd"),
                Area::Writable {
                    prefix: "/dev".into()
                }
            )
        );
        assert_eq!(map.lookup("/dev/null").1, Area::HostDevice);
        assert_eq!(map.lookup("/device").1, Area::ReadOnlyImage);
        assert_eq!(map.lookup("/data").0, PathBuf::from("/w/data"));
        assert!(matches!(
            map.lookup("/proc/sys/vm/x").1,
            Area::Kernfs { .. }
        ));
    }

    #[test]
    fn others_read_by_guest_modes() {
        use crate::guest_inode::{GuestInode, record};
        let dir = std::env::temp_dir().join(format!("aim-paths-others-{}", std::process::id()));
        let tmp = dir.join("data/local/tmp");
        fs::create_dir_all(&tmp).unwrap();
        fs::write(tmp.join("x.png"), b"png").unwrap();
        let mode = |p: &Path, m: u32| {
            record(
                p,
                GuestInode {
                    mode: Some(m),
                    ..Default::default()
                },
            )
            .unwrap()
        };
        mode(&dir.join("data"), 0o771);
        mode(&dir.join("data/local"), 0o751);
        mode(&tmp, 0o771);
        mode(&tmp.join("x.png"), 0o644);
        let map = Layout::new("/img".into(), dir.clone(), Some("/r".into())).path_map();
        let x = "/data/local/tmp/x.png";
        assert_eq!(map.readable_by_others(x), Some(tmp.join("x.png")));
        mode(&tmp.join("x.png"), 0o640);
        assert_eq!(map.readable_by_others(x), None);
        mode(&tmp.join("x.png"), 0o644);
        mode(&dir.join("data/local"), 0o750);
        assert_eq!(map.readable_by_others(x), None);
        assert_eq!(
            map.readable_by_others("/system/framework/framework-res.apk"),
            Some(PathBuf::from("/img/system/framework/framework-res.apk"))
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn file_format_round_trips() {
        let map = map();
        let parsed = PathMap::parse_file_text(&map.to_file_text()).unwrap();
        assert_eq!(parsed.entries(), map.entries());
        assert_eq!(parsed.image(), map.image());
    }
}
