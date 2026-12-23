//! Checks on callers, and location requests.

use super::super::receivers::{CancelCurrent, CancelReceiver};
use super::*;

impl LocationManagerService {
    // ---- checks ----

    /// `Context.enforceCallingOrSelfPermission(permission, message)`.
    pub(super) fn enforce_calling(
        &self,
        caller: Caller,
        permission: &str,
        message: Option<&str>,
    ) -> Result<()> {
        if self
            .env
            .check_permission(permission, caller.pid, caller.uid)
        {
            return Ok(());
        }
        Err(Exception::security(format!(
            "{}Neither user {} nor current process has {permission}.",
            message.map(|m| format!("{m}: ")).unwrap_or_default(),
            caller.uid
        )))
    }

    /// What `@EnforcePermission` generates.
    pub(super) fn enforce_permission(&self, caller: Caller, permission: &str) -> Result<()> {
        if self
            .env
            .check_permission(permission, caller.pid, caller.uid)
        {
            return Ok(());
        }
        Err(Exception::security(format!(
            "Access denied, requires: {permission}"
        )))
    }

    pub(super) fn enforce_all_of(&self, caller: Caller, permissions: &[&str]) -> Result<()> {
        if permissions
            .iter()
            .all(|p| self.env.check_permission(p, caller.pid, caller.uid))
        {
            return Ok(());
        }
        Err(Exception::security(format!(
            "Access denied, requires: allOf={{{}}}",
            permissions.join(", ")
        )))
    }

    /// `LocationPermissions.enforceCallingOrSelfBypassPermission`.
    pub(super) fn enforce_bypass(&self, caller: Caller) -> Result<()> {
        if self
            .env
            .check_permission(LOCATION_BYPASS, caller.pid, caller.uid)
        {
            return Ok(());
        }
        Err(Exception::security(format!(
            "uid{} does not have {LOCATION_BYPASS}.",
            caller.uid
        )))
    }

    /// `CallerIdentity.fromBinder`: the package must be the caller's.
    pub(super) fn identity(
        &self,
        caller: Caller,
        package: Option<String>,
        tag: Option<String>,
        listener_id: Option<String>,
    ) -> Result<Identity> {
        let package = package.ok_or_else(|| null("packageName"))?;
        if self.env.system.check_package(caller.uid, &package).is_err() {
            return Err(Exception::security(format!(
                "invalid package \"{package}\" for uid {}",
                caller.uid
            )));
        }
        Ok(Identity {
            uid: caller.uid,
            pid: caller.pid,
            package,
            attribution_tag: tag,
            listener_id,
        })
    }

    /// The permission level of a location client, with the bypass
    /// permission counting as fine and otherwise at least coarse
    /// required (`enable_location_bypass` is on in the image).
    fn client_permission_level(&self, caller: Caller) -> Result<i32> {
        let level = self.env.permission_level(caller.uid, caller.pid);
        if level != PERMISSION_NONE {
            return Ok(level);
        }
        if self
            .env
            .check_permission(LOCATION_BYPASS, caller.pid, caller.uid)
        {
            return Ok(PERMISSION_FINE);
        }
        Err(Exception::security(format!(
            "uid {} does not have {} or {}.",
            caller.uid,
            env::ACCESS_COARSE_LOCATION,
            env::ACCESS_FINE_LOCATION
        )))
    }

    /// `validateLocationRequest`: the request sanitized, its work source
    /// the caller's unless a valid one was given.
    fn validate_request(
        &self,
        caller: Caller,
        request: LocationRequest,
        identity: &Identity,
    ) -> Result<LocationRequest> {
        if !request.work_source.is_empty() {
            self.enforce_calling(
                caller,
                UPDATE_DEVICE_STATS,
                Some("setting a work source requires android.permission.UPDATE_DEVICE_STATS"),
            )?;
        }
        let mut sanitized = request.rebuilt();
        if !self.env.change_enabled(LOW_POWER_EXCEPTIONS, caller.uid)
            && !self
                .env
                .check_permission(LOCATION_HARDWARE, caller.pid, caller.uid)
        {
            sanitized.low_power = false;
        }
        let mut ws = request.work_source.clone();
        let no_package = !ws.uids.is_empty() && ws.first_name().is_none();
        let no_tag = ws
            .chains
            .as_ref()
            .and_then(|c| c.first())
            .is_some_and(|c| c.tags.first().is_none_or(Option::is_none));
        if no_package || no_tag {
            ws = parcels::WorkSource::default();
        }
        if ws.is_empty() {
            ws.add_named(identity.uid, &identity.package);
        }
        sanitized.work_source = ws;
        let is_provider = self.env.is_provider(None, identity);
        if sanitized.low_power && self.env.change_enabled(LOW_POWER_EXCEPTIONS, identity.uid) {
            self.enforce_calling(
                caller,
                LOCATION_HARDWARE,
                Some("low power request requires android.permission.LOCATION_HARDWARE"),
            )?;
        }
        if sanitized.hidden_from_app_ops {
            self.enforce_calling(
                caller,
                UPDATE_APP_OPS_STATS,
                Some("hiding from app ops requires android.permission.UPDATE_APP_OPS_STATS"),
            )?;
        }
        if sanitized.adas_gnss_bypass {
            return Err(Exception::illegal_argument(
                "adas gnss bypass requests are only allowed on automotive devices",
            ));
        }
        if sanitized.location_settings_ignored && !is_provider {
            self.enforce_bypass(caller)?;
        }
        Ok(sanitized)
    }

    // ---- operations ----

    pub(super) fn get_last_location(
        &self,
        caller: Caller,
        provider: Option<String>,
        request: LastLocationRequest,
        package: Option<String>,
        tag: Option<String>,
    ) -> Result<Option<Location>> {
        let identity = self.identity(caller, package, tag, None)?;
        let level = self.client_permission_level(caller)?;
        // validateLastLocationRequest
        if request.hidden_from_app_ops {
            self.enforce_calling(
                caller,
                UPDATE_APP_OPS_STATS,
                Some("hiding from app ops requires android.permission.UPDATE_APP_OPS_STATS"),
            )?;
        }
        if request.adas_gnss_bypass {
            return Err(Exception::illegal_argument(
                "adas gnss bypass requests are only allowed on automotive devices",
            ));
        }
        if request.location_settings_ignored && !self.env.is_provider(None, &identity) {
            self.enforce_bypass(caller)?;
        }
        let Some(name) = provider else {
            return Ok(None);
        };
        Ok(self.with(|inner, env, effects| {
            let m = visible(inner, env, &name, caller)?;
            m.get_last_location(env, &request, &identity, level, effects)
        }))
    }

    pub(super) fn get_current_location(
        &self,
        caller: Caller,
        a: ilm::GetCurrentLocation<LocationRequest>,
    ) -> Result<Option<Binder>> {
        self.ensure_watchers();
        let identity = self.identity(caller, a.package_name, a.attribution_tag, a.listener_id)?;
        let level = self.client_permission_level(caller)?;
        let request = a.request.ok_or_else(|| null("request"))?;
        let mut request = self.validate_request(caller, request, &identity)?;
        let name = a.provider.unwrap_or_default();
        let h = handle(a.callback).ok_or_else(|| null("callback"))?;
        if request.duration_ms > provider::MAX_GET_CURRENT_LOCATION_TIMEOUT_MS {
            request.duration_ms = provider::MAX_GET_CURRENT_LOCATION_TIMEOUT_MS;
        }
        let exists = self.with(|inner, env, _| visible(inner, env, &name, caller).is_some());
        if !exists {
            return Err(does_not_exist(&name));
        }
        let callback = Arc::new(self.env.process.strong(h));
        let key = Key::Binder(h);
        let mut reg = Registration::new(
            Transport::Current(callback.clone()),
            request,
            identity,
            level,
        );
        reg.cleanup.push(self.death_link(&callback, &name, key));
        self.with(|inner, env, effects| {
            if let Some(m) = inner.manager(&name) {
                m.put(env, key, reg, effects);
            }
        });
        let signal = self.env.process.add_callback(Arc::new(CancelCurrent {
            service: self.this.clone(),
            provider: name,
            key,
            callback,
        }));
        Ok(Some(signal))
    }

    pub(super) fn register_listener(
        &self,
        caller: Caller,
        a: ilm::RegisterLocationListener<LocationRequest>,
    ) -> Result<()> {
        self.ensure_watchers();
        let identity = self.identity(caller, a.package_name, a.attribution_tag, a.listener_id)?;
        let level = self.client_permission_level(caller)?;
        let request = a.request.ok_or_else(|| null("request"))?;
        let request = self.validate_request(caller, request, &identity)?;
        let name = a.provider.unwrap_or_default();
        let h = handle(a.listener).ok_or_else(|| null("listener"))?;
        self.put_registration(
            caller,
            &name,
            h,
            Transport::Listener,
            request,
            identity,
            level,
        )
    }

    pub(super) fn register_pending_intent(
        &self,
        caller: Caller,
        a: ilm::RegisterLocationPendingIntent<LocationRequest, PendingIntent>,
    ) -> Result<()> {
        self.ensure_watchers();
        let pi = a.pending_intent.ok_or_else(|| null("pendingIntent"))?;
        let h = handle(Some(pi.0)).ok_or_else(|| null("pendingIntent"))?;
        let identity = self.identity(
            caller,
            a.package_name,
            a.attribution_tag,
            Some(format!("PendingIntent@{h}")),
        )?;
        let level = self.client_permission_level(caller)?;
        let request = a.request.ok_or_else(|| null("request"))?;
        if self
            .env
            .change_enabled(BLOCK_PENDING_INTENT_SYSTEM_API_USAGE, identity.uid)
            && (request.low_power
                || request.hidden_from_app_ops
                || request.location_settings_ignored
                || !request.work_source.is_empty())
        {
            return Err(Exception::security(format!(
                "PendingIntent location requests may not use system APIs: {request}"
            )));
        }
        let request = self.validate_request(caller, request, &identity)?;
        let name = a.provider.unwrap_or_default();
        self.put_registration(
            caller,
            &name,
            h,
            Transport::PendingIntent,
            request,
            identity,
            level,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn put_registration(
        &self,
        caller: Caller,
        name: &str,
        h: u32,
        transport: impl FnOnce(Arc<Strong>) -> Transport,
        request: LocationRequest,
        identity: Identity,
        level: i32,
    ) -> Result<()> {
        let exists = self.with(|inner, env, _| visible(inner, env, name, caller).is_some());
        if !exists {
            return Err(does_not_exist(name));
        }
        let strong = Arc::new(self.env.process.strong(h));
        let key = Key::Binder(h);
        let transport = transport(strong.clone());
        let pending_intent = matches!(transport, Transport::PendingIntent(_));
        let mut reg = Registration::new(transport, request, identity, level);
        if pending_intent {
            match self.cancel_listener(&strong, name, key) {
                Some(undo) => reg.cleanup.push(undo),
                // Already cancelled: `addCancelListener` fails and the
                // registration goes at once.
                None => return Ok(()),
            }
        } else {
            reg.cleanup.push(self.death_link(&strong, name, key));
        }
        self.with(|inner, env, effects| {
            if let Some(m) = inner.manager(name) {
                m.put(env, key, reg, effects);
            }
        });
        Ok(())
    }

    /// Removes `key`'s registration from the provider when its client
    /// dies; the returned closure undoes the link.
    fn death_link(&self, strong: &Arc<Strong>, name: &str, key: Key) -> Box<dyn FnOnce() + Send> {
        let this = self.this.clone();
        let provider = name.to_string();
        let fg = self.fg.clone();
        let cookie = self.env.process.link_to_death(
            strong,
            Box::new(move || {
                fg.post(move || {
                    if let Some(service) = this.upgrade() {
                        service.with(|inner, env, effects| {
                            if let Some(m) = inner.manager(&provider) {
                                m.remove(env, key, effects);
                            }
                        });
                    }
                });
            }),
        );
        let process = self.env.process.clone();
        let strong = strong.clone();
        Box::new(move || process.clear_death(&strong, cookie))
    }

    /// `PendingIntent.addCancelListener`: `None` if the intent is already
    /// cancelled.
    fn cancel_listener(
        &self,
        pi: &Arc<Strong>,
        name: &str,
        key: Key,
    ) -> Option<Box<dyn FnOnce() + Send>> {
        use aim_service_aidl::android_app_iactivitymanager as am;
        let receiver = self.env.process.add_callback(Arc::new(CancelReceiver {
            service: self.this.clone(),
            provider: name.into(),
            key,
        }));
        let args = am::RegisterIntentSenderCancelListenerEx {
            sender: Some(pi.binder()),
            receiver: Some(receiver),
        };
        let registered = self
            .env
            .system
            .call(
                "activity",
                am::REGISTER_INTENT_SENDER_CANCEL_LISTENER_EX,
                |p| args.write(p),
                am::read_register_intent_sender_cancel_listener_ex_reply,
            )
            .unwrap_or(false);
        if !registered {
            self.env.process.drop_callback(receiver);
            return None;
        }
        let env = self.env.clone();
        let pi = pi.clone();
        Some(Box::new(move || {
            let args = am::UnregisterIntentSenderCancelListener {
                sender: Some(pi.binder()),
                receiver: Some(receiver),
            };
            let _ = env.system.call(
                "activity",
                am::UNREGISTER_INTENT_SENDER_CANCEL_LISTENER,
                |p| args.write(p),
                am::read_unregister_intent_sender_cancel_listener_reply,
            );
        }))
    }

    /// `unregisterLocationRequest` on every provider.
    pub(super) fn unregister(&self, key: Key) {
        self.with(|inner, env, effects| {
            for m in &mut inner.providers {
                m.remove(env, key, effects);
            }
        });
    }

    pub(super) fn flush(
        &self,
        caller: Caller,
        provider: Option<String>,
        key: Key,
        request_code: i32,
        what: &str,
    ) -> Result<()> {
        let name = provider.unwrap_or_default();
        let this = self.this.clone();
        let provider = name.clone();
        let deferred = move || -> Box<dyn FnOnce() + Send> {
            Box::new(move || {
                let Some(service) = this.upgrade() else {
                    return;
                };
                let s = service.clone();
                service.fg.post(move || {
                    let inner = s.inner.lock().unwrap();
                    if let Some(m) = inner.providers.iter().find(|m| m.name == provider) {
                        m.flush_complete(&s.env, key, request_code);
                    }
                });
            })
        };
        let flushed = self.with(|inner, env, _| {
            visible(inner, env, &name, caller).map(|m| m.flush(env, key, request_code, deferred))
        });
        match flushed {
            None => Err(does_not_exist(&name)),
            Some(false) => Err(Exception::illegal_argument(format!(
                "unregistered {what} cannot be flushed"
            ))),
            Some(true) => Ok(()),
        }
    }

    pub(super) fn get_providers(
        &self,
        caller: Caller,
        criteria: Option<&Criteria>,
        enabled_only: bool,
    ) -> Vec<String> {
        if self.env.permission_level(caller.uid, caller.pid) < PERMISSION_COARSE {
            return Vec::new();
        }
        self.with(|inner, env, effects| {
            let mut names = Vec::new();
            for m in &mut inner.providers {
                if !m.visible_to(env, caller.uid, caller.pid) {
                    continue;
                }
                if enabled_only && !m.is_enabled(env, caller.user_id(), effects) {
                    continue;
                }
                if criteria.is_some_and(|c| !c.met_by(&m.name, m.properties().as_ref())) {
                    continue;
                }
                names.push(m.name.clone());
            }
            names
        })
    }
}
