//! What happened to the providers and their clients (`LocationEventLog`):
//! the last events and, per provider and client, how long and how often
//! it asked, for `dumpsys location`.

use std::collections::{BTreeMap, VecDeque};
use std::fmt::{Display, Formatter};

use super::env::{self, Identity};
use super::parcels::{GnssMeasurementRequest, LocationRequest, PASSIVE_INTERVAL, ProviderRequest};
use crate::java;

/// `LocationEventLog.getLogSize` and `getLocationsLogSize`.
const EVENTS: usize = 300;
const LOCATION_EVENTS: usize = 200;

pub enum Event {
    UserSwitched {
        from: i32,
        to: i32,
    },
    UserVisibility {
        user: i32,
        visible: bool,
    },
    LocationEnabled {
        user: i32,
        enabled: bool,
    },
    PowerSaveMode(i32),
    Provider {
        provider: String,
        event: ProviderEvent,
    },
    GnssRegistered(Identity, GnssMeasurementRequest),
    GnssUnregistered(Identity),
}

pub enum ProviderEvent {
    Enabled { user: i32, enabled: bool },
    Mocked(bool),
    Registered(Identity, LocationRequest),
    Unregistered(Identity),
    Request(ProviderRequest),
    Received(usize),
    Delivered(usize, Identity),
}

impl Display for Event {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        let on = |on: &bool| if *on { "enabled" } else { "disabled" };
        match self {
            Event::UserSwitched { from, to } => {
                write!(f, "current user switched from u{from} to u{to}")
            }
            Event::UserVisibility { user, visible } => {
                let visible = if *visible { "visible" } else { "invisible" };
                write!(f, "[u{user}] {visible}")
            }
            Event::LocationEnabled { user, enabled } => {
                write!(f, "location [u{user}] {}", on(enabled))
            }
            Event::PowerSaveMode(mode) => {
                let mode = match *mode {
                    env::LOCATION_MODE_NO_CHANGE => "NO_CHANGE",
                    env::LOCATION_MODE_GPS_DISABLED_WHEN_SCREEN_OFF => {
                        "GPS_DISABLED_WHEN_SCREEN_OFF"
                    }
                    env::LOCATION_MODE_ALL_DISABLED_WHEN_SCREEN_OFF => {
                        "ALL_DISABLED_WHEN_SCREEN_OFF"
                    }
                    env::LOCATION_MODE_FOREGROUND_ONLY => "FOREGROUND_ONLY",
                    env::LOCATION_MODE_THROTTLE_REQUESTS_WHEN_SCREEN_OFF => {
                        "THROTTLE_REQUESTS_WHEN_SCREEN_OFF"
                    }
                    _ => "UNKNOWN",
                };
                write!(f, "location power save mode changed to {mode}")
            }
            Event::Provider { provider, event } => {
                write!(f, "{provider} provider ")?;
                match event {
                    ProviderEvent::Enabled { user, enabled } => {
                        write!(f, "[u{user}] {}", on(enabled))
                    }
                    ProviderEvent::Mocked(true) => write!(f, "added mock provider override"),
                    ProviderEvent::Mocked(false) => write!(f, "removed mock provider override"),
                    ProviderEvent::Registered(i, r) => write!(f, "+registration {i} -> {r}"),
                    ProviderEvent::Unregistered(i) => write!(f, "-registration {i}"),
                    ProviderEvent::Request(r) => write!(f, "request = {r}"),
                    ProviderEvent::Received(n) => write!(f, "received location[{n}]"),
                    ProviderEvent::Delivered(n, i) => write!(f, "delivered location[{n}] to {i}"),
                }
            }
            Event::GnssRegistered(i, r) => write!(f, "gnss measurements +registration {i} -> {r}"),
            Event::GnssUnregistered(i) => write!(f, "gnss measurements -registration {i}"),
        }
    }
}

/// How many of a client's requests are in a state, and for how long there
/// was one.
#[derive(Clone, Default)]
struct Span {
    count: i32,
    total_ms: i64,
    since_ms: i64,
}

impl Span {
    fn enter(&mut self, now: i64) {
        if self.count == 0 {
            self.since_ms = now;
        }
        self.count += 1;
    }

    fn leave(&mut self, now: i64, count: i32) {
        self.total_ms = self.total(now);
        self.since_ms = now;
        self.count = count;
    }

    fn total(&self, now: i64) -> i64 {
        self.total_ms
            + if self.count > 0 {
                now - self.since_ms
            } else {
                0
            }
    }
}

/// The shortest and the longest interval asked for.
#[derive(Clone)]
struct Intervals(i64, i64);

impl Default for Intervals {
    fn default() -> Self {
        Self(i64::MAX, 0)
    }
}

impl Intervals {
    fn add(&mut self, ms: i64) {
        self.0 = self.0.min(ms);
        self.1 = self.1.max(ms);
    }

    fn text(&self, passive: i64) -> String {
        let one = |ms: i64| {
            if ms == passive {
                "passive".into()
            } else {
                format!("{}s", ms / 1000)
            }
        };
        format!("{}/{}", one(self.0), one(self.1))
    }
}

/// `AggregateStats`.
#[derive(Clone, Default)]
struct Stats {
    intervals: Intervals,
    added: Span,
    active: Span,
    foreground: Span,
    delivered: u32,
}

impl Stats {
    fn text(&self, now: i64) -> String {
        format!(
            "min/max interval = {}, total/active/foreground duration = {}/{}/{}, locations = {}",
            self.intervals.text(PASSIVE_INTERVAL),
            java::duration(self.added.total(now)),
            java::duration(self.active.total(now)),
            java::duration(self.foreground.total(now)),
            self.delivered
        )
    }
}

/// `GnssMeasurementAggregateStats`, of which no measurement was ever
/// delivered.
#[derive(Clone, Default)]
struct GnssStats {
    intervals: Intervals,
    added: Span,
    full_tracking: bool,
    duty_cycling: bool,
}

impl GnssStats {
    fn text(&self, now: i64) -> String {
        let mode = match (self.full_tracking, self.duty_cycling) {
            (true, true) => "mixed tracking mode",
            (true, false) => "always full-tracking",
            _ => "always duty-cycling",
        };
        format!(
            "min/max interval = {}, total duration = {}, tracking mode = {mode}, GNSS measurement \
             events = 0",
            self.intervals
                .text(i64::from(GnssMeasurementRequest::PASSIVE_INTERVAL)),
            java::duration(self.added.total(now))
        )
    }
}

/// `CallerIdentity.forAggregation`: a client without its process.
type Client = (i32, String, Option<String>);

fn client(i: &Identity) -> Client {
    (i.uid, i.package.clone(), i.attribution_tag.clone())
}

/// What a client's request did.
pub enum Change {
    Active(bool),
    Foreground(bool),
}

#[derive(Default)]
pub struct EventLog {
    events: VecDeque<(i64, Event)>,
    /// Received and delivered locations, kept apart: there are many.
    locations: VecDeque<(i64, Event)>,
    stats: BTreeMap<String, BTreeMap<Client, Stats>>,
    gnss_stats: BTreeMap<Client, GnssStats>,
}

fn push(log: &mut VecDeque<(i64, Event)>, size: usize, now: i64, event: Event) {
    if log.len() == size {
        log.pop_front();
    }
    log.push_back((now, event));
}

impl EventLog {
    pub fn add(&mut self, now: i64, event: Event) {
        match &event {
            Event::Provider { provider, event } => match event {
                ProviderEvent::Registered(i, r) => {
                    let s = self.stats(provider, i);
                    s.added.enter(now);
                    s.intervals.add(r.interval_ms);
                }
                ProviderEvent::Unregistered(i) => {
                    let s = self.stats(provider, i);
                    let left = s.added.count - 1;
                    s.added.leave(now, left);
                    s.active.leave(now, left.min(s.active.count));
                    s.foreground.leave(now, left.min(s.foreground.count));
                }
                ProviderEvent::Delivered(_, i) => self.stats(provider, i).delivered += 1,
                _ => {}
            },
            Event::GnssRegistered(i, r) => {
                let s = self.gnss_stats.entry(client(i)).or_default();
                s.added.enter(now);
                s.intervals.add(i64::from(r.interval_ms));
                s.full_tracking |= r.full_tracking;
                s.duty_cycling |= !r.full_tracking;
            }
            Event::GnssUnregistered(i) => {
                let s = self.gnss_stats.entry(client(i)).or_default();
                let left = s.added.count - 1;
                s.added.leave(now, left);
            }
            _ => {}
        }
        match &event {
            Event::Provider {
                event: ProviderEvent::Received(_) | ProviderEvent::Delivered(..),
                ..
            } => push(&mut self.locations, LOCATION_EVENTS, now, event),
            _ => push(&mut self.events, EVENTS, now, event),
        }
    }

    /// A registered client's request changed; only its totals say so.
    pub fn change(&mut self, now: i64, provider: &str, identity: &Identity, change: Change) {
        let s = self.stats(provider, identity);
        let (span, on) = match change {
            Change::Active(on) => (&mut s.active, on),
            Change::Foreground(on) => (&mut s.foreground, on),
        };
        if on {
            span.enter(now);
        } else {
            let left = span.count - 1;
            span.leave(now, left);
        }
    }

    fn stats(&mut self, provider: &str, identity: &Identity) -> &mut Stats {
        if !self.stats.contains_key(provider) {
            self.stats.insert(provider.into(), BTreeMap::new());
        }
        let clients = self.stats.get_mut(provider).unwrap();
        clients.entry(client(identity)).or_default()
    }

    /// The events in order, those of `provider` only if one is named, at
    /// their times of day; `epoch_ms` is the wall clock's lead over `now`'s.
    pub fn lines(&self, provider: Option<&str>, epoch_ms: i64) -> Vec<String> {
        let mut all: Vec<&(i64, Event)> = self.events.iter().chain(&self.locations).collect();
        all.sort_by_key(|(time, _)| *time);
        all.into_iter()
            .filter(|(_, event)| {
                provider.is_none_or(
                    |p| matches!(event, Event::Provider { provider, .. } if provider == p),
                )
            })
            .map(|(time, event)| format!("{}: {event}", java::log_time_of_day(time + epoch_ms)))
            .collect()
    }

    /// "Historical Aggregate Location Provider Data": each provider's
    /// clients.
    pub fn totals(&self, now: i64) -> Vec<(&str, Vec<String>)> {
        self.stats
            .iter()
            .map(|(provider, clients)| {
                let lines = clients
                    .iter()
                    .map(|(c, s)| format!("{}: {}", name(c), s.text(now)))
                    .collect();
                (provider.as_str(), lines)
            })
            .collect()
    }

    /// "Historical Aggregate Gnss Measurement Provider Data".
    pub fn gnss_totals(&self, now: i64) -> Vec<String> {
        self.gnss_stats
            .iter()
            .map(|(c, s)| format!("{}: {}", name(c), s.text(now)))
            .collect()
    }
}

fn name((uid, package, tag): &Client) -> Identity {
    Identity {
        uid: *uid,
        pid: 0,
        package: package.clone(),
        attribution_tag: tag.clone(),
        listener_id: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn provider(event: ProviderEvent) -> Event {
        Event::Provider {
            provider: "gps".into(),
            event,
        }
    }

    #[test]
    fn counts_a_client_as_long_as_it_asks() {
        let i = name(&(10_001, "p".into(), None));
        let mut log = EventLog::default();
        let request = LocationRequest::new(5000);
        log.add(
            1000,
            provider(ProviderEvent::Registered(i.clone(), request)),
        );
        log.change(1000, "gps", &i, Change::Foreground(true));
        log.change(2000, "gps", &i, Change::Active(true));
        log.add(3000, provider(ProviderEvent::Delivered(1, i.clone())));
        log.change(4000, "gps", &i, Change::Active(false));
        assert_eq!(
            log.totals(5000),
            [(
                "gps",
                vec![
                    "10001/p: min/max interval = 5s/5s, total/active/foreground duration = \
                     +4s0ms/+2s0ms/+4s0ms, locations = 1"
                        .to_string()
                ]
            )]
        );
        log.add(6000, provider(ProviderEvent::Unregistered(i)));
        // Nothing counts once it is gone.
        assert_eq!(log.totals(6000), log.totals(60_000));
        let lines = log.lines(Some("gps"), 0);
        assert_eq!(lines.len(), 3);
        assert!(lines[1].ends_with(": gps provider delivered location[1] to 10001/p"));
        assert!(log.lines(Some("network"), 0).is_empty());
    }

    #[test]
    fn keeps_the_last_events() {
        let mut log = EventLog::default();
        for user in 0..EVENTS as i32 + 5 {
            log.add(
                0,
                Event::LocationEnabled {
                    user,
                    enabled: true,
                },
            );
        }
        let lines = log.lines(None, 0);
        assert_eq!(lines.len(), EVENTS);
        assert!(lines[0].ends_with(": location [u5] enabled"));
    }
}
