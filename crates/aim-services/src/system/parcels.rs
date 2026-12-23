//! Parcels of the activity, app ops and content managers' replies.

use super::*;

/// `ContentProviderHolder`, up to its provider: the first binder past
/// its `ProviderInfo`.
pub(super) struct ContentProviderHolder {
    pub(super) provider: Option<Binder>,
}

impl ReadParcelable for ContentProviderHolder {
    fn read_from(r: &mut Reader<'_>) -> ParcelResult<Self> {
        let Some(at) = r.next_object() else {
            return Ok(Self { provider: None });
        };
        r.set_position(at);
        Ok(Self {
            provider: r.read_binder()?,
        })
    }
}

/// `Uri.StringUri` (`Uri.writeToParcel`: its type and its string).
pub(super) struct StringUri<'a>(pub(super) &'a str);

impl WriteParcelable for StringUri<'_> {
    fn write_to(&self, p: &mut Parcel) {
        p.write_i32(1);
        p.write_string8(Some(self.0));
    }
}

/// `ParcelFileDescriptor` (`writeToParcel` without a comm channel: 0, the
/// fd), as the fd's index in this process.
pub(super) struct ParcelFileDescriptor(pub(super) u32);

impl ReadParcelable for ParcelFileDescriptor {
    fn read_from(r: &mut Reader<'_>) -> ParcelResult<Self> {
        if r.read_i32()? != 0 {
            return Err(aim_binder_host::parcel::BAD_VALUE);
        }
        Ok(Self(r.read_fd()?))
    }
}

/// `SyncNotedAppOp`'s mode and the attribution tag it was noted under.
pub(crate) struct NotedOp {
    pub(crate) mode: i32,
    pub(super) attribution_tag: Option<String>,
}

impl ReadParcelable for NotedOp {
    fn read_from(r: &mut Reader<'_>) -> ParcelResult<Self> {
        // Which of the nullable fields follow.
        let fields = r.read_i32()?;
        let mode = r.read_i32()?;
        r.read_i32()?; // the op
        let attribution_tag = if fields & 0x4 != 0 {
            r.read_string16()?
        } else {
            None
        };
        Ok(Self {
            mode,
            attribution_tag,
        })
    }
}

/// `SyncNotedAppOp`, not read: the note's mode is the one already decided.
pub(super) struct SyncNotedAppOp;

impl ReadParcelable for SyncNotedAppOp {
    fn read_from(_: &mut Reader<'_>) -> ParcelResult<Self> {
        Ok(Self)
    }
}

/// `ParceledListSlice`, up to its length.
pub(super) struct ParceledListSlice {
    pub(super) len: i32,
}

impl ReadParcelable for ParceledListSlice {
    fn read_from(r: &mut Reader<'_>) -> ParcelResult<Self> {
        Ok(Self { len: r.read_i32()? })
    }
}

/// `ActivityTaskManager.RootTaskInfo`, up to `TaskInfo.effectiveUid`.
pub(super) struct RootTaskInfo {
    pub(super) effective_uid: i32,
}

impl ReadParcelable for RootTaskInfo {
    fn read_from(r: &mut Reader<'_>) -> ParcelResult<Self> {
        let rect = |r: &mut Reader<'_>| -> ParcelResult<()> {
            if r.read_i32()? != 0 {
                (0..4).try_for_each(|_| r.read_i32().map(drop))?;
            }
            Ok(())
        };
        rect(r)?; // bounds
        aim_service_aidl::read_int_array(r)?; // child task ids
        aim_service_aidl::read_string_list(r)?; // child task names
        for _ in 0..r.read_i32()?.max(0) {
            rect(r)?; // child task bounds
        }
        aim_service_aidl::read_int_array(r)?; // child task user ids
        r.read_i32()?; // visible
        r.read_i32()?; // position
        r.read_i32()?; // TaskInfo.userId
        r.read_i32()?; // taskId
        Ok(Self {
            effective_uid: r.read_i32()?,
        })
    }
}
