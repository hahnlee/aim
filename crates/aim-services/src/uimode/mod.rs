//! `uimode` (IUiModeManager): the UI mode and night mode as a native
//! service (ADR 0013), in place of SystemServer's UiModeManagerService.
//!
//! This is `UiModeManagerService.java` at the pinned tag, with the Mac as
//! the owner of night mode (docs/system-services.md, "The uimode
//! service"):
//!
//! - Night mode follows the Mac's appearance ([`mac`]): at start and on
//!   each change of it, the night mode becomes yes (Dark) or no (Light),
//!   persisted and applied at once, as the system setting it would. Android
//!   never changes the Mac's appearance.
//! - Night mode is managed by the system, as on a device whose
//!   `config_lockDayNightMode` is set: `isNightModeLocked` is true, and a
//!   request to change it without `MODIFY_DAY_NIGHT_MODE` is refused as the
//!   original refuses it; a request with it (Settings, SystemUI, the shell)
//!   is answered as the original answers it, until the Mac changes.
//! - Everything else is the original's: car and desk mode with their
//!   broadcasts, notification, dock apps, dreams and wake lock, power save's
//!   night mode, the twilight and custom schedules, attention mode,
//!   projection, contrast and force invert, per-app night mode, the
//!   `persist.sys.theme` property, the client caches, the dump and
//!   `cmd uimode`.
//!
//! What the original does inside system_server goes through the bridge
//! ([`bridge`]), which is attached when system services are ready, the
//! original's `PHASE_SYSTEM_SERVICES_READY`: until then no configuration
//! is computed and `getCurrentModeType` is undefined, as in the original.
//! No state lock is held across a call to system_server that changes
//! something: its effects run after, in order.
//!
//! Not here: visible background users (`enforceCurrentUserIfVisibleBackgroundEnabled`
//! decides nothing without them, as on this image).

mod bridge;
pub(crate) mod mac;
mod time;

use std::collections::BTreeMap;
use std::sync::{Arc, Condvar, Mutex, Weak};
use std::time::{Duration, Instant};

use aim_binder_host::local::{Call, LocalProcess, Reply, Service, Strong};
use aim_binder_host::parcel::{Binder, EX_NULL_POINTER, Exception, Parcel, UNKNOWN_TRANSACTION};
use aim_service_aidl::{
    android_app_ionprojectionstatechangedlistener as projection_listener,
    android_app_iuimodemanager as ium, android_app_iuimodemanagercallback as callback,
    dev_aim_server_ibridge as ibridge,
};

use self::bridge::{Bridge, Config, Setting};
use crate::settings::Settings;
use crate::shell::{SHELL_COMMAND_TRANSACTION, ShellCommand};
use crate::system::System;

mod car;
mod events;
mod night;
mod projection;
mod shell;

use night::alarms;
#[cfg(test)]
use night::computed_ui_mode;
#[cfg(test)]
use night::valid_time;
use projection::assert_single_projection_type;

/// `UiModeManager.MODE_NIGHT_*`.
const MODE_NIGHT_AUTO: i32 = 0;
const MODE_NIGHT_NO: i32 = 1;
const MODE_NIGHT_YES: i32 = 2;
const MODE_NIGHT_CUSTOM: i32 = 3;
/// `UiModeManager.MODE_NIGHT_CUSTOM_TYPE_*`.
const CUSTOM_TYPE_UNKNOWN: i32 = -1;
const CUSTOM_TYPE_SCHEDULE: i32 = 0;
const CUSTOM_TYPE_BEDTIME: i32 = 1;
/// `UiModeManager.MODE_ATTENTION_THEME_OVERLAY_*`.
const ATTENTION_OFF: i32 = 1000;
const ATTENTION_NIGHT: i32 = 1001;
const ATTENTION_DAY: i32 = 1002;
/// `UiModeManager` car mode flags and priority.
const ENABLE_CAR_MODE_GO_CAR_HOME: i32 = 1;
const ENABLE_CAR_MODE_ALLOW_SLEEP: i32 = 2;
const DISABLE_CAR_MODE_GO_HOME: i32 = 1;
const DISABLE_CAR_MODE_ALL_PRIORITIES: i32 = 2;
const DEFAULT_PRIORITY: i32 = 0;
/// `UiModeManager.PROJECTION_TYPE_*`.
const PROJECTION_TYPE_NONE: i32 = 0;
const PROJECTION_TYPE_AUTOMOTIVE: i32 = 1;
/// `UiModeManager.FORCE_INVERT_TYPE_*`.
const FORCE_INVERT_OFF: i32 = 0;
const FORCE_INVERT_DARK: i32 = 1;
/// `Configuration.UI_MODE_*`.
const UI_MODE_TYPE_MASK: i32 = 0x0f;
const UI_MODE_TYPE_DESK: i32 = 0x02;
const UI_MODE_TYPE_CAR: i32 = 0x03;
const UI_MODE_TYPE_TELEVISION: i32 = 0x04;
const UI_MODE_TYPE_WATCH: i32 = 0x06;
const UI_MODE_TYPE_VR_HEADSET: i32 = 0x07;
const UI_MODE_NIGHT_NO: i32 = 0x10;
const UI_MODE_NIGHT_YES: i32 = 0x20;
/// `Intent.EXTRA_DOCK_STATE_*`.
const DOCK_UNDOCKED: i32 = 0;
const DOCK_DESK: i32 = 1;
const DOCK_CAR: i32 = 2;
const DOCK_LE_DESK: i32 = 3;
const DOCK_HE_DESK: i32 = 4;
/// The dock mode broadcasts and the categories of their apps.
const ACTION_ENTER_CAR_MODE: &str = "android.app.action.ENTER_CAR_MODE";
const ACTION_EXIT_CAR_MODE: &str = "android.app.action.EXIT_CAR_MODE";
const ACTION_ENTER_DESK_MODE: &str = "android.app.action.ENTER_DESK_MODE";
const ACTION_EXIT_DESK_MODE: &str = "android.app.action.EXIT_DESK_MODE";
const CATEGORY_CAR_DOCK: &str = "android.intent.category.CAR_DOCK";
const CATEGORY_DESK_DOCK: &str = "android.intent.category.DESK_DOCK";
const CATEGORY_HOME: &str = "android.intent.category.HOME";
/// `Activity.RESULT_OK`.
const RESULT_OK: i32 = -1;
/// The settings the service reads and writes (`Settings.Secure`).
const UI_NIGHT_MODE: &str = "ui_night_mode";
const UI_NIGHT_MODE_CUSTOM_TYPE: &str = "ui_night_mode_custom_type";
const UI_NIGHT_MODE_OVERRIDE_ON: &str = "ui_night_mode_override_on";
const UI_NIGHT_MODE_OVERRIDE_OFF: &str = "ui_night_mode_override_off";
const UI_NIGHT_MODE_LAST_COMPUTED: &str = "ui_night_mode_last_computed";
const DARK_THEME_CUSTOM_START_TIME: &str = "dark_theme_custom_start_time";
const DARK_THEME_CUSTOM_END_TIME: &str = "dark_theme_custom_end_time";
const USER_SETUP_COMPLETE: &str = "user_setup_complete";
const CONTRAST_LEVEL: &str = "contrast_level";
const FORCE_INVERT_COLOR_ENABLED: &str = "accessibility_force_invert_color_enabled";
/// The URIs of the observed settings.
const OBSERVED: &[(&str, Setting, i32)] = &[
    (
        "content://settings/secure/ui_night_mode",
        Setting::NightMode,
        USER_SYSTEM,
    ),
    (
        "content://settings/secure/accessibility_force_invert_color_enabled",
        Setting::ForceInvert,
        USER_ALL,
    ),
    (
        "content://settings/secure/contrast_level",
        Setting::Contrast,
        USER_ALL,
    ),
];
const SETUP_COMPLETE_URI: &str = "content://settings/secure/user_setup_complete";
/// The permissions it checks.
const MODIFY_DAY_NIGHT_MODE: &str = "android.permission.MODIFY_DAY_NIGHT_MODE";
const ENTER_CAR_MODE_PRIORITIZED: &str = "android.permission.ENTER_CAR_MODE_PRIORITIZED";
const INTERACT_ACROSS_USERS: &str = "android.permission.INTERACT_ACROSS_USERS";
const TOGGLE_AUTOMOTIVE_PROJECTION: &str = "android.permission.TOGGLE_AUTOMOTIVE_PROJECTION";
const READ_PROJECTION_STATE: &str = "android.permission.READ_PROJECTION_STATE";
const DUMP: &str = "android.permission.DUMP";
/// `IBinder.DUMP_TRANSACTION`.
const DUMP_TRANSACTION: u32 = u32::from_be_bytes(*b"_DMP");
/// `UserHandle.USER_SYSTEM`, `USER_ALL` and `PER_USER_RANGE`.
const USER_SYSTEM: i32 = 0;
const USER_ALL: i32 = -1;
const PER_USER_RANGE: i32 = 100_000;
/// `Process.SYSTEM_UID` and `SHELL_UID`.
const SYSTEM_UID: i32 = 1000;
const SHELL_UID: i32 = 2000;
/// The original's defaults of the custom schedule: 22:00 to 06:00.
const DEFAULT_CUSTOM_START: i64 = 22 * 3_600_000_000;
const DEFAULT_CUSTOM_END: i64 = 6 * 3_600_000_000;

type Result<T> = std::result::Result<T, Exception>;

fn bad_parcel(status: i32) -> Exception {
    Exception::illegal_argument(format!("bad parcel: status {status}"))
}

fn null_binder() -> Exception {
    Exception::new(
        EX_NULL_POINTER,
        "Attempt to invoke interface method 'android.os.IBinder \
         android.os.IInterface.asBinder()' on a null object reference",
    )
}

fn is_desk(dock: i32) -> bool {
    matches!(dock, DOCK_DESK | DOCK_LE_DESK | DOCK_HE_DESK)
}

/// `UiModeManagerService.Shell.nightModeToStr`.
fn night_mode_str(mode: i32, custom_type: i32) -> &'static str {
    match (mode, custom_type) {
        (MODE_NIGHT_YES, _) => "yes",
        (MODE_NIGHT_NO, _) => "no",
        (MODE_NIGHT_AUTO, _) => "auto",
        (MODE_NIGHT_CUSTOM, CUSTOM_TYPE_SCHEDULE) => "custom_schedule",
        (MODE_NIGHT_CUSTOM, CUSTOM_TYPE_BEDTIME) => "custom_bedtime",
        _ => "unknown",
    }
}

/// The caller of a method, as `Binder.getCallingUid()` and `Pid()`.
#[derive(Clone, Copy)]
struct Caller {
    uid: i32,
    pid: i32,
}

impl Caller {
    fn user(self) -> i32 {
        self.uid.div_euclid(PER_USER_RANGE)
    }
}

/// A registered callback (`RemoteCallbackList`).
struct Listener {
    strong: Strong,
    death: u64,
}

/// A package holding a projection type (`ProjectionHolder`).
struct Holder {
    package: String,
    strong: Strong,
    death: u64,
}

/// What a change does in system_server, after the state lock.
enum Effect {
    /// `applyConfigurationExternallyLocked`'s update.
    Configuration(i32),
    /// `sendConfigurationAndStartDreamOrDockAppLocked` from its dock app
    /// on: the app (unless `shouldStartDockApp` refuses it), the
    /// configuration if it changed, then a dream if no app started.
    DockApp {
        category: Option<&'static str>,
        may_start_app: bool,
        ui_mode: i32,
        apply: bool,
        start_dream_immediately: bool,
        dreams_disabled: bool,
    },
    InvalidateNightMode,
    InvalidateCurrentModeType,
    DeviceTheme(String),
    PutSecure(&'static str, String, i32),
    TwilightListening(bool),
    CarModeBroadcast(bool, i32, Option<String>),
    ForegroundBroadcast(&'static str),
    DockBroadcast(&'static str, i32, i32),
    CarModeStatusBar(bool),
    KeepScreenOn(bool),
}

struct State {
    config: Config,
    system_ready: bool,
    /// The Mac's appearance, last read.
    mac_dark: bool,
    dock_state: i32,
    last_broadcast_state: i32,
    night_mode: i32,
    custom_type: i32,
    attention: i32,
    /// The custom schedule, in microseconds of the day.
    custom_start: i64,
    custom_end: i64,
    /// `mCarModePackagePriority`, by priority.
    car_mode_packages: BTreeMap<i32, Option<String>>,
    car_mode_enabled: bool,
    charging: bool,
    power_save: bool,
    wait_for_device_inactive: bool,
    vr_headset: bool,
    computed_night_mode: bool,
    last_bedtime_requested: bool,
    car_mode_enable_flags: i32,
    setup_complete: bool,
    cur_ui_mode: i32,
    set_ui_mode: i32,
    holding_configuration: bool,
    current_user: i32,
    /// `mConfiguration.uiMode`.
    configuration: i32,
    override_on: bool,
    override_off: bool,
    override_user: i32,
    /// Whether the full wake lock is held (`mWakeLock.isHeld()`).
    keeping_screen_on: bool,
    twilight_listening: bool,
    /// The time change receiver of the custom schedule is registered.
    time_changes: bool,
    /// The custom schedule's alarm (`mCustomTimeListener`), by generation.
    alarm: u64,
    callbacks: BTreeMap<i32, Vec<Listener>>,
    projection_holders: BTreeMap<i32, Vec<Holder>>,
    projection_listeners: BTreeMap<i32, Vec<Listener>>,
    contrasts: BTreeMap<i32, f32>,
    force_invert: BTreeMap<i32, i32>,
    /// Batches of effects handed out, to apply in order.
    tickets: u64,
}

/// The effects' turn: batches apply one at a time, in the order their
/// state changes were made.
#[derive(Default)]
struct Turn {
    serving: Mutex<u64>,
    next: Condvar,
}

pub struct UiModeManagerService {
    process: Arc<LocalProcess>,
    system: Arc<System>,
    settings: Arc<Settings>,
    this: Weak<Self>,
    state: Mutex<State>,
    turn: Turn,
    bridge: Mutex<Option<Arc<Bridge>>>,
    /// The service's `IUiModeHost`, handed to the bridge.
    host: Binder,
    /// Wakes the alarm thread when the custom schedule's alarm changes.
    alarm: Condvar,
    alarm_at: Mutex<Option<(Instant, u64)>>,
}

impl UiModeManagerService {
    pub fn new(
        process: Arc<LocalProcess>,
        system: Arc<System>,
        settings: Arc<Settings>,
    ) -> Arc<Self> {
        let mac_dark = mac::dark();
        let service = Arc::new_cyclic(|this: &Weak<Self>| {
            let host = process.add_service(Arc::new(bridge::Host {
                service: this.clone(),
            }));
            UiModeManagerService {
                process,
                system,
                settings,
                this: this.clone(),
                state: Mutex::new(State {
                    config: Config {
                        default_ui_mode_type: 1,
                        car_mode_keeps_screen_on: false,
                        desk_mode_keeps_screen_on: false,
                        start_dream_immediately_on_dock: true,
                        dreams_disabled_by_ambient_mode_suppression: false,
                        enable_car_dock_launch: true,
                        ui_mode_locked: false,
                        television: false,
                        car: false,
                        watch: false,
                        force_invert_color: false,
                    },
                    system_ready: false,
                    mac_dark,
                    dock_state: DOCK_UNDOCKED,
                    last_broadcast_state: DOCK_UNDOCKED,
                    night_mode: if mac_dark {
                        MODE_NIGHT_YES
                    } else {
                        MODE_NIGHT_NO
                    },
                    custom_type: CUSTOM_TYPE_UNKNOWN,
                    attention: ATTENTION_OFF,
                    custom_start: DEFAULT_CUSTOM_START,
                    custom_end: DEFAULT_CUSTOM_END,
                    car_mode_packages: BTreeMap::new(),
                    car_mode_enabled: false,
                    charging: false,
                    power_save: false,
                    wait_for_device_inactive: false,
                    vr_headset: false,
                    computed_night_mode: false,
                    last_bedtime_requested: false,
                    car_mode_enable_flags: 0,
                    setup_complete: false,
                    cur_ui_mode: 0,
                    set_ui_mode: 0,
                    holding_configuration: false,
                    current_user: USER_SYSTEM,
                    configuration: 0,
                    override_on: false,
                    override_off: false,
                    override_user: USER_SYSTEM,
                    keeping_screen_on: false,
                    twilight_listening: false,
                    time_changes: false,
                    alarm: 0,
                    callbacks: BTreeMap::new(),
                    projection_holders: BTreeMap::new(),
                    projection_listeners: BTreeMap::new(),
                    contrasts: BTreeMap::new(),
                    force_invert: BTreeMap::new(),
                    tickets: 0,
                }),
                turn: Turn::default(),
                bridge: Mutex::new(None),
                host,
                alarm: Condvar::new(),
                alarm_at: Mutex::new(None),
            }
        });
        let weak = Arc::downgrade(&service);
        service.system.add_bridge_listener(Box::new(move |handle| {
            if let Some(service) = weak.upgrade() {
                service.attach(handle);
            }
        }));
        let weak = Arc::downgrade(&service);
        mac::watch(Box::new(move |dark| {
            if let Some(service) = weak.upgrade() {
                service.mac_changed(dark);
            }
        }));
        let weak = Arc::downgrade(&service);
        std::thread::Builder::new()
            .name("uimode-alarm".into())
            .spawn(move || alarms(weak))
            .expect("spawn the uimode alarm thread");
        service
    }

    fn bridge(&self) -> Option<Arc<Bridge>> {
        self.bridge.lock().unwrap().clone()
    }

    /// Runs `f` under the state lock, then its effects, in their turn.
    fn with<T>(&self, f: impl FnOnce(&Self, &mut State, &mut Vec<Effect>) -> T) -> T {
        let mut fx = Vec::new();
        let (result, ticket) = {
            let mut s = self.state.lock().unwrap();
            let result = f(self, &mut s, &mut fx);
            let ticket = (!fx.is_empty()).then(|| {
                s.tickets += 1;
                s.tickets - 1
            });
            (result, ticket)
        };
        if let Some(ticket) = ticket {
            let mut serving = self.turn.serving.lock().unwrap();
            while *serving != ticket {
                serving = self.turn.next.wait(serving).unwrap();
            }
            drop(serving);
            self.apply(fx);
            *self.turn.serving.lock().unwrap() += 1;
            self.turn.next.notify_all();
        }
        result
    }

    fn apply(&self, fx: Vec<Effect>) {
        let bridge = self.bridge();
        let mut invalidated = (false, false);
        for effect in fx {
            match effect {
                Effect::PutSecure(name, value, user) => {
                    if let Err(e) = self.settings.put_secure(name, &value, user) {
                        eprintln!("uimode: put {name}: {}", e.message);
                    }
                    continue;
                }
                Effect::InvalidateNightMode if invalidated.0 => continue,
                Effect::InvalidateCurrentModeType if invalidated.1 => continue,
                _ => {}
            }
            let Some(b) = &bridge else { continue };
            match effect {
                Effect::Configuration(ui_mode) => b.update_configuration(ui_mode),
                Effect::DockApp {
                    category,
                    may_start_app,
                    ui_mode,
                    apply,
                    start_dream_immediately,
                    dreams_disabled,
                } => {
                    let started =
                        category.is_some_and(|c| may_start_app && b.start_dock_app(c, ui_mode));
                    if apply {
                        b.update_configuration(ui_mode);
                    }
                    if category.is_some() && !started {
                        b.start_dream_if_docked(start_dream_immediately, dreams_disabled);
                    }
                }
                Effect::InvalidateNightMode => {
                    invalidated.0 = true;
                    b.invalidate_night_mode_cache();
                }
                Effect::InvalidateCurrentModeType => {
                    invalidated.1 = true;
                    b.invalidate_current_mode_type_cache();
                }
                Effect::DeviceTheme(theme) => b.set_device_theme(&theme),
                Effect::TwilightListening(on) => b.set_twilight_listening(on),
                Effect::CarModeBroadcast(on, priority, package) => {
                    b.send_car_mode_broadcast(on, priority, package)
                }
                Effect::ForegroundBroadcast(action) => b.send_foreground_broadcast(action),
                Effect::DockBroadcast(action, enable, disable) => {
                    b.send_dock_broadcast(action, enable, disable)
                }
                Effect::CarModeStatusBar(car) => b.set_car_mode_status_bar(car),
                Effect::KeepScreenOn(on) => b.set_keep_screen_on(on),
                Effect::PutSecure(..) => {}
            }
        }
    }

    // Settings (`Settings.Secure.get*ForUser`).

    fn secure(&self, name: &str, user: i32) -> Option<String> {
        self.settings.secure(name, user).unwrap_or_else(|e| {
            eprintln!("uimode: read {name}: {}", e.message);
            None
        })
    }

    fn secure_int(&self, name: &str, default: i32, user: i32) -> i32 {
        self.secure(name, user)
            .and_then(|v| v.parse().ok())
            .unwrap_or(default)
    }

    fn secure_long(&self, name: &str, default: i64, user: i32) -> i64 {
        self.secure(name, user)
            .and_then(|v| v.parse().ok())
            .unwrap_or(default)
    }

    fn secure_float(&self, name: &str, default: f32, user: i32) -> f32 {
        self.secure(name, user)
            .and_then(|v| crate::thermal::java_float_parse(&v))
            .unwrap_or(default)
    }

    fn check(&self, permission: &str, caller: Caller) -> bool {
        self.system
            .check_permission(permission, caller.pid, caller.uid)
            .unwrap_or(false)
    }

    // The bridge, attached when system_server's services are ready.

    fn attach(&self, handle: u32) {
        let mut data = Parcel::new();
        ibridge::GetUiModeBridge {
            host: Some(self.host),
        }
        .write(&mut data);
        let reply = match self
            .process
            .transact(handle, ibridge::GET_UI_MODE_BRIDGE, &data, false)
        {
            Ok(reply) => reply,
            Err(s) => {
                eprintln!("uimode: getUiModeBridge: status {s}");
                return;
            }
        };
        let Ok(Ok(Some(Binder::Handle(h)))) =
            ibridge::read_get_ui_mode_bridge_reply(&mut reply.reader())
        else {
            eprintln!("uimode: system_server keeps its own UiModeManagerService");
            return;
        };
        let bridge = Arc::new(Bridge {
            strong: self.process.strong(h),
        });
        drop(reply);
        let this = self.this.clone();
        self.process.link_to_death(
            &bridge.strong,
            Box::new(move || {
                if let Some(service) = this.upgrade() {
                    service.bridge.lock().unwrap().take();
                    service.state.lock().unwrap().system_ready = false;
                }
            }),
        );
        let Some(config) = bridge.config() else {
            return;
        };
        *self.bridge.lock().unwrap() = Some(bridge.clone());
        let this = self.this.upgrade().expect("the service lives while called");
        for &(uri, setting, user) in OBSERVED {
            if setting == Setting::ForceInvert && !config.force_invert_color {
                continue;
            }
            let node = self.process.add_callback(Arc::new(bridge::Observer {
                service: Arc::downgrade(&this),
                setting,
            }));
            if !bridge.register_content_observer(uri, node, user) {
                self.process.drop_callback(node);
            }
        }
        self.with(|this, s, fx| {
            s.config = config;
            // What system_server held is new: a new system_server has
            // none of it applied.
            s.set_ui_mode = 0;
            s.keeping_screen_on = false;
            s.twilight_listening = false;
            // `onStart`, with the Mac's appearance over what was persisted.
            s.current_user = USER_SYSTEM;
            this.verify_setup_wizard_completed(s, &bridge);
            this.update_night_mode_from_settings(s, USER_SYSTEM);
            this.take_mac(s, fx);
            this.update_system_properties(s, fx);
            // `onBootPhase(PHASE_SYSTEM_SERVICES_READY)`.
            s.system_ready = true;
            s.car_mode_enabled = s.dock_state == DOCK_CAR;
            this.update_configuration(s, fx);
            this.apply_configuration_externally(s, fx);
        });
    }

    /// `verifySetupWizardCompleted`: observes the setting until setup is
    /// complete.
    fn verify_setup_wizard_completed(&self, s: &mut State, bridge: &Bridge) {
        s.setup_complete = self.secure_int(USER_SETUP_COMPLETE, 0, USER_SYSTEM) == 1;
        if !s.setup_complete {
            let node = self.process.add_callback(Arc::new(bridge::Observer {
                service: self.this.clone(),
                setting: Setting::SetupComplete,
            }));
            if !bridge.register_content_observer(SETUP_COMPLETE_URI, node, USER_SYSTEM) {
                self.process.drop_callback(node);
            }
        }
    }

    fn dispatch(&self, call: &mut Call<'_>) -> Result<Option<Parcel>> {
        let caller = Caller {
            uid: call.sender_euid as i32,
            pid: call.sender_pid,
        };
        let r = &mut call.data;
        let mut reply = Parcel::new();
        match call.code {
            ium::ADD_CALLBACK => {
                let a = ium::AddCallback::read(r).map_err(bad_parcel)?;
                self.add_callback(caller, a.callback)?;
                ium::write_add_callback_reply(&mut reply);
            }
            ium::ENABLE_CAR_MODE => {
                let a = ium::EnableCarMode::read(r).map_err(bad_parcel)?;
                self.enable_car_mode(caller, a.flags, a.priority, a.calling_package)?;
                ium::write_enable_car_mode_reply(&mut reply);
            }
            ium::DISABLE_CAR_MODE => {
                let a = ium::DisableCarMode::read(r).map_err(bad_parcel)?;
                self.disable_car_mode(caller, a.flags, None)?;
                ium::write_disable_car_mode_reply(&mut reply);
            }
            ium::DISABLE_CAR_MODE_BY_CALLING_PACKAGE => {
                let a = ium::DisableCarModeByCallingPackage::read(r).map_err(bad_parcel)?;
                self.disable_car_mode(caller, a.flags, a.calling_package)?;
                ium::write_disable_car_mode_by_calling_package_reply(&mut reply);
            }
            ium::GET_CURRENT_MODE_TYPE => {
                ium::GetCurrentModeType::read(r).map_err(bad_parcel)?;
                let mode = self.state.lock().unwrap().cur_ui_mode & UI_MODE_TYPE_MASK;
                ium::write_get_current_mode_type_reply(&mut reply, mode);
            }
            ium::SET_NIGHT_MODE => {
                let mode = ium::SetNightMode::read(r).map_err(bad_parcel)?.mode;
                // MODE_NIGHT_CUSTOM is a schedule unless said otherwise.
                let custom = if mode == MODE_NIGHT_CUSTOM {
                    CUSTOM_TYPE_SCHEDULE
                } else {
                    CUSTOM_TYPE_UNKNOWN
                };
                self.set_night_mode_internal(caller, mode, custom)?;
                ium::write_set_night_mode_reply(&mut reply);
            }
            ium::GET_NIGHT_MODE => {
                ium::GetNightMode::read(r).map_err(bad_parcel)?;
                let mode = self.state.lock().unwrap().night_mode;
                ium::write_get_night_mode_reply(&mut reply, mode);
            }
            ium::SET_NIGHT_MODE_CUSTOM_TYPE => {
                let a = ium::SetNightModeCustomType::read(r).map_err(bad_parcel)?;
                self.system
                    .enforce_permission(MODIFY_DAY_NIGHT_MODE, caller.pid, caller.uid)?;
                self.set_night_mode_internal(caller, MODE_NIGHT_CUSTOM, a.night_mode_custom_type)?;
                ium::write_set_night_mode_custom_type_reply(&mut reply);
            }
            ium::GET_NIGHT_MODE_CUSTOM_TYPE => {
                ium::GetNightModeCustomType::read(r).map_err(bad_parcel)?;
                self.system
                    .enforce_permission(MODIFY_DAY_NIGHT_MODE, caller.pid, caller.uid)?;
                let t = self.state.lock().unwrap().custom_type;
                ium::write_get_night_mode_custom_type_reply(&mut reply, t);
            }
            ium::SET_ATTENTION_MODE_THEME_OVERLAY => {
                let a = ium::SetAttentionModeThemeOverlay::read(r).map_err(bad_parcel)?;
                self.system
                    .enforce_permission(MODIFY_DAY_NIGHT_MODE, caller.pid, caller.uid)?;
                let overlay = a.attention_mode_theme_overlay_type;
                self.with(|this, s, fx| {
                    if s.attention != overlay {
                        s.attention = overlay;
                        this.update_locked(s, fx, 0, 0);
                    }
                });
                ium::write_set_attention_mode_theme_overlay_reply(&mut reply);
            }
            ium::GET_ATTENTION_MODE_THEME_OVERLAY => {
                ium::GetAttentionModeThemeOverlay::read(r).map_err(bad_parcel)?;
                self.system
                    .enforce_permission(MODIFY_DAY_NIGHT_MODE, caller.pid, caller.uid)?;
                let overlay = self.state.lock().unwrap().attention;
                ium::write_get_attention_mode_theme_overlay_reply(&mut reply, overlay);
            }
            ium::SET_APPLICATION_NIGHT_MODE => {
                let mode = ium::SetApplicationNightMode::read(r)
                    .map_err(bad_parcel)?
                    .mode;
                let night = match mode {
                    MODE_NIGHT_YES => UI_MODE_NIGHT_YES,
                    MODE_NIGHT_NO => UI_MODE_NIGHT_NO,
                    MODE_NIGHT_AUTO | MODE_NIGHT_CUSTOM => 0,
                    _ => return Err(Exception::illegal_argument(format!("Unknown mode: {mode}"))),
                };
                if let Some(b) = self.bridge() {
                    b.set_application_night_mode(caller.pid, caller.uid, night);
                }
                ium::write_set_application_night_mode_reply(&mut reply);
            }
            ium::IS_UI_MODE_LOCKED => {
                ium::IsUiModeLocked::read(r).map_err(bad_parcel)?;
                let locked = self.state.lock().unwrap().config.ui_mode_locked;
                ium::write_is_ui_mode_locked_reply(&mut reply, locked);
            }
            ium::IS_NIGHT_MODE_LOCKED => {
                ium::IsNightModeLocked::read(r).map_err(bad_parcel)?;
                // The Mac manages night mode.
                ium::write_is_night_mode_locked_reply(&mut reply, true);
            }
            ium::SET_NIGHT_MODE_ACTIVATED_FOR_CUSTOM_MODE => {
                let a = ium::SetNightModeActivatedForCustomMode::read(r).map_err(bad_parcel)?;
                let done = self.set_night_mode_activated(
                    caller,
                    Some(a.night_mode_custom),
                    a.active,
                    false,
                );
                ium::write_set_night_mode_activated_for_custom_mode_reply(&mut reply, done);
            }
            ium::SET_NIGHT_MODE_ACTIVATED => {
                let a = ium::SetNightModeActivated::read(r).map_err(bad_parcel)?;
                let done = self.set_night_mode_activated(caller, None, a.active, true);
                ium::write_set_night_mode_activated_reply(&mut reply, done);
            }
            ium::GET_CUSTOM_NIGHT_MODE_START => {
                ium::GetCustomNightModeStart::read(r).map_err(bad_parcel)?;
                let t = self.state.lock().unwrap().custom_start;
                ium::write_get_custom_night_mode_start_reply(&mut reply, t);
            }
            ium::SET_CUSTOM_NIGHT_MODE_START => {
                let a = ium::SetCustomNightModeStart::read(r).map_err(bad_parcel)?;
                self.set_custom_time(caller, true, a.time);
                ium::write_set_custom_night_mode_start_reply(&mut reply);
            }
            ium::GET_CUSTOM_NIGHT_MODE_END => {
                ium::GetCustomNightModeEnd::read(r).map_err(bad_parcel)?;
                let t = self.state.lock().unwrap().custom_end;
                ium::write_get_custom_night_mode_end_reply(&mut reply, t);
            }
            ium::SET_CUSTOM_NIGHT_MODE_END => {
                let a = ium::SetCustomNightModeEnd::read(r).map_err(bad_parcel)?;
                self.set_custom_time(caller, false, a.time);
                ium::write_set_custom_night_mode_end_reply(&mut reply);
            }
            ium::REQUEST_PROJECTION => {
                let a = ium::RequestProjection::read(r).map_err(bad_parcel)?;
                let done = self.request_projection(
                    caller,
                    a.binder,
                    a.projection_type,
                    a.calling_package,
                )?;
                ium::write_request_projection_reply(&mut reply, done);
            }
            ium::RELEASE_PROJECTION => {
                let a = ium::ReleaseProjection::read(r).map_err(bad_parcel)?;
                self.assert_legit(caller, a.calling_package.as_deref())?;
                assert_single_projection_type(a.projection_type)?;
                self.enforce_projection_permission(caller, a.projection_type)?;
                let package = a.calling_package.unwrap_or_default();
                let done = self.release_projection_unchecked(a.projection_type, &package);
                ium::write_release_projection_reply(&mut reply, done);
            }
            ium::ADD_ON_PROJECTION_STATE_CHANGED_LISTENER => {
                let a = ium::AddOnProjectionStateChangedListener::read(r).map_err(bad_parcel)?;
                self.system
                    .enforce_permission(READ_PROJECTION_STATE, caller.pid, caller.uid)?;
                self.add_projection_listener(a.listener, a.projection_type)?;
                ium::write_add_on_projection_state_changed_listener_reply(&mut reply);
            }
            ium::REMOVE_ON_PROJECTION_STATE_CHANGED_LISTENER => {
                let a = ium::RemoveOnProjectionStateChangedListener::read(r).map_err(bad_parcel)?;
                self.system
                    .enforce_permission(READ_PROJECTION_STATE, caller.pid, caller.uid)?;
                self.remove_projection_listener(a.listener)?;
                ium::write_remove_on_projection_state_changed_listener_reply(&mut reply);
            }
            ium::GET_PROJECTING_PACKAGES => {
                let a = ium::GetProjectingPackages::read(r).map_err(bad_parcel)?;
                self.system
                    .enforce_permission(READ_PROJECTION_STATE, caller.pid, caller.uid)?;
                let (_, packages) =
                    Self::projecting(&self.state.lock().unwrap(), a.projection_type);
                let packages = Some(packages.into_iter().map(Some).collect());
                ium::write_get_projecting_packages_reply(&mut reply, &packages);
            }
            ium::GET_ACTIVE_PROJECTION_TYPES => {
                ium::GetActiveProjectionTypes::read(r).map_err(bad_parcel)?;
                self.system
                    .enforce_permission(READ_PROJECTION_STATE, caller.pid, caller.uid)?;
                let (types, _) = Self::projecting(&self.state.lock().unwrap(), -1);
                ium::write_get_active_projection_types_reply(&mut reply, types);
            }
            ium::GET_CONTRAST => {
                ium::GetContrast::read(r).map_err(bad_parcel)?;
                let contrast = self.contrast(&mut self.state.lock().unwrap());
                ium::write_get_contrast_reply(&mut reply, contrast);
            }
            ium::GET_FORCE_INVERT_STATE => {
                ium::GetForceInvertState::read(r).map_err(bad_parcel)?;
                let state = self.force_invert(&mut self.state.lock().unwrap());
                ium::write_get_force_invert_state_reply(&mut reply, state);
            }
            DUMP_TRANSACTION => {
                self.dump(call);
                reply.write_no_exception();
            }
            SHELL_COMMAND_TRANSACTION => {
                let command = ShellCommand::read(&self.process, r).map_err(bad_parcel)?;
                if command.has_output() {
                    self.shell_command(caller, command);
                }
                reply.write_no_exception();
            }
            _ => return Ok(None),
        }
        Ok(Some(reply))
    }
}

/// An exception as its `toString` prints it.
fn java_exception(e: &Exception) -> String {
    let class = match e.code {
        aim_binder_host::parcel::EX_SECURITY => "java.lang.SecurityException",
        aim_binder_host::parcel::EX_ILLEGAL_ARGUMENT => "java.lang.IllegalArgumentException",
        EX_NULL_POINTER => "java.lang.NullPointerException",
        _ => "java.lang.IllegalStateException",
    };
    format!("{class}: {}", e.message)
}

impl Service for UiModeManagerService {
    fn descriptor(&self) -> &str {
        ium::DESCRIPTOR
    }

    fn transact(&self, call: &mut Call<'_>) -> Reply {
        match self.dispatch(call) {
            Ok(Some(reply)) => Ok(reply),
            Ok(None) => Err(UNKNOWN_TRANSACTION),
            Err(exception) => {
                let mut reply = Parcel::new();
                reply.write_exception(&exception);
                Ok(reply)
            }
        }
    }

    fn accepts_fds(&self) -> bool {
        // A dump's fd, a shell command's streams.
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn night_modes_print_as_the_shell_does() {
        assert_eq!(night_mode_str(MODE_NIGHT_YES, -1), "yes");
        assert_eq!(
            night_mode_str(MODE_NIGHT_CUSTOM, CUSTOM_TYPE_BEDTIME),
            "custom_bedtime"
        );
        assert_eq!(night_mode_str(MODE_NIGHT_CUSTOM, -1), "unknown");
        assert_eq!(night_mode_str(7, -1), "unknown");
    }

    #[test]
    fn night_mode_sets_one_night_bit() {
        assert_eq!(computed_ui_mode(0x01, true), 0x21);
        assert_eq!(computed_ui_mode(0x21, false), 0x11);
        assert_eq!(computed_ui_mode(0x13, true), 0x23);
    }

    #[test]
    fn projection_types_are_single_bits() {
        assert!(assert_single_projection_type(1).is_ok());
        assert!(assert_single_projection_type(0).is_err());
        assert!(assert_single_projection_type(3).is_err());
        assert!(assert_single_projection_type(-1).is_err());
    }

    #[test]
    fn times_are_within_the_day() {
        assert_eq!(valid_time(0), Some(0));
        assert_eq!(
            valid_time(time::MICROS_PER_DAY - 1),
            Some(time::MICROS_PER_DAY - 1)
        );
        assert_eq!(valid_time(time::MICROS_PER_DAY), None);
        assert_eq!(valid_time(-1), None);
    }
}
