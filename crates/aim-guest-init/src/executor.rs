//! The real [`CommandExecutor`]: init's builtins as aimd performs
//! them. Service commands go to the [`Supervisor`], filesystem commands to
//! [`FsOps`], and everything the Darwin host has no counterpart for is a
//! logged [`Effect::NoOp`] with its reason.
//!
//! Roles aimd plays itself instead of starting the original daemon:
//!
//! - `ueventd`: no device nodes are created; `ro.cold_boot_done` is set
//!   before the boot starts.
//! - `apexd-bootstrap`, `apexd-snapshotde`: APEXes are pre-flattened;
//!   `apexd.status` goes to `ready` when `apexd-snapshotde` would run.
//!   `apexd` itself does start: the derived image's replacement
//!   (`daemons/apexd`) serves `apexservice` from the APEX info list and
//!   reports `activated` and `apex.all.ready`.

use std::cell::RefCell;
use std::collections::{BTreeSet, VecDeque};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use aim_android_init::PropertyLookup;
use aim_android_init::engine::{
    Command, CommandExecutor, CommandFlow, ExecSpec, InitAction, InitProperties, Invocation,
    PERSISTENT_PROPERTIES_READY_PROP,
};
use aim_android_init::props::service::ControlMessage;
use aim_android_init::props::{SetEffect, SetOutcome};
use aim_android_init::rc::{CommandSpec, Rlimit, Service, expand_props};
use aim_services::{app_host::VoldBoot, boot_trace};

use crate::fscrypt::Action;
use crate::fsops::{Effect, FsOps, parse_mode};
use crate::launch::{Exit, LaunchSpec, Launcher};
use crate::mount::DataMount;
use crate::props::{Properties, decode_persistent_properties, encode_persistent_properties};
use crate::supervisor::{Planner, StartOutcome, Supervisor, SupervisorEvent, template_service};

fn setup_cgroup_hierarchy(
    fs: &mut FsOps,
    root: &str,
    mode: u32,
    uid: u32,
    gid: u32,
) -> Result<(), String> {
    // MountV2CgroupController applies the descriptor to the mounted root before
    // CreateV2SubHierarchy. ProcessGroup reads this root's owner for new groups.
    for path in [
        root.to_owned(),
        format!("{root}/apps"),
        format!("{root}/system"),
    ] {
        fs.mkdir(&path, Some(mode), Some(uid), Some(gid))?;
        // Android delegates process migration to system_server. cgroup v2 also
        // checks its write access to the source and destination's common ancestor.
        let procs = format!("{path}/cgroup.procs");
        fs.chown(uid, Some(gid), &procs)?;
        fs.chmod(mode, &procs)?;
    }
    Ok(())
}

/// Something the boot loop must hand to the action manager.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outgoing {
    PropertyChanged(String, String),
    Trigger(String),
    ExecFinished,
}

/// Services whose role aimd plays.
pub const ROLE_SERVICES: &[&str] = &["ueventd", "apexd-bootstrap", "apexd-snapshotde"];

/// Linux resource limits Darwin has no counterpart for.
const LINUX_ONLY_RLIMITS: &[(u32, &str)] = &[
    (10, "RLIMIT_LOCKS"),
    (11, "RLIMIT_SIGPENDING"),
    (12, "RLIMIT_MSGQUEUE"),
    (13, "RLIMIT_NICE"),
    (14, "RLIMIT_RTPRIO"),
    (15, "RLIMIT_RTTIME"),
];

/// The shutdown target of `reboot_into_recovery({"--prompt_and_wipe_data",
/// "--reason=..."})`, less the reason.
const RECOVERY_WIPE: &str = "reboot,recovery --prompt_and_wipe_data --reason=";

/// `/data/property/persistent_properties`.
pub const PERSISTENT_PROPERTY_FILE: &str = "/data/property/persistent_properties";

/// Set once `init_user0` has prepared user 0's DE storage and the data
/// template's files are in it: the app host's package boot, whose writes
/// under /data follow them, waits for it.
const USER0_DE_READY: &str = "vendor.aim.user0.de_ready";

/// How a process launch is reported.
#[derive(Clone, Debug)]
pub struct LaunchRecord {
    pub pid: u32,
    pub spec: LaunchSpec,
    /// A helper init runs itself (linkerconfig), not a service.
    pub helper: bool,
}

pub struct GuestExecutor {
    pub props: Rc<RefCell<Properties>>,
    pub supervisor: Supervisor,
    pub launcher: Box<dyn Launcher>,
    pub planner: Planner,
    pub fs: FsOps,
    /// `--only`: services outside the set are not started.
    pub only: Option<BTreeSet<String>>,
    /// `--exclude`: services (and `exec` programs) in the set are not
    /// started.
    pub exclude: BTreeSet<String>,
    pub outbox: VecDeque<Outgoing>,
    pub launches: Vec<LaunchRecord>,
    /// Effects of the command being executed.
    current: Vec<Effect>,
    /// init's log lines (reaps, restarts, errors outside commands).
    pub log: Vec<String>,
    pub fatal: Option<String>,
    pub shutdown: Option<String>,
    /// Exits observed while waiting for a helper, handled afterwards.
    deferred_exits: Vec<(u32, Exit)>,
    pub(crate) child_exits: Option<Arc<AtomicBool>>,
    next_reap: Instant,
    /// The running exec service's pid and name.
    pub exec_pid: Option<u32>,
    pub(crate) vold: Option<(
        Arc<aim_binder_host::server::Server>,
        std::sync::mpsc::Sender<crate::propsvc::PropertyEvent>,
    )>,
    pub(crate) vold_pending: Option<VoldBoot>,
    exec_service: Option<String>,
    /// The exec service (`init_user0`'s) after which the data template's
    /// files are placed.
    template_after: Option<String>,
    pub helper_timeout: Duration,
    /// The boot's deadline (`--timeout`): a wait for a helper ends there
    /// too, as it does when a stop is requested.
    pub stop_at: Option<Instant>,
    /// `/data`, `/metadata` and `/cache`, which `mount_all` mounts.
    pub data: Option<Rc<RefCell<DataMount>>>,
}

impl GuestExecutor {
    pub fn new(
        props: Rc<RefCell<Properties>>,
        launcher: Box<dyn Launcher>,
        planner: Planner,
        fs: FsOps,
        only: Option<BTreeSet<String>>,
    ) -> Self {
        Self {
            props,
            supervisor: Supervisor::new(),
            launcher,
            planner,
            fs,
            only,
            exclude: BTreeSet::new(),
            outbox: VecDeque::new(),
            launches: Vec::new(),
            current: Vec::new(),
            log: Vec::new(),
            fatal: None,
            shutdown: None,
            deferred_exits: Vec::new(),
            child_exits: None,
            next_reap: Instant::now(),
            exec_pid: None,
            vold: None,
            vold_pending: None,
            exec_service: None,
            template_after: None,
            helper_timeout: Duration::from_secs(60),
            stop_at: None,
            data: None,
        }
    }

    /// Effects of the last executed command.
    pub fn take_effects(&mut self) -> Vec<Effect> {
        std::mem::take(&mut self.current)
    }

    fn effect(&mut self, effect: Effect) {
        self.current.push(effect);
    }

    /// Makes the supervisor aware of a service list (the engine's list at
    /// the last command, or the one passed here).
    pub fn sync_services(&mut self, services: &[Service]) {
        self.supervisor.sync(services);
    }

    /// init setting a property (`SetProperty` from init's main thread).
    pub fn set_property(&mut self, name: &str, value: &str) -> Result<(), String> {
        // A service's state is its own lane's, set as it starts or exits.
        let lane = match name.strip_prefix("init.svc.") {
            Some(service) => format!("svc/{service}"),
            None => "init".to_string(),
        };
        let outcome = self.props.borrow_mut().init_set(name, value);
        self.finish_property_set(outcome, &lane)
    }

    /// A native service's SystemProperties.set, including persistent storage.
    /// `lane` is the setter's in the boot's trace.
    pub fn set_host_property(&mut self, name: &str, value: &str, lane: &str) -> Result<(), String> {
        let outcome = self.props.borrow_mut().builtin_set(name, value);
        self.finish_property_set(outcome, lane)
    }

    fn finish_property_set(&mut self, outcome: SetOutcome, lane: &str) -> Result<(), String> {
        if !outcome.is_success() {
            return Err(outcome.error.unwrap_or_default());
        }
        let persist = outcome
            .effects
            .iter()
            .any(|e| matches!(e, SetEffect::Persist { .. }));
        for effect in outcome.effects {
            if let SetEffect::Changed { name, value } = effect {
                boot_trace::mark(lane, &format!("set {name}={value}"), "");
                self.outbox
                    .push_back(Outgoing::PropertyChanged(name, value));
            }
        }
        if persist {
            self.write_persistent_properties()?;
        }
        Ok(())
    }

    /// Why `--only`/`--exclude` keep a service or `exec` program from
    /// starting.
    fn filtered(&self, name: &str) -> Option<String> {
        if self.exclude.contains(name) {
            Some(format!("'{name}' excluded"))
        } else if self.only.as_ref().is_some_and(|only| !only.contains(name)) {
            Some(format!("'{name}' not in --only"))
        } else {
            None
        }
    }

    fn now() -> Instant {
        Instant::now()
    }

    fn record_start(&mut self, outcome: StartOutcome) -> Effect {
        match outcome {
            StartOutcome::Started { pid, spec } => {
                let service = spec.service.clone();
                let lane = format!("svc/{service}");
                boot_trace::mark(&lane, &format!("start pid {pid}"), "lane:init");
                self.launches.push(LaunchRecord {
                    pid,
                    spec: *spec,
                    helper: false,
                });
                Effect::Launch { service, pid }
            }
            StartOutcome::AlreadyRunning => Effect::Applied("already running".to_string()),
        }
    }

    /// The role aimd plays for `name`, if any.
    fn play_role(&mut self, name: &str) -> Option<Effect> {
        match name {
            "ueventd" => Some(Effect::NoOp(
                "ueventd role: guest-init creates no device nodes and set ro.cold_boot_done=true before boot".to_string(),
            )),
            "apexd-bootstrap" => Some(Effect::NoOp(
                "apexd role: bootstrap APEXes are pre-flattened into the derived image".to_string(),
            )),
            "apexd-snapshotde" => {
                // apexd's OnAllPackagesReady (apex.all.ready was set when
                // the packages were activated).
                let _ = self.set_property("apexd.status", "ready");
                Some(Effect::Applied(
                    "apexd role: no DE snapshot to take; apexd.status=ready"
                        .to_string(),
                ))
            }
            _ => None,
        }
    }

    /// Checks shared by every way a service gets started.
    fn pre_start(&mut self, name: &str) -> Option<Effect> {
        if let Some(effect) = self.play_role(name) {
            return Some(effect);
        }
        if !self.supervisor.contains(name) {
            return Some(Effect::NoOp(format!(
                "service '{name}' is not declared (hardware or feature not declared on this device)"
            )));
        }
        if let Some(reason) = self.filtered(name) {
            return Some(Effect::Skipped(reason));
        }
        None
    }

    /// `start` / `ctl.start`.
    pub fn start_service(&mut self, name: &str) -> Result<Effect, String> {
        if let Some(effect) = self.pre_start(name) {
            return Ok(effect);
        }
        let props = self.props.clone();
        let props = props.borrow();
        let outcome = self.supervisor.start(
            name,
            self.launcher.as_mut(),
            &self.planner,
            &*props,
            Self::now(),
        );
        drop(props);
        let outcome = outcome?;
        Ok(self.record_start(outcome))
    }

    pub fn stop_service(&mut self, name: &str) -> Result<Effect, String> {
        if ROLE_SERVICES.contains(&name) || !self.supervisor.contains(name) {
            return Ok(Effect::NoOp(format!(
                "stop '{name}': no process (role or undeclared)"
            )));
        }
        self.supervisor
            .stop(name, self.launcher.as_mut(), &self.planner)?;
        Ok(Effect::Applied(format!("stop '{name}'")))
    }

    pub fn restart_service(&mut self, name: &str, only_if_running: bool) -> Result<Effect, String> {
        // Role services have no process, so they never count as running.
        let running = self
            .supervisor
            .record(name)
            .is_some_and(|record| record.is_running());
        if only_if_running && !running {
            return Ok(Effect::NoOp(format!(
                "restart --only-if-running '{name}': not running"
            )));
        }
        if let Some(effect) = self.pre_start(name) {
            return Ok(effect);
        }
        let props = self.props.clone();
        let props = props.borrow();
        let outcome = self.supervisor.restart(
            name,
            self.launcher.as_mut(),
            &self.planner,
            &*props,
            Self::now(),
        );
        drop(props);
        match outcome? {
            Some(outcome) => Ok(self.record_start(outcome)),
            None => Ok(Effect::Applied(format!(
                "restart '{name}' (restarts on exit)"
            ))),
        }
    }

    fn enable_service(&mut self, name: &str) -> Result<Effect, String> {
        if let Some(effect) = self.pre_start(name) {
            return Ok(effect);
        }
        let props = self.props.clone();
        let props = props.borrow();
        let outcome = self.supervisor.enable(
            name,
            self.launcher.as_mut(),
            &self.planner,
            &*props,
            Self::now(),
        );
        drop(props);
        match outcome? {
            Some(outcome) => Ok(self.record_start(outcome)),
            None => Ok(Effect::Applied(format!("enable '{name}'"))),
        }
    }

    fn class_start(&mut self, class: &str) -> Result<(), String> {
        if self
            .props
            .borrow()
            .property_or(&format!("persist.init.dont_start_class.{class}"), "")
            == "true"
        {
            self.effect(Effect::NoOp(format!(
                "persist.init.dont_start_class.{class} is set"
            )));
            return Ok(());
        }
        for name in self.supervisor.class_members(class) {
            let disabled = self
                .supervisor
                .record(&name)
                .is_some_and(|r| r.flags & crate::supervisor::flags::DISABLED != 0);
            if !disabled && let Some(effect) = self.pre_start(&name) {
                self.effect(effect);
                continue;
            }
            let props = self.props.clone();
            let props = props.borrow();
            let outcome = self.supervisor.start_if_not_disabled(
                &name,
                self.launcher.as_mut(),
                &self.planner,
                &*props,
                Self::now(),
            );
            drop(props);
            match outcome {
                Ok(Some(outcome)) => {
                    let effect = self.record_start(outcome);
                    self.effect(effect);
                }
                Ok(None) => {}
                Err(error) => {
                    self.effect(Effect::NoOp(format!("could not start '{name}': {error}")))
                }
            }
        }
        Ok(())
    }

    fn for_class(&mut self, class: &str, what: &str, only_enabled: bool) -> Result<(), String> {
        for name in self.supervisor.class_members(class) {
            if only_enabled
                && self
                    .supervisor
                    .record(&name)
                    .is_some_and(|r| r.flags & crate::supervisor::flags::DISABLED != 0)
            {
                continue;
            }
            let result = match what {
                "stop" => self
                    .supervisor
                    .stop(&name, self.launcher.as_mut(), &self.planner)
                    .map(|()| None),
                "reset" => self
                    .supervisor
                    .reset(&name, self.launcher.as_mut(), &self.planner)
                    .map(|()| None),
                _ => {
                    if self.filtered(&name).is_some() || ROLE_SERVICES.contains(&name.as_str()) {
                        continue;
                    }
                    let props = self.props.clone();
                    let props = props.borrow();
                    let outcome = self.supervisor.restart(
                        &name,
                        self.launcher.as_mut(),
                        &self.planner,
                        &*props,
                        Self::now(),
                    );
                    drop(props);
                    outcome
                }
            };
            match result {
                Ok(Some(outcome)) => {
                    let effect = self.record_start(outcome);
                    self.effect(effect);
                }
                Ok(None) => {}
                Err(error) => self.effect(Effect::NoOp(format!("{what} '{name}': {error}"))),
            }
        }
        self.effect(Effect::Applied(format!("class_{what} {class}")));
        Ok(())
    }

    /// `exec`: `reboot_on_failure` is the shutdown target a failed exit
    /// asks for.
    fn exec(
        &mut self,
        spec: &ExecSpec,
        blocking: bool,
        reboot_on_failure: Option<String>,
    ) -> Result<CommandFlow, String> {
        let name =
            self.supervisor
                .add_exec_service(spec, &self.planner.ids, reboot_on_failure.clone())?;
        let program = spec.args[0].rsplit('/').next().unwrap_or("").to_string();
        if let Some(reason) = self.filtered(&program) {
            self.supervisor.discard_temporary(&name);
            self.effect(Effect::Skipped(format!("{name}: {reason}")));
            // One the boot cannot go on without did not succeed: the
            // boot shuts down as its failure asks, rather than going on
            // without what it makes (installkey's system DE key).
            if let Some(target) = reboot_on_failure {
                self.log.push(format!(
                    "{name} did not run ({reason}), and the boot needs it: shutting down"
                ));
                self.shutdown.get_or_insert(target);
            }
            return Ok(CommandFlow::Done);
        }
        let props = self.props.clone();
        let props = props.borrow();
        let outcome = if blocking {
            self.supervisor.exec_start(
                &name,
                self.launcher.as_mut(),
                &self.planner,
                &*props,
                Self::now(),
            )
        } else {
            self.supervisor.start(
                &name,
                self.launcher.as_mut(),
                &self.planner,
                &*props,
                Self::now(),
            )
        };
        drop(props);
        let outcome = match outcome {
            Ok(outcome) => outcome,
            Err(error) => {
                self.supervisor.discard_temporary(&name);
                return Err(error);
            }
        };
        if blocking && let StartOutcome::Started { pid, .. } = &outcome {
            self.exec_pid = Some(*pid);
            self.exec_service = Some(name);
        }
        let effect = self.record_start(outcome);
        self.effect(effect);
        Ok(if blocking {
            CommandFlow::ExecServiceRunning
        } else {
            CommandFlow::Done
        })
    }

    fn exec_start(&mut self, name: &str) -> Result<CommandFlow, String> {
        if let Some(effect) = self.pre_start(name) {
            self.effect(effect);
            return Ok(CommandFlow::Done);
        }
        let props = self.props.clone();
        let props = props.borrow();
        let outcome = self.supervisor.exec_start(
            name,
            self.launcher.as_mut(),
            &self.planner,
            &*props,
            Self::now(),
        );
        drop(props);
        let outcome = outcome?;
        if let StartOutcome::Started { pid, .. } = &outcome {
            self.exec_pid = Some(*pid);
        }
        let effect = self.record_start(outcome);
        self.effect(effect);
        Ok(CommandFlow::ExecServiceRunning)
    }

    fn launch_linker_config(&mut self) -> Result<(u32, Instant), String> {
        let def = template_service(
            "linkerconfig",
            vec![
                "/apex/com.android.runtime/bin/linkerconfig".to_string(),
                "--target".to_string(),
                "/linkerconfig".to_string(),
            ],
        );
        let mut record_def = crate::supervisor::ServiceRecord::for_helper(def);
        record_def.starts = self.launches.iter().filter(|l| l.helper).count() as u64;
        let spec = {
            let props = self.props.borrow();
            self.planner.plan(&record_def, &*props)?
        };
        let pid = self.launcher.launch(&spec)?;
        self.launches.push(LaunchRecord {
            pid,
            spec,
            helper: true,
        });
        Ok((pid, Instant::now() + self.helper_timeout))
    }

    fn wait_linker_config(&mut self, (pid, deadline): (u32, Instant)) -> Result<(), String> {
        if !self.fs.apply {
            self.effect(Effect::Launch {
                service: "linkerconfig".to_string(),
                pid,
            });
            return Ok(());
        }
        loop {
            let mut helper = None;
            for (exited, exit) in self.launcher.reap() {
                if exited == pid {
                    helper = Some(exit);
                } else {
                    self.deferred_exits.push((exited, exit));
                }
            }
            if let Some(exit) = helper {
                self.effect(Effect::Launch {
                    service: "linkerconfig".to_string(),
                    pid,
                });
                return if exit.is_success() {
                    crate::service_namespace::linker_config_completed(
                        &self.planner.layout.runtime,
                    )?;
                    Ok(())
                } else {
                    Err(format!("linkerconfig {exit}"))
                };
            }
            let stopping =
                crate::boot::stop_requested() || self.stop_at.is_some_and(|d| Instant::now() >= d);
            if stopping || Instant::now() > deadline {
                self.launcher.kill_group(pid, libc::SIGKILL);
                return Err(if stopping {
                    "linkerconfig stopped: the boot is ending".to_string()
                } else {
                    "linkerconfig did not finish in time".to_string()
                });
            }
            // Wait only for the helper. The next reap still collects every
            // child. Bound the wait so shutdown can interrupt a stuck helper.
            let until = deadline.min(Instant::now() + Duration::from_millis(32));
            let until = self.stop_at.map_or(until, |stop| stop.min(until));
            if let Err(error) = aim_storage::process_namespace::wait_for_exit(pid, until)
                && error.raw_os_error() != Some(libc::ESRCH)
                && error.kind() != std::io::ErrorKind::Interrupted
            {
                // Keep polling if Darwin cannot install the process filter.
                std::thread::sleep(Duration::from_millis(1));
            }
        }
    }

    fn set_rlimit(&mut self, limit: &Rlimit) -> Effect {
        self.planner
            .rlimits
            .retain(|l| l.resource != limit.resource);
        self.planner.rlimits.push(*limit);
        match LINUX_ONLY_RLIMITS
            .iter()
            .find(|(r, _)| *r == limit.resource)
        {
            Some((_, name)) => Effect::NoOp(format!(
                "setrlimit: Darwin has no {name}; recorded in identity files for getrlimit only"
            )),
            None => Effect::Recorded(format!(
                "setrlimit {} {} {}: recorded in identity files (services inherit init's limits)",
                limit.resource, limit.soft, limit.hard
            )),
        }
    }

    fn load_exports(&mut self, path: &str) -> Result<Effect, String> {
        let resolved = self.fs.map.resolve(path, true)?;
        let text = match std::fs::read_to_string(&resolved.host) {
            Ok(text) => text,
            Err(error) if !self.fs.apply => {
                return Ok(Effect::NoOp(format!(
                    "load_exports {path}: not readable in a dry run ({error})"
                )));
            }
            Err(error) => return Err(format!("Could not read {path}: {error}")),
        };
        let mut count = 0;
        for line in text.lines() {
            let fields: Vec<&str> = line.split_whitespace().collect();
            if let ["export", name, value] = fields[..] {
                self.planner.set_env(name, value);
                count += 1;
            }
        }
        if self.fs.apply {
            self.planner.write_env()?;
        }
        Ok(Effect::Recorded(format!("{count} exports from {path}")))
    }

    fn persistent_file(&self) -> Option<PathBuf> {
        self.fs
            .map
            .resolve(PERSISTENT_PROPERTY_FILE, true)
            .ok()
            .map(|r| r.host)
    }

    /// `load_persist_props`.
    fn load_persist_props(&mut self) -> Result<Effect, String> {
        let mut loaded = 0;
        if let Some(path) = self.persistent_file()
            && let Ok(bytes) = std::fs::read(&path)
        {
            for (name, value) in decode_persistent_properties(&bytes)? {
                if !name.starts_with("persist.") {
                    continue;
                }
                let outcome = self.props.borrow_mut().set_no_socket(&name, &value);
                for effect in outcome.effects {
                    if let SetEffect::Changed { name, value } = effect {
                        self.outbox
                            .push_back(Outgoing::PropertyChanged(name, value));
                    }
                }
                loaded += 1;
            }
        }
        self.props.borrow_mut().persistent_properties_loaded = true;
        self.set_property(PERSISTENT_PROPERTIES_READY_PROP, "true")?;
        Ok(Effect::Applied(format!(
            "loaded {loaded} persistent properties from {PERSISTENT_PROPERTY_FILE}"
        )))
    }

    /// Writes every `persist.*` property (`WritePersistentProperty`).
    pub fn write_persistent_properties(&self) -> Result<(), String> {
        let Some(path) = self.persistent_file() else {
            return Ok(());
        };
        let props: Vec<(String, String)> = self
            .props
            .borrow()
            .areas()
            .foreach()
            .into_iter()
            .filter(|(name, _)| name.starts_with("persist."))
            .collect();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        let temp = path.with_extension("tmp");
        std::fs::write(&temp, encode_persistent_properties(&props)).map_err(|e| e.to_string())?;
        if let Some(parent) = path.parent() {
            aim_storage::fscrypt::inherit(parent, &temp).map_err(|e| e.to_string())?;
        }
        std::fs::rename(&temp, &path).map_err(|e| e.to_string())
    }

    fn mount_all(&mut self, args: &[String]) -> Result<Effect, String> {
        let mode = if args.iter().any(|a| a == "--early") {
            "early"
        } else if args.iter().any(|a| a == "--late") {
            "late"
        } else {
            "default"
        };
        let waited = match &self.data {
            Some(data) => data.borrow_mut().mount().inspect_err(|error| {
                self.fatal
                    .get_or_insert_with(|| format!("mount_all: {error}"));
            })?,
            None => Duration::ZERO,
        };
        let _ = self.set_property(
            &format!("ro.boottime.init.mount_all.{mode}"),
            &waited.as_millis().to_string(),
        );
        if mode == "early" {
            return Ok(Effect::Applied(format!(
                "mount_all --early: /data, /metadata and /cache mounted after {:.3} s; the other partitions are pre-extracted into the derived image",
                waited.as_secs_f64()
            )));
        }
        // queue_fs_event of what fs_mgr_mount_all reports for /data.
        let fstab = match args.iter().find(|a| !a.starts_with("--")) {
            Some(fstab) => {
                let host = self.fs.map.resolve(fstab, true)?.host;
                std::fs::read_to_string(&host).map_err(|e| format!("{fstab}: {e}"))?
            }
            None => String::new(),
        };
        let Some(options) = crate::fscrypt::data_file_encryption(&fstab) else {
            let _ = self.set_property("ro.crypto.state", "unencrypted");
            self.outbox
                .push_back(Outgoing::Trigger("nonencrypted".to_string()));
            return Ok(Effect::NoOp(format!(
                "mount_all ({mode}): partitions are pre-extracted and /data has no fileencryption=; ro.crypto.state=unencrypted, trigger nonencrypted"
            )));
        };
        if let Some(data) = self.data.clone() {
            if data.borrow().predates_fbe()? {
                let reason = "a data directory made without file-based encryption cannot get it (ADR 0016): recreate it";
                self.fatal
                    .get_or_insert_with(|| format!("mount_all: {reason}"));
                return Err(reason.to_string());
            }
            let claimed = data.borrow().claim_ce_protection();
            if let Err(reason) = claimed {
                self.fatal
                    .get_or_insert_with(|| format!("mount_all: {reason}"));
                return Err(reason);
            }
            data.borrow()
                .fscrypt()?
                .encrypt()
                .map_err(|e| format!("fscrypt: {e}"))?;
            let repaired = data.borrow().repair_policies();
            match repaired {
                Ok(None) => {}
                Ok(Some((repaired, took))) => self.log.push(format!(
                    "mount_all: gave {repaired} inodes below encrypted /data directories, which an earlier build wrote without a policy, their directory's ({:.3} s)",
                    took.as_secs_f64()
                )),
                Err(reason) => {
                    self.fatal
                        .get_or_insert_with(|| format!("mount_all: {reason}"));
                    return Err(reason);
                }
            }
        }
        // FS_MGR_MNTALL_DEV_FILE_ENCRYPTED.
        self.set_property("ro.crypto.state", "encrypted")?;
        self.set_property("ro.crypto.type", "file")?;
        self.outbox
            .push_back(Outgoing::Trigger("nonencrypted".to_string()));
        Ok(Effect::Applied(format!(
            "mount_all ({mode}): /data file-encrypted ({options}); ro.crypto.state=encrypted, ro.crypto.type=file, trigger nonencrypted"
        )))
    }

    /// Places the data template's files (`DataMount::place_template`), then
    /// marks user 0's DE storage ready if `init_user0` succeeded; a failure
    /// ends the boot.
    fn place_template(&mut self, init_user0_succeeded: bool) {
        let placed = match &self.data {
            Some(data) => data.borrow().place_template(),
            None => Ok(0),
        };
        let ready = placed.and_then(|moved| {
            if moved > 0 {
                self.log.push(format!(
                    "data template: placed {moved} files and directories"
                ));
            }
            if init_user0_succeeded {
                self.set_property(USER0_DE_READY, "true")?;
            }
            Ok(())
        });
        if let Err(error) = ready {
            self.log.push(format!("FATAL: {error}"));
            self.fatal.get_or_insert(error);
        }
    }

    /// `IsFbeEnabled`.
    fn file_encrypted(&self) -> bool {
        self.props.borrow().property("ro.crypto.type").as_deref() == Some("file")
    }

    fn start_vold(&mut self, op: VoldBoot) -> Result<CommandFlow, String> {
        let (server, events) = self.vold.clone().ok_or("missing Binder host")?;
        if self.vold_pending.is_some() {
            return Err("overlapping IVold commands".into());
        }
        if let Err(error) = std::thread::Builder::new()
            .name("init-vold".into())
            .spawn(move || {
                let start = Instant::now();
                let result = op.run(&server);
                boot_trace::span(&format!("IVold.{op:?}"), "transaction", "", start);
                let _ = events.send(crate::propsvc::PropertyEvent::VoldFinished(op, result));
            })
        {
            let message = format!("IVold worker: {error}");
            self.fatal.get_or_insert(message.clone());
            return Err(message);
        }
        self.vold_pending = Some(op);
        Ok(CommandFlow::ExecServiceRunning)
    }

    pub(crate) fn vold_finished(&mut self, op: VoldBoot, result: Result<(), String>) {
        self.vold_pending = None;
        if let Err(error) = &result {
            self.log.push(format!("IVold {op:?}: {error}"));
            if self.file_encrypted() && matches!(op, VoldBoot::Enable | VoldBoot::User0) {
                let arg = if op == VoldBoot::Enable {
                    "enablefilecrypto"
                } else {
                    "init_user0"
                };
                self.shutdown
                    .get_or_insert_with(|| format!("{RECOVERY_WIPE}{arg}_failed"));
            }
        }
        if op == VoldBoot::User0 && self.shutdown.is_none() {
            self.place_template(result.is_ok());
        }
    }

    /// `ExecVdcRebootOnFailure`: `vdc --wait cryptfs <arg>`, whose failure
    /// on a device with FBE reboots into recovery to prompt for a data
    /// wipe, which ends this boot.
    fn exec_vdc_reboot_on_failure(&mut self, arg: &str) -> Result<CommandFlow, String> {
        if self.vold.is_some() && self.filtered("vdc").is_none() {
            return self.start_vold(match arg {
                "enablefilecrypto" => VoldBoot::Enable,
                "init_user0" => VoldBoot::User0,
                _ => return Err(format!("unknown cryptfs operation {arg}")),
            });
        }
        let spec = ExecSpec {
            seclabel: None,
            user: None,
            group: None,
            supplementary_groups: Vec::new(),
            args: ["/system/bin/vdc", "--wait", "cryptfs", arg]
                .map(String::from)
                .to_vec(),
        };
        let reboot = self
            .file_encrypted()
            .then(|| format!("{RECOVERY_WIPE}{arg}_failed"));
        self.exec(&spec, true, reboot)
    }

    /// `FscryptSetDirectoryPolicy` for `mkdir`: a failure reboots into
    /// recovery to prompt for a data wipe, which ends this boot.
    fn set_directory_policy(
        &mut self,
        path: &str,
        action: Action,
        reference: &str,
    ) -> Result<(), String> {
        let host = |guest: &str| self.fs.map.resolve(guest, true).map(|r| r.host);
        let (dir, reference, mode) = (
            host(path)?,
            host(&format!("/data{reference}"))?,
            host(&format!("/data{}", crate::fscrypt::KEY_MODE))?,
        );
        let props = self.props.borrow();
        let first_api_level = ["ro.product.first_api_level", "ro.build.version.sdk"]
            .iter()
            .find_map(|name| {
                props
                    .property(name)?
                    .parse()
                    .ok()
                    .filter(|level| *level != 0)
            })
            .unwrap_or(0);
        drop(props);
        let owner = match &self.data {
            Some(data) => data.borrow().fscrypt()?,
            None => return Err("no data filesystem to set a policy in".to_string()),
        };
        crate::fscrypt::set_directory_policy(
            &owner,
            first_api_level,
            &reference,
            &mode,
            action,
            &dir,
        )
        .map_err(|error| {
            self.shutdown
                .get_or_insert_with(|| format!("{RECOVERY_WIPE}set_policy_failed:{path}"));
            format!("{error}: init reboots into recovery to wipe /data")
        })
    }

    fn perform_apex_config(&mut self, bootstrap: bool) -> Result<(), String> {
        // The pinned linkerconfig reads the mounted APEXes and writes to
        // /linkerconfig independently of /data/misc/apexdata. Join it before
        // any delayed service can use the new configuration.
        let helper = self.launch_linker_config();
        if !bootstrap {
            // CreateApexDataDirs.
            let names = self
                .fs
                .map
                .resolve("/apex", true)
                .ok()
                .and_then(|r| std::fs::read_dir(r.host).ok())
                .map(|read| {
                    let mut names: Vec<String> = read
                        .flatten()
                        .filter(|e| e.path().join("apex_manifest.pb").exists())
                        .map(|e| e.file_name().to_string_lossy().into_owned())
                        .filter(|n| !n.contains('@'))
                        .collect();
                    names.sort();
                    names
                })
                .unwrap_or_default();
            let system_gid = self.planner.ids.decode_gid("system").unwrap_or(1000);
            let mut made = 0;
            for name in &names {
                if self
                    .fs
                    .mkdir(
                        &format!("/data/misc/apexdata/{name}"),
                        Some(0o771),
                        Some(0),
                        Some(system_gid),
                    )
                    .is_ok()
                {
                    made += 1;
                }
            }
            self.effect(Effect::Applied(format!(
                "created /data/misc/apexdata for {made} of {} APEXes",
                names.len()
            )));
        }
        self.wait_linker_config(helper?)?;
        if !bootstrap {
            let mut failures = Vec::new();
            for name in self.supervisor.take_delayed() {
                match self.start_service(&name) {
                    Ok(effect) => self.effect(effect),
                    Err(error) => {
                        let message = format!("delayed service '{name}': {error}");
                        self.log.push(message.clone());
                        failures.push(message);
                    }
                }
            }
            if !failures.is_empty() {
                return Err(failures.join("; "));
            }
        }
        Ok(())
    }

    /// Runs `onrestart` commands (`Action::ExecuteAllCommands` on the
    /// service's `onrestart_` action).
    fn run_onrestart(&mut self, service: &str, commands: &[CommandSpec]) {
        for spec in commands {
            let mut expanded = vec![spec.args[0].clone()];
            let mut failed = None;
            for arg in &spec.args[1..] {
                let props = self.props.borrow();
                match expand_props(arg, &*props, self.planner.vendor_api_level) {
                    Ok(v) => expanded.push(v),
                    Err(e) => failed = Some(e),
                }
            }
            let result = match failed {
                Some(error) => Err(error),
                None => Command::from_args(spec.builtin, &expanded)
                    .and_then(|command| self.run_command(&command).map(|_| ())),
            };
            let effects = self.take_effects();
            self.log.push(format!(
                "onrestart '{service}': {} -> {}",
                spec.command_string(),
                match &result {
                    Ok(()) => effects
                        .iter()
                        .map(|e| format!("[{}] {}", e.kind(), e.text()))
                        .collect::<Vec<_>>()
                        .join("; "),
                    Err(error) => format!("error: {error}"),
                }
            ));
        }
    }

    /// Applies the supervisor's queued events.
    pub fn drain_supervisor(&mut self) {
        loop {
            let events = self.supervisor.take_events();
            if events.is_empty() {
                return;
            }
            for event in events {
                match event {
                    SupervisorEvent::SetProperty { name, value } => {
                        let _ = self.set_property(&name, &value);
                    }
                    SupervisorEvent::OnRestart {
                        service, commands, ..
                    } => {
                        let saved = std::mem::take(&mut self.current);
                        self.run_onrestart(&service, &commands);
                        self.current = saved;
                    }
                    SupervisorEvent::ExecFinished { service, success } => {
                        self.log.push(format!("exec service '{service}' finished"));
                        self.exec_pid = None;
                        self.exec_service = None;
                        if self.template_after.as_ref() == Some(&service) {
                            self.template_after = None;
                            if self.shutdown.is_none() {
                                self.place_template(success);
                            }
                        }
                        self.outbox.push_back(Outgoing::ExecFinished);
                    }
                    SupervisorEvent::Fatal(reason) => {
                        self.log.push(format!(
                            "FATAL: {reason} (init would reboot into the bootloader)"
                        ));
                        self.fatal.get_or_insert(reason);
                    }
                    SupervisorEvent::Shutdown(target) => {
                        self.shutdown.get_or_insert(target);
                    }
                    SupervisorEvent::Log(line) => self.log.push(line),
                }
            }
        }
    }

    /// The trace lane of a guest process: its service's, else its pid's.
    pub fn lane(&self, pid: u32) -> String {
        match self.launches.iter().rev().find(|l| l.pid == pid) {
            Some(launch) => format!("svc/{}", launch.spec.service),
            None => format!("pid/{pid}"),
        }
    }

    /// A process exited (`ReapOneProcess`).
    pub fn handle_exit(&mut self, pid: u32, exit: Exit) {
        boot_trace::mark(&self.lane(pid), &format!("exit {exit}"), "");
        let props = self.props.clone();
        let props = props.borrow();
        let known = self.supervisor.reap(
            pid,
            exit,
            self.launcher.as_mut(),
            &self.planner,
            &*props,
            Self::now(),
        );
        drop(props);
        if !known {
            self.log.push(format!("untracked process {pid} {exit}"));
        }
        self.drain_supervisor();
    }

    /// Reaps exited processes and starts services whose restart time came.
    /// Returns when something is due next.
    pub fn poll_processes(&mut self) -> Option<Instant> {
        let mut exits = std::mem::take(&mut self.deferred_exits);
        // Consume the wake before scanning so an exit during the scan
        // remains pending. Keep the idle loop's periodic safety poll.
        if self
            .child_exits
            .as_ref()
            .is_none_or(|pending| pending.swap(false, Ordering::Relaxed))
            || Instant::now() >= self.next_reap
        {
            self.next_reap = Instant::now() + Duration::from_millis(100);
            exits.extend(self.launcher.reap());
        }
        for (pid, exit) in exits {
            self.handle_exit(pid, exit);
        }
        let (due, next) = self
            .supervisor
            .process_actions(self.launcher.as_mut(), Self::now());
        for name in due {
            let result = self.start_service(&name);
            self.log.push(format!(
                "restarting '{name}': {}",
                match &result {
                    Ok(effect) => effect.text(),
                    Err(error) => error.clone(),
                }
            ));
            self.drain_supervisor();
        }
        next
    }

    /// Waits until every process owned by init has exited and records each
    /// exit before boot-scoped host services release their resources.
    pub fn reap_all_processes(&mut self) -> Result<(), String> {
        for (pid, exit) in self.launcher.reap_all()? {
            self.handle_exit(pid, exit);
        }
        Ok(())
    }

    /// `HandleControlMessage`.
    pub fn handle_control(&mut self, message: &ControlMessage) -> Result<Effect, String> {
        let name = message.target.as_str();
        let service = |this: &Self, action: &str| -> Result<String, String> {
            if action.starts_with("interface_") {
                this.supervisor
                    .service_for_interface(name)
                    .map(str::to_string)
                    .ok_or_else(|| format!("Could not find service hosting interface {name}"))
            } else {
                Ok(name.to_string())
            }
        };
        let result = match message.action.as_str() {
            "start" | "interface_start" => {
                let target = service(self, &message.action)?;
                self.start_service(&target)
            }
            "stop" | "interface_stop" => {
                let target = service(self, &message.action)?;
                self.stop_service(&target)
            }
            "restart" | "interface_restart" => {
                let target = service(self, &message.action)?;
                self.restart_service(&target, false)
            }
            "oneshot_on" | "oneshot_off" => self
                .supervisor
                .set_oneshot(name, message.action == "oneshot_on")
                .map(|()| Effect::Applied(format!("{} {name}", message.action))),
            "sigstop_on" | "sigstop_off" => Ok(Effect::NoOp(
                "sigstop: no ptrace on the syscall layer yet".to_string(),
            )),
            "apex_load" | "apex_unload" => Ok(Effect::NoOp(
                "APEXes are pre-flattened; nothing to load".to_string(),
            )),
            other => Err(format!("Unknown control msg '{other}'")),
        };
        self.drain_supervisor();
        result
    }

    /// One builtin, with effects recorded in `current`.
    pub fn run_command(&mut self, command: &Command) -> Result<CommandFlow, String> {
        let effect = match command {
            Command::Start { service } => self.start_service(service)?,
            Command::Stop { service } => self.stop_service(service)?,
            Command::Restart {
                service,
                only_if_running,
            } => self.restart_service(service, *only_if_running)?,
            Command::Enable { service } => self.enable_service(service)?,
            Command::ClassStart { class } => {
                self.class_start(class)?;
                return Ok(CommandFlow::Done);
            }
            Command::ClassStop { class } => {
                self.for_class(class, "stop", false)?;
                return Ok(CommandFlow::Done);
            }
            Command::ClassReset { class } => {
                self.for_class(class, "reset", false)?;
                return Ok(CommandFlow::Done);
            }
            Command::ClassRestart {
                class,
                only_enabled,
            } => {
                self.for_class(class, "restart", *only_enabled)?;
                return Ok(CommandFlow::Done);
            }
            Command::Exec(spec) => return self.exec(spec, true, None),
            Command::ExecBackground(spec) => return self.exec(spec, false, None),
            Command::ExecStart { service } => return self.exec_start(service),
            Command::InterfaceStart { interface }
            | Command::InterfaceStop { interface }
            | Command::InterfaceRestart { interface } => {
                let action = match command {
                    Command::InterfaceStart { .. } => "interface_start",
                    Command::InterfaceStop { .. } => "interface_stop",
                    _ => "interface_restart",
                };
                self.handle_control(&ControlMessage {
                    action: action.to_string(),
                    target: interface.clone(),
                    from_pid: 1,
                })?
            }
            Command::Mkdir {
                path,
                mode,
                owner,
                group,
                options,
            } => {
                let mode = mode.as_deref().map(parse_mode).transpose()?;
                let ids = &self.planner.ids;
                let uid = owner.as_deref().map(|n| ids.decode_uid(n)).transpose()?;
                let gid = group.as_deref().map(|n| ids.decode_gid(n)).transpose()?;
                let (action, reference) = crate::fscrypt::mkdir_options(options)?;
                let mut effect = self.fs.mkdir(path, mode, uid, gid)?;
                if self.file_encrypted() && action != Action::None {
                    if self.fs.apply {
                        self.set_directory_policy(path, action, reference)?;
                    }
                    if let Effect::Applied(text) = &mut effect {
                        text.push_str(&format!(" ({action:?}: the policy of /data{reference})"));
                    }
                }
                effect
            }
            Command::Chmod { mode, path } => self.fs.chmod(parse_mode(mode)?, path)?,
            Command::Chown { owner, group, path } => {
                let ids = &self.planner.ids;
                let uid = ids.decode_uid(owner)?;
                let gid = group.as_deref().map(|n| ids.decode_gid(n)).transpose()?;
                self.fs.chown(uid, gid, path)?
            }
            Command::Write { path, content } => self.fs.write(path, content)?,
            Command::Copy { source, target } => self.fs.copy(source, target)?,
            Command::CopyPerLine { source, target } => self.fs.copy_per_line(source, target)?,
            Command::Symlink { target, link } => self.fs.symlink(target, link)?,
            Command::Rm { path } => self.fs.remove(path, false)?,
            Command::Rmdir { path } => self.fs.remove(path, true)?,
            Command::Mount {
                fs_type,
                device,
                target,
                options,
            } => self.fs.mount(fs_type, device, target, options)?,
            Command::Wait { path, .. } => self.fs.wait(path)?,
            Command::Hostname { name } => {
                self.fs.kernel_value("/proc/sys/kernel/hostname", name)?
            }
            Command::Domainname { name } => {
                self.fs.kernel_value("/proc/sys/kernel/domainname", name)?
            }
            Command::Export { name, value } => {
                self.planner.set_env(name, value);
                if self.fs.apply {
                    self.planner.write_env()?;
                }
                Effect::Recorded(format!("export {name}={value} (service environment)"))
            }
            Command::LoadExports { path } => self.load_exports(path)?,
            Command::Setrlimit(limit) => self.set_rlimit(limit),
            Command::LoadPersistProps => self.load_persist_props()?,
            Command::LoadSystemProps => Effect::NoOp(
                "load_system_props: .prop files were loaded by property_init before the boot"
                    .to_string(),
            ),
            Command::MountAll { args } => self.mount_all(args)?,
            Command::UmountAll { .. } | Command::Umount { .. } => {
                Effect::NoOp("nothing is mounted: partitions are host directories".to_string())
            }
            Command::SwaponAll { .. } | Command::Swapoff { .. } => {
                Effect::NoOp("no swap: macOS manages memory compression and swap".to_string())
            }
            Command::Restorecon { .. } | Command::RestoreconRecursive { .. } => Effect::NoOp(
                "SELinux is permissive and files carry no labels (ADR 0012)".to_string(),
            ),
            Command::Insmod { path, .. } => Effect::NoOp(format!(
                "insmod {path}: no kernel modules on the syscall layer"
            )),
            Command::PerformApexConfig { bootstrap } => {
                self.perform_apex_config(*bootstrap)?;
                return Ok(CommandFlow::Done);
            }
            Command::UpdateLinkerConfig => {
                let helper = self.launch_linker_config()?;
                self.wait_linker_config(helper)?;
                return Ok(CommandFlow::Done);
            }
            Command::Sysclktz { minutes_west } => Effect::NoOp(format!(
                "sysclktz {minutes_west}: the kernel timezone is the host's"
            )),
            Command::Loglevel { level } => {
                Effect::NoOp(format!("loglevel {level}: guest-init logs everything"))
            }
            Command::Bootchart { .. } => Effect::NoOp("bootchart is not supported".to_string()),
            Command::Readahead { path, .. } => {
                Effect::NoOp(format!("readahead {path}: page cache hint only"))
            }
            Command::VerityUpdateState => Effect::NoOp(
                "no dm-verity: the derived image is verified by its identity".to_string(),
            ),
            Command::MarkPostData => {
                Effect::NoOp("mark_post_data: /data is always available".to_string())
            }
            // do_init_user0: vold prepares /data/data, /data/user/0 and
            // user 0's DE storage, with their keys when FBE is on.
            // The data template's files follow, in the directories it
            // made.
            Command::AimVold(method) => {
                let (op, group) = match method.as_str() {
                    "markBootAttempt" => (VoldBoot::MarkBootAttempt, "checkpoint"),
                    "prepareCheckpoint" => (VoldBoot::PrepareCheckpoint, "checkpoint"),
                    "earlyBootEnded" => (VoldBoot::EarlyBootEnded, "keymaster"),
                    _ => return Err(format!("unsupported aim_vold method {method}")),
                };
                if self.vold.is_some() && self.filtered("vdc").is_none() {
                    return self.start_vold(op);
                }
                return self.exec(
                    &ExecSpec {
                        seclabel: None,
                        user: Some("system".into()),
                        group: Some("system".into()),
                        supplementary_groups: Vec::new(),
                        args: vec!["/system/bin/vdc".into(), group.into(), method.clone()],
                    },
                    true,
                    None,
                );
            }
            Command::InitUser0 => {
                let flow = self.exec_vdc_reboot_on_failure("init_user0")?;
                if flow == CommandFlow::ExecServiceRunning {
                    self.template_after = self.exec_service.clone();
                } else {
                    self.place_template(false);
                }
                return Ok(flow);
            }
            // do_installkey: the system DE key, which the `mkdir`s of
            // encrypted directories that follow name.
            Command::Installkey { dir } => {
                if !self.file_encrypted() {
                    return Ok(CommandFlow::Done);
                }
                let effect =
                    self.fs
                        .mkdir(&format!("{dir}/unencrypted"), Some(0o700), Some(0), Some(0))?;
                self.effect(effect);
                return self.exec_vdc_reboot_on_failure("enablefilecrypto");
            }
            Command::EnterDefaultMountNs => {
                let effect = self.fs.enter_default_mount_namespace()?;
                self.planner.map = self.fs.map.clone();
                effect
            }
            Command::Ifup { interface } => Effect::NoOp(format!(
                "ifup {interface}: networking is the replaced netd's (ADR 0012 appendix)"
            )),
            Command::Trigger { event } => Effect::Engine(format!("trigger {event} queued")),
            Command::Setprop { name, value } => Effect::Engine(format!("setprop {name}={value}")),
            Command::WaitForProp { name, value } => {
                Effect::Engine(format!("wait_for_prop {name} {value}"))
            }
            Command::Init(action) => match action {
                InitAction::WaitForColdbootDone
                | InitAction::QueuePropertyTriggers
                | InitAction::EnablePropertyTrigger => Effect::Engine(action.name().to_string()),
                // libprocessgroup's CgroupSetup, in descriptor name order:
                // the v1 hierarchies the syscall layer provides are mounted,
                // and the v2 hierarchy gets its system/app isolation
                // directories.
                InitAction::SetupCgroups => {
                    let mut done = Vec::new();
                    let mut v1 = self.fs.cgroup_v1.clone();
                    v1.sort_by_key(|h| h.controller);
                    for hierarchy in &v1 {
                        self.fs.mount_cgroup_v1(hierarchy)?;
                        done.push(format!(
                            "{} ({})",
                            hierarchy.path,
                            hierarchy.controller.name()
                        ));
                    }
                    if let Some((root, mode, uid, gid)) = self.fs.cgroup2.clone() {
                        setup_cgroup_hierarchy(&mut self.fs, &root, mode, uid, gid)?;
                        done.push(format!(
                            "{root}/apps and {root}/system (cgroup v2; no resource controller or freezer)"
                        ));
                    }
                    if done.is_empty() {
                        Effect::NoOp(
                            "SetupCgroups: cgroups are answered unsupported (ADR 0012 appendix)"
                                .to_string(),
                        )
                    } else {
                        Effect::Applied(format!("SetupCgroups: {}", done.join(", ")))
                    }
                }
                InitAction::SetKptrRestrict => {
                    Effect::NoOp("SetKptrRestrict: no kernel pointers are exposed".to_string())
                }
                InitAction::TestPerfEventSelinux => {
                    Effect::NoOp("TestPerfEventSelinux: no perf_event".to_string())
                }
                InitAction::ConnectEarlyStageSnapuserd => {
                    Effect::NoOp("no snapuserd: the image is pre-flattened".to_string())
                }
                InitAction::CheckTradeInModeStatus => {
                    Effect::NoOp("CheckTradeInModeStatus: not a trade-in device".to_string())
                }
                InitAction::SetMmapRndBits => {
                    Effect::NoOp("SetMmapRndBits: ASLR is the host's".to_string())
                }
                InitAction::KeychordInit => {
                    Effect::NoOp("KeychordInit: no keychords without evdev".to_string())
                }
            },
        };
        self.effect(effect);
        Ok(CommandFlow::Done)
    }
}

impl CommandExecutor for GuestExecutor {
    fn execute(&mut self, invocation: &Invocation<'_>) -> Result<CommandFlow, String> {
        self.sync_services(invocation.services);
        self.current.clear();
        let result = self.run_command(invocation.command);
        self.drain_supervisor();
        result
    }
}

/// The engine's view of the shared property service, and whether a set of
/// its asked for the persistent properties to be written.
pub struct PropsAdapter {
    pub props: Rc<RefCell<Properties>>,
    pub persist: bool,
}

impl PropertyLookup for PropsAdapter {
    fn property(&self, name: &str) -> Option<String> {
        self.props.borrow().property(name)
    }
}

impl InitProperties for PropsAdapter {
    fn init_set(&mut self, name: &str, value: &str) -> Result<Vec<SetEffect>, String> {
        let effects = InitProperties::init_set(&mut *self.props.borrow_mut(), name, value)?;
        self.persist |= effects
            .iter()
            .any(|effect| matches!(effect, SetEffect::Persist { .. }));
        Ok(effects)
    }
}

#[cfg(test)]
mod cgroup_tests {
    use super::*;
    use crate::paths::Layout;

    /// SetupCgroups mounts a v1 hierarchy over its mount point; init.rc's
    /// mkdir, copy, write and rmdir on it are the kernel's.
    #[test]
    fn v1_hierarchies_mount_with_their_groups_and_control_files() {
        use aim_storage::cgroup_v1::Controller;
        let directory =
            std::env::temp_dir().join(format!("aim-cgroup-v1-setup-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&directory);
        std::fs::create_dir_all(directory.join("image")).unwrap();
        let layout = Layout::new(
            directory.join("image"),
            directory.join("data"),
            Some(directory.join("run")),
        );
        layout.prepare().unwrap();
        let mut fs = FsOps::new(layout.path_map(), layout.fs_attrs_file(), true);
        let hierarchy = crate::fsops::CgroupV1 {
            controller: Controller::Cpuset,
            path: "/dev/cpuset".into(),
            mode: 0o755,
            uid: 1000,
            gid: 1000,
            host: layout.cgroup_v1_dir(Controller::Cpuset),
        };
        fs.mount_cgroup_v1(&hierarchy).unwrap();
        let root = layout.cgroup_v1_dir(Controller::Cpuset);
        // The mount point keeps Mkdir's owner; the new root is root's.
        let point = crate::guest_inode::read(&layout.runtime.join("dev/cpuset"))
            .unwrap()
            .unwrap();
        assert_eq!((point.uid, point.gid), (Some(1000), Some(1000)));
        let mounted = crate::guest_inode::read(&root).unwrap().unwrap();
        assert_eq!(
            (mounted.uid, mounted.gid, mounted.mode),
            (Some(0), Some(0), Some(0o755))
        );
        assert!(
            fs.map
                .to_file_text()
                .contains(&format!("cgroup:cpuset\t/dev/cpuset\t{}\n", root.display()))
        );
        fs.mkdir("/dev/cpuset/background", None, None, None)
            .unwrap();
        let group = root.join("background");
        assert_eq!(
            aim_storage::kernfs::read_to_string(group.join("cpus")).unwrap(),
            "\n"
        );
        let tasks = aim_storage::kernfs::attrs(&group.join("tasks")).unwrap();
        assert_eq!(tasks.mode, Some(0o644));
        fs.copy("/dev/cpuset/cpus", "/dev/cpuset/background/cpus")
            .unwrap();
        assert_eq!(
            aim_storage::kernfs::read_to_string(group.join("cpus")).unwrap(),
            aim_storage::kernfs::read_to_string(root.join("cpus")).unwrap()
        );
        // The root's cpus are the kernel's, and cgroupfs makes no files.
        assert!(fs.write("/dev/cpuset/cpus", "0").is_err());
        assert!(fs.write("/dev/cpuset/background/extra", "1").is_err());
        assert!(!group.join("extra").exists());
        assert!(fs.remove("/dev/cpuset/background/cpus", false).is_err());
        fs.remove("/dev/cpuset/background", true).unwrap();
        assert!(!group.exists());
        assert!(fs.remove("/dev/cpuset", true).is_err());
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn setup_cgroups_applies_configured_owner_to_mounted_root_before_children() {
        use std::os::unix::fs::MetadataExt;
        let directory =
            std::env::temp_dir().join(format!("aim-cgroup-setup-{}", std::process::id()));
        std::fs::create_dir_all(directory.join("image")).unwrap();
        let layout = Layout::new(
            directory.join("image"),
            directory.join("data"),
            Some(directory.join("run")),
        );
        layout.prepare().unwrap();
        let mut fs = FsOps::new(layout.path_map(), layout.fs_attrs_file(), true);
        fs.mount("cgroup2", "none", "/sys/fs/cgroup", &[]).unwrap();
        let root = layout.cgroup_dir();
        let before = std::fs::metadata(&root).unwrap();
        let mounted = crate::guest_inode::read(&root).unwrap().unwrap();
        assert_eq!(
            (mounted.uid, mounted.gid, mounted.mode),
            (Some(0), Some(0), Some(0o755))
        );
        setup_cgroup_hierarchy(&mut fs, "/sys/fs/cgroup", 0o775, 1000, 1000).unwrap();
        let after = std::fs::metadata(&root).unwrap();
        assert_eq!((before.dev(), before.ino()), (after.dev(), after.ino()));
        for suffix in ["", "apps", "system"] {
            let inode = crate::guest_inode::read(&root.join(suffix))
                .unwrap()
                .unwrap();
            assert_eq!(
                (inode.uid, inode.gid, inode.mode),
                (Some(1000), Some(1000), Some(0o775))
            );
        }
        let records = &fs.attrs()[1..];
        assert_eq!(
            records
                .iter()
                .filter(|record| record.mode == Some(0o775))
                .map(|record| record.guest.as_str())
                .collect::<Vec<_>>(),
            [
                "/sys/fs/cgroup",
                "/sys/fs/cgroup/cgroup.procs",
                "/sys/fs/cgroup/apps",
                "/sys/fs/cgroup/apps/cgroup.procs",
                "/sys/fs/cgroup/system",
                "/sys/fs/cgroup/system/cgroup.procs"
            ]
        );
        for suffix in ["", "apps", "system"] {
            assert!(!root.join(suffix).join("cgroup.procs").exists());
            assert!(aim_storage::kernfs::attrs(&root.join(suffix).join("cgroup.procs")).is_ok());
            assert!(!root.join(suffix).join("cgroup.freeze").exists());
        }
        setup_cgroup_hierarchy(&mut fs, "/sys/fs/cgroup", 0o750, 2100, 2200).unwrap();
        for suffix in ["", "apps", "system"] {
            for entry in [root.join(suffix), root.join(suffix).join("cgroup.procs")] {
                let inode = if entry.is_dir() {
                    crate::guest_inode::read(&entry).unwrap().unwrap()
                } else {
                    aim_storage::kernfs::attrs(&entry).unwrap()
                };
                assert_eq!(
                    (inode.uid, inode.gid, inode.mode),
                    (Some(2100), Some(2200), Some(0o750))
                );
            }
        }
        std::fs::remove_dir_all(directory).unwrap();
    }
}

#[cfg(test)]
mod apex_linkerconfig_tests {
    use super::*;
    use crate::paths::{Layout, MapEntry, MapKind};
    use aim_storage::mount_namespace::Namespace;
    type InvocationRecord = (String, Vec<String>, Vec<String>);
    struct RecordingLauncher {
        apexdata: std::path::PathBuf,
        namespace: Rc<RefCell<Namespace>>,
        seen: Rc<RefCell<Vec<InvocationRecord>>>,
        pending: Vec<(u32, Exit)>,
        exit: Rc<RefCell<Exit>>,
    }
    impl Launcher for RecordingLauncher {
        fn launch(&mut self, spec: &LaunchSpec) -> Result<u32, String> {
            let owner = self.namespace.borrow();
            let state = owner.read().map_err(|e| e.to_string())?;
            let map = crate::paths::PathMap::parse_file_text(&state.base)?;
            let directory = map.resolve("/apex", true)?.host;
            let mut inventory = std::fs::read_dir(directory)
                .map_err(|e| e.to_string())?
                .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
                .collect::<Vec<_>>();
            inventory.sort();
            let mut seen = self.seen.borrow_mut();
            if seen.len() == 1 {
                assert!(!self.apexdata.join("optional").exists());
            }
            seen.push((owner.id().to_owned(), inventory, spec.argv.clone()));
            let pid = 1000 + seen.len() as u32;
            self.pending.push((pid, *self.exit.borrow()));
            // A second service can exit in the same waitpid sweep.
            self.pending.push((pid + 100, Exit::Code(3)));
            Ok(pid)
        }
        fn kill_group(&mut self, _pid: u32, _signal: i32) {
            panic!("fixture helper must finish rather than time out");
        }
        fn reap(&mut self) -> Vec<(u32, Exit)> {
            if self.seen.borrow().len() == 2 {
                assert!(self.apexdata.join("optional").is_dir());
            }
            std::mem::take(&mut self.pending)
        }
    }
    #[test]
    fn nonbootstrap_apex_config_invokes_selected_full_namespace_after_bootstrap_and_reports_failure()
     {
        let directory =
            std::env::temp_dir().join(format!("aim-apex-linkerconfig-{}", std::process::id()));
        std::fs::create_dir_all(directory.join("image")).unwrap();
        let layout = Layout::new(
            directory.join("image"),
            directory.join("data"),
            Some(directory.join("run")),
        );
        layout.prepare().unwrap();
        let bootstrap_dir = directory.join("bootstrap-view");
        let full_dir = directory.join("full-view");
        for (view, names) in [
            (&bootstrap_dir, vec!["com.android.runtime"]),
            (&full_dir, vec!["com.android.runtime", "optional"]),
        ] {
            for name in names {
                let package = view.join(name);
                std::fs::create_dir_all(&package).unwrap();
                std::fs::write(package.join("apex_manifest.pb"), b"fixture inventory entry")
                    .unwrap();
                if name == "com.android.runtime" {
                    std::fs::create_dir(package.join("bin")).unwrap();
                    std::fs::write(
                        package.join("bin/linkerconfig"),
                        b"recording-launcher input",
                    )
                    .unwrap();
                }
            }
        }
        let base = layout.path_map();
        let mut first = base.clone();
        first.add(MapEntry {
            guest: "/apex".into(),
            host: bootstrap_dir,
            kind: MapKind::ReadOnly,
        });
        let mut second = base;
        second.add(MapEntry {
            guest: "/apex".into(),
            host: full_dir,
            kind: MapKind::ReadOnly,
        });
        let bootstrap = Namespace::open(&layout.runtime, "bootstrap").unwrap();
        bootstrap.initialize(&first.to_file_text()).unwrap();
        let default = Namespace::open(&layout.runtime, "default").unwrap();
        default.initialize(&second.to_file_text()).unwrap();
        let selected = Rc::new(RefCell::new(bootstrap));
        let seen = Rc::new(RefCell::new(Vec::new()));
        let exit = Rc::new(RefCell::new(Exit::Code(0)));
        let apexdata = layout.data.join("data/misc/apexdata");
        std::fs::create_dir_all(&apexdata).unwrap();
        let launcher = RecordingLauncher {
            apexdata,
            namespace: selected.clone(),
            seen: seen.clone(),
            pending: vec![],
            exit: exit.clone(),
        };
        let info =
            aim_android_init::props::info::build_trie(&[], "u:object_r:default_prop:s0", "string")
                .unwrap();
        let props = Rc::new(RefCell::new(crate::props::heap_properties(info).unwrap()));
        let planner = Planner {
            layout: layout.clone(),
            map: first.clone(),
            ids: aim_android_init::rc::IdResolver::builtin(),
            vendor_api_level: 36,
            env: vec![],
            rlimits: vec![],
            boot_epoch: Instant::now(),
        };
        let fs = FsOps::new(first, layout.fs_attrs_file(), true);
        let mut executor = GuestExecutor::new(props, Box::new(launcher), planner, fs, None);
        let exits = Arc::new(AtomicBool::new(false));
        executor.child_exits = Some(exits.clone());
        executor.perform_apex_config(true).unwrap();
        assert_eq!(executor.deferred_exits, [(1101, Exit::Code(3))]);
        let later = Instant::now() + Duration::from_secs(60);
        executor.next_reap = later;
        executor.poll_processes();
        assert_eq!(executor.next_reap, later);
        assert!(executor.deferred_exits.is_empty());
        // A queued wake must bypass the safety timer, then be consumed.
        exits.store(true, Ordering::Relaxed);
        executor.poll_processes();
        assert!(executor.next_reap < later);
        assert_eq!(
            executor
                .log
                .iter()
                .filter(|line| line.contains("untracked process 1101 "))
                .count(),
            1
        );
        assert!(!exits.load(Ordering::Relaxed));
        assert_eq!(executor.launches.len(), 1);
        *selected.borrow_mut() = default;
        executor.fs.map = second.clone();
        executor.planner.map = second;
        executor.perform_apex_config(false).unwrap();
        assert_eq!(executor.launches.len(), 2);
        assert_eq!(seen.borrow()[0].0, "bootstrap");
        assert_eq!(seen.borrow()[0].1, ["com.android.runtime"]);
        assert_eq!(seen.borrow()[1].0, "default");
        assert_eq!(seen.borrow()[1].1, ["com.android.runtime", "optional"]);
        for (_, _, argv) in seen.borrow().iter() {
            assert_eq!(
                argv.iter().map(String::as_str).collect::<Vec<_>>(),
                [
                    "/apex/com.android.runtime/bin/linkerconfig",
                    "--target",
                    "/linkerconfig"
                ]
            );
        }
        *exit.borrow_mut() = Exit::Code(7);
        assert!(
            executor
                .perform_apex_config(false)
                .unwrap_err()
                .contains("linkerconfig exited with status 7")
        );
        assert_eq!(executor.launches.len(), 3);
        assert!(!executor.current.iter().any(
            |effect| matches!(effect,Effect::NoOp(reason)if reason.contains("APEXes are those"))
        ));
        std::fs::remove_dir_all(directory).unwrap();
    }
}
