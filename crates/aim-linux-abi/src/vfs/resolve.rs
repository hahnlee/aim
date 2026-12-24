//! Resolving a guest path component by component.

use super::fuse_mounts::relative_route;
use super::host_path::guest_path_of_fd;
use super::*;

pub struct Resolved {
    pub host: CString,
    pub guest: String,
    pub area: Area,
    /// Whether the walk passed an encrypted directory whose key is present
    /// that holds it, so that it is not locked (fscrypt, [`dir_lock`]).
    pub unlocked: bool,
}

impl Resolved {
    /// Whether the guest may not modify this path (the image under a path
    /// map): writes fail with EROFS.
    pub fn read_only(&self) -> bool {
        self.area == Area::Image && vfs().mapped
    }

    /// Reuse a walk's non-symlink lstat only on the read-only system
    /// volume. A read-only bind may have writable backing elsewhere.
    pub(crate) fn image_stat(&self) -> Option<libc::stat> {
        if !self.read_only() {
            return None;
        }
        let dev = vfs().read_only_stat.as_ref()?.st_dev;
        let host = OsStr::from_bytes(self.host.as_bytes());
        // An alias outside the image could be retargeted to another inode.
        strip_host_prefix(Path::new(host), root())?;
        let stat = image_node(host)?.1?;
        (stat.st_dev == dev && matches!(stat.st_mode & libc::S_IFMT, libc::S_IFREG | libc::S_IFDIR))
            .then_some(stat)
    }
}

/// Prove a path needs no canonicalization without following aliases, magic
/// links or mutable mounts. A read-only final inode alone is insufficient.
pub(crate) fn canonical_image_path(
    path: &str,
    search: impl FnMut(&str, Option<&libc::stat>) -> bool,
) -> bool {
    vfs().mapped
        && vfs()
            .read_only_stat
            .as_ref()
            .is_some_and(|st| image_walk(path, st.st_dev, search))
}

pub(super) fn image_walk(
    path: &str,
    dev: i32,
    mut search: impl FnMut(&str, Option<&libc::stat>) -> bool,
) -> bool {
    if !path.starts_with('/') || !path.is_ascii() {
        return false;
    }
    let mut parent = "/";
    let mut known = None;
    for part in path[1..].split('/') {
        if matches!(part, "" | "." | "..") || !search(parent, known.as_ref()) {
            return false;
        }
        let end = parent.len().max(1) + usize::from(parent != "/") + part.len();
        let prefix = &path[..end];
        let (host, area) = lookup(prefix);
        if area != Area::Image || host != root().join(&prefix[1..]) || fuse_route(prefix).is_some()
        {
            return false;
        }
        let (_, Some(stat)) = link_target(&host, area) else {
            return false;
        };
        if stat.st_dev != dev {
            return false;
        }
        let kind = stat.st_mode & libc::S_IFMT;
        if end == path.len() {
            return matches!(kind, libc::S_IFREG | libc::S_IFDIR)
                && guest_path_of_host(&host).as_deref() == Some(path);
        }
        if kind != libc::S_IFDIR {
            return false;
        }
        known = Some(stat);
        parent = prefix;
    }
    false
}

#[derive(Clone)]
pub(super) enum LinkTarget {
    Owned(Vec<u8>),
    Image(Arc<[u8]>),
}

impl std::ops::Deref for LinkTarget {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        match self {
            Self::Owned(bytes) => bytes,
            Self::Image(bytes) => bytes,
        }
    }
}

/// [`link_target`]'s answers for the read-only image (a symlink's target,
/// else the lstat of what is there), which never change: resolving walks
/// every component, and the image's paths are the most walked.
type ImageNode = (Option<LinkTarget>, Option<libc::stat>);

static IMAGE_LINKS: RwLock<Option<HashMap<OsString, ImageNode>>> = RwLock::new(None);

const IMAGE_LINKS_MAX: usize = 1 << 14;

pub(super) fn image_node(host: &OsStr) -> Option<ImageNode> {
    IMAGE_LINKS.read().as_ref()?.get(host).cloned()
}

/// Borrow the caller's buffer for short paths. Never truncate long names
/// or accept embedded NULs.
pub(crate) fn host_name<'a>(path: &Path, buf: &'a mut [u8]) -> Option<Cow<'a, std::ffi::CStr>> {
    let bytes = path.as_os_str().as_bytes();
    if bytes.len() >= buf.len() {
        return CString::new(bytes).ok().map(Cow::Owned);
    }
    buf[..bytes.len()].copy_from_slice(bytes);
    buf[bytes.len()] = 0;
    std::ffi::CStr::from_bytes_with_nul(&buf[..=bytes.len()])
        .ok()
        .map(Cow::Borrowed)
}

/// The target of `host` if it is a symlink, else (where an lstat found it)
/// its stat: a walk's check of the directory it is then needs no stat of
/// its own.
pub(super) fn link_target(host: &Path, area: Area) -> ImageNode {
    let cache = area == Area::Image && vfs().mapped;
    let node = |host: &Path| {
        let mut buf = [0; 256];
        let Some(name) = host_name(host, &mut buf) else {
            return (None, None);
        };
        let mut stat: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::lstat(name.as_ptr(), &mut stat) } < 0 {
            return (None, None);
        }
        if stat.st_mode & libc::S_IFMT != libc::S_IFLNK {
            return (None, Some(stat));
        }
        let target = std::fs::read_link(host).ok().map(|path| {
            let bytes = path.into_os_string().into_vec();
            if cache {
                LinkTarget::Image(bytes.into())
            } else {
                LinkTarget::Owned(bytes)
            }
        });
        (target, None)
    };
    if !cache {
        return node(host);
    }
    if let Some(known) = image_node(host.as_os_str()) {
        return known;
    }
    let known = node(host);
    let mut links = IMAGE_LINKS.write();
    let map = links.get_or_insert_with(HashMap::new);
    if map.len() >= IMAGE_LINKS_MAX {
        map.clear();
    }
    map.insert(host.as_os_str().to_owned(), known.clone());
    known
}

/// Resolve a guest path relative to a Linux dirfd into a host path.
pub fn resolve(dirfd: i32, path: &[u8], follow_last: bool) -> Result<Resolved, Errno> {
    let follow = follow_last || slashed(path);
    let resolved = resolve_inner(dirfd, path, follow, false, false, None, |_, _| Ok(()))?;
    directory_if_slashed(path, &resolved, None)?;
    Ok(resolved)
}

/// Whether `path` ends in `/`: its last component is a directory's, a
/// symlink's to one too (`LOOKUP_FOLLOW | LOOKUP_DIRECTORY`).
pub(crate) fn slashed(path: &[u8]) -> bool {
    path.ends_with(b"/")
}

/// ENOTDIR for a [`slashed`] path to something else, by its host stat if the
/// walk took one.
fn directory_if_slashed(
    path: &[u8],
    resolved: &Resolved,
    stat: Option<&libc::stat>,
) -> Result<(), Errno> {
    if !slashed(path) {
        return Ok(());
    }
    let mode = match stat {
        Some(stat) => stat.st_mode,
        None => {
            crate::sys::fs::stat_resolved(resolved, true)
                .map_err(|error| -error as Errno)?
                .st_mode
        }
    };
    if mode & libc::S_IFMT != libc::S_IFDIR {
        return Err(errno::ENOTDIR);
    }
    Ok(())
}

/// Resolve from the actual cwd/dirfd and check each searched directory, including
/// directories visited before a symlink or dot-dot changes the resolved path.
/// `check` gets the directory's path by its host names, as [`lookup`] maps
/// it ([`visible`] gives the guest's).
pub fn resolve_checked(
    dirfd: i32,
    path: &[u8],
    follow_last: bool,
    check: impl FnMut(&str, Option<&libc::stat>) -> Result<(), Errno>,
) -> Result<Resolved, Errno> {
    let follow = follow_last || slashed(path);
    let resolved = resolve_inner(dirfd, path, follow, true, false, None, check)?;
    directory_if_slashed(path, &resolved, None)?;
    Ok(resolved)
}

/// [`resolve_checked`] of an entry to be removed or renamed, whose directory
/// alone is looked up (`filename_parentat`): what a trailing `/` means is the
/// caller's.
pub fn resolve_checked_entry(
    dirfd: i32,
    path: &[u8],
    check: impl FnMut(&str, Option<&libc::stat>) -> Result<(), Errno>,
) -> Result<Resolved, Errno> {
    resolve_inner(dirfd, path, false, true, false, None, check)
}

/// The last non-link lstat on a writable mount, for an immediate metadata
/// query only. Image paths have their own volume checks in `image_stat`.
pub(crate) fn resolve_for_stat(
    dirfd: i32,
    path: &[u8],
    follow_last: bool,
    check: impl FnMut(&str, Option<&libc::stat>) -> Result<(), Errno>,
) -> Result<(Resolved, Option<libc::stat>), Errno> {
    resolve_for_open(dirfd, path, follow_last, check, &mut |_| {})
}

/// Sample the searched directory before the final writable inode lookup.
/// A link may restart the walk, so only the last sample can be used.
pub(crate) fn resolve_for_open(
    dirfd: i32,
    path: &[u8],
    follow_last: bool,
    check: impl FnMut(&str, Option<&libc::stat>) -> Result<(), Errno>,
    before: &mut dyn FnMut(Option<&libc::stat>),
) -> Result<(Resolved, Option<libc::stat>), Errno> {
    let mut stat = None;
    let resolved = resolve_inner(
        dirfd,
        path,
        follow_last || slashed(path),
        true,
        false,
        Some((&mut stat, before)),
        check,
    )?;
    directory_if_slashed(path, &resolved, stat.as_ref())?;
    Ok((resolved, stat))
}

/// [`resolve_checked`] of a path whose last component may be created: in a
/// locked directory (fscrypt) that is ENOKEY, unless it names an entry.
pub fn resolve_checked_new(
    dirfd: i32,
    path: &[u8],
    follow_last: bool,
    check: impl FnMut(&str, Option<&libc::stat>) -> Result<(), Errno>,
) -> Result<Resolved, Errno> {
    resolve_inner(dirfd, path, follow_last, true, true, None, check)
}

/// The lock (fscrypt) of the directory with the guest path `dir` (by its
/// host names). Nothing off the data filesystem
/// ([`off_data`](crate::sys::fscrypt::off_data)) or below an encrypted
/// directory whose key is present is locked: `unlocked` keeps the host
/// path of the last such directory a walk passed, so that the directories
/// below it are not asked.
/// `stat` is the directory's host lstat where the walk took one. Returns
/// the lock and host path only when names need translation.
fn dir_lock(
    dir: &str,
    host: &mut PathBuf,
    unlocked: &mut Option<PathBuf>,
    stat: Option<&libc::stat>,
) -> Result<Option<(Lock, CString)>, Errno> {
    let area = lookup_into(dir, host);
    if unlocked.as_ref().is_some_and(|root| host.starts_with(root))
        || crate::sys::fscrypt::off_data(host, area)?
    {
        return Ok(None);
    }
    let mut buf = [0; 256];
    let path = host_name(host, &mut buf).ok_or(errno::EINVAL)?;
    match crate::sys::fscrypt::path_lock(&path, stat)? {
        lock @ Lock::Locked(..) => Ok(Some((lock, path.into_owned()))),
        Lock::Unlocked => {
            *unlocked = Some(std::mem::take(host));
            Ok(None)
        }
        Lock::Plain => Ok(None),
    }
}

/// The components a walk has passed: as the guest names them and, once a
/// locked directory's no-key name stands for an entry (fscrypt), as the
/// host does.
pub(super) struct Walk {
    pub(super) guest: String,
    pub(super) host: Option<String>,
    /// The host path of the last encrypted directory passed whose key is
    /// present ([`dir_lock`]).
    unlocked: Option<PathBuf>,
    lock_path: PathBuf,
}

impl Walk {
    pub(super) fn root(path_len: usize) -> Self {
        let mut guest = String::with_capacity(path_len + 1);
        guest.push('/');
        Self {
            guest,
            host: None,
            unlocked: None,
            lock_path: PathBuf::new(),
        }
    }

    /// The walk that passed `dir`, a path of host names, naming its
    /// components as the guest does ([`visible`]).
    pub(super) fn of(dir: &str, locking: bool, suffix_len: usize) -> Result<Self, Errno> {
        let mut walk = Self::root(dir.len() + suffix_len);
        for name in dir.split('/').filter(|name| !name.is_empty()) {
            let name = name.as_bytes();
            if locking && let Some((lock, _)) = walk.lock(None)? {
                let shown = crate::sys::fscrypt::guest_name(&lock, name);
                walk.append(&shown, name);
            } else {
                walk.append(name, name);
            }
        }
        Ok(walk)
    }

    pub(super) fn lock(
        &mut self,
        stat: Option<&libc::stat>,
    ) -> Result<Option<(Lock, CString)>, Errno> {
        dir_lock(
            self.host.as_deref().unwrap_or(&self.guest),
            &mut self.lock_path,
            &mut self.unlocked,
            stat,
        )
    }

    /// Keep both prefixes incrementally. They diverge only for no-key names.
    pub(super) fn append(&mut self, shown: &[u8], actual: &[u8]) {
        fn add(path: &mut String, name: &[u8]) {
            if path.len() > 1 {
                path.push('/');
            }
            path.push_str(&String::from_utf8_lossy(name));
        }
        if shown != actual && self.host.is_none() {
            self.host = Some(self.guest.clone());
        }
        if let Some(host) = &mut self.host {
            add(host, actual);
        }
        add(&mut self.guest, shown);
    }

    pub(super) fn push(
        &mut self,
        name: &[u8],
        locking: bool,
        new: bool,
        directory: Option<&libc::stat>,
    ) -> Result<(), Errno> {
        let host = if locking && let Some((lock, dir)) = self.lock(directory)? {
            crate::sys::fscrypt::host_name(&lock, &dir, name, new)?
        } else {
            None
        };
        self.append(name, host.as_deref().unwrap_or(name));
        Ok(())
    }

    pub(super) fn pop(&mut self) {
        fn parent(path: &mut String) {
            path.truncate(path.rfind('/').unwrap().max(1));
        }
        parent(&mut self.guest);
        if let Some(host) = &mut self.host {
            parent(host);
        }
    }
    pub(super) fn clear(&mut self) {
        self.guest.truncate(1);
        self.host = None;
    }
    fn finish(self, host: PathBuf, area: Area) -> Result<Resolved, Errno> {
        Ok(Resolved {
            unlocked: self
                .unlocked
                .as_ref()
                .is_some_and(|root| host.starts_with(root)),
            host: host_cstring(host)?,
            guest: self.guest,
            area,
        })
    }

    // Select a component's FUSE route and backing path from one mount
    // snapshot. Encrypted names and host devices have distinct routing rules.
    pub(super) fn component(&self, host: &mut PathBuf) -> Result<Area, FuseRoute> {
        let guest = self.guest.as_str();
        if self.host.is_some() || HOST_DEVICES.contains(&guest) || guest.starts_with("/dev/pts/") {
            if let Some(route) = fuse_route(guest) {
                return Err(route);
            }
            return Ok(lookup_into(self.host_path(), host));
        }
        let mounts = vfs().mounts.read();
        let mount = holder(&mounts, guest);
        if let Some(route) = mount.and_then(|(m, rest)| relative_route(m, rest)) {
            return Err(route);
        }
        host.clear();
        Ok(mounted_path(guest, host, mount))
    }

    fn host_path(&self) -> &str {
        self.host.as_deref().unwrap_or(&self.guest)
    }
}

pub(super) fn host_cstring(path: PathBuf) -> Result<CString, Errno> {
    CString::new(path.into_os_string().into_vec()).map_err(|_| errno::EINVAL)
}

fn resolve_inner(
    dirfd: i32,
    path: &[u8],
    follow_last: bool,
    relative_base: bool,
    new: bool,
    mut last: Option<(&mut Option<libc::stat>, &mut dyn FnMut(Option<&libc::stat>))>,
    mut check: impl FnMut(&str, Option<&libc::stat>) -> Result<(), Errno>,
) -> Result<Resolved, Errno> {
    refresh_fuse_mounts()?;
    if path.is_empty() {
        return Err(errno::ENOENT);
    }
    let locking = crate::sys::fscrypt::locking()?;
    let data_device = crate::sys::fscrypt::data_device()?;
    fn parts(path: &[u8]) -> impl DoubleEndedIterator<Item = &[u8]> {
        path.split(|&b| b == b'/').filter(|part| !part.is_empty())
    }
    // Keep one buffer and a cursor per active link. A nested link runs
    // before the unconsumed suffix of its parent.
    let mut pending: Vec<(LinkTarget, usize)> = Vec::new();
    let mut base = String::new();
    // A checked walk relative to a directory fd starts where that
    // directory's path, by host names, leaves it: it is walked once.
    let mut done = if path[0] == b'/' {
        Walk::root(path.len())
    } else {
        let (dir, host_names) = if dirfd == LINUX_AT_FDCWD {
            cwd_path()?
        } else {
            guest_path_of_fd(dirfd)?
        };
        if !relative_base {
            base = if host_names { visible(dir)? } else { dir };
            Walk::root(base.len() + path.len())
        } else if host_names {
            Walk::of(&dir, locking, path.len())?
        } else {
            let mut walk = Walk::root(dir.len() + path.len());
            for part in parts(dir.as_bytes()) {
                walk.push(part, locking, false, None)?;
            }
            walk
        }
    };
    let mut input = parts(base.as_bytes()).chain(parts(path)).peekable();
    let mut host = PathBuf::with_capacity(root().as_os_str().len() + done.guest.capacity());
    let mut links = 0;
    let mut fuse_walk = None;
    // The host lstat of the walk's last component, where one was taken;
    // for a checked walk's start, its directory's (on the image, kept).
    let mut known = if relative_base {
        let area = lookup_into(done.host_path(), &mut host);
        link_target(&host, area).1
    } else {
        None
    };
    loop {
        let depth = pending.len();
        let (c, exhausted) = if let Some((target, pos)) = pending.last_mut() {
            let start = *pos;
            while *pos < target.len() && target[*pos] != b'/' {
                *pos += 1;
            }
            let part = &target[start..*pos];
            while target.get(*pos) == Some(&b'/') {
                *pos += 1;
            }
            if part.is_empty() {
                if *pos == target.len() {
                    pending.pop();
                }
                continue;
            }
            (part, *pos == target.len())
        } else if let Some(part) = input.next() {
            (part, false)
        } else {
            break;
        };
        // The checks stat the directory by its host names.
        check(done.host_path(), known.as_ref())?;
        match c {
            b"." => continue,
            b".." => {
                fuse_walk = None;
                known = None;
                done.pop();
                continue;
            }
            _ => {}
        }
        let directory = known.take();
        let is_last = depth == usize::from(exhausted) && input.peek().is_none();
        done.push(c, locking, new && is_last, directory.as_ref())?;
        if exhausted {
            pending.pop();
        }
        if is_last && !follow_last {
            break;
        }
        if done.guest == "/proc" || done.guest.starts_with("/proc/") {
            continue;
        }
        let area = match done.component(&mut host) {
            Ok(area) => area,
            Err(route) => {
                let next = match crate::sys::fuse_client::Walk::advance(&route, fuse_walk.as_ref())
                {
                    Ok(next) => next,
                    Err(errno::ENOENT) if is_last => {
                        fuse_walk = None;
                        continue;
                    }
                    Err(error) => return Err(error),
                };
                if next.mode & libc::S_IFMT as u32 != libc::S_IFLNK as u32 {
                    if !is_last && next.mode & libc::S_IFMT as u32 != libc::S_IFDIR as u32 {
                        return Err(errno::ENOTDIR);
                    }
                    fuse_walk = Some(next);
                    continue;
                }
                fuse_walk = None;
                links += 1;
                if links > MAX_SYMLINKS {
                    return Err(errno::ELOOP);
                }
                done.pop();
                let target = crate::sys::fuse_client::readlink_node(&route, next.node())?;
                if target.first() == Some(&b'/') {
                    done.clear();
                }
                pending.push((LinkTarget::Owned(target), 0));
                continue;
            }
        };
        fuse_walk = None;
        if is_last
            && area == Area::Writable
            && let Some((_, before)) = &mut last
        {
            before(directory.as_ref());
        }
        // Below an encrypted directory whose key is present nothing is locked
        // ([`dir_lock`]). A directory whose lock the walk asks for is looked up
        // each time: another may be at its path.
        let unlocked = !locking
            || done
                .unlocked
                .as_ref()
                .is_some_and(|root| host.starts_with(root));
        let device = data_device.filter(|_| unlocked);
        let parent = directory.map(|directory| (directory.st_dev, directory.st_ino));
        let on = match (parent, device) {
            _ if is_last || area != Area::Writable => None,
            (Some(parent), Some(device)) if parent.0 == device => Some((parent, device)),
            _ => dev_root()
                .and_then(|(root, device)| {
                    let rest = host.as_os_str().as_bytes().strip_prefix(root)?;
                    match rest.first() {
                        // The root of the mount: its host path is the mount's.
                        None => Some(((device, 0), device)),
                        Some(b'/') => parent.zip(Some(device)),
                        Some(_) => None,
                    }
                })
                .or(parent.zip(device)),
        };
        let (target, stat) = match on {
            Some((parent, device)) => {
                crate::sys::attrs::walked_directory(&host, parent, device, || {
                    link_target(&host, area)
                })
            }
            None => link_target(&host, area),
        };
        let Some(target) = target else {
            if is_last {
                if area == Area::Writable
                    && let Some((out, _)) = last
                {
                    *out = stat;
                }
                return done.finish(host, area);
            }
            known = stat;
            continue;
        };
        let mut target = target;
        // Nor is a symlink off the data filesystem locked.
        if !unlocked && !crate::sys::fscrypt::off_data(&host, area)? {
            let mut buf = [0; 256];
            let link = host_name(&host, &mut buf).ok_or(errno::EINVAL)?;
            let bytes = match target {
                LinkTarget::Owned(bytes) => bytes,
                LinkTarget::Image(bytes) => bytes.to_vec(),
            };
            target = LinkTarget::Owned(crate::sys::fscrypt::link_target(&link, bytes)?);
        }
        links += 1;
        if links > MAX_SYMLINKS {
            return Err(errno::ELOOP);
        }
        done.pop();
        if target.first() == Some(&b'/') {
            done.clear();
        }
        pending.push((target, 0));
    }
    let area = lookup_into(done.host_path(), &mut host);
    done.finish(host, area)
}
