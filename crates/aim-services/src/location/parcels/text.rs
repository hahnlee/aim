//! What the parcelables' `toString` prints, for the dump.

use std::fmt::{Display, Formatter, Result};

use super::request::{QUALITY_BALANCED_POWER_ACCURACY, QUALITY_HIGH_ACCURACY, WorkChain};
use super::*;
use crate::java;

fn now_ms() -> i64 {
    aim_hostcall::clock::boottime_ns() / 1_000_000
}

impl Display for Location {
    fn fmt(&self, f: &mut Formatter<'_>) -> Result {
        let provider = self.provider.as_deref().unwrap_or("null");
        write!(
            f,
            "Location[{provider} {:.6},{:.6}",
            self.latitude, self.longitude
        )?;
        if self.has(HAS_HORIZONTAL_ACCURACY) {
            write!(f, " hAcc={}", java::float(self.accuracy))?;
        }
        write!(f, " et={}", java::duration(self.elapsed_realtime_ms()))?;
        // Each value's accuracy only follows the value.
        for (bit, name, value, accuracy_bit, accuracy_name, accuracy) in [
            (
                HAS_ALTITUDE,
                "alt",
                java::float(self.altitude),
                HAS_ALTITUDE_ACCURACY,
                "vAcc",
                self.vertical_accuracy,
            ),
            (
                HAS_MSL_ALTITUDE,
                "mslAlt",
                java::float(self.msl_altitude),
                HAS_MSL_ALTITUDE_ACCURACY,
                "mslAltAcc",
                self.msl_altitude_accuracy,
            ),
            (
                HAS_SPEED,
                "vel",
                java::float(self.speed),
                HAS_SPEED_ACCURACY,
                "sAcc",
                self.speed_accuracy,
            ),
            (
                HAS_BEARING,
                "bear",
                java::float(self.bearing),
                HAS_BEARING_ACCURACY,
                "bAcc",
                self.bearing_accuracy,
            ),
        ] {
            if self.has(bit) {
                write!(f, " {name}={value}")?;
                if self.has(accuracy_bit) {
                    write!(f, " {accuracy_name}={}", java::float(accuracy))?;
                }
            }
        }
        if self.is_mock() {
            write!(f, " mock")?;
        }
        if let Some(extras) = &self.extras {
            write!(f, " {{{extras}}}")?;
        }
        write!(f, "]")
    }
}

impl Display for RawBundle {
    /// `Bundle.toString` of a bundle not read yet.
    fn fmt(&self, f: &mut Formatter<'_>) -> Result {
        let size = i32::from_le_bytes(self.0[..4].try_into().unwrap());
        write!(f, "Bundle[mParcelledData.dataSize={size}]")
    }
}

impl Display for WorkSource {
    fn fmt(&self, f: &mut Formatter<'_>) -> Result {
        let or_null = |s: &Option<String>| s.clone().unwrap_or_else(|| "null".into());
        write!(f, "WorkSource{{")?;
        for (i, uid) in self.uids.iter().enumerate() {
            write!(f, "{}{uid}", if i > 0 { ", " } else { "" })?;
            if let Some(names) = &self.names {
                write!(f, " {}", or_null(&names[i]))?;
            }
        }
        if let Some(chains) = &self.chains {
            let chains: Vec<String> = chains.iter().map(WorkChain::to_string).collect();
            write!(f, " chains={}", chains.join(", "))?;
        }
        write!(f, "}}")
    }
}

impl Display for WorkChain {
    fn fmt(&self, f: &mut Formatter<'_>) -> Result {
        let nodes: Vec<String> = self
            .uids
            .iter()
            .zip(&self.tags)
            .map(|(uid, tag)| match tag {
                Some(tag) => format!("({uid}, {tag})"),
                None => format!("({uid})"),
            })
            .collect();
        write!(f, "WorkChain{{{}}}", nodes.join(", "))
    }
}

impl Display for LocationRequest {
    fn fmt(&self, f: &mut Formatter<'_>) -> Result {
        write!(f, "Request[")?;
        if let Some(provider) = &self.provider {
            write!(f, "{provider} ")?;
        }
        if self.interval_ms == PASSIVE_INTERVAL {
            write!(f, "PASSIVE")?;
        } else {
            write!(f, "@{}", java::duration(self.interval_ms))?;
            match self.quality {
                QUALITY_HIGH_ACCURACY => write!(f, " HIGH_ACCURACY")?,
                QUALITY_BALANCED_POWER_ACCURACY => write!(f, " BALANCED")?,
                QUALITY_LOW_POWER => write!(f, " LOW_POWER")?,
                _ => {}
            }
        }
        if self.expire_at_realtime_ms != i64::MAX {
            // `TimeUtils.formatRealtime`.
            let at = self.expire_at_realtime_ms;
            let when = match at - now_ms() {
                0 => "now".into(),
                left if left > 0 => format!("in {left} ms"),
                past => format!("{} ms ago", -past),
            };
            write!(f, ", expireAt={at} ({when})")?;
        }
        if self.duration_ms != i64::MAX {
            write!(f, ", duration={}", java::duration(self.duration_ms))?;
        }
        if self.max_updates != i32::MAX {
            write!(f, ", maxUpdates={}", self.max_updates)?;
        }
        if let Some(min) = self.explicit_min_update_interval_ms() {
            write!(f, ", minUpdateInterval={}", java::duration(min))?;
        }
        if self.min_update_distance_m > 0.0 {
            write!(
                f,
                ", minUpdateDistance={}",
                java::float(self.min_update_distance_m)
            )?;
        }
        if self.max_update_delay_ms / 2 > self.interval_ms {
            write!(
                f,
                ", maxUpdateDelay={}",
                java::duration(self.max_update_delay_ms)
            )?;
        }
        for (set, name) in [
            (self.low_power, "lowPower"),
            (self.hidden_from_app_ops, "hiddenFromAppOps"),
            (self.adas_gnss_bypass, "adasGnssBypass"),
            (self.location_settings_ignored, "bypass"),
        ] {
            if set {
                write!(f, ", {name}")?;
            }
        }
        if !self.work_source.is_empty() {
            write!(f, ", {}", self.work_source)?;
        }
        write!(f, "]")
    }
}

impl Display for ProviderRequest {
    fn fmt(&self, f: &mut Formatter<'_>) -> Result {
        if !self.is_active() {
            return write!(f, "ProviderRequest[OFF]");
        }
        write!(f, "ProviderRequest[@{}", java::duration(self.interval_ms))?;
        match self.quality {
            QUALITY_HIGH_ACCURACY => write!(f, ", HIGH_ACCURACY")?,
            QUALITY_LOW_POWER => write!(f, ", LOW_POWER")?,
            _ => {}
        }
        if self.max_update_delay_ms / 2 > self.interval_ms {
            write!(
                f,
                ", maxUpdateDelay={}",
                java::duration(self.max_update_delay_ms)
            )?;
        }
        for (set, name) in [
            (self.low_power, "lowPower"),
            (self.adas_gnss_bypass, "adasGnssBypass"),
            (self.location_settings_ignored, "settingsBypass"),
        ] {
            if set {
                write!(f, ", {name}")?;
            }
        }
        if !self.work_source.is_empty() {
            write!(f, ", {}", self.work_source)?;
        }
        write!(f, "]")
    }
}

impl Display for ProviderProperties {
    fn fmt(&self, f: &mut Formatter<'_>) -> Result {
        let power = match self.power_usage {
            POWER_USAGE_LOW => "Low",
            POWER_USAGE_HIGH => "High",
            _ => "Medium",
        };
        let accuracy = if self.accuracy == ACCURACY_FINE {
            "Fine"
        } else {
            "Coarse"
        };
        write!(
            f,
            "ProviderProperties[powerUsage={power}, accuracy={accuracy}"
        )?;
        let set = |all: &[(bool, &'static str)]| -> Vec<&'static str> {
            all.iter().filter(|(on, _)| *on).map(|(_, n)| *n).collect()
        };
        let requires = set(&[
            (self.has_network_requirement, "network"),
            (self.has_satellite_requirement, "satellite"),
            (self.has_cell_requirement, "cell"),
        ]);
        if !requires.is_empty() {
            write!(f, ", requires={}", requires.join(","))?;
        }
        if self.has_monetary_cost {
            write!(f, ", hasMonetaryCost")?;
        }
        let supports = set(&[
            (self.has_bearing_support, "bearing"),
            (self.has_speed_support, "speed"),
            (self.has_altitude_support, "altitude"),
        ]);
        if !supports.is_empty() {
            write!(f, ", supports=[{}]", supports.join(","))?;
        }
        write!(f, "]")
    }
}

impl Display for GnssMeasurementRequest {
    fn fmt(&self, f: &mut Formatter<'_>) -> Result {
        write!(f, "GnssMeasurementRequest[")?;
        if self.interval_ms == Self::PASSIVE_INTERVAL {
            write!(f, "passive")?;
        } else {
            write!(f, "@{}", java::duration(i64::from(self.interval_ms)))?;
        }
        if self.full_tracking {
            write!(f, ", FullTracking")?;
        }
        if self.correlation_vector_outputs_enabled {
            write!(f, ", CorrelationVectorOutputs")?;
        }
        if let Some(w) = self.work_source.as_ref().filter(|w| !w.is_empty()) {
            write!(f, ", {w}")?;
        }
        write!(f, "]")
    }
}

impl Display for Geofence {
    fn fmt(&self, f: &mut Formatter<'_>) -> Result {
        write!(
            f,
            "Geofence[({}, {}) {}m",
            java::float(self.latitude),
            java::float(self.longitude),
            java::float(self.radius)
        )?;
        if self.expiration_realtime_ms < i64::MAX {
            if self.expiration_realtime_ms < now_ms() {
                write!(f, " expired")?;
            } else {
                write!(
                    f,
                    " expires={}",
                    java::duration(self.expiration_realtime_ms)
                )?;
            }
        }
        write!(f, "]")
    }
}

impl Display for PackageTagsList {
    /// `PackageTagsList.dump`: a line for each package.
    fn fmt(&self, f: &mut Formatter<'_>) -> Result {
        for (package, tags) in &self.0 {
            let tags: Vec<&str> = tags
                .iter()
                .map(|t| {
                    let t = t.as_deref().unwrap_or("null");
                    t.strip_prefix(package.as_str()).unwrap_or(t)
                })
                .collect();
            let tags = if tags.is_empty() {
                "*".into()
            } else {
                tags.join(", ")
            };
            writeln!(f, "{package}[{tags}]")?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests_print_as_the_original_prints_them() {
        let mut r = LocationRequest::new(5000);
        assert_eq!(r.to_string(), "Request[@+5s0ms BALANCED]");
        r.set_min_update_interval_ms(1000);
        r.quality = QUALITY_HIGH_ACCURACY;
        r.min_update_distance_m = 10.0;
        r.hidden_from_app_ops = true;
        r.work_source.add_named(1000, "android");
        assert_eq!(
            r.to_string(),
            "Request[@+5s0ms HIGH_ACCURACY, minUpdateInterval=+1s0ms, minUpdateDistance=10.0, \
             hiddenFromAppOps, WorkSource{1000 android}]"
        );
        assert_eq!(
            LocationRequest::new(PASSIVE_INTERVAL).to_string(),
            "Request[PASSIVE]"
        );
        assert_eq!(ProviderRequest::empty().to_string(), "ProviderRequest[OFF]");
        let passive = ProviderRequest {
            interval_ms: 0,
            ..ProviderRequest::empty()
        };
        assert_eq!(passive.to_string(), "ProviderRequest[@0, LOW_POWER]");
    }

    #[test]
    fn a_location_prints_what_it_has() {
        let l = Location {
            provider: Some("gps".into()),
            fields: HAS_HORIZONTAL_ACCURACY | HAS_ALTITUDE | HAS_SPEED | HAS_SPEED_ACCURACY,
            latitude: 37.5,
            longitude: 127.0,
            accuracy: 35.0,
            altitude: 40.25,
            speed: 1.5,
            speed_accuracy: 0.5,
            elapsed_realtime_ns: 61_002_000_000,
            ..Location::default()
        };
        assert_eq!(
            l.to_string(),
            "Location[gps 37.500000,127.000000 hAcc=35.0 et=+1m1s2ms alt=40.25 vel=1.5 sAcc=0.5]"
        );
    }

    #[test]
    fn properties_print_what_the_provider_needs_and_has() {
        let p = ProviderProperties {
            has_satellite_requirement: true,
            has_altitude_support: true,
            has_speed_support: true,
            has_bearing_support: true,
            ..ProviderProperties::with(POWER_USAGE_HIGH, ACCURACY_FINE)
        };
        assert_eq!(
            p.to_string(),
            "ProviderProperties[powerUsage=High, accuracy=Fine, requires=satellite, \
             supports=[bearing,speed,altitude]]"
        );
    }

    #[test]
    fn package_tags_print_a_line_for_each_package() {
        let mut list = PackageTagsList::default();
        list.add_all("a.b");
        list.add("c.d", Some("c.d.tag"));
        assert_eq!(list.to_string(), "a.b[*]\nc.d[.tag]\n");
    }
}
