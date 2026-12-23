//! Permission and app op checks.

use super::parcels::{ParceledListSlice, SyncNotedAppOp};
use super::*;

impl System {
    /// `Context.checkPermission(permission, pid, uid)`.
    pub fn check_permission(
        self: &Arc<Self>,
        permission: &str,
        pid: i32,
        uid: i32,
    ) -> Result<bool> {
        let key = (permission.to_string(), uid);
        self.cached(
            |p| &mut p.uids,
            key,
            || self.check_permission_uncached(permission, pid, uid),
        )
    }

    /// Caller-specific checks include transient shell delegation and cannot use
    /// the package-info nonce as their lifetime (#1230).
    pub fn check_permission_uncached(
        self: &Arc<Self>,
        permission: &str,
        pid: i32,
        uid: i32,
    ) -> Result<bool> {
        let args = am::CheckPermission {
            permission: Some(permission.into()),
            pid,
            uid,
        };
        self.call(
            "activity",
            am::CHECK_PERMISSION,
            |p| args.write(p),
            am::read_check_permission_reply,
        )
        .map(|result| result == PERMISSION_GRANTED)
    }

    /// A permission check's answer: the one kept at the current
    /// `package_info_cache` nonce, else `ask`'s, kept with the nonce read
    /// before asking (`PropertyInvalidatedCache.query`). system_server
    /// bumps the nonce after a change, so a kept answer is never older
    /// than the last change. Without the bridge, or while the nonce is
    /// unset, every check is asked.
    pub(super) fn cached<K: Eq + std::hash::Hash>(
        &self,
        table: fn(&mut Permissions) -> &mut HashMap<K, bool>,
        key: K,
        ask: impl FnOnce() -> Result<bool>,
    ) -> Result<bool> {
        let nonces = self.nonces.lock().unwrap().clone();
        let Some(source) = nonces else {
            return ask();
        };
        let Some(nonce) = source.nonces.get(PACKAGE_INFO_NONCE) else {
            return ask();
        };
        {
            let mut kept = self.permissions.lock().unwrap();
            if kept.nonce != nonce || !kept.source.ptr_eq(&Arc::downgrade(&source)) {
                *kept = Permissions {
                    source: Arc::downgrade(&source),
                    nonce,
                    ..Permissions::default()
                };
            }
            if let Some(&granted) = table(&mut kept).get(&key) {
                return Ok(granted);
            }
        }
        let granted = ask()?;
        let mut kept = self.permissions.lock().unwrap();
        if kept.nonce == nonce && kept.source.ptr_eq(&Arc::downgrade(&source)) {
            table(&mut kept).insert(key, granted);
        }
        Ok(granted)
    }

    /// `PackageManager.checkPermission(permission, package)` in
    /// system_server's context (user 0, the default device).
    pub fn package_has_permission(
        self: &Arc<Self>,
        permission: &str,
        package: &str,
    ) -> Result<bool> {
        let key = (permission.to_string(), package.to_string());
        self.cached(
            |p| &mut p.packages,
            key,
            || {
                let args = pm::CheckPermission {
                    package_name: Some(package.into()),
                    permission_name: Some(permission.into()),
                    persistent_device_id: Some(PERSISTENT_DEVICE_ID_DEFAULT.into()),
                    user_id: 0,
                };
                self.call(
                    "permissionmgr",
                    pm::CHECK_PERMISSION,
                    |p| args.write(p),
                    pm::read_check_permission_reply,
                )
                .map(|r| r == PERMISSION_GRANTED)
            },
        )
    }

    /// Tells the package, mode and instrumentation mirrors of every
    /// package change (`PackageMonitor`'s callback).
    fn watch_packages(self: &Arc<Self>) -> Result<()> {
        let callback = self.listeners.packages;
        self.watch(
            "package",
            package::REGISTER_PACKAGE_MONITOR_CALLBACK,
            |p| {
                package::RegisterPackageMonitorCallback {
                    callback: Some(callback),
                    user_id: USER_ALL,
                }
                .write(p)
            },
            package::read_register_package_monitor_callback_reply,
            |s| {
                s.packages.unwatch();
                s.modes.unwatch();
                s.instrumented.unwatch();
            },
        )
    }

    /// `AppOpsManager.checkPackage`: throws unless `package` is `uid`'s.
    pub fn check_package(self: &Arc<Self>, uid: i32, package: &str) -> Result<()> {
        let mode = self.packages.get(
            (uid, package.to_string()),
            || self.watch_packages(),
            || {
                let args = appops::CheckPackage {
                    uid,
                    package_name: Some(package.into()),
                };
                self.call(
                    "appops",
                    appops::CHECK_PACKAGE,
                    |p| args.write(p),
                    appops::read_check_package_reply,
                )
            },
        )?;
        if mode != MODE_ALLOWED {
            return Err(Exception::security(format!(
                "Package {package} does not belong to {uid}"
            )));
        }
        Ok(())
    }

    /// `AppOpsManager.noteOp` (`note`) or `checkOp`, on the default device;
    /// both throw on `MODE_ERRORED`. The mode is `checkOp`'s, the one
    /// `noteOp` decides by; the note, which records the access, is sent in
    /// the background, collected as `noteOp` collects it. An async note's
    /// message is this thread's stack, as `noteOp` without one sends its
    /// own (`getFormattedStackTrace`).
    pub fn app_op(
        self: &Arc<Self>,
        note: bool,
        op: i32,
        uid: i32,
        package: &str,
        attribution_tag: Option<&str>,
    ) -> Result<i32> {
        let fetch = || {
            let args = appops::CheckOperationForDevice {
                code: op,
                uid,
                package_name: Some(package.into()),
                attribution_tag: None,
                virtual_device_id: 0,
            };
            self.call(
                "appops",
                appops::CHECK_OPERATION_FOR_DEVICE,
                |p| args.write(p),
                appops::read_check_operation_for_device_reply,
            )
        };
        // Shell permission delegation decides the ops of an
        // instrumentation's target as shell's and tells no mode watcher
        // (`AccessCheckDelegate`, #467), so a target's modes are asked.
        let mode = if self.instrumented(uid)? {
            fetch()?
        } else {
            self.modes.get(
                (op, uid, package.to_string()),
                || {
                    for &(op, callback) in &self.listeners.ops {
                        self.watch(
                            "appops",
                            appops::START_WATCHING_MODE_WITH_FLAGS,
                            |p| {
                                appops::StartWatchingModeWithFlags {
                                    op,
                                    package_name: None,
                                    flags: WATCH_FOREGROUND_CHANGES,
                                    callback: Some(callback),
                                }
                                .write(p)
                            },
                            appops::read_start_watching_mode_with_flags_reply,
                            |s| s.modes.unwatch(),
                        )?;
                    }
                    self.watch_packages()
                },
                fetch,
            )?
        };
        if note {
            let collection = self.collection(op, uid, package);
            if collection == Collection::Sync && mode == MODE_ALLOWED {
                aim_binder_host::appops::collect_sync(op, attribution_tag);
            }
            let message = (collection == Collection::Async)
                .then(|| std::backtrace::Backtrace::force_capture().to_string());
            let note = (
                op,
                uid,
                package.to_string(),
                attribution_tag.map(Into::into),
                message,
            );
            let _ = self.notes.send(note);
        }
        if mode == MODE_ERRORED {
            return Err(Exception::security(format!(
                "uid {uid} does not have app op {op} for {package}"
            )));
        }
        Ok(mode)
    }

    /// Whether an installed instrumentation targets `uid`, the only uid
    /// `startDelegateShellPermissionIdentity` can delegate to: its target
    /// package is one of the uid's (`startInstrumentation`), or, for an SDK
    /// sandbox's uid, of its client's.
    pub(super) fn instrumented(self: &Arc<Self>, uid: i32) -> Result<bool> {
        self.instrumented.get(
            uid,
            || self.watch_packages(),
            || {
                let app = uid % PER_USER_RANGE;
                let target = if (FIRST_SDK_SANDBOX_UID..=LAST_SDK_SANDBOX_UID).contains(&app) {
                    uid - (FIRST_SDK_SANDBOX_UID - FIRST_APPLICATION_UID)
                } else {
                    uid
                };
                let args = package::GetPackagesForUid { uid: target };
                let packages = self.call(
                    "package",
                    package::GET_PACKAGES_FOR_UID,
                    |p| args.write(p),
                    package::read_get_packages_for_uid_reply,
                )?;
                for name in packages.into_iter().flatten().flatten() {
                    let args = package::QueryInstrumentationAsUser {
                        target_package: Some(name),
                        flags: STOCK_PM_FLAGS,
                        user_id: target / PER_USER_RANGE,
                    };
                    let found = self.call(
                        "package",
                        package::QUERY_INSTRUMENTATION_AS_USER,
                        |p| args.write(p),
                        package::read_query_instrumentation_as_user_reply::<ParceledListSlice>,
                    )?;
                    if found.is_some_and(|list| list.len > 0) {
                        return Ok(true);
                    }
                }
                Ok(false)
            },
        )
    }

    /// `IAppOpsService.noteOperation`, with the message of a note
    /// collected for the app's async noted-op callback.
    pub(super) fn note_op(
        self: &Arc<Self>,
        op: i32,
        uid: i32,
        package: &str,
        attribution_tag: Option<&str>,
        async_message: Option<String>,
    ) -> Result<()> {
        let args = appops::NoteOperation {
            code: op,
            uid,
            package_name: Some(package.into()),
            attribution_tag: attribution_tag.map(Into::into),
            should_collect_async_noted_op: async_message.is_some(),
            message: async_message,
            should_collect_message: true,
        };
        self.call(
            "appops",
            appops::NOTE_OPERATION,
            |p| args.write(p),
            appops::read_note_operation_reply::<SyncNotedAppOp>,
        )
        .map(drop)
    }

    /// `AppOpsManager.noteOpNoThrow(op, uid, package, tag, message)` of
    /// system_server for an app: noted now, its mode the answer, collected
    /// as `getNotedOpCollectionMode` decides.
    pub(crate) fn note_op_now(
        self: &Arc<Self>,
        op: i32,
        uid: i32,
        package: &str,
        attribution_tag: Option<&str>,
        message: &str,
    ) -> Result<i32> {
        let collection = self.collection(op, uid, package);
        let args = appops::NoteOperation {
            code: op,
            uid,
            package_name: Some(package.into()),
            attribution_tag: attribution_tag.map(Into::into),
            should_collect_async_noted_op: collection == Collection::Async,
            message: Some(message.into()),
            should_collect_message: true,
        };
        let Some(noted) = self.call(
            "appops",
            appops::NOTE_OPERATION,
            |p| args.write(p),
            appops::read_note_operation_reply::<NotedOp>,
        )?
        else {
            return Ok(MODE_ERRORED);
        };
        if collection == Collection::Sync && noted.mode == MODE_ALLOWED {
            aim_binder_host::appops::collect_sync(op, noted.attribution_tag.as_deref());
        }
        Ok(noted.mode)
    }
}
