//! Directories vold prepares, as the original's FsCrypt.cpp and
//! VolumeManager.cpp lay them out: made with their modes and owners and,
//! with file-based encryption, given the policy of their user's DE or CE
//! key.

use std::io;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

use crate::fscrypt::{Ioctl, Policy, ensure_policy};

pub const AID_ROOT: u32 = 0;
pub const AID_SYSTEM: u32 = 1000;
pub const AID_MEDIA_RW: u32 = 1023;
pub const AID_SHELL: u32 = 2000;
pub const AID_EVERYBODY: u32 = 9997;
pub const AID_MISC: u32 = 9998;
pub const AID_USER_OFFSET: u32 = 100_000;

pub const STORAGE_FLAG_DE: i32 = 1;
pub const STORAGE_FLAG_CE: i32 = 2;

/// fs_prepare_dir: make `path` if needed and give it `mode` and owners.
pub fn prepare_dir(path: &Path, mode: u32, uid: u32, gid: u32) -> io::Result<()> {
    if let Some(st) = existing_dir(path)? {
        return prepare_existing(path, &st, mode, uid, gid);
    }
    create_dir(path, mode, uid, gid)
}

fn existing_dir(path: &Path) -> io::Result<Option<std::fs::Metadata>> {
    match std::fs::symlink_metadata(path) {
        Ok(st) => Ok(Some(st)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

// chown can clear set-ID bits. Repair mode after any ownership change.
fn prepare_existing(
    path: &Path,
    st: &std::fs::Metadata,
    mode: u32,
    uid: u32,
    gid: u32,
) -> io::Result<()> {
    if !st.is_dir() {
        return Err(io::Error::from_raw_os_error(libc::ENOTDIR));
    }
    if st.uid() != uid || st.gid() != gid {
        std::os::unix::fs::chown(path, Some(uid), Some(gid))?;
    } else if st.mode() & 0o7777 == mode {
        return Ok(());
    }
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
}

fn create_dir(path: &Path, mode: u32, uid: u32, gid: u32) -> io::Result<()> {
    match std::fs::DirBuilder::new().mode(mode & 0o777).create(path) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            return prepare_existing(path, &std::fs::symlink_metadata(path)?, mode, uid, gid);
        }
        Err(e) => return Err(e),
    }
    std::os::unix::fs::chown(path, Some(uid), Some(gid))?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
}

/// prepare_dir_with_policy: an existing directory is prepared, then given
/// `policy` or checked to have it; a new one is prepared and given it as
/// `<dir>.new`, then renamed, so it is never seen without it.
pub fn prepare_dir_with_policy(
    kernel: &impl Ioctl,
    path: &Path,
    mode: u32,
    uid: u32,
    gid: u32,
    policy: Option<&Policy>,
) -> io::Result<()> {
    let ensure = |dir: &Path| policy.map_or(Ok(()), |p| ensure_policy(kernel, p, dir));
    if let Some(st) = existing_dir(path)? {
        prepare_existing(path, &st, mode, uid, gid)?;
        return ensure(path);
    }
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".new");
    let tmp = PathBuf::from(tmp);
    if tmp.exists() {
        std::fs::remove_dir_all(&tmp)?;
    }
    prepare_dir(&tmp, mode, uid, gid)?;
    ensure(&tmp)?;
    std::fs::rename(&tmp, path)
}

/// A symlink `link` -> `target`, replacing a different one, or the empty
/// directories init.rc makes where vold would mount (`mkdir
/// /mnt/pass_through/0/emulated/0`).
pub fn link(target: &str, link: &Path) -> io::Result<()> {
    if std::fs::read_link(link).is_ok_and(|t| t == Path::new(target)) {
        return Ok(());
    }
    match std::fs::symlink_metadata(link) {
        Ok(m) if m.is_dir() => remove_empty_dirs(link)?,
        Ok(_) => std::fs::remove_file(link)?,
        Err(_) => {}
    }
    std::os::unix::fs::symlink(target, link)
}

/// Remove a tree that holds nothing but directories; fail on anything else.
fn remove_empty_dirs(dir: &Path) -> io::Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let path = entry?.path();
        if std::fs::symlink_metadata(&path)?.is_dir() {
            remove_empty_dirs(&path)?;
        }
    }
    std::fs::remove_dir(dir)
}

/// Where a volume's per-user data lives: internal storage (`/data`) or an
/// adopted volume (`/mnt/expand/<uuid>`).
fn volume_root(uuid: Option<&str>) -> PathBuf {
    match uuid.filter(|u| !u.is_empty()) {
        Some(u) => PathBuf::from(format!("/mnt/expand/{u}")),
        None => PathBuf::from("/data"),
    }
}

/// The key whose policy a user directory gets.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Key {
    /// None: the directory inherits its parent's.
    Inherit,
    De,
    Ce,
}

/// The per-user directories vold owns on a volume (FsCrypt.cpp's
/// prepare and destroy lists), with their mode, owner and key.
fn user_storage_dirs(
    uuid: Option<&str>,
    user: u32,
    flags: i32,
) -> Vec<(PathBuf, u32, u32, u32, Key)> {
    let internal = uuid.is_none_or(str::is_empty);
    let root = volume_root(uuid);
    let mut dirs: Vec<(PathBuf, u32, u32, u32, Key)> = Vec::new();
    if flags & STORAGE_FLAG_DE != 0 {
        if internal {
            dirs.push((
                format!("/data/system/users/{user}").into(),
                0o700,
                AID_SYSTEM,
                AID_SYSTEM,
                Key::Inherit,
            ));
            dirs.push((
                format!("/data/misc/profiles/cur/{user}").into(),
                0o771,
                AID_SYSTEM,
                AID_SYSTEM,
                Key::Inherit,
            ));
            dirs.push((
                format!("/data/system_de/{user}").into(),
                0o770,
                AID_SYSTEM,
                AID_SYSTEM,
                Key::De,
            ));
            dirs.push((
                format!("/data/vendor_de/{user}").into(),
                0o771,
                AID_ROOT,
                AID_ROOT,
                Key::De,
            ));
        }
        dirs.push((
            root.join(format!("misc_de/{user}")),
            0o1771,
            AID_SYSTEM,
            AID_MISC,
            Key::De,
        ));
        dirs.push((
            root.join(format!("user_de/{user}")),
            0o771,
            AID_SYSTEM,
            AID_SYSTEM,
            Key::De,
        ));
    }
    if flags & STORAGE_FLAG_CE != 0 {
        if internal {
            dirs.push((
                format!("/data/system_ce/{user}").into(),
                0o770,
                AID_SYSTEM,
                AID_SYSTEM,
                Key::Ce,
            ));
            dirs.push((
                format!("/data/vendor_ce/{user}").into(),
                0o771,
                AID_ROOT,
                AID_ROOT,
                Key::Ce,
            ));
        }
        dirs.push((
            root.join(format!("media/{user}")),
            0o2770,
            AID_MEDIA_RW,
            AID_MEDIA_RW,
            Key::Ce,
        ));
        dirs.push((
            root.join(format!("misc_ce/{user}")),
            0o1771,
            AID_SYSTEM,
            AID_MISC,
            Key::Ce,
        ));
        // User 0's internal CE app data is /data/data (bound on /data/user/0).
        let user_ce = if internal && user == 0 {
            PathBuf::from("/data/data")
        } else {
            root.join(format!("user/{user}"))
        };
        dirs.push((user_ce, 0o771, AID_SYSTEM, AID_SYSTEM, Key::Ce));
    }
    dirs
}

/// `fscrypt_prepare_user_storage`: the user's directories, those of a key
/// with its policy (`de`, `ce`; None without FBE). Returns the prepared
/// directories.
pub fn prepare_user_storage(
    kernel: &impl Ioctl,
    uuid: Option<&str>,
    user: u32,
    flags: i32,
    de: Option<&Policy>,
    ce: Option<&Policy>,
) -> io::Result<Vec<PathBuf>> {
    let dirs = user_storage_dirs(uuid, user, flags);
    for (path, mode, uid, gid, key) in &dirs {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        match key {
            Key::Inherit => prepare_dir(path, *mode, *uid, *gid)?,
            Key::De => prepare_dir_with_policy(kernel, path, *mode, *uid, *gid, de)?,
            Key::Ce => prepare_dir_with_policy(kernel, path, *mode, *uid, *gid, ce)?,
        }
    }
    // FsCrypt.cpp delegates per-user subdirectories to the original helper.
    let status = std::process::Command::new("/system/bin/vold_prepare_subdirs")
        .args([
            "prepare",
            uuid.unwrap_or(""),
            &user.to_string(),
            &flags.to_string(),
        ])
        .status()?;
    if !status.success() {
        return Err(io::Error::other(format!("vold_prepare_subdirs: {status}")));
    }
    Ok(dirs.into_iter().map(|d| d.0).collect())
}

/// `fscrypt_destroy_user_storage` without keys: the original helper clears
/// its per-user subdirectories, then each of the user's directories is
/// removed. installd and system_server have emptied them already; one that
/// is gone is not an error, one that cannot go is.
pub fn destroy_user_storage(uuid: Option<&str>, user: u32, flags: i32) -> io::Result<Vec<PathBuf>> {
    let status = std::process::Command::new("/system/bin/vold_prepare_subdirs")
        .args([
            "destroy",
            uuid.unwrap_or(""),
            &user.to_string(),
            &flags.to_string(),
        ])
        .status()?;
    if !status.success() {
        return Err(io::Error::other(format!("vold_prepare_subdirs: {status}")));
    }
    let mut removed = Vec::new();
    let mut failure = None;
    // User 0's CE storage is /data/data itself, never removed.
    for (path, ..) in user_storage_dirs(uuid, user, flags)
        .into_iter()
        .rev()
        .filter(|d| d.0 != Path::new("/data/data"))
    {
        match std::fs::remove_dir(&path) {
            Ok(()) => removed.push(path),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => {
                log::error!("failed to destroy {}: {e}", path.display());
                failure.get_or_insert(e);
            }
        }
    }
    failure.map_or(Ok(removed), Err)
}

/// `fscrypt_init_user0` after its keys: `prepare_special_dirs` and user
/// 0's DE storage. /data/data gets user 0's CE policy when that key was
/// just created (`ce`), else later with the rest of CE storage; a new
/// /data/media/obb gets the system DE policy (`device`). The original
/// bind-mounts /data/data onto /data/user/0, a mount /data's shared
/// propagation shows every process and init's data mirror (zygote finds
/// apps' CE storage there). Mounts on the syscall layer are per process,
/// so that bind is an entry of guest-init's path map, and vold checks that
/// it is there.
pub fn init_user0(
    kernel: &impl Ioctl,
    de: Option<&Policy>,
    ce: Option<&Policy>,
    device: Option<&Policy>,
) -> io::Result<Vec<PathBuf>> {
    let data = Path::new("/data/data");
    if ce.is_some() {
        if let Err(e) = prepare_dir_with_policy(kernel, data, 0o771, AID_SYSTEM, AID_SYSTEM, ce) {
            // It may be left with another policy by an interrupted first
            // boot.
            log::warn!("{e}; recreating {}", data.display());
            std::fs::remove_dir(data)?;
            prepare_dir_with_policy(kernel, data, 0o771, AID_SYSTEM, AID_SYSTEM, ce)?;
        }
    } else {
        prepare_dir(data, 0o771, AID_SYSTEM, AID_SYSTEM)?;
    }
    let (data, user0) = (
        std::fs::metadata("/data/data")?,
        std::fs::metadata("/data/user/0")?,
    );
    if (data.dev(), data.ino()) != (user0.dev(), user0.ino()) {
        return Err(io::Error::other(
            "/data/user/0 is not /data/data: the path map has no bind for it",
        ));
    }
    prepare_dir(Path::new("/data/media"), 0o770, AID_MEDIA_RW, AID_MEDIA_RW)?;
    // An existing /data/media/obb may be unencrypted (b/64566063).
    let obb = Path::new("/data/media/obb");
    if obb.exists() {
        prepare_dir(obb, 0o770, AID_MEDIA_RW, AID_MEDIA_RW)?;
    } else {
        prepare_dir_with_policy(kernel, obb, 0o770, AID_MEDIA_RW, AID_MEDIA_RW, device)?;
    }
    prepare_user_storage(kernel, None, 0, STORAGE_FLAG_DE, de, None)
}

/// The lower (data) path of an app directory named under a volume's
/// visible path, `/storage/emulated/<user>/Android/...`.
pub fn lower_path(path: &str) -> Option<PathBuf> {
    let rest = path.strip_prefix("/storage/emulated/")?;
    Some(PathBuf::from(format!("/data/media/{rest}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn app_dirs_live_in_data_media() {
        assert_eq!(
            lower_path("/storage/emulated/0/Android/data/com.example"),
            Some(PathBuf::from("/data/media/0/Android/data/com.example"))
        );
        assert_eq!(lower_path("/mnt/expand/x"), None);
    }

    #[test]
    fn prepared_dirs_get_modes() {
        let dir = std::env::temp_dir().join(format!("vold-test-{}", std::process::id()));
        let d = dir.join("x");
        std::fs::create_dir_all(&dir).unwrap();
        // Owner changes need root; keep our own ids.
        let (uid, gid) = unsafe { (libc::getuid(), libc::getgid()) };
        prepare_dir(&d, 0o1771, uid, gid).unwrap();
        prepare_dir(&d, 0o770, uid, gid).unwrap();
        let mode = std::fs::metadata(&d).unwrap().permissions().mode() & 0o7777;
        assert_eq!(mode, 0o770);
        let alias = dir.join("alias");
        std::os::unix::fs::symlink(&d, &alias).unwrap();
        assert_eq!(
            prepare_dir(&alias, 0o700, uid, gid)
                .unwrap_err()
                .raw_os_error(),
            Some(libc::ENOTDIR)
        );
        assert_eq!(std::fs::metadata(&d).unwrap().mode() & 0o7777, 0o770);
        link("/a", &dir.join("l")).unwrap();
        link("/b", &dir.join("l")).unwrap();
        assert_eq!(std::fs::read_link(dir.join("l")).unwrap(), Path::new("/b"));
        // init.rc's empty directories give way; a file in them does not.
        std::fs::create_dir_all(dir.join("m/0")).unwrap();
        link("/c", &dir.join("m")).unwrap();
        assert_eq!(std::fs::read_link(dir.join("m")).unwrap(), Path::new("/c"));
        std::fs::create_dir_all(dir.join("n/0")).unwrap();
        std::fs::write(dir.join("n/0/f"), b"").unwrap();
        assert!(link("/c", &dir.join("n")).is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }
}
