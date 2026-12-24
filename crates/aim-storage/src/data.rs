//! The guest's writable data: one case-sensitive APFS image per data
//! directory, `<data>.asif` beside it, mounted hidden at `<data>` while a
//! boot runs (docs/storage.md).
//!
//! - **Created on demand** as a sparse image (ASIF) that occupies only what
//!   the guest wrote, as an APFS clone of a template (a prepared image,
//!   the `userdata` build node's) where there is one, which costs nothing,
//!   or made empty. Its size, what the guest sees as `/data`'s, is only a
//!   [`ceiling`]: the size of the host volume holding it, to which an
//!   image found smaller is grown at attach. The Mac's free space is the
//!   real limit; the guest's syscall layer keeps it from taking the last of
//!   it (`aim-linux-abi`'s `sys/space.rs`).
//! - **Space returns:** APFS TRIMs freed blocks, and an ASIF image punches
//!   them out of its file. A sparse bundle keeps them (neither TRIM nor
//!   `hdiutil compact` frees its bands on macOS 26 and later), which is why
//!   this is not one. APFS only TRIMs once a 32nd of its container has
//!   been freed, so at stop, when the file holds more than
//!   [`RECLAIM_THRESHOLD`] beyond what the volume uses, a 24th of it is
//!   allocated (not written) and freed again, and a full sync commits
//!   that: APFS then TRIMs everything free ("compaction"). It does so in
//!   the background, 1 to 2 s later, and an unmount before that drops it,
//!   so the stop waits until the file has shrunk (#3245). The
//!   container is as large as the Mac's volume, and an allocation in it
//!   gets no more than the Mac has free: on a Mac with less free than a
//!   24th of its volume, compaction frees in several rounds.
//! - **One user:** the attaching process holds an exclusive lock on
//!   `<data>.lock` (the disk image helper locks the image file itself). An
//!   attachment found at the next start belongs to a process
//!   that died without detaching (a crash); it is detached, and the image
//!   attached again, which lets APFS replay its journal.

use std::fs::{self, File};
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::disk::{self, Attach};

const VOLUME: &str = "aim-data";
/// Space the image's file may hold beyond the volume's use before a stop
/// compacts it.
pub const RECLAIM_THRESHOLD: u64 = 512 << 20;
/// The part of its container APFS frees before it TRIMs is a 32nd
/// (measured on macOS 27: of a 64 GB container, 1.75 GiB freed stay in the
/// file and 2 GiB are returned; of 16 GB, 300 MB stay and 700 MB return);
/// compaction frees a 24th.
const TRIM_BATCH_DIVISOR: u64 = 24;
/// How long APFS's TRIM is waited for after compaction.
const TRIM_PATIENCE: Duration = Duration::from_secs(10);
/// The image's file is done shrinking once it kept its size this long: what
/// was freed last returns at once, the rest with a scan 1 to 2 s later.
const TRIM_SETTLED: Duration = Duration::from_millis(2500);
/// How long a busy volume is waited for at detach.
const PATIENCE: Duration = Duration::from_secs(20);
/// How long a synced volume is waited for at stop. The security agent
/// keeps a boot's freshly written files open longer than a stop should
/// wait (still scanning after 21 s); a remaining dissenter keeps the image
/// attached and is reported rather than forced away.
const SYNCED_PATIENCE: Duration = Duration::from_secs(2);

/// The size the data image `image` may reach: that of the host volume
/// holding it.
pub fn ceiling(image: &Path) -> Result<u64, String> {
    let host = image.parent().unwrap_or(Path::new("."));
    disk::capacity(host).ok_or_else(|| format!("{}: no volume size", host.display()))
}

/// The image of the data directory `dir`.
pub fn image_of(dir: &Path) -> PathBuf {
    let mut name = dir.file_name().unwrap_or_default().to_os_string();
    name.push(".asif");
    dir.with_file_name(name)
}

/// The boot's runtime directory of the data directory `dir` (guest-init's
/// `/dev`, sockets, identities and logs), beside it rather than in the
/// image: a boot lays it out, and starts, while the image is attached.
pub fn runtime_of(dir: &Path) -> PathBuf {
    let mut name = dir.file_name().unwrap_or_default().to_os_string();
    name.push(".run");
    dir.with_file_name(name)
}

/// The keychain file of a throwaway data directory `dir` (a test's, the
/// build's), beside it: its users' CE secrets go with it instead of
/// staying in the Mac user's keychain (ADR 0016).
pub fn keychain_of(dir: &Path) -> PathBuf {
    let mut name = dir.file_name().unwrap_or_default().to_os_string();
    name.push(".keychain");
    dir.with_file_name(name)
}

fn lock_of(dir: &Path) -> PathBuf {
    let mut name = dir.file_name().unwrap_or_default().to_os_string();
    name.push(".lock");
    dir.with_file_name(name)
}

#[derive(Debug)]
struct DataLock(File);

impl Drop for DataLock {
    fn drop(&mut self) {
        // Only this owner uses the lock. A parallel spawn may still hold a
        // fork-inherited descriptor before exec, so close alone is too late.
        loop {
            if unsafe { libc::flock(self.0.as_raw_fd(), libc::LOCK_UN) } == 0 {
                break;
            }
            let error = std::io::Error::last_os_error();
            if error.kind() != std::io::ErrorKind::Interrupted {
                eprintln!("aim-storage: unlocking data image: {error}");
                break;
            }
        }
    }
}

fn lock(dir: &Path) -> Result<DataLock, String> {
    let path = lock_of(dir);
    let lock = File::create(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    // SAFETY: flock on an open descriptor.
    if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        return Err(format!(
            "{}: in use by another guest-init",
            image_of(dir).display()
        ));
    }
    Ok(DataLock(lock))
}

/// Why an attachment of a data image is detached without its
/// [`DataImage`].
#[derive(Clone, Copy)]
enum Leftover {
    /// Found at attach or removal: its process died without detaching it.
    Stale,
    /// Handed off by guest-init ([`DataImage::handoff_detach`]) to its
    /// process owner, which detaches it once guest-init has exited.
    HandedOff,
}

impl Leftover {
    fn note(self, image: &Path, device: &str) -> String {
        match self {
            Self::Stale => format!(
                "aim-storage: {} was left attached ({device}); detaching it",
                image.display()
            ),
            Self::HandedOff => format!(
                "aim-storage: detaching {} ({device}) handed off by its guest-init",
                image.display()
            ),
        }
    }
}

fn detach_image(dir: &Path, leftover: Leftover) -> Result<(), String> {
    let image = image_of(dir);
    let attachments = disk::attachments_of(&image)?;
    // A mounted volume must not be removed just because one inventory missed
    // its backing. Keep the data lock while checking the independent inventory.
    if attachments.is_empty() && disk::is_mount_point(dir) {
        for device in disk::leftover_devices(&image, dir)? {
            disk::detach(&device, PATIENCE)?;
        }
    }
    for attached in attachments {
        if attached.shadow.is_some() || attached.mounts.iter().any(|mount| mount != dir) {
            return Err(format!(
                "{}: attachment has a foreign mount or shadow",
                image.display()
            ));
        }
        eprintln!("{}", leftover.note(&image, &attached.device));
        // A stop's; the next boot does not wait for a crashed one's.
        if matches!(leftover, Leftover::HandedOff) && !attached.mounts.is_empty() {
            compact(dir, &image);
        }
        disk::detach(&attached.device, PATIENCE)?;
    }
    if disk::is_mount_point(dir) {
        return Err(format!(
            "{}: DATA mount remains attached or is unrelated",
            dir.display()
        ));
    }
    Ok(())
}

/// Detaches only the exact backing image of `dir` that guest-init handed
/// off, after it has exited. The data lock excludes a live guest; no image
/// is created.
pub fn detach_existing(dir: &Path) -> Result<(), String> {
    if !image_of(dir).try_exists().map_err(|e| e.to_string())? {
        return Ok(());
    }
    let dir = mount_point(dir)?;
    let _lock = lock(&dir)?;
    detach_image(&dir, Leftover::HandedOff)
}

/// `dir` with its parent resolved, which is where its image is mounted (the
/// mount point must be a real path: linux-run's path maps compare host
/// paths).
pub fn mount_point(dir: &Path) -> Result<PathBuf, String> {
    let (Some(parent), Some(name)) = (dir.parent(), dir.file_name()) else {
        return Err(format!("{}: not a data directory path", dir.display()));
    };
    let parent = if parent.as_os_str().is_empty() {
        Path::new(".")
    } else {
        parent
    };
    fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
    let parent = fs::canonicalize(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
    Ok(parent.join(name))
}

/// An attached data image; dropping it detaches it.
#[derive(Debug)]
pub struct DataImage {
    dir: PathBuf,
    image: PathBuf,
    device: Option<String>,
    _lock: DataLock,
}

/// The empty data image among the data templates.
pub const EMPTY_TEMPLATE: &str = "empty.asif";

/// Where a data template keeps its files, laid out as the volume (`data/`
/// is the guest's `/data`): outside the guest's view until guest-init
/// places them, once their directories have their file-based encryption
/// policies, which a new data directory's keys make (ADR 0016).
pub const TEMPLATE_FILES: &str = "template";
/// A clone has no guest state until its image and SKU are confirmed.
pub const PENDING_TEMPLATE: &str = "pending-template";
pub const PARSER_CACHE: &str = "data/system/package_cache";
pub const PARSER_CONFIG: &str = "parser-config";

/// PMS resolves resources during parsing, before it writes its parcels.
pub fn parser_config(locale: Option<String>, density: Option<String>) -> Option<String> {
    let locale = locale?;
    let density = density?.parse::<u32>().ok()?;
    (!locale.is_empty() && density > 0).then(|| format!("{locale}\n{density}"))
}

/// The name of the data template a build-time first boot of the system
/// image of identity `image` made for a device of `sku` (the SKU makes
/// system features, which the template's package state depends on).
pub fn template_name(image: &str, sku: Option<&str>) -> String {
    let image = &image[..image.len().min(16)];
    match sku {
        Some(sku) => format!("userdata-v2-{image}-{sku}.asif"),
        None => format!("userdata-v2-{image}.asif"),
    }
}

/// A single staged variant can attach while the host discovers its SKU.
/// With multiple variants, select the exact one before cloning.
pub fn sole_template(dir: &Path, image: &str) -> Option<PathBuf> {
    let name = template_name(image, None);
    let prefix = name.strip_suffix(".asif")?;
    let mut found = None;
    for entry in fs::read_dir(dir).ok()? {
        let entry = entry.ok()?;
        let file = entry.file_name();
        let Some(suffix) = file.to_str()?.strip_prefix(prefix) else {
            continue;
        };
        if suffix == ".asif" || (suffix.starts_with('-') && suffix.ends_with(".asif")) {
            if found.is_some() || !entry.file_type().ok()?.is_file() {
                return None;
            }
            found = Some(entry.path());
        }
    }
    found
}

/// Atomically admit the matching tree. An interrupted clone remains gated
/// on restart, and a rejected tree is never visible to template placement.
pub fn admit_template(
    volume: &Path,
    expected: impl FnOnce() -> Option<String>,
) -> std::io::Result<()> {
    let pending = volume.join(PENDING_TEMPLATE);
    if !pending.try_exists()? {
        return Ok(());
    }
    let expected = expected();
    for entry in fs::read_dir(&pending)? {
        let entry = entry?;
        let name = entry.file_name();
        if expected.as_deref().map(std::ffi::OsStr::new) == Some(name.as_os_str())
            && entry.file_type()?.is_dir()
        {
            fs::rename(entry.path(), volume.join(TEMPLATE_FILES))?;
        } else if name != "rejected" {
            // A crash during deletion must not leave an admissible partial tree.
            fs::rename(entry.path(), pending.join("rejected"))?;
        }
    }
    fs::remove_dir_all(pending)
}

/// The data template in `dir` (the `userdata` build node's output) a new
/// data directory starts from: the one made for the system image of
/// identity `image` and a device of `sku`, else the empty image.
pub fn template(dir: &Path, image: Option<&str>, sku: Option<&str>) -> Option<PathBuf> {
    image
        .map(|image| dir.join(template_name(image, sku)))
        .into_iter()
        .chain([dir.join(EMPTY_TEMPLATE)])
        .find(|t| t.is_file())
}

/// Makes an empty data image at `image`: one case-sensitive APFS volume
/// of up to its [`ceiling`].
pub fn create(image: &Path) -> Result<(), String> {
    disk::create_case_sensitive(image, &ceiling(image)?.to_string(), VOLUME)
}

/// Makes `image` a copy of the data image `template`: an APFS clone on the
/// template's volume. Written under another name first, so that an
/// interrupted copy leaves no image.
fn copy_template(template: &Path, image: &Path) -> Result<(), String> {
    let mut name = image.as_os_str().to_os_string();
    name.push(".part");
    let part = PathBuf::from(name);
    let _ = fs::remove_file(&part);
    // std's copy clones where it can (fclonefileat).
    fs::copy(template, &part).map_err(|e| format!("{}: {e}", template.display()))?;
    // A template may be immutable; the new guest's private image is writable.
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(&part, fs::Permissions::from_mode(0o600))
        .map_err(|e| format!("{}: {e}", part.display()))?;
    fs::rename(&part, image).map_err(|e| format!("{}: {e}", image.display()))
}

/// Boundaries of a successful split attach. Combined recovery commands
/// cannot distinguish device attachment from mounting.
pub struct AttachTiming {
    pub start: Instant,
    pub attached: Instant,
    pub mounted: Instant,
}

/// Mount the single APFS volume once diskutil attaches the device.
/// Keep the combined command for recovery and older layouts.
fn attach_volume(image: &Path, dir: &Path) -> Result<(String, Option<AttachTiming>), String> {
    let how = Attach::data(dir);
    let start = Instant::now();
    let attempt = match disk::attach(image, Attach::default()) {
        Ok(device) => {
            let attached = Instant::now();
            if let Err(error) = disk::mount_data(image, &device, dir) {
                // Never eject a reused device number or a foreign mount.
                let current = disk::attachments_of(image)?;
                if !current.iter().any(|a| {
                    a.device == device && a.shadow.is_none() && a.mounts.iter().all(|m| m == dir)
                }) {
                    return Err(format!("{error}; cannot confirm ownership of {device}"));
                }
                disk::detach(&device, PATIENCE).map_err(|e| format!("{error}; detach: {e}"))?;
                eprintln!("aim-storage: {error}; retrying with diskutil");
                disk::attach(image, how).map(|device| (device, None))
            } else {
                Ok((
                    device,
                    Some(AttachTiming {
                        start,
                        attached,
                        mounted: Instant::now(),
                    }),
                ))
            }
        }
        Err(error) => Err(error),
    };
    attempt.or_else(|first| {
        // A volume a crash left inconsistent: repair it, then retry.
        repair(image).map_err(|e| format!("{first}; repair: {e}"))?;
        disk::attach(image, how).map(|device| (device, None))
    })
}

impl DataImage {
    /// Attaches the image of `dir` at `dir`, making it first if needed: a
    /// copy of `template` where there is one, or an empty image.
    pub fn attach(dir: &Path, template: Option<&Path>) -> Result<Self, String> {
        Self::attach_timed(dir, template).map(|(image, _)| image)
    }

    /// Like attach, with phase boundaries for the boot trace.
    pub fn attach_timed(
        dir: &Path,
        template: Option<&Path>,
    ) -> Result<(Self, Option<AttachTiming>), String> {
        let dir = mount_point(dir)?;
        let image = image_of(&dir);
        let ceiling = ceiling(&image)?;
        let lock = lock(&dir)?;
        if !image.exists() {
            if fs::read_dir(&dir).is_ok_and(|mut d| d.next().is_some())
                && !disk::is_mount_point(&dir)
            {
                return Err(format!(
                    "{}: holds guest data from before data images (docs/storage.md); \
                     move it away or remove it",
                    dir.display()
                ));
            }
            match template {
                Some(template) => copy_template(template, &image)?,
                None => create(&image)?,
            }
        }
        detach_image(&dir, Leftover::Stale)?;
        fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        let (device, mut timing) = attach_volume(&image, &dir)?;
        // Own the attachment before any further fallible operation.
        let mut attached = Self {
            dir,
            image,
            device: Some(device),
            _lock: lock,
        };
        // Smaller than the host volume (made with an older ceiling, or
        // moved to a larger disk): grown while detached.
        if disk::capacity(&attached.dir).is_some_and(|size| size < ceiling) {
            disk::detach(attached.device.as_ref().unwrap(), PATIENCE)?;
            attached.device = None;
            timing = None;
            disk::resize(&attached.image, ceiling)?;
            attached.device = Some(disk::attach(&attached.image, Attach::data(&attached.dir))?);
        }
        Ok((attached, timing))
    }

    /// The mount point: the data directory.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn image(&self) -> &Path {
        &self.image
    }

    /// Transfers detach responsibility to the process owner. The caller
    /// keeps this value alive until the rest of its boot state is dropped,
    /// so the image lock is not released early. A reboot's next exec
    /// generation finds and normally detaches this exact image in `attach`;
    /// on exit, the parent owner does that after this process is gone.
    pub fn handoff_detach(&mut self) -> Result<(), String> {
        self.device.take().map(|_| ()).ok_or_else(|| {
            format!(
                "{}: no attached DATA image to hand off",
                self.image.display()
            )
        })
    }

    /// Detaches the image, compacting it first when it holds more than
    /// [`RECLAIM_THRESHOLD`] of freed space.
    pub fn detach(mut self) -> Result<(), String> {
        self.detach_now()
    }

    fn detach_now(&mut self) -> Result<(), String> {
        let Some(device) = self.device.as_ref() else {
            return Ok(());
        };
        compact(&self.dir, &self.image);
        let patience = match sync_volume(&self.dir) {
            Ok(()) => SYNCED_PATIENCE,
            Err(e) => {
                eprintln!("aim-storage: syncing {}: {e}", self.dir.display());
                PATIENCE
            }
        };
        disk::detach(device, patience)?;
        self.device = None;
        Ok(())
    }
}

impl Drop for DataImage {
    fn drop(&mut self) {
        if let Err(e) = self.detach_now() {
            eprintln!("aim-storage: detach {}: {e}", self.image.display());
        }
    }
}

/// Returns the space freed in the volume at `dir` to the Mac when its file
/// `image` holds more than [`RECLAIM_THRESHOLD`] of it. A failure keeps the
/// space in the image and is reported. For whoever is about to detach it
/// after its guest has ended.
pub fn compact(dir: &Path, image: &Path) {
    if let Ok(Usage {
        allocated,
        used: Some(used),
    }) = usage(dir)
        && allocated > used + RECLAIM_THRESHOLD
        && let Some(size) = disk::capacity(dir)
        && let Err(e) = release_to_trim(dir, size / TRIM_BATCH_DIVISOR)
            .and_then(|()| wait_for_trim(image, used + RECLAIM_THRESHOLD))
    {
        eprintln!("aim-storage: compacting {}: {e}", image.display());
    }
}

/// Allocates `total` bytes in the volume at `mount` (without writing
/// them), frees them and commits that, so that APFS TRIMs all free space
/// soon after: in one round where the volume has `total` free, else
/// in rounds of what it has. Each file is unlinked while open: a
/// preallocation released at close counts as nothing freed. Without the
/// full sync the TRIM waits for the next mount.
fn release_to_trim(mount: &Path, total: u64) -> Result<(), String> {
    let path = mount.join(".aim-trim");
    let root = File::open(mount).map_err(|e| format!("{}: {e}", mount.display()))?;
    let mut freed = 0;
    while freed < total {
        let file = File::options()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&path)
            .map_err(|e| format!("{}: {e}", path.display()))?;
        // As much as the volume has, if it has less.
        let mut store = libc::fstore_t {
            fst_flags: 0,
            fst_posmode: libc::F_PEOFPOSMODE,
            fst_offset: 0,
            fst_length: (total - freed) as i64,
            fst_bytesalloc: 0,
        };
        // SAFETY: an open descriptor and a local fstore_t.
        let status = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_PREALLOCATE, &mut store) };
        let error = std::io::Error::last_os_error();
        let removed = fs::remove_file(&path).map_err(|e| format!("{}: {e}", path.display()));
        drop(file);
        removed?;
        if status != 0 {
            return Err(format!("F_PREALLOCATE: {error}"));
        }
        if store.fst_bytesalloc <= 0 {
            return Err(format!("{}: no free space to allocate", mount.display()));
        }
        freed += store.fst_bytesalloc as u64;
        // SAFETY: an open descriptor.
        if unsafe { libc::fcntl(root.as_raw_fd(), libc::F_FULLFSYNC) } != 0 {
            return Err(format!("F_FULLFSYNC: {}", std::io::Error::last_os_error()));
        }
    }
    Ok(())
}

/// Waits until APFS's TRIM has brought the file `image` to at most `target`
/// bytes and is done with it.
fn wait_for_trim(image: &Path, target: u64) -> Result<(), String> {
    let start = Instant::now();
    let (mut size, mut since) = (u64::MAX, start);
    loop {
        let now = disk::allocated(image).map_err(|e| format!("{}: {e}", image.display()))?;
        if now != size {
            (size, since) = (now, Instant::now());
        }
        let expired = start.elapsed() >= TRIM_PATIENCE;
        if size <= target && (expired || since.elapsed() >= TRIM_SETTLED) {
            return Ok(());
        }
        if expired {
            return Err(format!(
                "APFS did not TRIM it: the file still holds {} MiB",
                size >> 20
            ));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Writes everything of the volume at `mount` to its disk and waits for
/// that (`sync_volume_np(3)`, a full sync).
fn sync_volume(mount: &Path) -> Result<(), String> {
    const SYNC_VOLUME_FULLSYNC: libc::c_int = 0x01;
    const SYNC_VOLUME_WAIT: libc::c_int = 0x02;
    unsafe extern "C" {
        fn sync_volume_np(path: *const libc::c_char, flags: libc::c_int) -> libc::c_int;
    }
    let path =
        std::ffi::CString::new(mount.as_os_str().as_encoded_bytes()).map_err(|e| e.to_string())?;
    // SAFETY: a NUL-terminated path; libSystem's function.
    let status = unsafe { sync_volume_np(path.as_ptr(), SYNC_VOLUME_FULLSYNC | SYNC_VOLUME_WAIT) };
    // It returns an errno value, not -1.
    if status != 0 {
        return Err(std::io::Error::from_raw_os_error(status).to_string());
    }
    Ok(())
}

/// Checks and repairs the APFS volumes of `image`, attached without a
/// mount.
fn repair(image: &Path) -> Result<(), String> {
    let device = disk::attach(image, Attach::default())?;
    let devices = disk::attachments_of(image)?
        .into_iter()
        .find(|a| a.device == device)
        .map(|a| a.devices)
        .unwrap_or_default();
    let mut result = Ok(());
    for volume in devices
        .iter()
        .filter(|d| d.trim_start_matches("/dev/disk").contains('s'))
    {
        let status = std::process::Command::new("fsck_apfs")
            .args(["-y", volume])
            .status()
            .map_err(|e| format!("fsck_apfs: {e}"));
        if !status.as_ref().is_ok_and(|s| s.success()) {
            result = Err(format!("fsck_apfs -y {volume} failed"));
        }
    }
    disk::detach(&device, PATIENCE)?;
    result
}

/// Removes the data directory `dir`, its image, its runtime directory and
/// its keychain file, detaching the image first. Nothing of it may be in
/// use.
pub fn remove(dir: &Path) -> Result<(), String> {
    let dir = mount_point(dir)?;
    let _lock = lock(&dir)?;
    let image = image_of(&dir);
    if image.exists() {
        detach_image(&dir, Leftover::Stale)?;
    }
    if disk::is_mount_point(&dir) {
        return Err(format!(
            "{}: refusing to remove an unrelated mount",
            dir.display()
        ));
    }
    if image.exists() {
        fs::remove_file(&image).map_err(|e| format!("{}: {e}", image.display()))?;
    }
    let _ = fs::remove_file(lock_of(&dir));
    let _ = fs::remove_dir_all(runtime_of(&dir));
    match fs::remove_file(keychain_of(&dir)) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            return Err(format!("{}: {e}", keychain_of(&dir).display()));
        }
        _ => {}
    }
    // Empty once detached; a plain directory from before data images
    // holds the data itself.
    match fs::remove_dir_all(&dir) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            Err(format!("{}: {e}", dir.display()))
        }
        _ => Ok(()),
    }
}

/// Space of a data image.
#[derive(Clone, Copy, Debug)]
pub struct Usage {
    /// What its file occupies on the host.
    pub allocated: u64,
    /// What the guest's files occupy, while it is attached.
    pub used: Option<u64>,
}

pub fn usage(dir: &Path) -> Result<Usage, String> {
    let dir = mount_point(dir)?;
    let image = image_of(&dir);
    let allocated = disk::allocated(&image).map_err(|e| format!("{}: {e}", image.display()))?;
    let used = disk::is_mount_point(&dir)
        .then(|| disk::used(&dir))
        .flatten();
    Ok(Usage { allocated, used })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_image_sits_beside_its_directory() {
        assert_eq!(
            image_of(Path::new("/t/boot/data")),
            PathBuf::from("/t/boot/data.asif")
        );
        assert_eq!(
            runtime_of(Path::new("/t/boot/data")),
            PathBuf::from("/t/boot/data.run")
        );
    }

    #[test]
    fn only_a_stale_attachment_reads_as_left_attached() {
        let image = Path::new("/t/boot/data.asif");
        assert!(
            Leftover::Stale
                .note(image, "/dev/disk9")
                .contains("was left attached")
        );
        let handed_off = Leftover::HandedOff.note(image, "/dev/disk9");
        assert!(!handed_off.contains("left attached"), "{handed_off}");
        assert!(handed_off.contains("/t/boot/data.asif (/dev/disk9)"));
    }

    #[test]
    fn a_template_of_the_sku_else_the_empty_one() {
        let dir = std::env::temp_dir().join(format!("aim-templates-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let image = "1104a3eb1b9101e6974dd1fff9a0fc2f";
        assert_eq!(template(&dir, Some(image), Some("light")), None);
        fs::write(dir.join(EMPTY_TEMPLATE), "").unwrap();
        let empty = Some(dir.join("empty.asif"));
        assert_eq!(template(&dir, Some(image), Some("light")), empty);
        fs::write(dir.join("userdata-v2-1104a3eb1b9101e6-light.asif"), "").unwrap();
        assert_eq!(
            template(&dir, Some(image), Some("light")),
            Some(dir.join("userdata-v2-1104a3eb1b9101e6-light.asif"))
        );
        assert_eq!(template(&dir, Some(image), None), empty);
        assert_eq!(
            template(&dir, Some("2104a3eb1b9101e6"), Some("light")),
            empty
        );
        assert_eq!(template(&dir, None, Some("light")), empty);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn staged_template_requires_an_exact_match_even_after_interruption() {
        let dir = std::env::temp_dir().join(format!("aim-staged-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let name = template_name("abcd", None);
        fs::write(dir.join(&name), "").unwrap();
        assert_eq!(sole_template(&dir, "abcd"), Some(dir.join(&name)));
        assert_eq!(sole_template(&dir, "ffff"), None);
        let other = template_name("abcd", Some("light"));
        fs::write(dir.join(&other), "").unwrap();
        assert_eq!(sole_template(&dir, "abcd"), None);
        let pending = dir.join(PENDING_TEMPLATE);
        let staged = dir.join(TEMPLATE_FILES);
        for (source, expected) in [
            (&*name, Some(other)),
            (&*name, None),
            ("rejected", Some(name.clone())),
        ] {
            fs::create_dir_all(pending.join(source)).unwrap();
            admit_template(&dir, || expected).unwrap();
            assert!(!staged.exists() && !pending.exists());
        }
        fs::create_dir_all(pending.join(&name)).unwrap();
        fs::write(pending.join(&name).join("file"), "ok").unwrap();
        admit_template(&dir, || Some(name)).unwrap();
        admit_template(&dir, || panic!("already admitted")).unwrap();
        assert_eq!(fs::read_to_string(staged.join("file")).unwrap(), "ok");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn data_lock_drop_does_not_wait_for_an_unrelated_fork_child() {
        const MARKER: &str = "DATA_LOCK_FORK_DROP_EXECUTED";
        if crate::inode_lease::tests::isolated_fork_fixture(
            "data::tests::data_lock_drop_does_not_wait_for_an_unrelated_fork_child",
            MARKER,
        ) {
            return;
        }
        struct Child(libc::pid_t);
        impl Drop for Child {
            fn drop(&mut self) {
                // SAFETY: this fixture's unreaped child, including on panic.
                unsafe {
                    libc::kill(self.0, libc::SIGKILL);
                    libc::waitpid(self.0, std::ptr::null_mut(), 0);
                }
            }
        }
        let root = crate::scratch_dir("aim-data-lock-fork");
        let dir = root.join("data");
        let owner = lock(&dir).unwrap();
        // Model a parallel Command::spawn between fork and exec: CLOEXEC
        // has not closed the child's inherited lock descriptor yet.
        let pid = unsafe { libc::fork() };
        assert!(pid >= 0);
        if pid == 0 {
            loop {
                unsafe { libc::pause() };
            }
        }
        let child = Child(pid);
        assert!(lock(&dir).unwrap_err().contains("in use"));
        drop(owner);
        let result = lock(&dir).map(drop);
        drop(child);
        fs::remove_dir_all(root).unwrap();
        result.unwrap();
        println!("{MARKER}");
    }

    #[test]
    fn detach_handoff_keeps_the_image_lock_until_the_boot_owner_drops() {
        let root = crate::scratch_dir("aim-data-handoff-lock");
        let lock_path = root.join("data.lock");
        let dir = root.join("data");
        let lock = lock(&dir).unwrap();
        let backing = image_of(&dir);
        fs::write(&backing, b"live owner's image").unwrap();
        let mut data = DataImage {
            dir: dir.clone(),
            image: backing.clone(),
            device: Some("/dev/not-a-device".into()),
            _lock: lock,
        };
        data.handoff_detach().unwrap();
        assert!(data.device.is_none());
        assert!(
            data.handoff_detach()
                .unwrap_err()
                .contains("no attached DATA image")
        );
        let contender = File::open(&lock_path).unwrap();
        assert_eq!(
            unsafe { libc::flock(contender.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
            -1
        );
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::EWOULDBLOCK)
        );
        assert!(
            DataImage::attach(&dir, None)
                .unwrap_err()
                .contains("in use")
        );
        assert!(detach_existing(&dir).unwrap_err().contains("in use"));
        assert!(remove(&dir).unwrap_err().contains("in use"));
        assert_eq!(fs::read(&backing).unwrap(), b"live owner's image");
        drop(data);
        assert_eq!(
            unsafe { libc::flock(contender.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
            0
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    #[ignore = "creates and attaches one owned disposable APFS data image"]
    fn readonly_template_clone_is_private_writable_and_preserves_source() {
        use sha2::{Digest, Sha256};
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let root = std::env::temp_dir().join(format!("aim-ro-clone-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        let template = root.join("empty.asif");
        create(&template).unwrap();
        fs::set_permissions(&template, fs::Permissions::from_mode(0o444)).unwrap();
        let source_metadata = fs::metadata(&template).unwrap();
        let source_hash = Sha256::digest(fs::read(&template).unwrap());
        let inherited = root.join("inherited.asif");
        fs::copy(&template, &inherited).unwrap();
        assert_eq!(
            fs::metadata(&inherited).unwrap().permissions().mode() & 0o777,
            0o444
        );
        fs::remove_file(&inherited).unwrap();
        let dir = root.join("data");
        let data = DataImage::attach(&dir, Some(&template)).unwrap();
        let copied = fs::metadata(data.image()).unwrap();
        assert_eq!(copied.permissions().mode() & 0o777, 0o600);
        assert_eq!(copied.uid(), unsafe { libc::geteuid() });
        assert_ne!(
            (copied.dev(), copied.ino()),
            (source_metadata.dev(), source_metadata.ino())
        );
        let file = data.dir().join("owner-write");
        fs::write(&file, b"private writable clone").unwrap();
        File::open(&file).unwrap().sync_all().unwrap();
        sync_volume(data.dir()).unwrap();
        assert_eq!(fs::read(&file).unwrap(), b"private writable clone");
        data.detach().unwrap();
        assert_eq!(Sha256::digest(fs::read(&template).unwrap()), source_hash);
        let after = fs::metadata(&template).unwrap();
        assert_eq!(
            (after.dev(), after.ino(), after.permissions().mode()),
            (
                source_metadata.dev(),
                source_metadata.ino(),
                source_metadata.permissions().mode()
            )
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    #[ignore = "creates and attaches one owned disposable APFS data image"]
    fn detach_handoff_keeps_the_exact_attachment_until_owner_references_close() {
        let root = std::env::temp_dir().join(format!("aim-data-handoff-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        let dir = root.join("data");
        let mut data = DataImage::attach(&dir, None).unwrap();
        let image = data.image().to_path_buf();
        let device = data.device.clone().unwrap();
        let file_path = data.dir().join("owned-reference");
        fs::write(&file_path, b"actual owner reference").unwrap();
        let reference = File::open(&file_path).unwrap();
        data.handoff_detach().unwrap();
        drop(data);
        assert!(
            disk::attachments_of(&image)
                .unwrap()
                .iter()
                .any(|attachment| attachment.device == device)
        );
        drop(reference);
        disk::detach(&device, PATIENCE).unwrap();
        assert!(
            disk::attachments_of(&image)
                .unwrap()
                .iter()
                .all(|attachment| attachment.device != device)
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn syncs_a_volume_by_any_path_on_it() {
        sync_volume(&std::env::temp_dir()).unwrap();
        assert!(sync_volume(Path::new("/nonexistent/aim")).is_err());
    }
}
