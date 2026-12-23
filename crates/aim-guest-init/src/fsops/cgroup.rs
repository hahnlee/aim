//! The cgroup v1 hierarchies' files.

use super::*;

pub(super) fn errno_text(errno: i32) -> std::io::Error {
    std::io::Error::from_raw_os_error(errno)
}

/// Legacy cgroup v1 controllers init.rc still addresses although the
/// image's `cgroups.json` no longer declares them.
pub const LEGACY_CGROUP_ROOTS: &[&str] = &["/dev/memcg", "/dev/stune"];

pub const CGROUP_REASON: &str =
    "cgroup v1 controllers are answered unsupported (ADR 0012 appendix)";

pub(super) type FsResult = Result<Effect, String>;

impl FsOps {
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
    pub(super) fn record_cgroup_files(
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
    pub(super) fn cgroup_of(&self, resolved: &Resolved) -> Option<(Controller, PathBuf)> {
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
    pub(super) fn write_cgroup(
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
            let populated = cgroup_v1::Hierarchy::open(root)
                .and_then(|hierarchy| hierarchy.membership())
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
    pub(super) fn remove_cgroup(
        &self,
        resolved: &Resolved,
        root: &Path,
        directory: bool,
    ) -> FsResult {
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
        let tasks = cgroup_v1::Hierarchy::open(root)
            .and_then(|hierarchy| hierarchy.membership())
            .map(|text| cgroup_v1::Membership::parse(&text).names(&group))
            .unwrap_or(false);
        if resolved.host == root || tasks || !cgroup_v1::children(&resolved.host).is_empty() {
            return Err(failed(cgroup_v1::EBUSY));
        }
        if self.apply {
            aim_storage::kernfs::remove_group(&resolved.host)
                .map_err(|e| format!("{verb}() failed: {e}"))?;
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

    pub(super) fn cgroup_noop(&self, verb: &str, guest: &str) -> Option<Effect> {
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
}
