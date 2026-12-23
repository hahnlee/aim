//! fscrypt on the data filesystem (Linux v6.12 `fs/crypto/`,
//! `Documentation/filesystems/fscrypt.rst`; ADR 0016, option B): the
//! keyring ioctls, encryption policies set on empty directories and
//! inherited by what is created below them, their queries, and EXDEV for a
//! link or rename across policies. The bytes stay plaintext on the host;
//! confidentiality at rest is the Mac's.
//!
//! An inode's `struct fscrypt_context` (its policy and its own nonce) is
//! the host attribute `dev.aim.fscrypt-context`, as ext4 keeps it in an
//! xattr. The keyring and the table of policy roots belong to the owner
//! guest-init prepares (`aim_storage::fscrypt`), shared by every process.
//! Until a directory of the filesystem has a policy, nothing here reads an
//! attribute.
//!
//! An inode whose key is absent is locked (`fs/crypto/hooks.c`,
//! `fname.c`): a locked directory lists no-key names, finds entries only
//! by them, and refuses new entries with ENOKEY; a locked regular file
//! cannot be opened, and a locked symlink's target reads as its no-key
//! form. The host keeps plaintext, so the owner's per-volume secret stands
//! in for the ciphertext a no-key name encodes. Path walks ask only while
//! the owner's shared page says a key some policy names is absent.
//! Removing a key locks its inodes at once: files already open keep
//! working, as Linux's busy files do, but the key is reported absent, not
//! FILES_BUSY.

use std::collections::HashMap;
use std::ffi::{CStr, CString};
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};

use aim_storage::fscrypt::{CONTEXT, Owner, Removal, Spec, policy, supported};
use sha2::{Digest, Sha256};

use super::attrs::{self, Host};
use super::cred::Identity;
use super::fsops::{fd_guest, inode_mutation, metadata_fd_copy, writable_fd_metadata};
use crate::errno::{self, Errno};

const SET_POLICY: u64 = 0x800c6613;
const GET_POLICY: u64 = 0x400c6615;
const GET_POLICY_EX: u64 = 0xc0096616;
const ADD_KEY: u64 = 0xc0506617;
const REMOVE_KEY: u64 = 0xc0406618;
const REMOVE_KEY_ALL_USERS: u64 = 0xc0406619;
const GET_KEY_STATUS: u64 = 0xc080661a;
const GET_NONCE: u64 = 0x8010661b;
/// `FS_ENCRYPT_FL` and `STATX_ATTR_ENCRYPTED`.
pub(super) const ENCRYPTED: u32 = 0x800;

const NONCE: usize = 16;
const PAD_MASK: u8 = 0x03;
const CAP_FOWNER: u32 = 3;
const CAP_SYS_ADMIN: u32 = 21;
const EOVERFLOW: Errno = 75;
const ENOKEY: Errno = 126;
const ENOTEMPTY: Errno = 39;
const NAME_MAX: usize = 255;
/// ext4's longest symlink target with 4096-byte blocks, less the length
/// word of `struct fscrypt_symlink_data`.
const SYMLINK_MAX: usize = 4094;
/// `struct fscrypt_nokey_name`: the directory hash (two words, left zero),
/// the ciphertext, or its first 149 bytes then the SHA-256 of the rest.
const NOKEY_HASH: usize = 8;
const NOKEY_BYTES: usize = 149;
const NOKEY_MAX: usize = NOKEY_HASH + NOKEY_BYTES + 32;

fn io(error: std::io::Error) -> Errno {
    errno::from_darwin(error.raw_os_error().unwrap_or(libc::EIO))
}

fn owner() -> Result<Option<&'static Owner>, Errno> {
    if crate::vfs::data_pending() {
        return Ok(None);
    }
    static OWNER: OnceLock<Result<Option<Owner>, Errno>> = OnceLock::new();
    let Some(runtime) = crate::vfs::runtime_dir() else {
        return Ok(None);
    };
    OWNER
        .get_or_init(|| Owner::locate(runtime).map_err(io))
        .as_ref()
        .map(Option::as_ref)
        .map_err(|error| *error)
}

/// Whether the filesystem is encrypted, so that a directory may have a
/// policy. It stays so, so a process asks the owner only until it is.
pub(super) fn active() -> Result<bool, Errno> {
    static ACTIVE: AtomicBool = AtomicBool::new(false);
    if ACTIVE.load(Ordering::Relaxed) {
        return Ok(true);
    }
    let Some(owner) = owner()? else {
        return Ok(false);
    };
    let active = owner.has_policies().map_err(io)?;
    ACTIVE.store(active, Ordering::Relaxed);
    Ok(active)
}

fn context(host: Host) -> Option<Vec<u8>> {
    let mut b = [0u8; 40];
    attrs::get(host, CONTEXT, &mut b).map(|n| b[..n].to_vec())
}

fn host_type(host: Host) -> Result<u16, Errno> {
    Ok(host_stat(host)?.st_mode & libc::S_IFMT)
}

fn host_stat(host: Host) -> Result<libc::stat, Errno> {
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    let result = unsafe {
        match host {
            Host::Fd(fd) => libc::fstat(fd, &mut st),
            Host::Path(path) | Host::Image(path) => libc::lstat(path.as_ptr(), &mut st),
        }
    };
    if result < 0 {
        return Err(errno::last());
    }
    Ok(st)
}

/// Only regular files, directories and symlinks are encrypted.
fn encryptable(kind: u16) -> bool {
    matches!(kind, libc::S_IFREG | libc::S_IFDIR | libc::S_IFLNK)
}

fn store(host: Host, context: &[u8]) -> Result<(), Errno> {
    if attrs::set(host, CONTEXT, context)? {
        Ok(())
    } else {
        Err(errno::EOPNOTSUPP)
    }
}

/// `context` with a fresh nonce.
fn renewed(context: &[u8]) -> Vec<u8> {
    let mut context = context.to_vec();
    let at = context.len() - NONCE;
    unsafe { libc::arc4random_buf(context[at..].as_mut_ptr().cast(), NONCE) };
    context
}

/// Whether `host` has a policy (`IS_ENCRYPTED`).
pub(super) fn encrypted(host: Host) -> Result<bool, Errno> {
    Ok(active()? && context(host).is_some())
}

/// `fscrypt_prepare_new_inode`: `child`, just created in `parent`, whose
/// stat is `stat`, takes the parent's policy with a nonce of its own.
pub(super) fn inherit(
    parent: &CStr,
    stat: &libc::stat,
    child: Host,
    mode: u16,
) -> Result<(), Errno> {
    if !active()? || data_device()? != Some(stat.st_dev) {
        return Ok(());
    }
    let Some(context) = directory_context(parent, Some(stat)) else {
        return Ok(());
    };
    if !encryptable(mode & libc::S_IFMT) {
        return Ok(());
    }
    store(child, &renewed(&context))
}

/// `fscrypt_has_permitted_context`: whether `child` may be linked or
/// renamed into `parent`. A child that is gone is the operation's to
/// report.
fn permitted(parent: Host, child: Host) -> Result<bool, Errno> {
    let Some(parent) = context(parent) else {
        return Ok(true);
    };
    match host_type(child) {
        Ok(kind) if encryptable(kind) => {}
        _ => return Ok(true),
    }
    Ok(context(child)
        .is_some_and(|child| policy(&child).is_some_and(|c| policy(&parent) == Some(c))))
}

/// The directory a host path is in.
fn parent_of(host: &CStr) -> CString {
    let bytes = host.to_bytes();
    let end = bytes.iter().rposition(|byte| *byte == b'/').unwrap_or(0);
    CString::new(if end == 0 { &b"/"[..] } else { &bytes[..end] }).unwrap()
}

/// `fscrypt_prepare_link`: `child` (a path or an open file) linked as
/// `new`.
pub(super) fn link(child: Host, new: &CStr) -> Result<(), Errno> {
    if !active()? {
        return Ok(());
    }
    let parent = parent_of(new);
    if !permitted(Host::Path(&parent), child)? {
        return Err(errno::EXDEV);
    }
    moved(Host::Path(&parent), child)
}

/// Records `child` as a policy root if it has a policy and `parent`, which
/// it is being linked or moved into, has none.
fn moved(parent: Host, child: Host) -> Result<(), Errno> {
    if context(parent).is_some() {
        return Ok(());
    }
    let (Some(owner), Some(spec)) = (
        owner()?,
        context(child).as_deref().and_then(Spec::of_context),
    ) else {
        return Ok(());
    };
    owner
        .policy_root(spec, host_stat(child)?.st_ino)
        .map_err(io)
}

/// `fscrypt_prepare_rename`: neither directory may be locked, and between
/// different directories what moves into an encrypted one must have its
/// policy.
pub(super) fn rename(old: &CStr, new: &CStr, exchange: bool) -> Result<(), Errno> {
    if !active()? {
        return Ok(());
    }
    let (old_dir, new_dir) = (parent_of(old), parent_of(new));
    if locking()?
        && (locked(Host::Path(&old_dir))?.is_some() || locked(Host::Path(&new_dir))?.is_some())
    {
        return Err(ENOKEY);
    }
    let identity = |path: &CStr| {
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        (unsafe { libc::stat(path.as_ptr(), &mut st) } == 0).then_some((st.st_dev, st.st_ino))
    };
    if identity(&old_dir) == identity(&new_dir) {
        return Ok(());
    }
    if !permitted(Host::Path(&new_dir), Host::Path(old))?
        || exchange && !permitted(Host::Path(&old_dir), Host::Path(new))?
    {
        return Err(errno::EXDEV);
    }
    moved(Host::Path(&new_dir), Host::Path(old))?;
    if exchange {
        moved(Host::Path(&old_dir), Host::Path(new))?;
    }
    Ok(())
}

/// The names in the directory `path` at `fd`, all or the first.
fn entries(fd: i32, path: &CStr, all: bool) -> Result<Vec<CString>, Errno> {
    let _own = super::fork::spawn::own_fds();
    let copy = unsafe {
        libc::openat(
            fd,
            path.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
        )
    };
    if copy < 0 {
        return Err(errno::last());
    }
    let dir = unsafe { libc::fdopendir(copy) };
    if dir.is_null() {
        let error = errno::last();
        unsafe { libc::close(copy) };
        return Err(error);
    }
    let mut names = Vec::new();
    while all || names.is_empty() {
        let entry = unsafe { libc::readdir(dir) };
        if entry.is_null() {
            break;
        }
        let name = unsafe { CStr::from_ptr((*entry).d_name.as_ptr()) };
        if name != c"." && name != c".." {
            names.push(name.to_owned());
        }
    }
    unsafe { libc::closedir(dir) };
    Ok(names)
}

/// A create that raced the emptiness check of a policy being set: as on
/// Linux the directory was not empty, so it and what inherited its policy
/// meanwhile lose it again. (A create whose inheritance read the policy
/// before this and stores it after keeps it.)
fn withdraw(fd: i32, names: &[CString]) -> Result<(), Errno> {
    attrs::remove(Host::Fd(fd), CONTEXT)?;
    attrs::directory_changed(host_stat(Host::Fd(fd))?.st_ino);
    let mut path = [0u8; libc::PATH_MAX as usize];
    if unsafe { libc::fcntl(fd, libc::F_GETPATH, path.as_mut_ptr()) } < 0 {
        return Err(errno::last());
    }
    let dir = CStr::from_bytes_until_nul(&path).map_err(|_| errno::EINVAL)?;
    for name in names {
        let child = [dir.to_bytes(), b"/", name.to_bytes()].concat();
        let child = CString::new(child).map_err(|_| errno::EINVAL)?;
        attrs::remove(Host::Path(&child), CONTEXT)?;
    }
    Ok(())
}

fn capable(id: &Identity, cap: u32) -> bool {
    id.cap_eff & (1 << cap) != 0
}

/// `fscrypt_ioctl_set_policy`.
fn set_policy(owner: &Owner, fd: i32, arg: u64, id: &Identity) -> Result<i64, Errno> {
    let version = super::user_memory::read_exact(arg, 1)?[0];
    let size = match version {
        0 => 12,
        2 => 24,
        _ => return Err(errno::EINVAL),
    };
    let wanted = super::user_memory::read_exact(arg, size)?;
    let anchor = metadata_fd_copy(fd).map_err(|error| (-error) as Errno)?;
    let fd = anchor.as_raw_fd();
    let guest = fd_guest(fd).unwrap_or_default();
    let result = inode_mutation(Host::Fd(fd), &guest, true, |stat| {
        if stat.st_uid != id.uid[attrs::FS] && !capable(id, CAP_FOWNER) {
            return -(errno::EACCES as i64);
        }
        if let Err(error) = writable_fd_metadata(fd, stat) {
            return error;
        }
        let change = || {
            if let Some(existing) = context(Host::Fd(fd)) {
                return match policy(&existing) {
                    Some(existing) if existing == wanted => Ok(0),
                    _ => Err(errno::EEXIST),
                };
            }
            if stat.st_mode & libc::S_IFMT != libc::S_IFDIR {
                return Err(errno::ENOTDIR);
            }
            if !entries(fd, c".", false)?.is_empty() {
                return Err(ENOTEMPTY);
            }
            if !supported(&wanted) {
                return Err(errno::EINVAL);
            }
            // `fscrypt_verify_key_added`: a v2 policy names a key its
            // setter added.
            if version == 2 {
                let spec = Spec::Identifier(wanted[8..24].try_into().unwrap());
                let added = owner.key_status(spec, id.uid[attrs::FS]).map_err(io)?;
                if !added.is_some_and(|status| status.added_by_self) && !capable(id, CAP_FOWNER) {
                    return Err(ENOKEY);
                }
            }
            let context = match version {
                0 => [&[1], &wanted[1..], &[0; NONCE][..]].concat(),
                _ => [&wanted[..], &[0; NONCE][..]].concat(),
            };
            store(Host::Fd(fd), &renewed(&context))?;
            attrs::directory_changed(stat.st_ino);
            // Creates do not take the inode lock; one may have come between
            // the check and the store.
            let names = entries(fd, c".", true)?;
            if !names.is_empty() {
                withdraw(fd, &names)?;
                return Err(ENOTEMPTY);
            }
            // Recorded once the policy is there: the owner drops roots that
            // have none.
            let spec = Spec::of_context(&context).ok_or(errno::EINVAL)?;
            if let Err(error) = owner.policy_root(spec, stat.st_ino) {
                withdraw(fd, &[])?;
                return Err(io(error));
            }
            Ok(0)
        };
        change().unwrap_or_else(|error: Errno| -(error as i64))
    });
    if result < 0 {
        Err((-result) as Errno)
    } else {
        Ok(result)
    }
}

/// Whether an inode may be locked: a key some policy root names is
/// absent. Until one is, nothing asks.
pub(crate) fn locking() -> Result<bool, Errno> {
    Ok(owner()?.is_some_and(Owner::locking))
}

/// The host device of the data filesystem.
pub(crate) fn data_device() -> Result<Option<i32>, Errno> {
    Ok(owner()?.map(|owner| owner.device() as i32))
}

/// Whether an inode is locked.
pub(crate) enum Lock {
    /// It has no policy.
    Plain,
    /// It is encrypted and its key is present. Everything below a directory
    /// has its policy, as Linux keeps a tree's (`fscrypt_has_permitted_context`
    /// on lookup, link and rename), so no inode in its tree is locked while
    /// the key stays.
    Unlocked,
    /// Its key is absent: the owner and its context.
    Locked(&'static Owner, Vec<u8>),
}

/// Whether the directory at the host path `path`, whose host lstat `stat`
/// is where the caller has one, is locked.
pub(crate) fn path_lock(path: &CStr, stat: Option<&libc::stat>) -> Result<Lock, Errno> {
    let Some(owner) = owner()? else {
        return Ok(Lock::Plain);
    };
    lock_of(owner, directory_context(path, stat))
}

fn lock(host: Host) -> Result<Lock, Errno> {
    let Some(owner) = owner()? else {
        return Ok(Lock::Plain);
    };
    lock_of(owner, context(host))
}

/// The lock of an inode whose context is `context`.
fn lock_of(owner: &'static Owner, context: Option<Vec<u8>>) -> Result<Lock, Errno> {
    let Some(context) = context else {
        return Ok(Lock::Plain);
    };
    let Some(spec) = Spec::of_context(&context) else {
        return Ok(Lock::Plain);
    };
    Ok(if owner.has_key(spec).map_err(io)? {
        Lock::Unlocked
    } else {
        Lock::Locked(owner, context)
    })
}

/// The context of `host` if its key is absent.
fn locked(host: Host) -> Result<Option<(&'static Owner, Vec<u8>)>, Errno> {
    Ok(match lock(host)? {
        Lock::Locked(owner, context) => Some((owner, context)),
        Lock::Plain | Lock::Unlocked => None,
    })
}

/// `fscrypt_fname_encrypted_size`, padded with NULs, then enciphered: the
/// stand-in for the ciphertext of `plain` in the inode of `context`.
fn ciphertext(owner: &Owner, context: &[u8], plain: &[u8], max: usize) -> Vec<u8> {
    let padding = 4usize << (context[3] & PAD_MASK);
    let size = plain.len().max(16).next_multiple_of(padding).min(max);
    let mut bytes = plain.to_vec();
    bytes.resize(size.max(plain.len()), 0);
    owner.cipher(&context[context.len() - NONCE..], &mut bytes);
    bytes
}

/// `fscrypt_fname_disk_to_usr` without the key: the no-key name of
/// `plain`, base64url-encoded `struct fscrypt_nokey_name`.
fn nokey(owner: &Owner, context: &[u8], plain: &[u8], max: usize) -> Vec<u8> {
    base64url(&nokey_struct(owner, context, plain, max))
}

/// The `struct fscrypt_nokey_name` of `plain`.
fn nokey_struct(owner: &Owner, context: &[u8], plain: &[u8], max: usize) -> Vec<u8> {
    let ciphertext = ciphertext(owner, context, plain, max);
    let mut name = vec![0u8; NOKEY_HASH];
    if ciphertext.len() <= NOKEY_BYTES {
        name.extend_from_slice(&ciphertext);
    } else {
        name.extend_from_slice(&ciphertext[..NOKEY_BYTES]);
        name.extend_from_slice(&Sha256::digest(&ciphertext[NOKEY_BYTES..]));
    }
    name
}

const BASE64URL: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

/// `fscrypt_base64url_encode`: RFC 4648 base64url without padding.
fn base64url(bytes: &[u8]) -> Vec<u8> {
    let (mut out, mut bits, mut value) = (Vec::new(), 0, 0u32);
    for byte in bytes {
        value = value << 8 | *byte as u32;
        bits += 8;
        while bits >= 6 {
            bits -= 6;
            out.push(BASE64URL[(value >> bits) as usize & 0x3f]);
        }
    }
    if bits > 0 {
        out.push(BASE64URL[(value << (6 - bits)) as usize & 0x3f]);
    }
    out
}

/// `fscrypt_base64url_decode`: None for a character outside the alphabet
/// or bits left over.
fn base64url_decode(text: &[u8]) -> Option<Vec<u8>> {
    let (mut out, mut bits, mut value) = (Vec::new(), 0, 0u32);
    for c in text {
        value = value << 6 | BASE64URL.iter().position(|a| a == c)? as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((value >> bits) as u8);
        }
    }
    (value & ((1 << bits) - 1) == 0).then_some(out)
}

/// `fscrypt_setup_filename` and `fscrypt_match_name` without the key: the
/// entry of the locked directory `dir` the no-key name `name` designates,
/// None where it can designate none.
fn plaintext(
    owner: &Owner,
    context: &[u8],
    dir: &CStr,
    name: &[u8],
) -> Result<Option<Vec<u8>>, Errno> {
    let Some(decoded) = base64url_decode(name) else {
        return Ok(None);
    };
    if decoded.len() <= NOKEY_HASH
        || decoded.len() > NOKEY_HASH + NOKEY_BYTES && decoded.len() != NOKEY_MAX
    {
        return Ok(None);
    }
    if decoded.len() == NOKEY_MAX {
        // Only a long name's: compare the entries' own.
        return Ok(entries(libc::AT_FDCWD, dir, true)?
            .into_iter()
            .map(CString::into_bytes)
            .find(|entry| {
                nokey_struct(owner, context, entry, NAME_MAX)[NOKEY_HASH..] == decoded[NOKEY_HASH..]
            }));
    }
    let mut plain = decoded[NOKEY_HASH..].to_vec();
    owner.cipher(&context[context.len() - NONCE..], &mut plain);
    plain.truncate(
        plain
            .iter()
            .rposition(|byte| *byte != 0)
            .map_or(0, |at| at + 1),
    );
    let valid = !plain.is_empty()
        && !plain.contains(&0)
        && !plain.contains(&b'/')
        && plain != b"."
        && plain != b".."
        && ciphertext(owner, context, &plain, NAME_MAX) == decoded[NOKEY_HASH..];
    Ok(valid.then_some(plain))
}

/// A directory's context as read when it had this ctime and generation.
struct Known {
    ctime: (i64, i64),
    generation: Option<u32>,
    context: Option<Vec<u8>>,
}

/// Directories' contexts by (dev, ino), valid while the directory's ctime
/// or generation is (setting a policy changes both, in any process): walks
/// pass the same directories again and again while a key is absent, new
/// inodes take their directory's, and reading an attribute costs 10 to 30
/// times a stat.
static CONTEXTS: std::sync::Mutex<Option<HashMap<(i32, u64), Known>>> = std::sync::Mutex::new(None);
const CONTEXTS_MAX: usize = 1 << 14;

/// The context of the directory `dir`, whose host lstat `stat` is where
/// the caller has one; else it takes one, which costs far less than the
/// read it saves.
fn directory_context(dir: &CStr, stat: Option<&libc::stat>) -> Option<Vec<u8>> {
    let taken;
    let stat = match stat {
        Some(stat) => stat,
        None => {
            taken = host_stat(Host::Path(dir)).ok()?;
            &taken
        }
    };
    let key = (stat.st_dev, stat.st_ino);
    let ctime = (stat.st_ctime, stat.st_ctime_nsec);
    let generation = attrs::directory_generation(stat);
    if let Some(known) = CONTEXTS.lock().unwrap().as_ref().and_then(|m| m.get(&key))
        && (known.ctime == ctime || generation.is_some() && known.generation == generation)
    {
        return known.context.clone();
    }
    let read = context(Host::Path(dir));
    let mut contexts = CONTEXTS.lock().unwrap();
    let map = contexts.get_or_insert_with(HashMap::new);
    if map.len() >= CONTEXTS_MAX {
        map.clear();
    }
    map.insert(
        key,
        Known {
            ctime,
            generation,
            context: read.clone(),
        },
    );
    read
}

/// The host name of `name` looked up in the host directory `dir`, whose
/// lock is `lock`; None where `dir` is not locked and the names are the
/// host's. A locked directory finds entries only by no-key names: any
/// other is ENOENT, and creating (`new`) any entry but an existing one is
/// ENOKEY (`fscrypt_prepare_lookup`, `fscrypt_prepare_new_inode`).
pub(crate) fn host_name(
    lock: &Lock,
    dir: &CStr,
    name: &[u8],
    new: bool,
) -> Result<Option<Vec<u8>>, Errno> {
    let Lock::Locked(owner, context) = lock else {
        return Ok(None);
    };
    let plain = plaintext(owner, context, dir, name)?;
    if new {
        let exists = plain.as_ref().is_some_and(|plain| {
            let path = [dir.to_bytes(), b"/", plain].concat();
            CString::new(path).is_ok_and(|path| host_type(Host::Path(&path)).is_ok())
        });
        if !exists {
            return Err(ENOKEY);
        }
    }
    plain.map(Some).ok_or(errno::ENOENT)
}

/// The name the guest sees for the entry `name` of a directory whose lock
/// is `lock`: its no-key name if the directory is locked.
pub(crate) fn guest_name(lock: &Lock, name: &[u8]) -> Vec<u8> {
    match lock {
        Lock::Locked(owner, context) => nokey(owner, context, name, NAME_MAX),
        Lock::Plain | Lock::Unlocked => name.to_vec(),
    }
}

/// readdir of the directory `fd`: no-key names if it is locked.
pub(super) fn list(fd: i32, entries: &mut [super::dir::Entry]) -> Result<(), Errno> {
    if !locking()? {
        return Ok(());
    }
    let Some((owner, context)) = locked(Host::Fd(fd))? else {
        return Ok(());
    };
    for entry in entries {
        if entry.name != b"." && entry.name != b".." {
            entry.name = nokey(owner, &context, &entry.name, NAME_MAX);
        }
    }
    Ok(())
}

/// `fscrypt_get_symlink`: a locked symlink's target is its no-key form.
pub(crate) fn link_target(link: &CStr, target: Vec<u8>) -> Result<Vec<u8>, Errno> {
    if !locking()? {
        return Ok(target);
    }
    Ok(match locked(Host::Path(link))? {
        Some((owner, context)) => nokey(owner, &context, &target, SYMLINK_MAX),
        None => target,
    })
}

/// Before the entry `host` is unlinked or removed: the inode of a policy
/// root it may be, to report to [`removed`] once it is gone.
pub(super) fn removing(host: &CStr) -> Result<Option<u64>, Errno> {
    if !locking()? || context(Host::Path(host)).is_none() {
        return Ok(None);
    }
    Ok(Some(host_stat(Host::Path(host))?.st_ino))
}

/// After [`removing`]'s entry is gone: while a key is absent, a root that
/// went with it no longer keeps lookups asking.
pub(super) fn removed(inode: Option<u64>) -> Result<(), Errno> {
    match (inode, owner()?) {
        (Some(inode), Some(owner)) => owner.removed(inode).map_err(io),
        _ => Ok(()),
    }
}

/// Whether the host path `host`, of a guest path in `area`, is off the data
/// filesystem, so that it has no policy. Kernfs holds synthetic nodes and
/// recorded values. A read-only bind can still name data, so image paths
/// qualify only under a root on a separate filesystem. /metadata and /cache
/// are the guest's own filesystems, which the fstab gives no encryption.
pub(crate) fn off_data(host: &std::path::Path, area: crate::vfs::Area) -> Result<bool, Errno> {
    if area == crate::vfs::Area::Kernfs {
        return Ok(true);
    }
    if super::regular_file::sibling(host)?.is_some() {
        return Ok(true);
    }
    static IMAGE_DEVICE: OnceLock<Option<u64>> = OnceLock::new();
    if area != crate::vfs::Area::Image
        || !crate::vfs::read_only_root()
        || !host.starts_with(crate::vfs::root())
    {
        return Ok(false);
    }
    let Some(owner) = owner()? else {
        return Ok(true);
    };
    let image = IMAGE_DEVICE.get_or_init(|| {
        use std::os::unix::fs::MetadataExt;
        std::fs::metadata(crate::vfs::root()).ok().map(|m| m.dev())
    });
    Ok(image.is_some_and(|device| device != owner.device()))
}

/// `fscrypt_file_open` (also for execve) and `fscrypt_prepare_setattr` of a
/// size: a locked regular file can neither be opened nor truncated. Nothing
/// off the data filesystem ([`off_data`]) or below an encrypted directory
/// whose key is present is locked.
pub(super) fn open(resolved: &crate::vfs::Resolved) -> Result<(), Errno> {
    let host = resolved.host.as_c_str();
    if !resolved.unlocked
        && locking()?
        && !off_data(
            std::path::Path::new(std::ffi::OsStr::from_bytes(host.to_bytes())),
            resolved.area,
        )?
        && let Ok(stat) = host_stat(Host::Path(host))
        && stat.st_mode & libc::S_IFMT == libc::S_IFREG
        // Writable binds can point outside DATA. Only the policy owner's
        // filesystem can supply an encrypted regular file.
        && owner()?.is_some_and(|owner| owner.device() == stat.st_dev as u64)
        && locked(Host::Path(host))?.is_some()
    {
        return Err(ENOKEY);
    }
    Ok(())
}

fn existing(fd: i32) -> Result<Vec<u8>, Errno> {
    if !active()? {
        return Err(errno::ENODATA);
    }
    context(Host::Fd(fd)).ok_or(errno::ENODATA)
}

/// `struct fscrypt_key_specifier`: type, reserved, then the descriptor or
/// identifier in a 32-byte union.
fn spec(bytes: &[u8]) -> Result<Spec, Errno> {
    let word = |at: usize| u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap());
    match (word(0), word(4)) {
        (1, 0) => Ok(Spec::Descriptor(bytes[8..16].try_into().unwrap())),
        (2, 0) => Ok(Spec::Identifier(bytes[8..24].try_into().unwrap())),
        _ => Err(errno::EINVAL),
    }
}

fn zero(bytes: &[u8]) -> Result<(), Errno> {
    if bytes.iter().all(|byte| *byte == 0) {
        Ok(())
    } else {
        Err(errno::EINVAL)
    }
}

/// `fscrypt_ioctl_add_key`: a v2 key is known by the identifier derived
/// from it, which is returned, and held by each user who adds it.
fn add_key(owner: &Owner, arg: u64, id: &Identity) -> Result<i64, Errno> {
    let argument = super::user_memory::read_exact(arg, 80)?;
    let spec = spec(&argument[..40])?;
    zero(&argument[48..80])?;
    if matches!(spec, Spec::Descriptor(_)) && !capable(id, CAP_SYS_ADMIN) {
        return Err(errno::EACCES);
    }
    let word = |at: usize| u32::from_le_bytes(argument[at..at + 4].try_into().unwrap());
    let (raw_size, key_id) = (word(40), word(44));
    if key_id != 0 {
        // A "fscrypt-provisioning" key by serial: no process keyring holds
        // one, as add_key(2) is not served.
        return Err(if raw_size != 0 { errno::EINVAL } else { ENOKEY });
    }
    if !(16..=64).contains(&raw_size) {
        return Err(errno::EINVAL);
    }
    let raw = super::user_memory::read_exact(arg + 80, raw_size as usize)?;
    match spec {
        Spec::Descriptor(_) => owner.add_key(spec, None).map_err(io)?,
        Spec::Identifier(_) => {
            let identifier = aim_storage::fscrypt::key_identifier(&raw);
            owner
                .add_key(Spec::Identifier(identifier), Some(id.uid[attrs::FS]))
                .map_err(io)?;
            super::user_memory::write_exact(arg + 8, &identifier)?;
        }
    }
    Ok(0)
}

/// `fscrypt_ioctl_remove_key[_all_users]`. A removed key is gone at once:
/// files stay readable, so none keeps it busy.
fn remove_key(owner: &Owner, arg: u64, all_users: bool, id: &Identity) -> Result<i64, Errno> {
    let argument = super::user_memory::read_exact(arg, 64)?;
    let spec = spec(&argument[..40])?;
    zero(&argument[44..64])?;
    if (matches!(spec, Spec::Descriptor(_)) || all_users) && !capable(id, CAP_SYS_ADMIN) {
        return Err(errno::EACCES);
    }
    let flags: u32 = match owner
        .remove_key(spec, id.uid[attrs::FS], all_users)
        .map_err(io)?
    {
        Removal::NotAdded => return Err(ENOKEY),
        Removal::OtherUsers => 0x2,
        Removal::Removed => 0,
    };
    super::user_memory::write_exact(arg + 40, &flags.to_le_bytes())?;
    Ok(0)
}

/// `fscrypt_ioctl_get_key_status`.
fn key_status(owner: &Owner, arg: u64, id: &Identity) -> Result<i64, Errno> {
    let argument = super::user_memory::read_exact(arg, 64)?;
    let spec = spec(&argument[..40])?;
    zero(&argument[40..64])?;
    let mut out = [0u8; 64];
    let (status, flags, users) = match owner.key_status(spec, id.uid[attrs::FS]).map_err(io)? {
        None => (1u32, 0u32, 0),
        Some(status) => (2, status.added_by_self as u32, status.users),
    };
    for (at, word) in [status, flags, users].into_iter().enumerate() {
        out[at * 4..at * 4 + 4].copy_from_slice(&word.to_le_bytes());
    }
    super::user_memory::write_exact(arg + 64, &out)?;
    Ok(0)
}

/// The request's answer if it is an fscrypt ioctl on a file of a
/// filesystem that has fscrypt (ext4 here, writable).
pub(super) fn ioctl(fd: i32, request: u64, arg: u64) -> Option<i64> {
    ioctl_as(fd, request, arg, &super::cred::current())
}

fn ioctl_as(fd: i32, request: u64, arg: u64, id: &Identity) -> Option<i64> {
    if !matches!(
        request,
        SET_POLICY
            | GET_POLICY
            | GET_POLICY_EX
            | ADD_KEY
            | REMOVE_KEY
            | REMOVE_KEY_ALL_USERS
            | GET_KEY_STATUS
            | GET_NONCE
    ) || !super::fileattr::ext4(fd)
    {
        return None;
    }
    let owner = match owner() {
        Ok(Some(owner)) => owner,
        Ok(None) => return None,
        Err(error) => return Some(-(error as i64)),
    };
    match super::regular_file::fd_sibling(fd) {
        Ok(None) => {}
        Ok(Some(_)) => return Some(-(errno::EOPNOTSUPP as i64)),
        Err(error) => return Some(-(error as i64)),
    }
    let result = match request {
        SET_POLICY => set_policy(owner, fd, arg, id),
        GET_POLICY => existing(fd).and_then(|context| {
            let policy = policy(&context).ok_or(errno::EINVAL)?;
            // `fscrypt_ioctl_get_policy`: only v1 fits.
            if policy[0] != 0 {
                return Err(errno::EINVAL);
            }
            super::user_memory::write_exact(arg, &policy).map(|_| 0)
        }),
        GET_POLICY_EX => super::user_memory::read_exact(arg, 8).and_then(|size| {
            let available = u64::from_le_bytes(size.try_into().unwrap());
            let policy = policy(&existing(fd)?).ok_or(errno::EINVAL)?;
            if available < policy.len() as u64 {
                return Err(EOVERFLOW);
            }
            let out = [&(policy.len() as u64).to_le_bytes()[..], &policy].concat();
            super::user_memory::write_exact(arg, &out).map(|_| 0)
        }),
        GET_NONCE => existing(fd).and_then(|context| {
            policy(&context).ok_or(errno::EINVAL)?;
            super::user_memory::write_exact(arg, &context[context.len() - NONCE..]).map(|_| 0)
        }),
        ADD_KEY => add_key(owner, arg, id),
        REMOVE_KEY => remove_key(owner, arg, false, id),
        REMOVE_KEY_ALL_USERS => remove_key(owner, arg, true, id),
        _ => key_status(owner, arg, id),
    };
    Some(result.unwrap_or_else(|error| -(error as i64)))
}

/// Ported from xfstests' encryption group (generic/395-399, 429 and the
/// key removal of 580) and `fscrypt.rst`'s error table.
#[cfg(test)]
mod tests;
