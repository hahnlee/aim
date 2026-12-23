//! The real [`CommandExecutor`]: init's builtins as guest-init performs
//! them. Service commands go to the [`Supervisor`], filesystem commands to
//! [`FsOps`], and everything the Darwin host has no counterpart for is a
//! logged [`Effect::NoOp`] with its reason.
//!
//! Roles guest-init plays itself instead of starting the original daemon:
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
use aim_services::{VoldBoot, boot_trace};

use crate::fscrypt::Action;
use crate::fsops::{Effect, FsOps, parse_mode};
use crate::launch::{Exit, LaunchSpec, Launcher};
use crate::mount::DataMount;
use crate::props::{Properties, decode_persistent_properties, encode_persistent_properties};
use crate::supervisor::{Planner, StartOutcome, Supervisor, SupervisorEvent, template_service};

mod commands;
mod services;
mod storage;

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

/// Services whose role guest-init plays.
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
mod cgroup_tests;

#[cfg(test)]
mod apex_linkerconfig_tests;
