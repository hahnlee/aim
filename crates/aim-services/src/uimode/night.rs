//! Night mode: its sources, schedules and the configuration it becomes.

use super::*;

impl UiModeManagerService {
    // The Mac.

    pub(super) fn mac_changed(&self, dark: bool) {
        self.with(|this, s, fx| {
            s.mac_dark = dark;
            if s.system_ready && this.take_mac(s, fx) {
                this.update_locked(s, fx, 0, 0);
            }
        });
    }

    /// The Mac's appearance as the night mode, set as `setNightMode` sets
    /// one, by the system; whether it changed.
    pub(super) fn take_mac(&self, s: &mut State, fx: &mut Vec<Effect>) -> bool {
        let mode = if s.mac_dark {
            MODE_NIGHT_YES
        } else {
            MODE_NIGHT_NO
        };
        if s.night_mode == mode && s.custom_type == CUSTOM_TYPE_UNKNOWN {
            return false;
        }
        if s.night_mode == MODE_NIGHT_AUTO || s.night_mode == MODE_NIGHT_CUSTOM {
            s.wait_for_device_inactive = false;
            self.cancel_alarm(s);
        }
        s.custom_type = CUSTOM_TYPE_UNKNOWN;
        set_night_mode(s, fx, mode);
        reset_override(s, fx);
        persist_night_mode(s, fx, s.current_user);
        true
    }

    // The original's state machine, under the state lock.

    /// `updateNightModeFromSettingsLocked`.
    pub(super) fn update_night_mode_from_settings(&self, s: &mut State, user: i32) {
        if s.car_mode_enabled || s.config.car || !s.setup_complete {
            return;
        }
        let mode = self.secure_int(UI_NIGHT_MODE, s.night_mode, user);
        s.night_mode = mode;
        s.custom_type = self.secure_int(UI_NIGHT_MODE_CUSTOM_TYPE, CUSTOM_TYPE_UNKNOWN, user);
        s.override_on = self.secure_int(UI_NIGHT_MODE_OVERRIDE_ON, 0, user) != 0;
        s.override_off = self.secure_int(UI_NIGHT_MODE_OVERRIDE_OFF, 0, user) != 0;
        s.custom_start =
            valid_time(self.secure_long(DARK_THEME_CUSTOM_START_TIME, DEFAULT_CUSTOM_START, user))
                .unwrap_or(DEFAULT_CUSTOM_START);
        s.custom_end =
            valid_time(self.secure_long(DARK_THEME_CUSTOM_END_TIME, DEFAULT_CUSTOM_END, user))
                .unwrap_or(DEFAULT_CUSTOM_END);
        if s.night_mode == MODE_NIGHT_AUTO {
            s.computed_night_mode = self.secure_int(UI_NIGHT_MODE_LAST_COMPUTED, 0, user) != 0;
        }
    }

    /// `updateSystemProperties`: `persist.sys.theme`.
    pub(super) fn update_system_properties(&self, s: &State, fx: &mut Vec<Effect>) {
        let mut mode = self.secure_int(UI_NIGHT_MODE, s.night_mode, USER_SYSTEM);
        if mode == MODE_NIGHT_AUTO || mode == MODE_NIGHT_CUSTOM {
            mode = MODE_NIGHT_YES;
        }
        fx.push(Effect::DeviceTheme(mode.to_string()));
    }

    /// `shouldApplyAutomaticChangesImmediately`.
    pub(super) fn apply_immediately(&self, s: &State) -> bool {
        s.config.car
            || s.custom_type == CUSTOM_TYPE_BEDTIME
            || !self.bridge().is_none_or(|b| b.is_device_active())
    }

    /// `registerDeviceInactiveListenerLocked`.
    pub(super) fn register_device_inactive(&self, s: &mut State) {
        if !s.power_save {
            s.wait_for_device_inactive = true;
        }
    }

    /// `updateConfigurationLocked`.
    pub(super) fn update_configuration(&self, s: &mut State, fx: &mut Vec<Effect>) {
        let mut ui_mode = s.config.default_ui_mode_type;
        if s.config.ui_mode_locked {
        } else if s.config.television {
            ui_mode = UI_MODE_TYPE_TELEVISION;
        } else if s.config.watch {
            ui_mode = UI_MODE_TYPE_WATCH;
        } else if s.car_mode_enabled {
            ui_mode = UI_MODE_TYPE_CAR;
        } else if is_desk(s.dock_state) {
            ui_mode = UI_MODE_TYPE_DESK;
        } else if s.vr_headset {
            ui_mode = UI_MODE_TYPE_VR_HEADSET;
        }
        if s.night_mode == MODE_NIGHT_YES || s.night_mode == MODE_NIGHT_NO {
            update_computed_night_mode(s, fx, s.night_mode == MODE_NIGHT_YES);
        }
        if s.night_mode == MODE_NIGHT_AUTO {
            if !s.twilight_listening {
                s.twilight_listening = true;
                fx.push(Effect::TwilightListening(true));
            }
            let twilight = self.bridge().and_then(|b| b.twilight());
            let activate = twilight.unwrap_or(s.computed_night_mode);
            update_computed_night_mode(s, fx, activate);
        } else if s.twilight_listening {
            s.twilight_listening = false;
            fx.push(Effect::TwilightListening(false));
        }
        if s.night_mode == MODE_NIGHT_CUSTOM {
            if s.custom_type == CUSTOM_TYPE_BEDTIME {
                update_computed_night_mode(s, fx, s.last_bedtime_requested);
            } else {
                s.time_changes = true;
                let activate = compute_custom(s);
                update_computed_night_mode(s, fx, activate);
                self.schedule_next_custom_time(s);
            }
        } else {
            s.time_changes = false;
        }
        if s.power_save && !s.car_mode_enabled && !s.config.car {
            ui_mode &= !UI_MODE_NIGHT_NO;
            ui_mode |= UI_MODE_NIGHT_YES;
        } else {
            ui_mode = computed_ui_mode(ui_mode, s.computed_night_mode);
        }
        s.cur_ui_mode = ui_mode;
        fx.push(Effect::InvalidateCurrentModeType);
        if !s.holding_configuration && (!s.wait_for_device_inactive || s.power_save) {
            s.configuration = ui_mode;
        }
    }

    /// `applyConfigurationExternallyLocked`.
    pub(super) fn apply_configuration_externally(&self, s: &mut State, fx: &mut Vec<Effect>) {
        if s.set_ui_mode != s.configuration {
            s.set_ui_mode = s.configuration;
            fx.push(Effect::Configuration(s.configuration));
        }
    }

    /// `scheduleNextCustomTimeListener`.
    fn schedule_next_custom_time(&self, s: &mut State) {
        self.cancel_alarm(s);
        let next = if compute_custom(s) {
            time::next(s.custom_end)
        } else {
            time::next(s.custom_start)
        };
        let (_, now) = time::now();
        let delay = Duration::from_micros((next - now).max(0) as u64);
        s.alarm += 1;
        *self.alarm_at.lock().unwrap() = Some((Instant::now() + delay, s.alarm));
        self.alarm.notify_all();
    }

    fn cancel_alarm(&self, s: &mut State) {
        s.alarm += 1;
        *self.alarm_at.lock().unwrap() = None;
    }

    /// `updateCustomTimeLocked`.
    pub(super) fn update_custom_time(&self, s: &mut State, fx: &mut Vec<Effect>) {
        if s.night_mode != MODE_NIGHT_CUSTOM {
            return;
        }
        if self.apply_immediately(s) {
            self.update_locked(s, fx, 0, 0);
        } else {
            self.register_device_inactive(s);
        }
        self.schedule_next_custom_time(s);
    }

    /// `onCustomTimeUpdated`.
    fn custom_time_updated(&self, s: &mut State, fx: &mut Vec<Effect>, user: i32) {
        persist_night_mode(s, fx, user);
        if s.night_mode != MODE_NIGHT_CUSTOM {
            return;
        }
        if self.apply_immediately(s) {
            s.wait_for_device_inactive = false;
            self.update_locked(s, fx, 0, 0);
        } else {
            self.register_device_inactive(s);
        }
    }

    /// `updateLocked`.
    pub(super) fn update_locked(
        &self,
        s: &mut State,
        fx: &mut Vec<Effect>,
        enable: i32,
        disable: i32,
    ) {
        let mut action = None;
        let mut old_action = None;
        if s.last_broadcast_state == DOCK_CAR {
            fx.push(Effect::CarModeStatusBar(s.car_mode_enabled));
            old_action = Some(ACTION_EXIT_CAR_MODE);
        } else if is_desk(s.last_broadcast_state) {
            old_action = Some(ACTION_EXIT_DESK_MODE);
        }
        if s.car_mode_enabled {
            if s.last_broadcast_state != DOCK_CAR {
                fx.push(Effect::CarModeStatusBar(s.car_mode_enabled));
                if let Some(old) = old_action {
                    fx.push(Effect::ForegroundBroadcast(old));
                }
                s.last_broadcast_state = DOCK_CAR;
                action = Some(ACTION_ENTER_CAR_MODE);
            }
        } else if is_desk(s.dock_state) {
            if !is_desk(s.last_broadcast_state) {
                if let Some(old) = old_action {
                    fx.push(Effect::ForegroundBroadcast(old));
                }
                s.last_broadcast_state = s.dock_state;
                action = Some(ACTION_ENTER_DESK_MODE);
            }
        } else {
            s.last_broadcast_state = DOCK_UNDOCKED;
            action = old_action;
        }
        if let Some(action) = action {
            // The ordered broadcast; its result starts the dock app, and
            // the configuration waits for it.
            fx.push(Effect::DockBroadcast(action, enable, disable));
            s.holding_configuration = true;
            self.update_configuration(s, fx);
        } else {
            let category = if s.car_mode_enabled {
                (s.config.enable_car_dock_launch && enable & ENABLE_CAR_MODE_GO_CAR_HOME != 0)
                    .then_some(CATEGORY_CAR_DOCK)
            } else if is_desk(s.dock_state) {
                (enable & ENABLE_CAR_MODE_GO_CAR_HOME != 0).then_some(CATEGORY_DESK_DOCK)
            } else {
                (disable & DISABLE_CAR_MODE_GO_HOME != 0).then_some(CATEGORY_HOME)
            };
            self.send_configuration_and_start_dream_or_dock_app(s, fx, category);
        }
        // Keeps the screen on while charging in car mode (or desk mode, as
        // the original compares the whole UI mode with the desk type).
        let keep = s.charging
            && ((s.car_mode_enabled
                && s.config.car_mode_keeps_screen_on
                && s.car_mode_enable_flags & ENABLE_CAR_MODE_ALLOW_SLEEP == 0)
                || (s.cur_ui_mode == UI_MODE_TYPE_DESK && s.config.desk_mode_keeps_screen_on));
        if keep != s.keeping_screen_on {
            s.keeping_screen_on = keep;
            fx.push(Effect::KeepScreenOn(keep));
        }
    }

    /// `updateAfterBroadcastLocked`.
    pub(super) fn update_after_broadcast(
        &self,
        s: &mut State,
        fx: &mut Vec<Effect>,
        action: &str,
        enable: i32,
        disable: i32,
    ) {
        let category = match action {
            ACTION_ENTER_CAR_MODE => (s.config.enable_car_dock_launch
                && enable & ENABLE_CAR_MODE_GO_CAR_HOME != 0)
                .then_some(CATEGORY_CAR_DOCK),
            ACTION_ENTER_DESK_MODE => {
                (enable & ENABLE_CAR_MODE_GO_CAR_HOME != 0).then_some(CATEGORY_DESK_DOCK)
            }
            _ => (disable & DISABLE_CAR_MODE_GO_HOME != 0).then_some(CATEGORY_HOME),
        };
        self.send_configuration_and_start_dream_or_dock_app(s, fx, category);
    }

    /// `sendConfigurationAndStartDreamOrDockAppLocked`.
    fn send_configuration_and_start_dream_or_dock_app(
        &self,
        s: &mut State,
        fx: &mut Vec<Effect>,
        category: Option<&'static str>,
    ) {
        s.holding_configuration = false;
        self.update_configuration(s, fx);
        let apply = s.set_ui_mode != s.configuration;
        s.set_ui_mode = s.configuration;
        fx.push(Effect::DockApp {
            category,
            // `shouldStartDockApp`: never on a watch before setup completes.
            may_start_app: !s.config.watch || s.setup_complete,
            ui_mode: s.configuration,
            apply,
            start_dream_immediately: s.config.start_dream_immediately_on_dock,
            dreams_disabled: s.config.dreams_disabled_by_ambient_mode_suppression,
        });
    }

    /// `setNightModeInternal`.
    pub(super) fn set_night_mode_internal(
        &self,
        caller: Caller,
        mode: i32,
        custom_type: i32,
    ) -> Result<()> {
        if !self.check(MODIFY_DAY_NIGHT_MODE, caller) {
            // Night mode is locked: the system manages it.
            eprintln!("uimode: Night mode locked, requires MODIFY_DAY_NIGHT_MODE permission");
            return Ok(());
        }
        match mode {
            MODE_NIGHT_NO | MODE_NIGHT_YES | MODE_NIGHT_AUTO => {}
            MODE_NIGHT_CUSTOM
                if custom_type == CUSTOM_TYPE_SCHEDULE || custom_type == CUSTOM_TYPE_BEDTIME => {}
            MODE_NIGHT_CUSTOM => {
                return Err(Exception::illegal_argument(format!(
                    "Can't set the custom type to {custom_type}"
                )));
            }
            _ => return Err(Exception::illegal_argument(format!("Unknown mode: {mode}"))),
        }
        let user = caller.user();
        self.with(|this, s, fx| {
            if s.night_mode == mode && s.custom_type == custom_type {
                return;
            }
            if s.night_mode == MODE_NIGHT_AUTO || s.night_mode == MODE_NIGHT_CUSTOM {
                s.wait_for_device_inactive = false;
                this.cancel_alarm(s);
            }
            s.custom_type = if mode == MODE_NIGHT_CUSTOM {
                custom_type
            } else {
                CUSTOM_TYPE_UNKNOWN
            };
            set_night_mode(s, fx, mode);
            reset_override(s, fx);
            persist_night_mode(s, fx, user);
            // On screen off otherwise.
            if (mode != MODE_NIGHT_AUTO && mode != MODE_NIGHT_CUSTOM) || this.apply_immediately(s) {
                s.wait_for_device_inactive = false;
                this.update_locked(s, fx, 0, 0);
            } else {
                this.register_device_inactive(s);
            }
        });
        Ok(())
    }

    /// `setNightModeActivatedForModeInternal`.
    pub(super) fn set_night_mode_activated(
        &self,
        caller: Caller,
        custom_type: Option<i32>,
        active: bool,
        user_interaction: bool,
    ) -> bool {
        if !self.check(MODIFY_DAY_NIGHT_MODE, caller) {
            eprintln!("uimode: Night mode locked, requires MODIFY_DAY_NIGHT_MODE permission");
            return false;
        }
        let current = self.state.lock().unwrap().current_user;
        if caller.user() != current && !self.check(INTERACT_ACROSS_USERS, caller) {
            eprintln!(
                "uimode: Target user is not current user, INTERACT_ACROSS_USERS permission is required"
            );
            return false;
        }
        self.with(|this, s, fx| {
            let custom_type = custom_type.unwrap_or(s.custom_type);
            // Kept, so a later switch to bedtime needs no notice.
            if custom_type == CUSTOM_TYPE_BEDTIME {
                s.last_bedtime_requested = active;
            }
            if custom_type != s.custom_type {
                return false;
            }
            if s.night_mode == MODE_NIGHT_AUTO || s.night_mode == MODE_NIGHT_CUSTOM {
                s.wait_for_device_inactive = false;
                s.override_off = !active;
                s.override_on = active;
                s.override_user = s.current_user;
                persist_night_mode_overrides(s, fx, s.current_user);
            } else if s.night_mode == MODE_NIGHT_NO && active {
                set_night_mode(s, fx, MODE_NIGHT_YES);
            } else if s.night_mode == MODE_NIGHT_YES && !active {
                set_night_mode(s, fx, MODE_NIGHT_NO);
            }
            if user_interaction {
                // Toggling dark theme ends attention mode.
                s.attention = ATTENTION_OFF;
            }
            this.update_configuration(s, fx);
            this.apply_configuration_externally(s, fx);
            persist_night_mode(s, fx, s.current_user);
            true
        })
    }

    /// `setCustomNightModeStart` and `End`.
    pub(super) fn set_custom_time(&self, caller: Caller, start: bool, time: i64) {
        if !self.check(MODIFY_DAY_NIGHT_MODE, caller) {
            let which = if start { "start" } else { "end" };
            eprintln!("uimode: Set custom time {which}, requires MODIFY_DAY_NIGHT_MODE permission");
            return;
        }
        let user = caller.user();
        self.with(|this, s, fx| {
            // `LocalTime.ofNanoOfDay(time * 1000)` throws out of the day.
            let Some(time) = valid_time(time) else {
                s.wait_for_device_inactive = false;
                return;
            };
            if start {
                s.custom_start = time;
                persist_night_mode(s, fx, user);
            } else {
                s.custom_end = time;
            }
            this.custom_time_updated(s, fx, user);
        });
    }
}

/// A time of the day in microseconds, as `LocalTime.ofNanoOfDay(t * 1000)`
/// takes it.
pub(super) fn valid_time(micros: i64) -> Option<i64> {
    let nanos = micros.wrapping_mul(1000);
    (0..time::MICROS_PER_DAY * 1000)
        .contains(&nanos)
        .then_some(nanos / 1000)
}

/// `mNightMode.set`, which invalidates the clients' cache.
fn set_night_mode(s: &mut State, fx: &mut Vec<Effect>, mode: i32) {
    s.night_mode = mode;
    fx.push(Effect::InvalidateNightMode);
}

/// `persistNightMode`: not in car mode.
fn persist_night_mode(s: &State, fx: &mut Vec<Effect>, user: i32) {
    if s.car_mode_enabled || s.config.car {
        return;
    }
    fx.push(Effect::PutSecure(
        UI_NIGHT_MODE,
        s.night_mode.to_string(),
        user,
    ));
    fx.push(Effect::PutSecure(
        UI_NIGHT_MODE_CUSTOM_TYPE,
        s.custom_type.to_string(),
        user,
    ));
    fx.push(Effect::PutSecure(
        DARK_THEME_CUSTOM_START_TIME,
        s.custom_start.to_string(),
        user,
    ));
    fx.push(Effect::PutSecure(
        DARK_THEME_CUSTOM_END_TIME,
        s.custom_end.to_string(),
        user,
    ));
}

/// `persistNightModeOverrides`: not in car mode.
fn persist_night_mode_overrides(s: &State, fx: &mut Vec<Effect>, user: i32) {
    if s.car_mode_enabled || s.config.car {
        return;
    }
    let flag = |b: bool| if b { "1" } else { "0" }.to_string();
    fx.push(Effect::PutSecure(
        UI_NIGHT_MODE_OVERRIDE_ON,
        flag(s.override_on),
        user,
    ));
    fx.push(Effect::PutSecure(
        UI_NIGHT_MODE_OVERRIDE_OFF,
        flag(s.override_off),
        user,
    ));
}

/// `persistComputedNightMode`.
pub(super) fn persist_computed_night_mode(s: &State, fx: &mut Vec<Effect>, user: i32) {
    let computed = if s.computed_night_mode { "1" } else { "0" };
    fx.push(Effect::PutSecure(
        UI_NIGHT_MODE_LAST_COMPUTED,
        computed.into(),
        user,
    ));
}

/// `resetNightModeOverrideLocked`.
fn reset_override(s: &mut State, fx: &mut Vec<Effect>) {
    if s.override_off || s.override_on {
        s.override_off = false;
        s.override_on = false;
        persist_night_mode_overrides(s, fx, s.override_user);
        s.override_user = USER_SYSTEM;
    }
}

/// `updateComputedNightModeLocked`.
fn update_computed_night_mode(s: &mut State, fx: &mut Vec<Effect>, activate: bool) {
    let mut computed = activate;
    let automatic = s.night_mode != MODE_NIGHT_YES && s.night_mode != MODE_NIGHT_NO;
    if automatic {
        if s.override_on && !computed {
            computed = true;
        } else if s.override_off && computed {
            computed = false;
        }
    }
    s.computed_night_mode = match s.attention {
        ATTENTION_NIGHT => true,
        ATTENTION_DAY => false,
        _ => computed,
    };
    // Overrides last until the schedule agrees; a fixed mode has none.
    if !automatic {
        reset_override(s, fx);
    }
}

/// `getComputedUiModeConfiguration`.
pub(super) fn computed_ui_mode(mut ui_mode: i32, night: bool) -> i32 {
    ui_mode |= if night {
        UI_MODE_NIGHT_YES
    } else {
        UI_MODE_NIGHT_NO
    };
    ui_mode &= if night {
        !UI_MODE_NIGHT_NO
    } else {
        !UI_MODE_NIGHT_YES
    };
    ui_mode
}

/// `computeCustomNightMode`.
fn compute_custom(s: &State) -> bool {
    time::is_between(time::now().0, s.custom_start, s.custom_end)
}

/// Runs the custom schedule's alarm while the service lives.
pub(super) fn alarms(service: Weak<UiModeManagerService>) {
    loop {
        let Some(s) = service.upgrade() else { return };
        let mut at = s.alarm_at.lock().unwrap();
        let fired = match *at {
            Some((due, generation)) if due <= Instant::now() => {
                *at = None;
                Some(generation)
            }
            Some((due, _)) => {
                let wait = due - Instant::now();
                drop(
                    s.alarm
                        .wait_timeout(at, wait.min(Duration::from_secs(60)))
                        .unwrap(),
                );
                None
            }
            None => {
                drop(s.alarm.wait_timeout(at, Duration::from_secs(60)).unwrap());
                None
            }
        };
        if let Some(generation) = fired {
            s.alarm_fired(generation);
        }
    }
}
