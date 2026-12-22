//! Guest ownership and modes (`docs/guest-init-contract.md` section 6).
//!
//! The host cannot chown to Android ids, so a guest's (and init's)
//! `chown`/`chmod` results and the owner of a file it creates are kept on
//! the host inode itself, in the `dev.aim.guest-inode` attribute. A stat
//! reads one attribute of the file it stats, whichever mount reached it (a
//! bind shows its source's owner; a stub in a process's own tmpfs is
//! another inode), and the owner lives as long as the file, across boots.
//! The attribute moves with a rename and is shared by hard links.
//!
//! Paths with no writable host inode (the read-only image, which init
//! `chown`s and `chmod`s, and synthesized `/proc` and `/sys` entries) are
//! recorded in the runtime's shared append-only ownership journal.
//! Each reader applies new records in order, field by field.
//!
//! Precedence: the guest attribute (its unrecorded fields are root's and
//! the host permission bits); without one, the table, then an image file's
//! original owner and mode (the `dev.aim.android-inode` attribute
//! android-image-extract writes), then root:root with the host permission
//! bits. Without a path map nothing is recorded.

use super::cred::{CAP_DAC_OVERRIDE, CAP_DAC_READ_SEARCH};
use std::collections::HashMap;
use std::ffi::CStr;
use std::sync::{
    Mutex, OnceLock,
    atomic::{AtomicU32, AtomicU64, Ordering},
};

use crate::vfs;

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct Attr {
    pub uid: Option<u32>,
    pub gid: Option<u32>,
    pub mode: Option<u32>,
}

impl Attr {
    /// `self`'s recorded fields over `base`'s.
    fn over(self, base: Attr) -> Attr {
        Attr {
            uid: self.uid.or(base.uid),
            gid: self.gid.or(base.gid),
            mode: self.mode.or(base.mode),
        }
    }

    fn complete(&self) -> bool {
        self.uid.is_some() && self.gid.is_some() && self.mode.is_some()
    }
}

/// The host inode of a stat or a change.
#[derive(Clone, Copy)]
pub enum Host<'a> {
    /// A file of the read-only image, which carries no guest attribute.
    Image(&'a CStr),
    /// A path, not following a final symlink.
    Path(&'a CStr),
    Fd(i32),
}

const GUEST: &CStr = c"dev.aim.guest-inode";
const INODE: &CStr = c"dev.aim.android-inode";

/// `dev.aim.guest-inode`: "DAGI", version 1, a presence byte (uid 1, gid 2,
/// mode 4), two zero bytes, then uid, gid and mode as little-endian words;
/// 20 bytes. guest-init writes the same (its `guest_inode.rs`).
fn encode(a: Attr) -> [u8; 20] {
    let mut b = [0u8; 20];
    b[..5].copy_from_slice(b"DAGI\x01");
    for (i, (bit, v)) in [(1, a.uid), (2, a.gid), (4, a.mode)]
        .into_iter()
        .enumerate()
    {
        if let Some(v) = v {
            b[5] |= bit;
            b[8 + 4 * i..12 + 4 * i].copy_from_slice(&v.to_le_bytes());
        }
    }
    b
}

fn decode(b: &[u8]) -> Option<Attr> {
    if b.len() != 20 || &b[..5] != b"DAGI\x01" || b[5] & !7 != 0 {
        return None;
    }
    let field = |bit: u8, o: usize| {
        (b[5] & bit != 0).then(|| u32::from_le_bytes(b[o..o + 4].try_into().unwrap()))
    };
    Some(Attr {
        uid: field(1, 8),
        gid: field(2, 12),
        mode: field(4, 16).map(|m| m & 0o7777),
    })
}

/// Reads attribute `name` of `host` into `b`: the length read, if any.
pub(super) fn get(host: Host, name: &CStr, b: &mut [u8]) -> Option<usize> {
    // SAFETY: host path or fd, local buffer.
    let n = unsafe {
        match host {
            Host::Image(p) | Host::Path(p) => libc::getxattr(
                p.as_ptr(),
                name.as_ptr(),
                b.as_mut_ptr().cast(),
                b.len(),
                0,
                libc::XATTR_NOFOLLOW,
            ),
            Host::Fd(fd) => {
                libc::fgetxattr(fd, name.as_ptr(), b.as_mut_ptr().cast(), b.len(), 0, 0)
            }
        }
    };
    (n >= 0).then_some(n as usize)
}

fn guest_attr(host: Host) -> Option<Attr> {
    if matches!(host, Host::Image(_)) {
        return None;
    }
    let mut b = [0u8; 20];
    let n = get(host, GUEST, &mut b)?;
    decode(&b[..n])
}

/// The owner and mode an image file had in the original image
/// (`tools/android-image-extract/src/inode_metadata.rs`).
fn original(host: Host) -> Option<Attr> {
    let mut b = [0u8; 20];
    let n = get(host, INODE, &mut b)?;
    decode_original(&b[..n])
}

/// "DARI", version 1, then uid, gid and mode as little-endian words.
fn decode_original(b: &[u8]) -> Option<Attr> {
    if b.len() != 20 || &b[..8] != b"DARI\x01\0\0\0" {
        return None;
    }
    let word = |o: usize| u32::from_le_bytes(b[o..o + 4].try_into().unwrap());
    Some(Attr {
        uid: Some(word(8)),
        gid: Some(word(12)),
        mode: Some(word(16) & 0o7777),
    })
}

/// Stores `a`'s recorded fields over the guest attribute of `host`.
fn set_guest(host: Host, stat: &libc::stat, a: Attr) -> Result<bool, crate::errno::Errno> {
    // A pinned fd under the inode lock can reuse the guest xattr read
    // for permission checks. Never merge original or path-table defaults.
    let known = match host {
        Host::Fd(_) => cached_inode(stat).and_then(|(guest, _)| guest),
        _ => None,
    };
    let known = known.or_else(|| guest_attr(host));
    let new = a.over(known.unwrap_or_default());
    // A chmod to the recorded mode: the host's own moved the ctime.
    if a.uid.is_none() && a.gid.is_none() && known == Some(new) && matches!(host, Host::Fd(_)) {
        let generation = directory_generation(stat);
        remember(&host_stat(host)?, generation, known, None);
        return Ok(true);
    }
    store_guest(host, stat, new)
}

/// Stores `a` as the guest attribute of `host`, inode `stat`. The caller
/// holds the inode lock, which every guest attribute writer takes, so the
/// ctime the store leaves is `a`'s and later lookups need not read it.
fn store_guest(host: Host, stat: &libc::stat, a: Attr) -> Result<bool, crate::errno::Errno> {
    if !set(host, GUEST, &encode(a))? {
        return Ok(false);
    }
    // The inode lock keeps other writers out: this one's generation is the
    // attribute's.
    if stat.st_mode & libc::S_IFMT == libc::S_IFDIR {
        directory_changed(stat.st_ino);
    }
    let generation = directory_generation(stat);
    // A path can name another inode by now.
    if let Ok(stored) = host_stat(host)
        && (stored.st_dev, stored.st_ino) == (stat.st_dev, stat.st_ino)
    {
        remember(&stored, generation, Some(a), None);
    }
    Ok(true)
}

/// Stores the private attribute `name` of `host`, a writable host inode,
/// adding owner write for the change where the host mode lacks it: false
/// where the inode cannot carry it.
pub(super) fn set(host: Host, name: &CStr, b: &[u8]) -> Result<bool, crate::errno::Errno> {
    change(host, || unsafe {
        match host {
            Host::Path(p) => libc::setxattr(
                p.as_ptr(),
                name.as_ptr(),
                b.as_ptr().cast(),
                b.len(),
                0,
                libc::XATTR_NOFOLLOW,
            ),
            Host::Fd(fd) => libc::fsetxattr(fd, name.as_ptr(), b.as_ptr().cast(), b.len(), 0, 0),
            Host::Image(_) => unreachable!(),
        }
    })
}

/// Removes the private attribute `name` of `host`, as [`set`] stores it.
pub(super) fn remove(host: Host, name: &CStr) -> Result<bool, crate::errno::Errno> {
    let result = change(host, || unsafe {
        match host {
            Host::Path(p) => libc::removexattr(p.as_ptr(), name.as_ptr(), libc::XATTR_NOFOLLOW),
            Host::Fd(fd) => libc::fremovexattr(fd, name.as_ptr(), 0),
            Host::Image(_) => unreachable!(),
        }
    });
    match result {
        Err(error) if error == crate::errno::ENODATA => Ok(true),
        result => result,
    }
}

fn change(host: Host, call: impl Fn() -> i32) -> Result<bool, crate::errno::Errno> {
    if matches!(host, Host::Image(_)) {
        return Ok(false);
    }
    let set = || {
        let result = call();
        if result == 0 {
            Ok(())
        } else {
            Err(crate::errno::last())
        }
    };
    let error = match set() {
        Ok(()) => return Ok(true),
        Err(error) => error,
    };
    if matches!(error, crate::errno::EROFS | 95) {
        return Ok(false);
    }
    if !matches!(error, crate::errno::EACCES | crate::errno::EPERM) {
        return Err(error);
    }
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    let chmod = |mode| unsafe {
        match host {
            Host::Path(p) => libc::chmod(p.as_ptr(), mode),
            Host::Fd(fd) => libc::fchmod(fd, mode),
            Host::Image(_) => unreachable!(),
        }
    };
    let got = unsafe {
        match host {
            Host::Path(p) => libc::lstat(p.as_ptr(), &mut st),
            Host::Fd(fd) => libc::fstat(fd, &mut st),
            Host::Image(_) => unreachable!(),
        }
    };
    if got < 0 {
        return Err(crate::errno::last());
    }
    if st.st_mode & libc::S_IFMT == libc::S_IFLNK {
        return Ok(false);
    }
    if error == crate::errno::EPERM {
        return Err(error);
    }
    let mode = st.st_mode & 0o7777;
    if chmod(mode | 0o200) < 0 {
        return Err(crate::errno::last());
    }
    let result = set();
    if chmod(mode) < 0 {
        return Err(crate::errno::last());
    }
    result.map(|()| true)
}

#[derive(Default)]
struct Table {
    consumed: usize,
    // The process-wide InodeState pins the immutable published prefix.
    map: HashMap<&'static str, Attr>,
}

static TABLE: std::sync::LazyLock<Mutex<Table>> = std::sync::LazyLock::new(Mutex::default);

#[cfg(test)]
pub(crate) fn tests_parse(text: &str) -> usize {
    parse(text).len()
}

#[cfg(test)]
fn parse(text: &str) -> HashMap<&str, Attr> {
    let mut map = HashMap::new();
    apply_lines(&mut map, text);
    map
}

fn apply_lines<'a>(map: &mut HashMap<&'a str, Attr>, text: &'a str) {
    for line in text.lines() {
        let mut fields = line.split('\t');
        let [Some(path), Some(uid), Some(gid), Some(mode), None] =
            std::array::from_fn(|_| fields.next())
        else {
            continue;
        };
        let e = map.entry(path.trim_end_matches('/')).or_default();
        if let Ok(v) = uid.parse() {
            e.uid = Some(v);
        }
        if let Ok(v) = gid.parse() {
            e.gid = Some(v);
        }
        if let Ok(v) = u32::from_str_radix(mode, 8) {
            e.mode = Some(v);
        }
    }
}

/// The table's attributes of a guest path.
fn table_lookup(guest: &str) -> Attr {
    if !guest.starts_with('/') {
        return Attr::default();
    }
    table_lookup_key(&vfs::attr_key(if guest.len() > 1 {
        guest.trim_end_matches('/')
    } else {
        guest
    }))
}
fn table_lookup_key(key: &str) -> Attr {
    let Ok(state) = inode_state() else {
        return Attr::default();
    };
    let mut table = TABLE.lock().unwrap();
    let bytes = state.attrs();
    if bytes.len() != table.consumed {
        let text = std::str::from_utf8(&bytes[table.consumed..]).expect("UTF-8 ownership records");
        apply_lines(&mut table.map, text);
        table.consumed = bytes.len();
    }
    table.map.get(key).copied().unwrap_or_default()
}

// Darwin devfs does not carry writable guest xattrs. Its allocated character
// inode has a real generation identity; a reused slave number is a new inode.
fn device_key<'a>(st: &libc::stat, buf: &'a mut [u8; 96]) -> &'a str {
    use std::io::Write;
    // Prefix and separators, two 32-bit and three 64-bit decimal fields.
    let mut out = &mut buf[..];
    write!(
        out,
        "/@devfs/{}/{}/{}/{}/{}",
        st.st_dev, st.st_ino, st.st_gen, st.st_birthtime, st.st_birthtime_nsec
    )
    .unwrap();
    let remaining = out.len();
    std::str::from_utf8(&buf[..buf.len() - remaining]).unwrap()
}
/// Only actual PTY allocation creates a devfs owner binding. Other character
/// devices retain their existing inode/xattr/table metadata path.
pub(super) fn allocated_character(host: Host, attributes: Attr) -> Result<(), crate::errno::Errno> {
    if !recording() {
        return Ok(());
    }
    let stat = host_stat(host)?;
    if stat.st_mode & libc::S_IFMT != libc::S_IFCHR {
        return Err(crate::errno::EINVAL);
    }
    lock_current_inode(host, stat, |_| {
        table_record_key(device_key(&stat, &mut [0; 96]), attributes)
    })
}
pub(super) fn character_attributes(host: Host) -> Result<Option<Attr>, crate::errno::Errno> {
    let stat = host_stat(host)?;
    if stat.st_mode & libc::S_IFMT != libc::S_IFCHR {
        return Ok(None);
    }
    let attributes = table_lookup_key(device_key(&stat, &mut [0; 96]));
    Ok((attributes != Attr::default()).then_some(attributes))
}

fn table_record(guest: &str, a: Attr) -> Result<(), crate::errno::Errno> {
    table_record_key(&vfs::attr_key(guest), a)
}
#[cfg(test)]
thread_local! {
    pub(super) static FAIL_ATTRS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}
fn table_record_key(key: &str, a: Attr) -> Result<(), crate::errno::Errno> {
    #[cfg(test)]
    if FAIL_ATTRS.with(|fail| fail.replace(false)) {
        return Err(crate::errno::ENOSPC);
    }
    let attrs = aim_storage::guest_inode::GuestInode {
        uid: a.uid,
        gid: a.gid,
        mode: a.mode,
    };
    inode_state()?
        .append_attrs(key, attrs)
        .map_err(|error| crate::errno::from_darwin(error.raw_os_error().unwrap_or(libc::EIO)))
}

/// An inode's attributes as last read, valid while its ctime is (every
/// attribute change updates it, in any process), or a data directory's
/// while its generation is, as each entry made in it moves its ctime.
struct Known {
    ctime: (i64, i64),
    generation: Option<u32>,
    guest: Option<Attr>,
    original: Option<Attr>,
}

impl Known {
    fn holds(&self, st: &libc::stat) -> bool {
        self.ctime == (st.st_ctime, st.st_ctime_nsec)
            || self.generation.is_some() && self.generation == directory_generation(st)
    }

    /// For [`InodeState::remember`]: per attribute its ids in a word and 16
    /// bits of mode and presence.
    fn pack(&self) -> [u64; 5] {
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

    fn unpack([seconds, rest, guest, original, bits]: [u64; 5]) -> Known {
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
static INODES: Mutex<Option<HashMap<(i32, u64), Known>>> = Mutex::new(None);
const INODES_MAX: usize = 1 << 16;

/// Fork: the attributes read so far. They stay valid in the child as they
/// do here, while the inode's ctime is unchanged.
/// One inode in the fork state: dev, ino, ctime seconds and nanoseconds,
/// a presence byte (guest 1, original 2), then both attributes encoded.
const RECORD: usize = 4 + 8 + 8 + 8 + 1 + 20 + 20;

pub(super) fn fork_save(w: &mut super::fork_state::Writer) {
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

pub(super) fn fork_restore(r: &mut super::fork_state::Reader) {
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

fn cached_inode(st: &libc::stat) -> Option<(Option<Attr>, Option<Attr>)> {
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
pub(super) fn directory_generation(st: &libc::stat) -> Option<u32> {
    if st.st_mode & libc::S_IFMT != libc::S_IFDIR
        || super::fscrypt::data_device() != Ok(Some(st.st_dev))
            && vfs::dev_root().is_none_or(|(_, device)| device != st.st_dev)
    {
        return None;
    }
    Some(inode_state().ok()?.directory_generation(st.st_ino))
}

/// The guest renamed or removed directory `inode`, or changed its owner,
/// mode or encryption policy.
pub(super) fn directory_changed(inode: u64) {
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
    generation: u32,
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
fn lacks_owner_attrs(path: &CStr) -> bool {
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
    let generation = directory_generation(st);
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
fn remember(st: &libc::stat, generation: Option<u32>, guest: Option<Attr>, original: Option<Attr>) {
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

fn effective_attr<S: AsRef<str>>(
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

fn apply_attr(a: Attr, st: &mut libc::stat) {
    st.st_uid = a.uid.unwrap_or(0);
    st.st_gid = a.gid.unwrap_or(0);
    if let Some(m) = a.mode {
        st.st_mode = (st.st_mode & libc::S_IFMT) | (m as u16 & 0o7777);
    }
}

/// Whether guest ownership and modes are recorded (under a path map).
pub fn recording() -> bool {
    vfs::runtime_dir().is_some()
}

thread_local! {
    static HELD_INODE_LOCKS: std::cell::RefCell<Vec<(i32,u64)>> = const { std::cell::RefCell::new(Vec::new()) };
}

pub(super) fn host_stat(host: Host) -> Result<libc::stat, crate::errno::Errno> {
    let mut stat: libc::stat = unsafe { std::mem::zeroed() };
    let result = unsafe {
        match host {
            Host::Fd(fd) => libc::fstat(fd, &mut stat),
            Host::Path(path) | Host::Image(path) => libc::lstat(path.as_ptr(), &mut stat),
        }
    };
    if result < 0 {
        Err(crate::errno::last())
    } else {
        Ok(stat)
    }
}

/// Serialize metadata on the actual inode across guest processes and bind aliases.
/// Same-thread nested recording shares the already-held lock.
pub fn with_inode_lock<T>(
    host: Host,
    stat: &libc::stat,
    action: impl FnOnce() -> Result<T, crate::errno::Errno>,
) -> Result<T, crate::errno::Errno> {
    if !recording() {
        return action();
    }
    let key = (stat.st_dev, stat.st_ino);
    let actual = host_stat(host)?;
    if (actual.st_dev, actual.st_ino) != key {
        return Err(crate::errno::from_darwin(libc::ESTALE));
    }
    lock_current_inode(host, actual, |_| action())
}

/// A pinned descriptor needs only one identity lookup before locking.
/// Use the fresh stat from lock acquisition for permission checks.
pub(super) fn with_fd_stat<T>(
    fd: i32,
    action: impl FnOnce(libc::stat) -> Result<T, crate::errno::Errno>,
) -> Result<T, crate::errno::Errno> {
    let host = Host::Fd(fd);
    let stat = host_stat(host)?;
    if !recording() {
        return action(stat);
    }
    lock_current_inode(host, stat, action)
}

/// The caller just inspected this host inode with recording enabled.
/// Revalidate after waiting for the lock, when the path may have changed.
fn lock_current_inode<T>(
    host: Host,
    initial: libc::stat,
    action: impl FnOnce(libc::stat) -> Result<T, crate::errno::Errno>,
) -> Result<T, crate::errno::Errno> {
    let key = (initial.st_dev, initial.st_ino);
    if HELD_INODE_LOCKS.with(|held| held.borrow().contains(&key)) {
        return action(initial);
    }
    let _own = super::fork::spawn::own_fds();
    let _lock = inode_state()?
        .lock(key.0, key.1)
        .map_err(|error| crate::errno::from_darwin(error.raw_os_error().unwrap_or(libc::EIO)))?;
    struct Held((i32, u64));
    impl Drop for Held {
        fn drop(&mut self) {
            HELD_INODE_LOCKS.with(|held| held.borrow_mut().retain(|key| *key != self.0));
        }
    }
    let actual = host_stat(host)?;
    if (actual.st_dev, actual.st_ino) != key {
        return Err(crate::errno::from_darwin(libc::ESTALE));
    }
    HELD_INODE_LOCKS.with(|held| held.borrow_mut().push(key));
    let _held = Held(key);
    action(actual)
}

use aim_storage::kernfs::{Creations, InodeState};

fn inode_state() -> Result<&'static InodeState, crate::errno::Errno> {
    static STATE: OnceLock<InodeState> = OnceLock::new();
    if let Some(state) = STATE.get() {
        return Ok(state);
    }
    let state = InodeState::open(vfs::runtime_dir().ok_or(crate::errno::EIO)?)
        .map_err(|e| crate::errno::from_darwin(e.raw_os_error().unwrap_or(libc::EIO)))?;
    Ok(STATE.get_or_init(|| state))
}

fn creations(stat: &libc::stat) -> Result<&'static Creations, crate::errno::Errno> {
    Ok(inode_state()?.creations(stat.st_dev, stat.st_ino))
}

/// [`with_inode_lock`] on directory `host` for an open that may create an
/// inode in it and publish its metadata, which openers going without the
/// lock see begin ([`Quiet`]).
pub fn with_creation_lock<T>(
    host: Host,
    stat: &libc::stat,
    action: impl FnOnce() -> Result<T, crate::errno::Errno>,
) -> Result<T, crate::errno::Errno> {
    if !recording() {
        return action();
    }
    let creations = creations(stat)?;
    with_inode_lock(host, stat, || {
        struct Ended<'a>(&'a AtomicU32);
        impl Drop for Ended<'_> {
            fn drop(&mut self) {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
        }
        creations.begun.fetch_add(1, Ordering::SeqCst);
        let _ended = Ended(&creations.ended);
        action()
    })
}

/// No creation in progress in a directory ([`with_creation_lock`]) when it
/// was taken: what is opened there until [`Quiet::kept`] says none began
/// since has its metadata published, as under the directory's lock.
pub struct Quiet {
    creations: &'static Creations,
    begun: u32,
}

impl Quiet {
    /// Directory `stat`'s, if none of its creations is in progress.
    pub fn of(stat: &libc::stat) -> Option<Quiet> {
        let creations = creations(stat).ok()?;
        // Ended first: begun can only have caught up with it.
        let ended = creations.ended.load(Ordering::SeqCst);
        let begun = creations.begun.load(Ordering::SeqCst);
        (begun == ended).then_some(Quiet { creations, begun })
    }

    /// Whether no creation began since: none can have ended either.
    pub fn kept(&self) -> bool {
        std::sync::atomic::fence(Ordering::SeqCst);
        self.creations.begun.load(Ordering::SeqCst) == self.begun
    }
}

/// Record a guest chown/chmod of `host` (only under a path map): on the
/// inode, or in the table when it cannot carry the attribute.
pub fn record_checked(
    host: Host,
    guest: impl FnOnce() -> String,
    a: Attr,
) -> Result<(), crate::errno::Errno> {
    if !recording() {
        return Ok(());
    }
    record_inode(host, host_stat(host)?, guest, a, true)
}

/// A pinned fd retains its identity and file type across chmod and chown.
/// A path can change underneath us, so look it up again as usual.
pub(super) fn record_mutation(
    host: Host,
    stat: &libc::stat,
    guest: impl FnOnce() -> String,
    change: Attr,
) -> Result<(), crate::errno::Errno> {
    if !matches!(host, Host::Fd(_)) {
        return record_checked(host, guest, change);
    }
    if !recording() {
        return Ok(());
    }
    record_inode(host, *stat, guest, change, true)
}

/// [`record_checked`]: `a` over what the inode has recorded, or with
/// `merge` false, as all it has (a new inode has nothing to keep).
fn record_inode(
    host: Host,
    stat: libc::stat,
    guest: impl FnOnce() -> String,
    a: Attr,
    merge: bool,
) -> Result<(), crate::errno::Errno> {
    // Only a mode that may gain S_ISUID or S_ISGID ends the modes [`written`]
    // keeps: it reads a kept one with either bit again itself.
    let privileged = stat.st_mode & libc::S_IFMT == libc::S_IFREG
        && a.mode.is_some_and(|mode| mode & 0o6000 != 0);
    let epoch = mode_epoch()?;
    let result = lock_current_inode(host, stat, |current| {
        if stat.st_mode & libc::S_IFMT == libc::S_IFCHR {
            let mut buf = [0; 96];
            let key = device_key(&stat, &mut buf);
            let previous = table_lookup_key(key);
            if previous != Attr::default() {
                return table_record_key(key, a.over(previous));
            }
        }
        let stored = if merge {
            set_guest(host, &current, a)?
        } else {
            store_guest(host, &current, a)?
        };
        if stored {
            return Ok(());
        }
        table_record(&guest(), a)
    });
    if privileged {
        epoch.fetch_add(1, Ordering::Release);
    }
    result
}

pub fn record(host: Host, guest: impl FnOnce() -> String, a: Attr) {
    if let Err(error) = record_checked(host, guest, a) {
        eprintln!("guest inode metadata recording failed: errno={error}");
    }
}

fn mode_epoch() -> Result<&'static AtomicU64, crate::errno::Errno> {
    Ok(inode_state()?.epoch())
}
static WRITE_MODES: [AtomicU64; super::fdtab::SLOW_FDS] =
    [const { AtomicU64::new(0) }; super::fdtab::SLOW_FDS];
pub(super) fn forget_write_mode(fd: i32) {
    if let Some(slot) = WRITE_MODES.get(fd as usize) {
        slot.store(0, Ordering::Relaxed);
    }
}
/// Linux file_remove_privs mode rule: a positive write or admitted fallocate on
/// a regular file drops S_ISUID and executable S_ISGID without CAP_FSETID.
/// Zero and failed writes keep them.
pub(super) fn written(fd: i32, result: i64) -> i64 {
    if result <= 0 || !recording() {
        return result;
    }
    let stat = || super::fs::stat_fd_kernel(fd).map_err(|e| (-e) as i32);
    let change = || {
        let epoch = mode_epoch()?.load(Ordering::Acquire) << 16;
        let slot = WRITE_MODES.get(fd as usize);
        let mut cached = slot.map_or(0, |s| s.load(Ordering::Acquire));
        if cached & !0xffff != epoch || cached & 0x8000 == 0 {
            let stat = stat()?;
            let mode = if stat.st_mode & libc::S_IFMT == libc::S_IFREG {
                stat.st_mode & 0o7777
            } else {
                0
            };
            cached = epoch | 0x8000 | mode as u64;
            if let Some(slot) = slot {
                slot.store(cached, Ordering::Release);
            }
        }
        if cached & 0o6000 == 0 || super::cred::capable(4) {
            return Ok(());
        }
        forget_write_mode(fd);
        let initial = host_stat(Host::Fd(fd))?;
        with_inode_lock(Host::Fd(fd), &initial, || {
            let stat = stat()?;
            let mode = stat.st_mode as u32 & 0o7777;
            let clear = 0o4000 | if mode & 0o010 != 0 { 0o2000 } else { 0 };
            if mode & clear == 0 {
                return Ok(());
            }
            record_checked(
                Host::Fd(fd),
                || super::procfs::fd_guest_path(fd).unwrap_or_default(),
                Attr {
                    mode: Some(mode & !clear),
                    ..Default::default()
                },
            )
        })
    };
    change().map(|()| result).unwrap_or_else(|e| -(e as i64))
}

pub const REAL: usize = 0;
pub const EFFECTIVE: usize = 1;
pub const FS: usize = 3;

/// The guest's (uid, gid) of a kind (`REAL`, `EFFECTIVE`, `FS`).
pub fn ids(kind: usize) -> (u32, u32) {
    let id = super::cred::current();
    (id.uid[kind], id.gid[kind])
}

/// Whether nothing exists at a host path (so an O_CREAT would create it).
pub fn absent(host: &CStr) -> bool {
    if !recording() {
        return false;
    }
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: host path, local buffer.
    unsafe { libc::lstat(host.as_ptr(), &mut st) < 0 }
}

/// The guest created `host`: it belongs to the guest's identity, as on
/// Linux, with `mode` where its creator gives one (else the host's), and
/// an inherited S_ISGID (only under a path map). All of it is recorded at
/// once.
pub fn created(
    host: Host,
    guest: impl FnOnce() -> String,
    mode: Option<u32>,
) -> Result<(), crate::errno::Errno> {
    created_with(host, guest, None, |_| mode)
}

/// Use the same child identity for mode derivation, inheritance and the
/// lock's post-acquisition identity check.
pub(super) fn created_with(
    host: Host,
    guest: impl FnOnce() -> String,
    checked_parent: Option<(&CStr, &libc::stat)>,
    mode: impl FnOnce(u16) -> Option<u32>,
) -> Result<(), crate::errno::Errno> {
    if !recording() {
        return Ok(());
    }
    // The checked parent and inode xattr paths need no guest path copy.
    let mut guest = std::cell::LazyCell::new(guest);
    let resolved;
    let mut parent_stat_buf: libc::stat;
    let (parent, parent_stat) = if let Some(pair) = checked_parent {
        pair
    } else {
        let parent_name = guest
            .rsplit_once('/')
            .map(|(parent, _)| if parent.is_empty() { "/" } else { parent })
            .ok_or(crate::errno::EINVAL)?;
        resolved = vfs::resolve(vfs::LINUX_AT_FDCWD, parent_name.as_bytes(), true)?;

        parent_stat_buf = unsafe { std::mem::zeroed() };
        if unsafe { libc::stat(resolved.host.as_ptr(), &mut parent_stat_buf) } < 0 {
            return Err(crate::errno::last());
        }
        apply(
            Host::Path(&resolved.host),
            || resolved.guest.clone(),
            &mut parent_stat_buf,
        );
        (resolved.host.as_c_str(), &parent_stat_buf)
    };
    let child = host_stat(host)?;
    let mut mode = mode(child.st_mode);
    let (uid, mut gid) = ids(FS);
    super::fscrypt::inherit(parent, parent_stat, host, child.st_mode)?;
    if parent_stat.st_mode & libc::S_ISGID != 0 {
        gid = parent_stat.st_gid;
        if child.st_mode & libc::S_IFMT == libc::S_IFDIR {
            mode = Some(mode.unwrap_or(child.st_mode as u32 & 0o7777) | libc::S_ISGID as u32);
        }
    }
    record_inode(
        host,
        child,
        || std::mem::take(&mut *guest),
        Attr {
            uid: Some(uid),
            gid: Some(gid),
            mode,
        },
        false,
    )
}

/// Linux permission check of `mode` bits (R 4, W 2, X 1) for the guest
/// identity against the guest view of a stat.
/// Linux inode_permission using filesystem identity, or access(2)'s chosen identity.
pub fn permits(st: &libc::stat, want: u32, id: &super::cred::Identity, kind: usize) -> bool {
    let mode = st.st_mode as u32;
    let uid = id.uid[kind];
    let bits = if st.st_uid == uid {
        (mode >> 6) & 7
    } else if st.st_gid == id.gid[kind] || id.groups.contains(&st.st_gid) {
        (mode >> 3) & 7
    } else {
        mode & 7
    };
    if bits & want == want {
        return true;
    }
    capability_permits(mode, want, dac_capabilities(id, kind))
}

/// A zero mode asks whether the credentials alone suffice, even on a
/// non-executable regular file. No owner or group can revoke that grant.
pub(super) fn capability_permits(mode: u32, want: u32, capabilities: u64) -> bool {
    let directory = mode & libc::S_IFMT as u32 == libc::S_IFDIR as u32;
    if capabilities & (1 << CAP_DAC_OVERRIDE) != 0
        && (want & 1 == 0 || directory || mode & 0o111 != 0)
    {
        return true;
    }
    capabilities & (1 << CAP_DAC_READ_SEARCH) != 0 && want & 2 == 0 && (want & 1 == 0 || directory)
}

fn dac_capabilities(id: &super::cred::Identity, kind: usize) -> u64 {
    if kind == REAL {
        if id.uid[REAL] == 0 { id.cap_perm } else { 0 }
    } else {
        id.cap_eff
    }
}

/// A resolved prefix has no remaining symlinks. Do not recurse through stat_at.
pub(super) fn path_stat(guest: &str) -> Result<libc::stat, crate::errno::Errno> {
    if vfs::cgroup(guest).is_some() {
        let host = vfs::lookup(guest).0;
        if aim_storage::kernfs::attrs(&host).is_ok() {
            return super::control::stat(&host);
        }
    }
    if let Some(route) = vfs::fuse_route(guest) {
        return super::fuse_client::stat(&route, None, None);
    }
    super::procfs::stat(guest, true).unwrap_or_else(|| host_path_stat(guest, None))
}

/// [`path_stat`], given the host stat of `guest`'s host path where the
/// caller has one (a walk's lstat of a component that is no symlink).
fn host_path_stat(
    guest: &str,
    known: Option<&libc::stat>,
) -> Result<libc::stat, crate::errno::Errno> {
    // The walk already checked this directory's inode and ctime. On a
    // cache hit only the guest mode table may still need a fresh lookup.
    if let Some(mut stat) = known.copied()
        && stat.st_mode & libc::S_IFMT == libc::S_IFDIR
        && let Some(attrs) = cached_inode(&stat)
    {
        let attr = effective_attr(&stat, attrs, || guest);
        apply_attr(attr, &mut stat);
        return Ok(stat);
    }
    let (host, area) = vfs::lookup(guest);
    use std::os::unix::ffi::OsStrExt;
    let host =
        std::ffi::CString::new(host.as_os_str().as_bytes()).map_err(|_| crate::errno::EINVAL)?;
    let mut stat: libc::stat = unsafe { std::mem::zeroed() };
    if let Some(known) = known {
        stat = *known;
    } else if unsafe { libc::stat(host.as_ptr(), &mut stat) } < 0 {
        let error = crate::errno::last();
        // The layer's own device nodes (vfs::HOST_DEVICES, the pty slaves)
        // sit in /dev and /dev/pts, a devtmpfs root's, when no mount
        // provides them.
        if error == crate::errno::ENOENT
            && area == vfs::Area::Image
            && matches!(guest, "/dev" | "/dev/pts")
        {
            stat.st_mode = libc::S_IFDIR | 0o755;
            stat.st_nlink = 2;
            return Ok(stat);
        }
        return Err(error);
    }
    let host = if area == vfs::Area::Image {
        Host::Image(&host)
    } else {
        Host::Path(&host)
    };
    apply(host, || guest.to_owned(), &mut stat);
    Ok(stat)
}

/// Search permission on directory `guest` for `id`; `known` is its host
/// stat where the caller's walk has one.
pub(super) fn search(
    guest: &str,
    id: &super::cred::Identity,
    kind: usize,
    known: Option<&libc::stat>,
) -> Result<(), crate::errno::Errno> {
    search_with(guest, id, kind, || {
        let privileged = capability_permits(libc::S_IFDIR as u32, 1, dac_capabilities(id, kind));
        let known = if known.is_none() && guest == "/" {
            vfs::image_root_stat()
        } else {
            known
        };
        if let Some(stat) = super::procfs::search_stat(guest, known, privileged) {
            return stat;
        }
        // Either capability permits directory search regardless of owner
        // and mode. The walk already established the inode type.
        if let Some(st) = known
            && st.st_mode & libc::S_IFMT == libc::S_IFDIR
            && privileged
        {
            return Ok(*st);
        }
        host_path_stat(guest, known)
    })
}

/// [`search`] of a resolved directory, stat'ed by its host path: a locked
/// directory's guest path has no-key names, which only a walk maps.
pub(super) fn search_resolved(
    r: &vfs::Resolved,
    id: &super::cred::Identity,
    kind: usize,
) -> Result<(), crate::errno::Errno> {
    search_with(&r.guest, id, kind, || {
        super::fs::stat_resolved(r, true).map_err(|error| (-error) as crate::errno::Errno)
    })
}

fn search_with(
    guest: &str,
    id: &super::cred::Identity,
    kind: usize,
    stat: impl FnOnce() -> Result<libc::stat, crate::errno::Errno>,
) -> Result<(), crate::errno::Errno> {
    if !recording() {
        return Ok(());
    }
    // Without default_permissions the original FUSE daemon owns access checks.
    let stat = match vfs::fuse_route(guest) {
        Some(route) if !route.default_permissions => return Ok(()),
        Some(route) => super::fuse_client::stat(&route, None, None)?,
        None => stat()?,
    };
    if stat.st_mode & libc::S_IFMT != libc::S_IFDIR {
        return Err(crate::errno::ENOTDIR);
    }
    if permits(&stat, 1, id, kind) {
        Ok(())
    } else {
        Err(crate::errno::EACCES)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn journal_keys_borrow_the_first_record_and_ignore_bad_field_counts() {
        let text = String::from("/dir/\t1\t2\t755\n/dir\t9\t-\t-\textra\n/dir\t8\t-\n");
        let map = parse(&text);
        let (key, value) = map.get_key_value("/dir").unwrap();
        assert_eq!(key.as_ptr(), text.as_ptr());
        assert_eq!(value.uid, Some(1));
    }

    #[test]
    fn device_key_preserves_full_width_generation_identity() {
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        st.st_dev = i32::MIN;
        st.st_ino = u64::MAX;
        st.st_gen = u32::MAX;
        st.st_birthtime = i64::MIN;
        st.st_birthtime_nsec = i64::MIN;
        assert_eq!(
            device_key(&st, &mut [0; 96]),
            "/@devfs/-2147483648/18446744073709551615/4294967295/-9223372036854775808/-9223372036854775808"
        );
    }

    #[test]
    fn latest_line_wins_field_by_field() {
        let m =
            parse("/dev/socket/logd\t1036\t1036\t666\n/dev/socket/logd\t-\t1000\t-\nbad line\n");
        assert_eq!(
            m["/dev/socket/logd"],
            Attr {
                uid: Some(1036),
                gid: Some(1000),
                mode: Some(0o666)
            }
        );
    }

    #[test]
    fn guest_attribute_round_trips_with_absent_fields() {
        for a in [
            Attr::default(),
            Attr {
                uid: Some(10123),
                gid: None,
                mode: Some(0o4750),
            },
            Attr {
                uid: Some(0),
                gid: Some(u32::MAX - 1),
                mode: None,
            },
        ] {
            assert_eq!(decode(&encode(a)), Some(a));
        }
        let b = encode(Attr {
            uid: Some(1000),
            gid: Some(1001),
            mode: Some(0o771),
        });
        // guest-init's encoding (guest_inode.rs) of the same record.
        assert_eq!(b, *b"DAGI\x01\x07\0\0\xe8\x03\0\0\xe9\x03\0\0\xf9\x01\0\0");
        assert_eq!(decode(&b[..19]), None);
        let mut bad = b;
        bad[5] = 8;
        assert_eq!(decode(&bad), None);
    }

    #[test]
    fn permission_bits() {
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        st.st_mode = libc::S_IFREG | 0o640;
        st.st_uid = 1000;
        st.st_gid = 1001;
        let permits = |stat: &libc::stat, mask, uid, gid| {
            let mut id = super::super::cred::Identity::default();
            id.uid = [uid; 4];
            id.gid = [gid; 4];
            if uid != 0 {
                id.cap_eff = 0;
                id.cap_perm = 0;
            }
            super::permits(stat, mask, &id, FS)
        };
        assert!(permits(&st, 6, 1000, 5));
        assert!(permits(&st, 4, 7, 1001));
        assert!(!permits(&st, 2, 7, 1001));
        assert!(!permits(&st, 4, 7, 7));
        assert!(permits(&st, 6, 0, 0));
        assert!(!permits(&st, 1, 0, 0));
    }

    #[test]
    fn dac_identity_groups_and_capability_execute_rules() {
        let mut stat: libc::stat = unsafe { std::mem::zeroed() };
        stat.st_mode = libc::S_IFREG | 0o040;
        stat.st_uid = 10100;
        stat.st_gid = 10200;
        let mut id = super::super::cred::Identity {
            uid: [10300; 4],
            gid: [10300; 4],
            cap_eff: 0,
            cap_perm: 0,
            ..Default::default()
        };
        assert!(!permits(&stat, 4, &id, FS));
        id.groups.push(10200);
        assert!(permits(&stat, 4, &id, FS));
        id.uid[FS] = 10100;
        assert!(!permits(&stat, 4, &id, FS));
        id.cap_eff = 1 << 1;
        assert!(permits(&stat, 6, &id, FS));
        assert!(!permits(&stat, 1, &id, FS));
        stat.st_mode |= 1;
        assert!(permits(&stat, 1, &id, FS));
        id.cap_eff = 1 << 2;
        stat.st_mode = libc::S_IFREG;
        assert!(permits(&stat, 4, &id, FS));
        assert!(!permits(&stat, 2, &id, FS));
        assert!(!permits(&stat, 1, &id, FS));
        stat.st_mode = libc::S_IFDIR;
        assert!(permits(&stat, 1, &id, FS));
        id.cap_perm = 1 << 1;
        id.uid[REAL] = 10300;
        assert!(!permits(&stat, 2, &id, REAL));
        id.uid[REAL] = 0;
        assert!(permits(&stat, 2, &id, REAL));
    }

    #[test]
    #[ignore = "subprocess helper exercised by inode_lock_serializes_aliases_across_processes"]
    fn inode_lock_child_probe() {
        use std::io::BufRead;
        let mut input = std::io::BufReader::new(std::io::stdin());
        let mut root = String::new();
        let mut map = String::new();
        let mut path = String::new();
        input.read_line(&mut root).unwrap();
        input.read_line(&mut map).unwrap();
        input.read_line(&mut path).unwrap();
        crate::vfs::init(
            std::path::Path::new(root.trim()),
            Some(std::path::Path::new(map.trim())),
        )
        .unwrap();
        let file = std::fs::File::open(path.trim()).unwrap();
        use std::os::fd::AsRawFd;
        let host = Host::Fd(file.as_raw_fd());
        let stat = host_stat(host).unwrap();
        println!("inode-child-ready");
        use std::io::Write as _;
        std::io::stdout().flush().unwrap();
        with_inode_lock(host, &stat, || {
            record_checked(
                host,
                || "/data/inode-child-alias".into(),
                Attr {
                    gid: Some(10777),
                    mode: Some(0o6777),
                    ..Default::default()
                },
            )
        })
        .unwrap();
        println!("inode-child-acquired");
    }

    #[test]
    fn inode_lock_serializes_aliases_across_processes() {
        use std::io::{BufRead, Write};
        use std::os::fd::AsRawFd;
        let (_guard, root) = crate::vfs::test_view();
        let first = root.join("inode-parent-anchor");
        let alias = root.join("inode-child-alias");
        std::fs::write(&first, b"owned").unwrap();
        std::fs::hard_link(&first, &alias).unwrap();
        let file = std::fs::File::open(&first).unwrap();
        let host = Host::Fd(file.as_raw_fd());
        let stat = host_stat(host).unwrap();
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "sys::attrs::tests::inode_lock_child_probe",
                "--ignored",
                "--nocapture",
            ])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        with_inode_lock(host, &stat, || {
            let mut input = child.stdin.take().unwrap();
            writeln!(input, "{}", crate::vfs::root().display()).unwrap();
            writeln!(
                input,
                "{}",
                crate::vfs::runtime_dir()
                    .unwrap()
                    .join("path-map")
                    .display()
            )
            .unwrap();
            writeln!(input, "{}", alias.display()).unwrap();
            drop(input);
            let mut output = std::io::BufReader::new(child.stdout.take().unwrap());
            let mut line = String::new();
            loop {
                line.clear();
                assert!(output.read_line(&mut line).unwrap() > 0);
                if line.contains("inode-child-ready") {
                    break;
                }
            }
            child.stdout = Some(output.into_inner());
            std::thread::sleep(std::time::Duration::from_millis(40));
            assert!(
                child.try_wait().unwrap().is_none(),
                "child bypassed inode lock"
            );
            record_checked(
                host,
                || "/data/inode-parent-anchor".into(),
                Attr {
                    uid: Some(10666),
                    ..Default::default()
                },
            )
            .map(|()| assert_eq!(written(file.as_raw_fd(), 1), 1))
        })
        .unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stdout)
        );
        let recorded = guest_attr(host).unwrap();
        assert_eq!(recorded.uid, Some(10666));
        assert_eq!(recorded.gid, Some(10777));
        assert_eq!(written(file.as_raw_fd(), 1), 1);
        let cached = WRITE_MODES[file.as_raw_fd() as usize].load(Ordering::Acquire);
        assert_eq!(cached & 0o7777, 0o6777);
        std::fs::remove_file(alias).unwrap();
        std::fs::remove_file(first).unwrap();
    }

    #[test]
    fn directory_search_uses_the_selected_credentials_and_still_checks_type() {
        let (_guard, root) = vfs::test_view();
        let guest = "/data/privileged-search";
        std::fs::create_dir(root.join("data/privileged-search")).unwrap();
        table_record_key(
            guest,
            Attr {
                mode: Some(0),
                ..Default::default()
            },
        )
        .unwrap();
        let host =
            std::ffi::CString::new(vfs::lookup(guest).0.as_os_str().as_encoded_bytes()).unwrap();
        let mut stat = host_stat(Host::Path(&host)).unwrap();
        let mut id = super::super::cred::Identity {
            uid: [10101; 4],
            gid: [10101; 4],
            ..Default::default()
        };
        for cap in [1 << CAP_DAC_OVERRIDE, 1 << CAP_DAC_READ_SEARCH] {
            id.cap_eff = cap;
            assert_eq!(search(guest, &id, FS, Some(&stat)), Ok(()));
        }
        assert_eq!(
            search(guest, &id, REAL, Some(&stat)),
            Err(crate::errno::EACCES)
        );
        id.cap_eff = 0;
        assert_eq!(
            search(guest, &id, FS, Some(&stat)),
            Err(crate::errno::EACCES)
        );
        id.uid[REAL] = 0;
        assert_eq!(search(guest, &id, REAL, Some(&stat)), Ok(()));
        stat.st_mode = libc::S_IFREG;
        assert_eq!(
            search(guest, &id, REAL, Some(&stat)),
            Err(crate::errno::ENOTDIR)
        );
    }

    #[test]
    fn cached_directory_search_observes_mode_table_changes() {
        let (_guard, root) = vfs::test_view();
        let guest = "/data/search-mode";
        std::fs::create_dir(root.join("data/search-mode")).unwrap();
        let id = super::super::cred::Identity {
            uid: [10101; 4],
            gid: [10101; 4],
            cap_eff: 0,
            cap_perm: 0,
            ..Default::default()
        };
        let set_mode = |mode| {
            table_record_key(
                guest,
                Attr {
                    mode: Some(mode),
                    ..Default::default()
                },
            )
            .unwrap();
        };
        set_mode(0o711);
        let host =
            std::ffi::CString::new(vfs::lookup(guest).0.as_os_str().as_encoded_bytes()).unwrap();
        let stat = host_stat(Host::Path(&host)).unwrap();
        let check = || search(guest, &id, FS, Some(&stat));
        assert_eq!(check(), Ok(()));
        assert!(cached_inode(&stat).is_some());
        set_mode(0o700);
        assert_eq!(check(), Err(crate::errno::EACCES));
        set_mode(0o711);
        assert_eq!(check(), Ok(()));
    }

    #[test]
    fn readers_merge_new_records_from_another_handle() {
        let (_guard, _root) = crate::vfs::test_view();
        let writer = InodeState::open(vfs::runtime_dir().unwrap()).unwrap();
        writer
            .append_attrs(
                "/table-generation",
                aim_storage::guest_inode::GuestInode {
                    uid: Some(1234),
                    gid: Some(42),
                    mode: None,
                },
            )
            .unwrap();
        assert_eq!(table_lookup_key("/table-generation").uid, Some(1234));
        writer
            .append_attrs(
                "/table-generation",
                aim_storage::guest_inode::GuestInode {
                    uid: Some(4321),
                    gid: None,
                    mode: None,
                },
            )
            .unwrap();
        let a = table_lookup_key("/table-generation");
        assert_eq!((a.uid, a.gid), (Some(4321), Some(42)));
    }

    /// A creation records its owner and its mode in one attribute write,
    /// with an inherited S_ISGID on a directory.
    #[test]
    fn a_creation_records_owner_and_mode_at_once() {
        let (_guard, root) = crate::vfs::test_view();
        let at = crate::vfs::LINUX_AT_FDCWD as u64;
        let guest = |name: &str| std::ffi::CString::new(format!("/data/{name}")).unwrap();
        let host = |name: &str| {
            std::ffi::CString::new(root.join("data").join(name).as_os_str().as_encoded_bytes())
                .unwrap()
        };
        let _ = std::fs::remove_dir_all(root.join("data/created-once"));
        let parent = guest("created-once");
        assert_eq!(
            super::super::fsops::mkdirat([at, parent.as_ptr() as u64, 0o2770, 0, 0, 0]),
            0
        );
        record_checked(
            Host::Path(&host("created-once")),
            || "/data/created-once".into(),
            Attr {
                gid: Some(1077),
                mode: Some(0o2770),
                ..Default::default()
            },
        )
        .unwrap();
        let (uid, _) = ids(FS);
        let dir = guest("created-once/dir");
        assert_eq!(
            super::super::fsops::mkdirat([at, dir.as_ptr() as u64, 0o751, 0, 0, 0]),
            0
        );
        let umask = super::super::pstate::current_umask();
        assert_eq!(
            guest_attr(Host::Path(&host("created-once/dir"))),
            Some(Attr {
                uid: Some(uid),
                gid: Some(1077),
                mode: Some(0o2000 | (0o751 & !umask)),
            })
        );
        let sticky = guest("created-once/sticky");
        assert_eq!(
            super::super::fsops::mkdirat([at, sticky.as_ptr() as u64, 0o1751, 0, 0, 0]),
            0
        );
        assert_eq!(
            guest_attr(Host::Path(&host("created-once/sticky")))
                .unwrap()
                .mode,
            Some(0o3000 | (0o751 & !umask))
        );
        let file = guest("created-once/file");
        let fd = super::super::fs::openat([at, file.as_ptr() as u64, 0o101, 0o640, 0, 0]);
        assert!(fd >= 0, "{fd}");
        assert_eq!(super::super::fs::close([fd as u64, 0, 0, 0, 0, 0]), 0);
        assert_eq!(
            guest_attr(Host::Path(&host("created-once/file"))),
            Some(Attr {
                uid: Some(uid),
                gid: Some(1077),
                mode: Some(0o640 & !umask),
            })
        );
        std::fs::remove_dir_all(root.join("data/created-once")).unwrap();
    }

    #[test]
    fn processes_share_what_they_read() {
        use std::os::fd::AsRawFd;
        let (_guard, root) = crate::vfs::test_view();
        let path = root.join(format!("data/shared-attrs-{}", std::process::id()));
        let file = std::fs::File::create(&path).unwrap();
        let host = Host::Fd(file.as_raw_fd());
        // An exec'd process has read nothing itself.
        let known = || {
            *INODES.lock().unwrap() = None;
            cached_inode(&host_stat(host).unwrap())
        };
        assert_eq!(known(), None);
        lookup(host, String::new);
        assert_eq!(known(), Some((None, None)));
        let stored = Attr {
            uid: Some(u32::MAX - 1),
            gid: None,
            mode: Some(0o7777),
        };
        record_checked(host, String::new, stored).unwrap();
        assert_eq!(known(), Some((Some(stored), None)));
        aim_storage::guest_inode::change(
            &path,
            aim_storage::guest_inode::GuestInode {
                gid: Some(9),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(known(), None);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn a_reading_survives_its_shared_form() {
        let attrs = [
            None,
            Some(Attr::default()),
            Some(Attr {
                uid: Some(0),
                gid: Some(u32::MAX),
                mode: Some(0),
            }),
        ];
        for guest in attrs {
            for original in attrs {
                for generation in [None, Some(0), Some(u32::MAX)] {
                    let k = Known::unpack(
                        Known {
                            ctime: (-1, 999_999_999),
                            generation,
                            guest,
                            original,
                        }
                        .pack(),
                    );
                    assert_eq!(k.ctime, (-1, 999_999_999));
                    assert_eq!(
                        (k.generation, k.guest, k.original),
                        (generation, guest, original)
                    );
                }
            }
        }
    }

    #[test]
    fn a_store_is_remembered_until_the_inode_changes() {
        use std::os::fd::AsRawFd;
        let (_guard, root) = crate::vfs::test_view();
        let path = root.join(format!("data/stored-attrs-{}", std::process::id()));
        let file = std::fs::File::create(&path).unwrap();
        let name = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).unwrap();
        let change = |uid, mode| Attr {
            uid,
            mode,
            ..Default::default()
        };
        let known = || cached_inode(&host_stat(Host::Fd(file.as_raw_fd())).unwrap());
        for host in [Host::Fd(file.as_raw_fd()), Host::Path(&name)] {
            record_checked(host, String::new, change(Some(7), None)).unwrap();
            record_checked(host, String::new, change(None, Some(0o640))).unwrap();
            let stored = change(Some(7), Some(0o640));
            assert_eq!(known(), Some((Some(stored), None)));
            assert_eq!(guest_attr(host), Some(stored));
            // Another process's store changes the ctime.
            aim_storage::guest_inode::change(
                &path,
                aim_storage::guest_inode::GuestInode {
                    uid: Some(8),
                    ..Default::default()
                },
            )
            .unwrap();
            assert_eq!(known(), None);
            assert_eq!(lookup(host, String::new).uid, Some(8));
        }
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn recording_rechecks_the_inode_after_locking() {
        let (_guard, root) = crate::vfs::test_view();
        let path = root.join("inode-lock-replaced");
        let replacement = root.join("inode-lock-new");
        std::fs::write(&path, b"").unwrap();
        std::fs::write(&replacement, b"").unwrap();
        let name = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).unwrap();
        let host = Host::Path(&name);
        let stat = host_stat(host).unwrap();
        std::fs::rename(replacement, &path).unwrap();
        let result = lock_current_inode(host, stat, |_| Ok(()));
        assert_eq!(result, Err(crate::errno::from_darwin(libc::ESTALE)));
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn locked_fd_stat_reflects_changes_after_identity_lookup() {
        use std::os::fd::AsRawFd;
        let (_guard, root) = crate::vfs::test_view();
        let path = root.join("inode-stat-refresh");
        let file = std::fs::File::create(&path).unwrap();
        let host = Host::Fd(file.as_raw_fd());
        let initial = host_stat(host).unwrap();
        file.set_len(37).unwrap();
        let size = lock_current_inode(host, initial, |stat| Ok(stat.st_size)).unwrap();
        assert_eq!(size, 37);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn inode_locks_exclude_this_process_s_threads_by_inode() {
        use std::sync::mpsc;
        use std::time::Duration;
        let (_guard, root) = crate::vfs::test_view();
        let paths = ["inode-lock-thread-a", "inode-lock-thread-b"].map(|name| {
            let path = root.join(name);
            std::fs::write(&path, b"").unwrap();
            std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).unwrap()
        });
        let lock = |path: std::ffi::CString, done: mpsc::Sender<()>| {
            std::thread::spawn(move || {
                let stat = host_stat(Host::Path(&path)).unwrap();
                with_inode_lock(Host::Path(&path), &stat, || Ok(done.send(()).unwrap())).unwrap();
            })
        };
        let first = host_stat(Host::Path(&paths[0])).unwrap();
        let (done, finished) = mpsc::channel();
        let (same, other) = with_inode_lock(Host::Path(&paths[0]), &first, || {
            let same = lock(paths[0].clone(), done.clone());
            let other = lock(paths[1].clone(), done.clone());
            finished.recv_timeout(Duration::from_secs(5)).unwrap();
            assert!(finished.recv_timeout(Duration::from_millis(50)).is_err());
            Ok((same, other))
        })
        .unwrap();
        finished.recv_timeout(Duration::from_secs(5)).unwrap();
        same.join().unwrap();
        other.join().unwrap();
        for path in paths {
            std::fs::remove_file(path.to_str().unwrap()).unwrap();
        }
    }

    #[test]
    fn checked_record_rejects_invalid_fd_and_table_write_failure() {
        let (_guard, _root) = crate::vfs::test_view();
        assert_eq!(
            record_checked(
                Host::Fd(-1),
                || "/data/invalid-descriptor".into(),
                Attr {
                    mode: Some(0o600),
                    ..Default::default()
                }
            ),
            Err(crate::errno::EBADF)
        );
        let fixture = vfs::runtime_dir().unwrap().join("readonly-fixture");
        FAIL_ATTRS.with(|fail| fail.set(true));
        std::fs::write(&fixture, b"readonly").unwrap();
        use std::os::unix::ffi::OsStrExt;
        let image = std::ffi::CString::new(fixture.as_os_str().as_bytes()).unwrap();
        let result = record_checked(
            Host::Image(&image),
            || "/readonly-fixture".into(),
            Attr {
                mode: Some(0o600),
                ..Default::default()
            },
        );
        std::fs::remove_file(fixture).unwrap();
        assert_eq!(result, Err(crate::errno::ENOSPC));
    }

    #[test]
    fn a_fork_child_keeps_what_was_read_and_sees_later_changes() {
        use crate::sys::fork_state::{Reader, Writer};
        use std::os::unix::ffi::OsStrExt;
        let (_view, dir) = vfs::test_view();
        let f = dir.join(format!("data/fork-attrs-{}", std::process::id()));
        std::fs::write(&f, b"x").unwrap();
        let h = std::ffi::CString::new(f.as_os_str().as_bytes()).unwrap();
        let a = Attr {
            uid: Some(10123),
            gid: Some(10123),
            mode: Some(0o640),
        };
        record(Host::Path(&h), String::new, a);
        assert_eq!(lookup(Host::Path(&h), String::new), a);
        let mut w = Writer::default();
        fork_save(&mut w);
        let blob = w.into_bytes();
        *INODES.lock().unwrap() = None;
        let mut r = Reader::new(&blob);
        fork_restore(&mut r);
        assert!(r.ok());
        // The child has the parent's reading of the inode...
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        // SAFETY: host path, local buffer.
        assert_eq!(unsafe { libc::lstat(h.as_ptr(), &mut st) }, 0);
        assert_eq!(cached_inode(&st), Some((Some(a), None)));
        let mut stale = st;
        stale.st_ctime_nsec ^= 1;
        assert_eq!(cached_inode(&stale), None);
        // ...until the inode changes, from any process: a chmod updates
        // the attribute and the ctime.
        record(
            Host::Path(&h),
            String::new,
            Attr {
                mode: Some(0o600),
                ..Attr::default()
            },
        );
        assert_eq!(
            lookup(Host::Path(&h), String::new),
            Attr {
                mode: Some(0o600),
                ..a
            }
        );
        std::fs::remove_file(&f).unwrap();
    }

    /// What carrying the attributes costs a fork (#478): `cargo test -p
    /// aim-linux-abi --lib --release fork_carry_cost -- --ignored
    /// --nocapture`.
    #[test]
    #[ignore]
    fn fork_carry_cost() {
        use crate::sys::fork_state::{Reader, Writer};
        let _view = vfs::test_view();
        let a = Attr {
            uid: Some(1000),
            gid: Some(1000),
            mode: Some(0o644),
        };
        for n in [1_000u64, 10_000] {
            *INODES.lock().unwrap() = Some(
                (0..n)
                    .map(|i| {
                        let original = Some(a);
                        let k = Known {
                            ctime: (i as i64, 0),
                            generation: None,
                            guest: None,
                            original,
                        };
                        ((1, i), k)
                    })
                    .collect(),
            );
            let start = std::time::Instant::now();
            let mut w = Writer::default();
            fork_save(&mut w);
            let blob = w.into_bytes();
            let saved = start.elapsed();
            fork_restore(&mut Reader::new(&blob));
            eprintln!(
                "{n} inodes: {} bytes, save {} us, restore {} us",
                blob.len(),
                saved.as_micros(),
                (start.elapsed() - saved).as_micros()
            );
        }
        *INODES.lock().unwrap() = None;
    }

    #[test]
    fn read_only_files_keep_inode_owners_and_table_fallback() {
        use std::os::unix::fs::PermissionsExt;

        let (_guard, root) = vfs::test_view();
        let guest = "/data/owner-list";
        let path = root.join("data/owner-list");
        let name = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).unwrap();
        let host = Host::Path(&name);
        assert!(!lacks_owner_attrs(&name));
        std::fs::write(&path, b"data").unwrap();
        assert!(set(host, c"dev.aim.unrelated", b"x").unwrap());
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o444)).unwrap();
        let owner = |uid| Attr {
            uid: Some(uid),
            ..Default::default()
        };
        table_record_key(guest, owner(1234)).unwrap();
        assert_eq!(lookup(host, || guest.into()).uid, Some(1234));

        let original = b"DARI\x01\0\0\0\x05\x04\0\0\xe8\x03\0\0\xe8\x41\0\0";
        assert!(set(host, INODE, original).unwrap());
        assert!(!lacks_owner_attrs(&name));
        assert_eq!(lookup(host, || guest.into()).gid, Some(1000));
        assert!(set(host, GUEST, &encode(owner(4321))).unwrap());
        assert_eq!(lookup(host, || guest.into()), owner(4321));

        for i in 0..8 {
            let key = std::ffi::CString::new(format!("dev.aim.unrelated.{i}")).unwrap();
            assert!(set(host, &key, b"x").unwrap());
        }
        assert!(!lacks_owner_attrs(&name));
        assert_eq!(lookup(host, || guest.into()), owner(4321));
    }

    #[test]
    fn original_inodes_decode() {
        // clatd's directory in the tethering APEX: clat:system 040750.
        let b = b"DARI\x01\0\0\0\x05\x04\0\0\xe8\x03\0\0\xe8\x41\0\0";
        assert_eq!(
            decode_original(b),
            Some(Attr {
                uid: Some(1029),
                gid: Some(1000),
                mode: Some(0o750),
            })
        );
        assert_eq!(decode_original(&b[..19]), None);
        assert_eq!(
            decode_original(b"DARI\x02\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0"),
            None
        );
    }
}
