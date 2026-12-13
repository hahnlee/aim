//! Runtime permission metadata and policy.

use super::*;

impl System {
    pub fn install_runtime_permission_metadata(
        &self,
        bridge: &Arc<crate::package::bootstrap::Bridge>,
        metadata: Arc<Mutex<crate::package::owner::runtime_metadata::State>>,
    ) -> Result<()> {
        let mut state = self.package_bootstrap.lock().unwrap();
        let current = state
            .current
            .as_mut()
            .filter(|owner| Arc::ptr_eq(&owner.bridge, bridge))
            .ok_or_else(|| {
                Exception::new(
                    aim_binder_host::parcel::EX_ILLEGAL_STATE,
                    "runtime metadata bootstrap owner changed",
                )
            })?;
        if current.runtime_metadata.is_some() {
            return Err(Exception::new(
                aim_binder_host::parcel::EX_ILLEGAL_STATE,
                "runtime metadata owner is already installed",
            ));
        }
        current.runtime_metadata = Some(metadata);
        Ok(())
    }

    pub(super) fn runtime_permission_metadata_owner(
        &self,
        capture: &Arc<crate::package::scan_snapshot::query_state::Capture>,
    ) -> Result<Arc<Mutex<crate::package::owner::runtime_metadata::State>>> {
        let state = self.package_bootstrap.lock().unwrap();
        let current = state
            .current
            .as_ref()
            .filter(|owner| {
                owner
                    .queries
                    .as_ref()
                    .is_some_and(|query| query.scan().same_lineage(capture.scan()))
            })
            .ok_or_else(|| {
                Exception::new(
                    aim_binder_host::parcel::EX_ILLEGAL_STATE,
                    "runtime metadata query generation changed",
                )
            })?;
        current.runtime_metadata.clone().ok_or_else(|| {
            Exception::new(
                aim_binder_host::parcel::EX_ILLEGAL_STATE,
                "runtime metadata owner is unavailable",
            )
        })
    }

    pub(crate) fn with_runtime_permission_metadata<T>(
        &self,
        capture: &Arc<crate::package::scan_snapshot::query_state::Capture>,
        action: impl FnOnce(&mut crate::package::owner::runtime_metadata::State) -> T,
    ) -> Result<T> {
        // Never wait for metadata while holding the bootstrap lock: flushes
        // hold metadata while checking the bootstrap around owner calls.
        let owner = self.runtime_permission_metadata_owner(capture)?;
        let mut metadata = owner.lock().unwrap();
        let state = self.package_bootstrap.lock().unwrap();
        let current = state
            .current
            .as_ref()
            .filter(|current| {
                // The owner belongs to the bootstrap, so any capture of its
                // lineage reaches it; usage publishes new captures constantly.
                current
                    .queries
                    .as_ref()
                    .is_some_and(|query| query.scan().same_lineage(capture.scan()))
                    && current
                        .runtime_metadata
                        .as_ref()
                        .is_some_and(|current| Arc::ptr_eq(current, &owner))
            })
            .ok_or_else(|| {
                Exception::new(
                    aim_binder_host::parcel::EX_ILLEGAL_STATE,
                    "runtime metadata generation changed while waiting",
                )
            })?;
        let _ = current;
        Ok(action(&mut metadata))
    }

    /// Persist the exact metadata owner mutated by Binder setters.
    pub fn flush_installed_runtime_permission_requests(
        &self,
        bridge: &Arc<crate::package::bootstrap::Bridge>,
        store: &mut crate::package::owner::Store,
        capture: &Arc<crate::package::scan_snapshot::query_state::Capture>,
        inodes: &std::collections::BTreeMap<u32, aim_storage::guest_inode::GuestInode>,
    ) -> std::result::Result<Vec<u32>, crate::package::owner::runtime_metadata::FlushError> {
        let fail = |error: Exception| crate::package::owner::runtime_metadata::FlushError {
            user: -1,
            completed: Vec::new(),
            error: crate::package::owner::WriteError {
                committed: false,
                message: format!("installed runtime metadata: {error:?}"),
            },
        };
        self.check_package_bootstrap(bridge).map_err(fail)?;
        let owner = self
            .runtime_permission_metadata_owner(capture)
            .map_err(fail)?;
        let mut metadata = owner.lock().unwrap();
        metadata.bind_creation_metadata(inodes).map_err(|error| {
            fail(Exception::new(
                aim_binder_host::parcel::EX_ILLEGAL_STATE,
                error,
            ))
        })?;
        let current = self
            .runtime_permission_metadata_owner(capture)
            .map_err(fail)?;
        if !Arc::ptr_eq(&owner, &current) {
            return Err(fail(Exception::new(
                aim_binder_host::parcel::EX_ILLEGAL_STATE,
                "runtime metadata owner changed while waiting",
            )));
        }
        let completed =
            self.flush_runtime_permission_requests(bridge, store, capture, &mut metadata, inodes)?;
        self.check_package_bootstrap(bridge).map_err(|error| {
            crate::package::owner::runtime_metadata::FlushError {
                user: -1,
                completed: completed.clone(),
                error: crate::package::owner::WriteError {
                    committed: !completed.is_empty(),
                    message: format!("runtime bootstrap after flush: {error:?}"),
                },
            }
        })?;
        Ok(completed)
    }

    /// Process elapsed async deadlines using the currently installed owner.
    pub fn process_due_runtime_permission_requests(
        &self,
        bridge: &Arc<crate::package::bootstrap::Bridge>,
        store: &mut crate::package::owner::Store,
        capture: &Arc<crate::package::scan_snapshot::query_state::Capture>,
        now: std::time::Instant,
    ) -> std::result::Result<Vec<u32>, crate::package::owner::runtime_metadata::FlushError> {
        let fail = |error: Exception| crate::package::owner::runtime_metadata::FlushError {
            user: -1,
            completed: Vec::new(),
            error: crate::package::owner::WriteError {
                committed: false,
                message: format!("runtime deadline owner: {error:?}"),
            },
        };
        self.check_package_bootstrap(bridge).map_err(fail)?;
        let owner = self
            .runtime_permission_metadata_owner(capture)
            .map_err(fail)?;
        let mut metadata = owner.lock().unwrap();
        let current = self
            .runtime_permission_metadata_owner(capture)
            .map_err(fail)?;
        if !Arc::ptr_eq(&owner, &current) {
            return Err(fail(Exception::new(
                aim_binder_host::parcel::EX_ILLEGAL_STATE,
                "runtime deadline owner changed",
            )));
        }
        metadata.flush_due_with(now, |user, state| {
            let id = u32::try_from(user).map_err(|_| crate::package::owner::WriteError {
                committed: false,
                message: "negative runtime deadline user".into(),
            })?;
            let inode =
                state
                    .creation_inode(id)
                    .ok_or_else(|| crate::package::owner::WriteError {
                        committed: false,
                        message: "missing runtime deadline creation owner".into(),
                    })?;
            self.commit_runtime_permissions_from_scan(bridge, store, capture, id, state, inode)?;
            Ok(id)
        })
    }

    /// Caller owns this worker guard and must drop it before boot teardown.
    pub fn start_runtime_permission_worker(
        self: &Arc<Self>,
        bridge: &Arc<crate::package::bootstrap::Bridge>,
        store: Arc<Mutex<crate::package::owner::Store>>,
        inodes: std::collections::BTreeMap<u32, aim_storage::guest_inode::GuestInode>,
    ) -> Result<crate::package::owner::runtime_metadata::worker::Worker> {
        self.check_package_bootstrap(bridge)?;
        let capture = self.capture_package_queries_for(bridge)?;
        let metadata = self.runtime_permission_metadata_owner(&capture)?;
        metadata
            .lock()
            .unwrap()
            .bind_creation_metadata(&inodes)
            .map_err(|error| Exception::new(aim_binder_host::parcel::EX_ILLEGAL_STATE, error))?;
        let system = Arc::downgrade(self);
        let worker_bridge = bridge.clone();
        let bridge = bridge.clone();
        let worker =
            crate::package::owner::runtime_metadata::worker::Worker::start(&metadata, move |now| {
                let fail = |message: String| crate::package::owner::runtime_metadata::FlushError {
                    user: -1,
                    completed: Vec::new(),
                    error: crate::package::owner::WriteError {
                        committed: false,
                        message,
                    },
                };
                let system = system
                    .upgrade()
                    .ok_or_else(|| fail("runtime system owner stopped".into()))?;
                system
                    .check_package_bootstrap(&bridge)
                    .map_err(|error| fail(format!("runtime worker bootstrap: {error:?}")))?;
                let capture = system
                    .capture_package_queries_for(&bridge)
                    .map_err(|error| fail(format!("runtime worker capture: {error:?}")))?;
                system.process_due_runtime_permission_requests(
                    &bridge,
                    &mut store.lock().unwrap(),
                    &capture,
                    now,
                )
            })
            .map_err(|error| {
                Exception::new(aim_binder_host::parcel::EX_ILLEGAL_STATE, error.to_string())
            })?;
        let registered = {
            let mut state = self.package_bootstrap.lock().unwrap();
            if let Some(current) = state
                .current
                .as_mut()
                .filter(|owner| Arc::ptr_eq(&owner.bridge, &worker_bridge))
            {
                current.runtime_worker = Some(worker.stop_handle());
                true
            } else {
                false
            }
        };
        if !registered {
            drop(worker);
            return Err(Exception::new(
                aim_binder_host::parcel::EX_ILLEGAL_STATE,
                "runtime bootstrap changed while starting worker",
            ));
        }
        Ok(worker)
    }

    pub fn stop_runtime_permission_worker(
        &self,
        bridge: &Arc<crate::package::bootstrap::Bridge>,
    ) -> Result<()> {
        let mut state = self.package_bootstrap.lock().unwrap();
        let current = state
            .current
            .as_mut()
            .filter(|owner| Arc::ptr_eq(&owner.bridge, bridge))
            .ok_or_else(|| {
                Exception::new(
                    aim_binder_host::parcel::EX_ILLEGAL_STATE,
                    "runtime worker bootstrap owner changed",
                )
            })?;
        if let Some(worker) = current.runtime_worker.take() {
            worker.stop();
        }
        Ok(())
    }

    /// Restore saved permission roles and metadata under one retained boot bridge.
    pub fn restore_package_runtime_permissions(
        &self,
        bridge: &Arc<crate::package::bootstrap::Bridge>,
        store: &crate::package::owner::Store,
        scan: &mut crate::package::scan::SigningScan,
        config: &crate::package::system_config::SystemConfig,
    ) -> Result<crate::package::owner::runtime_metadata::State> {
        self.check_package_bootstrap(bridge)?;
        let mut candidate = scan.clone();
        let metadata = store
            .restore_runtime_permission_owners(&mut candidate, config)
            .map_err(|error| {
                Exception::new(aim_binder_host::parcel::EX_ILLEGAL_STATE, error.to_string())
            })?;
        self.check_package_bootstrap(bridge)?;
        *scan = candidate;
        Ok(metadata)
    }

    /// Use the retained original PackagePartitions build identity for controller metadata.
    pub fn set_runtime_permission_controller_version(
        &self,
        bridge: &Arc<crate::package::bootstrap::Bridge>,
        metadata: &mut crate::package::owner::runtime_metadata::State,
        version: i64,
    ) -> Result<()> {
        self.check_package_bootstrap(bridge)?;
        let build = bridge.current_package_version().map_err(|error| {
            Exception::new(
                aim_binder_host::parcel::EX_ILLEGAL_STATE,
                format!("runtime build owner: {error:?}"),
            )
        })?;
        let fingerprint = build.fingerprint.ok_or_else(|| {
            Exception::new(
                aim_binder_host::parcel::EX_ILLEGAL_STATE,
                "missing runtime partition fingerprint",
            )
        })?;
        self.check_package_bootstrap(bridge)?;
        metadata.set_controller_version(&fingerprint, version);
        Ok(())
    }

    /// Persist live UID permission projections under the retained boot bridge.
    /// Metadata is supplied by the runtime persistence owner, not saved grants.
    pub fn commit_runtime_permissions_from_scan(
        &self,
        bridge: &Arc<crate::package::bootstrap::Bridge>,
        store: &mut crate::package::owner::Store,
        capture: &crate::package::scan_snapshot::query_state::Capture,
        user: u32,
        metadata: &crate::package::owner::runtime_metadata::State,
        inode: aim_storage::guest_inode::GuestInode,
    ) -> std::result::Result<(), crate::package::owner::WriteError> {
        use crate::package::owner::WriteError;
        let before = |message| WriteError {
            committed: false,
            message,
        };
        self.check_package_bootstrap(bridge)
            .map_err(|error| before(format!("runtime bootstrap owner: {error:?}")))?;
        store.validate_committed_scan(capture.scan().owner())?;
        let id = i32::try_from(user).map_err(|error| before(format!("runtime user: {error}")))?;
        let state = bridge
            .runtime_permissions(
                capture,
                id,
                metadata.version(id),
                metadata.fingerprint(id).map(str::to_owned),
            )
            .map_err(before)?;
        self.check_package_bootstrap(bridge)
            .map_err(|error| before(format!("runtime bootstrap owner before commit: {error:?}")))?;
        store.commit_runtime_permissions(user, &state, inode)?;
        self.check_package_bootstrap(bridge)
            .map_err(|error| WriteError {
                committed: true,
                message: format!("runtime bootstrap owner after commit: {error:?}"),
            })
    }

    /// Drain requested runtime writes at a synchronous persistence boundary.
    /// Failed users remain queued, including a main commit with reserve failure.
    pub fn flush_runtime_permission_requests(
        &self,
        bridge: &Arc<crate::package::bootstrap::Bridge>,
        store: &mut crate::package::owner::Store,
        capture: &crate::package::scan_snapshot::query_state::Capture,
        metadata: &mut crate::package::owner::runtime_metadata::State,
        inodes: &std::collections::BTreeMap<u32, aim_storage::guest_inode::GuestInode>,
    ) -> std::result::Result<Vec<u32>, crate::package::owner::runtime_metadata::FlushError> {
        use crate::package::owner::WriteError;
        metadata.bind_creation_metadata(inodes).map_err(|message| {
            crate::package::owner::runtime_metadata::FlushError {
                user: -1,
                completed: Vec::new(),
                error: WriteError {
                    committed: false,
                    message,
                },
            }
        })?;
        metadata.flush_with(|user, current| {
            let id = u32::try_from(user).map_err(|_| WriteError {
                committed: false,
                message: "negative runtime permission user".into(),
            })?;
            let inode = current.creation_inode(id).ok_or_else(|| WriteError {
                committed: false,
                message: "missing runtime permission creation owner".into(),
            })?;
            self.commit_runtime_permissions_from_scan(bridge, store, capture, id, current, inode)?;
            Ok(id)
        })
    }
}
