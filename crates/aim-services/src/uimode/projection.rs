//! Projections.

use super::*;

impl UiModeManagerService {
    pub(super) fn enforce_projection_permission(
        &self,
        caller: Caller,
        projection_type: i32,
    ) -> Result<()> {
        if projection_type & PROJECTION_TYPE_AUTOMOTIVE != 0
            && !self.check(TOGGLE_AUTOMOTIVE_PROJECTION, caller)
        {
            return Err(Exception::security(format!(
                "toggleProjection: uid {} does not have {TOGGLE_AUTOMOTIVE_PROJECTION}.",
                caller.uid
            )));
        }
        Ok(())
    }

    pub(super) fn request_projection(
        &self,
        caller: Caller,
        binder: Option<Binder>,
        projection_type: i32,
        package: Option<String>,
    ) -> Result<bool> {
        self.assert_legit(caller, package.as_deref())?;
        assert_single_projection_type(projection_type)?;
        self.enforce_projection_permission(caller, projection_type)?;
        let package = package.unwrap_or_default();
        let Some(Binder::Handle(handle)) = binder else {
            return Err(Exception::new(
                EX_NULL_POINTER,
                "Attempt to invoke interface method 'void android.os.IBinder.linkToDeath\
                 (android.os.IBinder$DeathRecipient, int)' on a null object reference",
            ));
        };
        let mut s = self.state.lock().unwrap();
        let holders = s.projection_holders.entry(projection_type).or_default();
        if holders.iter().any(|h| h.package == package) {
            return Ok(true);
        }
        // Automotive projection is held by one package at a time.
        if projection_type == PROJECTION_TYPE_AUTOMOTIVE && !holders.is_empty() {
            return Ok(false);
        }
        let strong = self.process.strong(handle);
        let this = self.this.clone();
        let (died_type, died_package) = (projection_type, package.clone());
        let death = self.process.link_to_death(
            &strong,
            Box::new(move || {
                if let Some(service) = this.upgrade() {
                    eprintln!(
                        "uimode: Projection holder {died_package} died. Releasing projection \
                         type {died_type}."
                    );
                    service.release_projection_unchecked(died_type, &died_package);
                }
            }),
        );
        s.projection_holders
            .entry(projection_type)
            .or_default()
            .push(Holder {
                package: package.clone(),
                strong,
                death,
            });
        eprintln!("uimode: Package {package} set projection type {projection_type}.");
        self.projection_state_changed(&s, projection_type);
        Ok(true)
    }

    pub(super) fn release_projection_unchecked(&self, projection_type: i32, package: &str) -> bool {
        let mut s = self.state.lock().unwrap();
        let mut removed = false;
        if let Some(holders) = s.projection_holders.get_mut(&projection_type) {
            let mut i = holders.len();
            while i > 0 {
                i -= 1;
                if holders[i].package == package {
                    let h = holders.remove(i);
                    self.process.clear_death(&h.strong, h.death);
                    eprintln!("uimode: Projection type {projection_type} released by {package}.");
                    removed = true;
                }
            }
        }
        if removed {
            self.projection_state_changed(&s, projection_type);
        } else {
            eprintln!(
                "uimode: {package} tried to release projection type {projection_type} but was \
                 not set by that package."
            );
        }
        removed
    }

    /// `populateWithRelevantActivePackageNames`.
    pub(super) fn projecting(s: &State, projection_type: i32) -> (i32, Vec<String>) {
        let mut types = PROJECTION_TYPE_NONE;
        let mut packages = Vec::new();
        for (&key, holders) in &s.projection_holders {
            if projection_type & key != 0 && !holders.is_empty() {
                packages.extend(holders.iter().map(|h| h.package.clone()));
                types |= key;
            }
        }
        (types, packages)
    }

    fn notify_projection(l: &Listener, types: i32, packages: &[String]) {
        let mut data = Parcel::new();
        projection_listener::OnProjectionStateChanged {
            active_projection_types: types,
            projecting_packages: Some(packages.iter().cloned().map(Some).collect()),
        }
        .write(&mut data);
        let _ = l.strong.transact(
            projection_listener::ON_PROJECTION_STATE_CHANGED,
            &data,
            true,
        );
    }

    /// `onProjectionStateChangedLocked`.
    fn projection_state_changed(&self, s: &State, changed: i32) {
        for (&listening, listeners) in &s.projection_listeners {
            if changed & listening != 0 {
                let (types, packages) = Self::projecting(s, listening);
                for l in listeners {
                    Self::notify_projection(l, types, &packages);
                }
            }
        }
    }

    pub(super) fn add_projection_listener(
        &self,
        binder: Option<Binder>,
        projection_type: i32,
    ) -> Result<()> {
        if projection_type == PROJECTION_TYPE_NONE {
            return Ok(());
        }
        let Some(Binder::Handle(handle)) = binder else {
            return Err(null_binder());
        };
        let listener = self.listener(handle, move |s| {
            if let Some(list) = s.projection_listeners.get_mut(&projection_type) {
                list.retain(|l| l.strong.handle != handle);
            }
        });
        let mut s = self.state.lock().unwrap();
        let list = s.projection_listeners.entry(projection_type).or_default();
        self.unregister(list, handle);
        list.push(listener);
        // Told at once of what is active.
        let (types, packages) = Self::projecting(&s, projection_type);
        if !packages.is_empty() {
            let l = s.projection_listeners[&projection_type].last().unwrap();
            Self::notify_projection(l, types, &packages);
        }
        Ok(())
    }

    pub(super) fn remove_projection_listener(&self, binder: Option<Binder>) -> Result<()> {
        let Some(Binder::Handle(handle)) = binder else {
            return Err(null_binder());
        };
        let mut s = self.state.lock().unwrap();
        let lists: Vec<i32> = s.projection_listeners.keys().copied().collect();
        for key in lists {
            let mut list = s.projection_listeners.remove(&key).unwrap_or_default();
            self.unregister(&mut list, handle);
            s.projection_listeners.insert(key, list);
        }
        Ok(())
    }
}

/// `assertSingleProjectionType`.
pub(super) fn assert_single_projection_type(p: i32) -> Result<()> {
    if p == 0 || p & p.wrapping_sub(1) != 0 {
        return Err(Exception::illegal_argument(
            "Must specify exactly one projection type.",
        ));
    }
    Ok(())
}
