//! Starting, stopping and restarting services, and what follows an exit.

use super::*;

impl GuestExecutor {
    pub(super) fn record_start(&mut self, outcome: StartOutcome) -> Effect {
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

    /// The role guest-init plays for `name`, if any.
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
    pub(super) fn pre_start(&mut self, name: &str) -> Option<Effect> {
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

    pub(super) fn enable_service(&mut self, name: &str) -> Result<Effect, String> {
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

    pub(super) fn class_start(&mut self, class: &str) -> Result<(), String> {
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
                    SupervisorEvent::ExecFinished { service, .. } => {
                        self.log.push(format!("exec service '{service}' finished"));
                        self.exec_pid = None;
                        self.exec_service = None;
                        if self.template_after.as_ref() == Some(&service) {
                            self.template_after = None;
                            if self.shutdown.is_none() {
                                self.place_template();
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
}
