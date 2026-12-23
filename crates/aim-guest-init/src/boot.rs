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
use crate::props::{Properties, heap_properties, mapped_properties, share_areas};
use crate::propsvc::{PropertyEvent, PropertySockets, SetRequest};
use crate::supervisor::{DEFAULT_PATH, Planner};

mod prepare;
mod run;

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
            // The device: init.rc imports init.aim.rc and vold reads
            // fstab.aim (image/overlay.toml).
            androidboot: vec![("hardware".to_string(), "aim".to_string())],
            timeout: None,
            simulate_after: None,
            userdata: None,
        }
    }
}

/// One executed command and what it did.
#[derive(Clone, Debug)]
pub struct CommandReport {
    pub executed: ExecutedCommand,
    pub effects: Vec<Effect>,
    /// When it began and ended, since the boot started.
    pub at: Duration,
    pub end: Duration,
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

/// The system services the image says are native (ADR 0013): SystemServer
/// does not start them, so they are created here, to be registered with
/// servicemanager once it is ready.
fn start_native_services(
    image: &ImageRoot,
    server: &Arc<Server>,
    guest_pid: i32,
) -> Result<Option<Arc<NativeServices>>, String> {
    let Ok(list) = image.read(NATIVE_SERVICES) else {
        return Ok(None);
    };
    let names: Vec<String> = parse_native_services(&String::from_utf8_lossy(&list))
        .map_err(|e| format!("{NATIVE_SERVICES}: {e}"))?
        .into_iter()
        .map(|s| s.name)
        .collect();
    let services = NativeServices::new_for_namespace(server.driver(), &names, guest_pid)
        .map_err(|e| format!("native services: {e}"))?;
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

fn default_linux_run() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|d| d.join("linux-run")))
        .unwrap_or_else(|| PathBuf::from("linux-run"))
}

impl Boot {}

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
