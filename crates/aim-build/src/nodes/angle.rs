//! `angle`: ANGLE's Metal build (docs/gles-driver.md), the host side of the
//! guest GLES driver, in the checkout `_build/angle-source` at the pin of
//! `upstream/angle.lock`. The checkout is fetched (git, then depot_tools'
//! `gclient sync`) when missing and never changed when present: other
//! checkouts may share it. gn writes `target/aim/angle` with
//! `upstream/angle-args.gn` and the pin's macOS SDK, and ninja builds
//! libEGL and libGLESv2 there.
//!
//! This is the one node that runs the system `ninja` rather than n2
//! (docs/build.md, "n2"): n2 expands a rule's `${rspfile}` inside that
//! rule's `command` to nothing, which breaks gn's actions with response
//! files, and it does not read ninja's logs, so it would rebuild an
//! existing ANGLE tree from scratch.

use super::repo;
use crate::cargo::write_if_changed;
use crate::graph::{Action, Node};
use crate::lockfile::Lock;
use crate::log::Log;
use crate::tools::Tool;
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

const LOCK: &str = "upstream/angle.lock";
const ARGS: &str = "upstream/angle-args.gn";
const METAL_PATCHES: &[(&str, &str)] = &[
    ("FrameBufferMtl.mm", "patches/angle/readback.patch"),
    ("DisplayMtl.mm", "patches/angle/opaque-rgb8-config.patch"),
    ("SurfaceMtl.mm", "patches/angle/opaque-rgb8-surface.patch"),
];
const WRAPPER: &str = "upstream/angle-cc.sh";
const DEPOT_TOOLS: &str = "https://chromium.googlesource.com/chromium/tools/depot_tools.git";

pub fn node() -> Node {
    let out = aim_paths::angle();
    let mut inputs = vec![repo(LOCK), repo(ARGS), repo(WRAPPER)];
    inputs.extend(METAL_PATCHES.iter().map(|(_, patch)| repo(patch)));
    Node {
        name: "angle".into(),
        deps: Vec::new(),
        inputs,
        outputs: vec![out.join("libEGL.dylib"), out.join("libGLESv2.dylib")],
        tools: vec![Tool::Python, Tool::Ninja],
        recipe: 4,
        action: Action::Angle,
        boot: true,
    }
}

pub fn daemon() -> Node {
    let out = aim_paths::gpu_daemon();
    let mut inputs = vec![
        repo("Cargo.toml"),
        repo("Cargo.lock"),
        repo("tools/gen-gpu-thunks.py"),
    ];
    for dir in [
        "tools/gpu-study",
        "crates/aim-host-gpu",
        "crates/aim-binder-host",
        "crates/aim-binder-driver",
        "crates/aim-storage",
        "crates/aim-hostcall",
        "crates/aim-sync-file",
        "crates/aim-paths",
    ] {
        inputs.extend(
            super::files(dir)
                .into_iter()
                .filter(|p| p.extension().is_none_or(|ext| ext != "md"))
                .filter(|p| !p.components().any(|c| c.as_os_str() == "__pycache__")),
        );
    }
    Node {
        name: "gpu-daemon".into(),
        deps: vec![crate::graph::Dep::on("angle")],
        inputs,
        outputs: vec![
            out.join("daemon"),
            out.join("libEGL.dylib"),
            out.join("angle/libEGL.dylib"),
            out.join("angle/libGLESv2.dylib"),
            out.join("angle/lib_angle_libperfetto.dylib"),
            out.join("angle/libc++_chrome.dylib"),
            out.join("angle/libchrome_zlib.dylib"),
            out.join("angle/libthird_party_abseil-cpp_absl.dylib"),
            out.join("angle/libthird_party_protobuf_protobuf_full_and_lite_library.dylib"),
        ],
        tools: vec![Tool::Python, Tool::Ninja, Tool::Rustc],
        recipe: 1,
        action: Action::GpuDaemon,
        boot: true,
    }
}

fn git(log: &mut Log, dir: &Path, args: &[&str]) -> Result<String, String> {
    log.output(Command::new("git").arg("-C").arg(dir).args(args))
}

/// depot_tools first on PATH (gclient, and the tools gn's actions run).
fn path_with(depot_tools: &Path) -> OsString {
    let mut path = depot_tools.as_os_str().to_owned();
    path.push(":");
    path.push(std::env::var_os("PATH").unwrap_or_default());
    path
}

fn fetch(src: &Path, revision: &str, log: &mut Log) -> Result<(), String> {
    let depot_tools = aim_paths::fetched().join("depot_tools");
    if !depot_tools.exists() {
        log.run(
            Command::new("git")
                .args(["clone", "-q", DEPOT_TOOLS])
                .arg(&depot_tools),
        )?;
    }
    fs::create_dir_all(src).map_err(|e| e.to_string())?;
    git(log, src, &["init", "-q"])?;
    git(
        log,
        src,
        &[
            "remote",
            "add",
            "origin",
            "https://chromium.googlesource.com/angle/angle",
        ],
    )?;
    git(log, src, &["fetch", "-q", "--depth=1", "origin", revision])?;
    git(
        log,
        src,
        &[
            "-c",
            "advice.detachedHead=false",
            "checkout",
            "-q",
            "--detach",
            revision,
        ],
    )?;
    let path = path_with(&depot_tools);
    log.run(
        Command::new("python3")
            .arg("scripts/bootstrap.py")
            .current_dir(src)
            .env("PATH", &path),
    )?;
    log.run(
        Command::new(depot_tools.join("gclient"))
            .arg("sync")
            .current_dir(src)
            .env("PATH", &path),
    )
}

/// The macOS SDK `version` (`MAC_SDK_VERSION` of the lock), from the
/// selected Xcode or the Command Line Tools: the pin's toolchain cannot
/// link against later SDKs, whose stubs name targets its lld does not know
/// (#1603).
fn mac_sdk(version: &str, log: &mut Log) -> Result<PathBuf, String> {
    let name = format!("MacOSX{version}.sdk");
    let developer = PathBuf::from(log.output(Command::new("xcode-select").arg("-p"))?.trim());
    [
        developer.join("Platforms/MacOSX.platform/Developer/SDKs"),
        PathBuf::from("/Library/Developer/CommandLineTools/SDKs"),
    ]
    .iter()
    .map(|dir| dir.join(&name))
    .find(|sdk| sdk.exists())
    .ok_or_else(|| format!("{name} is in neither Xcode nor the Command Line Tools ({LOCK})"))
}

pub fn run(log: &mut Log) -> Result<(), String> {
    let lock = Lock::read(&repo(LOCK))?;
    let revision = lock.get("ANGLE_REVISION")?;
    let src = aim_paths::angle_source();
    if !src.exists() {
        fetch(&src, revision, log)?;
    }
    let head = git(log, &src, &["rev-parse", "HEAD"])?;
    if head.trim() != revision {
        return Err(format!(
            "{} is at {}, not the pin {revision} of {LOCK}",
            src.display(),
            head.trim()
        ));
    }
    let out = aim_paths::angle();
    let sdk = mac_sdk(lock.get("MAC_SDK_VERSION")?, log)?;
    let sdk_name = sdk.file_name().unwrap().to_string_lossy().into_owned();
    // gn takes the SDK only inside the build directory, where Chromium's
    // build links Xcode's own.
    let link = out.join("sdk").join(&sdk_name);
    if fs::read_link(&link).ok() != Some(sdk.clone()) {
        fs::create_dir_all(out.join("sdk")).map_err(|e| e.to_string())?;
        let _ = fs::remove_file(&link);
        std::os::unix::fs::symlink(&sdk, &link).map_err(|e| e.to_string())?;
    }
    // Keep ANGLE's tracked sources pristine. The wrapper compiles patched
    // copies from the output directory and records itself in their depfiles.
    let wrapper = fs::read(repo(WRAPPER)).map_err(|e| e.to_string())?;
    for &(source, patch) in METAL_PATCHES {
        let patched = log.output(
            Command::new("patch")
                .args(["-s", "-t", "-N", "-F0", "-r", "/dev/null", "-o", "-", "-i"])
                .arg(repo(patch))
                .arg(src.join("src/libANGLE/renderer/metal").join(source)),
        )?;
        write_if_changed(&out.join(source), patched.as_bytes(), 0o644)?;
    }
    write_if_changed(&out.join("aim-cc.sh"), &wrapper, 0o644)?;
    let mut args = fs::read(repo(ARGS)).map_err(|e| e.to_string())?;
    let sdk_path = serde_json::to_string(&link).map_err(|e| e.to_string())?;
    args.extend(format!("mac_sdk_path = {}\n", sdk_path.replace('$', "\\$")).as_bytes());
    let path = path_with(&aim_paths::fetched().join("depot_tools"));
    // An existing tree with these args regenerates itself (build.ninja's
    // own gn rule) when a .gn file changes.
    if fs::read(out.join("args.gn")).ok() != Some(args.clone()) || !out.join("build.ninja").exists()
    {
        write_if_changed(&out.join("args.gn"), &args, 0o644)?;
        log.run(
            Command::new(src.join("buildtools/mac/gn"))
                .arg("gen")
                .arg(&out)
                .current_dir(&src)
                .env("PATH", &path),
        )?;
    }
    log.run(
        Command::new("ninja")
            .arg("-C")
            .arg(&out)
            .args(["libEGL", "libGLESv2"])
            .env("PATH", &path),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn linked_angle_sources_keep_the_worktrees_patches_separate() {
        let tree = aim_paths::Scratch::new("angle-worktree");
        let shared = tree.join("shared/angle-source");
        let legacy = shared.join("out/AimRelease");
        fs::create_dir_all(&legacy).unwrap();
        fs::create_dir(tree.join("_build")).unwrap();
        std::os::unix::fs::symlink(&shared, tree.join("_build/angle-source")).unwrap();

        let out = tree.join(aim_paths::angle().strip_prefix(aim_paths::root()).unwrap());
        fs::create_dir_all(&out).unwrap();
        fs::copy(repo(WRAPPER), out.join("aim-cc.sh")).unwrap();
        // Another worktree stages its old wrapper before Ninja compiles.
        fs::write(legacy.join("aim-cc.sh"), "exit 1").unwrap();
        for &(name, _) in METAL_PATCHES {
            fs::write(out.join(name), "patched").unwrap();
            let result = Command::new("bash")
                .current_dir(&out)
                .args(["aim-cc.sh", "sh", "-c", "cat \"$1\"", "cc"])
                .arg(shared.join("src/libANGLE/renderer/metal").join(name))
                .output()
                .unwrap();
            assert!(result.status.success(), "{name}: {result:?}");
            assert_eq!(result.stdout, b"patched");
        }
    }
}
