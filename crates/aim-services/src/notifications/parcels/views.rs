//! `RemoteViews` and its actions.

use super::bitmap::color_state_list;
use super::extras::remote_input;
use super::*;

/// `RemoteViews(Parcel)`, read past but for what `seen` keeps. The root
/// of a hierarchy (`depth` 0) carries the bitmap and collection caches its
/// children share.
pub(super) fn remote_views(
    r: &mut Reader<'_>,
    files: &dyn Files,
    depth: u32,
    seen: &mut Views,
) -> Result<()> {
    if depth > MAX_NESTED_VIEWS {
        return Err(BAD_VALUE);
    }
    let mode = r.read_i32()?;
    if depth == 0 {
        // BitmapCache: a typed list of bitmaps.
        for _ in 0..r.read_i32()?.max(0) {
            typed(r, |r| bitmap(r, files))?;
        }
        // RemoteCollectionCache: intent id, URI, items.
        for _ in 0..r.read_i32()?.max(0) {
            r.read_i32()?;
            r.read_string8()?;
            collection_items(r, files, depth, seen)?;
        }
    }
    match mode {
        // MODE_NORMAL
        0 => {
            typed(r, application_info)?;
            if r.read_i32()? != 0 {
                r.skip(8)?; // ideal size, a SizeF
            }
            for _ in 0..3 {
                r.read_i32()?; // layout, view id, light background layout
            }
            for _ in 0..r.read_i32()?.max(0) {
                view_action(r, files, depth, seen)?;
            }
        }
        // MODE_HAS_LANDSCAPE_AND_PORTRAIT
        1 => {
            remote_views(r, files, depth + 1, seen)?;
            remote_views(r, files, depth + 1, seen)?;
        }
        // MODE_HAS_SIZED_REMOTEVIEWS
        2 => {
            for _ in 0..r.read_i32()?.max(0) {
                remote_views(r, files, depth + 1, seen)?;
            }
        }
        _ => return Err(BAD_VALUE),
    }
    r.read_i32()?; // apply flags
    r.read_i64()?; // provider instance id
    r.read_bool()?; // has draw instructions
    Ok(())
}

/// `RemoteViews.RemoteCollectionItems(Parcel)`: its views, the first a
/// root of its own unless the items are attached to a hierarchy.
fn collection_items(
    r: &mut Reader<'_>,
    files: &dyn Files,
    depth: u32,
    seen: &mut Views,
) -> Result<()> {
    r.read_bool()?; // has stable ids
    r.read_i32()?; // view type count
    let length = r.read_i32()?;
    skip_array(r, 8)?; // ids
    let attached = r.read_bool()?;
    for i in 0..length.max(0) {
        let child = if i == 0 && !attached { 0 } else { depth + 1 };
        remote_views(r, files, child, seen)?;
    }
    Ok(())
}

/// `RemoteViews.RemoteResponse.readFromParcel`.
fn remote_response(r: &mut Reader<'_>) -> Result<()> {
    pending_intent(r)?;
    if r.read_bool()? {
        typed(r, crate::clip::intent)?; // fill-in intent
    }
    r.read_i32()?; // interaction type
    skip_array(r, 4)?; // view ids
    aim_service_aidl::read_string_list(r)?; // element names
    Ok(())
}

/// `RemoteViews.BaseReflectionAction(Parcel)`: its method and its value's
/// type.
fn reflection(r: &mut Reader<'_>) -> Result<(Option<String>, i32)> {
    r.read_i32()?; // view id
    let method = r.read_string8()?;
    Ok((method, r.read_i32()?))
}

/// One of a `RemoteViews`' actions: its tag, then the action
/// (`RemoteViews.getActionFromParcel`).
fn view_action(r: &mut Reader<'_>, files: &dyn Files, depth: u32, seen: &mut Views) -> Result<()> {
    let ints = |r: &mut Reader<'_>, n: usize| r.skip(4 * n);
    fn chronometer(seen: &mut Views) -> &mut ViewChronometer {
        seen.chronometer.get_or_insert_default()
    }
    match r.read_i32()? {
        // SetOnClickResponse, SetOnCheckedChangeResponse
        1 | 29 => {
            r.read_i32()?;
            remote_response(r)?;
        }
        // ReflectionAction
        2 => match reflection(r)? {
            // A Chronometer's (RemoteViews.setChronometer,
            // setChronometerCountDown).
            (Some(m), 1) if m == "setStarted" => chronometer(seen).started = r.read_i32()? != 0,
            (Some(m), 1) if m == "setCountDown" => {
                chronometer(seen).count_down = r.read_i32()? != 0
            }
            (Some(m), 5) if m == "setBase" => chronometer(seen).base = r.read_i64()?,
            // boolean, byte, short, int, float, char, blend mode
            (_, 1..=4 | 6 | 8 | 17) => ints(r, 1)?,
            // long, double
            (_, 5 | 7) => r.skip(8)?,
            (_, 9) => {
                r.read_string8()?;
            }
            (_, 10) => {
                char_sequence(r)?;
            }
            (_, 11) => {
                typed(r, uri)?;
            }
            (_, 12) => {
                typed(r, |r| bitmap(r, files))?;
            }
            (_, 13) => skip_bundle_or_null(r)?,
            (_, 14) => {
                typed(r, crate::clip::intent)?;
            }
            (_, 15) => {
                typed(r, color_state_list)?;
            }
            (_, 16) => {
                typed(r, |r| icon(r, files))?;
            }
            _ => {}
        },
        // SetDrawableTint: view, target background, color, mode
        3 => ints(r, 4)?,
        // ViewGroupActionAdd: view, index, stable id, the views
        4 => {
            ints(r, 3)?;
            remote_views(r, files, depth + 1, seen)?;
        }
        // ViewContentNavigation, SetEmptyView, ViewGroupActionRemove,
        // SetCompoundButtonChecked, SetRadioGroupChecked
        5 | 6 | 7 | 26 | 27 => ints(r, 2)?,
        // SetPendingIntentTemplate, SetOnStylusHandwritingResponse
        8 | 34 => {
            r.read_i32()?;
            pending_intent(r)?;
        }
        // SetRemoteViewsAdapterIntent
        10 => {
            r.read_i32()?;
            typed(r, crate::clip::intent)?;
        }
        // TextViewDrawableAction: four icons, or four resources
        11 => {
            ints(r, 2)?;
            if r.read_i32()? != 0 {
                for _ in 0..4 {
                    typed(r, |r| icon(r, files))?;
                }
            } else {
                ints(r, 4)?;
            }
        }
        // BitmapReflectionAction: view, method, bitmap id
        12 => {
            r.read_i32()?;
            r.read_string8()?;
            r.read_i32()?;
        }
        // TextViewSizeAction: view, units, size
        13 => ints(r, 3)?,
        // ViewPaddingAction
        14 => ints(r, 5)?,
        // SetRemoteInputsAction
        18 => {
            r.read_i32()?;
            for _ in 0..r.read_i32()?.max(0) {
                typed(r, remote_input)?;
            }
        }
        // LayoutParamAction
        19 => ints(r, 4)?,
        // SetRippleDrawableColor: a ColorStateList by writeParcelable
        21 => {
            r.read_i32()?;
            if r.read_string16()?.is_some() {
                color_state_list(r)?;
            }
        }
        // SetIntTagAction, SetViewOutlinePreferredRadiusAction
        22 | 28 => ints(r, 3)?,
        // RemoveFromParentAction
        23 => ints(r, 1)?,
        // ResourceReflectionAction, AttributeReflectionAction: type, id
        24 | 32 => {
            reflection(r)?;
            ints(r, 2)?;
        }
        // ComplexUnitDimensionReflectionAction: value, unit
        25 => {
            reflection(r)?;
            ints(r, 2)?;
        }
        // NightModeReflectionAction: light and dark values
        30 => match reflection(r)?.1 {
            16 => {
                typed(r, |r| icon(r, files))?;
                typed(r, |r| icon(r, files))?;
            }
            15 => {
                typed(r, color_state_list)?;
                typed(r, color_state_list)?;
            }
            4 => ints(r, 2)?,
            _ => return Err(BAD_VALUE),
        },
        // SetRemoteCollectionItemListAdapterAction: view, intent id,
        // replaced, the service intent, else the items
        31 => {
            ints(r, 3)?;
            if typed(r, crate::clip::intent)?.is_none() {
                collection_items(r, files, depth, seen)?;
            }
        }
        // Draw instructions (behind a flag) and unknown actions.
        _ => return Err(BAD_TYPE),
    }
    Ok(())
}
