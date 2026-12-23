//! Who may read, replace or describe a clip.

use super::*;

impl ClipboardService {
    /// `getIntendingUserId`.
    fn intending_user(&self, caller: &Caller, package: Option<&str>, user_id: i32) -> Result<i32> {
        let calling_user = user_of(caller.uid);
        if calling_user == user_id {
            return Ok(calling_user);
        }
        self.system.handle_incoming_user(
            caller.pid,
            caller.uid,
            user_id,
            true,
            "checkClipboardServiceCallingUser",
            package,
        )
    }

    /// `getIntendingUid`.
    pub(super) fn intending_uid(
        &self,
        caller: &Caller,
        package: Option<&str>,
        user_id: i32,
    ) -> Result<i32> {
        Ok(self.intending_user(caller, package, user_id)? * PER_USER_RANGE + app_of(caller.uid))
    }

    /// `getIntendingDeviceId`, for a device without virtual devices: only
    /// the default device has a clipboard (#430).
    pub(super) fn intending_device(requested: i32) -> i32 {
        if requested == DEVICE_ID_DEFAULT {
            DEVICE_ID_DEFAULT
        } else {
            DEVICE_ID_INVALID
        }
    }

    /// `isDefaultIme`: the package of `Settings.Secure.DEFAULT_INPUT_METHOD`
    /// (`ComponentName.unflattenFromString`).
    fn is_default_ime(&self, user_id: i32, package: &str) -> Result<bool> {
        let ime = self.settings.secure(SECURE_DEFAULT_INPUT_METHOD, user_id)?;
        Ok(ime
            .as_deref()
            .and_then(|c| c.split_once('/'))
            .is_some_and(|(p, _)| p == package))
    }

    /// `clipboardAccessAllowed`.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn access_allowed(
        &self,
        caller_uid: i32,
        op: i32,
        package: Option<&str>,
        attribution_tag: Option<&str>,
        uid: i32,
        user_id: i32,
        device_id: i32,
        note: bool,
    ) -> Result<bool> {
        let package = package.unwrap_or_default();
        self.system.check_package(uid, package)?;
        if device_id == DEVICE_ID_INVALID {
            return Ok(false);
        }
        // Writing needs no focus; the original's permission and IME
        // lookups decide nothing for it, so they are left out. The rest is
        // the original's disjunction with the mirrored inputs first, so a
        // focused app's read asks no other service.
        let allowed = op != OP_READ_CLIPBOARD
            || (device_id == DEVICE_ID_DEFAULT && self.system.uid_focused(uid)?)
            || self.is_default_ime(user_id, package)?
            || self
                .system
                .package_has_permission(READ_CLIPBOARD_IN_BACKGROUND, package)?
            || (self.system.uid_focused(caller_uid)?
                && self
                    .system
                    .package_has_permission(INTERNAL_SYSTEM_WINDOW, package)?);
        if !allowed {
            eprintln!(
                "clipboard: denying clipboard access to {package}, application is not in focus nor is it a system service for user {user_id}"
            );
            return Ok(false);
        }
        Ok(self
            .system
            .app_op(note, op, uid, package, attribution_tag)?
            == MODE_ALLOWED)
    }

    /// `getClipboardLocked`: whether the user's clipboard exists.
    pub(super) fn clipboard_exists(&self, user_id: i32, device_id: i32) -> Result<bool> {
        if self
            .state
            .lock()
            .unwrap()
            .clipboards
            .contains_key(&(user_id, device_id))
        {
            return Ok(true);
        }
        if !self.system.user_running(user_id)? {
            return Ok(false);
        }
        self.state
            .lock()
            .unwrap()
            .clipboards
            .insert((user_id, device_id), Clipboard::default());
        Ok(true)
    }

    /// The one owner of all clipboard grants, as in ClipboardService.
    pub(super) fn permission_owner(&self) -> Result<Arc<crate::clipboard_permissions::UriOwner>> {
        let mut owner = self.permission_owner.lock().unwrap();
        if owner.is_none() {
            *owner = Some(Arc::new(self.system.new_clipboard_uri_owner()?));
        }
        Ok(owner.as_ref().expect("created").clone())
    }

    /// `revokeUris`: the old clip's exact read grants, across all readers.
    /// Called under the clipboard lock, including replacement by Mac text
    /// and automatic clearing, so a paste cannot resurrect an old grant.
    pub(super) fn revoke_uris(&self, board: &Clipboard) -> Result<()> {
        let owner = self.permission_owner.lock().unwrap().clone();
        if let (Some(owner), Some(Primary::Clip { clip, .. })) = (owner, &board.primary) {
            for (uri, user) in
                clip_content_uris(clip, user_of(board.primary_uid.unwrap_or(NOBODY_UID)))
            {
                owner.revoke(&uri, user)?;
            }
        }
        Ok(())
    }

    /// `addActiveOwnerLocked`, before returning a clip. The app's package
    /// identity was checked by `clipboardAccessAllowed`.
    pub(super) fn grant_active_owner(&self, user: i32, device: i32, package: &str) -> Result<()> {
        let mut st = self.state.lock().unwrap();
        let Some(board) = st.clipboards.get_mut(&(user, device)) else {
            return Ok(());
        };
        if board.active_permission_owners.contains(package) {
            return Ok(());
        }
        if let Some(Primary::Clip { clip, .. }) = &board.primary {
            let uid = board.primary_uid.expect("clip's source uid");
            for (uri, source_user) in clip_content_uris(clip, user_of(uid)) {
                self.permission_owner()?.grant(
                    &self.system,
                    uid,
                    package,
                    &uri,
                    source_user,
                    user,
                )?;
            }
        }
        if board.primary.is_some() {
            board.active_permission_owners.insert(package.into());
        }
        Ok(())
    }

    /// The clip to hand out, the Mac's read now.
    pub(super) fn clip_of(primary: &Primary) -> Option<ClipData> {
        match primary {
            Primary::Clip { clip, .. } => Some((**clip).clone()),
            Primary::Mac { timestamp } => pasteboard::text()
                .map(|text| ClipData::host(&text, pasteboard::html().as_deref(), *timestamp)),
        }
    }

    /// `checkDataOwner`: throws unless `uid` may grant read access to each
    /// item's content URI and intent data.
    fn check_data_owner(&self, clip: &ClipData, uid: i32) -> Result<()> {
        for (uri, user) in clip_content_uris(clip, user_of(uid)) {
            self.system.check_grant_uri_permission(
                uid,
                &uri,
                FLAG_GRANT_READ_URI_PERMISSION,
                user,
            )?;
        }
        Ok(())
    }

    /// `checkAndSetPrimaryClip`.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn check_and_set(
        &self,
        caller: &Caller,
        clip: Option<ClipData>,
        package: Option<&str>,
        attribution_tag: Option<&str>,
        user_id: i32,
        device_id: i32,
        source_package: Option<&str>,
    ) -> Result<()> {
        let Some(mut clip) = clip.filter(|c| !c.items.is_empty()) else {
            return Err(Exception::illegal_argument("No items"));
        };
        let uid = self.intending_uid(caller, package, user_id)?;
        let user = user_of(uid);
        let device = Self::intending_device(device_id);
        if !self.access_allowed(
            caller.uid,
            OP_WRITE_CLIPBOARD,
            package,
            attribution_tag,
            uid,
            user,
            device,
            true,
        )? {
            return Ok(());
        }
        self.check_data_owner(&clip, uid)?;
        clip.keep_files(&|fd| self.process.file(fd))
            .map_err(|_| Exception::illegal_argument("bad parcel: a file descriptor is gone"))?;
        let held = clip
            .handles()
            .into_iter()
            .map(|h| self.process.strong(h))
            .collect();
        self.set_primary(Some((clip, held)), uid, device, source_package)?;
        self.schedule_auto_clear(user_id, device)
    }

    /// The common part of the read methods: the intending user and device,
    /// or `None` when the caller may not read.
    pub(super) fn readable(
        &self,
        caller: &Caller,
        package: Option<&str>,
        attribution_tag: Option<&str>,
        user_id: i32,
        device_id: i32,
        note: bool,
    ) -> Result<Option<(i32, i32, i32)>> {
        let uid = self.intending_uid(caller, package, user_id)?;
        let user = user_of(uid);
        let device = Self::intending_device(device_id);
        if !self.access_allowed(
            caller.uid,
            OP_READ_CLIPBOARD,
            package,
            attribution_tag,
            uid,
            user,
            device,
            note,
        )? || self.system.device_locked(user, device_id)?
        {
            return Ok(None);
        }
        Ok(Some((uid, user, device)))
    }

    pub(super) fn enforce(&self, caller: &Caller, permission: &str) -> Result<()> {
        self.system
            .enforce_permission(permission, caller.pid, caller.uid)
    }

    /// The check of the access notification methods, with their message.
    pub(super) fn enforce_access_notifications(&self, caller: &Caller) -> Result<()> {
        if self.system.check_permission(
            MANAGE_CLIPBOARD_ACCESS_NOTIFICATION,
            caller.pid,
            caller.uid,
        )? {
            return Ok(());
        }
        Err(Exception::security(
            "areClipboardAccessNotificationsEnable requires permission MANAGE_CLIPBOARD_ACCESS_NOTIFICATION",
        ))
    }
}
