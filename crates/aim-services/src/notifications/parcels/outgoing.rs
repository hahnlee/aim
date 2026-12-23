//! Parcels the bridge sends.

use super::*;

/// `ComponentName`.
pub struct ComponentName<'a>(pub &'a str, pub &'a str);

impl aim_service_aidl::WriteParcelable for ComponentName<'_> {
    fn write_to(&self, p: &mut Parcel) {
        p.write_string16(Some(self.0));
        p.write_string16(Some(self.1));
    }
}

/// `NotificationVisibility`: shown, in Notification Center.
pub struct Visibility<'a>(pub &'a str);

impl aim_service_aidl::WriteParcelable for Visibility<'_> {
    fn write_to(&self, p: &mut Parcel) {
        p.write_string16(Some(self.0));
        p.write_i32(0); // rank
        p.write_i32(1); // count
        p.write_i32(1); // visible
        p.write_string16(Some("LOCATION_UNKNOWN"));
    }
}

/// A bundle of `entries` written by `write`, as `writeToParcelInner`.
pub(super) fn write_bundle(p: &mut Parcel, entries: usize, write: impl FnOnce(&mut Parcel)) {
    let length_at = p.position();
    p.write_i32(0);
    p.write_i32(BUNDLE_MAGIC);
    let start = p.position();
    p.write_i32(entries as i32);
    write(p);
    let length = (p.position() - start) as i32;
    p.set_i32_at(length_at, length);
    p.write_bool(false); // has an intent
}

/// `ActivityOptions` for sending a notification's `PendingIntent` as
/// SystemUI does: the sender's background activity start privileges
/// apply (`MODE_BACKGROUND_ACTIVITY_START_ALLOWED`).
pub struct SendOptions;

impl aim_service_aidl::WriteParcelable for SendOptions {
    fn write_to(&self, p: &mut Parcel) {
        write_bundle(p, 1, |p| {
            p.write_string16(Some("android.pendingIntent.backgroundActivityAllowed"));
            p.write_i32(VAL_INTEGER);
            p.write_i32(1);
        });
    }
}

/// The fill-in intent of a reply, as `RemoteInput.addResultsToIntent` and
/// `setResultsSource(SOURCE_FREE_FORM_INPUT)` make it: a clip whose
/// intent carries the results.
pub struct ReplyIntent<'a> {
    pub result_key: &'a str,
    pub text: &'a str,
}

/// An `Intent` with only `clip` and `extras` set.
fn write_intent(p: &mut Parcel, clip: Option<&dyn Fn(&mut Parcel)>, extras: &dyn Fn(&mut Parcel)) {
    p.write_string8(None); // action
    p.write_i32(0); // data
    p.write_string8(None); // type
    p.write_string8(None); // identifier
    p.write_i32(0); // flags
    p.write_i32(0); // extended flags
    p.write_string8(None); // package
    p.write_string16(None); // component
    p.write_i32(0); // source bounds
    p.write_i32(0); // categories
    p.write_i32(0); // selector
    match clip {
        Some(c) => {
            p.write_i32(1);
            c(p);
        }
        None => p.write_i32(0),
    }
    p.write_i32(-2); // content user hint: UserHandle.USER_CURRENT
    extras(p);
    p.write_i32(0); // original intent
    p.write_i32(0); // creator token
}

impl aim_service_aidl::WriteParcelable for ReplyIntent<'_> {
    fn write_to(&self, p: &mut Parcel) {
        let results = |p: &mut Parcel| {
            write_bundle(p, 2, |p| {
                p.write_string16(Some("android.remoteinput.resultsData"));
                p.write_i32(VAL_BUNDLE);
                write_bundle(p, 1, |p| {
                    p.write_string16(Some(self.result_key));
                    p.write_i32(VAL_CHARSEQUENCE);
                    write_char_sequence(p, Some(self.text));
                });
                p.write_string16(Some("android.remoteinput.resultsSource"));
                p.write_i32(VAL_INTEGER);
                p.write_i32(0); // SOURCE_FREE_FORM_INPUT
            })
        };
        let clip = |p: &mut Parcel| {
            // ClipDescription: label, MIME types, extras, timestamp,
            // styled, classification status, confidences.
            write_char_sequence(p, Some("android.remoteinput.results"));
            aim_service_aidl::write_string_list(p, Some(&[Some("text/vnd.android.intent".into())]));
            p.write_i32(-1);
            p.write_i64(0);
            p.write_bool(false);
            p.write_i32(2); // CLASSIFICATION_NOT_PERFORMED
            p.write_i32(0);
            p.write_i32(0); // icon
            p.write_i32(1);
            // The item: no text or HTML, the intent, no sender, URI,
            // activity info or links.
            write_char_sequence(p, None);
            p.write_string8(None);
            p.write_i32(1);
            write_intent(p, None, &results);
            for _ in 0..4 {
                p.write_i32(0);
            }
        };
        write_intent(p, Some(&clip), &|p| p.write_i32(-1));
    }
}
