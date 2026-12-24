//! Registrations and what changes their activity.

use super::*;
use crate::location::env::client_flags;

impl ProviderManager {
    /// `setRealProvider`.
    pub fn set_real(&mut self, env: &Env, real: Arc<dyn RealProvider>, effects: &mut Effects) {
        if self.mock.is_none() {
            real.set_request(&self.current_request);
        }
        self.real = Some(real);
        self.on_state_changed(env, effects);
    }

    /// `setMockProviderAllowed`.
    pub fn set_mock_allowed(&mut self, env: &Env, allowed: bool, effects: &mut Effects) {
        if let Some(m) = &mut self.mock {
            m.state.allowed = allowed;
        }
        self.on_state_changed(env, effects);
    }

    // ---- registrations (ListenerMultiplexer) ----

    /// `putRegistration`: adds (or replaces) `key`'s registration. As the
    /// original's `onRegister`, an expired registration goes (a
    /// current-location request gets null) and a location client hears
    /// at once of a disabled provider, before it can become active; a
    /// current-location request that does not become active fails.
    pub fn put(&mut self, env: &Env, key: Key, mut reg: Registration, effects: &mut Effects) {
        if let Some(mut old) = self.registrations.remove(&key) {
            old.registered = false;
            self.set_active(env, &mut old, false);
            env.log_provider(
                &self.name,
                ProviderEvent::Unregistered(old.identity.clone()),
            );
            reg.last_delivered = old.last_delivered.take();
            for undo in old.cleanup.drain(..) {
                undo();
            }
        }
        reg.registered = true;
        env.log_provider(
            &self.name,
            ProviderEvent::Registered(reg.identity.clone(), reg.base.clone()),
        );
        reg.permitted = env.has_location_permissions(reg.permission_level, &reg.identity);
        reg.foreground = env.foreground(reg.identity.uid);
        reg.request = self.provider_location_request(env, &reg);
        if reg.foreground {
            self.log_change(env, &reg.identity, Change::Foreground(true));
        }
        let now = env.now_ms();
        reg.expiration_ms = reg.request.expiration_realtime_ms(now);
        let (current, expired, user) = (
            reg.is_current(),
            reg.expiration_ms <= now,
            reg.identity.user_id(),
        );
        self.registrations.insert(key, reg);
        if expired {
            if current {
                self.deliver_current(env, key, None, effects);
            } else {
                self.remove(env, key, effects);
            }
            return;
        }
        if !current && !self.is_enabled(env, user, effects) {
            let reg = &self.registrations[&key];
            if !deliver_enabled(env, &self.name, reg, false) {
                self.remove(env, key, effects);
                return;
            }
        }
        self.update_one(env, key, effects);
        if current && self.registrations.get(&key).is_some_and(|r| !r.active) {
            self.deliver_current(env, key, None, effects);
        }
    }

    /// When a registration's expiration is due, if ever.
    pub fn expiration(&self, key: Key) -> Option<i64> {
        self.registrations
            .get(&key)
            .map(|r| r.expiration_ms)
            .filter(|&e| e < i64::MAX)
    }

    /// When a registration expires (its alarm).
    pub fn expire(&mut self, env: &Env, key: Key, effects: &mut Effects) {
        let Some(reg) = self.registrations.get(&key) else {
            return;
        };
        if reg.expiration_ms > env.now_ms() {
            return;
        }
        if reg.is_current() {
            self.deliver_current(env, key, None, effects);
        } else {
            self.remove(env, key, effects);
        }
    }

    /// `removeRegistration`.
    pub fn remove(&mut self, env: &Env, key: Key, effects: &mut Effects) {
        let _ = effects;
        if let Some(mut reg) = self.registrations.remove(&key) {
            reg.registered = false;
            self.set_active(env, &mut reg, false);
            env.log_provider(
                &self.name,
                ProviderEvent::Unregistered(reg.identity.clone()),
            );
            for undo in reg.cleanup.drain(..) {
                undo();
            }
        }
    }

    pub fn registration(&self, key: Key) -> Option<&Registration> {
        self.registrations.get(&key)
    }

    pub fn keys(&self) -> Vec<Key> {
        self.registrations.keys().copied().collect()
    }

    /// `updateRegistrations(predicate)`: re-evaluates each registration
    /// the predicate selects.
    pub fn update_registrations(
        &mut self,
        env: &Env,
        effects: &mut Effects,
        select: impl Fn(&Registration) -> bool,
    ) {
        let keys: Vec<Key> = self
            .registrations
            .iter()
            .filter(|(_, r)| select(r))
            .map(|(k, _)| *k)
            .collect();
        for key in keys {
            self.update_one(env, key, effects);
        }
    }

    /// `onRegistrationActiveChanged`, after the registration's inputs were
    /// recomputed (`onProviderLocationRequestChanged`, permissions,
    /// foreground).
    pub fn update_one(&mut self, env: &Env, key: Key, effects: &mut Effects) {
        let Some(mut reg) = self.registrations.remove(&key) else {
            return;
        };
        let new_request = self.provider_location_request(env, &reg);
        if new_request != reg.request {
            reg.request = new_request;
        }
        let active = reg.registered && self.is_active(env, &reg, effects);
        let became = self.set_active(env, &mut reg, active);
        let current = reg.is_current();
        self.registrations.insert(key, reg);
        self.high_power_changed(env, key);
        match became {
            Some(true) => self.on_became_active(env, key, effects),
            // A current-location request that goes inactive fails at once.
            Some(false) if current => self.deliver_current(env, key, None, effects),
            _ => {}
        }
    }

    /// `onLocationPermissionsChanged` of the registrations `select`
    /// picks: their permission asked again.
    pub fn permissions_changed(
        &mut self,
        env: &Env,
        effects: &mut Effects,
        select: impl Fn(&Identity) -> bool,
    ) {
        for key in self.keys() {
            let reg = self.registrations.get_mut(&key).unwrap();
            if select(&reg.identity) {
                reg.permitted = env.has_location_permissions(reg.permission_level, &reg.identity);
                self.update_one(env, key, effects);
            }
        }
    }

    /// `onForegroundChanged(uid, foreground)`.
    pub fn foreground_changed(
        &mut self,
        env: &Env,
        effects: &mut Effects,
        uid: i32,
        foreground: bool,
    ) {
        for key in self.keys() {
            let reg = self.registrations.get_mut(&key).unwrap();
            if reg.identity.uid == uid && reg.foreground != foreground {
                reg.foreground = foreground;
                let identity = reg.identity.clone();
                self.log_change(env, &identity, Change::Foreground(foreground));
                self.update_one(env, key, effects);
            }
        }
    }

    /// Sets the active state; `Some(new)` if it changed. Starts and
    /// finishes the monitoring app ops as the original does.
    fn set_active(&mut self, env: &Env, reg: &mut Registration, active: bool) -> Option<bool> {
        if reg.active == active {
            return None;
        }
        reg.active = active;
        self.log_change(env, &reg.identity, Change::Active(active));
        if active {
            if !reg.request.hidden_from_app_ops {
                env.start_op(OP_MONITOR_LOCATION, &reg.identity);
            }
        } else {
            let hp = reg.high_power;
            if hp {
                reg.high_power = false;
                if !reg.request.hidden_from_app_ops {
                    env.finish_op(OP_MONITOR_HIGH_POWER_LOCATION, &reg.identity);
                }
            }
            if !reg.request.hidden_from_app_ops {
                env.finish_op(OP_MONITOR_LOCATION, &reg.identity);
            }
        }
        Some(active)
    }

    fn log_change(&self, env: &Env, identity: &Identity, change: Change) {
        env.log
            .lock()
            .unwrap()
            .change(env.now_ms(), &self.name, identity, change);
    }
}

impl std::fmt::Display for Registration {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let flags = client_flags(self.foreground, self.permitted);
        write!(f, "{}{flags}", self.identity)?;
        if self.permission_level == PERMISSION_COARSE {
            write!(f, " (COARSE)")?;
        }
        write!(f, " {}", self.request)
    }
}
