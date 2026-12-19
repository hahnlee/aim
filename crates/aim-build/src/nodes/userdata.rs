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
    let constructor_provenance = match aim_storage::constructor_capture::read(
        &work.join("constructor-capture"),
    )? {
        Some(capture) => {
            serde_json::json!({"kind":"native-immutable-constructor","epoch":capture.epoch,"controller_version":capture.controller_version})
        }
        None => {
            serde_json::json!({"kind":"original-legacy-early-file-capture","immutable_constructor_provenance":false})
        }
    };
    fs::write(
        output.join("provenance.json"),
        serde_json::to_vec_pretty(&serde_json::json!({
            "inputs": provenance, "sku": sku, "template": name, "constructor_capture": constructor_provenance,
        }))
        .map_err(|error| error.to_string())?,
    )
    .map_err(|error| error.to_string())?;
    // Preserve the boot log and constructor captures as gate evidence.
    Ok(())
}

/// Copies `paths` of each tree into a new clone of the empty image and
/// publishes it as `dest/name`, with the list of its files.
fn publish(
    sources: &[(&Path, &[PathBuf])],
    work: &Path,
    dest: &Path,
    name: &str,
    log: &mut Log,
    empty: &Path,
) -> Result<(), String> {
    let template = work.join("template");
    let to = DataImage::attach(&template, Some(empty))?;
    // Outside /data until guest-init places them (data::PENDING_TEMPLATE).
    let staged = to.dir().join(data::PENDING_TEMPLATE).join(name);
    fs::create_dir_all(&staged).map_err(|e| format!("{}: {e}", staged.display()))?;
    let mut files = Vec::new();
    for (from, paths) in sources {
        let paths: Vec<&Path> = paths.iter().map(PathBuf::as_path).collect();
        files.extend(copy::copy_paths(from, &staged, &paths)?);
    }
    files.sort();
    let mut manifest = String::new();
    for file in &files {
        let hash = crate::hash::sha256_file(&staged.join(file)).map_err(|e| e.to_string())?;
        writeln!(manifest, "{hash}  {}", file.display()).unwrap();
    }
    to.detach()?;
    fs::create_dir_all(dest).map_err(|e| format!("{}: {e}", dest.display()))?;
    let listed = dest.join(Path::new(name).with_extension("sha256"));
    fs::write(&listed, manifest).map_err(|e| format!("{}: {e}", listed.display()))?;
    fs::rename(data::image_of(&template), dest.join(name)).map_err(|e| e.to_string())?;
    data::remove(&template)?;
    log.line(&format!(
        "{}: {} files",
        dest.join(name).display(),
        files.len()
    ));
    Ok(())
}

fn copy_constructor_settings(from: &Path, settings: &Path, paths: &[&Path]) -> Result<(), String> {
    use std::os::unix::fs::DirBuilderExt;
    let data = settings.join("data");
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&data)
        .map_err(|error| format!("{}: {error}", data.display()))?;
    copy::copy_paths(from, &data, paths)?;
    Ok(())
}

/// Boots the derived image on the new data directory `dir` to
/// `sys.boot_completed`, taking the native owner's immutable constructor
/// output (or the original's explicitly labelled legacy early-file capture)
/// and the permission module's state, then stopping the owned boot.
fn first_boot(
    ctx: &Ctx,
    work: &Path,
    dir: &Path,
    settings: &Path,
    permissions: &Path,
    log: &mut Log,
    isolated: Option<&IsolatedTemplate>,
) -> Result<(Option<String>, stubs::Admission), String> {
    // Held until the boot's DATA is detached.
    let _guest = crate::guest_lock()?;
    TemplateBoot::run(dir, |owner| {
        first_boot_owned(ctx, work, dir, settings, permissions, log, isolated, owner)
    })
}

fn first_boot_owned(
    ctx: &Ctx,
    work: &Path,
    dir: &Path,
    settings: &Path,
    permissions: &Path,
    log: &mut Log,
    isolated: Option<&IsolatedTemplate>,
    owner: &mut TemplateBoot,
) -> Result<(Option<String>, stubs::Admission), String> {
    let boot_patience = isolated.map_or(DEFAULT_BOOT_TIMEOUT, |config| config.boot_timeout);
    let template = isolated.map_or_else(
        || aim_paths::userdata().join(EMPTY_TEMPLATE),
        |config| config.output.join("inputs").join(EMPTY_TEMPLATE),
    );
    let input = DataImage::attach(dir, Some(&template))?;
    let admission = stubs::Admission::read(input.dir())?;
    input.detach()?;
    fs::write(
        work.join("pre-boot-stub-admission.json"),
        serde_json::to_vec_pretty(&admission.receipt()).map_err(|error| error.to_string())?,
    )
    .map_err(|error| error.to_string())?;
    let image = isolated.map_or_else(aim_paths::derived_image, |config| config.image.clone());
    let activation =
        image.join(aim_android_image::system_server::NATIVE_SERVICES.trim_start_matches('/'));
    let native_package = match fs::read_to_string(&activation) {
        Ok(config) => aim_android_image::system_server::parse_native_services(&config)?
            .iter()
            .any(|service| service.name == "package"),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
        Err(error) => return Err(format!("{}: {error}", activation.display())),
    };
    let capture_output = work.join("constructor-capture");
    if capture_output.exists() {
        return Err("constructor capture output already exists".into());
    }
    let output = fs::File::create(work.join("guest-init.log")).map_err(|e| e.to_string())?;
    owner.socket_dir = Some(DisplaySocketDir::new()?);
    let display_dir = owner.socket_dir.as_ref().unwrap();
    owner.display = Some(match isolated {
        Some(config) => boot::start_display_binary(&config.display, &display_dir.0, "headless")?,
        None => boot::start_display_binary(
            &ctx.workspace.host_bin("aim-display"),
            &display_dir.0,
            "headless",
        )?,
    });
    let mut command = match isolated {
        Some(config) => {
            let mut command = std::process::Command::new(config.host_runtime.join("guest-init"));
            command
                .arg("--image")
                .arg(&config.image)
                .arg("--data")
                .arg(dir)
                .arg("--run")
                .arg("--gpu-daemon")
                .arg(aim_paths::gpu_daemon())
                .arg("--vulkan")
                .arg(aim_paths::moltenvk())
                .arg("--display")
                .arg(display_dir.0.join("display"))
                .arg("--userdata")
                .arg(config.output.join("inputs"));
            command
        }
        None => boot::guest_init(ctx, dir, &display_dir.0.join("display")),
    };
    if native_package {
        command
            .arg("--package-constructor-capture")
            .arg(&capture_output);
    } else {
        log.line("original template uses legacy early-file capture; immutable constructor provenance unavailable");
    }
    let init = command
        .arg("--quiet")
        .stdout(output.try_clone().map_err(|e| e.to_string())?)
        .stderr(output)
        .spawn()
        .map_err(|e| format!("guest-init: {e}"))?;
    owner.session = Some(Session {
        display: owner.display.take().unwrap(),
        init,
    });
    let session = owner.session.as_mut().unwrap();
    let init_identity =
        aim_storage::process_namespace::ProcessIdentity::running(session.init.id() as i32)
            .map_err(|error| format!("template init identity: {error}"))?;
    let guest = Guest {
        linux_run: isolated.map_or_else(
            || ctx.workspace.host_bin("linux-run"),
            |config| config.host_runtime.join("linux-run"),
        ),
        path_map: data::runtime_of(dir).join("path-map"),
        binder: format!("dev.aim.guest-init.{}.binder", session.init.id()),
        data: dir.join("data"),
    };
    // Read as the guest's own readers do, from the areas init writes: no
    // guest process whose start a loaded Mac delays past any fixed bound
    // (#2665). The boot's patience is the only bound.
    let properties = data::runtime_of(dir).join(PROP_DIRNAME.trim_start_matches('/'));
    let getprop = |name: &str| {
        read_from_dir(&properties, name).map_err(|e| format!("{}: {e}", properties.display()))
    };
    if isolated.is_some() {
        log.line(&format!(
            "owned template guest-init pid={}, display pid={}",
            session.init.id(),
            session.display.id()
        ));
    }
    let start = Instant::now();
    let settings_files: Vec<_> = SETTINGS
        .iter()
        .flat_map(|(file, reserve)| [Some(*file), *reserve])
        .flatten()
        .collect();
    let mut constructor_controller_version = None;
    let (mut written, mut granted, mut completed, mut asked) = (None, None, None, start);
    while written.is_none() || granted.is_none() || completed.is_none() {
        check_boot(session, start, boot_patience, written, granted, completed)?;
        if written.is_none() && native_package {
            if let Some(capture) = aim_storage::constructor_capture::read(&capture_output)? {
                let paths: Vec<_> = aim_storage::constructor_capture::FILES
                    .iter()
                    .map(Path::new)
                    .collect();
                copy_constructor_settings(&capture.directory, settings, &paths)?;
                constructor_controller_version = Some(capture.controller_version);
                log.line(&format!(
                    "immutable package constructor epoch {} controller {}",
                    capture.epoch, capture.controller_version
                ));
                written = Some(start.elapsed());
            }
        }
        if written.is_none()
            && !native_package
            && take(dir, settings, &settings_files, &WRITING, Duration::ZERO)?
        {
            written = Some(start.elapsed());
        }
        if written.is_some()
            && granted.is_none()
            && take_permissions_after_boot(
                dir,
                permissions,
                settings,
                constructor_controller_version,
                native_package,
                completed,
                QUIET,
            )?
        {
            granted = Some(start.elapsed());
        }
        if completed.is_none() && asked.elapsed() >= Duration::from_millis(500) {
            asked = Instant::now();
            if guest.path_map.exists()
                && binder_ready::poll(
                    &data::runtime_of(dir),
                    init_identity,
                    &guest.binder,
                    boot_patience
                        .saturating_sub(start.elapsed())
                        .as_millis()
                        .min(20) as u32,
                )?
                && getprop("sys.boot_completed")?.as_deref() == Some("1")
            {
                completed = Some(start.elapsed());
            }
        }
        std::thread::sleep(POLL);
    }
    log.line(&format!(
        "build boot: settings after {:.1} s, sys.boot_completed after {:.1} s, permissions after {:.1} s",
        written.unwrap_or_default().as_secs_f64(),
        completed.unwrap_or_default().as_secs_f64(),
        granted.unwrap_or_default().as_secs_f64(),
    ));
    if let Some(config) = data::parser_config(
        getprop("persist.sys.locale")?,
        getprop("ro.sf.lcd_density")?,
    ) {
        fs::write(settings.join(data::PARSER_CONFIG), config).map_err(|e| e.to_string())?;
    }
    let sku = getprop("ro.boot.product.vendor.sku")?.filter(|s| !s.is_empty());
    if isolated.is_some() {
        let events = guest.run(
            &[
                "/system/bin/logcat",
                "-d",
                "-b",
                "events",
                "-v",
                "threadtime",
            ],
            Duration::from_secs(30),
        )?;
        fs::write(work.join("first-boot-events.log"), events).map_err(|error| error.to_string())?;
        log.line(&format!(
            "owned template guest-init pid={}, display pid={}",
            session.init.id(),
            session.display.id()
        ));
    }
    Ok((sku, admission))
}

fn check_boot(
    session: &mut Session,
    start: Instant,
    patience: Duration,
    written: Option<Duration>,
    granted: Option<Duration>,
    completed: Option<Duration>,
) -> Result<(), String> {
    session.check()?;
    if start.elapsed() > patience {
        return Err(format!(
            "after {patience:?}: settings {written:?}, permissions {granted:?}, \
             sys.boot_completed {completed:?}"
        ));
    }
    Ok(())
}

/// Copies `files` from the data volume at `dir` into `dest` once every
/// one of them is written, none is being written (`writing`) and none has
/// changed for `quiet`; whether it did.
fn take(
    dir: &Path,
    dest: &Path,
    files: &[&str],
    writing: &[&str],
    quiet: Duration,
) -> Result<bool, String> {
    let written = || snapshot(dir, files, writing);
    let Some(before) = written()? else {
        return Ok(false);
    };
    let newest = before
        .iter()
        .map(|file| file.modified)
        .max()
        .unwrap_or(SystemTime::UNIX_EPOCH);
    if newest.elapsed().unwrap_or_default() < quiet {
        return Ok(false);
    }
    let _ = force_remove(dest);
    fs::create_dir_all(dest).map_err(|e| format!("{}: {e}", dest.display()))?;
    let paths: Vec<&Path> = files.iter().map(Path::new).collect();
    // A write that began meanwhile fails the copy or changes a file: the
    // next poll takes the files again.
    let copied = copy::copy_paths(dir, dest, &paths).is_ok();
    if !copied || written()?.as_ref() != Some(&before) {
        return Ok(false);
    }
    let Some(after) = snapshot(dest, files, &[])? else {
        return Ok(false);
    };
    Ok(before.iter().zip(after).all(|(a, b)| a.bytes == b.bytes))
}

#[derive(PartialEq)]
struct CaptureFile {
    device: u64,
    inode: u64,
    modified: SystemTime,
    bytes: Vec<u8>,
}

fn snapshot(
    dir: &Path,
    files: &[&str],
    writing: &[&str],
) -> Result<Option<Vec<CaptureFile>>, String> {
    use std::os::unix::fs::MetadataExt;
    let in_progress = || {
        writing.iter().any(|file| dir.join(file).exists())
            || files
                .iter()
                .filter(|file| !file.ends_with(".reservecopy"))
                .any(|file| {
                    dir.join(format!("{file}.backup")).exists()
                        || dir.join(format!("{file}.new")).exists()
                })
    };
    if in_progress() {
        return Ok(None);
    }
    let mut result = Vec::new();
    for file in files {
        let path = dir.join(file);
        let input = match fs::File::open(&path) {
            Ok(input) => input,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(format!("{}: {error}", path.display())),
        };
        let before = input.metadata().map_err(|error| error.to_string())?;
        let mut input = input;
        let mut bytes = Vec::new();
        std::io::Read::read_to_end(&mut input, &mut bytes)
            .map_err(|error| format!("{}: {error}", path.display()))?;
        let after = fs::metadata(&path).map_err(|error| error.to_string())?;
        if before.dev() != after.dev()
            || before.ino() != after.ino()
            || before.modified().ok() != after.modified().ok()
            || before.len() != after.len()
        {
            return Ok(None);
        }
        // ResilientAtomicFile creates both files before serializing either.
        // Matching metadata and matching empty/partial copies are not a commit.
        let primary = file.strip_suffix(".reservecopy").unwrap_or(file);
        if bytes.is_empty()
            || (primary.ends_with(".xml") || primary.ends_with(".abx"))
                && aim_android_xml::read(&bytes).is_err()
        {
            return Ok(None);
        }
        result.push(CaptureFile {
            device: after.dev(),
            inode: after.ino(),
            modified: after.modified().map_err(|error| error.to_string())?,
            bytes,
        });
    }
    if in_progress() {
        return Ok(None);
    }
    // Each ResilientAtomicFile's successful write completes both copies.
    for (index, file) in files.iter().enumerate() {
        if let Some(primary) = file.strip_suffix(".reservecopy") {
            if let Some(primary) = files.iter().position(|file| *file == primary) {
                if result[index].bytes != result[primary].bytes {
                    return Ok(None);
                }
            }
        }
    }
    Ok(Some(result))
}

// A completed permission write can precede BOOT_COMPLETED and later role work.
// Freeze only after the same boot's actual completion has been observed (#1219).
fn take_permissions_after_boot(
    dir: &Path,
    permissions: &Path,
    settings: &Path,
    controller_version: Option<i64>,
    native_package: bool,
    completed: Option<Duration>,
    quiet: Duration,
) -> Result<bool, String> {
    if completed.is_none() {
        return Ok(false);
    }
    if native_package && !permission_completion(dir, settings, controller_version)? {
        return Ok(false);
    }
    if !take(dir, permissions, &PERMISSIONS, &[], quiet)? {
        return Ok(false);
    }
    Ok(!native_package || permission_completion(permissions, settings, controller_version)?)
}

/// Completion fields are written by the original role/permission owners,
/// independently of file existence or a quiet interval (#1219).
fn permission_completion(
    dir: &Path,
    settings: &Path,
    expected_controller_version: Option<i64>,
) -> Result<bool, String> {
    let Some(files) = snapshot(dir, &PERMISSIONS, &[])? else {
        return Ok(false);
    };
    let packages =
        aim_android_xml::read(&fs::read(settings.join(PACKAGES)).map_err(|e| e.to_string())?)?;
    let version = packages
        .children()
        .find(|e| e.name == "version" && e.attr("volumeUuid").is_none())
        .ok_or("constructor settings lack internal volume version")?;
    let partition = version
        .string("fingerprint")
        .ok_or("constructor settings lack partition fingerprint")?;
    let build = version
        .string("buildFingerprint")
        .ok_or("constructor settings lack build fingerprint")?;
    let runtime = aim_android_xml::read(&files[4].bytes)?;
    let roles = aim_android_xml::read(&files[6].bytes)?;
    let access = aim_android_xml::read(&files[2].bytes)?;
    fn grant(e: &aim_android_xml::Element) -> Option<String> {
        if e.name == "default-permission-grant" {
            return e.string("fingerprint").map(|s| s.into_owned());
        }
        e.children().find_map(grant)
    }
    let fingerprint = runtime.string("fingerprint");
    let controller_version = fingerprint
        .as_deref()
        .and_then(|value| value.strip_prefix(&format!("{partition}?pc_version=")))
        .and_then(|value| value.parse::<u64>().ok());
    Ok(runtime.name == "runtime-permissions"
        && runtime.int("version")?.is_some_and(|v| v >= 0)
        && controller_version.is_some_and(|version| {
            expected_controller_version
                .is_some_and(|expected| u64::try_from(expected).ok() == Some(version))
        })
        && roles.name == "roles"
        && roles.int("version")?.is_some_and(|v| v >= 0)
        && roles
            .string("packagesHash")
            .is_some_and(|hash| !hash.is_empty())
        && grant(&access).as_deref() == Some(build.as_ref()))
}

/// The build boot's volume at `volume` and the settings taken from it hold
/// what a template may ship: settings of the image's fingerprint (that of
/// the boot's one parser cache) that list only the image's packages
/// (the stubs' decompressed copies in `/data/app`, which update a system
/// package, and no package an installer added) and no verifier identity.
/// Returns the stubs' directories.
fn check(
    volume: &Path,
    settings: &Path,
    image: &Path,
    admission: &stubs::Admission,
) -> Result<Vec<PathBuf>, String> {
    let cache = volume.join(data::PARSER_CACHE);
    let caches: Vec<String> = fs::read_dir(&cache)
        .map_err(|e| format!("{}: {e}", cache.display()))?
        .map(|e| e.map(|e| e.file_name().to_string_lossy().into_owned()))
        .collect::<Result<_, _>>()
        .map_err(|e| format!("{}: {e}", cache.display()))?;
    let [fingerprint] = &caches[..] else {
        return Err(format!(
            "{}: {} caches, not one",
            cache.display(),
            caches.len()
        ));
    };
    let path = settings.join(PACKAGES);
    let root = fs::read(&path)
        .map_err(|e| e.to_string())
        .and_then(|b| aim_android_xml::read(&b))
        .map_err(|e| format!("{}: {e}", path.display()))?;
    let problem = |what: String| Err(format!("{}: {what}", path.display()));
    let top = |name: &'static str| root.children().filter(move |e| e.name == name);
    let recorded = top("version")
        .find(|v| v.attr("volumeUuid").is_none())
        .and_then(|v| v.string("fingerprint"));
    if recorded.as_deref() != Some(fingerprint.as_str()) {
        return problem(format!(
            "fingerprint {recorded:?}, the cache's {fingerprint}"
        ));
    }
    if top("verifier").next().is_some() {
        return problem("a verifier identity".into());
    }
    let updated: Vec<_> = top("updated-package")
        .filter_map(|p| p.string("name"))
        .collect();
    let mut stubs = Vec::new();
    for package in top("package") {
        let (Some(name), Some(code)) = (package.string("name"), package.string("codePath")) else {
            return problem("a package without a name or code path".into());
        };
        let Some(dir) = code.strip_prefix("/data/app/") else {
            continue;
        };
        if !updated.contains(&name) {
            return problem(format!("{name} in {code}, which no system package is"));
        }
        let dir = Path::new("data/app").join(dir.split_once('/').map_or(dir, |(d, _)| d));
        if !volume.join(&dir).is_dir() {
            return problem(format!("{name}: no {}", dir.display()));
        }
        stubs.push(dir);
    }
    stubs::validate(image, volume, settings, &root, admission)?;
    Ok(stubs)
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
mod completion_tests {
    use super::*;
    struct Fixture(PathBuf);
    impl Fixture {
        fn new() -> Self {
            // Tests run at once, and the clock has microseconds here.
            static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let root = std::env::temp_dir().join(format!(
                "aim-capture-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            ));
            fs::create_dir(&root).unwrap();
            Self(root)
        }
        fn write(&self, name: &str, value: &str) {
            let path = self.0.join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, value).unwrap();
        }
        fn permissions(&self, complete: bool) {
            for file in PERMISSIONS {
                let value = if file.contains("roles.xml") {
                    if complete {
                        "<roles version='1' packagesHash='actual-hash'><role name='android.app.role.HOME'/></roles>"
                    } else {
                        "<roles version='-1'/>"
                    }
                } else if file.contains("runtime-permissions.xml") {
                    if complete {
                        "<runtime-permissions version='0' fingerprint='partition?pc_version=42'/>"
                    } else {
                        "<runtime-permissions version='0'/>"
                    }
                } else if file.contains("misc_de/") && complete {
                    "<access><default-permission-grant fingerprint='build'/></access>"
                } else {
                    "<access/>"
                };
                self.write(file, value);
            }
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).unwrap();
        }
    }
    #[test]
    fn permission_capture_does_not_freeze_completed_files_before_boot() {
        let source = Fixture::new();
        let captured = Fixture::new();
        let settings = Fixture::new();
        settings.write(
            PACKAGES,
            "<packages><version fingerprint='partition' buildFingerprint='build'/></packages>",
        );
        source.permissions(true);
        assert!(permission_completion(&source.0, &settings.0, Some(42)).unwrap());
        assert!(
            !take_permissions_after_boot(
                &source.0,
                &captured.0,
                &settings.0,
                Some(42),
                true,
                None,
                Duration::ZERO
            )
            .unwrap()
        );
        assert!(!captured.0.join(PERMISSIONS[6]).exists());
        // The original role owner changes its completed state before boot ends.
        for file in [PERMISSIONS[6], PERMISSIONS[7]] {
            source.write(file, "<roles version='1' packagesHash='post-boot-hash'><role name='android.app.role.HOME'><holder name='settled.home'/></role></roles>");
        }
        assert!(
            take_permissions_after_boot(
                &source.0,
                &captured.0,
                &settings.0,
                Some(42),
                true,
                Some(Duration::from_secs(1)),
                Duration::ZERO
            )
            .unwrap()
        );
        for file in PERMISSIONS {
            assert_eq!(
                fs::read(captured.0.join(file)).unwrap(),
                fs::read(source.0.join(file)).unwrap()
            );
        }
        assert!(permission_completion(&captured.0, &settings.0, Some(42)).unwrap());
    }

    #[test]
    fn stable_partial_initialization_is_not_completion() {
        let source = Fixture::new();
        let captured = Fixture::new();
        captured.write(
            PACKAGES,
            "<packages><version fingerprint='partition' buildFingerprint='build'/></packages>",
        );
        source.permissions(false);
        assert!(snapshot(&source.0, &PERMISSIONS, &[]).unwrap().is_some());
        assert!(!permission_completion(&source.0, &captured.0, Some(42)).unwrap());
        source.permissions(true);
        assert!(permission_completion(&source.0, &captured.0, Some(42)).unwrap());
        assert!(!permission_completion(&source.0, &captured.0, Some(43)).unwrap());
        for file in [PERMISSIONS[2], PERMISSIONS[3]] {
            let tree = aim_android_xml::read(&fs::read(source.0.join(file)).unwrap()).unwrap();
            fs::write(
                source.0.join(file),
                aim_android_xml::abx::write(&tree).unwrap(),
            )
            .unwrap();
        }
        assert!(permission_completion(&source.0, &captured.0, Some(42)).unwrap());
        source.write(&format!("{}.backup", PERMISSIONS[2]), "previous");
        assert!(!permission_completion(&source.0, &captured.0, Some(42)).unwrap());
        fs::remove_file(source.0.join(format!("{}.backup", PERMISSIONS[2]))).unwrap();
        for file in [PERMISSIONS[4], PERMISSIONS[5]] {
            source.write(
                file,
                "<runtime-permissions version='0' fingerprint='other?pc_version=42'/>",
            );
        }
        assert!(!permission_completion(&source.0, &captured.0, Some(42)).unwrap());
    }
    #[test]
    fn native_constructor_copy_creates_root_and_preserves_nested_settings() {
        use aim_storage::guest_inode::{self, GuestInode};
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let source = Fixture::new();
        let settings = Fixture::new();
        let paths: Vec<_> = aim_storage::constructor_capture::FILES
            .iter()
            .map(Path::new)
            .collect();
        let inode = GuestInode {
            uid: Some(1000),
            gid: Some(1000),
            mode: Some(0o640),
        };
        for (i, path) in paths.iter().enumerate() {
            source.write(
                path.to_str().unwrap(),
                &format!("immutable constructor file {i}"),
            );
            guest_inode::record(&source.0.join(path), inode).unwrap();
        }
        assert!(copy::copy_paths(&source.0, &settings.0.join("data"), &paths).is_err());
        copy_constructor_settings(&source.0, &settings.0, &paths).unwrap();
        assert_eq!(
            fs::metadata(settings.0.join("data"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        for path in paths {
            let from = source.0.join(path);
            let to = settings.0.join("data").join(path);
            assert_eq!(fs::read(&from).unwrap(), fs::read(&to).unwrap());
            assert_eq!(guest_inode::read(&to).unwrap(), Some(inode));
            let before = fs::metadata(&from).unwrap();
            let after = fs::metadata(&to).unwrap();
            assert_eq!(before.permissions().mode(), after.permissions().mode());
            assert_eq!((before.uid(), before.gid()), (after.uid(), after.gid()));
            assert_eq!(
                (before.mtime(), before.mtime_nsec()),
                (after.mtime(), after.mtime_nsec())
            );
        }
        assert!(copy_constructor_settings(&source.0, &settings.0, &[]).is_err());
    }

    #[test]
    fn capture_waits_for_complete_settings_in_both_copies() {
        let source = Fixture::new();
        let capture = Fixture::new();
        let files = [
            PACKAGES,
            "data/system/packages.xml.reservecopy",
            "data/system/users/0/package-restrictions.xml",
            "data/system/users/0/package-restrictions.xml.reservecopy",
            "data/system/packages.list",
        ];
        source.write(files[0], "<packages/>");
        source.write(files[1], "<packages/>");
        source.write(
            files[4],
            "android 1000 0 /data/system default:system 0 none 0\n",
        );
        for content in ["", "<package-restrictions>"] {
            source.write(files[2], content);
            source.write(files[3], content);
            assert!(
                !take(&source.0, &capture.0, &files, &WRITING, Duration::ZERO).unwrap(),
                "matching unfinished files must not freeze the constructor snapshot"
            );
            assert!(!capture.0.join(files[0]).exists());
        }
        source.write(files[2], "<package-restrictions/>");
        assert!(!take(&source.0, &capture.0, &files, &WRITING, Duration::ZERO).unwrap());
        source.write(files[3], "<package-restrictions/>");
        assert!(take(&source.0, &capture.0, &files, &WRITING, Duration::ZERO).unwrap());
        assert_eq!(
            fs::read(capture.0.join(files[2])).unwrap(),
            b"<package-restrictions/>"
        );
    }

    #[test]
    fn capture_rejects_atomic_write_and_preserves_constructor_bytes() {
        let source = Fixture::new();
        let capture = Fixture::new();
        let files = [PACKAGES, "data/system/packages.xml.reservecopy"];
        for name in files {
            source.write(
                name,
                "<packages><version fingerprint='constructor'/></packages>",
            );
        }
        source.write(WRITING[0], "previous");
        assert!(!take(&source.0, &capture.0, &files, &WRITING, Duration::ZERO).unwrap());
        fs::remove_file(source.0.join(WRITING[0])).unwrap();
        assert!(take(&source.0, &capture.0, &files, &WRITING, Duration::ZERO).unwrap());
        let immutable = fs::read(capture.0.join(PACKAGES)).unwrap();
        for name in files {
            source.write(name, "<packages><package name='later-app'/></packages>");
        }
        assert_eq!(fs::read(capture.0.join(PACKAGES)).unwrap(), immutable);
        source.write("data/system/packages.xml.reservecopy", "incomplete reserve");
        assert!(!take(&source.0, &capture.0, &files, &WRITING, Duration::ZERO).unwrap());
    }
}

#[path = "userdata/stubs.rs"]
mod stubs;

#[cfg(test)]
#[path = "userdata/attachment_tests.rs"]
mod attachment_tests;
