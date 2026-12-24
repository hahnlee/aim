//! Geocoding, GNSS listeners and geofences.

use super::*;

impl LocationManagerService {
    /// `reverseGeocode` and `forwardGeocode`: the request goes to the
    /// geocode provider's service; its callback fails without one
    /// (`null`) or while it is not bound (`runOnBinder`'s error).
    pub(super) fn geocode(
        &self,
        caller: Caller,
        request: parcels::GeocodeRequest,
        callback: Option<Binder>,
        forward: bool,
    ) -> Result<()> {
        use aim_service_aidl::android_location_provider_igeocodeprovider as provider;
        let identity = self.identity(
            caller,
            Some(request.calling_package.clone()),
            request.calling_attribution_tag.clone(),
            None,
        )?;
        if identity.uid != request.calling_uid {
            return Err(Exception::illegal_argument(""));
        }
        let geocoder = self.inner.lock().unwrap().geocoder.clone();
        let error = match geocoder {
            Some(Some(p)) => {
                let mut data = Parcel::new();
                if forward {
                    provider::ForwardGeocode {
                        request: Some(request),
                        callback,
                    }
                    .write(&mut data);
                } else {
                    provider::ReverseGeocode {
                        request: Some(request),
                        callback,
                    }
                    .write(&mut data);
                }
                let code = if forward {
                    provider::FORWARD_GEOCODE
                } else {
                    provider::REVERSE_GEOCODE
                };
                if p.transact(code, &data, true).is_ok() {
                    return Ok(());
                }
                Some("android.os.DeadObjectException".to_string())
            }
            Some(None) => Some("android.os.DeadObjectException".to_string()),
            None => None,
        };
        if let Some(Binder::Handle(h)) = callback {
            let mut data = Parcel::new();
            geocode_callback::OnError { error }.write(&mut data);
            let _ = self
                .env
                .process
                .transact(h, geocode_callback::ON_ERROR, &data, true);
        }
        Ok(())
    }

    pub(super) fn start_gnss_batch(&self, caller: Caller, a: ilm::StartGnssBatch) -> Result<()> {
        let previous = self.inner.lock().unwrap().batching.take();
        if let Some(h) = previous {
            self.unregister(Key::Binder(h));
        }
        let interval = a.period_nanos / 1_000_000;
        let mut request = LocationRequest::new(interval);
        // The batch size is 0: no delay.
        request.max_update_delay_ms = 0;
        request.hidden_from_app_ops = true;
        let h = handle(a.listener).ok_or_else(|| null("listener"))?;
        self.register_listener(
            caller,
            ilm::RegisterLocationListener {
                provider: Some(GPS.into()),
                request: Some(request),
                listener: a.listener,
                package_name: a.package_name,
                attribution_tag: a.attribution_tag,
                listener_id: a.listener_id,
            },
        )?;
        self.inner.lock().unwrap().batching = Some(h);
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn add_gnss_listener(
        &self,
        caller: Caller,
        kind: gnss::Kind,
        listener: Option<Binder>,
        package: Option<String>,
        tag: Option<String>,
        listener_id: Option<String>,
        needs_fine: bool,
        request: Option<parcels::GnssMeasurementRequest>,
    ) -> Result<()> {
        if needs_fine {
            self.enforce_calling(caller, env::ACCESS_FINE_LOCATION, None)?;
        }
        let identity = self.identity(caller, package, tag, listener_id)?;
        let h = handle(listener).ok_or_else(|| null("listener"))?;
        let strong = Arc::new(self.env.process.strong(h));
        let this = self.this.clone();
        let fg = self.fg.clone();
        let cookie = self.env.process.link_to_death(
            &strong,
            Box::new(move || {
                fg.post(move || {
                    if let Some(service) = this.upgrade() {
                        let mut inner = service.inner.lock().unwrap();
                        inner.gnss.remove(&service.env, kind, h);
                    }
                })
            }),
        );
        let process = self.env.process.clone();
        let s = strong.clone();
        let registration = gnss::Registration {
            identity,
            listener: strong,
            request,
            cleanup: vec![Box::new(move || process.clear_death(&s, cookie))],
        };
        let mut inner = self.inner.lock().unwrap();
        inner.gnss.add(&self.env, kind, h, registration);
        Ok(())
    }

    pub(super) fn remove_gnss_listener(&self, kind: gnss::Kind, listener: Option<Binder>) {
        if let Some(h) = handle(listener) {
            let mut inner = self.inner.lock().unwrap();
            inner.gnss.remove(&self.env, kind, h);
        }
    }

    pub(super) fn add_geofence(
        &self,
        caller: Caller,
        a: ilm::RequestGeofence<Geofence, PendingIntent>,
    ) -> Result<()> {
        if self.env.permission_level(caller.uid, caller.pid) < PERMISSION_FINE {
            return Err(Exception::security(format!(
                "uid {} does not have {}.",
                caller.uid,
                env::ACCESS_FINE_LOCATION
            )));
        }
        let pi = a.intent.ok_or_else(|| null("pendingIntent"))?;
        let h = handle(Some(pi.0)).ok_or_else(|| null("pendingIntent"))?;
        let geofence = a.geofence.ok_or_else(|| null("geofence"))?;
        let identity = self.identity(
            caller,
            a.package_name,
            a.attribution_tag,
            Some(format!("PendingIntent@{h}")),
        )?;
        let strong = Arc::new(self.env.process.strong(h));
        let mut registration =
            geofence::Registration::new(strong.clone(), geofence.clone(), identity);
        let this = self.this.clone();
        let fg = self.fg.clone();
        let cookie = self.env.process.link_to_death(
            &strong,
            Box::new(move || {
                fg.post(move || {
                    if let Some(service) = this.upgrade() {
                        service.with(|inner, env, effects| {
                            for undo in inner.geofences.remove_intent(h) {
                                undo();
                            }
                            update_geofences(inner, env, effects, &service);
                        });
                    }
                })
            }),
        );
        let process = self.env.process.clone();
        registration
            .cleanup
            .push(Box::new(move || process.clear_death(&strong, cookie)));
        self.with(|inner, env, effects| {
            for undo in inner.geofences.add(env, registration) {
                undo();
            }
            // `onActive`: the new fence is evaluated at the last location.
            let last = inner
                .geofences
                .last_location
                .clone()
                .or_else(|| fused_last_location(inner, env, effects));
            if let Some(l) =
                last.filter(|l| l.age_ms(env.now_ms()) <= geofence::MAX_LOCATION_AGE_MS)
            {
                let active = geofence_caller_active(env);
                for undo in inner
                    .geofences
                    .on_location(env, &active, &l, Some((h, &geofence)))
                {
                    undo();
                }
            }
            update_geofences(inner, env, effects, self);
        });
        Ok(())
    }
}
