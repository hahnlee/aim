//! Graphics buffers and GLES on the derived image (ADR 0012,
//! docs/graphics-buffers.md, docs/gles-driver.md): an NDK program allocates
//! an AHardwareBuffer through the original libui (our allocator HAL over
//! binder, our mapper in-process), creates an EGL context through the
//! original libEGL loader (our GLES driver, ANGLE on the host) and renders
//! into a pbuffer, into the buffer and into a window surface (an
//! ImageReader's queue). It also checks SurfaceControl-style buffer/fence
//! handoffs between independent contexts; no SurfaceFlinger is started.
//!
//! Skipped unless the pinned NDK, the ANGLE build and the derived image
//! (`cargo aim build`) are all present.
//! Run it with a private CARGO_TARGET_DIR: it executes linux-run.

use std::io::Read;
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};

use aim_android_init::ImageRoot;
use aim_android_init::props::Ucred;
use aim_android_init::props::load::{
    KernelBootProperties, PropertyInitOptions, create_serialized_property_info, property_init,
    start_property_service,
};
use aim_android_init::props::protocol::{PROP_SUCCESS, Request, serve};
use aim_binder_host::server::Server;
use aim_guest_init::paths::Layout;
use aim_guest_init::props::mapped_properties;
use aim_guest_init::propsvc::{PropertyEvent, PropertySockets};

const SERVICEMANAGER_LABEL: &str = "u:r:servicemanager:s0";
const ALLOCATOR: &str = "android.hardware.graphics.allocator.IAllocator/default";
const AID_SYSTEM: u32 = 1000;

/// The pinned NDK's clang for the guest (arm64 Android), if installed.
fn ndk_clang() -> Option<PathBuf> {
    aim_paths::ndk_clang(35)
}

/// The derived image of `image/overlay.toml` (`cargo aim build derived-image`).
fn derived_image() -> Option<PathBuf> {
    aim_paths::input(aim_paths::derived_image(), "derived-image")
}

/// Init's property areas and service. `ro.hardware.egl` is what
/// init.aim.rc sets in early-init.
fn start_properties(image: &Path, layout: &Layout) -> Receiver<(String, String)> {
    let (changes, changed) = channel();
    let (up, is_up) = channel();
    let (image, props_dir, socket_dir) = (
        ImageRoot::new(image),
        layout.properties_dir(),
        layout.socket_dir(),
    );
    std::thread::spawn(move || {
        let mut diagnostics = Vec::new();
        let vendor_api_level = aim_android_init::rc::vendor_android_version(&image).unwrap_or(36);
        let info = create_serialized_property_info(&image, vendor_api_level, &mut diagnostics)
            .expect("property_info");
        let mut props = mapped_properties(&props_dir, info).expect("property areas");
        let options = PropertyInitOptions {
            kernel: KernelBootProperties {
                bootconfig: vec![("androidboot.hardware".into(), "aim".into())],
                ..Default::default()
            },
            vendor_api_level,
            ..Default::default()
        };
        property_init(&mut props, &image, &options);
        props.init_set("ro.hardware.egl", "aim");
        start_property_service(&mut props);
        let (events, requests) = channel();
        let _sockets = PropertySockets::start(&socket_dir, events).expect("property sockets");
        up.send(()).unwrap();
        for event in requests {
            let PropertyEvent::Set(request) = event else {
                continue;
            };
            let cred = Ucred {
                pid: request.peer_pid,
                uid: AID_SYSTEM,
                gid: AID_SYSTEM,
            };
            let served = serve(
                &mut props,
                &request.request,
                Some(SERVICEMANAGER_LABEL),
                &cred,
            );
            if served.reply == Some(PROP_SUCCESS)
                && let Request::SetProp2 { name, value } = &request.request
            {
                let _ = changes.send((
                    String::from_utf8_lossy(name).into_owned(),
                    String::from_utf8_lossy(value).into_owned(),
                ));
            }
            if let Some(code) = served.reply {
                request.reply(code);
            }
        }
    });
    is_up
        .recv_timeout(Duration::from_secs(60))
        .expect("property service");
    changed
}

struct Guest<'a> {
    gpu: PathBuf,
    layout: &'a Layout,
    cache: PathBuf,
    binder: String,
}

impl Guest<'_> {
    fn command(&self, seclabel: &str, argv: &[&str]) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_linux-run"));
        c.arg("--path-map")
            .arg(self.layout.path_map_file())
            .arg("--cache")
            .arg(&self.cache)
            .arg("--binder")
            .arg(&self.binder)
            .arg("--seclabel")
            .arg(seclabel)
            .arg("--gpu")
            .arg(&self.gpu)
            .args(argv)
            .stdin(Stdio::null());
        c
    }

    fn run(&self, argv: &[&str]) -> Output {
        Self::output(self.command("u:r:shell:s0", argv))
    }

    fn output(mut command: Command) -> Output {
        let mut child = command
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(180);
        while child.try_wait().unwrap().is_none() {
            if Instant::now() > deadline {
                let _ = child.kill();
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        child.wait_with_output().unwrap()
    }

    fn pending_fence(&self, mode: &str) -> Output {
        let (file, writer) = aim_sync_file::pair().unwrap();
        let (mut ready, notify) = UnixStream::pair().unwrap();
        ready
            .set_read_timeout(Some(Duration::from_secs(60)))
            .unwrap();
        // Keep sources clear of the guest's fd 3 and 4 before pre_exec.
        let high = |fd| {
            // SAFETY: duplicating a live descriptor for the child.
            let raw = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 64) };
            assert!(raw >= 0);
            // SAFETY: this new descriptor is ours.
            unsafe { <OwnedFd as std::os::fd::FromRawFd>::from_raw_fd(raw) }
        };
        let inherited = [high(file.as_raw_fd()), high(notify.as_raw_fd())];
        let raw = inherited.each_ref().map(|fd| fd.as_raw_fd());
        let mut command = self.command("u:r:shell:s0", &["/data/local/tmp/gles_triangle", mode]);
        // SAFETY: only async-signal-safe dup2 between fork and exec.
        unsafe {
            command.pre_exec(move || {
                for (i, fd) in raw.into_iter().enumerate() {
                    if libc::dup2(fd, 3 + i as i32) < 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                }
                Ok(())
            });
        }
        std::thread::scope(|scope| {
            let signal = scope.spawn(move || {
                let mut byte = [0];
                ready
                    .read_exact(&mut byte)
                    .expect("guest observed pending fence");
                assert_eq!(byte, *b"P");
                writer.signal(1);
            });
            let out = Self::output(command);
            drop((inherited, notify, file));
            assert!(
                signal.join().is_ok(),
                "pending fence handshake: {:?}\n{}\n{}",
                out.status,
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr),
            );
            out
        })
    }
}

struct Kill(Child);

impl Drop for Kill {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn log_of(path: &Path) -> String {
    let mut text = String::new();
    let _ = std::fs::File::open(path).map(|mut f| f.read_to_string(&mut text));
    text
}

#[test]
fn allocates_and_renders_through_the_original_libui_and_libegl() {
    graphics(false);
}

#[test]
#[ignore = "run tools/gpu-study/build.sh first"]
fn compare_gpu_daemon() {
    assert!(
        ndk_clang().is_some()
            && aim_paths::angle().join("libGLESv2.dylib").exists()
            && aim_paths::derived_image().exists(),
        "GPU study requires the pinned NDK, ANGLE and derived image"
    );
    graphics(true);
}

fn graphics(study: bool) {
    let Some(clang) = ndk_clang() else {
        aim_paths::skip("the pinned NDK is not installed");
        return;
    };
    if aim_paths::input(aim_paths::angle().join("libGLESv2.dylib"), "angle").is_none() {
        return;
    }
    let Some(image) = derived_image() else { return };

    let dir =
        Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("graphics-{}", std::process::id()));
    let _ = aim_linux_abi::cache::remove_tree(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let layout = Layout::new(image.clone(), dir.join("data"), Some(dir.join("run")));
    layout.prepare().unwrap();
    let mut map = layout.path_map();
    if study {
        use aim_guest_init::paths::{MapEntry, MapKind};
        let driver = aim_paths::out().join("gpu-study/libGLES_aim.so");
        assert!(driver.is_file());
        map.add(MapEntry {
            guest: "/vendor/lib64/egl/libGLES_aim.so".into(),
            host: driver,
            kind: MapKind::ReadOnly,
        });
    }
    std::fs::write(layout.path_map_file(), map.to_file_text()).unwrap();
    let changed = start_properties(&image, &layout);
    // The GPU daemon resolves gralloc memfds through the binder service
    // named for the peer process, as it does on a full boot.
    let binder = format!("dev.aim.guest-init.{}.binder", std::process::id());
    let _server = Server::start(&binder).expect("binder host");
    let guest = Guest {
        gpu: if study {
            aim_paths::out().join("gpu-study/angle")
        } else {
            aim_paths::angle()
        },
        layout: &layout,
        cache: dir.join("cache"),
        binder,
    };

    // init's GenerateLinkerConfiguration: the sphal namespace that
    // libEGL and libui load vendor drivers into.
    let apexes = aim_guest_init::apex::scan(&ImageRoot::new(&image));
    std::fs::write(
        layout.apex_info_list(),
        aim_guest_init::apex::apex_info_list_xml(&apexes),
    )
    .unwrap();
    let linkerconfig = guest.run(&[
        "/apex/com.android.runtime/bin/linkerconfig",
        "--target",
        "/linkerconfig",
    ]);
    assert!(
        linkerconfig.status.success(),
        "linkerconfig: {}",
        String::from_utf8_lossy(&linkerconfig.stderr)
    );

    let sm_log = dir.join("servicemanager.log");
    let log = std::fs::File::create(&sm_log).unwrap();
    let _sm = Kill(
        guest
            .command(SERVICEMANAGER_LABEL, &["/system/bin/servicemanager"])
            .stdout(log.try_clone().unwrap())
            .stderr(log)
            .spawn()
            .unwrap(),
    );
    let deadline = Instant::now() + Duration::from_secs(120);
    loop {
        match changed.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok((name, _)) if name == "servicemanager.ready" => break,
            Ok(_) => {}
            Err(_) => panic!("servicemanager never became ready:\n{}", log_of(&sm_log)),
        }
    }

    let allocator_log = dir.join("allocator.log");
    let log = std::fs::File::create(&allocator_log).unwrap();
    let _allocator = Kill(
        guest
            .command(
                "u:r:hal_graphics_allocator_default:s0",
                &["/vendor/bin/hw/android.hardware.graphics.allocator-service.aim"],
            )
            .stdout(log.try_clone().unwrap())
            .stderr(log)
            .spawn()
            .unwrap(),
    );
    let found = format!("Service {ALLOCATOR}: found");
    let deadline = Instant::now() + Duration::from_secs(120);
    loop {
        let out = guest.run(&["/system/bin/service", "check", ALLOCATOR]);
        if String::from_utf8_lossy(&out.stdout).contains(&found) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "allocator never registered:\n{}",
            log_of(&allocator_log)
        );
        std::thread::sleep(Duration::from_millis(200));
    }

    let program = layout.data.join("data/local/tmp/gles_triangle");
    std::fs::create_dir_all(program.parent().unwrap()).unwrap();
    let built = Command::new(clang)
        .args(["-O2", "-o"])
        .arg(&program)
        .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/gles_triangle.c"))
        .args(["-lEGL", "-lGLESv3", "-lnativewindow", "-lmediandk"])
        .status()
        .unwrap();
    assert!(built.success());
    if study {
        compare(&guest, &allocator_log);
        let _ = aim_linux_abi::cache::remove_tree(&dir);
        return;
    }
    full_graphics(&guest, &allocator_log);
    // Zygote's pattern: the display got (or initialized) before a fork
    // without exec, and a shader no cache has seen compiled in the child.
    let out = guest.run(&["/data/local/tmp/gles_triangle", "fork"]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    eprintln!("{stdout}");
    assert!(
        out.status.success() && stdout.contains("ok fork child of an initialized display draws"),
        "{:?}\n{stdout}\n{}",
        out.status,
        String::from_utf8_lossy(&out.stderr),
    );
    let _ = aim_linux_abi::cache::remove_tree(&dir);
}

fn full_graphics(guest: &Guest<'_>, allocator_log: &Path) {
    let out = guest.run(&["/data/local/tmp/gles_triangle", "rgbx"]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    eprintln!("{stdout}");
    assert!(
        out.status.success()
            && stdout.contains("ok ES2 RGBX window swap, sampled pixels and alpha"),
        "{:?}\n{stdout}\n{}\nallocator:\n{}",
        out.status,
        String::from_utf8_lossy(&out.stderr),
        log_of(allocator_log)
    );
    let out = guest.run(&["/data/local/tmp/gles_triangle"]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    eprintln!("{stdout}");
    assert!(
        out.status.success()
            && stdout.contains("ok SurfaceControl-style handoff: 240 frames, 3 buffers, acquire/release fences, all pixels")
            && stdout.contains("ok native fences: sync_file wait, info, merge, import, fork")
            && stdout.contains("ok done"),
        "{:?}\n{stdout}\n{}\nallocator:\n{}",
        out.status,
        String::from_utf8_lossy(&out.stderr),
        log_of(allocator_log)
    );
    let out = guest.pending_fence("pending");
    let stdout = String::from_utf8_lossy(&out.stdout);
    eprintln!("{stdout}");
    assert!(
        out.status.success()
            && stdout.contains("ok pending native fence: timeout, context-free wait, ownership"),
        "{:?}\n{stdout}\n{}",
        out.status,
        String::from_utf8_lossy(&out.stderr),
    );
}

fn compare(guest: &Guest<'_>, allocator_log: &Path) {
    use std::io::BufRead;
    use std::os::unix::fs::{DirBuilderExt, symlink};
    let bin = aim_paths::out().join("gpu-study");
    // Keep the Unix socket path independent of the checkout path length.
    let scratch = aim_paths::Scratch::new("aim-gpu");
    let gpu = scratch.join("gpu");
    std::fs::DirBuilder::new().mode(0o700).create(&gpu).unwrap();
    std::fs::copy(bin.join("libEGL.dylib"), gpu.join("libEGL.dylib")).unwrap();
    symlink("libEGL.dylib", gpu.join("libGLESv2.dylib")).unwrap();
    let cold = Instant::now();
    let mut daemon = Kill(
        Command::new(bin.join("daemon"))
            .arg(gpu.join("gpu.sock"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let mut line = String::new();
    std::io::BufReader::new(daemon.0.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    assert_eq!(line.trim(), "ready");
    eprintln!("daemon ready {:?}", cold.elapsed());
    let remote = Guest {
        layout: guest.layout,
        cache: guest.cache.clone(),
        binder: guest.binder.clone(),
        gpu,
    };
    full_graphics(&remote, allocator_log);
    for (name, g) in [("direct", guest), ("remote", &remote)] {
        let start = Instant::now();
        let out = g.run(&["/data/local/tmp/gles_triangle", "fork"]);
        eprintln!("initial {name} {:?}", start.elapsed());
        let stdout = String::from_utf8_lossy(&out.stdout);
        eprintln!("{name} {stdout} {}", String::from_utf8_lossy(&out.stderr));
        assert!(
            out.status.success()
                && stdout.contains("ok fork child of an initialized display draws")
        );
    }

    for (name, g) in [("direct", guest), ("remote", &remote)] {
        let out = g.pending_fence("threads");
        let stdout = String::from_utf8_lossy(&out.stdout);
        eprintln!("{name} {stdout} {}", String::from_utf8_lossy(&out.stderr));
        assert!(
            out.status.success()
                && stdout.contains("ok mapped vertices, indexed draw and padded texture rows")
                && stdout.contains("ok buffer upload and readback beyond 64 MiB")
                && (name == "direct"
                    || stdout.contains("ok multi-draw client indices and buffer offsets"))
                && stdout.contains("ok concurrent EGL")
                && stdout.contains("ok ordered window fence")
        );
    }

    let control = Command::new(bin.join("native"))
        .arg(remote.gpu.join("gpu.sock"))
        .output()
        .unwrap();
    assert!(
        control.status.success()
            && String::from_utf8_lossy(&control.stdout)
                .contains("ok independent GPU sessions after multithreaded fork"),
        "{}",
        String::from_utf8_lossy(&control.stderr)
    );
    eprint!("{}", String::from_utf8_lossy(&control.stdout));
    for pair in 0..8 {
        let mut reference = None;
        for remote_first in [false, true] {
            let (name, g) = if remote_first ^ (pair % 2 == 1) {
                ("remote", &remote)
            } else {
                ("direct", guest)
            };
            let cpu = cpu_us(daemon.0.id());
            let start = Instant::now();
            let out = g.run(&["/data/local/tmp/gles_triangle", "bench"]);
            let elapsed = start.elapsed().as_micros();
            let cpu = cpu_us(daemon.0.id()) - cpu;
            let stdout = String::from_utf8_lossy(&out.stdout);
            assert!(
                out.status.success()
                    && stdout.contains("ok fork child of an initialized display draws"),
                "{stdout} {}",
                String::from_utf8_lossy(&out.stderr)
            );
            // Remove each result before the next run. A failed writer
            // cannot inherit pixels from the preceding variant.
            let frames = [0, 1].map(|i| {
                let path = g.layout.data.join(format!("data/local/tmp/frame-{i}.rgba"));
                let pixels = std::fs::read(&path).unwrap();
                std::fs::remove_file(path).unwrap();
                // One synchronous image and one after draining the fence queue.
                assert_eq!(pixels.len(), 2 * 1920 * 1080 * 4);
                pixels
            });
            if let Some(previous) = reference.take() {
                assert!(frames == previous, "different 1080p pixels in pair {pair}");
            } else {
                reference = Some(frames);
            }
            eprintln!("sample {pair} {name} {elapsed} {cpu}");
            for line in stdout.lines().filter(|s| {
                s.starts_with("gpu ")
                    || s.starts_with("hd ")
                    || s.starts_with("hd_only ")
                    || s.starts_with("idle_finish ")
                    || s.starts_with("phases ")
                    || s.starts_with("fenced ")
            }) {
                eprintln!("frame {pair} {name} {line}");
            }
        }
    }
    for pair in 0..8 {
        let mut order = [("direct", guest), ("remote", &remote)];
        if pair % 2 == 1 {
            order.reverse();
        }
        for (name, g) in order {
            let out = g.pending_fence("window");
            let stdout = String::from_utf8_lossy(&out.stdout);
            assert!(
                out.status.success()
                    && stdout.contains("ok native fences: sync_file")
                    && stdout.contains("ok ordered window fence, all pixels, 32 frames with reuse")
                    && stdout.contains("ok window surface swap, top row first"),
                "{name} {stdout} {}",
                String::from_utf8_lossy(&out.stderr)
            );
            let timing = |prefix: &str| {
                stdout
                    .lines()
                    .find(|line| line.starts_with(prefix))
                    .unwrap()
                    .split_whitespace()
                    .rev()
                    .nth(1)
                    .unwrap()
                    .parse::<f64>()
                    .unwrap()
            };
            let swap = timing("timing window frame");
            let fence = timing("timing triangle frame (clear + draw + native fence");
            eprintln!("window {pair} {name} {swap} {fence}");
        }
    }
    let fences = Command::new(bin.join("native"))
        .arg(remote.gpu.join("gpu.sock"))
        .arg("fences")
        .output()
        .unwrap();
    assert!(
        fences.status.success(),
        "{}",
        String::from_utf8_lossy(&fences.stderr)
    );
    eprint!("{}", String::from_utf8_lossy(&fences.stdout));
    drop(daemon.0.stdin.take());
    assert!(daemon.0.wait().unwrap().success());
}

fn cpu_us(pid: u32) -> u64 {
    // SAFETY: Darwin fills the selected fixed-size usage structures.
    unsafe {
        let mut all: libc::rusage = std::mem::zeroed();
        assert_eq!(libc::getrusage(libc::RUSAGE_CHILDREN, &mut all), 0);
        let mut info: libc::rusage_info_v0 = std::mem::zeroed();
        assert_eq!(
            libc::proc_pid_rusage(pid as i32, libc::RUSAGE_INFO_V0, (&raw mut info).cast()),
            0
        );
        let t = |v: libc::timeval| v.tv_sec as u64 * 1000000 + v.tv_usec as u64;
        t(all.ru_utime)
            + t(all.ru_stime)
            + aim_hostcall::clock::ticks_to_ns(info.ri_user_time + info.ri_system_time) as u64
                / 1000
    }
}
