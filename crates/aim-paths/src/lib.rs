//! Where `cargo aim` (crates/aim-build, docs/build.md) keeps what it fetches
//! and what it builds. The build, the guest crates' build scripts and the
//! tests all find their inputs here, so there is one layout:
//!
//! - `_build/`: large fetched inputs, each verified against a pin: the
//!   system image (the original as a compressed disk image), the AOSP
//!   trees (`_build/aosp`), the ANGLE checkout and its build. A worktree
//!   may link them from another checkout.
//! - `target/aim/`: every build output, per node; `target/aim-cache/`: the
//!   node stamps.
//!
//! The paths are fixed relative to the repository root (the checked-in
//! manifests name some of them), whatever cargo's own target directory is.

use std::path::{Path, PathBuf};

/// The pinned NDK (r28c): the guest crates' linker and bindgen sysroot, the
/// ART exception's compiler and the tests' NDK programs.
pub const NDK_VERSION: &str = "28.2.13676358";

/// The repository root.
pub fn root() -> &'static Path {
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    manifest
        .parent()
        .and_then(Path::parent)
        .expect("crates/aim-paths")
}

/// Large fetched inputs.
pub fn fetched() -> PathBuf {
    root().join("_build")
}

/// AOSP trees fetched at the image's tag: `<project without platform/>/<subtree>`.
pub fn aosp() -> PathBuf {
    fetched().join("aosp")
}

/// Downloaded archives, kept so a refetch needs no network.
pub fn downloads() -> PathBuf {
    fetched().join("downloads")
}

/// The system image (`image` node): the pinned original as a compressed
/// read-only case-sensitive disk image with its translation cache
/// (docs/storage.md). In a worktree it may be a link to the main
/// checkout's.
pub fn system_image() -> PathBuf {
    fetched().join("android16-image.dmg")
}

/// Where the system image is mounted: beside the real image file, so every
/// checkout that links it finds the one attachment.
pub fn system_image_mount() -> PathBuf {
    let image = system_image();
    let real = std::fs::canonicalize(&image).unwrap_or(image);
    real.with_extension("")
}

/// The lock `cargo aim` holds while a guest of its own runs: beside the
/// real system image file, so every checkout that links it shares it
/// (crates/aim-build, `guest_lock`).
pub fn guest_lock() -> PathBuf {
    system_image_mount().with_extension("guest.lock")
}

/// The original image's root (read-only; `image` node), in the mounted
/// system image.
pub fn original_image() -> PathBuf {
    system_image_mount().join("root")
}

/// The ANGLE checkout (`angle` node).
pub fn angle_source() -> PathBuf {
    fetched().join("angle-source")
}

/// Every build output, one directory per node.
pub fn out() -> PathBuf {
    root().join("target/aim")
}

/// Node stamps.
pub fn cache() -> PathBuf {
    root().join("target/aim-cache")
}

/// Generated sources (the AIDL crates the checked-in manifests point at).
pub fn generated() -> PathBuf {
    out().join("gen")
}

/// The image libraries the guest crates link (`libbinder_ndk.so`, ...).
pub fn android_link_dir() -> PathBuf {
    out().join("link")
}

/// Wrappers around the pinned NDK's tools, which `.cargo/config.toml` names.
pub fn ndk_wrappers() -> PathBuf {
    out().join("ndk")
}

/// A host program the `host/<name>` node publishes. Cargo itself builds
/// elsewhere (`.cargo/config.toml`), so the tests' builds do not replace it.
pub fn host_bin(name: &str) -> PathBuf {
    root().join("target/release").join(name)
}

/// A vendor HAL service (`/vendor/bin/hw`).
pub fn hal_bin(name: &str) -> PathBuf {
    out().join("hal/bin").join(name)
}

/// A vendor HAL driver library.
pub fn hal_lib(name: &str) -> PathBuf {
    out().join("hal/lib").join(name)
}

/// A HAL's test client, run by the crate tests from `/data/local/tmp`.
pub fn hal_test(name: &str) -> PathBuf {
    out().join("hal/test").join(name)
}

/// A replaced native daemon.
pub fn daemon_bin(name: &str) -> PathBuf {
    out().join("daemons/bin").join(name)
}

/// The ART exception build (`art` node): `stripped/{lib64,bin}` go into the
/// image.
pub fn art() -> PathBuf {
    out().join("art")
}

/// The regenerated boot image (`boot-image` node): `framework/`.
pub fn boot_image() -> PathBuf {
    out().join("boot-image")
}

/// ANGLE's Metal build (`angle` node): `libEGL.dylib`, `libGLESv2.dylib`.
/// It stays in the checkout's own `out/` (see docs/build.md, "ANGLE").
pub fn angle() -> PathBuf {
    angle_source().join("out/AimRelease")
}

/// The boot renderer, with its own Metal backend and client library.
pub fn gpu_daemon() -> PathBuf {
    out().join("gpu-daemon")
}

/// The MoltenVK release (`moltenvk` node): `libMoltenVK.dylib`, its
/// `LICENSE`, and the Khronos registry `vk.xml` it is built with.
pub fn moltenvk() -> PathBuf {
    out().join("moltenvk")
}

/// Where the derived image is mounted: the system image with the overlay
/// of `image/overlay.toml` in a shadow file (`derived-image` node), and the
/// overlay's translations (`translation-cache` node).
pub fn derived_image_mount() -> PathBuf {
    out().join("derived")
}

/// The shadow file that holds the derived image's changes to the system
/// image.
pub fn derived_image_shadow() -> PathBuf {
    out().join("derived.shadow")
}

/// The derived image's root, the guest's `/`.
pub fn derived_image() -> PathBuf {
    derived_image_mount().join("root")
}

/// The data templates a new data directory starts from (`userdata`
/// node, docs/first-boot.md).
pub fn userdata() -> PathBuf {
    out().join("userdata")
}

/// Markers of tests that skipped for a missing input (see [`skip`]).
pub fn test_skips() -> PathBuf {
    out().join("test-skips")
}

/// The Android SDK: `ANDROID_SDK_ROOT`, else `~/Library/Android/sdk`.
pub fn sdk() -> Option<PathBuf> {
    std::env::var_os("ANDROID_SDK_ROOT")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| Path::new(&h).join("Library/Android/sdk")))
}

/// The pinned NDK, if installed.
pub fn ndk() -> Option<PathBuf> {
    let ndk = sdk()?.join("ndk").join(NDK_VERSION);
    ndk.join("source.properties").exists().then_some(ndk)
}

/// The pinned NDK's LLVM toolchain.
pub fn ndk_toolchain() -> Option<PathBuf> {
    Some(ndk()?.join("toolchains/llvm/prebuilt/darwin-x86_64"))
}

/// The NDK's clang driver for aarch64-linux-android at `api`.
pub fn ndk_clang(api: u32) -> Option<PathBuf> {
    let clang = ndk_toolchain()?.join(format!("bin/aarch64-linux-android{api}-clang"));
    clang.exists().then_some(clang)
}

/// `path` with every link resolved (a tool gets the real path of its
/// input, never a worktree's link), if it exists; otherwise the test
/// skips, naming the `cargo aim` node that builds it.
pub fn input(path: PathBuf, node: &str) -> Option<PathBuf> {
    if let Ok(real) = std::fs::canonicalize(&path) {
        return Some(real);
    }
    skip(&format!(
        "no {} (cargo aim build {node})",
        path.strip_prefix(root()).unwrap_or(&path).display()
    ));
    None
}

/// An official CTS release input (`cts` node), flattened by basename.
pub fn cts(file: &str) -> Option<PathBuf> {
    input(fetched().join("cts").join(file), "cts")
}

/// The original image, resolved, if it holds `file`; otherwise
/// the test skips.
pub fn original_image_with(file: &str) -> Option<PathBuf> {
    input(original_image().join(file), "image")?;
    input(original_image(), "image")
}

/// Records that the running test skipped for a missing input. Plain
/// `cargo test` passes such a test; `cargo aim test`, which builds every
/// input first, fails it.
pub fn skip(reason: &str) {
    eprintln!("skipped: {reason}");
    let exe = std::env::current_exe().ok();
    let exe = exe
        .as_deref()
        .and_then(Path::file_name)
        .map_or("test".into(), |name| name.to_string_lossy());
    let thread = std::thread::current();
    let test = thread.name().unwrap_or("main").replace("::", "-");
    let dir = test_skips();
    if std::fs::create_dir_all(&dir).is_ok() {
        let _ = std::fs::write(
            dir.join(format!("{exe}.{test}.{}", std::process::id())),
            format!("{exe} {test}: {reason}\n"),
        );
    }
}

/// A new directory of this process's own in the system's temporary
/// directory, `<prefix>-<pid>-<n>`: created exclusively, skipping names
/// that exist, so tests running at once and a killed earlier run with the
/// same pid never share one (#2117).
pub fn scratch_dir(prefix: &str) -> PathBuf {
    scratch_dir_in(&std::env::temp_dir(), prefix)
}

/// A [`scratch_dir`] that is removed, with what it holds, when dropped:
/// at the end of a test or when its panic unwinds.
pub struct Scratch(PathBuf);

impl Scratch {
    pub fn new(prefix: &str) -> Self {
        Self(scratch_dir(prefix))
    }
}

impl std::ops::Deref for Scratch {
    type Target = Path;
    fn deref(&self) -> &Path {
        &self.0
    }
}

impl AsRef<Path> for Scratch {
    fn as_ref(&self) -> &Path {
        &self.0
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        match std::fs::remove_dir_all(&self.0) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                eprintln!("{}: {error}", self.0.display())
            }
            _ => {}
        }
    }
}

/// `scratch_dir` in `parent`.
pub fn scratch_dir_in(parent: &Path, prefix: &str) -> PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    loop {
        let dir = parent.join(format!(
            "{prefix}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        match std::fs::create_dir(&dir) {
            Ok(()) => return dir,
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => panic!("{}: {error}", dir.display()),
        }
    }
}

#[cfg(test)]
mod tests {
    /// A scratch directory goes with what it holds when its test ends,
    /// and when the test's panic unwinds.
    #[test]
    fn a_scratch_directory_goes_when_dropped_or_unwound() {
        let scratch = super::Scratch::new("aim-paths-scratch");
        let path = scratch.to_path_buf();
        std::fs::create_dir(path.join("inner")).unwrap();
        std::fs::write(path.join("inner/file"), b"x").unwrap();
        drop(scratch);
        assert!(!path.exists());
        let unwound = std::panic::catch_unwind(|| {
            let scratch = super::Scratch::new("aim-paths-scratch");
            let path = scratch.to_path_buf();
            std::fs::write(path.join("file"), b"x").unwrap();
            std::panic::panic_any(path);
        })
        .unwrap_err();
        assert!(
            !unwound
                .downcast_ref::<std::path::PathBuf>()
                .unwrap()
                .exists()
        );
    }
}
