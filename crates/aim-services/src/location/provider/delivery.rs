//! Handing locations to registrations.

use super::*;

impl ProviderManager {
    // ---- last locations ----

    /// `getLastLocationUnsafe`: always the fine location.
    pub fn last_location_unsafe(
        &self,
        env: &Env,
        user: i32,
        level: i32,
        bypass: bool,
        max_age_ms: i64,
    ) -> Option<Location> {
        if user == crate::location::env::USER_ALL {
            let mut best: Option<Location> = None;
            for u in env.running_users() {
                if let Some(next) = self.last_location_unsafe(env, u, level, bypass, max_age_ms)
                    && best
                        .as_ref()
                        .is_none_or(|b| next.elapsed_realtime_ns > b.elapsed_realtime_ns)
                {
                    best = Some(next);
                }
            }
            return best;
        }
        let user = if user == crate::location::env::USER_CURRENT {
            env.current_user()
        } else {
            user
        };
        let location = self.last.get(&user)?.get(level, bypass)?.clone();
        (location.age_ms(env.now_ms()) <= max_age_ms).then_some(location)
    }

    /// `setLastLocation(location, userId)`.
    fn set_last_location(&mut self, env: &Env, l: &Location, user: i32, effects: &mut Effects) {
        if user == crate::location::env::USER_ALL {
            for u in env.running_users() {
                self.set_last_location(env, l, u, effects);
            }
            return;
        }
        let enabled = self.is_enabled(env, user, effects);
        let last = self.last.entry(user).or_default();
        if enabled {
            last.set(l);
        }
        last.set_bypass(l);
    }

    /// `injectLastLocation`.
    pub fn inject_last_location(
        &mut self,
        env: &Env,
        l: &Location,
        user: i32,
        effects: &mut Effects,
    ) {
        if self
            .last_location_unsafe(env, user, PERMISSION_FINE, false, i64::MAX)
            .is_none()
        {
            self.set_last_location(env, l, user, effects);
        }
    }

    /// `getLastLocation(request, identity, permissionLevel)`, the app op
    /// noted.
    pub fn get_last_location(
        &mut self,
        env: &Env,
        request: &LastLocationRequest,
        identity: &Identity,
        level: i32,
        effects: &mut Effects,
    ) -> Option<Location> {
        let mut request = request.clone();
        if request.location_settings_ignored
            && !env
                .ignore_settings_allowlist()
                .contains(&identity.package, identity.attribution_tag.as_deref())
            && !env.is_provider(None, identity)
        {
            request.location_settings_ignored = false;
        }
        request.adas_gnss_bypass = false;
        if !self.caller_active(env, request.is_bypass(), identity, effects) {
            return None;
        }
        let fine = self.last_location_unsafe(
            env,
            identity.user_id(),
            level,
            request.is_bypass(),
            i64::MAX,
        )?;
        let location = self.permitted(env, fine, level);
        if !env.note_op_no_throw(as_app_op(level), identity) {
            return None;
        }
        Some(location)
    }

    /// `getPermittedLocation`.
    pub(super) fn permitted(&mut self, env: &Env, fine: Location, level: i32) -> Location {
        if level == PERMISSION_COARSE {
            self.fudger
                .coarse(&fine, env.now_ms(), self.density.as_deref())
        } else {
            fine
        }
    }

    // ---- reports ----

    /// `onReportLocation`: the provider (or, for the passive provider,
    /// another provider) reported `locations`. Returns what the passive
    /// provider gets.
    pub fn on_report_location(
        &mut self,
        env: &Env,
        locations: Vec<Location>,
        effects: &mut Effects,
    ) -> Option<Vec<Location>> {
        let mut processed = locations;
        if self.feeds_passive {
            // `processReportedLocation`: validated; the MSL altitude the
            // original adds needs its altitude assets (#?), not here.
            let now_ns = env.now_ns();
            let mut previous = 0;
            for l in &mut processed {
                if let Err(e) = l.validate(previous, now_ns) {
                    eprintln!(
                        "location: {} provider: dropping invalid locations: {e}",
                        self.name
                    );
                    return None;
                }
                previous = l.elapsed_realtime_ns;
            }
            env.log_provider(&self.name, ProviderEvent::Received(processed.len()));
        }
        let last = processed.last()?.clone();
        self.set_last_location(env, &last, crate::location::env::USER_ALL, effects);
        for key in self.keys() {
            if self.registrations.get(&key).is_some_and(|r| r.active) {
                if self.registrations[&key].is_current() {
                    self.deliver_current(env, key, Some(processed.clone()), effects);
                } else {
                    self.deliver_location(env, key, processed.clone(), effects);
                }
            }
        }
        self.feeds_passive.then_some(processed)
    }

    /// `LocationRegistration.acceptLocationChange` and its delivery.
    pub(super) fn deliver_location(
        &mut self,
        env: &Env,
        key: Key,
        fine: Vec<Location>,
        effects: &mut Effects,
    ) {
        let now = env.now_ms();
        let Some(reg) = self.registrations.get(&key) else {
            return;
        };
        if now >= reg.expiration_ms {
            self.remove(env, key, effects);
            return;
        }
        let level = reg.permission_level;
        let permitted: Vec<Location> = fine
            .into_iter()
            .map(|l| self.permitted(env, l, level))
            .collect();
        let reg = &self.registrations[&key];
        let mut previous = reg.last_delivered.clone();
        let jitter = ((FASTEST_INTERVAL_JITTER_PERCENTAGE * reg.request.interval_ms as f64) as i64)
            .min(MAX_FASTEST_INTERVAL_JITTER_MS);
        let min_interval = reg.request.min_update_interval_ms();
        let min_distance = reg.request.min_update_distance_m as f64;
        let mut result = Vec::new();
        for l in permitted {
            if l.latitude.is_nan()
                || !(-90.0..=90.0).contains(&l.latitude)
                || l.longitude.is_nan()
                || !(-180.0..=180.0).contains(&l.longitude)
            {
                continue;
            }
            if let Some(prev) = &previous {
                let delta = l.elapsed_realtime_ms() - prev.elapsed_realtime_ms();
                if delta < min_interval - jitter {
                    continue;
                }
                if min_distance > 0.0 && l.distance_to(prev) as f64 <= min_distance {
                    continue;
                }
            }
            previous = Some(l.clone());
            result.push(l);
        }
        if result.is_empty() {
            return;
        }
        if !env.note_op_no_throw(as_app_op(level), &reg.identity) {
            return;
        }
        let reg = self.registrations.get_mut(&key).unwrap();
        reg.last_delivered = result.last().cloned();
        let ok = match &reg.transport {
            Transport::Listener(l) => send_locations(l, &result),
            Transport::PendingIntent(pi) => env.send_locations_intent(pi, &result),
            Transport::Internal(f) => {
                effects
                    .internal
                    .push((f.clone(), result.last().unwrap().clone()));
                true
            }
            Transport::Current(_) => unreachable!("delivered by deliver_current"),
        };
        if !ok {
            self.remove(env, key, effects);
            return;
        }
        let reg = self.registrations.get_mut(&key).unwrap();
        env.log_provider(
            &self.name,
            ProviderEvent::Delivered(result.len(), reg.identity.clone()),
        );
        reg.delivered += 1;
        if reg.delivered >= reg.request.max_updates {
            self.remove(env, key, effects);
        }
    }

    /// `GetCurrentLocationListenerRegistration.acceptLocationChange` and
    /// its delivery: one location or null, then it goes.
    pub fn deliver_current(
        &mut self,
        env: &Env,
        key: Key,
        fine: Option<Vec<Location>>,
        effects: &mut Effects,
    ) {
        let now = env.now_ms();
        let Some(reg) = self.registrations.get(&key) else {
            return;
        };
        let mut fine = fine.and_then(|v| v.last().cloned());
        if now >= reg.expiration_ms {
            fine = None;
        }
        let level = reg.permission_level;
        let identity = reg.identity.clone();
        if fine.is_some() && !env.note_op_no_throw(as_app_op(level), &identity) {
            fine = None;
        }
        let location = fine.map(|l| self.permitted(env, l, level));
        if let Some(Transport::Current(cb)) = self.registrations.get(&key).map(|r| &r.transport) {
            let mut data = Parcel::new();
            location_callback::OnLocation {
                location: location.clone(),
            }
            .write(&mut data);
            if cb
                .transact(location_callback::ON_LOCATION, &data, true)
                .is_ok()
            {
                let delivered = usize::from(location.is_some());
                env.log_provider(&self.name, ProviderEvent::Delivered(delivered, identity));
            }
        }
        self.remove(env, key, effects);
    }

    /// `Registration.flush`: false if `key` is not registered. The flush
    /// completes once the provider in use has sent what it queued: at
    /// once for a test provider or one that queues nothing, else when
    /// `deferred` runs (not under the service's lock).
    pub fn flush(
        &self,
        env: &Env,
        key: Key,
        request_code: i32,
        deferred: impl FnOnce() -> Box<dyn FnOnce() + Send>,
    ) -> bool {
        if !self.registrations.contains_key(&key) {
            return false;
        }
        match &self.real {
            Some(real) if self.mock.is_none() && real.defers_flush() => real.flush(deferred()),
            _ => self.flush_complete(env, key, request_code),
        }
        true
    }

    /// `deliverOnFlushComplete(requestCode)` to `key`'s client, if still
    /// registered.
    pub fn flush_complete(&self, env: &Env, key: Key, request_code: i32) {
        let Some(reg) = self.registrations.get(&key) else {
            return;
        };
        match &reg.transport {
            Transport::Listener(l) => {
                let mut data = Parcel::new();
                location_listener::OnFlushComplete { request_code }.write(&mut data);
                let _ = l.transact(location_listener::ON_FLUSH_COMPLETE, &data, true);
            }
            Transport::PendingIntent(pi) => {
                env.send_intent(
                    pi,
                    &Intent {
                        action: None,
                        flags: 0,
                        extras: vec![(KEY_FLUSH_COMPLETE, Value::Int(request_code))],
                    },
                );
            }
            Transport::Current(_) | Transport::Internal(_) => {}
        }
    }
}

/// `ILocationListener.onLocationChanged(locations, null)`, one-way; false
/// if the client is gone.
fn send_locations(listener: &Strong, locations: &[Location]) -> bool {
    use aim_service_aidl::WriteParcelable;
    let mut data = Parcel::new();
    data.write_interface_token(location_listener::DESCRIPTOR);
    // `writeTypedList`: the size, then each non-null with a 1 before it.
    data.write_i32(locations.len() as i32);
    for l in locations {
        data.write_i32(1);
        l.write_to(&mut data);
    }
    data.write_binder(None); // no completion callback
    listener
        .transact(location_listener::ON_LOCATION_CHANGED, &data, true)
        .is_ok()
}

/// `deliverOnProviderEnabledChanged`; false if the client is gone.
pub(super) fn deliver_enabled(
    env: &Env,
    provider: &str,
    reg: &Registration,
    enabled: bool,
) -> bool {
    match &reg.transport {
        Transport::Listener(l) => {
            let mut data = Parcel::new();
            location_listener::OnProviderEnabledChanged {
                provider: Some(provider.into()),
                enabled,
            }
            .write(&mut data);
            l.transact(location_listener::ON_PROVIDER_ENABLED_CHANGED, &data, true)
                .is_ok()
        }
        Transport::PendingIntent(pi) => env.send_intent(
            pi,
            &Intent {
                action: None,
                flags: 0,
                extras: vec![(KEY_PROVIDER_ENABLED, Value::Bool(enabled))],
            },
        ),
        Transport::Current(_) | Transport::Internal(_) => true,
    }
}
