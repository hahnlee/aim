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

mod fuse_mounts;
mod host_path;
mod mount_changes;
mod mount_points;
mod namespace;
mod resolve;
mod setup;

use fuse_mounts::Mount;
pub use fuse_mounts::{
    FuseRoute, add_fuse_mount, bind_mount_recursive, cgroup, cgroup_v1_hierarchies, fuse_route,
    kernel_fs_root, refresh_fuse_mounts, set_mount_propagation,
};
pub(crate) use fuse_mounts::{OpenMount, mount_point, open_mount};
#[cfg(test)]
use fuse_mounts::{bind_mount, fuse_table, fuse_table_lock, lock_mount_table, replace_fuse_table};
pub use host_path::guest_path_of_host;
pub(crate) use host_path::{
    HostPathView, guest_path_of_fd, guest_path_of_opened, last_path, removed, visible,
};
#[cfg(test)]
use host_path::{canonical_host, host_path_is_canonical};
pub use mount_changes::{
    add_mount, detach_mount, fs_path, fstype, load_own_mounts, mount_has_children, move_mount,
    own_mounts_text, remount_fuse, remove_mount,
};
pub(crate) use mount_changes::{fork_mounts_text, publish_fork_mounts, publish_fork_namespace};
pub(crate) use mount_points::data_pending;
pub use mount_points::{
    MountPoint, is_mountpoint, mount_points, namespace_mount_points, opened_in_mount, same_mount,
    writable_hosts,
};
pub(crate) use namespace::publish_process_namespace;
#[cfg(test)]
use namespace::refresh_namespace_after;
pub use namespace::{mount_namespace_id, private_mount_namespace};
pub(crate) use resolve::slashed;
pub use resolve::{Resolved, resolve, resolve_checked, resolve_checked_entry, resolve_checked_new};
pub(crate) use resolve::{canonical_image_path, host_name, resolve_for_open, resolve_for_stat};
#[cfg(test)]
use resolve::{host_cstring, image_node, image_walk, link_target};
use setup::vfs;
pub(crate) use setup::{
    dev_root, enter_init_namespace, image_attributes, image_root_stat, inherit_fork_namespace,
};
pub use setup::{
    init, initialized, on_read_only_root, read_only_root, root, runtime_dir, standalone_runtime,
    use_runtime,
};

pub const LINUX_AT_FDCWD: i32 = -100;
const MAX_SYMLINKS: usize = 40;

/// Guest device nodes served by a host one ([`host_device`]).
pub const HOST_DEVICES: &[&str] = &[
    "/dev/null",
    "/dev/zero",
    "/dev/random",
    "/dev/urandom",
    "/dev/hw_random",
    "/dev/tty",
    "/dev/ptmx",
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
    cwd: Mutex<Cwd>,
}

/// The working directory (`fs->pwd`).
struct Cwd {
    /// Its guest path as it was entered.
    guest: String,
    /// Whether it is the process's host working directory, which follows a
    /// rename and passes to a fork child and through an exec; else it is a
    /// directory of the layer's own, or `/`.
    host: bool,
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

/// Guest path of the working directory; ENOENT once it is removed.
pub fn cwd() -> Result<String, Errno> {
    match cwd_path()? {
        (path, true) => visible(path),
        (path, false) => Ok(path),
    }
}

/// [`cwd`], and whether it is by host names, as [`guest_path_of_fd`]'s.
fn cwd_path() -> Result<(String, bool), Errno> {
    match cwd_state() {
        (_, true, true) => Err(errno::ENOENT),
        (path, host, _) => Ok((path, host)),
    }
}

/// The path of the working directory by host names, whether it is the
/// process's host working directory, and whether it is removed.
fn cwd_state() -> (String, bool, bool) {
    let cwd = vfs().cwd.lock().unwrap();
    if !cwd.host {
        return (cwd.guest.clone(), false, false);
    }
    let Some((host, removed)) = host_path::working_directory() else {
        return (cwd.guest.clone(), true, true);
    };
    let mount = mount_point(&cwd.guest);
    let path = HostPathView::capture().and_then(|view| match mount {
        Some(mount) => view.guest_path_through(&host, &mount),
        None => view.guest_path(&host),
    });
    let path = path.unwrap_or_else(|| host.display().to_string());
    (path, true, removed)
}

/// What `/proc/self/cwd` shows (d_path).
pub fn cwd_link() -> String {
    match cwd_state() {
        (path, _, true) => path + " (deleted)",
        (path, true, _) => visible(path.clone()).unwrap_or(path),
        (path, ..) => path,
    }
}

/// The working directory for a fork child or an exec, whose host working
/// directory is this process's: its name, and whether that is it.
pub fn kept_cwd() -> (String, bool) {
    let (path, host, _) = cwd_state();
    (path, host)
}

/// Take over what [`kept_cwd`] gave.
pub fn restore_cwd((guest, host): (String, bool)) {
    *vfs().cwd.lock().unwrap() = Cwd { guest, host };
}

/// Make guest directory `guest` the working directory. `enter` makes it the
/// host's; None for one of the layer's own.
pub fn set_cwd(guest: String, enter: Option<impl FnOnce() -> i32>) -> Result<(), Errno> {
    let mut cwd = vfs().cwd.lock().unwrap();
    let host = enter.is_some() && guest != "/";
    if enter.is_some_and(|enter| enter() < 0) {
        return Err(errno::last());
    }
    *cwd = Cwd { guest, host };
    Ok(())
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
    if let Some(device) = host_device(guest) {
        host.push(device);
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
