//! Android's system services as native macOS implementations (ADR 0013).
//!
//! A native service implements a platform service's AIDL interface at the
//! pinned image's version (the codes and parcels generated into
//! `aim-service-aidl`), is backed by macOS where macOS owns the function,
//! and is registered with the original servicemanager under the original
//! name; SystemServer no longer starts the original
//! (`image/native-services`). Apps and the framework code in their
//! processes cannot tell the difference.
//!
//! The services run in the process that hosts the binder driver
//! (guest-init), as one binder process with the system uid
//! ([`aim_binder_host::local`]). docs/system-services.md tracks which
//! services are native and how they conform.

mod vold_boot;
pub use vold_boot::VoldBoot;
pub mod boot_trace;
mod bundle;
pub mod clip;
pub mod clipboard;
mod clipboard_permissions;
mod dump;
mod java;
pub mod locale;
pub mod location;
pub mod media;
mod mirror;
mod nonces;
pub mod notifications;
mod pasteboard;
mod persistable;
mod service_host;
mod settings;
mod shell;
pub mod statusbar;
mod system;
pub mod thermal;
pub mod tzdata;
pub mod uimode;
mod uri;
pub mod vibrator;
pub mod volume;

use std::sync::Arc;

use aim_binder_driver::{Credentials, Device, Driver};
use aim_binder_host::local::{LocalProcess, Service};
use aim_binder_host::parcel::Binder;

/// `Process.SYSTEM_UID`: the native services act as system_server did.
const SYSTEM_UID: u32 = 1000;
/// The name the service host registers with servicemanager, where the
/// device's system service in system_server finds it
/// (java/device-services).
const SERVICE_HOST: &str = "aim.service_host";
/// system_server's SELinux context, which servicemanager checks the
/// registration of these names against.
const SYSTEM_SERVER_CONTEXT: &str = "u:r:system_server:s0";

/// `SystemServer.sMaxBinderThreads`.
const SYSTEM_SERVER_BINDER_THREADS: u32 = 31;

/// The native services of a boot.
pub struct NativeServices {
    system: Arc<system::System>,
    services: Vec<(String, Binder)>,
    shutdown: std::sync::Mutex<ShutdownPhase>,
}

enum ShutdownPhase {
    Open,
    Closed(Result<(), String>),
}

impl NativeServices {
    /// Creates the services named `names` (the binder names of
    /// `image/native-services`) as nodes of a new binder process.
    pub fn new(driver: &Arc<Driver>, names: &[String]) -> Result<Self, String> {
        Self::new_for_namespace(driver, names, std::process::id() as i32)
    }
    pub fn new_for_namespace(
        driver: &Arc<Driver>,
        names: &[String],
        guest_pid: i32,
    ) -> Result<Self, String> {
        if guest_pid <= 0 {
            return Err("invalid native service process identifier".into());
        }
        let process = LocalProcess::open(
            driver,
            Device::Binder,
            Credentials {
                pid: guest_pid,
                euid: SYSTEM_UID,
                security_context: Some(SYSTEM_SERVER_CONTEXT.into()),
            },
        );
        // These services answer what system_server answered, with its pool
        // (SystemServer.sMaxBinderThreads): callers it serves may wait on
        // system_server while it waits on them.
        process.set_max_threads(SYSTEM_SERVER_BINDER_THREADS);
        let system = system::System::new(
            process.clone(),
            &[&clipboard::APP_OPS[..], &location::APP_OPS[..]].concat(),
        );
        let settings = settings::Settings::new(process.clone(), system.clone());
        // First, so system_server finds it whichever services are native.
        let mut services = vec![(
            SERVICE_HOST.to_string(),
            process.add_service(Arc::new(service_host::ServiceHost::new(
                process.clone(),
                &system,
            ))),
        )];
        for name in names {
            // A service and the names it is published under, as its
            // original publishes them.
            let published: Vec<(&str, Arc<dyn Service>)> = match name.as_str() {
                "clipboard" => vec![(
                    "clipboard",
                    clipboard::ClipboardService::new(
                        process.clone(),
                        system.clone(),
                        settings.clone(),
                    ),
                )],
                "location" => vec![(
                    "location",
                    location::LocationManagerService::new(
                        process.clone(),
                        system.clone(),
                        settings.clone(),
                    ),
                )],
                "vibrator_manager" => vec![
                    (
                        "vibrator_manager",
                        vibrator::VibratorManagerService::new(process.clone(), system.clone()),
                    ),
                    (
                        "external_vibrator_service",
                        Arc::new(vibrator::ExternalVibratorService),
                    ),
                ],
                "uimode" => vec![(
                    "uimode",
                    uimode::UiModeManagerService::new(
                        process.clone(),
                        system.clone(),
                        settings.clone(),
                    ),
                )],
                "thermalservice" => vec![(
                    "thermalservice",
                    thermal::ThermalManagerService::new(process.clone(), system.clone()),
                )],
                other => return Err(format!("no native implementation of `{other}`")),
            };
            for (name, service) in published {
                services.push((name.to_string(), process.add_service(service)));
            }
        }
        locale::start(process.clone(), &system);
        process.start();
        Ok(Self {
            system,
            services,
            shutdown: std::sync::Mutex::new(ShutdownPhase::Open),
        })
    }

    /// Registers every service with servicemanager, which must be ready
    /// (`servicemanager.ready`); again after it restarted.
    pub fn register(&self) -> Result<(), String> {
        for (name, binder) in &self.services {
            self.system
                .add_service(name, *binder)
                .map_err(|e| format!("addService({name}): {}", e.message))?;
        }
        Ok(())
    }

    /// Retire boot-scoped service resources before the data volume detaches,
    /// even when another holder still retains this facade.
    pub fn shutdown(&self) -> Result<(), String> {
        let mut phase = self.shutdown.lock().unwrap();
        if let ShutdownPhase::Closed(result) = &*phase {
            return result.clone();
        }
        let result = self.system.process().shutdown();
        // Called from one of its own threads: another may still close it.
        *phase = match &result {
            Err(error) if error.raw_os_error() == Some(libc::EDEADLK) => ShutdownPhase::Open,
            result => ShutdownPhase::Closed(
                result
                    .as_ref()
                    .map(|_| ())
                    .map_err(|error| format!("native Binder shutdown: {error}")),
            ),
        };
        result.map_err(|error| format!("native Binder shutdown: {error}"))
    }
}

impl Drop for NativeServices {
    fn drop(&mut self) {
        if let Err(error) = self.shutdown() {
            eprintln!("{error}");
        }
    }
}

#[cfg(test)]
mod service_tests {
    use super::*;
    use std::{fs, os::fd::AsRawFd};

    #[test]
    fn activity_manager_stays_with_system_server() {
        assert!(matches!(
            NativeServices::new(&Driver::new(), &["activity".into()]),
            Err(message) if message.contains("no native implementation of `activity`")
        ));
    }

    struct DataKeeper(Arc<fs::File>);
    impl aim_binder_host::local::Service for DataKeeper {
        fn descriptor(&self) -> &str {
            "test.IDataKeeper"
        }
        fn transact(
            &self,
            _: &mut aim_binder_host::local::Call<'_>,
        ) -> aim_binder_host::local::Reply {
            let _ = self.0.metadata().unwrap();
            Ok(aim_binder_host::parcel::Parcel::new())
        }
    }

    #[test]
    fn native_services_shutdown_releases_registered_data_file_while_retained() {
        let path =
            std::env::temp_dir().join(format!("aim-native-services-stop-{}", std::process::id()));
        fs::write(&path, b"owned service data").unwrap();
        let file = Arc::new(fs::File::open(&path).unwrap());
        let fd = file.as_raw_fd();
        let weak = Arc::downgrade(&file);
        let services = Arc::new(NativeServices::new(&Driver::new(), &[]).unwrap());
        let retained = services.clone();
        services
            .system
            .process()
            .add_service(Arc::new(DataKeeper(file)));
        assert!(unsafe { libc::fcntl(fd, libc::F_GETFD) } >= 0);
        services.shutdown().unwrap();
        assert_eq!(Arc::strong_count(&retained), 2);
        assert!(matches!(
            &*retained.shutdown.lock().unwrap(),
            ShutdownPhase::Closed(Ok(()))
        ));
        // The file is closed with its last owner. Its descriptor number may
        // already be reused by another test thread, so it proves nothing.
        assert!(weak.upgrade().is_none());
        retained.shutdown().unwrap();
        fs::remove_file(path).unwrap();
    }
}
