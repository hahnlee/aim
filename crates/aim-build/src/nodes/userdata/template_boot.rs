//! The template's first boot and the check that follows.

use super::snapshot::{take, take_permissions_after_boot};
use super::*;

/// Copies `paths` of each tree into a new clone of the empty image and
/// publishes it as `dest/name`, with the list of its files.
pub(super) fn publish(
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

/// Boots the derived image on the new data directory `dir` to
/// `sys.boot_completed`, taking the package settings as first written
/// and the permission module's state, then stopping the owned boot.
pub(super) fn first_boot(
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
    let (mut written, mut granted, mut completed, mut asked) = (None, None, None, start);
    while written.is_none() || granted.is_none() || completed.is_none() {
        check_boot(session, start, boot_patience, written, granted, completed)?;
        if written.is_none() && take(dir, settings, &settings_files, &WRITING, Duration::ZERO)? {
            written = Some(start.elapsed());
        }
        if written.is_some()
            && granted.is_none()
            && take_permissions_after_boot(dir, permissions, completed, QUIET)?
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

pub(super) fn check_boot(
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
