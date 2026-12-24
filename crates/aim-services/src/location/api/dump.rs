//! `dumpsys location`, as `LocationManagerService.dump` prints it.

use std::io::Write;

use super::*;

/// `IndentingPrintWriter`.
struct Lines {
    text: String,
    indent: usize,
}

impl Lines {
    fn line(&mut self, line: impl std::fmt::Display) {
        for line in line.to_string().lines() {
            self.text += &format!("{:1$}{line}\n", "", self.indent);
        }
    }

    fn section(&mut self, title: &str, f: impl FnOnce(&mut Self)) {
        self.line(title);
        self.indent += 2;
        f(self);
        self.indent -= 2;
    }
}

impl LocationManagerService {
    pub(super) fn dump(&self, call: &mut Call<'_>) {
        let Some((mut out, args)) = crate::dump::output(
            &self.env.process,
            &self.env.system,
            call,
            "LocationManagerService",
        ) else {
            return;
        };
        let mut w = Lines {
            text: String::new(),
            indent: 0,
        };
        self.with(|inner, env, effects| match args.first() {
            Some(name) if inner.index(name).is_some() => {
                let m = inner.manager(name).unwrap();
                w.section("Provider:", |w| provider(w, env, m, effects));
                w.section("Event Log:", |w| events(w, env, Some(name)));
            }
            // GnssMetrics' proto: no GNSS session is measured.
            Some(option) if option == "--gnssmetrics" => {}
            _ => {
                w.section("Location Manager State:", |w| {
                    all(w, env, inner, effects);
                });
            }
        });
        let _ = out.write_all(w.text.as_bytes());
    }
}

fn all(w: &mut Lines, env: &Env, inner: &mut Inner, effects: &mut Effects) {
    w.section("User Info:", |w| users(w, env));
    w.section("Location Settings:", |w| settings(w, env));
    if let Some(package) = &inner.extra_controller {
        let enabled = if inner.extra_controller_enabled {
            "enabled"
        } else {
            "disabled"
        };
        w.line(format!(
            "Location Controller Extra Package: {package} [{enabled}]"
        ));
    }
    w.section("Location Providers:", |w| {
        for m in &mut inner.providers {
            provider(w, env, m, effects);
        }
    });
    w.section("Historical Aggregate Location Provider Data:", |w| {
        for (provider, clients) in env.log.lock().unwrap().totals(env.now_ms()) {
            w.section(&format!("{provider}:"), |w| {
                clients.iter().for_each(|c| w.line(c));
            });
        }
    });
    w.section(
        "Historical Aggregate Gnss Measurement Provider Data:",
        |w| {
            for client in env.log.lock().unwrap().gnss_totals(env.now_ms()) {
                w.line(client);
            }
        },
    );
    if inner.index(GPS).is_some() {
        w.section("GNSS Manager:", |w| {
            let active = gnss_caller_active(inner, env, effects);
            w.line(format!("Capabilities: {}", gnss::capabilities()));
            w.line(format!(
                "GNSS Hardware Model Name: {}",
                gnss::HARDWARE_MODEL_NAME
            ));
            w.section("Status Provider:", |w| {
                listeners(w, &inner.gnss.dump(env, gnss::Kind::Status, &active));
            });
        });
    }
    w.section("Geofence Manager:", |w| {
        listeners(w, &inner.geofences.dump(&geofence_caller_active(env)));
    });
    w.section("Event Log:", |w| events(w, env, None));
}

/// `ListenerMultiplexer.dump`, registered while a listener is active.
fn listeners(w: &mut Lines, listeners: &[(String, bool)]) {
    let active = listeners.iter().any(|(_, active)| *active);
    w.line(format!(
        "service: {}",
        if active { "registered" } else { "unregistered" }
    ));
    registrations(w, listeners);
}

fn registrations(w: &mut Lines, registrations: &[(String, bool)]) {
    if registrations.is_empty() {
        return;
    }
    w.section("listeners:", |w| {
        for (text, active) in registrations {
            w.line(format!(
                "{text}{}",
                if *active { "" } else { " (inactive)" }
            ));
        }
    });
}

/// `SystemUserInfoHelper.dump`.
fn users(w: &mut Lines, env: &Env) {
    let running = env.running_users();
    if running.len() > 1 {
        w.line(format!("running users: u{running:?}"));
    }
    let current = env.current_user();
    let profiles = env
        .system
        .profile_ids(current)
        .unwrap_or_else(|_| vec![current]);
    w.line(format!("current users: u{profiles:?}"));
    for user in profiles {
        if env.share_location_disallowed(user) {
            w.line(format!("  u{user} restricted"));
        }
    }
}

/// `SystemSettingsHelper.dump`.
fn settings(w: &mut Lines, env: &Env) {
    let users = env.running_users();
    match users[..] {
        [user] => w.line(format!("Location Setting: {}", env.location_enabled(user))),
        _ => w.section("Location Setting: ", |w| {
            for user in &users {
                w.line(format!("[u{user}] {}", env.location_enabled(*user)));
            }
        }),
    }
    w.section("Location Allow/Deny Packages:", |w| {
        for &user in &users {
            let (deny, allow) = env.package_lists(user);
            let list = |w: &mut Lines| {
                deny.iter().for_each(|p| w.line(format!("[deny] {p}")));
                allow.iter().for_each(|p| w.line(format!("[allow] {p}")));
            };
            if users.len() == 1 {
                list(w);
            } else if !deny.is_empty() {
                w.section(&format!("user {user}:"), list);
            }
        }
    });
    let throttled = env.background_throttle_package_whitelist();
    if !throttled.is_empty() {
        w.section("Throttling Allow Packages:", |w| {
            throttled.iter().for_each(|p| w.line(p));
        });
    }
    for (title, list) in [
        (
            "Emergency Bypass Allow Packages:",
            env.ignore_settings_allowlist(),
        ),
        ("ADAS Bypass Allow Packages:", env.adas_allowlist()),
    ] {
        if !list.is_empty() {
            w.section(title, |w| w.line(list));
        }
    }
}

/// `LocationProviderManager.dump`.
fn provider(w: &mut Lines, env: &Env, m: &mut ProviderManager, effects: &mut Effects) {
    let mock = if m.is_mock() { " [mock]" } else { "" };
    w.section(&format!("{} provider{mock}:", m.name), |w| {
        w.line(format!("service: {}", m.current_request()));
        let all: Vec<(String, bool)> = m
            .keys()
            .into_iter()
            .filter_map(|key| m.registration(key))
            .map(|r| (r.to_string(), r.is_active()))
            .collect();
        registrations(w, &all);
        let users = env.running_users();
        for &user in &users {
            let last = m.last_location_unsafe(env, user, PERMISSION_FINE, false, i64::MAX);
            let enabled = m.is_enabled(env, user, effects);
            let state = |w: &mut Lines| {
                w.line(format!("last location={}", or_null(last.as_ref())));
                w.line(format!("enabled={enabled}"));
            };
            if users.len() == 1 {
                state(w);
            } else {
                w.section(&format!("user {user}:"), state);
            }
        }
        let state = m.provider_state();
        w.line(format!("allowed={}", state.allowed));
        if let Some(i) = state.identity {
            w.line(format!("identity={i}"));
        }
        if !state.extra_attribution_tags.is_empty() {
            w.line(format!(
                "extra attribution tags={{{}}}",
                state.extra_attribution_tags.join(", ")
            ));
        }
        if let Some(p) = state.properties {
            w.line(format!("properties={p}"));
        }
        match (&m.mock, &m.real) {
            (Some(mock), _) => w.line(format!(
                "last mock location={}",
                or_null(mock.location.as_ref())
            )),
            (None, Some(real)) => w.line(real.dump()),
            (None, None) => {}
        }
    });
}

fn events(w: &mut Lines, env: &Env, provider: Option<&str>) {
    let epoch_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64);
    let lines = env
        .log
        .lock()
        .unwrap()
        .lines(provider, epoch_ms - env.now_ms());
    lines.iter().for_each(|l| w.line(l));
}

fn or_null(location: Option<&Location>) -> String {
    location.map_or_else(|| "null".into(), Location::to_string)
}
