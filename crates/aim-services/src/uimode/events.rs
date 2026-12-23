//! Contrast, force invert, and what other services report.

use super::night::persist_computed_night_mode;
use super::*;

impl UiModeManagerService {
    /// `updateContrastLocked`: whether the current user's contrast changed.
    fn update_contrast(&self, s: &mut State) -> bool {
        let contrast = self.secure_float(CONTRAST_LEVEL, 0.0, s.current_user);
        let old = s
            .contrasts
            .get(&s.current_user)
            .copied()
            .unwrap_or(f32::MAX);
        if (old - contrast).abs() >= 1e-10 {
            s.contrasts.insert(s.current_user, contrast);
            return true;
        }
        false
    }

    /// `getContrastLocked`.
    pub(super) fn contrast(&self, s: &mut State) -> f32 {
        if !s.contrasts.contains_key(&s.current_user) {
            self.update_contrast(s);
        }
        s.contrasts.get(&s.current_user).copied().unwrap_or(0.0)
    }

    /// `updateForceInvertStateLocked`.
    fn update_force_invert(&self, s: &mut State) -> bool {
        let state = if !s.config.force_invert_color
            || !self
                .bridge()
                .is_some_and(|b| b.is_system_ui_in_dark_theme())
            || self.secure_int(FORCE_INVERT_COLOR_ENABLED, 0, s.current_user) != 1
        {
            FORCE_INVERT_OFF
        } else {
            FORCE_INVERT_DARK
        };
        if s.force_invert.get(&s.current_user) != Some(&state) {
            s.force_invert.insert(s.current_user, state);
            return true;
        }
        false
    }

    /// `getForceInvertStateLocked`.
    pub(super) fn force_invert(&self, s: &mut State) -> i32 {
        if !s.force_invert.contains_key(&s.current_user) && s.system_ready {
            self.update_force_invert(s);
        }
        s.force_invert
            .get(&s.current_user)
            .copied()
            .unwrap_or(FORCE_INVERT_OFF)
    }

    /// Tells the current user's callbacks, one-way.
    fn notify_callbacks(&self, s: &State, code: u32, write: impl Fn(&mut Parcel)) {
        let mut data = Parcel::new();
        write(&mut data);
        for l in s.callbacks.get(&s.current_user).into_iter().flatten() {
            let _ = l.strong.transact(code, &data, true);
        }
    }

    // Changes from system_server and the settings.

    pub(super) fn on_setting_changed(&self, setting: Setting, self_change: bool) {
        match setting {
            Setting::NightMode => {
                self.with(|this, s, fx| this.update_system_properties(s, fx));
                self.update_force_invert_states();
            }
            Setting::ForceInvert => self.update_force_invert_states(),
            Setting::Contrast => self.with(|this, s, _| {
                if this.update_contrast(s) {
                    let contrast = this.contrast(s);
                    this.notify_callbacks(s, callback::NOTIFY_CONTRAST_CHANGED, |p| {
                        callback::NotifyContrastChanged { contrast }.write(p)
                    });
                }
            }),
            Setting::SetupComplete => self.with(|this, s, fx| {
                if s.setup_complete
                    || self_change
                    || this.secure_int(USER_SETUP_COMPLETE, 0, USER_SYSTEM) != 1
                {
                    return;
                }
                s.setup_complete = true;
                this.update_night_mode_from_settings(s, USER_SYSTEM);
                this.update_locked(s, fx, 0, 0);
            }),
        }
    }

    /// `updateForceInvertStates`.
    fn update_force_invert_states(&self) {
        self.with(|this, s, _| {
            if s.config.force_invert_color && this.update_force_invert(s) {
                let state = this.force_invert(s);
                this.notify_callbacks(s, callback::NOTIFY_FORCE_INVERT_STATE_CHANGED, |p| {
                    callback::NotifyForceInvertStateChanged {
                        force_invert_state: state,
                    }
                    .write(p)
                });
            }
        });
    }

    pub(super) fn on_dock_event(&self, state: i32) {
        self.with(|this, s, fx| {
            if state != s.dock_state {
                s.dock_state = state;
                this.set_car_mode(
                    s,
                    fx,
                    state == DOCK_CAR,
                    0,
                    DEFAULT_PRIORITY,
                    Some(String::new()),
                );
                if s.system_ready {
                    this.update_locked(s, fx, ENABLE_CAR_MODE_GO_CAR_HOME, 0);
                }
            }
        });
    }

    pub(super) fn on_battery_changed(&self, charging: bool) {
        self.with(|this, s, fx| {
            s.charging = charging;
            if s.system_ready {
                this.update_locked(s, fx, 0, 0);
            }
        });
    }

    pub(super) fn on_power_save_changed(&self, power_save: bool) {
        self.with(|this, s, fx| {
            if s.power_save == power_save {
                return;
            }
            s.power_save = power_save;
            if s.system_ready {
                this.update_locked(s, fx, 0, 0);
            }
        });
    }

    pub(super) fn on_twilight_state_changed(&self) {
        self.with(|this, s, fx| {
            if s.night_mode == MODE_NIGHT_AUTO && s.system_ready {
                if this.apply_immediately(s) {
                    this.update_locked(s, fx, 0, 0);
                } else {
                    this.register_device_inactive(s);
                }
            }
        });
    }

    pub(super) fn on_device_inactive(&self) {
        self.with(|this, s, fx| {
            if s.wait_for_device_inactive {
                s.wait_for_device_inactive = false;
                this.update_locked(s, fx, 0, 0);
            }
        });
    }

    pub(super) fn on_time_changed(&self) {
        self.with(|this, s, fx| {
            if s.time_changes {
                this.update_custom_time(s, fx);
            }
        });
    }

    pub(super) fn on_setting_restored(&self, name: Option<&str>) {
        let restored = [
            UI_NIGHT_MODE,
            DARK_THEME_CUSTOM_START_TIME,
            DARK_THEME_CUSTOM_END_TIME,
        ];
        if !name.is_some_and(|n| restored.contains(&n)) {
            return;
        }
        self.with(|this, s, fx| {
            this.update_night_mode_from_settings(s, USER_SYSTEM);
            this.update_configuration(s, fx);
        });
    }

    pub(super) fn on_shutdown(&self) {
        self.with(|_, s, fx| {
            if s.night_mode == MODE_NIGHT_AUTO {
                persist_computed_night_mode(s, fx, s.current_user);
            }
        });
    }

    pub(super) fn on_vr_state_changed(&self, enabled: bool) {
        self.with(|this, s, fx| {
            s.vr_headset = enabled;
            if s.system_ready {
                this.update_locked(s, fx, 0, 0);
            }
        });
    }

    pub(super) fn on_user_switching(&self, from: i32, to: i32) {
        self.with(|this, s, fx| {
            s.current_user = to;
            if s.night_mode == MODE_NIGHT_AUTO {
                persist_computed_night_mode(s, fx, from);
            }
            s.setup_complete = this.secure_int(USER_SETUP_COMPLETE, 0, USER_SYSTEM) == 1;
            this.update_night_mode_from_settings(s, to);
            this.update_locked(s, fx, 0, 0);
        });
    }

    pub(super) fn on_dock_broadcast_result(
        &self,
        action: &str,
        enable: i32,
        disable: i32,
        code: i32,
    ) {
        if code != RESULT_OK {
            return;
        }
        let action = [ACTION_ENTER_CAR_MODE, ACTION_ENTER_DESK_MODE]
            .into_iter()
            .find(|a| *a == action)
            .unwrap_or(ACTION_EXIT_CAR_MODE);
        self.with(|this, s, fx| this.update_after_broadcast(s, fx, action, enable, disable));
    }

    /// The custom schedule's alarm, if it is still the one set.
    pub(super) fn alarm_fired(&self, generation: u64) {
        self.with(|this, s, fx| {
            if s.alarm == generation {
                this.update_custom_time(s, fx);
            }
        });
    }
}
