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
//! recorded in `<runtime>/fs-attrs` instead, as `<guest path>\t<uid|->\t
//! <gid|->\t<octal mode|->` lines keyed by the path in its area
//! (`vfs::attr_key`); the latest line wins field by field. That table is
//! small and written almost only by init at boot.
//!
//! Precedence: the guest attribute (its unrecorded fields are root's and
//! the host permission bits); without one, the table, then an image file's
//! original owner and mode (the `dev.aim.android-inode` attribute
//! android-image-extract writes), then root:root with the host permission
//! bits. Without a path map nothing is recorded.

use super::cred::{CAP_DAC_OVERRIDE, CAP_DAC_READ_SEARCH};
use std::collections::HashMap;
use std::ffi::CStr;
use std::io::Write;
use std::path::PathBuf;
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
fn set_guest(host: Host, a: Attr) -> Result<bool, crate::errno::Errno> {
    let b = encode(a.over(guest_attr(host).unwrap_or_default()));
    set(host, GUEST, &b)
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

struct Table {
    /// (size, mtime) of the file when read.
    stamp: (i64, i64),
    /// The metadata generation ([`mode_epoch`]) when the stamp was taken:
    /// every writer of the table moves it after appending, so the table
    /// is not looked at again while it stays.
    epoch: Option<u64>,
    map: HashMap<String, Attr>,
}

static TABLE: Mutex<Option<Table>> = Mutex::new(None);

fn file() -> Option<PathBuf> {
    vfs::runtime_dir().map(|d| d.join("fs-attrs"))
}

#[cfg(test)]
pub(crate) fn tests_parse(text: &str) -> usize {
    parse(text).len()
}

fn parse(text: &str) -> HashMap<String, Attr> {
    let mut map: HashMap<String, Attr> = HashMap::new();
    for line in text.lines() {
        let f: Vec<&str> = line.split('\t').collect();
        let [path, uid, gid, mode] = f[..] else {
            continue;
        };
        let e = map
            .entry(path.trim_end_matches('/').to_string())
            .or_default();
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
    map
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
    let Some(path) = file() else {
        return Attr::default();
    };
    let epoch = mode_epoch().ok().map(|epoch| epoch.load(Ordering::Acquire));
    let mut t = TABLE.lock().unwrap();
    if epoch.is_none() || t.as_ref().is_none_or(|t| t.epoch != epoch) {
        let Ok(md) = std::fs::metadata(&path) else {
            return Attr::default();
        };
        use std::os::unix::fs::MetadataExt;
        let stamp = (
            md.size() as i64,
            md.mtime_nsec() + md.mtime() * 1_000_000_000,
        );
        match t.as_mut() {
            Some(table) if table.stamp == stamp => table.epoch = epoch,
            _ => {
                let text = std::fs::read_to_string(&path).unwrap_or_default();
                *t = Some(Table {
                    stamp,
                    epoch,
                    map: parse(&text),
                });
            }
        }
    }
    t.as_ref()
        .unwrap()
        .map
        .get(key)
        .copied()
        .unwrap_or_default()
}

// Darwin devfs does not carry writable guest xattrs. Its allocated character
// inode has a real generation identity; a reused slave number is a new inode.
fn device_key(st: &libc::stat) -> String {
    format!(
        "/@devfs/{}/{}/{}/{}/{}",
        st.st_dev, st.st_ino, st.st_gen, st.st_birthtime, st.st_birthtime_nsec
    )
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
        table_record_key(&device_key(&stat), attributes)
    })
}
pub(super) fn character_attributes(host: Host) -> Result<Option<Attr>, crate::errno::Errno> {
    let stat = host_stat(host)?;
    if stat.st_mode & libc::S_IFMT != libc::S_IFCHR {
        return Ok(None);
    }
    let attributes = table_lookup_key(&device_key(&stat));
    Ok((attributes != Attr::default()).then_some(attributes))
}

fn table_record(guest: &str, a: Attr) -> Result<(), crate::errno::Errno> {
    table_record_key(&vfs::attr_key(guest), a)
}
fn table_record_key(key: &str, a: Attr) -> Result<(), crate::errno::Errno> {
    let path = file().ok_or(crate::errno::EIO)?;
    let field = |v: Option<u32>| v.map_or("-".to_string(), |v| v.to_string());
    let line = format!(
        "{}\t{}\t{}\t{}\n",
        key,
        field(a.uid),
        field(a.gid),
        a.mode.map_or("-".to_string(), |m| format!("{m:o}"))
    );
    // One append-mode write per line, so concurrent writers do not
    // interleave.
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .map_err(|error| crate::errno::from_darwin(error.raw_os_error().unwrap_or(libc::EIO)))?;
    file.write_all(line.as_bytes())
        .map_err(|error| crate::errno::from_darwin(error.raw_os_error().unwrap_or(libc::EIO)))?;
    // Lookups read the table again once the generation moves.
    mode_epoch()?.fetch_add(1, Ordering::Release);
    Ok(())
}

/// An inode's attributes as last read, valid while its ctime is (every
/// attribute change updates it, in any process).
struct Known {
    ctime: (i64, i64),
    guest: Option<Attr>,
    original: Option<Attr>,
}

/// Reading an attribute costs about 15 µs on the development Mac, 10 to 30
/// times a stat, so each process keeps what it read, by (dev, ino), and a
/// fork child starts with its parent's (an app with what zygote read).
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
                guest: attr(1, 29),
                original: attr(2, 49),
            };
            (key, k)
        })
        .collect();
    *INODES.lock().unwrap() = (!known.is_empty()).then_some(known);
}

fn cached_inode(st: &libc::stat) -> Option<(Option<Attr>, Option<Attr>)> {
    let inodes = INODES.lock().unwrap();
    let k = inodes.as_ref()?.get(&(st.st_dev, st.st_ino))?;
    (k.ctime == (st.st_ctime, st.st_ctime_nsec)).then_some((k.guest, k.original))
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
    let key = (st.st_dev, st.st_ino);
    let ctime = (st.st_ctime, st.st_ctime_nsec);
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
    let mut inodes = INODES.lock().unwrap();
    let map = inodes.get_or_insert_with(HashMap::new);
    if map.len() >= INODES_MAX {
        map.clear();
    }
    map.insert(
        key,
        Known {
            ctime,
            guest,
            original,
        },
    );
    (guest, original)
}

/// The recorded owner and mode of `host`, whose stat is `st` (None where
/// nobody recorded one); `guest` names it for the table.
fn lookup_stat(host: Host, guest: impl FnOnce() -> String, st: &libc::stat) -> Attr {
    if !recording() {
        return Attr::default();
    }
    if st.st_mode & libc::S_IFMT == libc::S_IFCHR {
        let device = table_lookup_key(&device_key(st));
        if device != Attr::default() {
            return device;
        }
    }
    effective_attr(st, inode_attrs(host, st), guest)
}

fn effective_attr(
    st: &libc::stat,
    (inode, original): (Option<Attr>, Option<Attr>),
    guest: impl FnOnce() -> String,
) -> Attr {
    if let Some(a) = inode {
        return a;
    }
    // chown and chmod answer EROFS on the image before recording anything,
    // so its files have their original attributes and no table entry.
    if vfs::on_read_only_root(st.st_dev) {
        return original.unwrap_or_default();
    }
    let a = table_lookup(&guest());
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

/// The inode locks this process holds, by (device, inode): a lock byte is
/// held by the process's one open lock file, so its threads exclude each
/// other here.
static LOCKED: Mutex<Vec<(i32, u64)>> = Mutex::new(Vec::new());
static UNLOCKED: std::sync::Condvar = std::sync::Condvar::new();

/// `<runtime>/inode-locks/<device>`, made and opened once per process and
/// device: an inode's lock is the byte at its inode number, an
/// open-file-description lock, so another process's excludes this one's
/// and goes with that process. A failed open (no free descriptor, say) is
/// tried again by the next lock.
fn inode_lock_file(
    device: i32,
) -> Result<std::sync::Arc<aim_storage::private_fd::PrivateFile>, crate::errno::Errno> {
    use std::sync::Arc;
    static FILES: Mutex<Vec<(i32, Arc<aim_storage::private_fd::PrivateFile>)>> =
        Mutex::new(Vec::new());
    let mut files = FILES.lock().unwrap();
    if let Some((_, file)) = files.iter().find(|(known, _)| *known == device) {
        return Ok(file.clone());
    }
    let directory = vfs::runtime_dir()
        .ok_or(crate::errno::EIO)?
        .join("inode-locks");
    let file = aim_storage::private_fd::PrivateFile::allocate(|| {
        std::fs::create_dir_all(&directory)?;
        std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(directory.join(format!("{:x}", device as u32)))
    })
    .map_err(|error| crate::errno::from_darwin(error.raw_os_error().unwrap_or(libc::EIO)))?;
    let file = Arc::new(file);
    files.push((device, file.clone()));
    Ok(file)
}

/// Takes (F_WRLCK) or drops (F_UNLCK) the lock byte of inode `inode`.
fn inode_lock_byte(fd: i32, inode: u64, kind: i16) -> Result<(), crate::errno::Errno> {
    let mut range: libc::flock = unsafe { std::mem::zeroed() };
    range.l_type = kind;
    range.l_whence = libc::SEEK_SET as i16;
    range.l_start = i64::try_from(inode).map_err(|_| crate::errno::from_darwin(libc::EOVERFLOW))?;
    range.l_len = 1;
    loop {
        // SAFETY: fcntl with a flock on our stack.
        if unsafe { libc::fcntl(fd, super::fs::DARWIN_F_OFD_SETLKW, &range) } == 0 {
            return Ok(());
        }
        let error = crate::errno::last();
        if error != crate::errno::EINTR {
            return Err(error);
        }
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
    use std::os::fd::AsRawFd;
    let file = inode_lock_file(key.0)?;
    {
        let mut locked = LOCKED.lock().unwrap();
        while locked.contains(&key) {
            locked = UNLOCKED.wait(locked).unwrap();
        }
        locked.push(key);
    }
    struct Held<'a>((i32, u64), &'a aim_storage::private_fd::PrivateFile, bool);
    impl Drop for Held<'_> {
        fn drop(&mut self) {
            HELD_INODE_LOCKS.with(|held| held.borrow_mut().retain(|key| *key != self.0));
            if self.2
                && let Err(error) = inode_lock_byte(self.1.as_raw_fd(), self.0.1, libc::F_UNLCK)
            {
                crate::diag!("inode unlock: errno {error}");
            }
            LOCKED.lock().unwrap().retain(|key| *key != self.0);
            UNLOCKED.notify_all();
        }
    }
    let mut held = Held(key, &file, false);
    inode_lock_byte(file.as_raw_fd(), key.1, libc::F_WRLCK)?;
    held.2 = true;
    let actual = host_stat(host)?;
    if (actual.st_dev, actual.st_ino) != key {
        return Err(crate::errno::from_darwin(libc::ESTALE));
    }
    HELD_INODE_LOCKS.with(|held| held.borrow_mut().push(key));
    let result = action(actual);
    drop(held);
    result
}

/// The creations begun and ended in the directories whose inode numbers
/// share a slot of `<runtime>/inode-creations/<device>`, mapped once per
/// process and device and shared by every process: an open of an existing
/// file goes without its directory's lock while none is in progress there
/// ([`Quiet`]). A creator that dies mid-creation leaves its slot's
/// directories to the lock.
#[repr(C)]
struct Creations {
    begun: AtomicU32,
    ended: AtomicU32,
}
const CREATION_SLOTS: usize = 2048;

fn creations(stat: &libc::stat) -> Result<&'static Creations, crate::errno::Errno> {
    static MAPPED: Mutex<Vec<(i32, usize)>> = Mutex::new(Vec::new());
    let mut mapped = MAPPED.lock().unwrap();
    let base = match mapped.iter().find(|(device, _)| *device == stat.st_dev) {
        Some(&(_, base)) => base,
        None => {
            use std::os::fd::AsRawFd;
            let len = CREATION_SLOTS * std::mem::size_of::<Creations>();
            let directory = vfs::runtime_dir()
                .ok_or(crate::errno::EIO)?
                .join("inode-creations");
            let file = aim_storage::private_fd::PrivateFile::allocate(|| {
                std::fs::create_dir_all(&directory)?;
                let file = std::fs::OpenOptions::new()
                    .read(true)
                    .write(true)
                    .create(true)
                    .truncate(false)
                    .open(directory.join(format!("{:x}", stat.st_dev as u32)))?;
                file.set_len(len as u64)?;
                Ok(file)
            })
            .map_err(|e| crate::errno::from_darwin(e.raw_os_error().unwrap_or(libc::EIO)))?;
            let prot = libc::PROT_READ | libc::PROT_WRITE;
            // SAFETY: a shared mapping of the whole file, kept for the process.
            let address = unsafe {
                libc::mmap(
                    std::ptr::null_mut(),
                    len,
                    prot,
                    libc::MAP_SHARED,
                    file.as_raw_fd(),
                    0,
                )
            };
            if address == libc::MAP_FAILED {
                return Err(crate::errno::last());
            }
            mapped.push((stat.st_dev, address as usize));
            address as usize
        }
    };
    let slot = stat.st_ino as usize % CREATION_SLOTS;
    // SAFETY: a slot of the mapping above, which lives as long as the process.
    Ok(unsafe { &*((base as *const Creations).add(slot)) })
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
    record_inode(host, guest, a, true)
}

/// [`record_checked`]: `a` over what the inode has recorded, or with
/// `merge` false, as all it has (a new inode has nothing to keep).
fn record_inode(
    host: Host,
    guest: impl FnOnce() -> String,
    a: Attr,
    merge: bool,
) -> Result<(), crate::errno::Errno> {
    if !recording() {
        return Ok(());
    }
    let epoch = mode_epoch()?;
    let stat = host_stat(host)?;
    let result = lock_current_inode(host, stat, |_| {
        if stat.st_mode & libc::S_IFMT == libc::S_IFCHR {
            let previous = table_lookup_key(&device_key(&stat));
            if previous != Attr::default() {
                return table_record_key(&device_key(&stat), a.over(previous));
            }
        }
        let stored = if merge {
            set_guest(host, a)?
        } else {
            set(host, GUEST, &encode(a))?
        };
        if stored {
            return Ok(());
        }
        table_record(&guest(), a)
    });
    epoch.fetch_add(1, Ordering::Release);
    result
}

pub fn record(host: Host, guest: impl FnOnce() -> String, a: Attr) {
    if let Err(error) = record_checked(host, guest, a) {
        eprintln!("guest inode metadata recording failed: errno={error}");
    }
}

// Shared metadata generation (`<runtime>/inode-mode-epoch`, one native u64
// that guest-init's recordings move too): ordinary writes need no stat or
// xattr read, and table lookups no stat of the table.
fn mode_epoch() -> Result<&'static AtomicU64, crate::errno::Errno> {
    static EPOCH: OnceLock<Result<usize, crate::errno::Errno>> = OnceLock::new();
    let address = EPOCH.get_or_init(|| {
        use std::os::fd::AsRawFd;
        let file = aim_storage::private_fd::PrivateFile::allocate(|| {
            let file = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(vfs::runtime_dir().unwrap().join("inode-mode-epoch"))?;
            file.set_len(8)?;
            Ok(file)
        })
        .map_err(|e| crate::errno::from_darwin(e.raw_os_error().unwrap_or(libc::EIO)))?;
        let prot = libc::PROT_READ | libc::PROT_WRITE;
        let fd = file.as_raw_fd();
        // SAFETY: the shared file holds one aligned atomic for this process's lifetime.
        let address = unsafe { libc::mmap(std::ptr::null_mut(), 8, prot, libc::MAP_SHARED, fd, 0) };
        if address == libc::MAP_FAILED {
            return Err(crate::errno::last());
        }
        Ok(address as usize)
    });
    let address = *address.as_ref().map_err(|e| *e)?;
    Ok(unsafe { &*(address as *const AtomicU64) })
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
    if !recording() {
        return Ok(());
    }
    let guest = guest();
    let parent_name = guest
        .rsplit_once('/')
        .map(|(parent, _)| if parent.is_empty() { "/" } else { parent })
        .ok_or(crate::errno::EINVAL)?;
    let parent = vfs::resolve(vfs::LINUX_AT_FDCWD, parent_name.as_bytes(), true)?;
    let mut parent_stat: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::stat(parent.host.as_ptr(), &mut parent_stat) } < 0 {
        return Err(crate::errno::last());
    }
    apply(
        Host::Path(&parent.host),
        || parent.guest.clone(),
        &mut parent_stat,
    );
    created_in(host, guest, mode, &parent.host, &parent_stat)
}

/// Record a new inode using the directory checked for creation.
pub(super) fn created_in(
    host: Host,
    guest: String,
    mode: Option<u32>,
    parent: &CStr,
    parent_stat: &libc::stat,
) -> Result<(), crate::errno::Errno> {
    let (uid, mut gid) = ids(FS);
    super::fscrypt::inherit(Host::Path(parent), parent_stat.st_dev, host)?;
    let mut mode = mode;
    if parent_stat.st_mode & libc::S_ISGID != 0 {
        gid = parent_stat.st_gid;
        let child = host_stat(host)?;
        if child.st_mode & libc::S_IFMT == libc::S_IFDIR {
            mode = Some(mode.unwrap_or(child.st_mode as u32 & 0o7777) | libc::S_ISGID as u32);
        }
    }
    record_inode(
        host,
        || guest,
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
        let attr = effective_attr(&stat, attrs, || guest.to_owned());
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
    fn the_table_is_read_again_only_when_the_generation_moves() {
        let (_guard, _root) = crate::vfs::test_view();
        let append = |uid: u32| {
            let mut file = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(file().unwrap())
                .unwrap();
            file.write_all(format!("/table-generation\t{uid}\t-\t-\n").as_bytes())
                .unwrap();
        };
        let advance = || mode_epoch().unwrap().fetch_add(1, Ordering::Release);
        append(1234);
        advance();
        assert_eq!(table_lookup_key("/table-generation").uid, Some(1234));
        // A writer appends, then moves the generation (guest-init too).
        append(4321);
        assert_eq!(table_lookup_key("/table-generation").uid, Some(1234));
        advance();
        assert_eq!(table_lookup_key("/table-generation").uid, Some(4321));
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

    /// A process's threads share its lock file, so they exclude each other
    /// on the same inode and not on another one.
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
    fn an_inode_lock_tries_its_directory_again_after_a_failure() {
        if super::super::fdtab::isolated_kernel_test(
            "sys::attrs::tests::an_inode_lock_tries_its_directory_again_after_a_failure",
        ) {
            return;
        }
        let (_guard, root) = crate::vfs::test_view();
        let directory = vfs::runtime_dir().unwrap().join("inode-locks");
        let _ = std::fs::remove_dir_all(&directory);
        // A file where the directory goes: the first lock cannot open it.
        std::fs::write(&directory, b"").unwrap();
        let file = root.join("inode-lock-retry");
        std::fs::write(&file, b"").unwrap();
        let host = std::ffi::CString::new(file.as_os_str().as_encoded_bytes()).unwrap();
        let stat = host_stat(Host::Path(&host)).unwrap();
        assert!(with_inode_lock(Host::Path(&host), &stat, || Ok(())).is_err());
        std::fs::remove_file(&directory).unwrap();
        assert_eq!(with_inode_lock(Host::Path(&host), &stat, || Ok(7)), Ok(7));
        std::fs::remove_file(&file).unwrap();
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
        let path = file().unwrap();
        let backup = path.with_extension("checked-record-backup");
        let previous = path.exists();
        if previous {
            std::fs::rename(&path, &backup).unwrap();
        }
        std::fs::create_dir(&path).unwrap();
        let fixture = path.with_extension("readonly-fixture");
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
        std::fs::remove_dir(&path).unwrap();
        std::fs::remove_file(fixture).unwrap();
        if previous {
            std::fs::rename(&backup, &path).unwrap();
        }
        assert_eq!(result, Err(crate::errno::EISDIR));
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
