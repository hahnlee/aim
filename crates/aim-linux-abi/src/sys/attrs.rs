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

mod cache;
mod search;

#[cfg(test)]
pub use cache::lookup;
pub(crate) use cache::walked_directory;
#[cfg(test)]
use cache::{INODES, Known, lacks_owner_attrs};
pub use cache::{apply, recording};
use cache::{cached_inode, remember};
pub(super) use cache::{directory_changed, directory_generation, fork_restore, fork_save};
pub use search::permits;
pub(super) use search::{capability_permits, path_stat, search, search_resolved};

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

#[cfg(test)]
mod tests;
