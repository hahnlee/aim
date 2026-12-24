//! Test providers and extra commands.

use super::*;

impl LocationManagerService {
    /// The geofence manager's fused location arrived.
    pub(in crate::location) fn on_geofence_location(&self, l: Location) {
        self.with(|inner, env, effects| {
            let active = geofence_caller_active(env);
            for undo in inner.geofences.on_location(env, &active, &l, None) {
                undo();
            }
            update_geofences(inner, env, effects, self);
        });
    }

    pub(super) fn add_test_provider(
        &self,
        caller: Caller,
        a: ilm::AddTestProvider<ProviderProperties>,
    ) -> Result<()> {
        let identity = self.unsafe_identity(caller, a.package_name, a.attribution_tag)?;
        if !self.env.note_op(OP_MOCK_LOCATION, &identity)? {
            return Ok(());
        }
        let name = a.name.ok_or_else(|| null("provider"))?;
        let properties = a.properties.ok_or_else(|| null("properties"))?;
        let tags: Vec<String> = a
            .location_tags
            .unwrap_or_default()
            .into_iter()
            .flatten()
            .collect();
        self.with(|inner, env, effects| {
            if inner.index(&name).is_none() {
                let mut m = ProviderManager::new(&name, true, Vec::new(), env);
                m.start(env, effects);
                inner.providers.push(m);
            }
            let m = inner.manager(&name).unwrap();
            if m.is_passive() {
                return Err(Exception::illegal_argument(
                    "Cannot mock the passive provider",
                ));
            }
            m.set_mock(
                env,
                Some(Mock {
                    state: ProviderState {
                        allowed: false,
                        properties: Some(properties),
                        identity: Some(identity),
                        extra_attribution_tags: tags,
                    },
                    location: None,
                }),
                effects,
            );
            Ok(())
        })
    }

    pub(super) fn remove_test_provider(
        &self,
        caller: Caller,
        a: ilm::RemoveTestProvider,
    ) -> Result<()> {
        let identity = self.unsafe_identity(caller, a.package_name, a.attribution_tag)?;
        if !self.env.note_op(OP_MOCK_LOCATION, &identity)? {
            return Ok(());
        }
        let name = a.provider.unwrap_or_default();
        self.with(|inner, env, effects| {
            let Some(i) = inner.index(&name) else { return };
            if !inner.providers[i].visible_to(env, caller.uid, caller.pid) {
                return;
            }
            let m = &mut inner.providers[i];
            m.set_mock(env, None, effects);
            if !m.has_provider() {
                // `removeLocationProviderManager`: every user disabled,
                // every registration dropped.
                let mut m = inner.providers.remove(i);
                for key in m.keys() {
                    m.remove(env, key, effects);
                }
            }
        });
        Ok(())
    }

    pub(super) fn set_test_provider_location(
        &self,
        caller: Caller,
        a: ilm::SetTestProviderLocation<Location>,
    ) -> Result<()> {
        let identity = self.unsafe_identity(caller, a.package_name, a.attribution_tag)?;
        if !self.env.note_op(OP_MOCK_LOCATION, &identity)? {
            return Ok(());
        }
        let mut location = a.location.ok_or_else(|| null("location"))?;
        if !location.is_complete() {
            return Err(Exception::illegal_argument(
                "incomplete location object, missing timestamp or accuracy?",
            ));
        }
        let name = a.provider.unwrap_or_default();
        location.fields |= parcels::HAS_MOCK_PROVIDER;
        if let Err(e) = location.validate(0, now_ns()) {
            return Err(Exception::illegal_argument(format!(
                "android.location.LocationResult$BadLocationException: {e}"
            )));
        }
        self.with(|inner, env, effects| {
            let m = visible(inner, env, &name, caller).ok_or_else(|| {
                Exception::illegal_argument(format!("provider doesn't exist: {name}"))
            })?;
            let Some(mock) = &mut m.mock else {
                return Err(Exception::illegal_argument(format!(
                    "{name} provider is not a test provider"
                )));
            };
            mock.location = Some(location.clone());
            report_locations(inner, env, &name, vec![location], effects);
            Ok(())
        })
    }

    pub(super) fn set_test_provider_enabled(
        &self,
        caller: Caller,
        a: ilm::SetTestProviderEnabled,
    ) -> Result<()> {
        let identity = self.unsafe_identity(caller, a.package_name, a.attribution_tag)?;
        if !self.env.note_op(OP_MOCK_LOCATION, &identity)? {
            return Ok(());
        }
        let name = a.provider.unwrap_or_default();
        self.with(|inner, env, effects| {
            let m = visible(inner, env, &name, caller).ok_or_else(|| {
                Exception::illegal_argument(format!("provider doesn't exist: {name}"))
            })?;
            if !m.is_mock() {
                return Err(Exception::illegal_argument(format!(
                    "{name} provider is not a test provider"
                )));
            }
            m.set_mock_allowed(env, a.enabled, effects);
            update_geofences(inner, env, effects, self);
            Ok(())
        })
    }

    /// `CallerIdentity.fromBinderUnsafe`: app ops check the package.
    fn unsafe_identity(
        &self,
        caller: Caller,
        package: Option<String>,
        tag: Option<String>,
    ) -> Result<Identity> {
        Ok(Identity {
            uid: caller.uid,
            pid: caller.pid,
            package: package.ok_or_else(|| null("packageName"))?,
            attribution_tag: tag,
            listener_id: None,
        })
    }

    /// Who may send an extra command.
    pub(super) fn check_extra_command(&self, caller: Caller) -> Result<()> {
        if self.env.permission_level(caller.uid, caller.pid) < PERMISSION_COARSE {
            return Err(Exception::security(format!(
                "uid {} does not have {} or {}.",
                caller.uid,
                env::ACCESS_COARSE_LOCATION,
                env::ACCESS_FINE_LOCATION
            )));
        }
        self.enforce_calling(caller, ACCESS_LOCATION_EXTRA_COMMANDS, None)
    }

    /// `sendExtraCommand(provider, command, inout extras)`: no provider
    /// here acts on commands; the extras go back as they came.
    pub(super) fn send_extra_command(
        &self,
        caller: Caller,
        r: &mut aim_binder_host::parcel::Reader<'_>,
        reply: &mut Parcel,
    ) -> Result<()> {
        r.enforce_interface(ilm::DESCRIPTOR).map_err(bad_parcel)?;
        let _provider = r.read_string16().map_err(bad_parcel)?;
        r.read_string16()
            .map_err(bad_parcel)?
            .ok_or_else(|| null("command"))?;
        let extras = match r.read_i32().map_err(bad_parcel)? {
            0 => None,
            _ => parcels::RawBundle::read(r).map_err(bad_parcel)?,
        };
        self.check_extra_command(caller)?;
        reply.write_no_exception();
        // The `inout` bundle: written back as a typed object.
        match &extras {
            Some(b) => {
                reply.write_i32(1);
                parcels::RawBundle::write(Some(b), reply);
            }
            None => reply.write_i32(0),
        }
        Ok(())
    }
}
