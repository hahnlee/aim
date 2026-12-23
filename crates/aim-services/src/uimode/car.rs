//! Car mode and its callbacks.

use super::*;

impl UiModeManagerService {
    /// `setCarModeLocked`.
    pub(super) fn set_car_mode(
        &self,
        s: &mut State,
        fx: &mut Vec<Effect>,
        enabled: bool,
        flags: i32,
        priority: i32,
        package: Option<String>,
    ) {
        if enabled {
            // `enableCarMode`.
            let present = s.car_mode_packages.values().any(|p| *p == package);
            if !s.car_mode_packages.contains_key(&priority) && !present {
                eprintln!(
                    "uimode: enableCarMode: enabled at priority={priority}, packageName={}",
                    package.as_deref().unwrap_or("null")
                );
                s.car_mode_packages.insert(priority, package.clone());
                fx.push(Effect::CarModeBroadcast(true, priority, package));
            }
        } else {
            // `disableCarMode`.
            let all = flags & DISABLE_CAR_MODE_ALL_PRIORITIES != 0;
            let allowed = priority == DEFAULT_PRIORITY
                || s.car_mode_packages
                    .get(&priority)
                    .is_some_and(|p| *p == package)
                || all;
            if allowed {
                if all {
                    for (priority, package) in std::mem::take(&mut s.car_mode_packages) {
                        fx.push(Effect::CarModeBroadcast(false, priority, package));
                    }
                } else {
                    s.car_mode_packages.remove(&priority);
                    fx.push(Effect::CarModeBroadcast(false, priority, package));
                }
            }
        }
        let now_enabled = !s.car_mode_packages.is_empty();
        if s.car_mode_enabled != now_enabled {
            s.car_mode_enabled = now_enabled;
            // Out of car mode, the night mode is the setting's again.
            if !now_enabled {
                self.update_night_mode_from_settings(s, USER_SYSTEM);
            }
        }
        s.car_mode_enable_flags = flags;
    }

    // IUiModeManager.

    pub(super) fn add_callback(&self, caller: Caller, binder: Option<Binder>) -> Result<()> {
        let Some(Binder::Handle(handle)) = binder else {
            return Err(null_binder());
        };
        let user = caller.user();
        let listener = self.listener(handle, move |s| {
            if let Some(list) = s.callbacks.get_mut(&user) {
                list.retain(|l| l.strong.handle != handle);
            }
        });
        let mut s = self.state.lock().unwrap();
        let list = s.callbacks.entry(user).or_default();
        self.unregister(list, handle);
        list.push(listener);
        Ok(())
    }

    /// A listener of `handle`, dropped from where `forget` says when its
    /// process dies.
    pub(super) fn listener(
        &self,
        handle: u32,
        forget: impl FnOnce(&mut State) + Send + 'static,
    ) -> Listener {
        let strong = self.process.strong(handle);
        let this = self.this.clone();
        let death = self.process.link_to_death(
            &strong,
            Box::new(move || {
                if let Some(service) = this.upgrade() {
                    forget(&mut service.state.lock().unwrap());
                }
            }),
        );
        Listener { strong, death }
    }

    /// `RemoteCallbackList.unregister`.
    pub(super) fn unregister(&self, list: &mut Vec<Listener>, handle: u32) -> bool {
        match list.iter().position(|l| l.strong.handle == handle) {
            Some(at) => {
                let l = list.remove(at);
                self.process.clear_death(&l.strong, l.death);
                true
            }
            None => false,
        }
    }

    /// `assertLegit`: the package must be the caller's.
    pub(super) fn assert_legit(&self, caller: Caller, package: Option<&str>) -> Result<()> {
        let legit = package.is_some_and(|p| self.system.check_package(caller.uid, p).is_ok());
        if legit {
            Ok(())
        } else {
            Err(Exception::security(format!(
                "Caller claimed bogus packageName: {}.",
                package.unwrap_or("null")
            )))
        }
    }

    pub(super) fn enable_car_mode(
        &self,
        caller: Caller,
        flags: i32,
        priority: i32,
        package: Option<String>,
    ) -> Result<()> {
        if self.state.lock().unwrap().config.ui_mode_locked {
            eprintln!("uimode: enableCarMode while UI mode is locked");
            return Ok(());
        }
        if priority != DEFAULT_PRIORITY && !self.check(ENTER_CAR_MODE_PRIORITIZED, caller) {
            return Err(Exception::security(
                "Enabling car mode with a priority requires permission ENTER_CAR_MODE_PRIORITIZED",
            ));
        }
        // The shell may enable car mode (`cmd uimode car yes`).
        if caller.uid != SHELL_UID {
            self.assert_legit(caller, package.as_deref())?;
        }
        self.with(|this, s, fx| {
            this.set_car_mode(s, fx, true, flags, priority, package);
            if s.system_ready {
                this.update_locked(s, fx, flags, 0);
            }
        });
        Ok(())
    }

    pub(super) fn disable_car_mode(
        &self,
        caller: Caller,
        flags: i32,
        package: Option<String>,
    ) -> Result<()> {
        if self.state.lock().unwrap().config.ui_mode_locked {
            eprintln!("uimode: disableCarMode while UI mode is locked");
            return Ok(());
        }
        // The system may disable every priority (the car mode
        // notification), and the shell may disable car mode.
        let system = caller.uid == SYSTEM_UID;
        if !system && caller.uid != SHELL_UID {
            self.assert_legit(caller, package.as_deref())?;
        }
        let car_flags = if system {
            flags
        } else {
            flags & !DISABLE_CAR_MODE_ALL_PRIORITIES
        };
        self.with(|this, s, fx| {
            let priority = s
                .car_mode_packages
                .iter()
                .find(|(_, p)| package.is_some() && **p == package)
                .map_or(DEFAULT_PRIORITY, |(priority, _)| *priority);
            this.set_car_mode(s, fx, false, car_flags, priority, package);
            if s.system_ready {
                this.update_locked(s, fx, 0, flags);
            }
        });
        Ok(())
    }
}
