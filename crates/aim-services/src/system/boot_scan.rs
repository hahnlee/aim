//! Package restrictions and boot scan state.

use super::*;

impl System {
    /// Initialize captured users under the retained boot owner and pinned policy.
    pub fn commit_initial_package_restrictions(
        &self,
        bridge: &Arc<crate::package::bootstrap::Bridge>,
        store: &mut crate::package::owner::Store,
        scan: &crate::package::scan::SigningScan,
        user: u32,
        sections: aim_android_xml::Element,
    ) -> std::result::Result<(), crate::package::owner::WriteError> {
        use crate::package::owner::WriteError;
        self.check_package_bootstrap(bridge)
            .map_err(|error| WriteError {
                committed: false,
                message: format!("initial user bootstrap owner: {error:?}"),
            })?;
        store.commit_initial_scan_restrictions(
            scan,
            user,
            crate::package::restrictions::PINNED_CROSS_USER_SUSPENSIONS,
            sections,
        )?;
        self.check_package_bootstrap(bridge)
            .map_err(|error| WriteError {
                committed: true,
                message: format!("initial user bootstrap owner after commit: {error:?}"),
            })
    }

    /// Initialize constructor shared identities under the retained early bridge.
    /// Keep partial settings/UID/permission effects if a later owner fails.
    pub fn initialize_package_shared_users(
        &self,
        bridge: &Arc<crate::package::bootstrap::Bridge>,
        config: &crate::package::system_config::SystemConfig,
        settings: &mut crate::package::settings::Settings,
        ids: &mut crate::package::owner::app_ids::AppIds,
        owners: &mut impl crate::package::settings::ReadOwners,
    ) -> Result<Vec<crate::package::owner::shared_users::Rejected>> {
        self.check_package_bootstrap(bridge)?;
        let boot = crate::package::owner::shared_users::Bootstrap::new(config);
        settings
            .initialize_shared_bootstrap(&boot, ids, owners)
            .map_err(|error| {
                Exception::new(aim_binder_host::parcel::EX_ILLEGAL_STATE, error.to_string())
            })?;
        self.check_package_bootstrap(bridge)?;
        Ok(boot.rejected)
    }

    /// Recover through the native record dispatcher, sharing registration and
    /// per-attempt state across package, shared UID and keyset containers.
    pub fn recover_owned_package_settings(
        &self,
        bridge: &Arc<crate::package::bootstrap::Bridge>,
        data: &std::path::Path,
        users: &[u32],
        settings: &mut crate::package::settings::Settings,
        ids: &mut crate::package::owner::app_ids::AppIds,
        attempt: &mut crate::package::settings::PackageReadAttempt,
        owners: &mut impl crate::package::settings::ReadOwners,
    ) -> std::result::Result<
        (
            crate::package::owner::Store,
            crate::package::owner::recovery::Report,
        ),
        crate::package::owner::recovery::Error,
    > {
        use crate::package::{
            owner::recovery::{Error, ReadError},
            settings::PackageReadAttempt,
        };
        self.check_package_bootstrap(bridge)
            .map_err(|error| Error {
                events: Vec::new(),
                message: format!("settings bootstrap owner: {error:?}"),
            })?;
        owners
            .start_attempt(settings, &attempt.pending)
            .map_err(|error| Error {
                events: Vec::new(),
                message: error.to_string(),
            })?;
        *attempt = PackageReadAttempt::default();
        let strict = bridge
            .domain_uuid_strict_validation()
            .map_err(|error| Error {
                events: Vec::new(),
                message: format!("settings domain UUID owner: {error:?}"),
            })?;
        let recovered =
            self.recover_package_settings(bridge, data, users, settings, |bytes, settings| {
                let read = settings.read_owned_document(bytes, ids, attempt, strict, owners);
                if matches!(read, Err(ReadError::File(_))) {
                    // failRead recursively starts a new attempt even if no file remains.
                    owners.start_attempt(settings, &attempt.pending)?;
                    *attempt = PackageReadAttempt::default();
                }
                read
            })?;
        Ok(recovered)
    }

    /// Prepare native first-boot code using the caller's captured early owner.
    /// Carry that same bridge through saved phases and completion/publication.
    /// The result is unpublished until reconciliation and snapshot gates finish.
    pub fn scan_package_first_boot(
        &self,
        bridge: &Arc<crate::package::bootstrap::Bridge>,
        apks: &crate::package::write::Apks,
        config: &crate::package::system_config::SystemConfig,
        properties: &dyn Fn(&str) -> Option<String>,
        policy: crate::package::bootstrap::ScanPolicy<'_>,
    ) -> std::result::Result<
        crate::package::scan::SystemImageScan,
        crate::package::bootstrap::BootError,
    > {
        self.check_package_boot_scan(bridge, apks)?;
        let scan = bridge
            .resolve_boot(config, properties)?
            .scan_first_boot(apks, policy)?;
        self.check_package_boot_scan(bridge, apks)?;
        Ok(scan)
    }

    /// Scan restored system settings before data APK reconciliation. Mutations
    /// remain with the supplied owner; this does not persist or publish it.
    pub fn scan_package_saved_system(
        &self,
        bridge: &Arc<crate::package::bootstrap::Bridge>,
        owner: &mut crate::package::scan::SigningScan,
        apks: &crate::package::write::Apks,
        config: &crate::package::system_config::SystemConfig,
        properties: &dyn Fn(&str) -> Option<String>,
        policy: crate::package::bootstrap::ScanPolicy<'_>,
        saved: crate::package::scan::SavedSystemScanInputs<'_>,
    ) -> std::result::Result<
        crate::package::bootstrap::SavedSystemPhase,
        crate::package::bootstrap::BootError,
    > {
        self.check_package_boot_scan(bridge, apks)?;
        let scan = bridge
            .resolve_boot(config, properties)?
            .scan_saved_system(owner, apks, policy, saved)?;
        self.check_package_boot_scan(bridge, apks)?;
        Ok(scan)
    }

    /// Run restored system and data phases against one captured original owner.
    /// The caller retains mutations on failure; persistence/publication follows.
    pub fn scan_package_saved_boot(
        &self,
        bridge: &Arc<crate::package::bootstrap::Bridge>,
        owner: &mut crate::package::scan::SigningScan,
        apks: &crate::package::write::Apks,
        config: &crate::package::system_config::SystemConfig,
        properties: &dyn Fn(&str) -> Option<String>,
        policy: crate::package::bootstrap::ScanPolicy<'_>,
        saved: crate::package::scan::SavedSystemScanInputs<'_>,
        volumes: &[String],
        expecting_better: &std::collections::BTreeSet<String>,
        is_incremental: &dyn Fn(&str) -> std::result::Result<bool, String>,
        destinations: &std::collections::BTreeMap<
            String,
            crate::package::scan::NativeLibraryDestination<'_>,
        >,
    ) -> std::result::Result<
        crate::package::bootstrap::SavedBootScan,
        crate::package::bootstrap::BootError,
    > {
        use crate::package::bootstrap::{BootError, DataBootInputs, SavedBootScan};
        self.check_package_boot_scan(bridge, apks)?;
        let boot = bridge.resolve_boot(config, properties)?;
        let data_users = saved.users;
        let first_boot_or_upgrade = saved.first_boot_or_upgrade;
        let old_stub_packages = saved.old_stub_packages;
        let resources = saved.resources;
        let system = boot.scan_saved_system(owner, apks, policy, saved)?;
        let platform = owner
            .loaded_packages()
            .get("android")
            .ok_or_else(|| {
                BootError::Scan(crate::package::scan::SigningError::Fatal(
                    crate::package::scan::Error {
                        package: "android".into(),
                        path: String::new(),
                        phase: "platform",
                        message: "data admission requires the scanned platform signing owner"
                            .into(),
                    },
                ))
            })?
            .collected_signing
            .clone();
        let data = boot.scan_data(
            owner,
            apks,
            policy,
            DataBootInputs {
                factories: &system.system,
                platform: &platform,
                volumes,
                users: data_users,
                removal: None,
                first_boot_or_upgrade,
                old_stub_packages,
                expecting_better,
                is_incremental,
                destinations,
                resources,
            },
        )?;
        self.check_package_boot_scan(bridge, apks)?;
        Ok(SavedBootScan { system, data })
    }
}
