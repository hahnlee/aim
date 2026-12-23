//! The callbacks the service hands out.

use super::*;

/// The `ICancellationSignal` of a current-location request.
pub(super) struct CancelCurrent {
    pub(super) service: Weak<LocationManagerService>,
    pub(super) provider: String,
    pub(super) key: Key,
    /// Keeps the callback's handle this registration's until cancelled.
    pub(super) callback: Arc<Strong>,
}

impl Service for CancelCurrent {
    fn descriptor(&self) -> &str {
        cancellation::DESCRIPTOR
    }

    fn transact(&self, call: &mut Call<'_>) -> Reply {
        if call.code != cancellation::CANCEL {
            return Err(UNKNOWN_TRANSACTION);
        }
        let _ = &self.callback;
        if let Some(service) = self.service.upgrade() {
            service.with(|inner, env, effects| {
                if let Some(m) = inner.manager(&self.provider) {
                    m.remove(env, self.key, effects);
                }
            });
        }
        Ok(Parcel::new())
    }
}

/// A pending intent's cancel listener (`IResultReceiver`).
pub(super) struct CancelReceiver {
    pub(super) service: Weak<LocationManagerService>,
    pub(super) provider: String,
    pub(super) key: Key,
}

impl Service for CancelReceiver {
    fn descriptor(&self) -> &str {
        result_receiver::DESCRIPTOR
    }

    fn transact(&self, call: &mut Call<'_>) -> Reply {
        if call.code != result_receiver::SEND {
            return Err(UNKNOWN_TRANSACTION);
        }
        let (service, provider, key) = (self.service.clone(), self.provider.clone(), self.key);
        if let Some(s) = service.upgrade() {
            let fg = s.fg.clone();
            fg.post(move || {
                if let Some(service) = service.upgrade() {
                    service.with(|inner, env, effects| {
                        if let Some(m) = inner.manager(&provider) {
                            m.remove(env, key, effects);
                        }
                    });
                }
            });
        }
        Ok(Parcel::new())
    }
}

/// A token binder: the owner of the service's app op restrictions.
pub(super) struct Token;

impl Service for Token {
    fn descriptor(&self) -> &str {
        ""
    }

    fn transact(&self, _: &mut Call<'_>) -> Reply {
        Err(UNKNOWN_TRANSACTION)
    }
}
