//! Package installation, effects and policy owners.

use super::*;

impl System {
    pub fn package_effects_owner(
        &self,
        bridge: &Arc<crate::package::bootstrap::Bridge>,
    ) -> Result<Arc<crate::package::effects::Owner>> {
        self.check_package_bootstrap(bridge)?;
        {
            let state = self.package_bootstrap.lock().unwrap();
            if let Some(owner) = state
                .current
                .as_ref()
                .filter(|current| Arc::ptr_eq(&current.bridge, bridge))
                .and_then(|current| current.effects.clone())
            {
                return Ok(owner);
            }
        }
        let strong = bridge.package_effects().map_err(|error| match error {
            crate::package::bootstrap::OwnerError::Owner(exception) => exception,
            error => Exception::new(
                aim_binder_host::parcel::EX_ILLEGAL_STATE,
                format!("package effects owner: {error:?}"),
            ),
        })?;
        let effects = crate::package::effects::Owner::new(strong)?;
        let mut state = self.package_bootstrap.lock().unwrap();
        let current = state
            .current
            .as_mut()
            .filter(|current| Arc::ptr_eq(&current.bridge, bridge))
            .ok_or_else(|| {
                Exception::new(
                    aim_binder_host::parcel::EX_ILLEGAL_STATE,
                    "package effects bootstrap changed",
                )
            })?;
        Ok(current.effects.get_or_insert(effects).clone())
    }

    pub fn package_changes_owner(&self) -> Result<Arc<crate::package::changes::Owner>> {
        self.package_bootstrap
            .lock()
            .unwrap()
            .current
            .as_ref()
            .map(|current| current.changes.clone())
            .ok_or_else(|| {
                Exception::new(
                    aim_binder_host::parcel::EX_ILLEGAL_STATE,
                    "changed packages owner unavailable",
                )
            })
    }

    pub fn install_package_instant_registry(
        &self,
        bridge: &Arc<crate::package::bootstrap::Bridge>,
        data: &std::path::Path,
    ) -> Result<crate::package::instant::Worker> {
        self.check_package_bootstrap(bridge)?;
        let capture = self.capture_package_queries_for(bridge)?;
        let density = bridge.instant_icon_density().map_err(|error| match error {
            crate::package::bootstrap::OwnerError::Owner(exception) => exception,
            error => Exception::new(
                aim_binder_host::parcel::EX_ILLEGAL_STATE,
                format!("instant configuration owner: {error:?}"),
            ),
        })?;
        let retained = bridge.clone();
        let limit: crate::package::instant::CookieLimitSource = Arc::new(move || {
            retained
                .instant_cookie_limit()
                .map_err(|error| format!("instant cookie policy owner: {error:?}"))
        });
        let (owner, worker) = crate::package::instant::Owner::open_with_cookie_limit(
            data,
            capture.state(),
            limit,
            density,
        )
        .map_err(|error| Exception::new(aim_binder_host::parcel::EX_ILLEGAL_STATE, error))?;
        let prepared = capture.prepare_instant_registry_update(owner.clone());
        let mut state = self.package_bootstrap.lock().unwrap();
        let current = state.current.as_mut().filter(|current| {
            Arc::ptr_eq(&current.bridge, bridge)
                && current
                    .queries
                    .as_ref()
                    .is_some_and(|current| Arc::ptr_eq(current, &capture))
                && current.instant_registry.is_none()
        });
        let result = match (current, prepared) {
            (Some(current), Ok(update)) => {
                current.instant_registry = Some(owner.clone());
                let update = current.publish_update(update)?;
                current.set_queries(Some(update.capture.clone()));
                if let Some(page) = &current.version_page {
                    page.publish(update.capture.scan().version());
                }
                state.version = update.capture.scan().version();
                Ok(())
            }
            (_, Err(error)) => Err(Exception::new(
                aim_binder_host::parcel::EX_ILLEGAL_STATE,
                error,
            )),
            _ => Err(Exception::new(
                aim_binder_host::parcel::EX_ILLEGAL_STATE,
                "instant publication owner changed or already installed",
            )),
        };
        drop(state);
        if let Err(error) = result {
            owner.stop();
            drop(worker);
            return Err(error);
        }
        Ok(worker)
    }

    pub fn publish_package_instant_access(
        &self,
        bridge: &Arc<crate::package::bootstrap::Bridge>,
    ) -> Result<()> {
        self.check_package_bootstrap(bridge)?;
        let mut state = self.package_bootstrap.lock().unwrap();
        let current = state
            .current
            .as_mut()
            .filter(|current| Arc::ptr_eq(&current.bridge, bridge))
            .ok_or_else(|| {
                Exception::new(
                    aim_binder_host::parcel::EX_ILLEGAL_STATE,
                    "instant bootstrap changed",
                )
            })?;
        let owner = current.instant_registry.clone().ok_or_else(|| {
            Exception::new(
                aim_binder_host::parcel::EX_ILLEGAL_STATE,
                "instant registry unavailable",
            )
        })?;
        let capture = current.queries.as_ref().ok_or_else(|| {
            Exception::new(
                aim_binder_host::parcel::EX_ILLEGAL_STATE,
                "instant capture unavailable",
            )
        })?;
        let update = capture
            .prepare_instant_registry_update(owner)
            .map_err(|error| Exception::new(aim_binder_host::parcel::EX_ILLEGAL_STATE, error))?;
        let update = current.publish_update(update)?;
        current.set_queries(Some(update.capture.clone()));
        if let Some(page) = &current.version_page {
            page.publish(update.capture.scan().version());
        }
        state.version = update.capture.scan().version();
        Ok(())
    }

    pub fn install_package_maintenance(
        self: &Arc<Self>,
        bridge: &Arc<crate::package::bootstrap::Bridge>,
        effects: Arc<crate::package::effects::Owner>,
        removal: Arc<crate::package::installer::removal::Controller>,
        usage: crate::package::diagnostics::UsagePublication,
    ) -> Result<crate::package::diagnostics::Worker> {
        self.check_package_bootstrap(bridge)?;
        let installer = self
            .package_bootstrap
            .lock()
            .unwrap()
            .current
            .as_ref()
            .filter(|current| Arc::ptr_eq(&current.bridge, bridge))
            .and_then(|current| current.installer.as_ref().map(|(owner, _)| owner.clone()))
            .ok_or_else(|| {
                Exception::new(
                    aim_binder_host::parcel::EX_ILLEGAL_STATE,
                    "maintenance installer owner unavailable",
                )
            })?;
        let maintenance = bridge.package_maintenance().map_err(|error| match error {
            crate::package::bootstrap::OwnerError::Owner(exception) => exception,
            error => Exception::new(
                aim_binder_host::parcel::EX_ILLEGAL_STATE,
                format!("maintenance bridge owner: {error:?}"),
            ),
        })?;
        let system = Arc::downgrade(self);
        let retained = bridge.clone();
        let current = Arc::new(move || {
            let system = system.upgrade().ok_or_else(|| {
                Exception::new(
                    aim_binder_host::parcel::EX_ILLEGAL_STATE,
                    "maintenance system stopped",
                )
            })?;
            system.capture_package_queries_for(&retained)
        });
        let (runtime, worker) =
            crate::package::diagnostics::Runtime::attach(crate::package::diagnostics::Inputs {
                process: self.process.clone(),
                maintenance: Arc::new(maintenance),
                effects,
                install_serial: self.package_install_lock.clone(),
                current,
                removal,
                installer,
                usage,
            })?;
        let installed = {
            let mut state = self.package_bootstrap.lock().unwrap();
            match state
                .current
                .as_mut()
                .filter(|current| Arc::ptr_eq(&current.bridge, bridge))
            {
                Some(current) if current.maintenance.is_none() => {
                    current.maintenance = Some(runtime.clone());
                    true
                }
                _ => false,
            }
        };
        if !installed {
            runtime.stop();
            drop(worker);
            return Err(Exception::new(
                aim_binder_host::parcel::EX_ILLEGAL_STATE,
                "maintenance publication owner changed or already installed",
            ));
        }
        Ok(worker)
    }

    pub fn package_maintenance_owner(&self) -> Result<Arc<crate::package::diagnostics::Runtime>> {
        self.package_bootstrap
            .lock()
            .unwrap()
            .current
            .as_ref()
            .and_then(|current| current.maintenance.clone())
            .ok_or_else(|| {
                Exception::new(
                    aim_binder_host::parcel::EX_ILLEGAL_STATE,
                    "native maintenance owner unavailable",
                )
            })
    }

    pub fn package_installer_external(
        &self,
        bridge: &Arc<crate::package::bootstrap::Bridge>,
    ) -> Result<Arc<crate::package::installer::preapproval::BridgeOwner>> {
        self.check_package_bootstrap(bridge)?;
        {
            let state = self.package_bootstrap.lock().unwrap();
            if let Some(owner) = state
                .current
                .as_ref()
                .filter(|current| Arc::ptr_eq(&current.bridge, bridge))
                .and_then(|current| current.installer_external.clone())
            {
                return Ok(owner);
            }
        }
        let strong = bridge.installer_external().map_err(|error| match error {
            crate::package::bootstrap::OwnerError::Owner(exception) => exception,
            error => Exception::new(
                aim_binder_host::parcel::EX_ILLEGAL_STATE,
                format!("installer external owner: {error:?}"),
            ),
        })?;
        let owner = crate::package::installer::preapproval::BridgeOwner::new(strong);
        let mut state = self.package_bootstrap.lock().unwrap();
        let current = state
            .current
            .as_mut()
            .filter(|current| Arc::ptr_eq(&current.bridge, bridge))
            .ok_or_else(|| {
                Exception::new(
                    aim_binder_host::parcel::EX_ILLEGAL_STATE,
                    "installer external bootstrap changed",
                )
            })?;
        Ok(current.installer_external.get_or_insert(owner).clone())
    }

    pub fn package_policy_owner(
        &self,
        bridge: &Arc<crate::package::bootstrap::Bridge>,
    ) -> Result<Arc<crate::package::policies::Owner>> {
        self.check_package_bootstrap(bridge)?;
        {
            let state = self.package_bootstrap.lock().unwrap();
            if let Some(owner) = state
                .current
                .as_ref()
                .filter(|current| Arc::ptr_eq(&current.bridge, bridge))
                .and_then(|current| current.policies.clone())
            {
                return Ok(owner);
            }
        }
        let owner = Arc::new(crate::package::policies::Owner::capture(&bridge.owner)?);
        let mut state = self.package_bootstrap.lock().unwrap();
        let current = state
            .current
            .as_mut()
            .filter(|current| Arc::ptr_eq(&current.bridge, bridge))
            .ok_or_else(|| {
                Exception::new(
                    aim_binder_host::parcel::EX_ILLEGAL_STATE,
                    "package policy bootstrap changed",
                )
            })?;
        Ok(current.policies.get_or_insert(owner).clone())
    }

    pub fn package_installer_files(
        &self,
        bridge: &Arc<crate::package::bootstrap::Bridge>,
    ) -> Result<Arc<crate::package::installer::hardlink::Files>> {
        self.check_package_bootstrap(bridge)?;
        {
            let state = self.package_bootstrap.lock().unwrap();
            if let Some(files) = state
                .current
                .as_ref()
                .filter(|current| Arc::ptr_eq(&current.bridge, bridge))
                .and_then(|current| current.installer_files.clone())
            {
                return Ok(files);
            }
        }
        let strong = bridge.installer_files().map_err(|error| match error {
            crate::package::bootstrap::OwnerError::Owner(exception) => exception,
            error => Exception::new(
                aim_binder_host::parcel::EX_ILLEGAL_STATE,
                format!("installer file owner: {error:?}"),
            ),
        })?;
        let files = crate::package::installer::hardlink::Files::new(strong);
        let mut state = self.package_bootstrap.lock().unwrap();
        let current = state
            .current
            .as_mut()
            .filter(|current| Arc::ptr_eq(&current.bridge, bridge))
            .ok_or_else(|| {
                Exception::new(
                    aim_binder_host::parcel::EX_ILLEGAL_STATE,
                    "installer file bootstrap changed",
                )
            })?;
        Ok(current.installer_files.get_or_insert(files).clone())
    }

    pub fn package_preferred_identity_provider(
        self: &Arc<Self>,
        bridge: &Arc<crate::package::bootstrap::Bridge>,
    ) -> Result<Arc<dyn crate::package::preferred::registry::IdentityProvider>> {
        self.check_package_bootstrap(bridge)?;
        let system = Arc::downgrade(self);
        let retained = bridge.clone();
        Ok(Arc::new(
            crate::package::preferred::records::BridgeProducer::new(
                bridge.clone(),
                Arc::new(move || {
                    let system = system
                        .upgrade()
                        .ok_or("preferred identity system stopped")?;
                    system
                        .check_package_bootstrap(&retained)
                        .map_err(|error| format!("{error:?}"))
                }),
            ),
        ))
    }

    pub fn package_installer_lite_policy(
        self: &Arc<Self>,
        bridge: &Arc<crate::package::bootstrap::Bridge>,
        platform: Arc<crate::package::parse::Platform>,
        properties: Arc<
            dyn Fn() -> Result<std::collections::BTreeMap<String, String>> + Send + Sync,
        >,
    ) -> Result<crate::package::installer::native::LitePolicySource> {
        self.check_package_bootstrap(bridge)?;
        let system = Arc::downgrade(self);
        let bridge = bridge.clone();
        Ok(Arc::new(move || {
            let system = system.upgrade().ok_or_else(|| {
                Exception::new(
                    aim_binder_host::parcel::EX_ILLEGAL_STATE,
                    "installer system owner stopped",
                )
            })?;
            system.check_package_bootstrap(&bridge)?;
            let properties = properties()?;
            let enabled =
                bridge
                    .installer_art_service_v3_enabled()
                    .map_err(|error| match error {
                        crate::package::bootstrap::OwnerError::Owner(exception) => exception,
                        error => Exception::new(
                            aim_binder_host::parcel::EX_ILLEGAL_STATE,
                            format!("installer ART filter owner: {error:?}"),
                        ),
                    })?;
            let cloud_compilation_verification = bridge
                .installer_cloud_compilation_verification_enabled()
                .map_err(|error| match error {
                    crate::package::bootstrap::OwnerError::Owner(exception) => exception,
                    error => Exception::new(
                        aim_binder_host::parcel::EX_ILLEGAL_STATE,
                        format!("installer cloud verification owner: {error:?}"),
                    ),
                })?;
            system.check_package_bootstrap(&bridge)?;
            Ok(crate::package::installer::native::LitePolicy {
                cloud_compilation_verification,
                environment: crate::package::parse::lite::Environment {
                    sdk: platform.sdk,
                    codenames: platform.codenames.clone(),
                    properties,
                },
                art_managed_extensions: if enabled {
                    vec![".dm".into(), ".prof".into(), ".sdm".into()]
                } else {
                    vec![".dm".into()]
                },
            })
        }))
    }

    pub fn configure_native_installer_confirmation(
        self: &Arc<Self>,
        bridge: &Arc<crate::package::bootstrap::Bridge>,
        installer: &Arc<crate::package::installer::native::NativeOwners>,
        apks: Arc<crate::package::write::Apks>,
        dependency_installer_enabled: bool,
    ) -> Result<()> {
        use aim_service_aidl::dev_aim_server_ipackagebootstrapbridge as aidl;
        self.check_package_bootstrap(bridge)?;
        let capture = self.capture_package_queries_for(bridge)?;
        let resolver = Arc::new(crate::package::resolve::Resolver::default());
        let resolution = capture.resolution().map_err(|error| {
            Exception::new(
                aim_binder_host::parcel::EX_ILLEGAL_STATE,
                format!("confirmation installer selection: {error:?}"),
            )
        })?;
        let query = crate::package::query::Query {
            state: capture.state(),
            filter: &resolution.apps_filter,
            calling_uid: 1000,
        };
        let roles = capture.state().system.roles.as_ref().ok_or_else(|| {
            Exception::new(
                aim_binder_host::parcel::EX_ILLEGAL_STATE,
                "confirmation KnownPackages unavailable",
            )
        })?;
        let names = roles
            .known_packages(&query, 2, 0)
            .map_err(crate::package::installer::policy::unknown)?;
        let name = names.into_iter().flatten().next().ok_or_else(|| {
            Exception::new(
                aim_binder_host::parcel::EX_ILLEGAL_STATE,
                "required installer unavailable",
            )
        })?;
        let mut request = Parcel::new();
        aidl::GetInstallerConfirmationBridge {
            dependency_installer_enabled,
        }
        .write(&mut request);
        let reply = bridge
            .owner
            .transact(aidl::GET_INSTALLER_CONFIRMATION_BRIDGE, &request, false)
            .map_err(|status| {
                Exception::new(
                    aim_binder_host::parcel::EX_ILLEGAL_STATE,
                    format!("confirmation leaf transport: {status}"),
                )
            })?;
        let mut reader = reply.reader();
        let binder = aidl::read_get_installer_confirmation_bridge_reply(&mut reader)
            .map_err(|status| {
                Exception::new(
                    aim_binder_host::parcel::EX_ILLEGAL_STATE,
                    format!("confirmation leaf reply: {status}"),
                )
            })??
            .ok_or_else(|| {
                Exception::new(
                    aim_binder_host::parcel::EX_ILLEGAL_STATE,
                    "confirmation leaf unavailable",
                )
            })?;
        if reader.remaining() != 0 {
            return Err(Exception::new(
                aim_binder_host::parcel::EX_ILLEGAL_STATE,
                "confirmation leaf trailing bytes",
            ));
        }
        let leaf = ServiceOwner::retain(&reply, binder).map_err(|status| {
            Exception::new(
                aim_binder_host::parcel::EX_ILLEGAL_STATE,
                format!("confirmation leaf lifetime: {status}"),
            )
        })?;
        let system = Arc::downgrade(self);
        let retained = bridge.clone();
        let source = Arc::new(move || {
            let system = system.upgrade().ok_or_else(|| {
                Exception::new(
                    aim_binder_host::parcel::EX_ILLEGAL_STATE,
                    "confirmation system stopped",
                )
            })?;
            Ok(system
                .capture_package_queries_for(&retained)?
                .state()
                .clone())
        });
        let sessions = Arc::downgrade(installer);
        let stages = Box::new(
            move |session: &crate::package::installer::Session,
                  record: &crate::package::installer::Record| {
                let sessions = sessions.upgrade().ok_or_else(|| {
                    Exception::new(
                        aim_binder_host::parcel::EX_ILLEGAL_STATE,
                        "confirmation sessions stopped",
                    )
                })?;
                let guest = sessions.confirmation_stage_path(session, record)?;
                (apks.files)(&guest).ok_or_else(|| {
                    Exception::new(
                        aim_binder_host::parcel::EX_ILLEGAL_STATE,
                        "confirmation stage VFS unavailable",
                    )
                })
            },
        );
        let permissions = crate::system_package_installer_init::permission_source(self, bridge)?;
        let policy =
            installer_confirmation::Source::new(leaf, source, resolver, stages, name, permissions)?;
        self.check_package_bootstrap(bridge)?;
        installer.configure_confirmation(policy.policy_source())
    }

    pub fn install_native_package_relocation(
        self: &Arc<Self>,
        bridge: &Arc<crate::package::bootstrap::Bridge>,
        pipeline: Arc<crate::package::installer::pipeline::Native>,
        claims: std::path::PathBuf,
    ) -> Result<crate::package::move_package::Workers> {
        self.check_package_bootstrap(bridge)?;
        let system = Arc::downgrade(self);
        let retained = bridge.clone();
        let source = Arc::new(move || {
            let system = system.upgrade().ok_or_else(|| {
                Exception::new(
                    aim_binder_host::parcel::EX_ILLEGAL_STATE,
                    "move install system stopped",
                )
            })?;
            Ok(system
                .capture_package_queries_for(&retained)?
                .state()
                .clone())
        });
        let adapter = crate::package::installer::move_pipeline::Adapter::new(
            pipeline.clone(),
            source,
            claims,
        );
        let apks = pipeline.apks.clone();
        self.install_package_relocation(bridge, Arc::new(move |path| (apks.files)(path)), adapter)
    }

    pub fn configure_native_install_pipeline(
        self: &Arc<Self>,
        bridge: &Arc<crate::package::bootstrap::Bridge>,
        installer: &Arc<crate::package::installer::native::NativeOwners>,
        config: crate::package::installer::environment::Config,
    ) -> Result<Arc<crate::package::installer::pipeline::Native>> {
        self.check_package_bootstrap(bridge)?;
        let (snapshots, disk) = {
            let state = self.package_bootstrap.lock().unwrap();
            let current = state
                .current
                .as_ref()
                .filter(|current| Arc::ptr_eq(&current.bridge, bridge))
                .ok_or_else(|| {
                    Exception::new(
                        aim_binder_host::parcel::EX_ILLEGAL_STATE,
                        "install pipeline bootstrap changed",
                    )
                })?;
            (
                current.snapshots.clone().ok_or_else(|| {
                    Exception::new(
                        aim_binder_host::parcel::EX_ILLEGAL_STATE,
                        "install scan owner unavailable",
                    )
                })?,
                current.persistence.clone().ok_or_else(|| {
                    Exception::new(
                        aim_binder_host::parcel::EX_ILLEGAL_STATE,
                        "install disk owner unavailable",
                    )
                })?,
            )
        };
        if !Arc::ptr_eq(&snapshots, &config.snapshots)
            || !Arc::ptr_eq(&self.package_effects_owner(bridge)?, &config.effects)
        {
            return Err(Exception::new(
                aim_binder_host::parcel::EX_ILLEGAL_STATE,
                "install pipeline uses foreign scan or effects owners",
            ));
        }
        let library = Arc::new(
            self.package_installer_external(bridge)?
                .native_install_environment()?
                .library,
        );
        let apks = config.apks.clone();
        let environment = crate::package::installer::environment::Owner::new(config)
            .map_err(|error| Exception::new(aim_binder_host::parcel::EX_ILLEGAL_STATE, error))?;
        let environment_config = environment.config();
        let environment = self.package_install_event_environment(bridge, environment)?;
        let pipeline = Arc::new(crate::package::installer::pipeline::Native {
            snapshots,
            disk,
            apks: apks.clone(),
            environment,
            publication_gate: self.package_install_lock.clone(),
        });
        self.check_package_bootstrap(bridge)?;
        installer.configure_installation(apks, pipeline.clone())?;
        self.configure_package_install_preparation(bridge, installer, pipeline.clone())?;
        let mut state = self.package_bootstrap.lock().unwrap();
        let current = state
            .current
            .as_mut()
            .filter(|current| Arc::ptr_eq(&current.bridge, bridge))
            .ok_or_else(|| {
                Exception::new(
                    aim_binder_host::parcel::EX_ILLEGAL_STATE,
                    "install environment bootstrap changed",
                )
            })?;
        if current.install_environment.is_some() {
            return Err(Exception::new(
                aim_binder_host::parcel::EX_ILLEGAL_STATE,
                "install environment already attached",
            ));
        }
        current.install_environment = Some(environment_config);
        current.factory_library_settings = Some(library);
        Ok(pipeline)
    }

    fn configure_package_install_preparation(
        &self,
        bridge: &Arc<crate::package::bootstrap::Bridge>,
        installer: &Arc<crate::package::installer::native::NativeOwners>,
        pipeline: Arc<crate::package::installer::pipeline::Native>,
    ) -> Result<()> {
        use aim_service_aidl::dev_aim_server_ipackagebootstrapbridge as aidl;
        self.check_package_bootstrap(bridge)?;
        let mut request = Parcel::new();
        aidl::GetInstallerPreparationBridge {}.write(&mut request);
        let reply = bridge
            .owner
            .transact(aidl::GET_INSTALLER_PREPARATION_BRIDGE, &request, false)
            .map_err(|status| {
                Exception::new(
                    aim_binder_host::parcel::EX_ILLEGAL_STATE,
                    format!("install preparation transport: {status}"),
                )
            })?;
        let mut reader = reply.reader();
        let binder = aidl::read_get_installer_preparation_bridge_reply(&mut reader)
            .map_err(|status| {
                Exception::new(
                    aim_binder_host::parcel::EX_ILLEGAL_STATE,
                    format!("install preparation reply: {status}"),
                )
            })??
            .ok_or_else(|| {
                Exception::new(
                    aim_binder_host::parcel::EX_ILLEGAL_STATE,
                    "install preparation owner unavailable",
                )
            })?;
        if reader.remaining() != 0 {
            return Err(Exception::new(
                aim_binder_host::parcel::EX_ILLEGAL_STATE,
                "install preparation trailing bytes",
            ));
        }
        let staged = ServiceOwner::retain(&reply, binder).map_err(|status| {
            Exception::new(
                aim_binder_host::parcel::EX_ILLEGAL_STATE,
                format!("staged owner lifetime: {status}"),
            )
        })?;
        let stream = ServiceOwner::retain(&reply, binder).map_err(|status| {
            Exception::new(
                aim_binder_host::parcel::EX_ILLEGAL_STATE,
                format!("stream owner lifetime: {status}"),
            )
        })?;
        self.check_package_bootstrap(bridge)?;
        installer.configure_production_preparation(staged, stream, pipeline)
    }

    pub fn package_install_query_publication(
        self: &Arc<Self>,
        bridge: &Arc<crate::package::bootstrap::Bridge>,
        snapshots: Arc<crate::package::scan_snapshot::Store>,
        context: crate::package::installer::permission_capture::ContextSource,
    ) -> Result<crate::package::installer::environment::QueryPublication> {
        self.check_package_bootstrap(bridge)?;
        let system = Arc::downgrade(self);
        let bridge = bridge.clone();
        Ok(Arc::new(move |scan| {
            let system = system
                .upgrade()
                .ok_or("install publication system stopped")?;
            loop {
                let base = system
                    .capture_package_queries_for(&bridge)
                    .map_err(|error| format!("{error:?}"))?;
                let latest = snapshots.capture();
                let mut retained = scan.owner().clone();
                if !crate::package::scan_snapshot::install_context::rebase_install_users(
                    scan,
                    &latest,
                    &mut retained,
                    &std::collections::BTreeSet::new(),
                )? {
                    return Err(format!(
                        "install publication canonical identity changed: {}",
                        crate::package::scan_snapshot::install_context::install_identity_delta(
                            scan, &latest
                        )
                    ));
                }
                let capture = crate::package::scan_snapshot::query_state::Capture::new(
                    latest.clone(),
                    context(&latest)?,
                )?;
                let mut state = system.package_bootstrap.lock().unwrap();
                let current = state
                    .current
                    .as_mut()
                    .filter(|current| Arc::ptr_eq(&current.bridge, &bridge))
                    .ok_or("install publication bootstrap changed")?;
                if !current
                    .snapshots
                    .as_ref()
                    .is_some_and(|store| Arc::ptr_eq(store, &snapshots))
                {
                    return Err("install publication canonical store replaced".into());
                }
                if !Arc::ptr_eq(&snapshots.capture(), &latest)
                    || !current
                        .queries
                        .as_ref()
                        .is_some_and(|query| Arc::ptr_eq(query, &base))
                {
                    drop(state);
                    continue;
                }
                let access = capture.context().access.clone();
                let publish = || {
                    current.set_queries(Some(capture));
                    if let Some(page) = &current.version_page {
                        page.publish(latest.version());
                    }
                    Ok::<(), String>(())
                };
                if let Some(owner) = system.native_permissions() {
                    owner.commit_install(
                        &latest,
                        &access.ok_or("install capture access unavailable")?,
                        publish,
                    )?;
                } else {
                    publish()?;
                }
                state.version = latest.version();
                break;
            }
            bridge
                .invalidate_package_info_cache()
                .map_err(|error| format!("installed package cache invalidation: {error:?}"))
        }))
    }

    pub fn install_package_freezer_publication(
        self: &Arc<Self>,
        bridge: &Arc<crate::package::bootstrap::Bridge>,
    ) -> Result<()> {
        self.check_package_bootstrap(bridge)?;
        let lifecycle = self
            .capture_package_queries_for(bridge)?
            .state()
            .system
            .lifecycle
            .clone()
            .ok_or_else(|| {
                Exception::new(
                    aim_binder_host::parcel::EX_ILLEGAL_STATE,
                    "freezer lifecycle owner unavailable",
                )
            })?;
        let owner = lifecycle.clone();
        let system = Arc::downgrade(self);
        let bridge = bridge.clone();
        lifecycle
            .install_frozen_publisher(Arc::new(move |_revision, frozen| {
                let system = system.upgrade().ok_or("freezer system stopped")?;
                loop {
                    let mut state = system.package_bootstrap.lock().unwrap();
                    let current = state
                        .current
                        .as_mut()
                        .filter(|current| Arc::ptr_eq(&current.bridge, &bridge))
                        .ok_or("freezer bootstrap changed")?;
                    let base = current
                        .queries
                        .as_ref()
                        .ok_or("freezer capture unavailable")?;
                    if !base
                        .state()
                        .system
                        .lifecycle
                        .as_ref()
                        .is_some_and(|lifecycle| Arc::ptr_eq(lifecycle, &owner))
                    {
                        return Err("freezer lifecycle changed".into());
                    }
                    let canonical = current
                        .snapshots
                        .as_ref()
                        .ok_or("freezer canonical scan unavailable")?
                        .capture();
                    if !Arc::ptr_eq(base.scan(), &canonical) {
                        // An installation has persisted its scan and is completing its
                        // query projection. Publish only the retained freezer view;
                        // the install owner will project the real latest lifecycle map.
                        current.set_queries(Some(base.with_frozen_view(frozen.clone())?));
                        return Ok(());
                    }
                    let update = base.prepare_package_update(base.scan().owner().clone())?;
                    let capture =
                        base.with_frozen_packages(update.capture.scan().clone(), frozen.clone())?;
                    let snapshots = current
                        .snapshots
                        .as_ref()
                        .ok_or("freezer canonical scan unavailable")?;
                    match snapshots.publish_validated_store_after(&canonical, &update.store) {
                        Err(crate::package::scan_snapshot::Error::Stale) => {
                            drop(state);
                            continue;
                        }
                        Err(error) => {
                            return Err(format!("freezer canonical publication: {error:?}"));
                        }
                        Ok(_) => {}
                    }
                    current.set_queries(Some(capture.clone()));
                    if let Some(page) = &current.version_page {
                        page.publish(capture.scan().version());
                    }
                    state.version = capture.scan().version();
                    return Ok(());
                }
            }))
            .map_err(|error| Exception::new(aim_binder_host::parcel::EX_ILLEGAL_STATE, error))
    }

    pub fn package_installer_commit_policy(
        self: &Arc<Self>,
        bridge: &Arc<crate::package::bootstrap::Bridge>,
    ) -> Result<crate::package::installer::commit::PolicySource> {
        self.check_package_bootstrap(bridge)?;
        let external = self.package_installer_external(bridge)?;
        let system = Arc::downgrade(self);
        let bridge = bridge.clone();
        Ok(Arc::new(move |uid, _receiver| {
            let system = system.upgrade().ok_or_else(|| {
                Exception::new(
                    aim_binder_host::parcel::EX_ILLEGAL_STATE,
                    "installer system owner stopped",
                )
            })?;
            system.check_package_bootstrap(&bridge)?;
            let uid = i32::try_from(uid).map_err(|_| {
                Exception::new(
                    aim_binder_host::parcel::EX_ILLEGAL_ARGUMENT,
                    "installer uid exceeds Android uid range",
                )
            })?;
            let require_mutable_receiver = external.commit_mutable_receiver_enforced(uid)?;
            let secure_frp = external.secure_frp_active()?;
            let secure_frp_install_allowed = if secure_frp {
                let capture = system.capture_package_queries_for(&bridge)?;
                let resolution = capture.resolution().map_err(|error| {
                    Exception::new(
                        aim_binder_host::parcel::EX_ILLEGAL_STATE,
                        format!("FRP package resolution: {error:?}"),
                    )
                })?;
                let query = crate::package::query::Query {
                    state: capture.state(),
                    filter: &resolution.apps_filter,
                    calling_uid: 1000,
                };
                let roles = capture.state().system.roles.as_ref().ok_or_else(|| {
                    Exception::new(
                        aim_binder_host::parcel::EX_ILLEGAL_STATE,
                        "FRP KnownPackages owner unavailable",
                    )
                })?;
                let installers = roles
                    .known_packages(&query, 2, 0)
                    .map_err(crate::package::installer::policy::unknown)?;
                let calling_package = query
                    .packages_for_uid(uid)
                    .map_err(crate::package::installer::policy::unknown)?
                    .into_iter()
                    .flatten()
                    .flatten()
                    .find(|name| {
                        capture
                            .state()
                            .packages
                            .get(name)
                            .is_some_and(|package| package.pkg.is_some())
                    });
                let system_installer = calling_package.as_ref().is_some_and(|name| {
                    installers
                        .iter()
                        .any(|installer| installer.as_ref() == Some(name))
                });
                let allowed = !system_installer
                    && system.check_permission("android.permission.INSTALL_PACKAGES", -1, uid)?;
                if !Arc::ptr_eq(&capture, &system.capture_package_queries_for(&bridge)?) {
                    return Err(Exception::new(
                        aim_binder_host::parcel::EX_ILLEGAL_STATE,
                        "FRP package selection changed",
                    ));
                }
                allowed
            } else {
                false
            };
            system.check_package_bootstrap(&bridge)?;
            Ok(crate::package::installer::commit::Policy {
                require_mutable_receiver,
                secure_frp,
                secure_frp_install_allowed,
            })
        }))
    }

    pub fn package_installer_domain_policy(
        self: &Arc<Self>,
        bridge: &Arc<crate::package::bootstrap::Bridge>,
    ) -> Result<crate::package::installer::native::DomainPolicySource> {
        self.check_package_bootstrap(bridge)?;
        let system = Arc::downgrade(self);
        let bridge = bridge.clone();
        Ok(Arc::new(move || {
            let system = system.upgrade().ok_or_else(|| {
                Exception::new(
                    aim_binder_host::parcel::EX_ILLEGAL_STATE,
                    "installer system owner stopped",
                )
            })?;
            system.check_package_bootstrap(&bridge)?;
            let capture = system.capture_package_queries_for(&bridge)?;
            let owner = capture
                .state()
                .system
                .instant_components
                .as_ref()
                .ok_or_else(|| {
                    Exception::new(
                        aim_binder_host::parcel::EX_ILLEGAL_STATE,
                        "instant app installer selection owner unavailable",
                    )
                })?;
            let package = owner.installer_package();
            let (count, length) =
                bridge
                    .installer_domain_limits()
                    .map_err(|error| match error {
                        crate::package::bootstrap::OwnerError::Owner(exception) => exception,
                        error => Exception::new(
                            aim_binder_host::parcel::EX_ILLEGAL_STATE,
                            format!("installer domain limits owner: {error:?}"),
                        ),
                    })?;
            system.check_package_bootstrap(&bridge)?;
            if !Arc::ptr_eq(&capture, &system.capture_package_queries_for(&bridge)?) {
                return Err(Exception::new(
                    aim_binder_host::parcel::EX_ILLEGAL_STATE,
                    "installer domain selection changed",
                ));
            }
            Ok((count, length, package))
        }))
    }

    pub fn package_installer_allocator(
        self: &Arc<Self>,
        bridge: &Arc<crate::package::bootstrap::Bridge>,
    ) -> Result<crate::package::installer::native::AllocationOwner> {
        self.check_package_bootstrap(bridge)?;
        let system = Arc::downgrade(self);
        let bridge = bridge.clone();
        Ok(Arc::new(move |file, length, flags| {
            let system = system.upgrade().ok_or_else(|| {
                Exception::new(
                    aim_binder_host::parcel::EX_ILLEGAL_STATE,
                    "installer system owner stopped",
                )
            })?;
            system.check_package_bootstrap(&bridge)?;
            bridge
                .allocate_installer_bytes(file, length, flags)
                .map_err(|error| match error {
                    crate::package::bootstrap::OwnerError::Owner(exception) => exception,
                    error => Exception::new(
                        aim_binder_host::parcel::EX_ILLEGAL_STATE,
                        format!("installer allocation owner: {error:?}"),
                    ),
                })?;
            system.check_package_bootstrap(&bridge)
        }))
    }

    pub fn package_installer_write_mode_source(
        self: &Arc<Self>,
        bridge: &Arc<crate::package::bootstrap::Bridge>,
    ) -> Result<Arc<dyn Fn() -> Result<bool> + Send + Sync>> {
        self.check_package_bootstrap(bridge)?;
        let system = Arc::downgrade(self);
        let bridge = bridge.clone();
        Ok(Arc::new(move || {
            let system = system.upgrade().ok_or_else(|| {
                Exception::new(
                    aim_binder_host::parcel::EX_ILLEGAL_STATE,
                    "installer system owner stopped",
                )
            })?;
            system.check_package_bootstrap(&bridge)?;
            let mode = bridge.installer_revocable_fd_enabled().map_err(|error| {
                Exception::new(
                    aim_binder_host::parcel::EX_ILLEGAL_STATE,
                    format!("installer write mode owner: {error:?}"),
                )
            })?;
            system.check_package_bootstrap(&bridge)?;
            Ok(mode)
        }))
    }

    pub(crate) fn package_shell_debugging_policy(&self, user: i32) -> Result<bool> {
        let bridge = self.package_bootstrap()?;
        let restricted = bridge.shell_debugging_restricted(user).map_err(|error| {
            Exception::new(
                aim_binder_host::parcel::EX_ILLEGAL_STATE,
                format!("shell user policy owner: {error:?}"),
            )
        })?;
        self.check_package_bootstrap(&bridge)?;
        Ok(restricted)
    }
}
