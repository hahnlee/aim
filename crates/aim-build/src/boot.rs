//! `cargo aim boot`: the boot of docs/boot-status.md on what `cargo aim
//! build` built: aim-display owns the window, guest-init boots the derived
//! image with ANGLE for the GPU. The data directory defaults to
//! `target/aim/boot/data` (never the user's runtime profile). SIGUSR1 to
//! aim-display writes the last presented buffer to
//! `target/aim/boot/capture.bmp`. `--windows` runs aim-display in window
//! mode (docs/windows.md) instead of one phone-sized device window, and
//! keeps a shim for each launcher activity in `target/aim/boot/apps`
//! (never the user's Applications folder) while the boot runs, with bundle
//! identifiers scoped to the data directory, apart from other guests'.

use crate::graph::Ctx;
use crate::stop;
use std::ffi::OsString;
use std::fs;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitCode};
use std::time::{Duration, Instant};

pub fn run(
    ctx: &Ctx,
    data: Option<&str>,
    windows: bool,
    extra: &[String],
) -> Result<ExitCode, String> {
    let _guest = crate::guest_lock()?;
    stop::on_signals("boot");
    let dir = aim_paths::out().join("boot");
    let data = data.map_or(dir.join("data"), PathBuf::from);
    fs::create_dir_all(&data).map_err(|e| format!("{}: {e}", data.display()))?;
    let display = start_display(ctx, &dir, windows)?;
    let mut now = stop::Running {
        display: Some(display.id()),
        data: Some(data.clone()),
        ..Default::default()
    };
    stop::running(now.clone());
    if windows {
        let binary = ctx.workspace.host_bin("aim-apps");
        let apps = Command::new(&binary)
            .args(shims_args(ctx, &dir, &data))
            .process_group(0)
            .spawn()
            .map_err(|e| format!("aim-apps: {e}"))?;
        now.apps = Some((apps.id(), binary, dir.join("apps")));
        stop::running(now.clone());
    }
    let display_socket = dir.join("display");
    let mut command = if extra
        .iter()
        .any(|arg| matches!(arg.as_str(), "--gpu" | "--gpu-daemon"))
    {
        guest_init_base(ctx, &data, &display_socket)
    } else {
        guest_init(ctx, &data, &display_socket)
    };
    let mut init = command
        .arg("--image-logd")
        .arg(ctx.workspace.host_bin("aim-logd"))
        .args(extra)
        .process_group(0)
        .spawn()
        .map_err(|e| format!("guest-init: {e}"))?;
    now.init = Some(init.id());
    stop::running(now.clone());
    let status = init.wait().map_err(|e| format!("guest-init: {e}"))?;
    // A signal from here on finds nothing to stop; guest-init is reaped.
    stop::forget();
    now.init = None;
    stop::stop(now);
    Ok(if status.success() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

/// Starts aim-display with its socket and capture file in `dir` (in window
/// mode when `windows`) and waits for its socket. Like the other children
/// of a command that handles its signals ([`stop::on_signals`]), it has a
/// process group of its own: a terminal's Ctrl-C or hangup reaches only
/// the command, whose stop ends the guest before the display.
pub fn start_display(ctx: &Ctx, dir: &Path, windows: bool) -> Result<Child, String> {
    let mut command = Command::new(ctx.workspace.host_bin("aim-display"));
    command.process_group(0);
    spawn_display(command, dir, if windows { "windows" } else { "device" })
}

pub fn start_display_binary(binary: &Path, dir: &Path, mode: &str) -> Result<Child, String> {
    spawn_display(Command::new(binary), dir, mode)
}

fn spawn_display(mut command: Command, dir: &Path, mode: &str) -> Result<Child, String> {
    let socket = dir.join("display");
    fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let _ = fs::remove_file(&socket);
    let mut display = command
        .args(display_args(dir, mode))
        .spawn()
        .map_err(|e| format!("aim-display: {e}"))?;
    let deadline = Instant::now() + Duration::from_secs(10);
    while !socket.exists() {
        if Instant::now() > deadline || display.try_wait().map_err(|e| e.to_string())?.is_some() {
            let _ = display.kill();
            return Err("aim-display did not come up".into());
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    Ok(display)
}

/// guest-init with the standard flags of docs/boot-status.md.
pub fn guest_init(ctx: &Ctx, data: &Path, display: &Path) -> Command {
    let mut command = guest_init_base(ctx, data, display);
    command.arg("--gpu-daemon").arg(aim_paths::gpu_daemon());
    command
}

fn guest_init_base(ctx: &Ctx, data: &Path, display: &Path) -> Command {
    let mut command = Command::new(ctx.workspace.host_bin("guest-init"));
    command
        .arg("--image")
        .arg(aim_paths::derived_image())
        .arg("--data")
        .arg(data)
        .arg("--run")
        .arg("--vulkan")
        .arg(aim_paths::moltenvk())
        .arg("--display")
        .arg(display)
        .arg("--userdata")
        .arg(aim_paths::userdata());
    command
}

/// aim-apps's arguments: shims in `dir/apps` for the guest booted from the
/// derived image with `data`, following installs, with bundle identifiers
/// of their own.
fn shims_args(ctx: &Ctx, dir: &Path, data: &Path) -> Vec<OsString> {
    vec![
        "shims".into(),
        "--image".into(),
        aim_paths::derived_image().into(),
        "--data".into(),
        data.join("data").into(),
        "--display".into(),
        dir.join("display").into(),
        "--host".into(),
        ctx.workspace.host_bin("aim-display").into(),
        "--into".into(),
        dir.join("apps").into(),
        "--watch".into(),
        "--scoped".into(),
    ]
}

/// aim-display's arguments: its socket and capture file in `dir`, and a
/// phone-sized device window or window mode with the shims in `dir/apps`.
fn display_args(dir: &Path, mode: &str) -> Vec<OsString> {
    let mut args: Vec<OsString> = vec!["--socket".into(), dir.join("display").into()];
    args.extend(["--mode", mode].map(OsString::from));
    if mode == "windows" {
        // The shims show the guest's notifications.
        args.push("--apps".into());
        args.push(dir.join("apps").into());
    } else {
        args.extend(["--size", "1080x1920"].map(OsString::from));
    }
    args.push("--capture".into());
    args.push(dir.join("capture.bmp").into());
    args
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn headless_display_has_fixed_size_and_no_shims() {
        let args = display_args(Path::new("/b"), "headless");
        let args: Vec<_> = args.iter().map(|a| a.to_str().unwrap()).collect();
        assert_eq!(
            args,
            [
                "--socket",
                "/b/display",
                "--mode",
                "headless",
                "--size",
                "1080x1920",
                "--capture",
                "/b/capture.bmp"
            ]
        );
    }

    #[test]
    fn display_captures_next_to_its_socket() {
        let args = display_args(Path::new("/b"), "device");
        let args: Vec<_> = args.iter().map(|a| a.to_str().unwrap()).collect();
        assert_eq!(
            args,
            [
                "--socket",
                "/b/display",
                "--mode",
                "device",
                "--size",
                "1080x1920",
                "--capture",
                "/b/capture.bmp"
            ]
        );
        let args = display_args(Path::new("/b"), "windows");
        let args: Vec<_> = args.iter().map(|a| a.to_str().unwrap()).collect();
        assert_eq!(
            args,
            [
                "--socket",
                "/b/display",
                "--mode",
                "windows",
                "--apps",
                "/b/apps",
                "--capture",
                "/b/capture.bmp"
            ]
        );
    }
}
