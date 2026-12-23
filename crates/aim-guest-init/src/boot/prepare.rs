//! Everything before the first action: data, mounts, properties and
//! services.

use super::*;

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
            .find(|(k, _)| k == crate::sku::KEY)
            .map(|(_, value)| value.clone());
        // Template selection and Android properties must see the same sensor
        // and camera snapshot, including a Mac with no SKU.
        let discover = options.mode == RunMode::Run && named.is_none();
        let sku = Arc::new(std::sync::LazyLock::new(crate::sku::host));
        let template_sku = sku.clone();
        let data_mount = DataMount::start_with_sku(
            layout.clone(),
            (options.mode == RunMode::Run).then(|| options.data.clone()),
            options.userdata.clone(),
            move || named.or_else(|| template_sku.map(str::to_string)),
            epoch,
        )?;
        // Sensor and camera discovery can run while init prepares the runtime
        // and property areas. An explicit bootloader SKU takes precedence.
        let host_sku = discover
            .then(|| {
                std::thread::Builder::new()
                    .name("host-sku".into())
                    .spawn(move || **sku)
            })
            .transpose()
            .map_err(|e| format!("host SKU: {e}"))?;
        // CoreGraphics display discovery is independent of property area
        // creation and of the sensor and camera snapshot used by the SKU.
        let display = (options.mode == RunMode::Run)
            .then(|| {
                std::thread::Builder::new()
                    .name("host-density".into())
                    .spawn(aim_host_display::density::main_display)
            })
            .transpose()
            .map_err(|e| format!("host density: {e}"))?;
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
        // Read image metadata and Mac settings while host discovery finishes.
        // Publish the APEX list only after property initialization as before.
        let apexes = apex::scan(&image);
        let xml = apex::apex_info_list_xml(&apexes);
        let tzdata = image.read(aim_services::tzdata::PATH).unwrap_or_default();
        let mac = match options.mode {
            RunMode::Run => crate::mac::properties(&tzdata),
            RunMode::DryRun => Vec::new(),
        };
        let density = display.and_then(|worker| worker.join().expect("host display discovery"));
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
        for (name, value) in &mac {
            properties.init_set(name, value);
        }
        // The Mac's SoC and the heap limits for its memory, which the
        // device's vendor build.prop leaves to it, and the density its main
        // display shows the device at.
        if options.mode == RunMode::Run {
            for (name, value) in crate::soc::properties() {
                properties.init_set(name, &value);
            }
            for (name, value) in crate::heap::of(aim_host_memory::total()) {
                properties.init_set(name, value);
            }
            if let Some(density) = density {
                properties.init_set(aim_host_display::density::PROP, &density.to_string());
            }
        }
        // ueventd's role: there is no coldboot to wait for.
        properties.init_set(COLD_BOOT_DONE_PROP, "true");
        mark("properties initialized");
        // Only the private socket and bundle are needed. Overlap renderer
        // startup with init script loading and host service registration.
        let renderer = match (&options.gpu_daemon, options.mode) {
            (Some(bundle), RunMode::Run) => {
                let pending =
                    crate::gpu::Starting::start(bundle).map_err(|e| format!("GPU daemon: {e}"))?;
                mark("GPU daemon spawned");
                Some(pending)
            }
            _ => None,
        };
        report.diagnostics = diagnostics.iter().map(|d| d.to_string()).collect();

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
                aim_storage::posix_broker::Controller::start_for_boot(
                    aim_storage::posix_broker::Config {
                        endpoint,
                        holder,
                        startup_timeout: Duration::from_secs(5),
                    },
                )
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
            native_services = start_native_services(&image, server, native_pid)?;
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
        let gpu_daemon = renderer
            .map(crate::gpu::Starting::finish)
            .transpose()
            .map_err(|e| format!("GPU daemon: {e}"))?;
        if gpu_daemon.is_some() {
            mark("GPU daemon ready");
        }
        if options.mode == RunMode::Run {
            // Images without an unconditional fs mount still need DATA
            // before the first service can start.
            data_mount.borrow_mut().prepare(mounts_data)?;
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
        let mut fs = FsOps::new(map, layout.runtime.clone(), options.mode == RunMode::Run);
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
}
