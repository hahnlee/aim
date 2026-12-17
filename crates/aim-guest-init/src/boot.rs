//! The boot: property init, script loading and init's main loop
//! (`SecondStageMain`) over the [`GuestExecutor`].

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

use aim_android_image::system_server::{NATIVE_SERVICES, parse_native_services};
use aim_android_init::engine::{ActionManager, COLD_BOOT_DONE_PROP, ExecutedCommand, Step};
use aim_android_init::props::load::{
    KernelBootProperties, PropertyInitOptions, create_serialized_property_info, property_init,
    start_property_service,
};
use aim_android_init::props::protocol::{PROP_ERROR_HANDLE_CONTROL_MESSAGE, PROP_SUCCESS, serve};
use aim_android_init::props::service::RESTORECON_PROPERTY;
use aim_android_init::props::{SetEffect, Ucred};
use aim_android_init::rc::{IdResolver, ScriptLoader, vendor_android_version};
use aim_android_init::{ImageRoot, PropertyLookup};
use aim_binder_host::server::Server;
use aim_services::{NativeServices, boot_trace};

use crate::apex;
use crate::executor::{GuestExecutor, Outgoing, PropsAdapter};
use crate::fsops::{Effect, FsOps};
use crate::identity::Identity;
use crate::launch::{
    DryRunLauncher, Exit, HostLauncher, Launcher, LinuxRun, LinuxRunOptions, describe_launch,
};
use crate::mount::DataMount;
use crate::paths::{Layout, Sweep};
use crate::props::{
    AreaReader, Properties, heap_properties, mapped_properties, share_areas, wait_property,
};
use crate::propsvc::{PropertyEvent, PropertySockets, SetRequest};
use crate::supervisor::{DEFAULT_PATH, Planner};

fn init_caught_signal_mask() -> std::io::Result<u64> {
    let mut caught = 0u64;
    for host_signal in 1..32 {
        // Darwin rejects even read-only sigaction queries for these signals (#1200).
        if matches!(host_signal, libc::SIGKILL | libc::SIGSTOP) {
            continue;
        }
        let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
        if unsafe { libc::sigaction(host_signal, std::ptr::null(), &mut action) } < 0 {
            return Err(std::io::Error::other(format!(
                "init signal {host_signal} disposition: {}",
                std::io::Error::last_os_error()
            )));
        }
        if action.sa_sigaction != libc::SIG_DFL && action.sa_sigaction != libc::SIG_IGN {
            let guest_signal = aim_storage::process_namespace::signal_from_host(host_signal);
            if guest_signal > 0 {
                caught |= 1u64 << (guest_signal - 1);
            }
        }
    }
    Ok(caught)
}

/// Wakes the boot loop on every SIGCHLD, as init's signalfd does, so a
/// child's exit (an `exec` ending) is handled at once rather than at the
/// loop's next timeout. The thread ends with the loop's receiver.
fn watch_children(events: mpsc::Sender<PropertyEvent>) -> std::io::Result<Arc<AtomicBool>> {
    // SAFETY: a new kqueue and its signal filter; EVFILT_SIGNAL records the
    // signal beside its disposition.
    let kq = unsafe { libc::kqueue() };
    if kq < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let change = libc::kevent {
        ident: libc::SIGCHLD as usize,
        filter: libc::EVFILT_SIGNAL,
        flags: libc::EV_ADD | libc::EV_CLEAR,
        fflags: 0,
        data: 0,
        udata: std::ptr::null_mut(),
    };
    // SAFETY: registering one event on our kqueue.
    if unsafe { libc::kevent(kq, &change, 1, std::ptr::null_mut(), 0, std::ptr::null()) } < 0 {
        let e = std::io::Error::last_os_error();
        // SAFETY: our kqueue.
        unsafe { libc::close(kq) };
        return Err(e);
    }
    // Property requests can be ahead of ChildExited in the event queue.
    // Publish the hint before waking init so its next poll sees it.
    let exits = Arc::new(AtomicBool::new(false));
    let pending = exits.clone();
    std::thread::spawn(move || {
        loop {
            // SAFETY: waiting on our kqueue into a local event.
            let mut event: libc::kevent = unsafe { std::mem::zeroed() };
            let n =
                unsafe { libc::kevent(kq, std::ptr::null(), 0, &mut event, 1, std::ptr::null()) };
            if n > 0 {
                pending.store(true, Ordering::Relaxed);
                if events.send(PropertyEvent::ChildExited).is_err() {
                    break;
                }
            }
        }
        // SAFETY: our kqueue.
        unsafe { libc::close(kq) };
    });
    Ok(exits)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RunMode {
    /// Describe launches and effects; touch nothing on the host but the
    /// runtime directory layout.
    DryRun,
    /// Launch services and apply effects.
    Run,
}

#[derive(Clone, Debug)]
pub struct BootOptions {
    pub image: PathBuf,
    pub data: PathBuf,
    pub runtime: Option<PathBuf>,
    pub mode: RunMode,
    pub only: Option<BTreeSet<String>>,
    /// Services (and `exec` programs) not to start.
    pub exclude: BTreeSet<String>,
    /// `linux-run`; defaults to the one next to the current executable.
    pub linux_run: Option<PathBuf>,
    /// `linux-run --gpu`, `--vulkan` and `--display` for every service.
    pub gpu: Option<PathBuf>,
    /// Renderer bundle for a private GPU daemon for this boot.
    pub gpu_daemon: Option<PathBuf>,
    pub vulkan: Option<PathBuf>,
    pub display: Option<PathBuf>,
    pub trace: bool,
    /// Run mode: append every binder transaction to this file
    /// ([`trace_binder`]).
    pub binder_trace: Option<PathBuf>,
    /// The calls whose whole data the trace keeps, by interface and code:
    /// each in `<binder_trace>.data/<at>-<sender>-<code>.bin`.
    pub binder_capture: Vec<(String, u32)>,
    /// Run mode: compare these original services with their native models
    /// and log each call to the file (`aim_services::shadow`).
    pub binder_shadow: Option<(Vec<String>, PathBuf)>,
    /// Build mode: claim a new host directory for the native constructor snapshot.
    pub package_constructor_capture: Option<PathBuf>,
    /// `androidboot.*` bootconfig entries (without the prefix).
    pub androidboot: Vec<(String, String)>,
    /// Run mode: stop everything after this long.
    pub timeout: Option<Duration>,
    /// Run mode: a `wait_for_prop` or `exec` still blocked after this long
    /// is simulated. Init waits until the property is set or the exec
    /// exits, so only a partial boot whose selection leaves out a wait's
    /// owner on purpose (an integration test) sets it.
    pub simulate_after: Option<Duration>,
    /// Run mode: the data templates (`userdata` build node) a new data
    /// directory starts from (`aim_storage::data::template`).
    pub userdata: Option<PathBuf>,
    /// Run mode: the keychain file of the users' CE secrets, a throwaway
    /// data directory's; the Mac user's keychain without one.
    pub ce_keychain: Option<PathBuf>,
}

impl BootOptions {
    pub fn merge_androidboot(&mut self, entries: Vec<(String, String)>) {
        for (name, value) in entries {
            self.androidboot.retain(|(existing, _)| existing != &name);
            self.androidboot.push((name, value));
        }
    }
    pub fn new(image: PathBuf, data: PathBuf, mode: RunMode) -> Self {
        Self {
            image,
            data,
            runtime: None,
            mode,
            only: None,
            exclude: BTreeSet::new(),
            linux_run: None,
            gpu: None,
            gpu_daemon: None,
            vulkan: None,
            display: None,
            trace: false,
            binder_trace: None,
            binder_capture: Vec::new(),
            binder_shadow: None,
            package_constructor_capture: None,
            // The device: init.rc imports init.aim.rc and vold reads
            // fstab.aim (image/overlay.toml).
            androidboot: vec![("hardware".to_string(), "aim".to_string())],
            timeout: None,
            simulate_after: None,
            userdata: None,
            ce_keychain: None,
        }
    }
}

/// One executed command and what it did.
#[derive(Clone, Debug)]
pub struct CommandReport {
    pub executed: ExecutedCommand,
    pub effects: Vec<Effect>,
    /// When it ran, since the boot started.
    pub at: Duration,
}

#[derive(Clone, Debug, Default)]
pub struct BootReport {
    pub commands: Vec<CommandReport>,
    /// Waits nobody would satisfy in this mode, satisfied by guest-init.
    pub simulated: Vec<String>,
    /// Launch descriptions in order, by pid.
    pub launches: Vec<(u32, String)>,
    pub exits: Vec<String>,
    pub log: Vec<String>,
    pub triggers: Vec<String>,
    pub fatal: Option<String>,
    pub shutdown: Option<String>,
    /// The boot's preparation steps, the waits of init's queue and the
    /// properties services set, each with when it ended since the boot
    /// started.
    pub timeline: Vec<(Duration, String)>,
    pub property_count: usize,
    pub services_declared: usize,
    pub diagnostics: Vec<String>,
}

impl BootReport {
    pub fn effect_counts(&self) -> BTreeMap<&'static str, usize> {
        let mut counts = BTreeMap::new();
        for command in &self.commands {
            if command.executed.result.is_err() {
                *counts.entry("error").or_default() += 1;
            }
            for effect in &command.effects {
                *counts.entry(effect.kind()).or_default() += 1;
            }
        }
        counts
    }

    /// Distinct services started (excluding init's helpers and `exec`).
    pub fn services_launched(&self) -> BTreeSet<String> {
        let mut out = BTreeSet::new();
        for command in &self.commands {
            for effect in &command.effects {
                if let Effect::Launch { service, .. } = effect
                    && !service.starts_with("exec ")
                    && service != "linkerconfig"
                {
                    out.insert(service.clone());
                }
            }
        }
        out
    }

    pub fn noop_reasons(&self) -> BTreeMap<String, usize> {
        let mut out = BTreeMap::new();
        for command in &self.commands {
            for effect in &command.effects {
                if let Effect::NoOp(text) = effect {
                    let keyword = command
                        .executed
                        .command
                        .split_whitespace()
                        .next()
                        .unwrap_or("")
                        .to_string();
                    // "<verb> <path>: <reason>" groups by reason.
                    let reason = match text.split_once(": ") {
                        Some((head, rest)) if head.contains('/') => rest,
                        _ => text.as_str(),
                    };
                    let key = format!("{keyword}: {reason}");
                    *out.entry(key).or_default() += 1;
                }
            }
        }
        out
    }

    pub fn summary(&self) -> String {
        let counts = self.effect_counts();
        let exec_count = self
            .commands
            .iter()
            .flat_map(|c| &c.effects)
            .filter(|e| matches!(e, Effect::Launch { service, .. } if service.starts_with("exec ")))
            .count();
        let helper_count = self
            .commands
            .iter()
            .flat_map(|c| &c.effects)
            .filter(|e| matches!(e, Effect::Launch { service, .. } if service == "linkerconfig"))
            .count();
        format!(
            "commands executed: {}; services declared: {}; services launched: {} (+{} exec, +{} linkerconfig); effects: {}; simulated waits: {}; triggers: {}; properties: {}{}",
            self.commands.len(),
            self.services_declared,
            self.services_launched().len(),
            exec_count,
            helper_count,
            counts
                .iter()
                .map(|(k, v)| format!("{k}={v}"))
                .collect::<Vec<_>>()
                .join(" "),
            self.simulated.len(),
            self.triggers.len(),
            self.property_count,
            self.fatal
                .as_ref()
                .map(|f| format!("; FATAL: {f}"))
                .unwrap_or_default()
        )
    }
}

/// Set from a signal handler: the running boot stops its services and
/// returns, as at its timeout.
static STOP_REQUESTED: AtomicBool = AtomicBool::new(false);

/// Asks the running boot to stop. Async-signal-safe.
pub fn request_stop() {
    STOP_REQUESTED.store(true, Ordering::Relaxed);
}

pub fn stop_requested() -> bool {
    STOP_REQUESTED.load(Ordering::Relaxed)
}

mod private_logd;
use private_logd::PrivateLogd;

/// A prepared boot.
pub struct Boot {
    pub options: BootOptions,
    pub layout: Layout,
    pub manager: ActionManager,
    pub executor: GuestExecutor,
    private_logd: Option<PrivateLogd>,
    props: Rc<RefCell<Properties>>,
    linux_run: LinuxRun,
    events: Option<Receiver<PropertyEvent>>,
    _sockets: Option<PropertySockets>,
    /// Run mode: the binder host behind every service's `--binder`.
    binder: Option<Arc<Server>>,
    /// Run mode: the system services implemented natively (ADR 0013),
    /// registered once servicemanager is ready.
    native_services: Option<Arc<NativeServices>>,
    /// Drops after executor's HostLauncher has killed and reaped its children.
    gpu_daemon: Option<crate::gpu::Daemon>,
    posix_control: Option<Arc<aim_storage::posix_broker::Controller>>,
    _pty_owner: Option<aim_storage::pty_owner::transport::RunningServer>,
    init_registration: Option<aim_storage::process_namespace::InitRegistration>,
    /// The native status bar runs (`start_status_bar`).
    status_bar: bool,
    pub report: BootReport,
    /// The previous boot's runtime directory, removed while this one runs.
    _sweep: Sweep,
    _image_lease: Option<aim_storage::system::ImageLease>,
    /// `/data`, `/metadata` and `/cache`: in run mode the data directory's
    /// case-sensitive image, attached at it for the boot (docs/storage.md).
    /// Declared last, so it is detached after the rest is dropped.
    data: Rc<RefCell<DataMount>>,
}

/// `servicemanager` sets it once it serves calls.
const SERVICEMANAGER_READY: &str = "servicemanager.ready";
/// [`Boot::prepare`]'s error when a stop request ended it: a clean stop.
pub const STOPPED_PREPARING: &str = "stop requested while the boot prepared";
/// How long the display server may take to listen at its socket.
const DISPLAY_PATIENCE: Duration = Duration::from_secs(10);

/// Waits until the display server listens at `socket`, unless a stop is
/// requested first.
fn wait_for_display(socket: &Path) -> Result<(), String> {
    let deadline = Instant::now() + DISPLAY_PATIENCE;
    while !socket.exists() {
        if stop_requested() {
            return Err(STOPPED_PREPARING.into());
        }
        if Instant::now() > deadline {
            return Err(format!(
                "{}: the display server did not come up within {DISPLAY_PATIENCE:?}",
                socket.display()
            ));
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    Ok(())
}

/// The app host agent's zygote relay socket (`aim-app-host-agent`,
/// docs/app-host.md).
const APP_HOST_ZYGOTE_RELAY: &str = "aim_zygote_relay";

/// The system services the image says are native (ADR 0013): SystemServer
/// does not start them, so they are created here, to be registered with
/// servicemanager once it is ready.
fn start_native_services(
    image: &ImageRoot,
    data: &std::path::Path,
    properties: &std::path::Path,
    server: &Arc<Server>,
    guest_pid: i32,
    constructor_capture: Option<&std::path::Path>,
) -> Result<Option<Arc<NativeServices>>, String> {
    let Ok(list) = image.read(NATIVE_SERVICES) else {
        if constructor_capture.is_some() {
            return Err("original package constructor capture capability unavailable".into());
        }
        return Ok(None);
    };
    let names: Vec<String> = parse_native_services(&String::from_utf8_lossy(&list))
        .map_err(|e| format!("{NATIVE_SERVICES}: {e}"))?
        .into_iter()
        .map(|s| s.name)
        .collect();
    if constructor_capture.is_some() && !names.iter().any(|name| name == "package") {
        return Err("constructor capture requires native package owner; original constructor capture unavailable".into());
    }
    let services = NativeServices::new_for_namespace(server.driver(), &names, guest_pid)
        .map_err(|e| format!("native services: {e}"))?;
    if names.iter().any(|name| name == "package") {
        if let Some(path) = constructor_capture {
            services.configure_package_constructor_capture(path)?;
        }
        services
            .configure_package_image(image.root(), data, &[])
            .map_err(|error| format!("native package image: {error}"))?;
        services
            .configure_package_property_area(properties)
            .map_err(|error| format!("native package properties: {error}"))?;
    }
    Ok(Some(Arc::new(services)))
}

/// Trace every binder transaction into `file`, one tab-separated line
/// each: microseconds since the trace started, device, sender pid and
/// euid, target pid, interface token, code, `oneway` or `sync`; for a
/// synchronous call the nanoseconds until the reply, until a target
/// thread took it and until the sender took the reply (`-` for none); the
/// target's free and looper threads when it was sent; and the sending
/// thread and the target thread that took it (0 for none). The sibling
/// `<file>.pending.tsv` samples outstanding calls and their thread/parent
/// graph every 250 ms; snapshot headers contain pending/returning counts.
/// A call of `captures` (interface, code) also leaves its whole data in
/// `<file>.data/<at>-<sender pid>-<code>.bin`, `<at>` its first column,
/// and its reply's in `...<code>.reply.bin`.
fn trace_binder(
    server: &Arc<Server>,
    file: &std::path::Path,
    captures: &[(String, u32)],
) -> Result<(), String> {
    use std::io::Write;
    let mut out = std::fs::File::create(file).map_err(|e| format!("{}: {e}", file.display()))?;
    let mut pending_path = file.as_os_str().to_os_string();
    pending_path.push(".pending.tsv");
    let pending_path = PathBuf::from(pending_path);
    let mut pending = std::fs::File::create(&pending_path)
        .map_err(|error| format!("{}: {error}", pending_path.display()))?;
    writeln!(pending, "# at_us\tid\trequest_id\tphase\tage_ns\tdevice\tfrom_pid\tfrom_euid\tfrom_tid\tto_pid\tto_tid\tdescriptor\tcode\tdelivered_ns\treplied_ns\twaiting\tloopers\tfrom_parent\tto_parent\tfrom_stack\tto_stack\tfrom_queued\tto_queued")
        .map_err(|error| format!("{}: {error}", pending_path.display()))?;
    let driver = server.driver().clone();
    driver.start_trace();
    let mut data_dir = file.as_os_str().to_os_string();
    data_dir.push(".data");
    let data_dir = PathBuf::from(data_dir);
    if !captures.is_empty() {
        std::fs::create_dir_all(&data_dir).map_err(|e| format!("{}: {e}", data_dir.display()))?;
    }
    for (descriptor, code) in captures {
        driver.capture_trace(descriptor, *code);
    }
    let nanos = |d: Option<Duration>| d.map_or("-".to_string(), |d| d.as_nanos().to_string());
    std::thread::Builder::new()
        .name("binder-trace".into())
        .spawn(move || {
            loop {
                std::thread::sleep(Duration::from_millis(250));
                let mut text = String::new();
                for r in driver.take_trace() {
                    for (data, suffix) in [(&r.data, "bin"), (&r.reply, "reply.bin")] {
                        let Some(data) = data else { continue };
                        let path = data_dir.join(format!("{}-{}-{}.{suffix}", r.at.as_micros(), r.from_pid, r.code));
                        if let Err(error) = std::fs::write(&path, data) {
                            eprintln!("binder trace: {}: {error}", path.display());
                        }
                    }
                    text.push_str(&format!(
                        "{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\n",
                        r.at.as_micros(),
                        r.device,
                        r.from_pid,
                        r.from_euid,
                        r.to_pid,
                        r.descriptor,
                        r.code,
                        if r.oneway { "oneway" } else { "sync" },
                        nanos(r.latency),
                        nanos(r.delivered),
                        nanos(r.returned),
                        r.waiting,
                        r.loopers,
                        r.from_tid,
                        r.to_tid,
                    ));
                }
                let snapshot = driver.pending_trace();
                let returning = snapshot.records.iter().filter(|record| record.returning).count();
                let mut graph = format!("# snapshot\t{}\t{}\t{}\n", snapshot.at.as_micros(), snapshot.records.len() - returning, returning);
                let id = |value: Option<u64>| value.map_or("-".to_string(), |value| value.to_string());
                for record in snapshot.records {
                    let r = record.record;
                    let descriptor = r.descriptor.replace(['\t', '\r', '\n'], " ");
                    graph.push_str(&format!(
                        "{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\n",
                        snapshot.at.as_micros(), record.id, r.transaction_id,
                        if record.returning { "returning" } else { "pending" },
                        record.age.as_nanos(), r.device, r.from_pid, r.from_euid,
                        r.from_tid, r.to_pid, r.to_tid, descriptor, r.code,
                        nanos(r.delivered), nanos(r.latency), r.waiting, r.loopers,
                        id(r.from_parent), id(r.to_parent), id(record.from_stack),
                        id(record.to_stack), record.from_queued, record.to_queued,
                    ));
                }
                if let Err(error) = out.write_all(text.as_bytes()).and_then(|()| pending.write_all(graph.as_bytes())) {
                    eprintln!("binder trace: writing completed or pending records failed: {error}");
                    return;
                }
            }
        })
        .map(drop)
        .map_err(|e| format!("binder trace: {e}"))
}

/// The controller mount points `SetupCgroups` would create from
/// `cgroups.json` (system, then vendor).
pub fn cgroup_mount_points(image: &ImageRoot) -> Vec<String> {
    let mut out = Vec::new();
    for file in ["/system/etc/cgroups.json", "/vendor/etc/cgroups.json"] {
        let Ok(bytes) = image.read(file) else {
            continue;
        };
        let text = String::from_utf8_lossy(&bytes);
        for piece in text.split("\"Path\"").skip(1) {
            let Some(start) = piece.find('"') else {
                continue;
            };
            let rest = &piece[start + 1..];
            let Some(end) = rest.find('"') else {
                continue;
            };
            let path = &rest[..end];
            if path.starts_with('/') && !out.iter().any(|p| p == path) {
                out.push(path.to_string());
            }
        }
    }
    out
}

/// The cgroup v1 controllers of `cgroups.json` (`Cgroups`): each one's
/// controller name, path, mode and owner names.
pub fn cgroup_v1_controllers(image: &ImageRoot) -> Vec<(String, String, u32, String, String)> {
    let Ok(bytes) = image.read("/system/etc/cgroups.json") else {
        return Vec::new();
    };
    let text = String::from_utf8_lossy(&bytes);
    let Some(start) = text.find("\"Cgroups\"") else {
        return Vec::new();
    };
    let section = &text[start..];
    let section = &section[..section.find(']').unwrap_or(section.len())];
    let mut out = Vec::new();
    for object in section.split('{').skip(1) {
        let field = |key: &str| -> Option<String> {
            let rest = &object[object.find(&format!("\"{key}\""))? + key.len() + 2..];
            let rest = &rest[rest.find('"')? + 1..];
            Some(rest[..rest.find('"')?].to_string())
        };
        let (Some(controller), Some(path)) = (field("Controller"), field("Path")) else {
            continue;
        };
        let Ok(mode) = u32::from_str_radix(&field("Mode").unwrap_or_else(|| "0755".into()), 8)
        else {
            continue;
        };
        out.push((
            controller,
            path,
            mode,
            field("UID").unwrap_or_default(),
            field("GID").unwrap_or_default(),
        ));
    }
    out
}

/// The cgroup v2 hierarchy of `cgroups.json` (`Cgroups2`): its path, mode
/// and owner names. The path map gives it a writable directory
/// (`paths::MapKind::Cgroup2`).
pub fn cgroup2_hierarchy(image: &ImageRoot) -> Option<(String, u32, String, String)> {
    let bytes = image.read("/system/etc/cgroups.json").ok()?;
    let text = String::from_utf8_lossy(&bytes);
    let section = &text[text.find("\"Cgroups2\"")?..];
    let field = |key: &str| -> Option<String> {
        let rest = &section[section.find(&format!("\"{key}\""))? + key.len() + 2..];
        let rest = &rest[rest.find('"')? + 1..];
        Some(rest[..rest.find('"')?].to_string())
    };
    let mode = u32::from_str_radix(&field("Mode").unwrap_or_else(|| "0755".into()), 8).ok()?;
    Some((
        field("Path")?,
        mode,
        field("UID").unwrap_or_else(|| "root".into()),
        field("GID").unwrap_or_else(|| "root".into()),
    ))
}

/// Start linux-run's watcher of the pid namespace `table` of `init`: the
/// kernel kills every process of a namespace whose init exits
/// (pid_namespaces(7)), and a watcher outside the guest does so here even
/// when init is SIGKILLed. Its messages go to `log`, so it holds no
/// descriptor of whoever reads init's output.
pub fn watch_namespace(
    linux_run: &std::path::Path,
    table: &std::path::Path,
    init: aim_storage::process_namespace::ProcessIdentity,
    log: &std::path::Path,
) -> std::io::Result<()> {
    use std::io::Read;
    let mut command = std::process::Command::new(linux_run);
    command
        .arg("--pidns-watch")
        .arg(init.host_pid.to_string())
        .arg(init.start_seconds.to_string())
        .arg(init.start_microseconds.to_string())
        .arg(table)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(
            std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(log)?,
        );
    let mut child = aim_storage::inherited::stdio_only(&mut command).spawn()?;
    // Reap the intermediate helper before any service starts; the watcher
    // itself belongs to launchd.
    let status = child.wait()?;
    let mut ready = [0];
    child.stdout.take().unwrap().read_exact(&mut ready)?;
    if !status.success() || ready != [1] {
        return Err(std::io::Error::other("did not start"));
    }
    Ok(())
}

/// A property lookup of the in-process services, whose contract has no
/// error: an unreadable area is reported and reads as unset.
fn lookup_property(areas: &AreaReader, dir: &std::path::Path, name: &str) -> Option<String> {
    areas.get(name).unwrap_or_else(|error| {
        eprintln!("guest-init: reading {name}: {}: {error}", dir.display());
        None
    })
}

fn default_linux_run() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|d| d.join("linux-run")))
        .unwrap_or_else(|| PathBuf::from("linux-run"))
}

impl Boot {
    /// Everything before init's main loop: the runtime layout, property
    /// areas and `PropertyInit`, the ueventd role, the APEX list, scripts,
    /// the boot queue and (run mode) the property sockets.
    pub fn prepare(mut options: BootOptions) -> Result<Self, String> {
        // The paths the boot hands to its owners and processes (the path
        // map's host paths, the runtime's, the binary every guest process
        // runs) are absolute, whatever the working directory of whoever
        // reads them; a relative one is taken from guest-init's. The image
        // exists, so it is resolved, as the data directory's parent is.
        options.image = std::fs::canonicalize(&options.image)
            .map_err(|error| format!("{}: {error}", options.image.display()))?;
        let absolute = |path: &Path| {
            std::path::absolute(path).map_err(|error| format!("{}: {error}", path.display()))
        };
        for path in [
            &mut options.runtime,
            &mut options.linux_run,
            &mut options.gpu,
            &mut options.gpu_daemon,
            &mut options.vulkan,
            &mut options.display,
            &mut options.ce_keychain,
        ] {
            *path = path.as_deref().map(absolute).transpose()?;
        }
        // The boot's start, as the kernel's boot is init's: `ro.boottime.*`
        // and the timeline count from here.
        let epoch = Instant::now();
        boot_trace::start(epoch);
        // The wall clock too, to line the timeline up with logd's.
        let wall = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default();
        let mut timeline = vec![(
            Duration::ZERO,
            format!("boot started at {:.3} (Unix time)", wall.as_secs_f64()),
        )];
        let mut previous = epoch;
        let mut mark = |what: &str| {
            let now = Instant::now();
            boot_trace::between("prepare", what, "", previous, now);
            previous = now;
            timeline.push((now - epoch, what.to_string()));
        };
        let image_lease = aim_storage::system::ImageLease::read_root(&options.image)?;
        let image = ImageRoot::new(&options.image);
        if !image.exists("/system/etc/init/hw/init.rc") {
            return Err(format!(
                "{}: no /system/etc/init/hw/init.rc",
                options.image.display()
            ));
        }
        // The data image attaches while the boot starts (a first run of a
        // new linux-run can wait for a code signature check). The verity
        // owner needs the mounted image before init can launch guests.
        let data = match options.mode {
            RunMode::Run => aim_storage::data::mount_point(&options.data)?,
            RunMode::DryRun => options.data.clone(),
        };
        let layout = Layout::new(options.image.clone(), data, options.runtime.clone());
        let named = options
            .androidboot
            .iter()
            .find(|(k, _)| k == crate::sku::KEY);
        let data_mount = DataMount::start(
            layout.clone(),
            (options.mode == RunMode::Run).then(|| options.data.clone()),
            options.userdata.clone(),
            named.map(|(_, value)| value.clone()),
            epoch,
        )?;
        // Sensor and camera discovery can run while init prepares the runtime
        // and property areas. An explicit bootloader SKU takes precedence.
        let host_sku = (options.mode == RunMode::Run && named.is_none())
            .then(|| {
                std::thread::Builder::new()
                    .name("host-sku".into())
                    .spawn(crate::sku::host)
            })
            .transpose()
            .map_err(|e| format!("host SKU: {e}"))?;
        let data_mount = Rc::new(RefCell::new(data_mount));
        let linux_run_binary = options.linux_run.clone().unwrap_or_else(default_linux_run);
        let linux_run_options = match options.mode {
            RunMode::DryRun => LinuxRunOptions::CONTRACT,
            RunMode::Run => LinuxRunOptions::detect(&linux_run_binary)?,
        };
        let sweep = layout.sweep_runtime().map_err(|e| e.to_string())?;
        layout.prepare_runtime().map_err(|e| e.to_string())?;
        let mut map = layout.path_map();
        std::fs::write(layout.path_map_file(), map.to_file_text()).map_err(|e| e.to_string())?;
        let mut init_registration = None;
        if options.mode == RunMode::Run {
            let process =
                aim_storage::process_namespace::ProcessIdentity::running(unsafe { libc::getpid() })
                    .map_err(|error| error.to_string())?;
            let namespace = format!(
                "init-{}-{}-{}",
                process.host_pid, process.start_seconds, process.start_microseconds
            );
            aim_storage::mount_namespace::Namespace::open(
                layout
                    .path_map_file()
                    .parent()
                    .ok_or("path-map has no owner directory")?,
                &namespace,
            )
            .and_then(|owner| owner.initialize(&map.to_file_text()))
            .map_err(|error| error.to_string())?;
            let registration = aim_storage::process_namespace::InitRegistration::register(
                &layout.identity_dir().join("by-pid"),
                process,
                &namespace,
            )
            .map_err(|error| error.to_string())?;
            let identity = crate::identity::Identity {
                service: "init".into(),
                uid: 0,
                gid: 0,
                groups: Vec::new(),
                capabilities: crate::identity::Capabilities::for_service(0, None),
                seclabel: "u:r:init:s0".into(),
                priority: 0,
                oom_score_adjust: 0,
                rlimits: Vec::new(),
            };
            aim_storage::process_identity::publish(
                &layout.identity_dir().join("by-pid"),
                process.host_pid,
                &identity.to_file_text(),
            )
            .map_err(|error| error.to_string())?;
            aim_storage::process_namespace::register_mount_namespace(
                &layout.identity_dir().join("by-pid"),
                process,
                &namespace,
            )
            .map_err(|error| error.to_string())?;
            let caught = init_caught_signal_mask().map_err(|error| error.to_string())?;
            aim_storage::process_namespace::register_init_signals(
                &layout.identity_dir().join("by-pid"),
                process,
                caught,
            )
            .map_err(|error| error.to_string())?;
            // Publish only after the actual init, mount owner and signal
            // dispositions are registered, before any native or guest service.
            registration
                .activate_pid_mapping(&layout.identity_dir().join("by-pid"))
                .map_err(|error| error.to_string())?;
            watch_namespace(
                &linux_run_binary,
                &layout.identity_dir().join("by-pid"),
                process,
                &layout.logs_dir().join("pidns-watch.log"),
            )
            .map_err(|error| format!("pid namespace watcher: {error}"))?;
            aim_storage::boot_id::BootId::generate(process)
                .and_then(|boot_id| boot_id.publish(&layout.runtime))
                .map_err(|error| format!("boot generation identity: {error}"))?;
            init_registration = Some(registration);
        }
        mark("runtime layout prepared");
        let mut report = BootReport::default();

        let vendor_api_level = vendor_android_version(&image).unwrap_or(36);
        let mut diagnostics = Vec::new();
        let info = create_serialized_property_info(&image, vendor_api_level, &mut diagnostics)?;
        let mut properties = match options.mode {
            RunMode::DryRun => heap_properties(info)?,
            RunMode::Run => mapped_properties(&layout.properties_dir(), info)?,
        };
        let density = match options.mode {
            RunMode::Run => aim_host_display::density::main_display(),
            RunMode::DryRun => None,
        };
        let build_incremental = aim_android_image::identity::read_derived_identity(image.root())?
            .map(|identity| format!("aim.{identity}"));
        let sku = host_sku
            .and_then(|worker| worker.join().expect("host SKU discovery"))
            .map(|s| (crate::sku::KEY.to_string(), s.to_string()));
        let init_options = PropertyInitOptions {
            build_incremental,
            kernel: KernelBootProperties {
                bootconfig: options
                    .androidboot
                    .iter()
                    .cloned()
                    .chain(sku)
                    .map(|(k, v)| (format!("androidboot.{k}"), v))
                    .collect(),
                ..Default::default()
            },
            vendor_api_level,
            ..Default::default()
        };
        diagnostics.extend(property_init(&mut properties, &image, &init_options));
        diagnostics.extend(start_property_service(&mut properties));
        // The Mac's settings the device follows, before init's first
        // action reads them (docs/mac-settings.md).
        let tzdata = image.read(aim_services::tzdata::PATH).unwrap_or_default();
        let mac = match options.mode {
            RunMode::Run => crate::mac::properties(&tzdata),
            RunMode::DryRun => Vec::new(),
        };
        for (name, value) in &mac {
            properties.init_set(name, value);
        }
        // The Mac's SoC, which the device's vendor build.prop leaves to it,
        // and the density its main display shows the device at.
        if options.mode == RunMode::Run {
            for (name, value) in crate::soc::properties() {
                properties.init_set(name, &value);
            }
            if let Some(density) = density {
                properties.init_set(aim_host_display::density::PROP, &density.to_string());
            }
        }
        // ueventd's role: there is no coldboot to wait for.
        properties.init_set(COLD_BOOT_DONE_PROP, "true");
        mark("properties initialized");
        report.diagnostics = diagnostics.iter().map(|d| d.to_string()).collect();

        let apexes = apex::scan(&image);
        let xml = apex::apex_info_list_xml(&apexes);
        std::fs::write(layout.apex_info_list(), &xml).map_err(|e| e.to_string())?;
        apex::write_bootstrap(&layout.bootstrap_apex_dir(), &apexes).map_err(|e| e.to_string())?;
        let mount_namespaces = if options.mode == RunMode::Run {
            // The pinned original apexd bootstrap vector includes virt
            // (RELEASE_AVF_ENABLE_EARLY_VM, original ELF proof in #1228).
            let (owner, bootstrap) =
                crate::mount_namespace::MountNamespaces::setup(&layout, &map, &apexes, true)?;
            let (ids_bootstrap, ids_default) = owner.namespace_ids();
            report.log.push(format!(
                "native mount owners: bootstrap={ids_bootstrap}, default={ids_default}"
            ));
            map = bootstrap;
            Some(owner)
        } else {
            None
        };
        mark("APEX list written");

        let ids = IdResolver::from_image(&image, &properties);
        let scripts = ScriptLoader {
            image: &image,
            properties: &properties,
            ids: &ids,
            vendor_api_level,
            vendor_apexes: Some(apex::vendor_apexes(&apexes)),
            bootstrap_apexes: apex::bootstrap_apexes(&apexes),
        }
        .load();
        for diagnostic in scripts
            .boot
            .diagnostics
            .iter()
            .chain(&scripts.apex.diagnostics)
        {
            report.diagnostics.push(diagnostic.to_string());
        }
        report.services_declared = scripts.apex.services.len().max(scripts.boot.services.len());

        let mounts_data = scripts.boot.actions.iter().any(|action| {
            action.event_trigger == "fs"
                && action.property_triggers.is_empty()
                && action
                    .commands
                    .iter()
                    .any(|command| command.builtin == aim_android_init::rc::Builtin::MountAll)
        });
        let mut manager = ActionManager::new(scripts, vendor_api_level);
        manager.queue_boot(&properties);
        mark("init scripts loaded");

        // The owners' endpoints are one boot's: a reboot (or another boot)
        // in this process names new ones.
        static BOOTS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let boot_number = BOOTS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let posix_control = if options.mode == RunMode::Run {
            let process =
                aim_storage::process_namespace::ProcessIdentity::running(std::process::id() as i32)
                    .map_err(|error| error.to_string())?;
            let endpoint = format!(
                "dev.aim.posix.{}.{}.{}.{boot_number}",
                process.host_pid, process.start_seconds, process.start_microseconds
            );
            let holder = std::fs::canonicalize(linux_run_binary.with_file_name("aim-lock-holder"))
                .map_err(|error| format!("configured POSIX lock holder: {error}"))?;
            let controller = Arc::new(
                aim_storage::posix_broker::Controller::start(aim_storage::posix_broker::Config {
                    endpoint,
                    holder,
                    startup_timeout: Duration::from_secs(5),
                })
                .map_err(|error| error.to_string())?,
            );
            let table = std::fs::canonicalize(layout.identity_dir().join("by-pid"))
                .map_err(|error| error.to_string())?;
            for entry in map.entries() {
                let host = match std::fs::canonicalize(&entry.host) {
                    Ok(host) => host,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                        entry.host.clone()
                    }
                    Err(error) => return Err(error.to_string()),
                };
                if table.starts_with(&host)
                    || layout
                        .runtime
                        .join("posix-control-owner")
                        .starts_with(&host)
                {
                    return Err(
                        "native POSIX identity receipts or locator overlap a guest mount".into(),
                    );
                }
            }
            let init = aim_storage::process_namespace::InitRegistration::read(&table)
                .map_err(|error| error.to_string())?;
            controller
                .bind_namespace(&table, &init)
                .map_err(|error| error.to_string())?;
            controller
                .register_guest(aim_storage::posix_control::Owner {
                    process,
                    guest_pid: 1,
                })
                .map_err(|error| error.to_string())?;
            controller
                .owner_config()
                .and_then(|owner| owner.write(&layout.runtime.join("posix-control-owner")))
                .map_err(|error| error.to_string())?;
            mark("POSIX owner started");
            Some(controller)
        } else {
            None
        };
        let pty_owner = if options.mode == RunMode::Run {
            use std::os::unix::fs::PermissionsExt;
            let runtime = layout.runtime.join("pty-pairs");
            std::fs::create_dir(&runtime)
                .map_err(|error| format!("PTY owner directory: {error}"))?;
            std::fs::set_permissions(&runtime, std::fs::Permissions::from_mode(0o700))
                .map_err(|error| error.to_string())?;
            let runtime = std::fs::canonicalize(runtime).map_err(|error| error.to_string())?;
            let endpoint = format!("dev.aim.pty.{}.{boot_number}", std::process::id());
            let owner = aim_storage::pty_owner::transport::RunningServer::start_with_credentials(
                &endpoint,
                &runtime,
                &layout.identity_dir().join("by-pid"),
            )
            .map_err(|error| format!("PTY owner: {error}"))?;
            owner
                .config
                .write(&layout.runtime.join("pty-control-owner"))
                .map_err(|error| format!("PTY owner locator: {error}"))?;
            aim_binder_host::pty_file::install_owner(&owner.config)
                .map_err(|error| format!("PTY transport owner: {error}"))?;
            mark("PTY owner started");
            Some(owner)
        } else {
            None
        };
        // The binder driver is kernel state, so the init role hosts it
        // (ADR 0012 item 7): one per boot, named for this process.
        let binder_name = format!("dev.aim.guest-init.{}.binder", std::process::id());
        let binder = match options.mode {
            RunMode::Run if linux_run_options.binder => {
                Some(Server::start(&binder_name).map_err(|e| format!("binder host: {e}"))?)
            }
            _ => None,
        };
        let table = layout.identity_dir().join("by-pid");
        let ready = match std::fs::read(table.join("namespace-pid-ready")) {
            Ok(bytes) if bytes == b"AIMNS-PID-READY1\n" => true,
            Ok(_) => return Err("invalid native init PID readiness record".into()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
            Err(error) => return Err(error.to_string()),
        };
        let native_pid = if ready {
            let init = aim_storage::process_namespace::InitRegistration::read(&table)
                .map_err(|error| error.to_string())?;
            if init.process.host_pid != unsafe { libc::getpid() } {
                return Err("native init registration names another process".into());
            }
            1
        } else {
            unsafe { libc::getpid() }
        };
        let mut native_services = None;
        // The display server starts beside the boot (aimctl): what serves
        // or runs from here on may connect to it.
        if let Some(display) = &options.display {
            wait_for_display(display)?;
            mark("display server up");
        }
        // The boot loop's events: property service requests, children's
        // exits and the properties the host sets while the guest runs.
        let (event_sender, event_receiver) = mpsc::channel();
        if let Some(server) = &binder {
            share_areas(&properties, server);
            if let Some(file) = &options.binder_trace {
                trace_binder(server, file, &options.binder_capture)?;
            }
            native_services = start_native_services(
                &image,
                &layout.data.join("data"),
                &layout.properties_dir(),
                server,
                native_pid,
                options.package_constructor_capture.as_deref(),
            )?;
            if let Some(services) = &native_services {
                let properties_dir = layout.properties_dir();
                let areas = AreaReader::new(&properties_dir);
                let wait_dir = properties_dir.clone();
                let socket_dir = layout.socket_dir();
                let sets = std::sync::Mutex::new(event_sender.clone());
                services
                    .configure_app_host(
                        image.root(),
                        &layout.data.join("data"),
                        &layout.bpf_dir(),
                        &layout.net_dir(),
                        Box::new(move |name| lookup_property(&areas, &properties_dir, name)),
                        Box::new(move |name, value, deadline| {
                            let from = Instant::now();
                            let ready = wait_property(&wait_dir, name, value, deadline)
                                .map_err(|e| e.to_string());
                            let on = format!("property:{name}={value}");
                            boot_trace::span(&boot_trace::thread_lane(), "wait", &on, from);
                            ready
                        }),
                        Box::new(move |name, value| {
                            let lane = boot_trace::thread_lane();
                            let set =
                                PropertyEvent::Host(name.to_string(), value.to_string(), lane);
                            drop(sets.lock().unwrap().send(set))
                        }),
                        Box::new(move || {
                            crate::unixsock::connect_at(&socket_dir, APP_HOST_ZYGOTE_RELAY)
                        }),
                        options.display.as_deref(),
                        options.ce_keychain.as_deref(),
                    )
                    .map_err(|e| format!("app host: {e}"))?;
            }
            if let Some((names, log)) = &options.binder_shadow {
                let properties_dir = layout.properties_dir();
                let areas = AreaReader::new(&properties_dir);
                let files = map.clone();
                native_services
                    .as_ref()
                    .ok_or("--binder-shadow: the image has no native services")?
                    .shadow(
                        server.driver(),
                        names,
                        log,
                        image.root(),
                        Box::new(move |name| lookup_property(&areas, &properties_dir, name)),
                        Box::new(move |guest: &str| files.readable_by_others(guest)),
                    )?;
            }
            // Android's notifications on the Mac, from the original
            // NotificationManagerService once it is published.
            if let Some(display) = &options.display {
                let map = map.clone();
                aim_services::notifications::Bridge::start(
                    server.driver(),
                    display,
                    Arc::new(move |guest: &str| map.readable_by_others(guest)),
                );
                // The Mac's Now Playing and screen capture consent, from
                // the original media session and projection services.
                aim_services::media::Bridge::start_for_namespace(
                    server.driver(),
                    display,
                    native_pid,
                );
            }
            // Android's media volume is the Mac's output volume.
            aim_services::volume::start_for_namespace(server.driver(), native_pid);
            mark("binder host and native services started");
        }
        // The renderer needs only its bundle and private socket. Finish
        // its handshake while the data volume is still attaching.
        let gpu_daemon = match (&options.gpu_daemon, options.mode) {
            (Some(bundle), RunMode::Run) => {
                let renderer =
                    crate::gpu::Daemon::start(bundle).map_err(|e| format!("GPU daemon: {e}"))?;
                mark("GPU daemon ready");
                Some(renderer)
            }
            _ => None,
        };
        if options.mode == RunMode::Run {
            // Images without an unconditional fs mount still need DATA
            // before the first service can start.
            data_mount
                .borrow_mut()
                .prepare(mounts_data, native_services.as_ref())?;
        }
        let linux_run = LinuxRun {
            binary: linux_run_binary,
            image: options.image.clone(),
            path_map_file: layout.path_map_file(),
            binder: Some(binder_name),
            gpu: gpu_daemon
                .as_ref()
                .map(|d| d.dir.clone())
                .or_else(|| options.gpu.clone()),
            vulkan: options.vulkan.clone(),
            display: options.display.clone(),
            trace: options.trace,
            options: linux_run_options,
        };
        if options.mode == RunMode::Run && !linux_run_options.missing().is_empty() {
            report.log.push(format!(
                "linux-run lacks {} (docs/guest-init-contract.md): services see the image's own /dev, the host uid, no binder and linux-run's default environment",
                linux_run_options.missing().join(", ")
            ));
        }
        let launcher: Box<dyn Launcher> = match options.mode {
            RunMode::DryRun => Box::new(DryRunLauncher::new(linux_run.clone())),
            RunMode::Run => Box::new(
                HostLauncher::new(linux_run.clone(), layout.clone()).with_posix(
                    posix_control.as_ref().unwrap().clone(),
                    layout.runtime.join("posix-control-owner"),
                ),
            ),
        };
        let planner = Planner {
            layout: layout.clone(),
            map: map.clone(),
            ids,
            vendor_api_level,
            env: vec![("PATH".to_string(), DEFAULT_PATH.to_string())],
            rlimits: Vec::new(),
            boot_epoch: epoch,
        };
        let mut fs = FsOps::new(map, layout.fs_attrs_file(), options.mode == RunMode::Run);
        fs.set_path_map_file(layout.path_map_file());
        if let Some(owner) = mount_namespaces {
            fs.set_mount_namespaces(owner);
        }
        let cgroup2 = cgroup2_hierarchy(&image);
        // The v1 controllers the syscall layer provides are mounted by
        // SetupCgroups (`aim_storage::cgroup_v1`), their owners as
        // libprocessgroup's Mkdir decodes them (an empty one is root).
        for (name, path, mode, uid, gid) in cgroup_v1_controllers(&image) {
            let Some(controller) = aim_storage::cgroup_v1::Controller::from_name(&name) else {
                continue;
            };
            let id = |name: &str| {
                if name.is_empty() {
                    Some(0)
                } else {
                    planner.ids.decode_uid(name).ok()
                }
            };
            let (Some(uid), Some(gid)) = (id(&uid), id(&gid)) else {
                continue;
            };
            fs.cgroup_v1.push(crate::fsops::CgroupV1 {
                controller,
                path,
                mode,
                uid,
                gid,
                host: layout.cgroup_v1_dir(controller),
            });
        }
        let mounted: Vec<String> = fs.cgroup_v1.iter().map(|h| h.path.clone()).collect();
        for root in cgroup_mount_points(&image)
            .iter()
            .map(String::as_str)
            .chain(crate::fsops::LEGACY_CGROUP_ROOTS.iter().copied())
            .filter(|root| cgroup2.as_ref().is_none_or(|(path, ..)| path != root))
            .filter(|root| !mounted.iter().any(|path| path == root))
        {
            fs.add_unmounted_root(root, crate::fsops::CGROUP_REASON);
        }
        fs.cgroup2 = cgroup2.and_then(|(path, mode, uid, gid)| {
            let ids = &planner.ids;
            Some((
                path,
                mode,
                ids.decode_uid(&uid).ok()?,
                ids.decode_uid(&gid).ok()?,
            ))
        });
        let props = Rc::new(RefCell::new(properties));
        let mut executor =
            GuestExecutor::new(props.clone(), launcher, planner, fs, options.only.clone());
        executor.exclude = options.exclude.clone();
        executor.data = Some(data_mount.clone());
        executor.sync_services(manager.services());

        let (events, sockets) = if options.mode == RunMode::Run {
            if options.simulate_after.is_none() {
                executor.vold = binder
                    .as_ref()
                    .map(|server| (server.clone(), event_sender.clone()));
            }
            crate::mac::watch(event_sender.clone(), tzdata, mac);
            executor.child_exits = Some(
                watch_children(event_sender.clone())
                    .map_err(|e| format!("SIGCHLD watcher: {e}"))?,
            );
            let sockets = PropertySockets::start(&layout.socket_dir(), event_sender)
                .map_err(|e| format!("property service sockets: {e}"))?;
            (Some(event_receiver), Some(sockets))
        } else {
            (None, None)
        };
        mark("prepared");
        report.timeline = timeline;

        Ok(Self {
            options,
            layout,
            manager,
            executor,
            private_logd: None,
            props,
            linux_run,
            events,
            _sockets: sockets,
            binder,
            native_services,
            gpu_daemon,
            posix_control,
            _pty_owner: pty_owner,
            init_registration,
            status_bar: false,
            data: data_mount,
            _sweep: sweep,
            _image_lease: image_lease,
            report,
        })
    }

    pub fn properties(&self) -> Rc<RefCell<Properties>> {
        self.props.clone()
    }

    /// Hands the DATA attachment to the process owner after `run` has
    /// completed its child and native-owner shutdown. The owner detaches it
    /// after this process generation has retired its remaining mappings.
    pub fn handoff_data_detach(&mut self) -> Result<(), String> {
        self.data.borrow_mut().handoff_detach()
    }

    /// Hands the executor's queued changes to the action manager.
    fn pump_outbox(&mut self) {
        while let Some(outgoing) = self.executor.outbox.pop_front() {
            match outgoing {
                Outgoing::PropertyChanged(name, value) => {
                    self.manager.property_changed(&name, &value)
                }
                Outgoing::Trigger(trigger) => self.manager.queue_event_trigger(&trigger),
                Outgoing::ExecFinished => self.manager.exec_finished(),
            }
        }
        if let Some(command) = self.manager.take_shutdown_request() {
            self.report.shutdown.get_or_insert(command);
        }
    }

    /// The credentials of a property service peer: the identity of the
    /// service aimd started with that pid, else root (the host user
    /// owns the whole guest).
    fn peer_credentials(&self, request: &SetRequest) -> (Ucred, String) {
        let pid = request.peer_pid.max(0) as u32;
        if let Some(record) = self
            .executor
            .supervisor
            .service_for_pid(pid)
            .and_then(|name| self.executor.supervisor.record(name))
        {
            let context = record
                .def
                .seclabel
                .clone()
                .unwrap_or_else(|| "u:r:init:s0".to_string());
            return (
                Ucred {
                    pid: request.peer_pid,
                    uid: record.def.uid(),
                    gid: record.def.gid(),
                },
                context,
            );
        }
        let identity = Identity::read_entry(
            &self
                .layout
                .identity_dir()
                .join("by-pid")
                .join(pid.to_string()),
        );
        match identity {
            Some(identity) => (
                Ucred {
                    pid: request.peer_pid,
                    uid: identity.uid,
                    gid: identity.gid,
                },
                if identity.seclabel.is_empty() {
                    "u:r:init:s0".to_string()
                } else {
                    identity.seclabel
                },
            ),
            None => (
                Ucred {
                    pid: request.peer_pid,
                    uid: 0,
                    gid: 0,
                },
                "u:r:su:s0".to_string(),
            ),
        }
    }

    /// `HandlePropertySet` for one socket request, then its effects.
    pub fn handle_set_request(&mut self, request: SetRequest) {
        self.executor.sync_services(self.manager.services());
        let (cred, context) = self.peer_credentials(&request);
        let served = serve(
            &mut self.props.borrow_mut(),
            &request.request,
            Some(&context),
            &cred,
        );
        if let Some(error) = &served.error {
            self.report.log.push(format!(
                "setprop from pid {} on {}: {error}",
                request.peer_pid, request.socket
            ));
        }
        let mut reply = served.reply;
        let mut persist = false;
        let at = self.elapsed();
        for effect in served.effects {
            match effect {
                SetEffect::Changed { name, value } => {
                    let lane = self.executor.lane(request.peer_pid as u32);
                    boot_trace::mark(&lane, &format!("set {name}={value}"), "");
                    self.report
                        .timeline
                        .push((at, format!("pid {} set {name}={value}", request.peer_pid)));
                    if name == SERVICEMANAGER_READY && value == "true" {
                        self.register_native_services();
                        self.start_status_bar();
                    }
                    self.executor
                        .outbox
                        .push_back(Outgoing::PropertyChanged(name, value));
                }
                SetEffect::Control(message) => {
                    let result = self.executor.handle_control(&message);
                    self.report.timeline.push((
                        at,
                        format!(
                            "pid {} ctl.{} {}",
                            message.from_pid, message.action, message.target
                        ),
                    ));
                    self.report.log.push(format!(
                        "ctl.{} {} from pid {}: {}",
                        message.action,
                        message.target,
                        message.from_pid,
                        match &result {
                            Ok(effect) => effect.text(),
                            Err(error) => error.clone(),
                        }
                    ));
                    reply = Some(if result.is_ok() {
                        PROP_SUCCESS
                    } else {
                        PROP_ERROR_HANDLE_CONTROL_MESSAGE
                    });
                }
                SetEffect::Restorecon(path) => {
                    // restorecon is a no-op (permissive, no labels); then
                    // the property is set to the path, as init does.
                    let outcome = self.props.borrow_mut().property_set(
                        RESTORECON_PROPERTY,
                        path.as_bytes(),
                        false,
                    );
                    for effect in outcome.effects {
                        if let SetEffect::Changed { name, value } = effect {
                            self.executor
                                .outbox
                                .push_back(Outgoing::PropertyChanged(name, value));
                        }
                    }
                }
                SetEffect::Persist { .. } => persist = true,
            }
        }
        if persist && let Err(error) = self.executor.write_persistent_properties() {
            self.report
                .log
                .push(format!("persistent properties: {error}"));
        }
        if let Some(code) = reply {
            request.reply(code);
        }
        self.pump_outbox();
    }

    /// Registers the native services with servicemanager, which just set
    /// `servicemanager.ready` (again after a restart). On another thread:
    /// servicemanager waits for this property set's reply before it serves
    /// calls.
    fn register_native_services(&mut self) {
        let Some(services) = self.native_services.clone() else {
            return;
        };
        let _ = std::thread::Builder::new()
            .name("native-services".into())
            .spawn(move || {
                if let Err(error) = services.register() {
                    eprintln!("guest-init: native services: {error}");
                }
            });
    }

    /// The native `IStatusBar` in SystemUI's place: once per boot, once
    /// servicemanager is ready. It follows system_server's restarts.
    fn start_status_bar(&mut self) {
        if self.status_bar {
            return;
        }
        if let (Some(server), Some(display)) = (&self.binder, &self.options.display) {
            aim_services::statusbar::StatusBar::start(server.driver(), display);
            self.status_bar = true;
        }
    }

    /// One event of the boot loop's: a child's exit is reaped by the
    /// loop's next process poll.
    fn handle_event(&mut self, event: PropertyEvent) {
        match event {
            PropertyEvent::Set(request) => self.handle_set_request(request),
            PropertyEvent::Host(name, value, lane) => {
                if self.set_host_property(&name, &value, &lane)
                    && name == "sys.boot_completed"
                    && value == "1"
                {
                    self.write_boot_trace();
                }
            }
            PropertyEvent::VoldFinished(op, result) => {
                self.executor.vold_finished(op, result);
                self.manager.exec_finished();
            }
            PropertyEvent::ChildExited => {
                if let Err(e) = self.reap_private_logd() {
                    self.executor.fatal = Some(format!("private logd wait: {e}"));
                }
            }
        }
    }

    /// Sets a property for the host, as init sets one, and runs its
    /// triggers.
    /// Returns whether it was set.
    fn set_host_property(&mut self, name: &str, value: &str, lane: &str) -> bool {
        let result = self.executor.set_host_property(name, value, lane);
        if let Err(error) = &result {
            self.report.log.push(format!("{name}={value}: {error}"));
        }
        self.pump_outbox();
        result.is_ok()
    }

    /// Writes the boot's trace (`aim_services::boot_trace`) to the logs.
    fn write_boot_trace(&mut self) {
        let path = self.layout.logs_dir().join("boot-trace");
        if let Err(error) = boot_trace::write(&path) {
            self.report.log.push(format!("{}: {error}", path.display()));
        }
    }

    /// Since the boot started.
    fn elapsed(&self) -> Duration {
        self.executor.planner.boot_epoch.elapsed()
    }

    fn record_command(&mut self, executed: ExecutedCommand, at: Duration) {
        let effects = self.executor.take_effects();
        let event = executed
            .action
            .rsplit(" && ")
            .next()
            .unwrap_or("")
            .to_string();
        if !event.is_empty() && !event.contains('=') && !self.report.triggers.contains(&event) {
            self.report.triggers.push(event);
        }
        self.report.commands.push(CommandReport {
            executed,
            effects,
            at,
        });
    }

    /// Satisfies a wait nobody will: in a dry run always, in a run after
    /// `simulate_after`.
    fn simulate_property(&mut self, name: &str, value: &str) {
        let _ = self.executor.set_property(name, value);
        self.report.simulated.push(format!("{name}={value}"));
        // A set that init refuses (ro.* already set) still ends the wait
        // the way a daemon setting it would.
        self.manager.property_changed(name, value);
    }

    /// init's main loop. Returns when the queue is idle (dry run), on a
    /// fatal error or shutdown, or at the timeout.
    pub fn run(&mut self) -> &BootReport {
        if self.options.mode == RunMode::Run {
            self.sweep_memfds();
        }
        let deadline = self.options.timeout.map(|t| Instant::now() + t);
        self.executor.stop_at = deadline;
        let dry = self.options.mode == RunMode::DryRun;
        let mut blocked_since: Option<Instant> = None;
        // What init's queue is blocked on, since when, and its trace edge.
        let mut waiting: Option<(Duration, String, String)> = None;
        let mut idle_logged = false;
        // Since when the queue has been idle, for the trace.
        let mut idle_since: Option<Instant> = None;
        let mut steps = 0usize;
        loop {
            if let Some(renderer) = &mut self.gpu_daemon
                && let Err(error) = renderer.check()
            {
                self.report.fatal = Some(format!("GPU daemon: {error}"));
                break;
            }
            steps += 1;
            if steps > 1_000_000 {
                self.report.log.push("step limit reached".to_string());
                break;
            }
            if deadline.is_some_and(|d| Instant::now() >= d) {
                self.report.log.push("timeout reached".to_string());
                break;
            }
            if stop_requested() {
                self.report.log.push("stop requested".to_string());
                break;
            }
            // As init's main loop polls its epoll between commands, one
            // event that came in while a command ran is handled before the
            // next; one per iteration, as init handles one control message
            // (`HandleControlMessages`), so that a stream of them starves
            // neither the queue nor the stop and deadline checks.
            if let Some(event) = self.events.as_ref().and_then(|r| r.try_recv().ok()) {
                self.handle_event(event);
            }
            self.pump_outbox();
            let next_process_action = self.executor.poll_processes();
            self.pump_outbox();
            if self.executor.fatal.is_some() || self.report.shutdown.is_some() {
                break;
            }
            if self.executor.shutdown.is_some() {
                self.report.shutdown = self.executor.shutdown.clone();
                break;
            }
            let logd_deadline = self.private_logd.as_ref().and_then(PrivateLogd::deadline);
            if logd_deadline.is_some_and(|at| Instant::now() >= at) {
                if let Err(e) = self.launch_private_logd() {
                    self.executor.fatal = Some(format!("private logd restart: {e}"));
                    break;
                }
                continue;
            }
            let at = self.elapsed();
            let started = Instant::now();
            let step = {
                let mut adapter = PropsAdapter {
                    props: self.props.clone(),
                    persist: false,
                };
                let step = self
                    .manager
                    .execute_one_command(&mut adapter, &mut self.executor);
                // A builtin's `persist.*` set reached the property service
                // through its socket (`WritePersistentProperty`).
                if adapter.persist
                    && let Err(error) = self.executor.write_persistent_properties()
                {
                    self.report
                        .log
                        .push(format!("persistent properties: {error}"));
                }
                step
            };
            if !matches!(step, Step::WaitingForProperty { .. } | Step::WaitingForExec)
                && let Some((since, what, on)) = waiting.take()
            {
                boot_trace::between("init", "wait", &on, started - (at - since), started);
                self.report.timeline.push((
                    at,
                    format!("waited {:.3} s for {what}", (at - since).as_secs_f64()),
                ));
            }
            let wait = match step {
                Step::Ran(executed) => {
                    blocked_since = None;
                    if let Some(since) = idle_since.take() {
                        // A property trigger's action ends an idle queue.
                        let action = &executed.action;
                        let on = match action.split(" && ").all(|t| t.contains('=')) {
                            true => format!("property:{action}"),
                            false => String::new(),
                        };
                        boot_trace::between("init", "idle", &on, since, started);
                    }
                    let command = match executed.expanded.is_empty() {
                        true => executed.command.clone(),
                        false => executed.expanded.join(" "),
                    };
                    let what = format!("[{}] {command}", executed.action);
                    boot_trace::span("init", &what, "", started);
                    self.record_command(executed, at);
                    continue;
                }
                Step::Idle => {
                    if dry {
                        break;
                    }
                    idle_since.get_or_insert(started);
                    if !idle_logged {
                        idle_logged = true;
                        let elapsed = self.elapsed();
                        self.report.log.push(format!(
                            "boot queue first idle after {:.2} s",
                            elapsed.as_secs_f64()
                        ));
                        self.report
                            .timeline
                            .push((elapsed, "boot queue first idle".to_string()));
                    }
                    None
                }
                Step::WaitingForProperty { name, value } => {
                    if dry {
                        self.simulate_property(&name, &value);
                        continue;
                    }
                    waiting.get_or_insert_with(|| {
                        let on = format!("property:{name}={value}");
                        (at, format!("{name}={value}"), on)
                    });
                    Some(("property", name, value))
                }
                Step::WaitingForExec => {
                    if dry {
                        if let Some(pid) = self.executor.exec_pid.take() {
                            self.report
                                .simulated
                                .push(format!("exec pid {pid} exited 0"));
                            self.executor.handle_exit(pid, Exit::Code(0));
                        } else {
                            self.manager.exec_finished();
                        }
                        continue;
                    }
                    waiting.get_or_insert_with(|| {
                        if let Some(op) = self.executor.vold_pending {
                            let name = format!("IVold.{op:?}");
                            return (at, name.clone(), format!("lane:{name}"));
                        }
                        let pid = self.executor.exec_pid.unwrap_or(0);
                        let launch = self.executor.launches.iter().rev().find(|l| l.pid == pid);
                        let service = launch.map_or("", |l| l.spec.service.as_str());
                        let on = format!("lane:svc/{service}");
                        (at, format!("{service} (pid {pid})"), on)
                    });
                    Some(("exec", String::new(), String::new()))
                }
            };
            // Run mode: sleep until an event, a restart, or the simulate
            // grace period.
            if let (Some((kind, name, value)), Some(after)) = (&wait, self.options.simulate_after) {
                let since = *blocked_since.get_or_insert_with(Instant::now);
                if since.elapsed() >= after {
                    blocked_since = None;
                    if *kind == "property" {
                        self.report.log.push(format!(
                            "nothing selected sets {name}={value}; simulating it"
                        ));
                        self.simulate_property(name, value);
                    } else if let Some(pid) = self.executor.exec_pid {
                        self.report
                            .log
                            .push(format!("exec pid {pid} still running; not waiting"));
                        self.manager.exec_finished();
                    }
                    continue;
                }
            }
            let mut timeout = Duration::from_millis(100);
            for next in next_process_action.into_iter().chain(logd_deadline) {
                timeout = timeout.min(next.saturating_duration_since(Instant::now()));
            }
            if let Some(receiver) = &self.events {
                if let Ok(event) = receiver.recv_timeout(timeout) {
                    self.handle_event(event);
                }
            } else {
                std::thread::sleep(timeout);
            }
        }
        self.finish();
        &self.report
    }

    fn sweep_memfds(&mut self) {
        match std::process::Command::new(&self.linux_run.binary)
            .arg("--sweep-memfds")
            .output()
        {
            Ok(output) if output.status.success() => self
                .report
                .log
                .push(String::from_utf8_lossy(&output.stdout).trim().to_string()),
            Ok(output) => self.report.log.push(format!(
                "memfd cleanup failed: {}: {}",
                output.status,
                String::from_utf8_lossy(&output.stderr)
            )),
            Err(error) => self
                .report
                .log
                .push(format!("memfd cleanup failed: {error}")),
        }
    }

    /// `DoReboot`'s service stop: the services that are not shutdown
    /// critical get SIGTERM in shutdown order and half of
    /// `ro.build.shutdown_timeout` (6 s by default) to exit, then SIGKILL.
    /// The shutdown critical and debugging services go with the rest.
    fn stop_services_for_shutdown(&mut self) {
        let timeout = self
            .property("ro.build.shutdown_timeout")
            .and_then(|v| v.parse::<u64>().ok())
            .map_or(Duration::from_secs(6), Duration::from_secs);
        let stop_first = self.executor.supervisor.shutdown_stop_first();
        if !timeout.is_zero() {
            let pids = self.executor.supervisor.stop_for_shutdown(
                &stop_first,
                true,
                self.executor.launcher.as_mut(),
                &self.executor.planner,
            );
            self.wait_to_be_reaped(&pids, timeout / 2);
        }
        let killed = self.executor.supervisor.stop_for_shutdown(
            &stop_first,
            false,
            self.executor.launcher.as_mut(),
            &self.executor.planner,
        );
        let still: Vec<String> = killed
            .iter()
            .filter(|pid| self.executor.supervisor.is_running_pid(**pid))
            .map(|pid| pid.to_string())
            .collect();
        if !still.is_empty() {
            self.report.log.push(format!(
                "[service-misbehaving]: processes {} still running {} ms after SIGTERM",
                still.join(", "),
                (timeout / 2).as_millis()
            ));
        }
    }

    /// `WaitToBeReaped`: until `pids` have exited or `timeout` passed.
    fn wait_to_be_reaped(&mut self, pids: &[u32], timeout: Duration) {
        let deadline = Instant::now() + timeout;
        loop {
            self.executor.poll_processes();
            if pids
                .iter()
                .all(|pid| !self.executor.supervisor.is_running_pid(*pid))
            {
                return;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return;
            }
            let wait = left.min(Duration::from_millis(50));
            match &self.events {
                Some(receiver) => {
                    if let Ok(event) = receiver.recv_timeout(wait) {
                        self.handle_event(event);
                    }
                }
                None => std::thread::sleep(wait),
            }
        }
    }

    fn finish(&mut self) {
        if self.options.mode == RunMode::Run {
            self.write_boot_trace();
            // Stop new namespace admission before adbd goes offline and the
            // serving Binder/POSIX/verity owners begin their shutdown.
            if let Some(registration) = self.init_registration.take()
                && let Err(error) = registration.remove(&self.layout.identity_dir().join("by-pid"))
            {
                self.executor
                    .fatal
                    .get_or_insert_with(|| format!("init namespace retirement: {error}"));
            }
            if let Some(services) = &self.native_services {
                services.prepare_shutdown();
            }
            self.stop_services_for_shutdown();
            self.executor
                .supervisor
                .kill_all(self.executor.launcher.as_mut());
            // The controller owns its holder children. Retire them before
            // HostLauncher reaps the guest children and retires their
            // corresponding owner records.
            if let Some(controller) = self.posix_control.take()
                && let Err(error) = controller.shutdown()
            {
                self.executor
                    .fatal
                    .get_or_insert(format!("POSIX controller shutdown: {error}"));
            }
            match self.executor.reap_all_processes() {
                Ok(()) => {
                    self.sweep_memfds();
                    if let Some(services) = self.native_services.take()
                        && let Err(error) = services.shutdown()
                    {
                        self.executor.fatal.get_or_insert(error);
                    }
                }
                Err(error) => {
                    self.executor
                        .fatal
                        .get_or_insert(format!("child reap during shutdown: {error}"));
                }
            }
        }
        drop(self.private_logd.take());
        self.report.fatal = self.executor.fatal.clone();
        self.report.timeline.extend(self.data.borrow().timeline());
        self.report.timeline.sort_by_key(|(at, _)| *at);
        self.report.property_count = self.props.borrow().areas().foreach().len();
        self.report.launches = self
            .executor
            .launches
            .iter()
            .map(|l| (l.pid, describe_launch(&self.linux_run, l.pid, &l.spec)))
            .collect();
        self.report.log.append(&mut self.executor.log);
    }

    /// Handles at most one property service request, waiting up to
    /// `timeout` (run mode). Returns whether one was handled.
    pub fn serve_pending(&mut self, timeout: Duration) -> bool {
        let Some(receiver) = &self.events else {
            return false;
        };
        match receiver.recv_timeout(timeout) {
            Ok(PropertyEvent::Set(request)) => {
                self.handle_set_request(request);
                true
            }
            Ok(event) => {
                self.handle_event(event);
                false
            }
            Err(_) => false,
        }
    }

    /// Host paths of the property service sockets (run mode).
    pub fn property_sockets(&self) -> Vec<PathBuf> {
        self._sockets
            .as_ref()
            .map(|s| s.paths().to_vec())
            .unwrap_or_default()
    }

    pub fn property(&self, name: &str) -> Option<String> {
        self.props.borrow().property(name)
    }
}

#[cfg(test)]
mod androidboot_options_tests {
    use super::*;
    #[test]
    fn the_boot_waits_for_the_display_server_to_listen() {
        let dir = std::env::temp_dir().join(format!("aim-display-wait-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let socket = dir.join("display");
        let listening = socket.clone();
        let server = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(30));
            std::os::unix::net::UnixListener::bind(listening).unwrap()
        });
        let start = Instant::now();
        wait_for_display(&socket).unwrap();
        assert!(start.elapsed() >= Duration::from_millis(30));
        drop(server.join().unwrap());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn actual_init_signal_dispositions_exclude_uncatchable_signals() {
        let caught = init_caught_signal_mask().unwrap();
        assert_eq!(caught & ((1 << (9 - 1)) | (1 << (19 - 1))), 0);
        for signal in [libc::SIGKILL, libc::SIGSTOP] {
            let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
            assert_eq!(
                unsafe { libc::sigaction(signal, std::ptr::null(), &mut action) },
                -1
            );
            assert_eq!(
                std::io::Error::last_os_error().raw_os_error(),
                Some(libc::EINVAL)
            );
        }
    }

    #[test]
    fn explicit_debug_port_preserves_device_hardware_and_hardware_override_is_unique() {
        let mut options = BootOptions::new(PathBuf::new(), PathBuf::new(), RunMode::DryRun);
        options.merge_androidboot(vec![("aim.adb.port".into(), "5627".into())]);
        assert!(
            options
                .androidboot
                .contains(&("hardware".into(), "aim".into()))
        );
        assert!(
            options
                .androidboot
                .contains(&("aim.adb.port".into(), "5627".into()))
        );
        options.merge_androidboot(vec![("hardware".into(), "test-device".into())]);
        assert_eq!(
            options
                .androidboot
                .iter()
                .filter(|(name, _)| name == "hardware")
                .count(),
            1
        );
        assert!(
            options
                .androidboot
                .contains(&("hardware".into(), "test-device".into()))
        );
    }
}

#[cfg(test)]
mod capability_boot_tests {
    use super::*;
    /// The data image attaches beside the capability query; a failed
    /// query detaches it and returns before the runtime and services.
    #[test]
    fn failed_capability_query_detaches_data_and_returns_before_service_creation() {
        use std::os::unix::fs::PermissionsExt;
        let root = aim_paths::scratch_dir("aim-capability-boot");
        let image = root.join("image");
        let rc = image.join("system/etc/init/hw/init.rc");
        std::fs::create_dir_all(rc.parent().unwrap()).unwrap();
        std::fs::write(
            rc,
            include_bytes!("../../aim-android-init/tests/golden/image/system/etc/init/hw/init.rc"),
        )
        .unwrap();
        let helper = root.join("failed-helper");
        std::fs::write(&helper, b"#!/bin/sh\nkill -KILL $$\n").unwrap();
        std::fs::set_permissions(&helper, std::fs::Permissions::from_mode(0o700)).unwrap();
        let data = root.join("data");
        let mut options = BootOptions::new(image, data.clone(), RunMode::Run);
        options.linux_run = Some(helper);
        let error = Boot::prepare(options).err().unwrap();
        assert!(
            error.contains("capability query") && error.contains("signal"),
            "{error}"
        );
        let image = std::fs::canonicalize(root.join("data.asif")).unwrap();
        assert_eq!(aim_storage::disk::attachments_of(&image).unwrap(), []);
        assert!(!aim_storage::disk::is_mount_point(&data));
        assert!(!root.join("data.run").exists());
        std::fs::remove_dir_all(root).unwrap();
    }
}

#[cfg(test)]
mod cgroups_json_tests {
    use super::*;

    /// The v1 controllers of `cgroups.json`, as libprocessgroup reads its
    /// descriptors.
    #[test]
    fn v1_controllers_are_read_with_their_modes_and_owners() {
        let root = std::env::temp_dir().join(format!("aim-cgroups-json-{}", std::process::id()));
        std::fs::create_dir_all(root.join("system/etc")).unwrap();
        std::fs::write(
            root.join("system/etc/cgroups.json"),
            r#"{
  "Cgroups": [
    { "Controller": "blkio", "Path": "/dev/blkio", "Mode": "0775", "UID": "system", "GID": "system" },
    { "Controller": "cpuset", "Path": "/dev/cpuset", "Mode": "0755" }
  ],
  "Cgroups2": { "Path": "/sys/fs/cgroup", "Mode": "0775", "UID": "system", "GID": "system" }
}"#,
        )
        .unwrap();
        let image = ImageRoot::new(&root);
        let own = |c: &str, p: &str, m, u: &str, g: &str| {
            (
                c.to_string(),
                p.to_string(),
                m,
                u.to_string(),
                g.to_string(),
            )
        };
        assert_eq!(
            cgroup_v1_controllers(&image),
            vec![
                own("blkio", "/dev/blkio", 0o775, "system", "system"),
                own("cpuset", "/dev/cpuset", 0o755, "", ""),
            ]
        );
        assert_eq!(cgroup2_hierarchy(&image).unwrap().0, "/sys/fs/cgroup");
        std::fs::remove_dir_all(root).unwrap();
    }
}
