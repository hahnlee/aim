//! The dump and the shell command.

use super::*;

impl UiModeManagerService {
    /// `dumpImpl`, after `DumpUtils.checkDumpPermission`.
    pub(super) fn dump(&self, call: &mut Call<'_>) {
        use std::io::Write;
        let Some(mut out) = call
            .data
            .read_fd()
            .ok()
            .and_then(|fd| self.process.file(fd))
            .and_then(|f| aim_binder_host::server::file_fd(&f))
        else {
            return;
        };
        let (pid, uid) = (call.sender_pid, call.sender_euid as i32);
        if !self.check(DUMP, Caller { uid, pid }) {
            let _ = writeln!(
                out,
                "Permission Denial: can't dump UiModeManager from from pid={pid}, uid={uid} due \
                 to missing android.permission.DUMP permission"
            );
            return;
        }
        let twilight = self.bridge().map(|b| b.dump_twilight());
        let s = self.state.lock().unwrap();
        let mut t = String::from("Current UI Mode Service state:\n");
        t += &format!(
            "  mDockState={} mLastBroadcastState={}\n",
            s.dock_state, s.last_broadcast_state
        );
        t += &format!(
            " mStartDreamImmediatelyOnDock={}  mNightMode={} ({})  mOverrideOn/Off={}/{}  \
             mAttentionModeThemeOverlay={} mNightModeLocked=true\n",
            s.config.start_dream_immediately_on_dock,
            s.night_mode,
            night_mode_str(s.night_mode, s.custom_type),
            s.override_on,
            s.override_off,
            s.attention
        );
        t += &format!("  mCarModeEnabled={} (carModeApps=", s.car_mode_enabled);
        for (priority, package) in &s.car_mode_packages {
            t += &format!("{priority}:{} ", package.as_deref().unwrap_or("null"));
        }
        t += "\n";
        t += &format!(
            " mWaitForDeviceInactive={} mComputedNightMode={} customStart={} customEnd{} \
             mCarModeEnableFlags={} mEnableCarDockLaunch={}\n",
            s.wait_for_device_inactive,
            s.computed_night_mode,
            time::format(s.custom_start),
            time::format(s.custom_end),
            s.car_mode_enable_flags,
            s.config.enable_car_dock_launch
        );
        t += &format!(
            "  mCurUiMode=0x{:x} mUiModeLocked={} mSetUiMode=0x{:x}\n",
            s.cur_ui_mode, s.config.ui_mode_locked, s.set_ui_mode
        );
        t += &format!(
            "  mHoldingConfiguration={} mSystemReady={}\n",
            s.holding_configuration, s.system_ready
        );
        if let Some(twilight) = twilight {
            t += &format!(
                "  mTwilightService.getLastTwilightState()={}\n",
                twilight.as_deref().unwrap_or("null")
            );
        }
        t += &format!(
            "  the Mac's appearance: {}\n",
            if s.mac_dark { "Dark" } else { "Light" }
        );
        drop(s);
        let _ = out.write_all(t.as_bytes());
    }

    /// `UiModeManagerService.Shell.onCommand`: the commands call the
    /// service as the caller of the shell command.
    pub(super) fn shell_command(&self, caller: Caller, mut c: ShellCommand) {
        let result = match c.command().map(str::to_string).as_deref() {
            Some("night") => self.shell_night(caller, &mut c),
            Some("car") => match c.next_arg().as_deref() {
                None => {
                    self.print_car_mode(&mut c);
                    0
                }
                Some(yes @ ("yes" | "no")) => {
                    let result = if yes == "yes" {
                        self.enable_car_mode(caller, 0, DEFAULT_PRIORITY, Some(String::new()))
                    } else {
                        self.disable_car_mode(caller, 0, None)
                    };
                    match result {
                        Ok(()) => {
                            self.print_car_mode(&mut c);
                            0
                        }
                        Err(e) => {
                            c.exception(&java_exception(&e));
                            -1
                        }
                    }
                }
                Some(_) => {
                    c.eprintln("Error: mode must be 'yes', or 'no'");
                    -1
                }
            },
            Some("time") => match c.next_arg().as_deref() {
                None => {
                    let s = self.state.lock().unwrap();
                    let (start, end) = (s.custom_start, s.custom_end);
                    drop(s);
                    c.println(&format!("start {}", time::format(start)));
                    c.println(&format!("end {}", time::format(end)));
                    0
                }
                Some(which @ ("start" | "end")) => {
                    let text = c.next_arg();
                    match time::parse(text.as_deref()) {
                        Ok(t) => {
                            self.set_custom_time(caller, which == "start", t);
                            0
                        }
                        Err(e) => {
                            c.exception(&e);
                            -1
                        }
                    }
                }
                Some(_) => {
                    c.eprintln("command must be in [start|end]");
                    -1
                }
            },
            None | Some("help" | "-h") => {
                help(&mut c);
                -1
            }
            Some(other) => {
                c.println(&format!("Unknown command: {other}"));
                -1
            }
        };
        c.finish(result);
    }

    /// `handleNightMode`.
    fn shell_night(&self, caller: Caller, c: &mut ShellCommand) -> i32 {
        let Some(mode) = c.next_arg() else {
            return self.print_night_mode(caller, c);
        };
        let (night, custom) = match mode.as_str() {
            "yes" => (MODE_NIGHT_YES, -1),
            "no" => (MODE_NIGHT_NO, -1),
            "auto" => (MODE_NIGHT_AUTO, -1),
            "custom_schedule" => (MODE_NIGHT_CUSTOM, CUSTOM_TYPE_SCHEDULE),
            "custom_bedtime" => (MODE_NIGHT_CUSTOM, CUSTOM_TYPE_BEDTIME),
            _ => {
                c.eprintln(
                    "Error: mode must be 'yes', 'no', or 'auto', or 'custom_schedule', or \
                     'custom_bedtime'",
                );
                return -1;
            }
        };
        let schedule = if night == MODE_NIGHT_CUSTOM {
            CUSTOM_TYPE_SCHEDULE
        } else {
            CUSTOM_TYPE_UNKNOWN
        };
        let mut result = self.set_night_mode_internal(caller, night, schedule);
        if result.is_ok() && night == MODE_NIGHT_CUSTOM {
            result = self
                .system
                .enforce_permission(MODIFY_DAY_NIGHT_MODE, caller.pid, caller.uid)
                .and_then(|()| self.set_night_mode_internal(caller, MODE_NIGHT_CUSTOM, custom));
        }
        if let Err(e) = result {
            c.exception(&java_exception(&e));
            return -1;
        }
        self.print_night_mode(caller, c)
    }

    /// `printCurrentNightMode`, which reads the custom type as the caller.
    fn print_night_mode(&self, caller: Caller, c: &mut ShellCommand) -> i32 {
        if let Err(e) =
            self.system
                .enforce_permission(MODIFY_DAY_NIGHT_MODE, caller.pid, caller.uid)
        {
            c.exception(&java_exception(&e));
            return -1;
        }
        let s = self.state.lock().unwrap();
        let line = format!(
            "Night mode: {}",
            night_mode_str(s.night_mode, s.custom_type)
        );
        drop(s);
        c.println(&line);
        0
    }

    fn print_car_mode(&self, c: &mut ShellCommand) {
        let car = self.state.lock().unwrap().cur_ui_mode & UI_MODE_TYPE_MASK == UI_MODE_TYPE_CAR;
        c.println(&format!("Car mode: {}", if car { "yes" } else { "no" }));
    }
}

/// `UiModeManagerService.Shell.onHelp`.
fn help(c: &mut ShellCommand) {
    for line in [
        "UiModeManager service (uimode) commands:",
        "  help",
        "    Print this help text.",
        "  night [yes|no|auto|custom_schedule|custom_bedtime]",
        "    Set or read night mode.",
        "  car [yes|no]",
        "    Set or read car mode.",
        "  time [start|end] <ISO time>",
        "    Set custom start/end schedule time (night mode must be set to custom to apply).",
    ] {
        c.println(line);
    }
}
