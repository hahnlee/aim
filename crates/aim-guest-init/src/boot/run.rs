//! The boot's event loop, property requests and shutdown.

use super::*;

impl Boot {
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
    /// service guest-init started with that pid, else root (the host user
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
    pub(super) fn elapsed(&self) -> Duration {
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
            end: self.elapsed(),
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

    pub(super) fn finish(&mut self) {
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
