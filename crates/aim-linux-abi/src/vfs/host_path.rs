//! From a host path or descriptor back to the guest's name.

use std::ffi::CStr;

use super::resolve::Walk;
use super::*;

/// One inverse namespace view for a generated procfs read; a later read
/// observes mount changes.
pub(crate) struct HostPathView {
    visible: Arc<Visible>,
    root: &'static Path,
}

/// The visible mounts of a mount table.
struct Visible {
    /// By guest and host path, each whose host path is not canonical (an
    /// alias through a symlink) also by the canonical one. A mount stays on
    /// the directory it was made on, so they are resolved once per table.
    mounts: Vec<(String, PathBuf)>,
    /// The root's canonical path, when it is another.
    root: Option<PathBuf>,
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
                let mut all: Vec<_> = mounts
                    .iter()
                    .enumerate()
                    .filter(|(index, _)| mounts.visible(*index))
                    .map(|(_, m)| (m.guest.clone(), m.host.clone()))
                    .collect();
                let aliases: Vec<_> = all
                    .iter()
                    .filter_map(|(guest, host)| Some((guest.clone(), other_name(host)?)))
                    .collect();
                all.extend(aliases);
                let current = Arc::new(Visible {
                    mounts: all,
                    root: other_name(&v.root),
                });
                *visible = Some((mounts.generation(), current.clone()));
                current
            }
        };
        drop(visible);
        Some(Self {
            visible: current,
            root: &v.root,
        })
    }

    /// The visible mounts, by their host path and its canonical form.
    fn mounts(&self) -> impl Iterator<Item = (&str, &Path)> {
        self.visible
            .mounts
            .iter()
            .map(|(guest, host)| (guest.as_str(), host.as_path()))
    }

    /// The guest path of a file opened through the mount at `mount`; as
    /// [`Self::guest_path`] once that no longer shows it.
    pub(super) fn guest_path_through(&self, host: &Path, mount: &str) -> Option<String> {
        self.mounts()
            .filter(|(guest, _)| *guest == mount)
            .find_map(|(guest, prefix)| Some(join(guest, strip_host_prefix(host, prefix)?)))
            .or_else(|| self.guest_path(host))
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
        // The implicit root competes with bind aliases of the same host tree;
        // a later alias cannot rename ordinary paths already rooted at `/`.
        let mounts = || self.mounts();
        let alias = self.visible.root.as_deref().map(|root| ("/", root));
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
        Some(join(guest, rest))
    }
}

fn join(mount: &str, rest: &Path) -> String {
    if rest.as_os_str().is_empty() {
        mount.to_owned()
    } else {
        format!("{}/{}", mount.trim_end_matches('/'), rest.display())
    }
}

/// The canonical path of the file `ask` (getattrlist or fgetattrlist) asks
/// about, in one lookup; None also for an incomplete reply.
fn full_path(
    ask: impl FnOnce(*mut libc::c_void, *mut libc::c_void, usize, u32) -> i32,
) -> Option<PathBuf> {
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
    // SAFETY: plain integer fields.
    let mut reply: Reply = unsafe { std::mem::zeroed() };
    let status = ask(
        (&raw mut attrs).cast(),
        (&raw mut reply).cast(),
        size_of::<Reply>(),
        libc::FSOPT_REPORT_FULLSIZE,
    );
    let len = reply.path.attr_length as usize;
    let whole = status == 0
        && (reply.size as usize) <= size_of::<Reply>()
        && reply.path.attr_dataoffset as usize == size_of::<libc::attrreference_t>()
        && (reply.size as usize) >= std::mem::offset_of!(Reply, bytes) + len;
    let path = CStr::from_bytes_with_nul(reply.bytes.get(..len)?).ok()?;
    whole.then(|| OsStr::from_bytes(path.to_bytes()).into())
}

fn full_path_at(name: &CStr) -> Option<PathBuf> {
    // SAFETY: a NUL-terminated name, and `full_path`'s sized buffer.
    full_path(|attrs, reply, size, options| unsafe {
        libc::getattrlist(name.as_ptr(), attrs, reply, size, options)
    })
}

/// Host path of open file `fd`, also when the name it was last reached by
/// is gone, which F_GETPATH refuses: another name it has, or its last.
pub(crate) fn last_path(fd: i32) -> Option<PathBuf> {
    // SAFETY: `full_path`'s sized buffer.
    full_path(|attrs, reply, size, options| unsafe {
        libc::fgetattrlist(fd, attrs, reply, size, options)
    })
}

/// Whether the directory that Darwin names `path`, of this device and
/// inode, was removed: Darwin names it still, by a path where another
/// directory may be now.
pub(crate) fn removed(path: &Path, dev: u64, ino: u64) -> bool {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(path).map_or(true, |there| (there.dev(), there.ino()) != (dev, ino))
}

/// Darwin can confirm an already canonical mount in one lookup. Only
/// accept an exact match. Aliases and incomplete replies still use realpath.
pub(super) fn host_path_is_canonical(path: &Path) -> bool {
    CString::new(path.as_os_str().as_bytes()).is_ok_and(|name| {
        full_path_at(&name).is_some_and(|full| full.as_os_str() == path.as_os_str())
    })
}

/// Host path of the process's host working directory, and whether it was
/// removed.
pub(super) fn working_directory() -> Option<(PathBuf, bool)> {
    use std::os::unix::fs::MetadataExt;
    let path = full_path_at(c".")?;
    let own = std::fs::metadata(".").ok()?;
    let removed = removed(&path, own.dev(), own.ino());
    Some((path, removed))
}

/// The canonical form of a mount's host path that is not canonical itself.
/// Of one that is not there yet, the part that is gets resolved: what makes
/// the rest makes directories.
fn other_name(path: &Path) -> Option<PathBuf> {
    let canonical = path
        .ancestors()
        .find_map(|there| Some(canonical_host(there)?.join(path.strip_prefix(there).ok()?)))?;
    (canonical != path).then_some(canonical)
}

/// The canonical form of a mount's host path. A path that was already
/// canonical stays so and is resolved once per process; one through a
/// symlink is resolved again each time, so a retargeted alias is seen.
pub(super) fn canonical_host(path: &Path) -> Option<Cow<'_, Path>> {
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

/// Guest path of a host path `fd` is open on.
pub(crate) fn guest_path_of_opened(fd: i32, host: &Path) -> Option<String> {
    let view = HostPathView::capture()?;
    match crate::sys::fdtab::path_mount(fd) {
        Some(mount) => view.guest_path_through(host, &mount),
        None => view.guest_path(host),
    }
}

/// Guest path of an open directory fd, and whether it is by host names
/// (one the host knows it by, which [`visible`] maps), not as the guest
/// names it already (a FUSE file's, a synthesized directory's).
pub(crate) fn guest_path_of_fd(fd: i32) -> Result<(String, bool), Errno> {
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
        guest_path_of_opened(fd, host).unwrap_or_else(|| host.display().to_string()),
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
