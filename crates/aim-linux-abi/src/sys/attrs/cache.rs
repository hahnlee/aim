//! Records of inodes and directory entries kept in memory.

use super::*;

/// An inode's attributes as last read, valid while its ctime is (every
/// attribute change updates it, in any process), or on the data filesystem
/// while its generation is, as each entry made in a directory and each
/// write to a file moves the ctime.
pub(super) struct Known {
    pub(super) ctime: (i64, i64),
    pub(super) generation: Option<u32>,
    pub(super) guest: Option<Attr>,
    pub(super) original: Option<Attr>,
}

impl Known {
    fn holds(&self, st: &libc::stat) -> bool {
        self.ctime == (st.st_ctime, st.st_ctime_nsec)
            || self.generation.is_some() && self.generation == generation(st)
    }

    /// For [`InodeState::remember`]: per attribute its ids in a word and 16
    /// bits of mode and presence.
    pub(super) fn pack(&self) -> [u64; 5] {
        let ids = |a: Option<Attr>| {
            let a = a.unwrap_or_default();
            u64::from(a.uid.unwrap_or(0)) | u64::from(a.gid.unwrap_or(0)) << 32
        };
        let bits = |a: Option<Attr>| {
            a.map_or(0, |a| {
                u64::from(a.mode.unwrap_or(0) & 0o7777)
                    | (a.uid.is_some() as u64) << 12
                    | (a.gid.is_some() as u64) << 13
                    | (a.mode.is_some() as u64) << 14
                    | 1 << 15
            })
        };
        [
            self.ctime.0 as u64,
            self.ctime.1 as u64 | u64::from(self.generation.unwrap_or(0)) << 32,
            ids(self.guest),
            ids(self.original),
            bits(self.guest) | bits(self.original) << 16 | (self.generation.is_some() as u64) << 32,
        ]
    }

    pub(super) fn unpack([seconds, rest, guest, original, bits]: [u64; 5]) -> Known {
        let attr = |ids: u64, bits: u64| {
            (bits & 1 << 15 != 0).then(|| Attr {
                uid: (bits & 1 << 12 != 0).then_some(ids as u32),
                gid: (bits & 1 << 13 != 0).then_some((ids >> 32) as u32),
                mode: (bits & 1 << 14 != 0).then_some(bits as u32 & 0o7777),
            })
        };
        Known {
            ctime: (seconds as i64, i64::from(rest as u32)),
            generation: (bits & 1 << 32 != 0).then_some((rest >> 32) as u32),
            guest: attr(guest, bits),
            original: attr(original, bits >> 16),
        }
    }
}

/// Reading an attribute costs about 15 µs on the development Mac, 10 to 30
/// times a stat, so each process keeps what it read, by (dev, ino), and a
/// fork child starts with its parent's (an app with what zygote read). The
/// runtime's processes share it through [`InodeState::remember`], so an exec
/// need not read again what another process did.
pub(super) static INODES: Mutex<Option<HashMap<(i32, u64), Known>>> = Mutex::new(None);

const INODES_MAX: usize = 1 << 16;

/// Fork: the attributes read so far. They stay valid in the child as they
/// do here, while the inode's ctime is unchanged.
/// One inode in the fork state: dev, ino, ctime seconds and nanoseconds,
/// a presence byte (guest 1, original 2), then both attributes encoded.
const RECORD: usize = 4 + 8 + 8 + 8 + 1 + 20 + 20;

pub(in crate::sys) fn fork_save(w: &mut crate::sys::fork_state::Writer) {
    let inodes = INODES.lock().unwrap();
    let mut b = Vec::with_capacity(inodes.as_ref().map_or(0, |m| m.len()) * RECORD);
    for (&(dev, ino), k) in inodes.iter().flatten() {
        b.extend_from_slice(&dev.to_le_bytes());
        b.extend_from_slice(&ino.to_le_bytes());
        b.extend_from_slice(&k.ctime.0.to_le_bytes());
        b.extend_from_slice(&k.ctime.1.to_le_bytes());
        b.push(k.guest.is_some() as u8 | (k.original.is_some() as u8) << 1);
        b.extend_from_slice(&encode(k.guest.unwrap_or_default()));
        b.extend_from_slice(&encode(k.original.unwrap_or_default()));
    }
    w.bytes(&b);
}

pub(in crate::sys) fn fork_restore(r: &mut crate::sys::fork_state::Reader) {
    let b = r.bytes();
    let word = |b: &[u8]| i64::from_le_bytes(b.try_into().unwrap());
    let known: HashMap<_, _> = b
        .chunks_exact(RECORD)
        .map(|b| {
            let present = b[28];
            let attr = |bit: u8, at: usize| {
                (present & bit != 0).then(|| decode(&b[at..at + 20]).unwrap_or_default())
            };
            let key = (
                i32::from_le_bytes(b[..4].try_into().unwrap()),
                word(&b[4..12]) as u64,
            );
            let k = Known {
                ctime: (word(&b[12..20]), word(&b[20..28])),
                generation: None,
                guest: attr(1, 29),
                original: attr(2, 49),
            };
            (key, k)
        })
        .collect();
    *INODES.lock().unwrap() = (!known.is_empty()).then_some(known);
}

pub(super) fn cached_inode(st: &libc::stat) -> Option<(Option<Attr>, Option<Attr>)> {
    if let Some(k) = INODES
        .lock()
        .unwrap()
        .as_ref()
        .and_then(|inodes| inodes.get(&(st.st_dev, st.st_ino)))
        && k.holds(st)
    {
        return Some((k.guest, k.original));
    }
    let k = Known::unpack(inode_state().ok()?.remembered(st.st_dev, st.st_ino)?);
    if !k.holds(st) {
        return None;
    }
    let attrs = (k.guest, k.original);
    keep(st, k);
    Some(attrs)
}

/// The generation of `st`, if it is a directory of the data filesystem or of
/// the one the guest's `/dev` is on.
pub(in crate::sys) fn directory_generation(st: &libc::stat) -> Option<u32> {
    if st.st_mode & libc::S_IFMT != libc::S_IFDIR
        || crate::sys::fscrypt::data_device() != Ok(Some(st.st_dev))
            && vfs::dev_root().is_none_or(|(_, device)| device != st.st_dev)
    {
        return None;
    }
    Some(inode_state().ok()?.directory_generation(st.st_ino))
}

/// The generation of `st`'s owner and mode, if one is counted.
pub(super) fn generation(st: &libc::stat) -> Option<u32> {
    if st.st_mode & libc::S_IFMT != libc::S_IFREG {
        return directory_generation(st);
    }
    if crate::sys::fscrypt::data_device() != Ok(Some(st.st_dev)) {
        return None;
    }
    Some(inode_state().ok()?.file_generation(st.st_ino))
}

/// The guest owner or mode of `st`'s inode changed.
pub(super) fn attributes_changed(st: &libc::stat) {
    match st.st_mode & libc::S_IFMT {
        libc::S_IFDIR => directory_changed(st.st_ino),
        libc::S_IFREG => {
            if let Ok(state) = inode_state() {
                state.file_changed(st.st_ino);
            }
        }
        _ => {}
    }
}

/// The guest renamed or removed directory `inode`, or changed its owner,
/// mode or encryption policy.
pub(in crate::sys) fn directory_changed(inode: u64) {
    if let Ok(state) = inode_state() {
        state.directory_changed(inode);
    }
}

/// Directories of the data filesystem and `/dev` by host path, as a walk last
/// passed them: Linux's dentries. One is good while the walk came through the same
/// parent and the directory's generation stands; the owner and mode its
/// stat leads to ([`cached_inode`]) then stand too. A directory the host
/// removes behind the guest's back is the operation's own to miss.
struct Dentry {
    parent: (i32, u64),
    stat: libc::stat,
    pub(super) generation: u32,
}

static DENTRIES: parking_lot::RwLock<Option<HashMap<std::ffi::OsString, Dentry>>> =
    parking_lot::RwLock::new(None);

/// The directory at `host`, in directory `parent`, on host device `device`;
/// else what `lookup` finds there, kept if it is one. The stat's times,
/// links and size may be old.
pub(crate) fn walked_directory<T>(
    host: &std::path::Path,
    parent: (i32, u64),
    device: i32,
    lookup: impl FnOnce() -> (Option<T>, Option<libc::stat>),
) -> (Option<T>, Option<libc::stat>) {
    let Ok(state) = inode_state() else {
        return lookup();
    };
    if let Some(known) = DENTRIES
        .read()
        .as_ref()
        .and_then(|map| map.get(host.as_os_str()))
        .filter(|known| known.parent == parent)
        && known.generation == state.directory_generation(known.stat.st_ino)
    {
        return (None, Some(known.stat));
    }
    let changes = state.directory_changes();
    let found = lookup();
    if let (None, Some(stat)) = &found
        && stat.st_mode & libc::S_IFMT == libc::S_IFDIR
        && stat.st_dev == device
    {
        let generation = state.directory_generation(stat.st_ino);
        if state.directory_changes() == changes {
            let mut dentries = DENTRIES.write();
            let map = dentries.get_or_insert_with(HashMap::new);
            if map.len() >= INODES_MAX {
                map.clear();
            }
            map.insert(
                host.as_os_str().to_owned(),
                Dentry {
                    parent,
                    stat: *stat,
                    generation,
                },
            );
        }
    }
    found
}

/// Read-only files created by a host service often have neither owner
/// attribute. One bounded list can spare two failed reads. Fall back to
/// the individual queries if the list is too long or unavailable.
pub(super) fn lacks_owner_attrs(path: &CStr) -> bool {
    let mut names = [0u8; 128];
    // SAFETY: NUL-terminated host path, local buffer, same link policy as get.
    let n = unsafe {
        libc::listxattr(
            path.as_ptr(),
            names.as_mut_ptr().cast(),
            names.len(),
            libc::XATTR_NOFOLLOW,
        )
    };
    n >= 0
        && (n as usize) < names.len()
        && names[..n as usize]
            .split(|&b| b == 0)
            .all(|name| name != GUEST.to_bytes() && name != INODE.to_bytes())
}

/// The guest and original attributes of `host`, whose stat is `st`.
fn inode_attrs(host: Host, st: &libc::stat) -> (Option<Attr>, Option<Attr>) {
    if let Some(attrs) = cached_inode(st) {
        return attrs;
    }
    let generation = generation(st);
    let (guest, original) = if vfs::on_read_only_root(st.st_dev) {
        (
            None,
            vfs::image_attributes(st)
                .map(decode_original)
                .unwrap_or_else(|| original(host)),
        )
    } else if let Host::Path(path) = host
        && st.st_mode & (libc::S_IFMT | 0o222) == libc::S_IFREG
        && lacks_owner_attrs(path)
    {
        (None, None)
    } else if let Some(guest) = guest_attr(host) {
        (Some(guest), None)
    } else {
        (None, original(host))
    };
    remember(st, generation, guest, original);
    (guest, original)
}

/// Keeps the attributes of the inode `st` describes ([`INODES`]).
pub(super) fn remember(
    st: &libc::stat,
    generation: Option<u32>,
    guest: Option<Attr>,
    original: Option<Attr>,
) {
    let known = Known {
        ctime: (st.st_ctime, st.st_ctime_nsec),
        generation,
        guest,
        original,
    };
    if let Ok(state) = inode_state() {
        state.remember(st.st_dev, st.st_ino, known.pack());
    }
    keep(st, known);
}

fn keep(st: &libc::stat, known: Known) {
    let mut inodes = INODES.lock().unwrap();
    let map = inodes.get_or_insert_with(HashMap::new);
    if map.len() >= INODES_MAX {
        map.clear();
    }
    map.insert((st.st_dev, st.st_ino), known);
}

/// The recorded owner and mode of `host`, whose stat is `st` (None where
/// nobody recorded one); `guest` names it for the table.
fn lookup_stat(host: Host, guest: impl FnOnce() -> String, st: &libc::stat) -> Attr {
    if !recording() {
        return Attr::default();
    }
    if st.st_mode & libc::S_IFMT == libc::S_IFCHR {
        let device = table_lookup_key(device_key(st, &mut [0; 96]));
        if device != Attr::default() {
            return device;
        }
    }
    effective_attr(st, inode_attrs(host, st), guest)
}

pub(super) fn effective_attr<S: AsRef<str>>(
    st: &libc::stat,
    (inode, original): (Option<Attr>, Option<Attr>),
    guest: impl FnOnce() -> S,
) -> Attr {
    if let Some(a) = inode {
        return a;
    }
    // chown and chmod answer EROFS on the image before recording anything,
    // so its files have their original attributes and no table entry.
    if vfs::on_read_only_root(st.st_dev) {
        return original.unwrap_or_default();
    }
    let a = table_lookup(guest().as_ref());
    if a.complete() {
        return a;
    }
    original.map_or(a, |o| a.over(o))
}

/// The recorded owner and mode of `host`.
#[cfg(test)]
pub fn lookup(host: Host, guest: impl FnOnce() -> String) -> Attr {
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: host path or fd, local buffer.
    let got = unsafe {
        match host {
            Host::Image(p) | Host::Path(p) => libc::lstat(p.as_ptr(), &mut st),
            Host::Fd(fd) => libc::fstat(fd, &mut st),
        }
    };
    if got < 0 {
        return Attr::default();
    }
    lookup_stat(host, guest, &st)
}

/// Apply the guest view to `st`, a host stat of `host`. The host owner is
/// never the guest's.
pub fn apply(host: Host, guest: impl FnOnce() -> String, st: &mut libc::stat) {
    apply_attr(lookup_stat(host, guest, st), st);
}

pub(super) fn apply_attr(a: Attr, st: &mut libc::stat) {
    st.st_uid = a.uid.unwrap_or(0);
    st.st_gid = a.gid.unwrap_or(0);
    if let Some(m) = a.mode {
        st.st_mode = (st.st_mode & libc::S_IFMT) | (m as u16 & 0o7777);
    }
    // A symlink has every permission, whatever the umask it was made under.
    if st.st_mode & libc::S_IFMT == libc::S_IFLNK {
        st.st_mode |= 0o777;
    }
}

/// Whether guest ownership and modes are recorded (under a path map).
pub fn recording() -> bool {
    vfs::runtime_dir().is_some()
}
