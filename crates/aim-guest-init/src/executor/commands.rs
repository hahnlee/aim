//! The command table: each init builtin's effect.

use super::*;

impl GuestExecutor {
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
                    self.place_template();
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
                    self.planner.map = self.fs.map.clone();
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
