//! `/data`, `/metadata` and `/cache`: the data directory's image
//! (docs/storage.md), attached on another thread from the boot's start.
//! The first mount_all waits for it on images with an fs action.

use std::path::PathBuf;
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use aim_android_image::identity::read_tree_identity;
use aim_services::boot_trace;
use aim_storage::data::{self, DataImage};
use aim_storage::fscrypt::CeProtector;

use crate::paths::{Layout, Sweep};

pub struct DataMount {
    layout: Layout,
    /// The boot's start.
    epoch: Instant,
    /// Run mode: the attach, until it is waited for, and when it ended.
    pending: Option<JoinHandle<Result<(DataImage, Instant), String>>>,
    /// When the attach and mount ended since the boot's start, and how
    /// long mounting took, including any wait for the attach.
    attached: Option<Duration>,
    mounted: Option<(Duration, Duration)>,
    /// Declared before the image: finishes before it is detached.
    sweep: Option<Sweep>,
    fscrypt: Option<Arc<aim_storage::fscrypt::Owner>>,
    verity: Option<aim_storage::verity_control::RunningServer>,
    deferred: bool,
    image: Option<DataImage>,
}

impl DataMount {
    /// Starts attaching the image of `dir` in run mode. With `None` (dry
    /// run) the data directory will be laid out in place by `mount`. A data
    /// directory without an image starts from a template in `userdata`
    /// (`data::template`), for the booted system image and the SKU `named`
    /// or, without one, the Mac's.
    pub fn start(
        layout: Layout,
        dir: Option<PathBuf>,
        userdata: Option<PathBuf>,
        named: Option<String>,
        epoch: Instant,
    ) -> Result<Self, String> {
        Self::start_with_sku(
            layout,
            dir,
            userdata,
            move || named.or_else(|| crate::sku::host().map(str::to_string)),
            epoch,
        )
    }

    pub(crate) fn start_with_sku(
        layout: Layout,
        dir: Option<PathBuf>,
        userdata: Option<PathBuf>,
        sku: impl FnOnce() -> Option<String> + Send + 'static,
        epoch: Instant,
    ) -> Result<Self, String> {
        let image = layout.image.clone();
        let pending = dir
            .map(|dir| {
                std::thread::Builder::new()
                    .name("data-attach".into())
                    .spawn(move || {
                        let started = Instant::now();
                        let identity =
                            std::cell::LazyCell::new(|| read_tree_identity(&image).ok().flatten());
                        let sku = std::cell::LazyCell::new(sku);
                        let template = userdata
                            .filter(|_| !data::image_of(&dir).exists())
                            .and_then(|userdata| {
                                identity
                                    .as_deref()
                                    .and_then(|id| data::sole_template(&userdata, id))
                                    .or_else(|| {
                                        data::template(
                                            &userdata,
                                            identity.as_deref(),
                                            sku.as_deref(),
                                        )
                                    })
                            });
                        let selected = Instant::now();
                        let (image, timing) = DataImage::attach_timed(&dir, template.as_deref())?;
                        data::admit_template(image.dir(), || {
                            identity
                                .as_deref()
                                .map(|id| data::template_name(id, sku.as_deref()))
                        })
                        .map_err(|e| format!("data template: {e}"))?;
                        let finished = Instant::now();
                        boot_trace::between(
                            "data-attach",
                            "data image attach",
                            "",
                            started,
                            finished,
                        );
                        if let Some(t) = timing {
                            for (phase, start, end) in [
                                ("template", started, selected),
                                ("prepare", selected, t.start),
                                ("diskutil", t.start, t.attached),
                                ("mount", t.attached, t.mounted),
                            ] {
                                boot_trace::between("data-phases", phase, "", start, end);
                            }
                        }
                        Ok((image, finished))
                    })
                    .map_err(|e| format!("data image: {e}"))
            })
            .transpose()?;
        Ok(Self {
            layout,
            epoch,
            pending,
            attached: None,
            mounted: None,
            sweep: None,
            fscrypt: None,
            verity: None,
            deferred: false,
            image: None,
        })
    }

    /// Hide the persistent mounts from early guests until both owners
    /// have published their locators.
    pub fn prepare(&mut self, deferred: bool) -> Result<(), String> {
        if !deferred {
            return self.mount().map(drop);
        }
        std::fs::write(self.layout.runtime.join("data-pending"), []).map_err(|e| e.to_string())?;
        self.deferred = true;
        Ok(())
    }

    fn finish_attach(&mut self, start: Instant) -> Result<(), String> {
        if let Some(pending) = self.pending.take() {
            let (image, attached) = pending
                .join()
                .map_err(|_| "data image: the attach panicked".to_string())??;
            if attached > start {
                boot_trace::span("init", "wait", "stage:data image attach", start);
            }
            self.attached = Some(attached - self.epoch);
            if image.dir() != self.layout.data {
                return Err(format!(
                    "data image mounted at {}, not {}",
                    image.dir().display(),
                    self.layout.data.display()
                ));
            }
            self.image = Some(image);
        }
        Ok(())
    }

    /// Waits for the attach and lays out the persistent directories, once;
    /// returns how long it waited.
    pub fn mount(&mut self) -> Result<Duration, String> {
        let start = Instant::now();
        if self.mounted.is_some() {
            return Ok(Duration::ZERO);
        }
        self.finish_attach(start)?;
        let prepare = Instant::now();
        let (sweep, owner) = self.layout.prepare_data().map_err(|e| e.to_string())?;
        self.sweep = Some(sweep);
        self.fscrypt = Some(Arc::new(owner));
        if self.image.is_some() {
            boot_trace::span("init", "data directories and fscrypt prepared", "", prepare);
            let layout = &self.layout;
            let started = Instant::now();
            let store = Arc::new(
                aim_storage::fsverity::Store::new(
                    &layout.data.join("fs-verity"),
                    &layout.runtime.join("fs-verity-leases"),
                )
                .map_err(|error| format!("verity store: {error:?}"))?,
            );
            let owner = aim_storage::verity_control::RunningServer::start_private_with_store(
                Duration::from_secs(5),
                store,
            )
            .map_err(|error| format!("native verity control startup: {error}"))?;
            aim_storage::verity_control::OwnerConfig {
                endpoint: owner.endpoint().to_path_buf(),
                process: owner.process,
            }
            .write(&layout.runtime.join("verity-control-owner"))
            .map_err(|error| format!("native verity owner locator: {error}"))?;
            self.verity = Some(owner);
            boot_trace::span("init", "verity owner started", "", started);
            if self.deferred {
                std::fs::remove_file(layout.runtime.join("data-pending"))
                    .map_err(|e| e.to_string())?;
            }
        }
        let waited = start.elapsed();
        self.mounted = Some((self.epoch.elapsed(), waited));
        Ok(waited)
    }

    /// The data filesystem's fscrypt owner, which the mount prepared.
    pub fn fscrypt(&self) -> Result<Arc<aim_storage::fscrypt::Owner>, String> {
        self.fscrypt
            .clone()
            .ok_or_else(|| "fscrypt: DATA is not mounted".into())
    }

    /// Whether `/data` was written without file-based encryption: it has
    /// entries, other than the mount point of `/data/user/0` this mount
    /// makes and the `/data/unencrypted` of an `installkey` that never got
    /// further, yet no `mount_all` ever marked it encrypted
    /// (`Owner::encrypt`). Its directories cannot get a policy
    /// (ENOTEMPTY), so the data is recreated, never mixed (ADR 0016, the
    /// breaking migration).
    pub fn predates_fbe(&self) -> Result<bool, String> {
        let data = self.layout.data.join("data");
        let failed = |e: std::io::Error| format!("{}: {e}", data.display());
        let written = std::fs::read_dir(&data)
            .map_err(failed)?
            .map(|entry| entry.map(|e| e.file_name()))
            .collect::<Result<Vec<_>, _>>()
            .map_err(failed)?
            .iter()
            .any(|name| name != "user" && name != "unencrypted");
        Ok(written && !self.fscrypt()?.has_policies().map_err(failed)?)
    }

    /// Reject data protected by legacy LockSettings before mounting it (ADR 0016).
    pub fn claim_ce_protection(&self) -> Result<(), String> {
        let protector = CeProtector::Original;
        match self.fscrypt()?.claim_ce_protection(protector) {
            Ok(None) => Ok(()),
            Ok(Some(other)) => Err(format!(
                "{}: its CE storage is protected by {other}, and this image's is {protector}, which cannot unlock it: use another data directory (ADR 0016)",
                self.layout.data.display()
            )),
            Err(e) => Err(format!("fscrypt: {e}")),
        }
    }

    /// Gives the inodes of `/data` that an earlier build wrote below an
    /// encrypted directory without a policy their directory's
    /// (`fscrypt::Owner::repair_once`), once per data directory, after
    /// `mount_all` accepted it and before anything reads them. Returns how
    /// many it repaired and how long the walk took, None when the data
    /// directory is known whole.
    pub fn repair_policies(&self) -> Result<Option<(usize, Duration)>, String> {
        let start = Instant::now();
        let repaired = self
            .fscrypt()?
            .repair_once(&self.layout.data.join("data"))
            .map_err(|e| format!("fscrypt: repairing /data: {e}"))?;
        Ok(repaired.map(|repaired| (repaired.len(), start.elapsed())))
    }

    /// Places the data template's files (`data::TEMPLATE_FILES`) in the
    /// volume once their directories exist with their policies, after
    /// `init_user0`: each moved inode takes its new directory's policy, as
    /// the files the template's owners wrote at its first boot did. A boot
    /// that stops part way places the rest at the next. Returns how many
    /// files and directories it moved.
    pub fn place_template(&self, config: Option<&str>) -> Result<usize, String> {
        let staged = self.layout.data.join(data::TEMPLATE_FILES);
        if !staged.exists() {
            return Ok(0);
        }
        let failed = |e: std::io::Error| format!("data template: {e}");
        select_parser_cache(&staged, config).map_err(failed)?;
        let moved = place(&staged, &self.layout.data).map_err(failed)?;
        std::fs::remove_dir_all(&staged).map_err(failed)?;
        Ok(moved)
    }

    /// The attach's and the mount's timeline entries.
    pub fn timeline(&self) -> Vec<(Duration, String)> {
        let mut out = Vec::new();
        if let Some(at) = self.attached {
            out.push((at, "data image attached".to_string()));
        }
        if let Some((at, waited)) = self.mounted {
            out.push((
                at,
                format!("data mounted, after waiting {:.3} s", waited.as_secs_f64()),
            ));
        }
        out
    }

    /// Leaves the attachment to the process owner after this boot has
    /// stopped all guest and native owners. Detaching inside guest-init can
    /// still be rejected by process-generation mappings which only retire at
    /// exec or exit. The next exec generation, or aimctl after exit, performs
    /// the normal exact-image detach.
    pub fn handoff_detach(&mut self) -> Result<(), String> {
        // A stop can arrive before init reaches mount_all. Join the
        // attach without creating directories or starting a new owner.
        self.finish_attach(Instant::now())?;
        if let Some(image) = self.image.as_mut() {
            image.handoff_detach()?;
        }
        Ok(())
    }
}

// Discard unmatched parcels before adopting any of the template's files.
// A missing marker (including an interrupted placement) is a cache miss.
fn select_parser_cache(staged: &std::path::Path, config: Option<&str>) -> std::io::Result<()> {
    let marker = staged.join(data::PARSER_CONFIG);
    let saved = match std::fs::read_to_string(&marker) {
        Ok(value) => Some(value),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(e),
    };
    if saved.is_none() || saved.as_deref() != config {
        match std::fs::remove_dir_all(staged.join(data::PARSER_CACHE)) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
            result => result?,
        }
    }
    if saved.is_some() {
        std::fs::remove_file(marker)?;
    }
    Ok(())
}

/// Moves what `from` holds into `to`, merging into the directories `to`
/// already has. Each entry takes its policies before it moves, so one that
/// is in `to` has them; a boot that stops part way adopts what is left
/// again at the next.
fn place(from: &std::path::Path, to: &std::path::Path) -> std::io::Result<usize> {
    // The parser cache accounts for about half the staged inodes. Merge
    // its parent independently only when both trees already have that
    // directory. Keep the normal traversal's no-symlink boundary.
    let cache = std::path::Path::new(data::PARSER_CACHE);
    let system = cache.parent().unwrap();
    let directory = |path| std::fs::symlink_metadata(path).is_ok_and(|m| m.is_dir());
    let existing =
        |root: &std::path::Path| directory(root.join("data")) && directory(root.join(system));
    if existing(from) && existing(to) && directory(from.join(cache)) {
        let source = from.join(system);
        std::thread::scope(|scope| {
            let worker = std::thread::Builder::new()
                .spawn_scoped(scope, || merge(&source, &to.join(system), None));
            let Ok(worker) = worker else {
                return merge(from, to, None);
            };
            let rest = merge(from, to, Some(&source));
            let cached = worker
                .join()
                .map_err(|_| std::io::Error::other("template worker panicked"))??;
            Ok(cached + rest?)
        })
    } else {
        merge(from, to, None)
    }
}

fn merge(
    from: &std::path::Path,
    to: &std::path::Path,
    skip: Option<&std::path::Path>,
) -> std::io::Result<usize> {
    let inheritance = aim_storage::fscrypt::TreeInheritance::from_parent(to)?;
    let mut moved = 0;
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        let (source, target) = (entry.path(), to.join(entry.file_name()));
        if skip == Some(source.as_path()) {
            continue;
        }
        if entry.file_type()?.is_dir()
            && std::fs::symlink_metadata(&target).is_ok_and(|m| m.is_dir())
        {
            moved += merge(&source, &target, skip)?;
        } else {
            moved += inheritance.apply(&entry)?;
            std::fs::rename(&source, &target)?;
        }
    }
    Ok(moved)
}

impl Drop for DataMount {
    /// An attach still running finishes, and its image is detached.
    fn drop(&mut self) {
        if let Some(pending) = self.pending.take() {
            let _ = pending.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::ffi::OsStrExt as _;

    /// A /data written without policies is refused, so it is recreated,
    /// never mixed; a new one, or one that has a policy, is not.
    #[test]
    fn a_data_directory_from_before_fbe_is_refused() {
        let dir = std::env::temp_dir().join(format!("aim-legacy-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let layout = Layout::new(dir.join("image"), dir.join("data"), Some(dir.join("run")));
        std::fs::create_dir_all(&layout.runtime).unwrap();
        let mut mount = DataMount::start(layout, None, None, None, Instant::now()).unwrap();
        mount.mount().unwrap();
        assert!(!mount.predates_fbe().unwrap());
        let unencrypted = dir.join("data/data/unencrypted");
        std::fs::create_dir(&unencrypted).unwrap();
        assert!(!mount.predates_fbe().unwrap());
        let system = dir.join("data/data/system");
        std::fs::create_dir_all(system.join("users")).unwrap();
        assert!(mount.predates_fbe().unwrap());
        let misc = dir.join("data/data/misc");
        std::fs::create_dir(&misc).unwrap();
        let policy = [&[2u8, 1, 4, 2, 0, 0, 0, 0][..], &[7; 16]].concat();
        mount.fscrypt().unwrap().set_policy(&misc, &policy).unwrap();
        assert!(!mount.predates_fbe().unwrap());
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A boot that ends after `mount_all` accepted a new /data, its first
    /// encrypted directory made but given no policy yet, leaves a /data
    /// the next boot accepts.
    #[test]
    fn a_data_directory_marked_encrypted_is_not_taken_for_one_from_before() {
        let dir = std::env::temp_dir().join(format!("aim-marked-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let layout = Layout::new(dir.join("image"), dir.join("data"), Some(dir.join("run")));
        std::fs::create_dir_all(&layout.runtime).unwrap();
        let mut mount = DataMount::start(layout, None, None, None, Instant::now()).unwrap();
        assert!(mount.fscrypt().is_err());
        mount.mount().unwrap();
        assert!(!mount.predates_fbe().unwrap());
        let first = mount.fscrypt().unwrap();
        first.encrypt().unwrap();
        assert!(std::sync::Arc::ptr_eq(&first, &mount.fscrypt().unwrap()));
        std::fs::create_dir(dir.join("data/data/bootchart")).unwrap();
        assert!(!mount.predates_fbe().unwrap());
        // Marking again keeps what was recorded.
        let misc = dir.join("data/data/misc");
        std::fs::create_dir(&misc).unwrap();
        let policy = [&[2u8, 1, 4, 2, 0, 0, 0, 0][..], &[7; 16]].concat();
        let owner = mount.fscrypt().unwrap();
        owner.set_policy(&misc, &policy).unwrap();
        owner.encrypt().unwrap();
        assert!(owner.locking());
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A data directory an earlier build encrypted is repaired at its next
    /// mount, once; one encrypted now is never walked.
    #[test]
    fn policy_less_inodes_are_repaired_once_per_data_directory() {
        let dir = std::env::temp_dir().join(format!("aim-repair-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let layout = Layout::new(dir.join("image"), dir.join("data"), Some(dir.join("run")));
        std::fs::create_dir_all(&layout.runtime).unwrap();
        let mut mount = DataMount::start(layout, None, None, None, Instant::now()).unwrap();
        mount.mount().unwrap();
        let misc = dir.join("data/data/misc");
        std::fs::create_dir(&misc).unwrap();
        let policy = [&[2u8, 1, 4, 2, 0, 0, 0, 0][..], &[7; 16]].concat();
        // set_policy before encrypt: a data directory without the mark.
        mount.fscrypt().unwrap().set_policy(&misc, &policy).unwrap();
        std::fs::create_dir(misc.join("vold")).unwrap();
        std::fs::write(misc.join("vold/key"), "").unwrap();
        mount.fscrypt().unwrap().encrypt().unwrap();
        assert_eq!(mount.repair_policies().unwrap().unwrap().0, 2);
        let key = aim_storage::fscrypt::context(&misc.join("vold/key")).unwrap();
        assert_eq!(key.unwrap()[..24], policy[..]);
        assert_eq!(mount.repair_policies().unwrap(), None);
        std::fs::remove_dir_all(&dir).unwrap();
        let layout = Layout::new(dir.join("image"), dir.join("data"), Some(dir.join("run")));
        std::fs::create_dir_all(&layout.runtime).unwrap();
        let mut mount = DataMount::start(layout, None, None, None, Instant::now()).unwrap();
        mount.mount().unwrap();
        mount.fscrypt().unwrap().encrypt().unwrap();
        assert_eq!(mount.repair_policies().unwrap(), None);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// Repeated boots keep the original CE protector.
    #[test]
    fn a_data_directory_stays_with_its_ce_protection() {
        let dir = std::env::temp_dir().join(format!("aim-ce-owner-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mount = |image: &str| {
            let layout = Layout::new(dir.join(image), dir.join("data"), Some(dir.join("run")));
            std::fs::create_dir_all(&layout.runtime).unwrap();
            let mut mount = DataMount::start(layout, None, None, None, Instant::now()).unwrap();
            mount.mount().unwrap();
            mount
        };
        std::fs::create_dir_all(dir.join("derived/system")).unwrap();
        mount("derived").claim_ce_protection().unwrap();
        mount("derived").claim_ce_protection().unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn parser_cache_requires_matching_locale_and_density() {
        let dir = std::env::temp_dir().join(format!("aim-parser-{}", std::process::id()));
        let cache = dir.join(data::PARSER_CACHE);
        let marker = dir.join(data::PARSER_CONFIG);
        let config =
            |locale: &str, dpi: &str| data::parser_config(Some(locale.into()), Some(dpi.into()));
        let saved = config("ko-KR", "320").unwrap();
        for (runtime, keep) in [
            (config("ko-KR", "320"), true),
            (config("en-US", "320"), false),
            (config("ko-KR", "160"), false),
            (config("", "320"), false),
            (config("ko-KR", "0"), false),
            (None, false),
        ] {
            std::fs::create_dir_all(&cache).unwrap();
            std::fs::write(cache.join("parcel"), "package").unwrap();
            std::fs::write(&marker, &saved).unwrap();
            select_parser_cache(&dir, runtime.as_deref()).unwrap();
            assert_eq!(cache.join("parcel").exists(), keep);
            assert!(!marker.exists());
            select_parser_cache(&dir, runtime.as_deref()).unwrap();
            assert!(!cache.exists());
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A template's files merge into the directories init and vold made,
    /// each taking its new directory's policy; what is new to a directory
    /// moves whole, and everything under it is adopted too.
    #[test]
    fn template_files_take_the_policies_of_where_they_land() {
        let dir = std::env::temp_dir().join(format!("aim-place-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (staged, volume) = (dir.join("template"), dir.join("volume"));
        for path in ["data/system/users/0", "data/app/~~a/pkg-b/oat"] {
            std::fs::create_dir_all(staged.join(path)).unwrap();
        }
        std::fs::write(staged.join("data/system/packages.xml"), "packages").unwrap();
        std::fs::write(staged.join("data/app/~~a/pkg-b/base.apk"), "apk").unwrap();
        for path in ["data/system", "data/app"] {
            std::fs::create_dir_all(volume.join(path)).unwrap();
        }
        let policy = |path: &str| aim_storage::fscrypt::context(&volume.join(path)).unwrap();
        // An encrypted /data/system: a v2 context, as the layer stores it.
        let context = [&[2u8, 1, 4, 2, 0, 0, 0, 0][..], &[7; 16], &[0; 16]].concat();
        let system =
            std::ffi::CString::new(volume.join("data/system").as_os_str().as_bytes()).unwrap();
        let name = aim_storage::fscrypt::CONTEXT;
        assert_eq!(
            unsafe {
                libc::setxattr(
                    system.as_ptr(),
                    name.as_ptr(),
                    context.as_ptr().cast(),
                    context.len(),
                    0,
                    0,
                )
            },
            0
        );
        for i in 0..65 {
            std::fs::write(staged.join(format!("data/system/users/0/{i}")), []).unwrap();
        }
        let cache = staged.join(data::PARSER_CACHE);
        std::fs::create_dir(&cache).unwrap();
        std::fs::write(cache.join("parcel"), "cached").unwrap();
        assert_eq!(place(&staged, &volume).unwrap(), 7 + 65 + 2);
        let parcel = policy("data/system/package_cache/parcel").unwrap();
        assert_eq!(parcel[..24], context[..24]);
        assert_ne!(parcel[24..], policy(data::PARSER_CACHE).unwrap()[24..]);
        let mut nonces = std::collections::HashSet::new();
        for i in 0..65 {
            let placed = policy(&format!("data/system/users/0/{i}")).unwrap();
            assert_eq!(placed[..24], context[..24]);
            assert!(nonces.insert(placed[24..].to_vec()));
        }
        for path in [
            "data/system/packages.xml",
            "data/system/users",
            "data/system/users/0",
        ] {
            let placed = policy(path).unwrap();
            assert_eq!(placed[..24], context[..24], "{path}");
            assert_ne!(placed[24..], context[24..], "{path}: its own nonce");
        }
        let users = policy("data/system/users").unwrap();
        assert_ne!(users[24..], policy("data/system/users/0").unwrap()[24..]);
        assert_ne!(
            users[24..],
            policy("data/system/packages.xml").unwrap()[24..]
        );
        // /data/app has no policy here, so neither has what moved into it.
        assert_eq!(policy("data/app/~~a/pkg-b/base.apk"), None);
        assert!(volume.join("data/app/~~a/pkg-b/oat").is_dir());
        // An entry that cannot move stays staged, with its policy already:
        // nothing in the volume lacks one.
        std::fs::write(staged.join("data/system/settings.xml"), "settings").unwrap();
        std::fs::create_dir_all(volume.join("data/system/settings.xml/x")).unwrap();
        assert!(place(&staged, &volume).is_err());
        let left = aim_storage::fscrypt::context(&staged.join("data/system/settings.xml"))
            .unwrap()
            .unwrap();
        assert_eq!(left[..24], context[..24]);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
