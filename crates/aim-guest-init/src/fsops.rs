//! Filesystem builtins (`mkdir`, `chmod`, `chown`, `write`, `copy`,
//! `symlink`, `rm`, `rmdir`, `mount`, `wait`) against the guest view of
//! [`crate::paths`].
//!
//! - Writable areas: the change is made on the host.
//! - `/proc` and `/sys`: the value is recorded in the kernfs tree for the
//!   syscall layer's emulation; nothing on the host kernel changes.
//! - The read-only image: nothing is written; init's error is returned
//!   where the path is missing (`EROFS` / `ENOENT`), a no-op where it
//!   already has the requested shape.
//! - Ownership and modes: the host cannot `chown` to Android ids, so they
//!   are recorded for the syscall layer's `stat` on the host inode of a
//!   writable area ([`crate::guest_inode`]), and for the read-only image and
//!   paths with no host inode in the fs-attrs table.
//! - cgroup v1 hierarchies (`SetupCgroups`): a new group gets its control
//!   files and a write to one is the kernel's (`aim_storage::cgroup_v1`);
//!   no other file can be made there.

use std::fs;
use std::io::Write as _;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use aim_storage::cgroup_v1::{self, Controller};

use crate::paths::{Area, MapEntry, MapKind, PathMap, Resolved};

/// What one command did (or, in a dry run, would do).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Effect {
    /// A process was started.
    Launch { service: String, pid: u32 },
    /// A change made in a writable area, or a state change init owns.
    Applied(String),
    /// A value recorded for the syscall layer (kernfs, fs-attrs, identity
    /// inputs, environment).
    Recorded(String),
    /// Deliberately not performed; the text says why.
    NoOp(String),
    /// Handled by the action engine itself (`trigger`, `setprop`,
    /// `wait_for_prop`, init's queued builtins).
    Engine(String),
    /// Not performed because of `--only`.
    Skipped(String),
}

impl Effect {
    pub fn kind(&self) -> &'static str {
        match self {
            Effect::Launch { .. } => "launch",
            Effect::Applied(_) => "applied",
            Effect::Recorded(_) => "recorded",
            Effect::NoOp(_) => "no-op",
            Effect::Engine(_) => "engine",
            Effect::Skipped(_) => "skipped",
        }
    }

    pub fn text(&self) -> String {
        match self {
            Effect::Launch { service, pid } => format!("started '{service}' (pid {pid})"),
            Effect::Applied(t)
            | Effect::Recorded(t)
            | Effect::NoOp(t)
            | Effect::Engine(t)
            | Effect::Skipped(t) => t.clone(),
        }
    }
}

/// A recorded owner and mode; in the fs-attrs table, the line
/// `<guest path>\t<uid|->\t<gid|->\t<octal mode|->`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AttrRecord {
    pub guest: String,
    pub uid: Option<u32>,
    pub gid: Option<u32>,
    pub mode: Option<u32>,
}

impl AttrRecord {
    pub fn line(&self) -> String {
        let field = |v: Option<u32>| v.map_or("-".to_string(), |v| v.to_string());
        format!(
            "{}\t{}\t{}\t{}\n",
            self.guest,
            field(self.uid),
            field(self.gid),
            self.mode.map_or("-".to_string(), |m| format!("{m:o}"))
        )
    }
}

/// `strtoul(s, 0, 8)` as the builtins parse modes.
pub fn parse_mode(text: &str) -> Result<u32, String> {
    u32::from_str_radix(text, 8).map_err(|_| format!("invalid mode '{text}'"))
}

/// The host mode for a guest `mode`. Every guest uid is the same host user,
/// and the guest mode is the recorded one, so the owner keeps rw(x) on
/// the host: `mkdir /data/user 0511 system system` must not stop root
/// creating `/data/user/0` in it. The layer's `fchmodat` does the same.
fn host_permissions(mode: u32, host: &Path) -> fs::Permissions {
    let owner = if host.is_dir() { 0o700 } else { 0o600 };
    fs::Permissions::from_mode(mode | owner)
}

/// A new inode of a writable area takes its directory's fscrypt policy,
/// as the kernel gives it one (`fscrypt_prepare_new_inode`).
fn inherit(host: &Path) -> std::io::Result<()> {
    match host.parent() {
        Some(parent) => aim_storage::fscrypt::inherit(parent, host),
        None => Ok(()),
    }
}

/// One mapping per boot. Every recording still invalidates the syscall
/// layer's cached owners, modes and fs-attrs table immediately.
struct MetadataGeneration(*mut AtomicU64);

// SAFETY: the mapping is process-wide, accessed only through atomic
// operations and unmapped only when the owner is dropped.
unsafe impl Send for MetadataGeneration {}
unsafe impl Sync for MetadataGeneration {}

impl MetadataGeneration {
    fn open(runtime: &Path) -> std::io::Result<Self> {
        use std::os::fd::AsRawFd;
        let file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(runtime.join("inode-mode-epoch"))?;
        if file.metadata()?.len() < 8 {
            file.set_len(8)?;
        }
        // SAFETY: a shared mapping of the file's first aligned word,
        // unmapped in Drop. The runtime keeps this file for the boot.
        let address = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                8,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                file.as_raw_fd(),
                0,
            )
        };
        if address == libc::MAP_FAILED {
            return Err(std::io::Error::last_os_error());
        }
        Ok(Self(address.cast()))
    }

    fn advance(&self) {
        // SAFETY: the mapping lives as long as self and all writers use atomics.
        unsafe { &*self.0 }.fetch_add(1, Ordering::Release);
    }
}

impl Drop for MetadataGeneration {
    fn drop(&mut self) {
        // SAFETY: this owner holds the only handle to this mapping.
        unsafe { libc::munmap(self.0.cast(), 8) };
    }
}

pub struct FsOps {
    pub map: PathMap,
    /// Perform changes; a dry run only describes them.
    pub apply: bool,
    attrs_file: PathBuf,
    generation: Option<MetadataGeneration>,
    attrs_writer: Option<fs::File>,
    kernfs_values: Vec<(String, String)>,
    attrs: Vec<AttrRecord>,
    /// Mount points of kernel filesystems that are not mounted here
    /// (cgroup controllers, configfs, functionfs, ...), with the reason.
    unmounted: Vec<(String, String)>,
    /// The cgroup v2 hierarchy (path, mode, uid, gid), a plain directory.
    pub cgroup2: Option<(String, u32, u32, u32)>,
    /// The cgroup v1 hierarchies `SetupCgroups` mounts.
    pub cgroup_v1: Vec<CgroupV1>,
    /// The `--path-map` file processes start with; init's bind mounts
    /// become entries of it.
    path_map_file: Option<PathBuf>,
    namespaces: Option<crate::mount_namespace::MountNamespaces>,
}

/// A cgroup v1 hierarchy of `cgroups.json`: its controller, mount point,
/// the mode and owner `Mkdir` gives the mount point, and the host directory
/// that holds it.
#[derive(Clone, Debug)]
pub struct CgroupV1 {
    pub controller: Controller,
    pub path: String,
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    pub host: PathBuf,
}

fn errno_text(errno: i32) -> std::io::Error {
    std::io::Error::from_raw_os_error(errno)
}

/// Legacy cgroup v1 controllers init.rc still addresses although the
/// image's `cgroups.json` no longer declares them.
pub const LEGACY_CGROUP_ROOTS: &[&str] = &["/dev/memcg", "/dev/stune"];

pub const CGROUP_REASON: &str =
    "cgroup v1 controllers are answered unsupported (ADR 0012 appendix)";

type FsResult = Result<Effect, String>;

impl FsOps {
    pub fn new(map: PathMap, attrs_file: PathBuf, apply: bool) -> Self {
        Self {
            map,
            apply,
            attrs_file,
            generation: None,
            attrs_writer: None,
            kernfs_values: Vec::new(),
            attrs: Vec::new(),
            unmounted: Vec::new(),
            cgroup2: None,
            cgroup_v1: Vec::new(),
            path_map_file: None,
            namespaces: None,
        }
    }

    /// Where the path map is written when a bind mount changes it.
    fn publish_mount_owner(&self) -> Result<(), String> {
        if let Some(owner) = &self.namespaces {
            return owner.publish_map(&self.map);
        }
        let Some(file) = &self.path_map_file else {
            return Ok(());
        };
        let Some(runtime) = file.parent() else {
            return Err("path-map has no owner directory".into());
        };
        let table = runtime.join("identity/by-pid");
        match aim_storage::process_namespace::InitRegistration::read(&table) {
            Ok(init) => {
                let id = aim_storage::process_namespace::mount_namespace_of(&table, init.process)
                    .map_err(|error| error.to_string())?;
                aim_storage::mount_namespace::Namespace::open(runtime, &id)
                    .and_then(|owner| owner.update_base(&self.map.to_file_text()))
                    .map(|_| ())
                    .map_err(|error| error.to_string())
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error.to_string()),
        }
    }

    pub fn set_mount_namespaces(&mut self, owner: crate::mount_namespace::MountNamespaces) {
        self.namespaces = Some(owner);
    }
    pub fn enter_default_mount_namespace(&mut self) -> Result<Effect, String> {
        if !self.apply {
            return Ok(Effect::Applied("enter default mount namespace".into()));
        }
        let owner = self
            .namespaces
            .as_ref()
            .ok_or("native mount namespace owner is absent")?;
        self.map = owner.enter_default()?;
        Ok(Effect::Applied(
            "entered default mount namespace and linkerconfig view".into(),
        ))
    }

    pub fn set_path_map_file(&mut self, file: PathBuf) {
        self.path_map_file = Some(file);
    }

    /// `mount none SRC DST bind [rec]`: init mounts in the one namespace
    /// every process shares (the data mirrors zygote's app data isolation
    /// binds from). Between writable areas that is a path-map entry, seen
    /// by every process started from then on; nothing running then does
    /// not see it (no mount propagation). With `rec`, the entries below
    /// SRC come along (the mirror of /data/user gets its /data/user/0).
    fn bind(&mut self, source: &str, target: &str, rec: bool) -> Result<Option<Effect>, String> {
        let from = self.resolve(source, true)?;
        let to = self.resolve(target, true)?;
        if !matches!(from.area, Area::Writable { .. } | Area::ReadOnlyImage)
            || !matches!(to.area, Area::Writable { .. } | Area::ReadOnlyImage)
        {
            return Ok(None);
        }
        if self.apply && !from.host.is_dir() {
            return Err(format!(
                "mount {source} {target}: {source} is not a directory"
            ));
        }
        let below: Vec<MapEntry> = if rec {
            let prefix = format!("{}/", from.guest);
            self.map
                .entries()
                .iter()
                .filter_map(|e| {
                    let rest = e.guest.strip_prefix(&prefix)?;
                    Some(MapEntry {
                        guest: format!("{}/{rest}", to.guest),
                        ..e.clone()
                    })
                })
                .collect()
        } else {
            Vec::new()
        };
        self.map.add(MapEntry {
            guest: to.guest.clone(),
            host: from.host.clone(),
            kind: if from.area == Area::ReadOnlyImage {
                MapKind::ReadOnly
            } else {
                MapKind::Writable
            },
        });
        self.map.bind_source(&to.guest, &from.guest);
        for entry in below {
            self.map.add(entry);
        }
        if self.apply
            && let Some(file) = &self.path_map_file
        {
            fs::write(file, self.map.to_file_text()).map_err(|e| e.to_string())?;
            if let Some(owner) = &self.namespaces {
                owner.publish_bind(&self.map, &to.guest)?;
            } else {
                self.publish_mount_owner()?;
            }
        }
        Ok(Some(Effect::Applied(format!(
            "mount {source} {target} bind: path-map entry {} -> {}",
            to.guest,
            from.host.display()
        ))))
    }

    /// `MountV1CgroupController`: the mount point made with the
    /// descriptor's mode and owner, then the hierarchy mounted over it with
    /// its root group (owned by root, 0755, as a new cgroup filesystem's).
    pub fn mount_cgroup_v1(&mut self, hierarchy: &CgroupV1) -> FsResult {
        let CgroupV1 {
            controller,
            path,
            mode,
            uid,
            gid,
            host,
        } = hierarchy.clone();
        self.mkdir(&path, Some(mode), Some(uid), Some(gid))?;
        let fresh = self.apply && !host.exists();
        let made = if fresh {
            fs::create_dir_all(&host).map_err(|e| format!("mount {path}: {e}"))?;
            cgroup_v1::populate(controller, &host, None)
                .map_err(|e| format!("mount {path}: {e}"))?
        } else {
            Vec::new()
        };
        self.map.add(MapEntry {
            guest: path.clone(),
            host: host.clone(),
            kind: MapKind::Cgroup(controller),
        });
        if self.apply {
            if let Some(file) = &self.path_map_file {
                fs::write(file, self.map.to_file_text()).map_err(|e| e.to_string())?;
            }
            self.publish_mount_owner()?;
        }
        if fresh {
            let root = self.resolve(&path, true)?;
            self.record_attrs(&root, Some(0), Some(0), Some(0o755));
            self.record_cgroup_files(&path, &made, 0, 0)?;
        }
        Ok(Effect::Applied(format!(
            "mount cgroup {path} ({}): a cgroup v1 hierarchy ({})",
            controller.mount_options(),
            host.display()
        )))
    }

    /// The owner and modes of new control files (`cgroup_kn_set_ugid`).
    fn record_cgroup_files(
        &mut self,
        dir: &str,
        made: &[(PathBuf, u32)],
        uid: u32,
        gid: u32,
    ) -> Result<(), String> {
        for (file, mode) in made {
            let name = file.file_name().unwrap_or_default().to_string_lossy();
            let resolved = self.resolve(&format!("{dir}/{name}"), false)?;
            self.attrs.push(AttrRecord {
                guest: resolved.guest,
                uid: Some(uid),
                gid: Some(gid),
                mode: Some(*mode),
            });
        }
        Ok(())
    }

    /// The cgroup v1 hierarchy `resolved` is in: its controller and root.
    fn cgroup_of(&self, resolved: &Resolved) -> Option<(Controller, PathBuf)> {
        self.map
            .entries()
            .iter()
            .find_map(|entry| match entry.kind {
                MapKind::Cgroup(c)
                    if resolved.guest == entry.guest
                        || resolved
                            .guest
                            .strip_prefix(entry.guest.as_str())
                            .is_some_and(|rest| rest.starts_with('/')) =>
                {
                    Some((c, entry.host.clone()))
                }
                _ => None,
            })
    }

    /// A write to a control file of a cgroup v1 hierarchy, as init's
    /// `WriteFile` makes it: the file must exist (cgroupfs makes none).
    fn write_cgroup(
        &self,
        path: &str,
        resolved: &Resolved,
        controller: Controller,
        root: &Path,
        content: &str,
    ) -> FsResult {
        let failed = |errno| format!("Unable to write to file '{path}': {}", errno_text(errno));
        let Some(dir) = resolved
            .host
            .parent()
            .filter(|_| aim_storage::kernfs::attrs(&resolved.host).is_ok())
        else {
            return Err(failed(if resolved.host.is_dir() {
                libc::EISDIR
            } else {
                cgroup_v1::EACCES
            }));
        };
        let name = resolved
            .host
            .file_name()
            .unwrap_or_default()
            .to_string_lossy();
        let file = cgroup_v1::file(controller, dir == root, &name)
            .ok_or_else(|| failed(cgroup_v1::EACCES))?;
        if self.apply {
            let populated = fs::File::open(root)
                .and_then(|dir| cgroup_v1::membership(&dir))
                .map(|text| {
                    cgroup_v1::Membership::parse(&text).names(&cgroup_v1::group_path(dir, root))
                })
                .unwrap_or(false);
            cgroup_v1::write(file, dir, root, content.as_bytes(), 0, populated).map_err(failed)?;
        }
        Ok(Effect::Applied(format!(
            "write {} ({} bytes, cgroup {})",
            resolved.guest,
            content.len(),
            controller.name()
        )))
    }

    /// An rmdir in a cgroup v1 hierarchy (`cgroup_destroy_locked`): not the
    /// root, nor a group with children or tasks; its control files go with
    /// it. A control file cannot be removed.
    fn remove_cgroup(&self, resolved: &Resolved, root: &Path, directory: bool) -> FsResult {
        let verb = if directory { "rmdir" } else { "unlink" };
        let failed = |errno| format!("{verb}() failed: {}", errno_text(errno));
        if !directory || !resolved.host.is_dir() {
            return Err(failed(if directory {
                libc::ENOTDIR
            } else {
                cgroup_v1::EPERM
            }));
        }
        let group = cgroup_v1::group_path(&resolved.host, root);
        let tasks = fs::File::open(root)
            .and_then(|dir| cgroup_v1::membership(&dir))
            .map(|text| cgroup_v1::Membership::parse(&text).names(&group))
            .unwrap_or(false);
        if resolved.host == root || tasks || !cgroup_v1::children(&resolved.host).is_empty() {
            return Err(failed(cgroup_v1::EBUSY));
        }
        if self.apply {
            fs::remove_dir_all(&resolved.host).map_err(|e| format!("{verb}() failed: {e}"))?;
        }
        Ok(Effect::Applied(format!("{verb} {}", resolved.guest)))
    }

    /// A kernel filesystem mount point that stays unmounted (a cgroup
    /// controller from `cgroups.json`, or the target of a `mount` of a
    /// kernel filesystem): commands on its files are no-ops with `reason`
    /// rather than init's ENOENT errors on a kernel without it.
    pub fn add_unmounted_root(&mut self, guest: &str, reason: &str) {
        let guest = guest.trim_end_matches('/').to_string();
        if !guest.is_empty() && !self.unmounted.iter().any(|(root, _)| *root == guest) {
            self.unmounted.push((guest, reason.to_string()));
        }
    }

    pub fn unmounted_roots(&self) -> &[(String, String)] {
        &self.unmounted
    }

    fn cgroup_noop(&self, verb: &str, guest: &str) -> Option<Effect> {
        let normalized = guest.trim_end_matches('/');
        let (root, reason) = self.unmounted.iter().find(|(root, _)| {
            normalized == root.as_str()
                || normalized
                    .strip_prefix(root.as_str())
                    .is_some_and(|rest| rest.starts_with('/'))
        })?;
        Some(Effect::NoOp(format!(
            "{verb} {guest}: {root} is not mounted ({reason})"
        )))
    }

    /// Values written to `/proc` and `/sys`, in order.
    pub fn kernfs_values(&self) -> &[(String, String)] {
        &self.kernfs_values
    }

    pub fn attrs(&self) -> &[AttrRecord] {
        &self.attrs
    }

    fn resolve(&self, guest: &str, follow_last: bool) -> Result<Resolved, String> {
        self.map.resolve(guest, follow_last)
    }

    /// Records an owner and mode: on the host inode of a writable area (or
    /// an existing kernfs value), else in the fs-attrs table.
    fn record_attrs(
        &mut self,
        resolved: &Resolved,
        uid: Option<u32>,
        gid: Option<u32>,
        mode: Option<u32>,
    ) {
        let record = AttrRecord {
            guest: resolved.guest.clone(),
            uid,
            gid,
            mode,
        };
        if self.apply {
            let on_inode = matches!(resolved.area, Area::Writable { .. } | Area::Kernfs { .. })
                && fs::symlink_metadata(&resolved.host).is_ok()
                && crate::guest_inode::change(
                    &resolved.host,
                    crate::guest_inode::GuestInode { uid, gid, mode },
                )
                .is_ok();
            if !on_inode && let Err(error) = self.append_attrs(&record) {
                self.attrs_writer = None;
                eprintln!("guest-init: fs-attrs: {error}");
            }
            if let Err(error) = self.advance_metadata_generation() {
                eprintln!("guest-init: metadata generation: {error}");
            }
        }
        self.attrs.push(record);
    }

    // The table is append-only and shared with guest processes.
    fn append_attrs(&mut self, record: &AttrRecord) -> std::io::Result<()> {
        let writer = match &mut self.attrs_writer {
            Some(file) => file,
            None => self.attrs_writer.insert(
                fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&self.attrs_file)?,
            ),
        };
        writer.write_all(record.line().as_bytes())
    }

    fn advance_metadata_generation(&mut self) -> std::io::Result<()> {
        let Some(runtime) = self.attrs_file.parent() else {
            return Ok(());
        };
        let generation = match &self.generation {
            Some(generation) => generation,
            None => self.generation.insert(MetadataGeneration::open(runtime)?),
        };
        generation.advance();
        Ok(())
    }

    fn record_kernfs(&mut self, resolved: &Resolved, content: &str) -> FsResult {
        self.kernfs_values
            .push((resolved.guest.clone(), content.to_string()));
        if self.apply {
            if let Some(parent) = resolved.host.parent() {
                fs::create_dir_all(parent).map_err(|e| e.to_string())?;
            }
            if !aim_storage::kernfs::create(&resolved.host, 0o644, content)
                .map_err(|e| e.to_string())?
            {
                aim_storage::kernfs::write(&resolved.host, content).map_err(|e| e.to_string())?;
            }
        }
        Ok(Effect::Recorded(format!(
            "{} = {:?} (kernfs value for the syscall layer's {} emulation)",
            resolved.guest,
            content,
            if resolved.guest.starts_with("/proc") {
                "/proc"
            } else {
                "/sys"
            }
        )))
    }

    /// `do_mkdir`. The guest mode is recorded; on the host the owner
    /// keeps access (`host_permissions`).
    pub fn mkdir(
        &mut self,
        path: &str,
        mode: Option<u32>,
        uid: Option<u32>,
        gid: Option<u32>,
    ) -> FsResult {
        if let Some(effect) = self.cgroup_noop("mkdir", path) {
            return Ok(effect);
        }
        let mode = mode.unwrap_or(0o755);
        let resolved = self.resolve(path, true)?;
        match &resolved.area {
            Area::Writable { .. } => {
                if self.apply {
                    match fs::create_dir(&resolved.host) {
                        Ok(()) => inherit(&resolved.host)
                            .map_err(|e| format!("mkdir() failed on {path}: {e}"))?,
                        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                            if !resolved.host.is_dir() {
                                return Err(format!("mkdir() failed on {path}: File exists"));
                            }
                        }
                        Err(e) => return Err(format!("mkdir() failed on {path}: {e}")),
                    }
                    fs::set_permissions(&resolved.host, host_permissions(mode, &resolved.host))
                        .map_err(|e| format!("fchmodat() failed on {path}: {e}"))?;
                }
                if let Some((controller, root)) = self.cgroup_of(&resolved)
                    && self.apply
                    && fs::read_dir(&resolved.host).is_ok_and(|mut d| d.next().is_none())
                {
                    let parent = resolved.host.parent().filter(|_| resolved.host != root);
                    let made = cgroup_v1::populate(controller, &resolved.host, parent)
                        .map_err(|e| format!("mkdir() failed on {path}: {e}"))?;
                    // init is root: the group's files keep root's owner.
                    self.record_cgroup_files(&resolved.guest, &made, 0, 0)?;
                }
                if self.apply
                    && self.map.entries().iter().any(|entry| {
                        matches!(entry.kind, crate::paths::MapKind::Cgroup2)
                            && resolved.host.starts_with(&entry.host)
                    })
                {
                    let made = aim_storage::cgroup_v2::populate(
                        &resolved.host,
                        self.map.entries().iter().any(|entry| {
                            matches!(entry.kind, crate::paths::MapKind::Cgroup2)
                                && resolved.host == entry.host
                        }),
                    )
                    .map_err(|e| format!("mkdir() failed on {path}: {e}"))?;
                    self.record_cgroup_files(&resolved.guest, &made, 0, 0)?;
                }
                self.record_attrs(
                    &resolved,
                    Some(uid.unwrap_or(0)),
                    Some(gid.unwrap_or(0)),
                    Some(mode),
                );
                Ok(Effect::Applied(format!(
                    "mkdir {} {:o} -> {}",
                    resolved.guest,
                    mode,
                    resolved.host.display()
                )))
            }
            Area::Kernfs { .. } => {
                if self.apply {
                    fs::create_dir_all(&resolved.host).map_err(|e| e.to_string())?;
                }
                Ok(Effect::Recorded(format!(
                    "mkdir {} (kernfs directory recorded; e.g. cgroup nodes are answered unsupported)",
                    resolved.guest
                )))
            }
            Area::HostDevice => Err(format!("mkdir() failed on {path}: File exists")),
            Area::ReadOnlyImage => {
                if resolved.host.is_dir() {
                    self.record_attrs(
                        &resolved,
                        Some(uid.unwrap_or(0)),
                        Some(gid.unwrap_or(0)),
                        Some(mode),
                    );
                    Ok(Effect::NoOp(format!(
                        "mkdir {}: exists in the read-only image (owner/mode recorded)",
                        resolved.guest
                    )))
                } else {
                    Err(format!(
                        "mkdir() failed on {path}: Read-only file system (not a writable area of the derived image)"
                    ))
                }
            }
        }
    }

    fn control_attrs(
        &mut self,
        r: &Resolved,
        uid: Option<u32>,
        gid: Option<u32>,
        mode: Option<u32>,
    ) -> Result<bool, String> {
        if !self.apply
            || !matches!(r.area, Area::Writable { .. } | Area::Kernfs { .. })
            || r.host.exists()
        {
            return Ok(false);
        }
        if !matches!(r.area, Area::Kernfs { .. })
            && self.cgroup_of(r).is_none()
            && !self.map.entries().iter().any(|e| {
                matches!(e.kind, crate::paths::MapKind::Cgroup2) && r.host.starts_with(&e.host)
            })
        {
            return Ok(false);
        }
        match aim_storage::kernfs::change(
            &r.host,
            crate::guest_inode::GuestInode { uid, gid, mode },
        ) {
            Ok(()) => {
                self.attrs.push(AttrRecord {
                    guest: r.guest.clone(),
                    uid,
                    gid,
                    mode,
                });
                Ok(true)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(format!("{}: {e}", r.guest)),
        }
    }

    /// `do_chmod`.
    pub fn chmod(&mut self, mode: u32, path: &str) -> FsResult {
        if let Some(effect) = self.cgroup_noop("chmod", path) {
            return Ok(effect);
        }
        let resolved = self.resolve(path, true)?;
        if self.control_attrs(&resolved, None, None, Some(mode))? {
            return Ok(Effect::Applied(format!(
                "chmod {mode:o} {}",
                resolved.guest
            )));
        }
        match &resolved.area {
            Area::Writable { .. } => {
                if self.apply {
                    fs::set_permissions(&resolved.host, host_permissions(mode, &resolved.host))
                        .map_err(|e| format!("fchmodat() failed: {e}"))?;
                }
                self.record_attrs(&resolved, None, None, Some(mode));
                Ok(Effect::Applied(format!(
                    "chmod {mode:o} {}",
                    resolved.guest
                )))
            }
            Area::Kernfs { .. } | Area::ReadOnlyImage | Area::HostDevice => {
                self.record_attrs(&resolved, None, None, Some(mode));
                Ok(Effect::Recorded(format!(
                    "chmod {mode:o} {} (not writable here; mode recorded)",
                    resolved.guest
                )))
            }
        }
    }

    /// `do_chown`: the host cannot chown to Android ids, so the owner is
    /// recorded for `stat`.
    pub fn chown(&mut self, uid: u32, gid: Option<u32>, path: &str) -> FsResult {
        if let Some(effect) = self.cgroup_noop("chown", path) {
            return Ok(effect);
        }
        let resolved = self.resolve(path, true)?;
        if self.control_attrs(&resolved, Some(uid), gid, None)? {
            return Ok(Effect::Recorded(format!("chown {uid} {}", resolved.guest)));
        }
        if self.apply
            && matches!(resolved.area, Area::Writable { .. })
            && fs::symlink_metadata(&resolved.host).is_err()
        {
            return Err(format!(
                "lchown() failed on {path}: No such file or directory"
            ));
        }
        self.record_attrs(&resolved, Some(uid), gid, None);
        Ok(Effect::Recorded(format!(
            "chown {uid}:{} {} (recorded)",
            gid.map_or("-".to_string(), |g| g.to_string()),
            resolved.guest
        )))
    }

    /// `do_write` (`WriteFile`: O_CREAT|O_TRUNC|O_NOFOLLOW, mode 0600).
    pub fn write(&mut self, path: &str, content: &str) -> FsResult {
        if let Some(effect) = self.cgroup_noop("write", path) {
            return Ok(effect);
        }
        let resolved = self.resolve(path, true)?;
        if let Some((controller, root)) = self.cgroup_of(&resolved) {
            return self.write_cgroup(path, &resolved, controller, &root, content);
        }
        match &resolved.area {
            Area::Writable { .. } => {
                if self.apply {
                    let existed = resolved.host.exists();
                    fs::write(&resolved.host, content)
                        .map_err(|e| format!("Unable to write to file '{path}': {e}"))?;
                    if !existed {
                        let _ =
                            fs::set_permissions(&resolved.host, fs::Permissions::from_mode(0o600));
                        inherit(&resolved.host)
                            .map_err(|e| format!("Unable to write to file '{path}': {e}"))?;
                    }
                }
                Ok(Effect::Applied(format!(
                    "write {} ({} bytes)",
                    resolved.guest,
                    content.len()
                )))
            }
            Area::Kernfs { .. } => self.record_kernfs(&resolved, content),
            Area::HostDevice => Ok(Effect::NoOp(format!(
                "write {}: host device sink",
                resolved.guest
            ))),
            Area::ReadOnlyImage => Err(format!(
                "Unable to write to file '{path}': Read-only file system"
            )),
        }
    }

    fn read_source(&self, source: &str) -> Result<(Resolved, Option<Vec<u8>>), String> {
        let resolved = self.resolve(source, true)?;
        let bytes = match resolved.area {
            _ if self.cgroup_of(&resolved).is_some() => Some(
                aim_storage::kernfs::read(&resolved.host)
                    .map_err(|e| format!("Could not read input file '{source}': {e}"))?,
            ),
            // /proc and /sys contents come from the syscall layer, not from
            // this tree.
            Area::Kernfs { .. } | Area::HostDevice => None,
            _ => Some(
                fs::read(&resolved.host)
                    .map_err(|e| format!("Could not read input file '{source}': {e}"))?,
            ),
        };
        Ok((resolved, bytes))
    }

    /// `do_copy`.
    pub fn copy(&mut self, source: &str, target: &str) -> FsResult {
        if let Some(effect) = self.cgroup_noop("copy", target) {
            return Ok(effect);
        }
        let target_resolved = self.resolve(target, true)?;
        if target_resolved.area == Area::HostDevice {
            return Ok(Effect::NoOp(format!(
                "copy {source} {target}: entropy/sink host device; the host pool is already seeded"
            )));
        }
        if !self.apply && !matches!(self.resolve(source, true)?.area, Area::ReadOnlyImage) {
            return Ok(Effect::Applied(format!("copy {source} -> {target}")));
        }
        let (_, bytes) = self.read_source(source)?;
        let Some(bytes) = bytes else {
            return Ok(Effect::NoOp(format!(
                "copy {source} {target}: the source is a /proc or /sys file the syscall layer synthesizes"
            )));
        };
        self.write(target, &String::from_utf8_lossy(&bytes))
    }

    /// `do_copy_per_line`.
    pub fn copy_per_line(&mut self, source: &str, target: &str) -> FsResult {
        if let Some(effect) = self.cgroup_noop("copy_per_line", target) {
            return Ok(effect);
        }
        let (_, bytes) = match self.read_source(source) {
            Ok(v) => v,
            Err(e) if !self.apply => {
                return Ok(Effect::Applied(format!(
                    "copy_per_line {source} -> {target} ({e})"
                )));
            }
            Err(e) => return Err(e),
        };
        let Some(bytes) = bytes else {
            return Ok(Effect::NoOp(format!(
                "copy_per_line {source}: synthesized source"
            )));
        };
        let text = String::from_utf8_lossy(&bytes).into_owned();
        let mut last = Effect::NoOp(format!("copy_per_line {source}: empty"));
        for line in text.lines() {
            last = self.write(target, line)?;
        }
        Ok(last)
    }

    /// `do_symlink` (EEXIST is not reported).
    pub fn symlink(&mut self, target: &str, link: &str) -> FsResult {
        if let Some(effect) = self.cgroup_noop("symlink", link) {
            return Ok(effect);
        }
        let resolved = self.resolve(link, false)?;
        if self.cgroup_of(&resolved).is_some() {
            return Err(format!(
                "symlink() failed to create {link} -> {target}: {}",
                errno_text(cgroup_v1::EPERM)
            ));
        }
        match &resolved.area {
            Area::Writable { .. } => {
                if self.apply {
                    match std::os::unix::fs::symlink(target, &resolved.host) {
                        Ok(()) => inherit(&resolved.host).map_err(|e| {
                            format!("symlink() failed to create {link} -> {target}: {e}")
                        })?,
                        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                        Err(e) => {
                            return Err(format!(
                                "symlink() failed to create {link} -> {target}: {e}"
                            ));
                        }
                    }
                }
                Ok(Effect::Applied(format!(
                    "symlink {} -> {target}",
                    resolved.guest
                )))
            }
            _ if fs::symlink_metadata(&resolved.host).is_ok() => Ok(Effect::NoOp(format!(
                "symlink {}: exists in the read-only image",
                resolved.guest
            ))),
            _ => Err(format!(
                "symlink() failed to create {link} -> {target}: Read-only file system"
            )),
        }
    }

    /// `do_rm` / `do_rmdir`.
    pub fn remove(&mut self, path: &str, directory: bool) -> FsResult {
        if let Some(effect) = self.cgroup_noop("remove", path) {
            return Ok(effect);
        }
        let resolved = self.resolve(path, false)?;
        if let Some((_, root)) = self.cgroup_of(&resolved) {
            return self.remove_cgroup(&resolved, &root, directory);
        }
        let verb = if directory { "rmdir" } else { "unlink" };
        match &resolved.area {
            Area::Writable { .. } => {
                if self.apply {
                    let result = if directory {
                        fs::remove_dir(&resolved.host)
                    } else {
                        fs::remove_file(&resolved.host)
                    };
                    result.map_err(|e| format!("{verb}() failed: {e}"))?;
                }
                Ok(Effect::Applied(format!("{verb} {}", resolved.guest)))
            }
            _ => Err(format!("{verb}() failed: Read-only file system")),
        }
    }

    /// `do_mount`: only a tmpfs on a writable area has an effect (the
    /// directory is the mount); everything else is explained.
    pub fn mount(
        &mut self,
        fs_type: &str,
        device: &str,
        target: &str,
        options: &[String],
    ) -> FsResult {
        let resolved = self.resolve(target, true)?;
        if let Some(kind) = options
            .iter()
            .find(|option| matches!(option.as_str(), "shared" | "slave" | "private"))
        {
            self.map.propagation(
                &resolved.guest,
                kind,
                options.iter().any(|option| option == "rec"),
            );
            if self.apply
                && let Some(file) = &self.path_map_file
            {
                fs::write(file, self.map.to_file_text()).map_err(|error| error.to_string())?;
                self.publish_mount_owner()?;
            }
            return Ok(Effect::Applied(format!(
                "mount propagation {} {kind}",
                resolved.guest
            )));
        }

        if options.iter().any(|o| o == "bind" || o == "rbind") || device.starts_with('/') {
            let rec = options.iter().any(|o| o == "rec" || o == "rbind");
            if options.iter().any(|o| o == "bind" || o == "rbind")
                && let Some(effect) = self.bind(device, target, rec)?
            {
                return Ok(effect);
            }
            return Ok(Effect::NoOp(format!(
                "mount {device} {target} ({}): only binds between writable areas become path-map entries",
                options.join(",")
            )));
        }
        // bpffs and the cgroup v2 hierarchy are areas of the path map.
        if matches!(fs_type, "bpf" | "cgroup2") && matches!(resolved.area, Area::Writable { .. }) {
            // A new bpffs root is 01777 (bpf_fill_super), a cgroup2 root 0755.
            let mode = if fs_type == "bpf" { 0o1777 } else { 0o755 };
            self.record_attrs(&resolved, Some(0), Some(0), Some(mode));
            return Ok(Effect::Applied(format!(
                "mount {fs_type} {target}: the path map's {fs_type} area ({})",
                resolved.host.display()
            )));
        }
        let reason = match fs_type {
            "tmpfs" => match resolved.area {
                Area::Writable { .. } => {
                    if self.apply {
                        fs::create_dir_all(&resolved.host).map_err(|e| e.to_string())?;
                    }
                    return Ok(Effect::Applied(format!(
                        "mount tmpfs {target}: backed by the writable directory {}",
                        resolved.host.display()
                    )));
                }
                _ => {
                    "a tmpfs over a read-only image directory would hide the pre-flattened content; not emulated"
                }
            },
            "cgroup" | "cgroup2" => CGROUP_REASON,
            "binder" | "binderfs" => "binder devices come from the syscall layer's binder driver",
            "proc" | "sysfs" => "/proc and /sys are synthesized by the syscall layer",
            "selinuxfs" | "securityfs" => "SELinux is permissive; no security filesystem",
            "tracefs" | "debugfs" | "pstore" | "bpf" | "configfs" | "functionfs" => {
                "kernel filesystem not emulated (tracing, pstore, eBPF, sdcardfs config and USB gadget are absent)"
            }
            "fuse" => "FUSE mounts are made by the MediaProvider path, not by init",
            _ => "block-device filesystems are pre-extracted into the derived image",
        };
        if !matches!(fs_type, "proc" | "sysfs" | "fuse")
            && self.map.lookup(target).1 != Area::ReadOnlyImage
        {
            self.add_unmounted_root(target, &format!("{fs_type}: {reason}"));
        }
        Ok(Effect::NoOp(format!(
            "mount {fs_type} {device} {target}: {reason}"
        )))
    }

    /// `do_wait`: ueventd's device nodes do not exist; a path in the guest
    /// view either exists already or never will.
    pub fn wait(&mut self, path: &str) -> FsResult {
        let resolved = self.resolve(path, true)?;
        if resolved.area == Area::HostDevice
            || resolved.host.exists()
            || aim_storage::kernfs::attrs(&resolved.host).is_ok()
        {
            Ok(Effect::Applied(format!("wait {path}: present")))
        } else {
            Ok(Effect::NoOp(format!(
                "wait {path}: no device nodes appear (the ueventd role creates none); not waiting"
            )))
        }
    }

    /// `hostname` / `domainname` write `/proc/sys/kernel/*`.
    pub fn kernel_value(&mut self, guest: &str, value: &str) -> FsResult {
        let resolved = self.resolve(guest, true)?;
        self.record_kernfs(&resolved, value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paths::Layout;

    /// A layout in a fresh root, removed when the returned root is
    /// dropped.
    fn temp_layout(tag: &str) -> (aim_paths::Scratch, Layout) {
        let root = aim_paths::Scratch::new(&format!("dgi-fsops-{tag}"));
        let image = root.join("image");
        fs::create_dir_all(image.join("system/bin")).unwrap();
        std::os::unix::fs::symlink("/system/bin", image.join("bin")).unwrap();
        let layout = Layout::new(image, root.join("data"), Some(root.join("run")));
        layout.prepare().unwrap();
        (root, layout)
    }

    #[test]
    fn metadata_updates_are_visible_between_writers_and_retry_failed_opens() {
        let (_root, layout) = temp_layout("metadata");
        let table = layout.fs_attrs_file();
        let epoch = layout.runtime.join("inode-mode-epoch");
        let mut first = FsOps::new(layout.path_map(), table.clone(), true);
        let mut second = FsOps::new(layout.path_map(), table.clone(), true);
        fs::create_dir(&table).unwrap();
        fs::create_dir(&epoch).unwrap();
        first.chmod(0o755, "/system/bin").unwrap();
        assert!(first.attrs_writer.is_none());
        assert!(first.generation.is_none());
        fs::remove_dir(&table).unwrap();
        fs::remove_dir(&epoch).unwrap();
        fs::write(&epoch, 7u64.to_ne_bytes()).unwrap();
        let mut expected = String::new();
        for i in 0..3 {
            let writer = if i == 1 { &mut second } else { &mut first };
            writer.chmod(0o700 + i as u32, "/system/bin").unwrap();
            expected.push_str(&writer.attrs().last().unwrap().line());
            assert_eq!(fs::read_to_string(&table).unwrap(), expected);
            assert_eq!(fs::read(&epoch).unwrap(), (8 + i as u64).to_ne_bytes());
        }
    }

    #[test]
    fn init_storage_bind_and_slave_keep_explicit_namespace_relations() {
        let (_root, layout) = temp_layout("storage-propagation");
        let mut ops = FsOps::new(layout.path_map(), layout.fs_attrs_file(), true);
        ops.set_path_map_file(layout.path_map_file());
        ops.mkdir("/mnt/user", Some(0o755), None, None).unwrap();
        ops.mkdir("/mnt/user/0", Some(0o755), None, None).unwrap();
        ops.mount(
            "none",
            "/mnt/user/0",
            "/storage",
            &["bind".into(), "rec".into()],
        )
        .unwrap();
        ops.mount("none", "none", "/storage", &["slave".into(), "rec".into()])
            .unwrap();
        // Later original init binds reorder map entries but retain all prior
        // namespace relationships and policies.
        ops.mkdir("/data/user_de", Some(0o755), None, None).unwrap();
        ops.mkdir("/data_mirror/metadata-test", Some(0o755), None, None)
            .unwrap();
        ops.mount(
            "none",
            "/data/user_de",
            "/data_mirror/metadata-test",
            &["bind".into(), "rec".into()],
        )
        .unwrap();
        let text = fs::read_to_string(layout.path_map_file()).unwrap();
        assert!(text.contains("bind-source\t/storage\t/mnt/user/0\n"));
        assert!(text.contains("propagation\t/storage\tslave\n"));
        let parsed = crate::paths::PathMap::parse_file_text(&text).unwrap();
        assert_eq!(parsed.to_file_text(), text);
    }
    #[test]
    fn init_bind_mounts_become_path_map_entries() {
        let (_root, layout) = temp_layout("bind");
        let mut ops = FsOps::new(layout.path_map(), layout.fs_attrs_file(), true);
        ops.set_path_map_file(layout.path_map_file());
        ops.mkdir("/data/user_de", Some(0o711), None, None).unwrap();
        ops.mkdir("/data/user_de/0", Some(0o771), None, None)
            .unwrap();
        ops.mount("tmpfs", "tmpfs", "/data_mirror", &[]).unwrap();
        ops.mkdir("/data_mirror/data_de", None, None, None).unwrap();
        ops.mkdir("/data_mirror/data_de/null", None, None, None)
            .unwrap();
        let bind = ["bind".to_string(), "rec".to_string()];
        assert!(matches!(
            ops.mount("none", "/data/user_de", "/data_mirror/data_de/null", &bind)
                .unwrap(),
            Effect::Applied(_)
        ));
        let r = ops
            .map
            .resolve("/data_mirror/data_de/null/0", true)
            .unwrap();
        assert_eq!(r.host, layout.data.join("data/user_de/0"));
        // New processes read the entry from the file.
        let text = fs::read_to_string(layout.path_map_file()).unwrap();
        let map = PathMap::parse_file_text(&text).unwrap();
        let r = map.resolve("/data_mirror/data_de/null/0", true).unwrap();
        assert_eq!(r.host, layout.data.join("data/user_de/0"));
        // The mirror of /data/user holds user 0's CE storage, /data/data,
        // as vold's bind propagates to it on Android.
        ops.mkdir("/data/user", Some(0o511), None, None).unwrap();
        ops.mkdir("/data_mirror/data_ce", None, None, None).unwrap();
        ops.mkdir("/data_mirror/data_ce/null", None, None, None)
            .unwrap();
        ops.mount("none", "/data/user", "/data_mirror/data_ce/null", &bind)
            .unwrap();
        let r = ops
            .map
            .resolve("/data_mirror/data_ce/null/0/com.example", true)
            .unwrap();
        assert_eq!(r.host, layout.data.join("data/data/com.example"));
        assert!(layout.data.join("data/user/0").is_dir());
        // Linux permits an image bind while preserving its read-only view.
        assert!(matches!(
            ops.mount("none", "/system/bin", "/data_mirror/data_de/null", &bind)
                .unwrap(),
            Effect::Applied(_)
        ));
        let mounted = ops.map.resolve("/data_mirror/data_de/null", true).unwrap();
        assert_eq!(mounted.host, layout.image.join("system/bin"));
        assert_eq!(mounted.area, Area::ReadOnlyImage);
        assert!(
            ops.write(
                "/data_mirror/data_de/null/forbidden",
                "original image must remain unchanged"
            )
            .is_err()
        );
        assert!(!layout.image.join("system/bin/forbidden").exists());
    }

    #[test]
    fn commands_act_on_mapped_areas() {
        let (_root, layout) = temp_layout("areas");
        let mut ops = FsOps::new(layout.path_map(), layout.fs_attrs_file(), true);
        assert!(matches!(
            ops.mkdir("/data/misc", Some(0o1771), Some(1000), Some(1000))
                .unwrap(),
            Effect::Applied(_)
        ));
        let meta = fs::metadata(layout.data.join("data/misc")).unwrap();
        assert_eq!(meta.permissions().mode() & 0o7777, 0o1771);
        ops.write("/data/misc/x", "hello").unwrap();
        assert_eq!(
            fs::read_to_string(layout.data.join("data/misc/x")).unwrap(),
            "hello"
        );
        ops.symlink("/proc/self/fd/0", "/dev/stdin").unwrap();
        assert_eq!(
            fs::read_link(layout.runtime.join("dev/stdin")).unwrap(),
            PathBuf::from("/proc/self/fd/0")
        );
        // Symlinks resolve relative to the guest root, through the image.
        assert!(matches!(
            ops.mkdir("/bin", None, None, None).unwrap(),
            Effect::NoOp(_)
        ));
        assert!(ops.mkdir("/system/newdir", None, None, None).is_err());
        assert!(ops.write("/system/x", "1").is_err());
        let recorded = ops.write("/proc/sys/vm/overcommit_memory", "1").unwrap();
        assert!(matches!(recorded, Effect::Recorded(_)));
        assert_eq!(
            aim_storage::kernfs::read_to_string(
                layout.kernfs_dir().join("proc/sys/vm/overcommit_memory")
            )
            .unwrap(),
            "1"
        );
        ops.chown(1036, Some(1036), "/data/misc/x").unwrap();
        // Owners of writable files are on their inodes, those of image
        // paths in the table.
        use crate::guest_inode::{GuestInode, read};
        assert_eq!(
            read(&layout.data.join("data/misc")).unwrap(),
            Some(GuestInode {
                uid: Some(1000),
                gid: Some(1000),
                mode: Some(0o1771)
            })
        );
        assert_eq!(
            read(&layout.data.join("data/misc/x")).unwrap(),
            Some(GuestInode {
                uid: Some(1036),
                gid: Some(1036),
                mode: None
            })
        );
        let table = fs::read_to_string(layout.fs_attrs_file()).unwrap();
        assert!(!table.contains("/data/"), "{table}");
        assert!(table.contains("\t0\t0\t755\n"), "{table}");
        // Each recording moved the layer's metadata generation.
        let generation = fs::read(layout.runtime.join("inode-mode-epoch")).unwrap();
        assert!(u64::from_ne_bytes(generation[..8].try_into().unwrap()) >= 3);
        assert!(matches!(
            ops.mount("tmpfs", "tmpfs", "/mnt/x", &[]).unwrap(),
            Effect::Applied(_)
        ));
        assert!(layout.runtime.join("mnt/x").is_dir());
        // The cgroup v2 hierarchy and bpffs are areas of the path map.
        for (fs, target) in [("cgroup2", "/sys/fs/cgroup"), ("bpf", "/sys/fs/bpf")] {
            assert!(matches!(
                ops.mount(fs, "none", target, &[]).unwrap(),
                Effect::Applied(_)
            ));
        }
        assert!(matches!(
            ops.mkdir("/sys/fs/bpf/netd_shared", Some(0o755), None, None)
                .unwrap(),
            Effect::Applied(_)
        ));
        assert!(layout.bpf_dir().join("netd_shared").is_dir());
        ops.mount("configfs", "none", "/config", &[]).unwrap();
        assert!(matches!(
            ops.mkdir("/config/sdcardfs/extensions/1055", None, None, None)
                .unwrap(),
            Effect::NoOp(_)
        ));
        ops.add_unmounted_root("/dev/cpuctl", CGROUP_REASON);
        assert!(matches!(
            ops.write("/dev/cpuctl/top-app/cpu.shares", "1024").unwrap(),
            Effect::NoOp(_)
        ));
        assert!(!layout.runtime.join("dev/cpuctl").exists());
        assert!(matches!(
            ops.copy("/proc/cmdline", "/dev/urandom").unwrap(),
            Effect::NoOp(_)
        ));
        ops.remove("/data/misc/x", false).unwrap();
        assert!(!layout.data.join("data/misc/x").exists());
    }
}
