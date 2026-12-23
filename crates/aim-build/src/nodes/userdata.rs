//! `userdata/*` (after AOSP's data partition image): the data templates
//! in `target/aim/userdata` a new data directory starts from
//! (docs/first-boot.md). guest-init clones one (`--userdata`,
//! `aim_storage::data::template`) instead of making the data image:
//!
//! - `userdata/empty`: `empty.asif`, an empty data image: an instant APFS
//!   clone where making one costs about half a second of a first boot
//!   (#563);
//! - `userdata/template`: `userdata-v2-<image>-<sku>.asif`, what the
//!   original's first boot of the derived image writes that depends only
//!   on the image and the SKU, for the derived image's identity and this
//!   Mac's SKU, with `userdata-v2-<image>-<sku>.sha256`, the files it holds:
//!   PackageManager's settings and decompressed stubs, boot dexopt's
//!   output, image overlay idmaps and the permission module's state
//!   (docs/first-boot.md, "What can be made at build time"). A first boot from it runs the original
//!   from that state: PackageManager and the permission module as on a
//!   repeat boot. Guest-init admits the parser cache only for the build
//!   boot's locale and display density (#722).
//!
//! The files wait outside the guest's `/data` (`data::PENDING_TEMPLATE`):
//! `/data` is file-encrypted, so its directories get their policies from
//! the new data directory's own keys, made at its first boot, and an
//! unencrypted directory with entries could never get one (ADR 0016).
//! guest-init moves them in after `init_user0`, each taking the policy of
//! its directory, before anything that reads them starts.
//!
//! A template is the original's own output: a first boot of the derived
//! image on a data directory made from the empty image, with a fixed-size
//! headless display: no task, panel or native UI can open a window (#607).
//! PackageManagerService's settings are taken as its constructor writes them (`write settings`, before `pms_ready`), when no
//! app has run yet: a later write would hold what apps did in their first
//! seconds (components they enable, packages they start), which differs
//! from boot to boot. The permission module's state is taken once the role
//! controller has recorded initialized roles and the default-grant fingerprints
//! match the constructor settings, and the module has been quiet for
//! [`QUIET`]. Everything else is taken once the boot has completed (boot
//! dexopt ends before `ams_ready`) and been stopped. The shipped paths are
//! copied into a new empty image, not deleted from the used one, whose
//! freed blocks would still hold the boot's keys and seeds. The SKU is the
//! one the build boot's guest-init gave the device, read back from it.
//!
//! The template depends on the derived image, not on the runtime that
//! boots it (as `oat` on `linux-run`): its content is the original's
//! output. A Mac of another SKU boots from the empty image until the node
//! runs there.

#[path = "binder_ready.rs"]
mod binder_ready;

use crate::bench::{Guest, Session};
use crate::boot;
use crate::graph::{Action, Ctx, Dep, Node};
use crate::log::Log;
use aim_android_image::assemble::force_remove;
use aim_android_init::props::areas::{PROP_DIRNAME, read_from_dir};
use aim_storage::copy;
use aim_storage::data::{self, DataImage, EMPTY_TEMPLATE};
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

mod snapshot;
mod template_boot;

use snapshot::check;
#[cfg(test)]
use snapshot::{take, take_permissions_after_boot};
#[cfg(test)]
use template_boot::check_boot;
use template_boot::{first_boot, publish};

/// The template boot's socket must fit in Darwin's `sockaddr_un.sun_path`
/// even when the build lives under a long worktree path.
struct DisplaySocketDir(PathBuf);

impl DisplaySocketDir {
    fn new() -> Result<Self, String> {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|e| e.to_string())?
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("aim-template-{}-{now}", std::process::id()));
        fs::create_dir(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        Ok(Self(dir))
    }
}

impl Drop for DisplaySocketDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// guest-init hands DATA detach to its process owner. Keep that ownership
/// across every return and unwind, including failures before init starts.
struct TemplateBoot {
    dir: PathBuf,
    session: Option<Session>,
    display: Option<std::process::Child>,
    socket_dir: Option<DisplaySocketDir>,
    finished: bool,
}

impl TemplateBoot {
    fn run<T>(dir: &Path, boot: impl FnOnce(&mut Self) -> Result<T, String>) -> Result<T, String> {
        let mut owner = Self {
            dir: data::mount_point(dir)?,
            session: None,
            display: None,
            socket_dir: None,
            finished: false,
        };
        let result = boot(&mut owner);
        let cleanup = owner.cleanup();
        owner.finished = true;
        match (result, cleanup) {
            (Ok(value), Ok(())) => Ok(value),
            (Err(error), Ok(())) | (Ok(_), Err(error)) => Err(error),
            (Err(error), Err(cleanup)) => Err(format!("{error}; cleanup failed: {cleanup}")),
        }
    }

    fn cleanup(&mut self) -> Result<(), String> {
        // Session stops and reaps init and display before their DATA mappings
        // can be detached. A display without init belongs to a failed spawn.
        drop(self.session.take());
        let display = if let Some(mut display) = self.display.take() {
            let _ = display.kill();
            display
                .wait()
                .map(|_| ())
                .map_err(|e| format!("aim-display: {e}"))
        } else {
            Ok(())
        };
        let detach = data::detach_existing(&self.dir);
        self.socket_dir.take();
        match (display, detach) {
            (Err(display), Err(detach)) => Err(format!("{display}; {detach}")),
            (display, detach) => display.and(detach),
        }
    }
}

impl Drop for TemplateBoot {
    fn drop(&mut self) {
        if !self.finished
            && let Err(error) = self.cleanup()
        {
            eprintln!("userdata/template cleanup: {error}");
        }
    }
}

// idmap2 names compiled overlays after their APK path with '/' encoded as
// '@'. Exclude fabricated overlays and anything installed under /data.
fn image_idmap(name: &str) -> bool {
    ["product@overlay@", "system_ext@overlay@", "vendor@overlay@"]
        .iter()
        .any(|prefix| name.starts_with(prefix))
        && name.ends_with(".apk@idmap")
}

fn volume_paths(volume: &Path, settings: &Path) -> Result<Vec<PathBuf>, String> {
    let mut paths = vec![PathBuf::from(DALVIK_CACHE)];
    if settings
        .join(data::PARSER_CONFIG)
        .try_exists()
        .map_err(|e| e.to_string())?
    {
        paths.push(PathBuf::from(data::PARSER_CACHE));
    }
    let cache = Path::new("data/resource-cache");
    for entry in fs::read_dir(volume.join(cache)).map_err(|e| e.to_string())? {
        let entry = entry.map_err(|e| e.to_string())?;
        let name = entry.file_name();
        if name.to_str().is_some_and(image_idmap)
            && entry.file_type().map_err(|e| e.to_string())?.is_file()
        {
            paths.push(cache.join(name));
        }
    }
    Ok(paths)
}

fn prepare_work(work: &Path) -> Result<(), String> {
    for name in ["boot", "template"] {
        data::remove(&work.join(name))?;
    }
    force_remove(work).map_err(|e| format!("{}: {e}", work.display()))
}

/// What first-boot dexopt compiled for the APKs inside APEXes.
const DALVIK_CACHE: &str = "data/dalvik-cache/arm64";
const PACKAGES: &str = "data/system/packages.xml";
/// PackageManager's settings, user 0's package state and the uid list, as
/// a first boot's PackageManagerService writes them, each file with its
/// reserve copy (`ResilientAtomicFile`), written once the file is. Paths
/// are relative to the data volume's root (`data/` is the guest's
/// `/data`).
const SETTINGS: [(&str, Option<&str>); 3] = [
    (PACKAGES, Some("data/system/packages.xml.reservecopy")),
    (
        "data/system/users/0/package-restrictions.xml",
        Some("data/system/users/0/package-restrictions.xml.reservecopy"),
    ),
    ("data/system/packages.list", None),
];
/// A settings file being written: `ResilientAtomicFile` moves the previous
/// one here first.
const WRITING: [&str; 2] = [
    "data/system/packages-backup.xml",
    "data/system/users/0/package-restrictions-backup.xml",
];
/// The permission module's state of the device and of user 0, each file
/// with its reserve copy: the access service's `access.abx` (runtime
/// permissions, their flags and app ops), the default grants' fingerprint
/// in `runtime-permissions.xml`, and `roles.xml`. A first boot from the
/// template does not make a system package's permission state as the
/// package is added, so without it the default grants and restricted
/// permission exemptions would be missing (docs/first-boot.md, "Checks").
const PERMISSIONS: [&str; 8] = [
    "data/misc/apexdata/com.android.permission/access.abx",
    "data/misc/apexdata/com.android.permission/access.abx.reservecopy",
    "data/misc_de/0/apexdata/com.android.permission/access.abx",
    "data/misc_de/0/apexdata/com.android.permission/access.abx.reservecopy",
    "data/misc_de/0/apexdata/com.android.permission/runtime-permissions.xml",
    "data/misc_de/0/apexdata/com.android.permission/runtime-permissions.xml.reservecopy",
    "data/misc_de/0/apexdata/com.android.permission/roles.xml",
    "data/misc_de/0/apexdata/com.android.permission/roles.xml.reservecopy",
];
const QUIET: Duration = Duration::from_secs(3);
pub const DEFAULT_BOOT_TIMEOUT: Duration = Duration::from_secs(300);
const POLL: Duration = Duration::from_millis(50);

pub fn out() -> PathBuf {
    aim_paths::userdata()
}

pub fn empty() -> Node {
    Node {
        name: "userdata/empty".into(),
        deps: Vec::new(),
        inputs: Vec::new(),
        outputs: vec![out().join(EMPTY_TEMPLATE)],
        tools: Vec::new(),
        recipe: 1,
        action: Action::EmptyUserdata,
        boot: true,
    }
}

pub fn template() -> Node {
    Node {
        name: "userdata/template".into(),
        deps: vec![
            Dep::on("derived-image"),
            Dep::order_only("userdata/empty"),
            Dep::order_only("translation-cache"),
            Dep::order_only("host/guest-init"),
            Dep::order_only("host/linux-run"),
            Dep::order_only("host/aim-display"),
            Dep::order_only("host/aim-binderd"),
            Dep::order_only("gpu-daemon"),
        ],
        inputs: Vec::new(),
        // Named after the SKU, which the build boot names.
        outputs: Vec::new(),
        tools: Vec::new(),
        recipe: 11,
        action: Action::UserdataTemplate,
        boot: true,
    }
}

pub fn run_empty(log: &mut Log) -> Result<(), String> {
    let out = out();
    let work = out.with_extension("work");
    let _ = force_remove(&work);
    fs::create_dir_all(&work).map_err(|e| format!("{}: {e}", work.display()))?;
    let empty = work.join(EMPTY_TEMPLATE);
    data::create(&empty)?;
    fs::create_dir_all(&out).map_err(|e| format!("{}: {e}", out.display()))?;
    fs::rename(&empty, out.join(EMPTY_TEMPLATE)).map_err(|e| e.to_string())?;
    force_remove(&work).map_err(|e| e.to_string())?;
    log.line(&format!("data templates: {}", out.display()));
    Ok(())
}

pub fn run_template(ctx: &Ctx, log: &mut Log) -> Result<(), String> {
    let out = out();
    let work = aim_paths::out().join("userdata-template.work");
    let (boot, settings) = (work.join("boot"), work.join("settings"));
    let permissions = work.join("permissions");
    prepare_work(&work)?;
    fs::create_dir_all(&settings).map_err(|e| format!("{}: {e}", settings.display()))?;
    // The previous templates are of another derived image.
    if let Ok(entries) = fs::read_dir(&out) {
        for entry in entries {
            let path = entry.map_err(|e| e.to_string())?.path();
            if path
                .file_name()
                .is_some_and(|n| n.to_string_lossy().starts_with("userdata-"))
            {
                fs::remove_file(&path).map_err(|e| format!("{}: {e}", path.display()))?;
            }
        }
    }

    let (sku, admission) = first_boot(ctx, &work, &boot, &settings, &permissions, log, None)?;
    let identity = aim_android_image::identity::read_tree_identity(&aim_paths::derived_image())?
        .ok_or("the derived image has no identity")?;
    let name = data::template_name(&identity, sku.as_deref());
    let from = DataImage::attach(&boot, None)?;
    let mut volume_files = volume_paths(from.dir(), &settings)?;
    volume_files.extend(check(
        from.dir(),
        &settings,
        &aim_paths::derived_image(),
        &admission,
    )?);
    let settings_files: Vec<PathBuf> = SETTINGS
        .iter()
        .flat_map(|(file, reserve)| [Some(*file), *reserve])
        .flatten()
        .chain([data::PARSER_CONFIG])
        .map(PathBuf::from)
        .filter(|p| settings.join(p).exists())
        .collect();
    let permission_files: Vec<PathBuf> = PERMISSIONS.iter().map(PathBuf::from).collect();
    publish(
        &[
            (from.dir(), &volume_files),
            (&settings, &settings_files),
            (&permissions, &permission_files),
        ],
        &work,
        &out,
        &name,
        log,
        &out.join(EMPTY_TEMPLATE),
    )?;
    from.detach()?;
    data::remove(&boot)?;
    force_remove(&work).map_err(|e| e.to_string())?;
    Ok(())
}

/// Explicit existing inputs and an exclusively owned output; never a graph build.
pub struct IsolatedTemplate {
    pub output: PathBuf,
    pub image: PathBuf,
    pub host_runtime: PathBuf,
    pub display: PathBuf,
    pub empty: PathBuf,
    pub boot_timeout: Duration,
}

fn canonical_future(path: &Path) -> Result<PathBuf, String> {
    if path.as_os_str().is_empty() {
        return std::env::current_dir().map_err(|error| error.to_string());
    }
    if path.exists() {
        return fs::canonicalize(path).map_err(|error| error.to_string());
    }
    let parent = path.parent().ok_or("output has no existing ancestor")?;
    let name = path.file_name().ok_or("output has no name")?;
    Ok(canonical_future(parent)?.join(name))
}

fn isolated_output(config: &IsolatedTemplate) -> Result<PathBuf, String> {
    let output = canonical_future(&config.output)?;
    for input in [
        out(),
        aim_paths::gpu_daemon(),
        config.image.clone(),
        config.host_runtime.clone(),
        config.display.clone(),
        config.empty.clone(),
    ] {
        let input = canonical_future(&input)?;
        if output.starts_with(&input) || input.starts_with(&output) {
            return Err(format!(
                "isolated template output {} overlaps protected input {}",
                output.display(),
                input.display()
            ));
        }
    }
    Ok(output)
}

fn template_inputs(config: &IsolatedTemplate) -> Result<serde_json::Value, String> {
    let hash = |path: &Path| {
        crate::hash::sha256_file(path).map_err(|error| format!("{}: {error}", path.display()))
    };
    Ok(serde_json::json!({
        "image": fs::canonicalize(&config.image).map_err(|error| error.to_string())?,
        "identity": aim_android_image::identity::read_tree_identity(&config.image)?.ok_or("template image has no identity")?,
        "overlay_receipt_sha256": hash(&config.image.join(".overlay-receipt"))?,
        "host_runtime": fs::canonicalize(&config.host_runtime).map_err(|error| error.to_string())?,
        "gpu_daemon_sha256": crate::hash::tree_hash(&aim_paths::gpu_daemon())
            .map_err(|error| format!("{}: {error}", aim_paths::gpu_daemon().display()))?,
        "guest_init_sha256": hash(&config.host_runtime.join("guest-init"))?,
        "linux_run_sha256": hash(&config.host_runtime.join("linux-run"))?,
        "posix_lock_holder_sha256": hash(&config.host_runtime.join("aim-lock-holder"))?,
        "display_sha256": hash(&config.display)?, "empty_sha256": hash(&config.empty)?,
        "boot_timeout_seconds": config.boot_timeout.as_secs(),
    }))
}

pub fn run_isolated_template(ctx: &Ctx, config: &IsolatedTemplate) -> Result<(), String> {
    let output = isolated_output(config)?;
    let canonical = IsolatedTemplate {
        output: output.clone(),
        image: fs::canonicalize(&config.image).map_err(|error| error.to_string())?,
        host_runtime: fs::canonicalize(&config.host_runtime).map_err(|error| error.to_string())?,
        display: fs::canonicalize(&config.display).map_err(|error| error.to_string())?,
        empty: fs::canonicalize(&config.empty).map_err(|error| error.to_string())?,
        boot_timeout: config.boot_timeout,
    };
    let config = &canonical;
    if output.exists() {
        return Err(format!("{}: isolated output must be new", output.display()));
    }
    for input in [
        &config.empty,
        &config.display,
        &config.host_runtime.join("guest-init"),
        &config.host_runtime.join("linux-run"),
        &config.host_runtime.join("aim-lock-holder"),
    ] {
        if !input.is_file() {
            return Err(format!(
                "missing existing template input {}",
                input.display()
            ));
        }
    }
    let _image_lease = aim_storage::system::ImageLease::read_root(&config.image)?;
    let provenance = template_inputs(config)?;
    let identity = provenance["identity"]
        .as_str()
        .ok_or("template identity missing")?
        .to_owned();
    fs::create_dir_all(output.parent().unwrap()).map_err(|error| error.to_string())?;
    fs::create_dir(&output).map_err(|error| error.to_string())?;
    let mut log = Log::create(output.join("build.log"), true)?;
    fs::write(
        output.join("inputs-before.json"),
        serde_json::to_vec_pretty(&provenance).map_err(|error| error.to_string())?,
    )
    .map_err(|error| error.to_string())?;
    let inputs = output.join("inputs");
    fs::create_dir(&inputs).map_err(|error| error.to_string())?;
    fs::copy(&config.empty, inputs.join(EMPTY_TEMPLATE)).map_err(|error| error.to_string())?;
    let work = output.join("work");
    let settings = work.join("settings");
    let permissions = work.join("permissions");
    let data = work.join("boot");
    fs::create_dir_all(&settings).map_err(|error| error.to_string())?;
    let (sku, admission) = first_boot(
        ctx,
        &work,
        &data,
        &settings,
        &permissions,
        &mut log,
        Some(config),
    )?;
    let name = data::template_name(&identity, sku.as_deref());
    let from = DataImage::attach(&data, None)?;
    let mut volume_files = volume_paths(from.dir(), &settings)?;
    volume_files.extend(check(from.dir(), &settings, &config.image, &admission)?);
    let settings_files: Vec<_> = SETTINGS
        .iter()
        .flat_map(|(file, reserve)| [Some(*file), *reserve])
        .flatten()
        .chain([data::PARSER_CONFIG])
        .map(PathBuf::from)
        .filter(|path| settings.join(path).exists())
        .collect();
    let permission_files: Vec<_> = PERMISSIONS.iter().map(PathBuf::from).collect();
    if template_inputs(config)? != provenance {
        return Err("isolated template inputs changed during boot".into());
    }
    publish(
        &[
            (from.dir(), &volume_files),
            (&settings, &settings_files),
            (&permissions, &permission_files),
        ],
        &work,
        &output,
        &name,
        &mut log,
        &inputs.join(EMPTY_TEMPLATE),
    )?;
    from.detach()?;
    fs::write(
        output.join("provenance.json"),
        serde_json::to_vec_pretty(&serde_json::json!({
            "inputs": provenance, "sku": sku, "template": name,
        }))
        .map_err(|error| error.to_string())?,
    )
    .map_err(|error| error.to_string())?;
    // Preserve the boot log as gate evidence.
    Ok(())
}

#[cfg(test)]
mod isolation_tests {
    use super::*;
    #[test]
    fn template_selects_only_image_overlay_idmaps() {
        let root = std::env::temp_dir().join(format!("aim-idmaps-{}", std::process::id()));
        let cache = root.join("data/resource-cache");
        fs::create_dir_all(&cache).unwrap();
        for name in [
            "product@overlay@A.apk@idmap",
            "vendor@overlay@B.apk@idmap",
            "system_ext@overlay@C.apk@idmap",
            "data@app@D.apk@idmap",
            "product@overlay@A.frro@idmap",
            "vendor@overlay@B.apk@idmap.tmp",
        ] {
            fs::write(cache.join(name), b"").unwrap();
        }
        std::os::unix::fs::symlink("missing", cache.join("vendor@overlay@link.apk@idmap")).unwrap();
        let mut paths = volume_paths(&root, &root).unwrap();
        paths.sort();
        assert_eq!(
            paths,
            [
                PathBuf::from(DALVIK_CACHE),
                PathBuf::from("data/resource-cache/product@overlay@A.apk@idmap"),
                PathBuf::from("data/resource-cache/system_ext@overlay@C.apk@idmap"),
                PathBuf::from("data/resource-cache/vendor@overlay@B.apk@idmap"),
            ]
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn template_orders_the_renderer_before_first_boot() {
        let node = template();
        assert!(
            node.deps
                .iter()
                .any(|d| d.node == "gpu-daemon" && d.order_only)
        );
        assert!(!node.deps.iter().any(|d| d.node == "angle"));
    }

    #[test]
    fn protected_inputs_and_symlink_aliases_cannot_be_outputs() {
        let directory =
            std::env::temp_dir().join(format!("aim-template-isolation-{}", std::process::id()));
        fs::create_dir(&directory).unwrap();
        let image = directory.join("image");
        fs::create_dir(&image).unwrap();
        let alias = directory.join("alias");
        std::os::unix::fs::symlink(&image, &alias).unwrap();
        let mut config = IsolatedTemplate {
            output: directory.join("new"),
            image: image.clone(),
            host_runtime: directory.join("host"),
            display: directory.join("display"),
            empty: directory.join("empty.asif"),
            boot_timeout: DEFAULT_BOOT_TIMEOUT,
        };
        assert!(isolated_output(&config).is_ok());
        config.output = aim_paths::gpu_daemon().join("must-not-create");
        assert!(isolated_output(&config).is_err());
        config.output = out().join("must-not-create");
        assert!(isolated_output(&config).is_err());
        config.output = image.join("nested");
        assert!(isolated_output(&config).is_err());
        config.output = alias.join("nested");
        assert!(isolated_output(&config).is_err());
        config.output = directory.clone();
        assert!(isolated_output(&config).is_err());
        assert!(!image.join("nested").exists());
        fs::remove_dir_all(directory).unwrap();
    }
}

#[cfg(test)]
mod completion_tests;

#[path = "userdata/stubs.rs"]
mod stubs;

#[cfg(test)]
#[path = "userdata/attachment_tests.rs"]
mod attachment_tests;
