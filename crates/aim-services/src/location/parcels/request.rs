//! Location requests and the provider requests merged from them.

use super::*;

/// `WorkSource`: sorted (uid, name) pairs, or uids without names, and
/// work chains.
#[derive(Clone, Debug, Default)]
pub struct WorkSource {
    pub uids: Vec<i32>,
    /// Present when the pairs have names.
    pub names: Option<Vec<Option<String>>>,
    pub chains: Option<Vec<WorkChain>>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct WorkChain {
    pub uids: Vec<i32>,
    pub tags: Vec<Option<String>>,
}

impl WorkSource {
    pub fn is_empty(&self) -> bool {
        self.uids.is_empty() && self.chains.as_ref().is_none_or(Vec::is_empty)
    }

    /// `add(uid, name)`: one named pair, in order. Adding a name to a
    /// source of bare uids throws in the original; the service only adds
    /// named pairs.
    pub fn add_named(&mut self, uid: i32, name: &str) {
        let names = self.names.get_or_insert_with(Vec::new);
        let mut i = 0;
        while i < self.uids.len() {
            if self.uids[i] > uid {
                break;
            }
            if self.uids[i] == uid {
                match names[i].as_deref().unwrap_or("").cmp(name) {
                    std::cmp::Ordering::Greater => break,
                    std::cmp::Ordering::Equal => return,
                    std::cmp::Ordering::Less => {}
                }
            }
            i += 1;
        }
        self.uids.insert(i, uid);
        names.insert(i, Some(name.to_string()));
    }

    /// `add(WorkSource)`: the other's pairs merged in order, and its
    /// chains not yet present.
    pub fn add(&mut self, other: &WorkSource) {
        for (i, &uid) in other.uids.iter().enumerate() {
            match other.names.as_ref() {
                Some(names) => self.add_named(uid, names[i].as_deref().unwrap_or("")),
                None if self.names.is_none() => {
                    if let Err(at) = self.uids.binary_search(&uid) {
                        self.uids.insert(at, uid);
                    }
                }
                None => {}
            }
        }
        if let Some(chains) = &other.chains {
            let mine = self.chains.get_or_insert_with(Vec::new);
            for chain in chains {
                if !mine.contains(chain) {
                    mine.push(chain.clone());
                }
            }
        }
    }

    /// The first pair's name, if the pairs have names.
    pub fn first_name(&self) -> Option<&str> {
        self.names.as_ref()?.first()?.as_deref()
    }
}

impl PartialEq for WorkSource {
    /// `WorkSource.equals`: `diff`, then the chains.
    fn eq(&self, o: &WorkSource) -> bool {
        if self.uids != o.uids {
            return false;
        }
        if let (Some(a), Some(b)) = (&self.names, &o.names)
            && a != b
        {
            return false;
        }
        match &self.chains {
            Some(c) if !c.is_empty() => o.chains.as_ref() == Some(c),
            _ => o.chains.as_ref().is_none_or(Vec::is_empty),
        }
    }
}

impl ReadParcelable for WorkSource {
    fn read_from(r: &mut Reader<'_>) -> Result<Self> {
        let num = r.read_i32()?.max(0) as usize;
        let mut uids = read_int_array(r)?.unwrap_or_default();
        let mut names = read_string_list(r)?;
        uids.truncate(num);
        if let Some(n) = names.as_mut() {
            n.truncate(num);
        }
        let chains = match r.read_i32()? {
            n if n < 0 => None,
            n => {
                let mut chains = Vec::new();
                for _ in 0..n {
                    // `readParcelableList`: each a class name, then the chain.
                    if r.read_string16()?.is_none() {
                        continue;
                    }
                    let size = r.read_i32()?.max(0) as usize;
                    let mut uids = read_int_array(r)?.unwrap_or_default();
                    let mut tags = read_string_list(r)?.unwrap_or_default();
                    uids.truncate(size);
                    tags.truncate(size);
                    chains.push(WorkChain { uids, tags });
                }
                Some(chains)
            }
        };
        Ok(WorkSource {
            uids,
            names,
            chains,
        })
    }
}

impl WriteParcelable for WorkSource {
    fn write_to(&self, p: &mut Parcel) {
        p.write_i32(self.uids.len() as i32);
        aim_service_aidl::write_int_array(p, Some(&self.uids));
        aim_service_aidl::write_string_list(p, self.names.as_deref());
        match &self.chains {
            None => p.write_i32(-1),
            Some(chains) => {
                p.write_i32(chains.len() as i32);
                for chain in chains {
                    p.write_string16(Some("android.os.WorkSource$WorkChain"));
                    p.write_i32(chain.uids.len() as i32);
                    aim_service_aidl::write_int_array(p, Some(&chain.uids));
                    aim_service_aidl::write_string_list(p, Some(&chain.tags));
                }
            }
        }
    }
}

/// `LocationRequest.QUALITY_*`.
pub const QUALITY_HIGH_ACCURACY: i32 = 100;

pub const QUALITY_LOW_POWER: i32 = 104;

/// `LocationRequest.PASSIVE_INTERVAL`.
pub const PASSIVE_INTERVAL: i64 = i64::MAX;

/// `LocationRequest.IMPLICIT_MIN_UPDATE_INTERVAL` and the factor legacy
/// requests get it by (`update_min_location_request_interval` is off in
/// the image).
const IMPLICIT_MIN_UPDATE_INTERVAL: i64 = -1;

const LEGACY_IMPLICIT_MIN_UPDATE_INTERVAL_FACTOR: f64 = 1.0 / 6.0;

/// `android.location.LocationRequest`, as its fields.
#[derive(Clone, Debug)]
pub struct LocationRequest {
    pub provider: Option<String>,
    pub interval_ms: i64,
    pub quality: i32,
    pub expire_at_realtime_ms: i64,
    pub duration_ms: i64,
    pub max_updates: i32,
    min_update_interval_ms: i64,
    pub min_update_distance_m: f32,
    pub max_update_delay_ms: i64,
    pub hidden_from_app_ops: bool,
    pub adas_gnss_bypass: bool,
    pub location_settings_ignored: bool,
    pub low_power: bool,
    pub work_source: WorkSource,
}

impl LocationRequest {
    /// `new LocationRequest.Builder(interval).build()`.
    pub fn new(interval_ms: i64) -> LocationRequest {
        LocationRequest {
            provider: None,
            interval_ms,
            quality: 102, // QUALITY_BALANCED_POWER_ACCURACY
            expire_at_realtime_ms: i64::MAX,
            duration_ms: i64::MAX,
            max_updates: i32::MAX,
            min_update_interval_ms: IMPLICIT_MIN_UPDATE_INTERVAL,
            min_update_distance_m: 0.0,
            max_update_delay_ms: 0,
            hidden_from_app_ops: false,
            adas_gnss_bypass: false,
            location_settings_ignored: false,
            low_power: false,
            work_source: WorkSource::default(),
        }
    }

    /// `getMinUpdateIntervalMillis`.
    pub fn min_update_interval_ms(&self) -> i64 {
        if self.min_update_interval_ms == IMPLICIT_MIN_UPDATE_INTERVAL {
            (self.interval_ms as f64 * LEGACY_IMPLICIT_MIN_UPDATE_INTERVAL_FACTOR) as i64
        } else {
            self.min_update_interval_ms.min(self.interval_ms)
        }
    }

    pub fn set_min_update_interval_ms(&mut self, ms: i64) {
        self.min_update_interval_ms = ms;
    }

    /// `isBypass`.
    pub fn is_bypass(&self) -> bool {
        self.adas_gnss_bypass || self.location_settings_ignored
    }

    /// `getExpirationRealtimeMs(start)`.
    pub fn expiration_realtime_ms(&self, start_ms: i64) -> i64 {
        let expiration = if self.duration_ms > i64::MAX - start_ms {
            i64::MAX
        } else {
            start_ms + self.duration_ms
        };
        expiration.min(self.expire_at_realtime_ms)
    }

    /// `new LocationRequest.Builder(request).build()`: the provider and
    /// the absolute expiration dropped, the minimum interval at most the
    /// interval, a legacy passive request's implicit minimum made
    /// explicit.
    pub fn rebuilt(&self) -> LocationRequest {
        let mut min = self.min_update_interval_ms;
        if self.interval_ms == PASSIVE_INTERVAL && min == IMPLICIT_MIN_UPDATE_INTERVAL {
            min = 10 * 60 * 1000;
        }
        LocationRequest {
            provider: None,
            expire_at_realtime_ms: i64::MAX,
            min_update_interval_ms: min.min(self.interval_ms),
            ..self.clone()
        }
    }
}

impl PartialEq for LocationRequest {
    fn eq(&self, o: &LocationRequest) -> bool {
        self.interval_ms == o.interval_ms
            && self.quality == o.quality
            && self.expire_at_realtime_ms == o.expire_at_realtime_ms
            && self.duration_ms == o.duration_ms
            && self.max_updates == o.max_updates
            && self.min_update_interval_ms == o.min_update_interval_ms
            && same_f32(self.min_update_distance_m, o.min_update_distance_m)
            && self.max_update_delay_ms == o.max_update_delay_ms
            && self.hidden_from_app_ops == o.hidden_from_app_ops
            && self.adas_gnss_bypass == o.adas_gnss_bypass
            && self.location_settings_ignored == o.location_settings_ignored
            && self.low_power == o.low_power
            && self.provider == o.provider
            && self.work_source == o.work_source
    }
}

impl ReadParcelable for LocationRequest {
    fn read_from(r: &mut Reader<'_>) -> Result<Self> {
        Ok(LocationRequest {
            provider: r.read_string16()?,
            interval_ms: r.read_i64()?,
            quality: r.read_i32()?,
            expire_at_realtime_ms: r.read_i64()?,
            duration_ms: r.read_i64()?,
            max_updates: r.read_i32()?,
            min_update_interval_ms: r.read_i64()?,
            min_update_distance_m: r.read_f32()?,
            max_update_delay_ms: r.read_i64()?,
            hidden_from_app_ops: r.read_bool()?,
            adas_gnss_bypass: r.read_bool()?,
            location_settings_ignored: r.read_bool()?,
            low_power: r.read_bool()?,
            // `Objects.requireNonNull` in the constructor.
            work_source: aim_service_aidl::read_typed(r)?.ok_or(BAD_VALUE)?,
        })
    }
}

impl std::fmt::Display for LocationRequest {
    /// `LocationRequest.toString`, as `dumpsys location` shows it.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Request[")?;
        if self.interval_ms == PASSIVE_INTERVAL {
            write!(f, "PASSIVE")?;
        } else {
            let quality = match self.quality {
                QUALITY_HIGH_ACCURACY => "HIGH_ACCURACY",
                QUALITY_LOW_POWER => "LOW_POWER",
                _ => "BALANCED",
            };
            write!(f, "@{}ms {quality}", self.interval_ms)?;
        }
        if self.max_updates != i32::MAX {
            write!(f, ", maxUpdates={}", self.max_updates)?;
        }
        if self.hidden_from_app_ops {
            write!(f, ", hiddenFromAppOps")?;
        }
        if self.location_settings_ignored {
            write!(f, ", settingsBypass")?;
        }
        write!(f, "]")
    }
}

/// `android.location.LastLocationRequest`.
#[derive(Clone, Debug, Default)]
pub struct LastLocationRequest {
    pub hidden_from_app_ops: bool,
    pub adas_gnss_bypass: bool,
    pub location_settings_ignored: bool,
}

impl LastLocationRequest {
    pub fn is_bypass(&self) -> bool {
        self.adas_gnss_bypass || self.location_settings_ignored
    }
}

impl ReadParcelable for LastLocationRequest {
    fn read_from(r: &mut Reader<'_>) -> Result<Self> {
        Ok(LastLocationRequest {
            hidden_from_app_ops: r.read_bool()?,
            adas_gnss_bypass: r.read_bool()?,
            location_settings_ignored: r.read_bool()?,
        })
    }
}

/// `ProviderRequest.INTERVAL_DISABLED`.
pub const INTERVAL_DISABLED: i64 = i64::MAX;

/// `android.location.provider.ProviderRequest`.
#[derive(Clone, Debug, PartialEq)]
pub struct ProviderRequest {
    pub interval_ms: i64,
    pub quality: i32,
    pub max_update_delay_ms: i64,
    pub low_power: bool,
    pub adas_gnss_bypass: bool,
    pub location_settings_ignored: bool,
    pub work_source: WorkSource,
}

impl ProviderRequest {
    /// `EMPTY_REQUEST`.
    pub fn empty() -> ProviderRequest {
        ProviderRequest {
            interval_ms: INTERVAL_DISABLED,
            quality: QUALITY_LOW_POWER,
            max_update_delay_ms: 0,
            low_power: false,
            adas_gnss_bypass: false,
            location_settings_ignored: false,
            work_source: WorkSource::default(),
        }
    }

    pub fn is_active(&self) -> bool {
        self.interval_ms != INTERVAL_DISABLED
    }

    pub fn is_bypass(&self) -> bool {
        self.adas_gnss_bypass || self.location_settings_ignored
    }
}

impl WriteParcelable for ProviderRequest {
    fn write_to(&self, p: &mut Parcel) {
        p.write_i64(self.interval_ms);
        if self.interval_ms != INTERVAL_DISABLED {
            p.write_i32(self.quality);
            p.write_i64(self.max_update_delay_ms);
            p.write_bool(self.low_power);
            p.write_bool(self.adas_gnss_bypass);
            p.write_bool(self.location_settings_ignored);
            aim_service_aidl::write_typed(p, Some(&self.work_source));
        }
    }
}

impl std::fmt::Display for ProviderRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if !self.is_active() {
            return write!(f, "ProviderRequest[OFF]");
        }
        write!(f, "ProviderRequest[@{}ms", self.interval_ms)?;
        let quality = match self.quality {
            QUALITY_HIGH_ACCURACY => "HIGH_ACCURACY",
            QUALITY_LOW_POWER => "LOW_POWER",
            _ => "BALANCED",
        };
        write!(f, ", {quality}]")
    }
}

/// `ProviderProperties.POWER_USAGE_*` and `ACCURACY_*`.
pub const POWER_USAGE_LOW: i32 = 1;

pub const POWER_USAGE_HIGH: i32 = 3;

pub const ACCURACY_FINE: i32 = 1;

pub const ACCURACY_COARSE: i32 = 2;
