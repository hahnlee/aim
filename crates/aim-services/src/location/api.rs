//! The binder interface of the location service (ILocationManager): each
//! method as `LocationManagerService`'s at the pinned tag, its checks and
//! its messages.

use std::sync::Arc;

use aim_binder_host::local::{Call, Strong};
use aim_binder_host::parcel::{Binder, EX_ILLEGAL_STATE, Exception, Parcel};
use aim_service_aidl::{
    android_location_ilocationmanager as ilm,
    android_location_provider_igeocodecallback as geocode_callback,
};

use super::env::{self, Identity, PERMISSION_COARSE, PERMISSION_FINE, PERMISSION_NONE};
use super::parcels::{
    self, Criteria, Geofence, LastLocationRequest, Location, LocationRequest, LocationTime,
    PendingIntent, ProviderProperties, Unread,
};
use super::provider::{GPS, Key, Mock, ProviderManager, ProviderState, Registration, Transport};
use super::*;

mod dump;
mod hardware;
mod requests;
mod shell;
mod test_provider;

impl LocationManagerService {
    // ---- the binder interface ----

    pub(super) fn dispatch(&self, call: &mut Call<'_>) -> Result<Option<Parcel>> {
        let caller = Caller {
            pid: call.sender_pid,
            uid: call.sender_euid as i32,
        };
        let mut reply = Parcel::new();
        let r = &mut call.data;
        match call.code {
            ilm::GET_LAST_LOCATION => {
                let a = ilm::GetLastLocation::<LastLocationRequest>::read(r).map_err(bad_parcel)?;
                let location = self.get_last_location(
                    caller,
                    a.provider,
                    a.request.ok_or_else(|| null("request"))?,
                    a.package_name,
                    a.attribution_tag,
                )?;
                ilm::write_get_last_location_reply(&mut reply, location.as_ref());
            }
            ilm::GET_CURRENT_LOCATION => {
                let a = ilm::GetCurrentLocation::<LocationRequest>::read(r).map_err(bad_parcel)?;
                let signal = self.get_current_location(caller, a)?;
                ilm::write_get_current_location_reply(&mut reply, signal);
            }
            ilm::REGISTER_LOCATION_LISTENER => {
                let a = ilm::RegisterLocationListener::<LocationRequest>::read(r)
                    .map_err(bad_parcel)?;
                self.register_listener(caller, a)?;
                ilm::write_register_location_listener_reply(&mut reply);
            }
            ilm::UNREGISTER_LOCATION_LISTENER => {
                let a = ilm::UnregisterLocationListener::read(r).map_err(bad_parcel)?;
                let handle = handle(a.listener).ok_or_else(|| null("listener"))?;
                self.unregister(Key::Binder(handle));
                ilm::write_unregister_location_listener_reply(&mut reply);
            }
            ilm::REGISTER_LOCATION_PENDING_INTENT => {
                let a =
                    ilm::RegisterLocationPendingIntent::<LocationRequest, PendingIntent>::read(r)
                        .map_err(bad_parcel)?;
                self.register_pending_intent(caller, a)?;
                ilm::write_register_location_pending_intent_reply(&mut reply);
            }
            ilm::UNREGISTER_LOCATION_PENDING_INTENT => {
                let a = ilm::UnregisterLocationPendingIntent::<PendingIntent>::read(r)
                    .map_err(bad_parcel)?;
                let pi = a.pending_intent.ok_or_else(|| null("pendingIntent"))?;
                if let Some(h) = handle(Some(pi.0)) {
                    self.unregister(Key::Binder(h));
                }
                ilm::write_unregister_location_pending_intent_reply(&mut reply);
            }
            ilm::INJECT_LOCATION => {
                let a = ilm::InjectLocation::<Location>::read(r).map_err(bad_parcel)?;
                self.enforce_all_of(caller, &[LOCATION_HARDWARE, env::ACCESS_FINE_LOCATION])?;
                let location = a.location.ok_or_else(|| null("location"))?;
                if !location.is_complete() {
                    return Err(Exception::illegal_argument(""));
                }
                let user = caller.user_id();
                self.with(|inner, env, effects| {
                    let name = location.provider.clone().unwrap_or_default();
                    if let Some(m) = visible(inner, env, &name, caller)
                        && m.is_enabled(env, user, effects)
                    {
                        m.inject_last_location(env, &location, user, effects);
                    }
                });
                ilm::write_inject_location_reply(&mut reply);
            }
            ilm::REQUEST_LISTENER_FLUSH => {
                let a = ilm::RequestListenerFlush::read(r).map_err(bad_parcel)?;
                let h = handle(a.listener).ok_or_else(|| null("listener"))?;
                self.flush(
                    caller,
                    a.provider,
                    Key::Binder(h),
                    a.request_code,
                    "listener",
                )?;
                ilm::write_request_listener_flush_reply(&mut reply);
            }
            ilm::REQUEST_PENDING_INTENT_FLUSH => {
                let a =
                    ilm::RequestPendingIntentFlush::<PendingIntent>::read(r).map_err(bad_parcel)?;
                let pi = a.pending_intent.ok_or_else(|| null("pendingIntent"))?;
                let h = handle(Some(pi.0)).ok_or_else(|| null("pendingIntent"))?;
                self.flush(
                    caller,
                    a.provider,
                    Key::Binder(h),
                    a.request_code,
                    "pending intent",
                )?;
                ilm::write_request_pending_intent_flush_reply(&mut reply);
            }
            ilm::REQUEST_GEOFENCE => {
                let a =
                    ilm::RequestGeofence::<Geofence, PendingIntent>::read(r).map_err(bad_parcel)?;
                self.add_geofence(caller, a)?;
                ilm::write_request_geofence_reply(&mut reply);
            }
            ilm::REMOVE_GEOFENCE => {
                let a = ilm::RemoveGeofence::<PendingIntent>::read(r).map_err(bad_parcel)?;
                let pi = a.intent.ok_or_else(|| null("pendingIntent"))?;
                if let Some(h) = handle(Some(pi.0)) {
                    self.with(|inner, env, effects| {
                        for undo in inner.geofences.remove_intent(h) {
                            undo();
                        }
                        update_geofences(inner, env, effects, self);
                    });
                }
                ilm::write_remove_geofence_reply(&mut reply);
            }
            ilm::IS_GEOCODE_AVAILABLE => {
                ilm::IsGeocodeAvailable::read(r).map_err(bad_parcel)?;
                let available = self.inner.lock().unwrap().geocoder.is_some();
                ilm::write_is_geocode_available_reply(&mut reply, available);
            }
            ilm::REVERSE_GEOCODE => {
                let a = ilm::ReverseGeocode::<parcels::ReverseGeocodeRequest>::read(r)
                    .map_err(bad_parcel)?;
                let request = a.request.ok_or_else(|| null("request"))?.0;
                self.geocode(caller, request, a.callback, false)?;
                ilm::write_reverse_geocode_reply(&mut reply);
            }
            ilm::FORWARD_GEOCODE => {
                let a = ilm::ForwardGeocode::<parcels::ForwardGeocodeRequest>::read(r)
                    .map_err(bad_parcel)?;
                let request = a.request.ok_or_else(|| null("request"))?.0;
                self.geocode(caller, request, a.callback, true)?;
                ilm::write_forward_geocode_reply(&mut reply);
            }
            ilm::GET_GNSS_CAPABILITIES => {
                ilm::GetGnssCapabilities::read(r).map_err(bad_parcel)?;
                ilm::write_get_gnss_capabilities_reply(&mut reply, Some(&gnss::capabilities()));
            }
            ilm::GET_GNSS_YEAR_OF_HARDWARE => {
                ilm::GetGnssYearOfHardware::read(r).map_err(bad_parcel)?;
                ilm::write_get_gnss_year_of_hardware_reply(&mut reply, gnss::YEAR_OF_HARDWARE);
            }
            ilm::GET_GNSS_HARDWARE_MODEL_NAME => {
                ilm::GetGnssHardwareModelName::read(r).map_err(bad_parcel)?;
                ilm::write_get_gnss_hardware_model_name_reply(
                    &mut reply,
                    &Some(gnss::HARDWARE_MODEL_NAME.into()),
                );
            }
            ilm::GET_GNSS_ANTENNA_INFOS => {
                r.enforce_interface(ilm::DESCRIPTOR).map_err(bad_parcel)?;
                // No antenna information was ever reported: null.
                reply.write_no_exception();
                reply.write_i32(-1);
            }
            ilm::REGISTER_GNSS_STATUS_CALLBACK => {
                let a = ilm::RegisterGnssStatusCallback::read(r).map_err(bad_parcel)?;
                self.add_gnss_listener(
                    caller,
                    gnss::Kind::Status,
                    a.callback,
                    a.package_name,
                    a.attribution_tag,
                    a.listener_id,
                    true,
                    None,
                )?;
                ilm::write_register_gnss_status_callback_reply(&mut reply);
            }
            ilm::UNREGISTER_GNSS_STATUS_CALLBACK => {
                let a = ilm::UnregisterGnssStatusCallback::read(r).map_err(bad_parcel)?;
                self.remove_gnss_listener(gnss::Kind::Status, a.callback);
                ilm::write_unregister_gnss_status_callback_reply(&mut reply);
            }
            ilm::REGISTER_GNSS_NMEA_CALLBACK => {
                let a = ilm::RegisterGnssNmeaCallback::read(r).map_err(bad_parcel)?;
                self.add_gnss_listener(
                    caller,
                    gnss::Kind::Nmea,
                    a.callback,
                    a.package_name,
                    a.attribution_tag,
                    a.listener_id,
                    true,
                    None,
                )?;
                ilm::write_register_gnss_nmea_callback_reply(&mut reply);
            }
            ilm::UNREGISTER_GNSS_NMEA_CALLBACK => {
                let a = ilm::UnregisterGnssNmeaCallback::read(r).map_err(bad_parcel)?;
                self.remove_gnss_listener(gnss::Kind::Nmea, a.callback);
                ilm::write_unregister_gnss_nmea_callback_reply(&mut reply);
            }
            ilm::ADD_GNSS_MEASUREMENTS_LISTENER => {
                let a =
                    ilm::AddGnssMeasurementsListener::<parcels::GnssMeasurementRequest>::read(r)
                        .map_err(bad_parcel)?;
                let request = a.request.ok_or_else(|| null("request"))?;
                self.enforce_calling(caller, env::ACCESS_FINE_LOCATION, None)?;
                if request.correlation_vector_outputs_enabled {
                    self.enforce_calling(caller, LOCATION_HARDWARE, None)?;
                }
                self.add_gnss_listener(
                    caller,
                    gnss::Kind::Measurements,
                    a.listener,
                    a.package_name,
                    a.attribution_tag,
                    a.listener_id,
                    false,
                    Some(request),
                )?;
                ilm::write_add_gnss_measurements_listener_reply(&mut reply);
            }
            ilm::REMOVE_GNSS_MEASUREMENTS_LISTENER => {
                let a = ilm::RemoveGnssMeasurementsListener::read(r).map_err(bad_parcel)?;
                self.remove_gnss_listener(gnss::Kind::Measurements, a.listener);
                ilm::write_remove_gnss_measurements_listener_reply(&mut reply);
            }
            ilm::INJECT_GNSS_MEASUREMENT_CORRECTIONS => {
                ilm::InjectGnssMeasurementCorrections::<Unread>::read(r).map_err(bad_parcel)?;
                self.enforce_calling(caller, LOCATION_HARDWARE, None)?;
                self.enforce_calling(caller, env::ACCESS_FINE_LOCATION, None)?;
                // The HAL has no measurement corrections to take them.
                eprintln!("location: failed to inject GNSS measurement corrections");
                ilm::write_inject_gnss_measurement_corrections_reply(&mut reply);
            }
            ilm::ADD_GNSS_NAVIGATION_MESSAGE_LISTENER => {
                let a = ilm::AddGnssNavigationMessageListener::read(r).map_err(bad_parcel)?;
                self.add_gnss_listener(
                    caller,
                    gnss::Kind::NavigationMessages,
                    a.listener,
                    a.package_name,
                    a.attribution_tag,
                    a.listener_id,
                    true,
                    None,
                )?;
                ilm::write_add_gnss_navigation_message_listener_reply(&mut reply);
            }
            ilm::REMOVE_GNSS_NAVIGATION_MESSAGE_LISTENER => {
                let a = ilm::RemoveGnssNavigationMessageListener::read(r).map_err(bad_parcel)?;
                self.remove_gnss_listener(gnss::Kind::NavigationMessages, a.listener);
                ilm::write_remove_gnss_navigation_message_listener_reply(&mut reply);
            }
            ilm::ADD_GNSS_ANTENNA_INFO_LISTENER => {
                let a = ilm::AddGnssAntennaInfoListener::read(r).map_err(bad_parcel)?;
                self.add_gnss_listener(
                    caller,
                    gnss::Kind::AntennaInfo,
                    a.listener,
                    a.package_name,
                    a.attribution_tag,
                    a.listener_id,
                    false,
                    None,
                )?;
                ilm::write_add_gnss_antenna_info_listener_reply(&mut reply);
            }
            ilm::REMOVE_GNSS_ANTENNA_INFO_LISTENER => {
                let a = ilm::RemoveGnssAntennaInfoListener::read(r).map_err(bad_parcel)?;
                self.remove_gnss_listener(gnss::Kind::AntennaInfo, a.listener);
                ilm::write_remove_gnss_antenna_info_listener_reply(&mut reply);
            }
            ilm::ADD_PROVIDER_REQUEST_LISTENER => {
                let a = ilm::AddProviderRequestListener::read(r).map_err(bad_parcel)?;
                self.enforce_permission(caller, INTERACT_ACROSS_USERS)?;
                let h = handle(a.listener).ok_or_else(|| null("listener"))?;
                let strong = Arc::new(self.env.process.strong(h));
                self.with(|inner, env, _| {
                    for m in &mut inner.providers {
                        if m.visible_to(env, caller.uid, caller.pid) {
                            m.request_listeners.push(strong.clone());
                        }
                    }
                });
                ilm::write_add_provider_request_listener_reply(&mut reply);
            }
            ilm::REMOVE_PROVIDER_REQUEST_LISTENER => {
                let a = ilm::RemoveProviderRequestListener::read(r).map_err(bad_parcel)?;
                if let Some(h) = handle(a.listener) {
                    let mut inner = self.inner.lock().unwrap();
                    for m in &mut inner.providers {
                        m.request_listeners.retain(|l| l.handle != h);
                    }
                }
                ilm::write_remove_provider_request_listener_reply(&mut reply);
            }
            ilm::GET_GNSS_BATCH_SIZE => {
                ilm::GetGnssBatchSize::read(r).map_err(bad_parcel)?;
                // The HAL has no batching.
                ilm::write_get_gnss_batch_size_reply(&mut reply, 0);
            }
            ilm::START_GNSS_BATCH => {
                let a = ilm::StartGnssBatch::read(r).map_err(bad_parcel)?;
                self.enforce_permission(caller, LOCATION_HARDWARE)?;
                self.start_gnss_batch(caller, a)?;
                ilm::write_start_gnss_batch_reply(&mut reply);
            }
            ilm::FLUSH_GNSS_BATCH => {
                ilm::FlushGnssBatch::read(r).map_err(bad_parcel)?;
                self.enforce_permission(caller, LOCATION_HARDWARE)?;
                let batching = self.inner.lock().unwrap().batching;
                if let Some(h) = batching {
                    self.flush(caller, Some(GPS.into()), Key::Binder(h), 0, "listener")?;
                }
                ilm::write_flush_gnss_batch_reply(&mut reply);
            }
            ilm::STOP_GNSS_BATCH => {
                ilm::StopGnssBatch::read(r).map_err(bad_parcel)?;
                self.enforce_permission(caller, LOCATION_HARDWARE)?;
                let batching = self.inner.lock().unwrap().batching.take();
                if let Some(h) = batching {
                    self.unregister(Key::Binder(h));
                }
                ilm::write_stop_gnss_batch_reply(&mut reply);
            }
            ilm::HAS_PROVIDER => {
                let a = ilm::HasProvider::read(r).map_err(bad_parcel)?;
                let has = self.with(|inner, env, _| {
                    a.provider
                        .as_deref()
                        .is_some_and(|p| visible(inner, env, p, caller).is_some())
                });
                ilm::write_has_provider_reply(&mut reply, has);
            }
            ilm::GET_ALL_PROVIDERS => {
                ilm::GetAllProviders::read(r).map_err(bad_parcel)?;
                let names = self.with(|inner, env, _| {
                    inner
                        .providers
                        .iter()
                        .filter(|m| m.visible_to(env, caller.uid, caller.pid))
                        .map(|m| Some(m.name.clone()))
                        .collect::<Vec<_>>()
                });
                ilm::write_get_all_providers_reply(&mut reply, &Some(names));
            }
            ilm::GET_PROVIDERS => {
                let a = ilm::GetProviders::<Criteria>::read(r).map_err(bad_parcel)?;
                let names = self.get_providers(caller, a.criteria.as_ref(), a.enabled_only);
                ilm::write_get_providers_reply(
                    &mut reply,
                    &Some(names.into_iter().map(Some).collect()),
                );
            }
            ilm::GET_BEST_PROVIDER => {
                let a = ilm::GetBestProvider::<Criteria>::read(r).map_err(bad_parcel)?;
                let mut names = self.get_providers(caller, a.criteria.as_ref(), a.enabled_only);
                if names.is_empty() {
                    names = self.get_providers(caller, None, a.enabled_only);
                }
                let best = [FUSED, GPS, NETWORK]
                    .into_iter()
                    .find(|p| names.iter().any(|n| n == p))
                    .map(String::from)
                    .or_else(|| names.first().cloned());
                ilm::write_get_best_provider_reply(&mut reply, &best);
            }
            ilm::GET_PROVIDER_PROPERTIES => {
                let a = ilm::GetProviderProperties::read(r).map_err(bad_parcel)?;
                let name = a.provider.unwrap_or_default();
                let properties = self.with(|inner, env, _| {
                    visible(inner, env, &name, caller).map(|m| m.properties())
                });
                let Some(properties) = properties else {
                    return Err(does_not_exist(&name));
                };
                ilm::write_get_provider_properties_reply(&mut reply, properties.as_ref());
            }
            ilm::IS_PROVIDER_PACKAGE => {
                let a = ilm::IsProviderPackage::read(r).map_err(bad_parcel)?;
                self.enforce_permission(caller, READ_DEVICE_CONFIG)?;
                let package = a.package_name.unwrap_or_default();
                let is = self.with(|inner, _, _| {
                    inner.providers.iter().any(|m| {
                        a.provider.as_ref().is_none_or(|p| *p == m.name)
                            && m.identity().is_some_and(|i| {
                                i.package == package
                                    && (a.attribution_tag.is_none()
                                        || i.attribution_tag == a.attribution_tag)
                            })
                    })
                });
                ilm::write_is_provider_package_reply(&mut reply, is);
            }
            ilm::GET_PROVIDER_PACKAGES => {
                let a = ilm::GetProviderPackages::read(r).map_err(bad_parcel)?;
                self.enforce_permission(caller, READ_DEVICE_CONFIG)?;
                let name = a.provider.unwrap_or_default();
                let packages = self.with(|inner, env, _| {
                    visible(inner, env, &name, caller)
                        .and_then(|m| m.identity())
                        .map(|i| vec![Some(i.package)])
                        .unwrap_or_default()
                });
                ilm::write_get_provider_packages_reply(&mut reply, &Some(packages));
            }
            ilm::SET_EXTRA_LOCATION_CONTROLLER_PACKAGE => {
                let a = ilm::SetExtraLocationControllerPackage::read(r).map_err(bad_parcel)?;
                self.enforce_permission(caller, LOCATION_HARDWARE)?;
                self.inner.lock().unwrap().extra_controller = a.package_name;
                ilm::write_set_extra_location_controller_package_reply(&mut reply);
            }
            ilm::GET_EXTRA_LOCATION_CONTROLLER_PACKAGE => {
                ilm::GetExtraLocationControllerPackage::read(r).map_err(bad_parcel)?;
                let package = self.inner.lock().unwrap().extra_controller.clone();
                ilm::write_get_extra_location_controller_package_reply(&mut reply, &package);
            }
            ilm::SET_EXTRA_LOCATION_CONTROLLER_PACKAGE_ENABLED => {
                let a =
                    ilm::SetExtraLocationControllerPackageEnabled::read(r).map_err(bad_parcel)?;
                self.enforce_permission(caller, LOCATION_HARDWARE)?;
                self.inner.lock().unwrap().extra_controller_enabled = a.enabled;
                ilm::write_set_extra_location_controller_package_enabled_reply(&mut reply);
            }
            ilm::IS_EXTRA_LOCATION_CONTROLLER_PACKAGE_ENABLED => {
                ilm::IsExtraLocationControllerPackageEnabled::read(r).map_err(bad_parcel)?;
                let enabled = {
                    let inner = self.inner.lock().unwrap();
                    inner.extra_controller_enabled && inner.extra_controller.is_some()
                };
                ilm::write_is_extra_location_controller_package_enabled_reply(&mut reply, enabled);
            }
            ilm::IS_PROVIDER_ENABLED_FOR_USER => {
                let a = ilm::IsProviderEnabledForUser::read(r).map_err(bad_parcel)?;
                let user = self.env.system.handle_incoming_user(
                    caller.pid,
                    caller.uid,
                    a.user_id,
                    false,
                    "isProviderEnabledForUser",
                    None,
                )?;
                let name = a.provider.unwrap_or_default();
                let enabled = self.with(|inner, env, effects| {
                    visible(inner, env, &name, caller)
                        .is_some_and(|m| m.is_enabled(env, user, effects))
                });
                ilm::write_is_provider_enabled_for_user_reply(&mut reply, enabled);
            }
            ilm::IS_LOCATION_ENABLED_FOR_USER => {
                let a = ilm::IsLocationEnabledForUser::read(r).map_err(bad_parcel)?;
                let enabled = self.location_enabled_for_user(caller, a.user_id)?;
                ilm::write_is_location_enabled_for_user_reply(&mut reply, enabled);
            }
            ilm::SET_LOCATION_ENABLED_FOR_USER => {
                let a = ilm::SetLocationEnabledForUser::read(r).map_err(bad_parcel)?;
                self.set_location_enabled_for_user(caller, a.enabled, a.user_id)?;
                ilm::write_set_location_enabled_for_user_reply(&mut reply);
            }
            ilm::IS_ADAS_GNSS_LOCATION_ENABLED_FOR_USER => {
                let a = ilm::IsAdasGnssLocationEnabledForUser::read(r).map_err(bad_parcel)?;
                self.env.system.handle_incoming_user(
                    caller.pid,
                    caller.uid,
                    a.user_id,
                    false,
                    "isAdasGnssLocationEnabledForUser",
                    None,
                )?;
                // Only an automotive device keeps it on (LocationSettings).
                ilm::write_is_adas_gnss_location_enabled_for_user_reply(&mut reply, false);
            }
            ilm::SET_ADAS_GNSS_LOCATION_ENABLED_FOR_USER => {
                let a = ilm::SetAdasGnssLocationEnabledForUser::read(r).map_err(bad_parcel)?;
                self.env.system.handle_incoming_user(
                    caller.pid,
                    caller.uid,
                    a.user_id,
                    false,
                    "setAdasGnssLocationEnabledForUser",
                    None,
                )?;
                self.enforce_bypass(caller)?;
                // Filtered off on a device that is not automotive.
                ilm::write_set_adas_gnss_location_enabled_for_user_reply(&mut reply);
            }
            ilm::IS_AUTOMOTIVE_GNSS_SUSPENDED | ilm::SET_AUTOMOTIVE_GNSS_SUSPENDED => {
                if call.code == ilm::IS_AUTOMOTIVE_GNSS_SUSPENDED {
                    ilm::IsAutomotiveGnssSuspended::read(r).map(drop)
                } else {
                    ilm::SetAutomotiveGnssSuspended::read(r).map(drop)
                }
                .map_err(bad_parcel)?;
                self.enforce_permission(caller, CONTROL_AUTOMOTIVE_GNSS)?;
                let what = if call.code == ilm::IS_AUTOMOTIVE_GNSS_SUSPENDED {
                    "isAutomotiveGnssSuspended"
                } else {
                    "setAutomotiveGnssSuspended"
                };
                return Err(Exception::new(
                    EX_ILLEGAL_STATE,
                    format!("{what} only allowed on automotive devices"),
                ));
            }
            ilm::ADD_TEST_PROVIDER => {
                let a = ilm::AddTestProvider::<ProviderProperties>::read(r).map_err(bad_parcel)?;
                self.add_test_provider(caller, a)?;
                ilm::write_add_test_provider_reply(&mut reply);
            }
            ilm::REMOVE_TEST_PROVIDER => {
                let a = ilm::RemoveTestProvider::read(r).map_err(bad_parcel)?;
                self.remove_test_provider(caller, a)?;
                ilm::write_remove_test_provider_reply(&mut reply);
            }
            ilm::SET_TEST_PROVIDER_LOCATION => {
                let a = ilm::SetTestProviderLocation::<Location>::read(r).map_err(bad_parcel)?;
                self.set_test_provider_location(caller, a)?;
                ilm::write_set_test_provider_location_reply(&mut reply);
            }
            ilm::SET_TEST_PROVIDER_ENABLED => {
                let a = ilm::SetTestProviderEnabled::read(r).map_err(bad_parcel)?;
                self.set_test_provider_enabled(caller, a)?;
                ilm::write_set_test_provider_enabled_reply(&mut reply);
            }
            ilm::GET_GNSS_TIME_MILLIS => {
                ilm::GetGnssTimeMillis::read(r).map_err(bad_parcel)?;
                let time = self.with(|inner, env, _| {
                    let m = inner.manager(GPS)?;
                    let l = m.last_location_unsafe(
                        env,
                        env::USER_ALL,
                        PERMISSION_FINE,
                        false,
                        i64::MAX,
                    )?;
                    Some(LocationTime {
                        unix_epoch_time_ms: l.time_ms,
                        elapsed_realtime_ns: l.elapsed_realtime_ns,
                    })
                });
                ilm::write_get_gnss_time_millis_reply(&mut reply, time.as_ref());
            }
            ilm::SEND_EXTRA_COMMAND => {
                self.send_extra_command(caller, r, &mut reply)?;
            }
            ilm::GET_BACKGROUND_THROTTLING_WHITELIST => {
                ilm::GetBackgroundThrottlingWhitelist::read(r).map_err(bad_parcel)?;
                let list: Vec<Option<String>> = self
                    .env
                    .background_throttle_package_whitelist()
                    .into_iter()
                    .map(Some)
                    .collect();
                ilm::write_get_background_throttling_whitelist_reply(&mut reply, &Some(list));
            }
            ilm::GET_IGNORE_SETTINGS_ALLOWLIST => {
                ilm::GetIgnoreSettingsAllowlist::read(r).map_err(bad_parcel)?;
                ilm::write_get_ignore_settings_allowlist_reply(
                    &mut reply,
                    Some(&self.env.ignore_settings_allowlist()),
                );
            }
            ilm::GET_ADAS_ALLOWLIST => {
                ilm::GetAdasAllowlist::read(r).map_err(bad_parcel)?;
                ilm::write_get_adas_allowlist_reply(&mut reply, Some(&self.env.adas_allowlist()));
            }
            DUMP_TRANSACTION => {
                self.dump(call);
                reply.write_no_exception();
            }
            SHELL_COMMAND_TRANSACTION => {
                let command = ShellCommand::read(&self.env.process, r).map_err(bad_parcel)?;
                if command.has_output() {
                    self.shell_command(caller, command.from_adb(call.sender_euid)?);
                }
                reply.write_no_exception();
            }
            _ => return Ok(None),
        }
        Ok(Some(reply))
    }

    /// `isLocationEnabledForUser`.
    fn location_enabled_for_user(&self, caller: Caller, user: i32) -> Result<bool> {
        let user = self.incoming_user(caller, user, "isLocationEnabledForUser")?;
        Ok(self.env.location_enabled(user))
    }

    /// `setLocationEnabledForUser`.
    fn set_location_enabled_for_user(
        &self,
        caller: Caller,
        enabled: bool,
        user: i32,
    ) -> Result<()> {
        let user = self.incoming_user(caller, user, "setLocationEnabledForUser")?;
        self.enforce_calling(caller, WRITE_SECURE_SETTINGS, None)?;
        let mode = if enabled {
            LOCATION_MODE_ON
        } else {
            LOCATION_MODE_OFF
        };
        self.env.settings.put_secure(env::LOCATION_MODE, mode, user)
    }

    fn incoming_user(&self, caller: Caller, user: i32, name: &str) -> Result<i32> {
        self.env
            .system
            .handle_incoming_user(caller.pid, caller.uid, user, false, name, None)
    }
}
