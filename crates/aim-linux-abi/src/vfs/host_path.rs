//! From a host path or descriptor back to the guest's name.

use super::resolve::Walk;
use super::*;

/// One inverse namespace view for a generated procfs read. Host aliases are
/// resolved once per view; a later read observes mount and symlink changes.
pub(crate) struct HostPathView {
    pub(super) visible: Arc<Visible>,
    pub(super) root: &'static Path,
    canonical_mounts: std::cell::OnceCell<Vec<(String, PathBuf)>>,
    canonical_root: std::cell::OnceCell<Cow<'static, Path>>,
}

/// The visible mounts of a mount table, by guest and host path.
pub(super) struct Visible {
    pub(super) mounts: Vec<(String, PathBuf)>,
    /// Those whose host path is not canonical when the table is first
    /// seen (an alias through a symlink, or not there yet): each view
    /// resolves them again. A canonical one stays so (`canonical_host`).
    pub(super) aliases: Vec<(String, PathBuf)>,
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
                let all: Vec<_> = mounts
                    .iter()
                    .enumerate()
                    .filter(|(index, _)| mounts.visible(*index))
                    .map(|(_, m)| (m.guest.clone(), m.host.clone()))
                    .collect();
                let aliases = all
                    .iter()
                    .filter(|(_, host)| canonical_host(host).as_deref() != Some(host.as_path()))
                    .cloned()
                    .collect();
                let current = Arc::new(Visible {
                    mounts: all,
                    aliases,
                });
                *visible = Some((mounts.generation(), current.clone()));
                current
            }
        };
        drop(visible);
        Some(Self {
            visible: current,
            root: &v.root,
            canonical_mounts: std::cell::OnceCell::new(),
            canonical_root: std::cell::OnceCell::new(),
        })
    }

    /// The visible mounts, by their host path and its canonical form.
    fn mounts(&self) -> impl Iterator<Item = (&str, &Path)> {
        let canonical = self.canonical_mounts.get_or_init(|| {
            self.visible
                .aliases
                .iter()
                .filter_map(|(guest, path)| {
                    canonical_host(path).map(|path| (guest.clone(), path.into_owned()))
                })
                .collect()
        });
        self.visible
            .mounts
            .iter()
            .chain(canonical)
            .map(|(guest, host)| (guest.as_str(), host.as_path()))
    }

    /// The guest path of a file opened through the mount at `mount`; as
    /// [`Self::guest_path`] once that no longer shows it.
    fn guest_path_through(&self, host: &Path, mount: &str) -> Option<String> {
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
        let root = self
            .canonical_root
            .get_or_init(|| canonical_host(self.root).unwrap_or(Cow::Borrowed(self.root)));
        let mounts = || self.mounts();
        let alias = (root.as_os_str() != self.root.as_os_str()).then_some(("/", root.as_ref()));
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

/// Darwin can confirm an already canonical mount in one lookup. Only
/// accept an exact match. Aliases and incomplete replies still use realpath.
pub(super) fn host_path_is_canonical(path: &Path) -> bool {
    let Ok(name) = CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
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
    // SAFETY: plain integer fields, a NUL-terminated name and a sized local buffer.
    let mut reply: Reply = unsafe { std::mem::zeroed() };
    let status = unsafe {
        libc::getattrlist(
            name.as_ptr(),
            (&raw mut attrs).cast(),
            (&raw mut reply).cast(),
            size_of::<Reply>(),
            libc::FSOPT_REPORT_FULLSIZE,
        )
    };
    let len = reply.path.attr_length as usize;
    status == 0
        && (reply.size as usize) <= size_of::<Reply>()
        && reply.path.attr_dataoffset as usize == size_of::<libc::attrreference_t>()
        && (reply.size as usize) >= std::mem::offset_of!(Reply, bytes) + len
        && reply.bytes.get(..len) == Some(name.as_bytes_with_nul())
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
pub(super) fn guest_path_of_fd(fd: i32) -> Result<(String, bool), Errno> {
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
