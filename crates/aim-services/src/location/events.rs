//! What the service does when settings, users, power or packages change.

use super::*;

impl LocationManagerService {
    /// `calculateAppOpsLocationSourceTags(uid)` of `uids` (every provider's
    /// with none), told to the location package tags listener.
    pub(super) fn push_package_tags(&self, uids: Option<Vec<i32>>) {
        let Some(bridge) = self.bridge.lock().unwrap().clone() else {
            return;
        };
        let tags: Vec<(i32, parcels::PackageTagsList)> = {
            let inner = self.inner.lock().unwrap();
            let states: Vec<ProviderState> =
                inner.providers.iter().map(|m| m.provider_state()).collect();
            let uids = uids.unwrap_or_else(|| {
                let mut all: Vec<i32> = states
                    .iter()
                    .filter_map(|s| s.identity.as_ref().map(|i| i.uid))
                    .collect();
                all.sort_unstable();
                all.dedup();
                all
            });
            uids.into_iter()
                .map(|uid| {
                    let mut list = parcels::PackageTagsList::default();
                    for state in &states {
                        let Some(i) = state.identity.as_ref().filter(|i| i.uid == uid) else {
                            continue;
                        };
                        for tag in &state.extra_attribution_tags {
                            list.add(&i.package, Some(tag));
                        }
                        if state.extra_attribution_tags.is_empty() || i.attribution_tag.is_some() {
                            list.add(&i.package, i.attribution_tag.as_deref());
                        }
                    }
                    (uid, list)
                })
                .collect()
        };
        for (uid, list) in tags {
            bridge.set_location_package_tags(uid, &list);
        }
    }

    /// An observed setting changed for `user`.
    pub(super) fn on_setting_changed(&self, setting: bridge::Setting, user: i32) {
        match setting {
            bridge::Setting::LocationMode => self.on_location_mode_changed(user),
            bridge::Setting::BackgroundThrottle => self.with(|inner, env, effects| {
                for m in &mut inner.providers {
                    m.update_registrations(env, effects, |_| true);
                }
            }),
            bridge::Setting::PackageDenylist => self.with(|inner, env, effects| {
                for m in &mut inner.providers {
                    m.update_registrations(env, effects, |r| r.identity.user_id() == user);
                }
                update_geofences(inner, env, effects, self);
            }),
            bridge::Setting::LocationConfig => {
                self.refresh_app_ops_restrictions(env::USER_ALL);
                self.with(|inner, env, effects| {
                    for m in &mut inner.providers {
                        m.update_registrations(env, effects, |_| true);
                    }
                });
            }
        }
    }

    /// `onUserStarted`.
    pub(super) fn on_user_started(&self, user: i32) {
        if let Some(users) = &mut *self.env.users.lock().unwrap()
            && !users.running.contains(&user)
        {
            users.running.push(user);
        }
        self.with(|inner, env, effects| {
            for m in &mut inner.providers {
                m.on_user_started(env, user, effects);
            }
        });
        self.refresh_app_ops_restrictions(user);
    }

    /// `onUserStopped`.
    pub(super) fn on_user_stopped(&self, user: i32) {
        if let Some(users) = &mut *self.env.users.lock().unwrap() {
            users.running.retain(|&u| u != user);
        }
        let mut inner = self.inner.lock().unwrap();
        for m in &mut inner.providers {
            m.on_user_stopped(user);
        }
    }

    /// `onCurrentUserChanged`: the registrations of both users' profiles
    /// are evaluated again.
    pub(super) fn on_user_switching(&self, from: i32, to: i32) {
        if let Some(users) = &mut *self.env.users.lock().unwrap() {
            users.current = to;
        }
        self.env.log(Event::UserSwitched { from, to });
        let mut profiles = Vec::new();
        for user in [from, to] {
            profiles.extend(
                self.env
                    .system
                    .profile_ids(user)
                    .unwrap_or_else(|_| vec![user]),
            );
        }
        self.with(|inner, env, effects| {
            for m in &mut inner.providers {
                m.update_registrations(env, effects, |r| profiles.contains(&r.identity.user_id()));
            }
            update_geofences(inner, env, effects, self);
        });
    }

    /// The user visibility listener.
    pub(super) fn on_user_visibility_changed(&self, user: i32, visible: bool) {
        if let Some(users) = &mut *self.env.users.lock().unwrap() {
            users.visible.insert(user, visible);
        }
        self.env.log(Event::UserVisibility { user, visible });
        self.with(|inner, env, effects| {
            for m in &mut inner.providers {
                m.update_registrations(env, effects, |r| r.identity.user_id() == user);
            }
            update_geofences(inner, env, effects, self);
        });
    }

    /// The location power save mode, or the screen's interactive state,
    /// changed.
    pub(super) fn on_power_state(&self, mode: Option<i32>, interactive: Option<bool>) {
        let power = {
            let mut power = self.env.power.lock().unwrap();
            if let Some(mode) = mode {
                if mode != power.mode {
                    self.env.log(Event::PowerSaveMode(mode));
                }
                power.mode = mode;
            }
            if let Some(i) = interactive {
                power.interactive = i;
            }
            *power
        };
        let screen_matters = match power.mode {
            env::LOCATION_MODE_GPS_DISABLED_WHEN_SCREEN_OFF => Some(GPS),
            env::LOCATION_MODE_THROTTLE_REQUESTS_WHEN_SCREEN_OFF
            | env::LOCATION_MODE_ALL_DISABLED_WHEN_SCREEN_OFF => None,
            _ if mode.is_none() => return,
            _ => None,
        };
        self.with(|inner, env, effects| {
            for m in &mut inner.providers {
                if mode.is_some() || screen_matters.is_none_or(|n| n == m.name) {
                    m.update_registrations(env, effects, |_| true);
                }
            }
        });
    }

    /// `isResetableForPackage(packageName)`: whether the package has a
    /// registration or a GNSS listener.
    pub(super) fn is_resetable(&self, package: &str) -> bool {
        let inner = self.inner.lock().unwrap();
        inner.providers.iter().any(|m| {
            m.keys().into_iter().any(|k| {
                m.registration(k)
                    .is_some_and(|r| r.identity.package == package)
            })
        }) || inner.gnss.has_package(package)
    }

    /// `onPackageReset(packageName)`.
    pub(super) fn on_package_reset(&self, package: &str) {
        self.with(|inner, env, effects| {
            for m in &mut inner.providers {
                m.package_reset(env, package, effects);
            }
            inner.gnss.package_reset(env, package);
        });
    }

    /// Registers the service's listeners once the system can take them
    /// (the original's helpers register at `onSystemReady`).
    pub(super) fn ensure_watchers(&self) {
        if self.watching.load(Ordering::Acquire) {
            return;
        }
        if let Some(this) = self.this.upgrade()
            && watch::register(&this)
        {
            self.watching.store(true, Ordering::Release);
        }
    }

    /// `onAppForegroundChanged(uid, foreground)`.
    pub(super) fn on_foreground_changed(&self, uid: i32, foreground: bool) {
        self.with(|inner, env, effects| {
            for m in &mut inner.providers {
                m.foreground_changed(env, effects, uid, foreground);
            }
        });
    }

    /// `onLocationPermissionsChanged(uid)` or `(packageName)` (every
    /// package when none is named).
    pub(super) fn on_permissions_changed(&self, uid: Option<i32>, package: Option<String>) {
        self.with(|inner, env, effects| {
            let select = |i: &Identity| match (uid, &package) {
                (Some(uid), _) => i.uid == uid,
                (None, Some(p)) => &i.package == p,
                (None, None) => true,
            };
            for m in &mut inner.providers {
                m.permissions_changed(env, effects, select);
            }
            update_geofences(inner, env, effects, self);
        });
    }
}
