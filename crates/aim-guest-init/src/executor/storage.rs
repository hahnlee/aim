//! Persistent properties, data mounts and vold.

use super::*;

impl GuestExecutor {
    /// Writes every `persist.*` property (`WritePersistentProperty`).
    pub fn write_persistent_properties(&self) -> Result<(), String> {
        let Some(path) = self.persistent_file() else {
            return Ok(());
        };
        let props: Vec<(String, String)> = self
            .props
            .borrow()
            .areas()
            .foreach()
            .into_iter()
            .filter(|(name, _)| name.starts_with("persist."))
            .collect();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        let temp = path.with_extension("tmp");
        std::fs::write(&temp, encode_persistent_properties(&props)).map_err(|e| e.to_string())?;
        if let Some(parent) = path.parent() {
            aim_storage::fscrypt::inherit(parent, &temp).map_err(|e| e.to_string())?;
        }
        std::fs::rename(&temp, &path).map_err(|e| e.to_string())
    }

    pub(super) fn mount_all(&mut self, args: &[String]) -> Result<Effect, String> {
        let mode = if args.iter().any(|a| a == "--early") {
            "early"
        } else if args.iter().any(|a| a == "--late") {
            "late"
        } else {
            "default"
        };
        let waited = match &self.data {
            Some(data) => data.borrow_mut().mount().inspect_err(|error| {
                self.fatal
                    .get_or_insert_with(|| format!("mount_all: {error}"));
            })?,
            None => Duration::ZERO,
        };
        let _ = self.set_property(
            &format!("ro.boottime.init.mount_all.{mode}"),
            &waited.as_millis().to_string(),
        );
        if mode == "early" {
            return Ok(Effect::Applied(format!(
                "mount_all --early: /data, /metadata and /cache mounted after {:.3} s; the other partitions are pre-extracted into the derived image",
                waited.as_secs_f64()
            )));
        }
        // queue_fs_event of what fs_mgr_mount_all reports for /data.
        let fstab = match args.iter().find(|a| !a.starts_with("--")) {
            Some(fstab) => {
                let host = self.fs.map.resolve(fstab, true)?.host;
                std::fs::read_to_string(&host).map_err(|e| format!("{fstab}: {e}"))?
            }
            None => String::new(),
        };
        let Some(options) = crate::fscrypt::data_file_encryption(&fstab) else {
            let _ = self.set_property("ro.crypto.state", "unencrypted");
            self.outbox
                .push_back(Outgoing::Trigger("nonencrypted".to_string()));
            return Ok(Effect::NoOp(format!(
                "mount_all ({mode}): partitions are pre-extracted and /data has no fileencryption=; ro.crypto.state=unencrypted, trigger nonencrypted"
            )));
        };
        if let Some(data) = self.data.clone() {
            if data.borrow().predates_fbe()? {
                let reason = "a data directory made without file-based encryption cannot get it (ADR 0016): recreate it";
                self.fatal
                    .get_or_insert_with(|| format!("mount_all: {reason}"));
                return Err(reason.to_string());
            }
            let claimed = data.borrow().claim_ce_protection();
            if let Err(reason) = claimed {
                self.fatal
                    .get_or_insert_with(|| format!("mount_all: {reason}"));
                return Err(reason);
            }
            data.borrow()
                .fscrypt()?
                .encrypt()
                .map_err(|e| format!("fscrypt: {e}"))?;
            let repaired = data.borrow().repair_policies();
            match repaired {
                Ok(None) => {}
                Ok(Some((repaired, took))) => self.log.push(format!(
                    "mount_all: gave {repaired} inodes below encrypted /data directories, which an earlier build wrote without a policy, their directory's ({:.3} s)",
                    took.as_secs_f64()
                )),
                Err(reason) => {
                    self.fatal
                        .get_or_insert_with(|| format!("mount_all: {reason}"));
                    return Err(reason);
                }
            }
        }
        // FS_MGR_MNTALL_DEV_FILE_ENCRYPTED.
        self.set_property("ro.crypto.state", "encrypted")?;
        self.set_property("ro.crypto.type", "file")?;
        self.outbox
            .push_back(Outgoing::Trigger("nonencrypted".to_string()));
        Ok(Effect::Applied(format!(
            "mount_all ({mode}): /data file-encrypted ({options}); ro.crypto.state=encrypted, ro.crypto.type=file, trigger nonencrypted"
        )))
    }

    pub(super) fn place_template(&mut self) {
        let placed = match &self.data {
            Some(data) => {
                let props = self.props.borrow();
                let config = aim_storage::data::parser_config(
                    props.get("persist.sys.locale"),
                    props.get("ro.sf.lcd_density"),
                );
                data.borrow().place_template(config.as_deref())
            }
            None => Ok(0),
        };
        let ready = placed.map(|moved| {
            if moved > 0 {
                self.log.push(format!(
                    "data template: placed {moved} files and directories"
                ));
            }
        });
        if let Err(error) = ready {
            self.log.push(format!("FATAL: {error}"));
            self.fatal.get_or_insert(error);
        }
    }

    /// `IsFbeEnabled`.
    pub(super) fn file_encrypted(&self) -> bool {
        self.props.borrow().property("ro.crypto.type").as_deref() == Some("file")
    }

    pub(super) fn start_vold(&mut self, op: VoldBoot) -> Result<CommandFlow, String> {
        let (server, events) = self.vold.clone().ok_or("missing Binder host")?;
        if self.vold_pending.is_some() {
            return Err("overlapping IVold commands".into());
        }
        if let Err(error) = std::thread::Builder::new()
            .name("init-vold".into())
            .spawn(move || {
                let start = Instant::now();
                let result = op.run(&server);
                boot_trace::span(&format!("IVold.{op:?}"), "transaction", "", start);
                let _ = events.send(crate::propsvc::PropertyEvent::VoldFinished(op, result));
            })
        {
            let message = format!("IVold worker: {error}");
            self.fatal.get_or_insert(message.clone());
            return Err(message);
        }
        self.vold_pending = Some(op);
        Ok(CommandFlow::ExecServiceRunning)
    }

    pub(crate) fn vold_finished(&mut self, op: VoldBoot, result: Result<(), String>) {
        self.vold_pending = None;
        if let Err(error) = &result {
            self.log.push(format!("IVold {op:?}: {error}"));
            if self.file_encrypted() && matches!(op, VoldBoot::Enable | VoldBoot::User0) {
                let arg = if op == VoldBoot::Enable {
                    "enablefilecrypto"
                } else {
                    "init_user0"
                };
                self.shutdown
                    .get_or_insert_with(|| format!("{RECOVERY_WIPE}{arg}_failed"));
            }
        }
        if op == VoldBoot::User0 && self.shutdown.is_none() {
            self.place_template();
        }
    }

    /// `ExecVdcRebootOnFailure`: `vdc --wait cryptfs <arg>`, whose failure
    /// on a device with FBE reboots into recovery to prompt for a data
    /// wipe, which ends this boot.
    pub(super) fn exec_vdc_reboot_on_failure(&mut self, arg: &str) -> Result<CommandFlow, String> {
        if self.vold.is_some() && self.filtered("vdc").is_none() {
            return self.start_vold(match arg {
                "enablefilecrypto" => VoldBoot::Enable,
                "init_user0" => VoldBoot::User0,
                _ => return Err(format!("unknown cryptfs operation {arg}")),
            });
        }
        let spec = ExecSpec {
            seclabel: None,
            user: None,
            group: None,
            supplementary_groups: Vec::new(),
            args: ["/system/bin/vdc", "--wait", "cryptfs", arg]
                .map(String::from)
                .to_vec(),
        };
        let reboot = self
            .file_encrypted()
            .then(|| format!("{RECOVERY_WIPE}{arg}_failed"));
        self.exec(&spec, true, reboot)
    }

    /// `FscryptSetDirectoryPolicy` for `mkdir`: a failure reboots into
    /// recovery to prompt for a data wipe, which ends this boot.
    pub(super) fn set_directory_policy(
        &mut self,
        path: &str,
        action: Action,
        reference: &str,
    ) -> Result<(), String> {
        let host = |guest: &str| self.fs.map.resolve(guest, true).map(|r| r.host);
        let (dir, reference, mode) = (
            host(path)?,
            host(&format!("/data{reference}"))?,
            host(&format!("/data{}", crate::fscrypt::KEY_MODE))?,
        );
        let props = self.props.borrow();
        let first_api_level = ["ro.product.first_api_level", "ro.build.version.sdk"]
            .iter()
            .find_map(|name| {
                props
                    .property(name)?
                    .parse()
                    .ok()
                    .filter(|level| *level != 0)
            })
            .unwrap_or(0);
        drop(props);
        let owner = match &self.data {
            Some(data) => data.borrow().fscrypt()?,
            None => return Err("no data filesystem to set a policy in".to_string()),
        };
        crate::fscrypt::set_directory_policy(
            &owner,
            first_api_level,
            &reference,
            &mode,
            action,
            &dir,
        )
        .map_err(|error| {
            self.shutdown
                .get_or_insert_with(|| format!("{RECOVERY_WIPE}set_policy_failed:{path}"));
            format!("{error}: init reboots into recovery to wipe /data")
        })
    }
}
