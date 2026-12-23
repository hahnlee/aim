//! Actions, extras and messages.

use super::bitmap::byte_array;
use super::*;

/// `Notification.Action(Parcel)`.
pub(super) fn action(r: &mut Reader<'_>, files: &dyn Files) -> Result<Action> {
    typed(r, |r| icon(r, files))?;
    let title = char_sequence(r)?;
    let intent = typed(r, pending_intent)?.flatten();
    skip_bundle_or_null(r)?; // extras
    let mut inputs = Vec::new();
    let count = r.read_i32()?;
    for _ in 0..count.max(0) {
        if let Some(i) = typed(r, remote_input)? {
            inputs.push(i);
        }
    }
    for _ in 0..4 {
        r.read_i32()?; // generated replies, semantic, contextual, authentication
    }
    Ok(Action {
        title,
        intent,
        inputs,
    })
}

/// `RemoteInput(Parcel)`.
pub(super) fn remote_input(r: &mut Reader<'_>) -> Result<RemoteInput> {
    let result_key = r.read_string16()?.unwrap_or_default();
    let label = char_sequence(r)?;
    let choices = r.read_i32()?;
    for _ in 0..choices.max(0) {
        char_sequence(r)?;
    }
    r.read_i32()?; // flags
    r.read_i32()?; // edit choices before sending
    skip_bundle_or_null(r)?;
    let types = r.read_i32()?; // allowed data types: an ArraySet of values
    for _ in 0..types.max(0) {
        skip_value(r)?;
    }
    Ok(RemoteInput { result_key, label })
}

/// One `writeValue`, skipped.
pub(crate) fn skip_value(r: &mut Reader<'_>) -> Result<()> {
    let kind = r.read_i32()?;
    if length_prefixed(kind) {
        let len = r.read_i32()?;
        return r.skip(len.max(0) as usize);
    }
    match kind {
        VAL_NULL => {}
        VAL_STRING => {
            r.read_string16()?;
        }
        VAL_INTEGER | VAL_SHORT | VAL_BOOLEAN | VAL_BYTE | VAL_CHAR => {
            r.read_i32()?;
        }
        VAL_LONG | VAL_DOUBLE => {
            r.read_i64()?;
        }
        VAL_FLOAT => {
            r.read_f32()?;
        }
        VAL_BUNDLE | VAL_PERSISTABLEBUNDLE => skip_bundle_or_null(r)?,
        VAL_CHARSEQUENCE => {
            char_sequence(r)?;
        }
        VAL_BYTEARRAY => {
            byte_array(r)?;
        }
        VAL_STRINGARRAY => {
            aim_service_aidl::read_string_list(r)?;
        }
        VAL_IBINDER => {
            r.read_binder()?;
        }
        VAL_INTARRAY | VAL_BOOLEANARRAY | VAL_SHORTARRAY | VAL_CHARARRAY | VAL_FLOATARRAY => {
            skip_array(r, 4)?
        }
        VAL_LONGARRAY | VAL_DOUBLEARRAY => skip_array(r, 8)?,
        VAL_CHARSEQUENCEARRAY => {
            for _ in 0..r.read_i32()?.max(0) {
                char_sequence(r)?;
            }
        }
        VAL_SIZE | VAL_SIZEF => r.skip(8)?,
        _ => return Err(BAD_TYPE),
    }
    Ok(())
}

/// A value read as text (a `String` or `CharSequence`); other values are
/// skipped.
pub(crate) fn text_value(r: &mut Reader<'_>, kind: i32) -> Result<Option<String>> {
    match kind {
        VAL_STRING => r.read_string16(),
        VAL_CHARSEQUENCE => char_sequence(r),
        _ => Ok(None),
    }
}

/// A bundle's entries (`BaseBundle.writeToParcelInner`): `visit` reads a
/// value it wants and returns true; the others are skipped. -1 is null.
pub(crate) fn walk_bundle(
    r: &mut Reader<'_>,
    visit: &mut dyn FnMut(&str, i32, &mut Reader<'_>) -> Result<bool>,
) -> Result<()> {
    let length = r.read_i32()?;
    if length <= 0 {
        return Ok(());
    }
    if !matches!(r.read_i32()?, BUNDLE_MAGIC | BUNDLE_MAGIC_NATIVE) {
        return Err(BAD_VALUE);
    }
    let end = r.position() + length as usize;
    for _ in 0..r.read_i32()?.max(0) {
        let key = r.read_string16()?.unwrap_or_default();
        let at = r.position();
        let kind = r.read_i32()?;
        if length_prefixed(kind) {
            let len = r.read_i32()?;
            let value_end = r.position() + len.max(0) as usize;
            // A value it cannot read is skipped by its length.
            let _ = visit(&key, kind, r);
            r.set_position(value_end);
        } else if !visit(&key, kind, r)? {
            r.set_position(at);
            skip_value(r)?;
        }
    }
    r.set_position(end);
    r.read_bool()?; // has an intent
    Ok(())
}

/// `writeParcelable`'s class name, then the parcelable, if it is a
/// `Bitmap` or an `Icon`.
pub(crate) fn parcelable_image(r: &mut Reader<'_>, files: &dyn Files) -> Result<Option<Icon>> {
    Ok(match r.read_string16()?.as_deref() {
        Some("android.graphics.Bitmap") => {
            Some(bitmap(r, files)?.map_or(Icon::Unreadable, Icon::Image))
        }
        Some("android.graphics.drawable.Icon") => Some(icon(r, files)?),
        _ => None,
    })
}

/// `Notification.extras`.
pub(super) fn extras(r: &mut Reader<'_>, files: &dyn Files) -> Result<Extras> {
    let mut e = Extras::default();
    walk_bundle(r, &mut |key, kind, r| {
        let text = |r: &mut Reader<'_>, slot: &mut Option<String>| -> Result<bool> {
            *slot = text_value(r, kind)?;
            Ok(matches!(kind, VAL_STRING | VAL_CHARSEQUENCE))
        };
        let flag = |r: &mut Reader<'_>, slot: &mut bool| -> Result<bool> {
            *slot = r.read_i32()? != 0;
            Ok(true)
        };
        match (key, kind) {
            ("android.title", _) => text(r, &mut e.title),
            ("android.text", _) => text(r, &mut e.text),
            ("android.subText", _) => text(r, &mut e.sub_text),
            ("android.bigText", _) => text(r, &mut e.big_text),
            ("android.conversationTitle", _) => text(r, &mut e.conversation_title),
            ("android.textLines", VAL_CHARSEQUENCEARRAY) => {
                for _ in 0..r.read_i32()?.max(0) {
                    e.lines.extend(char_sequence(r)?);
                }
                Ok(true)
            }
            ("android.picture" | "android.pictureIcon", VAL_PARCELABLE) => {
                e.picture = parcelable_image(r, files)?;
                Ok(true)
            }
            ("android.largeIcon", VAL_PARCELABLE) => {
                e.large_icon = parcelable_image(r, files)?;
                Ok(true)
            }
            ("android.shortCriticalText", _) => text(r, &mut e.short_critical_text),
            ("android.template", _) => text(r, &mut e.template),
            ("android.showChronometer", VAL_BOOLEAN) => flag(r, &mut e.show_chronometer),
            ("android.chronometerCountDown", VAL_BOOLEAN) => flag(r, &mut e.chronometer_count_down),
            ("android.progressIndeterminate", VAL_BOOLEAN) => {
                flag(r, &mut e.progress_indeterminate)
            }
            ("android.colorized", VAL_BOOLEAN) => flag(r, &mut e.colorized),
            ("android.progress", VAL_INTEGER) => {
                e.progress = Some(r.read_i32()?);
                Ok(true)
            }
            ("android.progressMax", VAL_INTEGER) => {
                e.progress_max = Some(r.read_i32()?);
                Ok(true)
            }
            ("android.mediaSession", _) => {
                e.media_session = true;
                Ok(false)
            }
            ("android.callType", VAL_INTEGER) => {
                e.call_type = r.read_i32()?;
                Ok(true)
            }
            ("android.messages", VAL_PARCELABLEARRAY) => {
                for _ in 0..r.read_i32()?.max(0) {
                    if r.read_string16()?.as_deref() != Some("android.os.Bundle") {
                        return Err(BAD_VALUE);
                    }
                    e.messages.push(message(r)?);
                }
                Ok(true)
            }
            _ => Ok(false),
        }
    })?;
    Ok(e)
}

/// `Notification.MessagingStyle.Message.toBundle()`.
fn message(r: &mut Reader<'_>) -> Result<Message> {
    let mut m = Message::default();
    walk_bundle(r, &mut |key, kind, r| match (key, kind) {
        ("text", _) => {
            m.text = text_value(r, kind)?;
            Ok(matches!(kind, VAL_STRING | VAL_CHARSEQUENCE))
        }
        ("sender", _) if m.sender.is_none() => {
            m.sender = text_value(r, kind)?;
            Ok(matches!(kind, VAL_STRING | VAL_CHARSEQUENCE))
        }
        // A Person: its name comes first.
        ("sender_person", VAL_PARCELABLE) => {
            if r.read_string16()?.as_deref() == Some("android.app.Person") {
                m.sender = char_sequence(r)?;
            }
            Ok(true)
        }
        _ => Ok(false),
    })?;
    Ok(m)
}
