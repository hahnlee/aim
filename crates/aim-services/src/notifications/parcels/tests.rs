use super::*;

struct NoFiles;

impl Files for NoFiles {
    fn read(&self, _: u32, _: usize) -> Option<Vec<u8>> {
        None
    }
}

fn cs(p: &mut Parcel, s: &str) {
    write_char_sequence(p, Some(s));
}

/// A 1x1 RGBA bitmap in place, as `Bitmap_writeToParcel` writes it.
fn java_bitmap(p: &mut Parcel) {
    p.write_i32(0);
    p.write_i32(RGBA_8888);
    p.write_i32(PREMUL);
    p.write_i32(-1);
    p.write_i32(1);
    p.write_i32(1);
    p.write_i32(4);
    p.write_i32(160);
    p.write_i64(7);
    p.write_i32(0);
    p.write_i32(4);
    p.write_i32(i32::from_le_bytes([1, 2, 3, 4]));
    p.write_i32(0); // no gainmap
}

/// `ApplicationInfo.writeToParcel` of an app with one shared library,
/// not squashed.
fn java_application_info(p: &mut Parcel) {
    p.write_i32(0); // squashing: the first copy
    p.write_string8(Some("com.example.App"));
    p.write_string8(Some("com.example"));
    p.write_i32(0x7f0a_0000);
    cs(p, "Example");
    p.write_i32(0x7f08_0000);
    p.write_i32(0);
    p.write_i32(-1); // meta-data
    for _ in 0..3 {
        p.write_i32(0);
    }
    for s in [Some("com.example"), None, Some("com.example"), None] {
        p.write_string8(s);
    }
    p.write_i32(0x7f0f_0001); // theme
    for _ in 0..6 {
        p.write_i32(0);
    }
    p.write_i32(1);
    p.write_i64(1);
    p.write_i64(2);
    for _ in 0..2 {
        p.write_string8(None);
    }
    p.write_string8(Some("/data/app/~~a/com.example-b/base.apk"));
    p.write_string8(Some("/data/app/~~a/com.example-b/base.apk"));
    p.write_i32(1);
    p.write_string8(Some("config.en"));
    p.write_i32(-1);
    p.write_i32(-1);
    p.write_i32(1); // split dependencies: {1: [0]}
    p.write_i32(1);
    p.write_i32(VAL_INTARRAY);
    p.write_i32(1);
    p.write_i32(0);
    for _ in 0..3 {
        p.write_string8(Some("/lib"));
    }
    p.write_i32(0);
    p.write_string8(Some("arm64-v8a"));
    p.write_string8(None);
    p.write_i32(-1);
    p.write_i32(0);
    p.write_string8(Some("default:targetSdkVersion=36"));
    p.write_string8(None);
    p.write_i32(-1);
    p.write_i32(1); // a shared library
    p.write_i32(1);
    p.write_string8(Some("/system/framework/lib.jar"));
    p.write_string8(None);
    p.write_i32(1);
    p.write_i32(1);
    p.write_string8(Some("/system/framework/lib.jar"));
    p.write_string8(Some("lib"));
    p.write_i64(-1);
    p.write_i32(0);
    p.write_string16(Some("android.content.pm.VersionedPackage"));
    p.write_string8(Some("android"));
    p.write_i64(36);
    p.write_i32(-1); // dependent packages
    p.write_i32(-1); // dependencies
    p.write_bool(false);
    p.write_i32(0);
    p.write_i32(-1);
    p.write_i32(-1); // optional shared libraries
    for _ in 0..3 {
        p.write_string8(Some("/data/user/0/com.example"));
    }
    for v in [10_123, 24, 36] {
        p.write_i32(v);
    }
    p.write_i64(3);
    for _ in 0..3 {
        p.write_i32(1);
    }
    p.write_string8(None);
    p.write_string8(None);
    for _ in 0..8 {
        p.write_i32(0);
    }
    p.write_string8(None);
    p.write_i32(-1);
    p.write_i32(36);
    p.write_string8(Some("REL"));
    p.write_string8(None);
    for _ in 0..4 {
        p.write_i32(0);
    }
    p.write_string8(None);
    for _ in 0..3 {
        p.write_i32(0);
    }
    p.write_i32(1); // raw external storage access: unset
    p.write_i64(5);
    p.write_i32(1);
    p.write_string16(Some("com.example"));
    p.write_string16(Some("com.example.App"));
    for _ in 0..3 {
        p.write_i32(0);
    }
    p.write_i32(-1);
}

/// A custom view as `RemoteViews.writeToParcel` writes one with
/// `setTextViewText` and `setImageViewBitmap`: the bitmap in the root's
/// cache, the application info in full (or, `squashed`, as an offset
/// back to an earlier copy).
fn java_remote_views(p: &mut Parcel, squashed: bool) {
    p.write_i32(0); // MODE_NORMAL
    p.write_i32(1); // bitmap cache
    p.write_i32(1);
    java_bitmap(p);
    p.write_i32(0); // collection cache
    p.write_i32(1);
    if squashed {
        p.write_i32(400);
    } else {
        java_application_info(p);
    }
    p.write_i32(0); // ideal size
    p.write_i32(0x7f0c_0001);
    p.write_i32(-1);
    p.write_i32(0);
    p.write_i32(5); // actions
    p.write_i32(2); // ReflectionAction: setText, a CharSequence
    p.write_i32(0x7f09_0001);
    p.write_string8(Some("setText"));
    p.write_i32(10);
    cs(p, "Custom");
    // RemoteViews.setChronometer and setChronometerCountDown: a long
    // and two booleans.
    p.write_i32(2);
    p.write_i32(0x7f09_0003);
    p.write_string8(Some("setBase"));
    p.write_i32(5);
    p.write_i64(123_456);
    for method in ["setStarted", "setCountDown"] {
        p.write_i32(2);
        p.write_i32(0x7f09_0003);
        p.write_string8(Some(method));
        p.write_i32(1);
        p.write_i32(1);
    }
    p.write_i32(12); // BitmapReflectionAction: setImageBitmap, bitmap 0
    p.write_i32(0x7f09_0002);
    p.write_string8(Some("setImageBitmap"));
    p.write_i32(0);
    p.write_i32(0); // apply flags
    p.write_i64(-1);
    p.write_bool(false);
}

/// A notification as `Notification.writeToParcelImpl` writes a
/// builder's: a resource small icon, a content intent, a bitmap large
/// icon in place, big text and messages in its extras, one action
/// with a remote input, a channel; with `custom`, custom content and
/// big content views (`DecoratedCustomViewStyle`).
pub(crate) fn java_notification(p: &mut Parcel, intent: Binder, custom: bool) {
    p.write_i32(1);
    p.write_binder(None); // allowlist token
    p.write_i64(1);
    p.write_i64(2);
    p.write_i32(1); // small icon: a resource
    p.write_i32(2);
    p.write_string16(Some("com.example"));
    p.write_i32(0x7f01_0001);
    p.write_bool(false);
    p.write_f32(0.0);
    p.write_i32(0); // no tint
    p.write_i32(9); // blend mode
    p.write_i32(0); // number
    p.write_i32(1);
    p.write_binder(Some(intent));
    p.write_i32(0); // delete intent
    p.write_i32(0); // ticker
    p.write_i32(0); // ticker view
    p.write_i32(custom as i32); // content view
    if custom {
        java_remote_views(p, false);
    }
    p.write_i32(1); // large icon: a 1x1 RGBA bitmap in place
    p.write_i32(1);
    java_bitmap(p);
    p.write_i32(0);
    p.write_i32(3);
    p.write_i32(0); // defaults
    p.write_i32(FLAG_ONLY_ALERT_ONCE);
    p.write_i32(0); // sound
    p.write_i32(-1);
    p.write_i32(1); // audio attributes
    for v in [5, 0, 0, 0, 0] {
        p.write_i32(v);
    }
    aim_service_aidl::write_string_list(p, Some(&[]));
    p.write_i32(-1977);
    p.write_i32(-1); // vibrate
    for _ in 0..4 {
        p.write_i32(0);
    }
    p.write_i32(0); // full-screen intent
    p.write_i32(0); // priority
    p.write_string8(Some("msg"));
    p.write_string8(Some("group"));
    p.write_string8(None);
    write_bundle(p, 4, |p| {
        p.write_string16(Some("android.title"));
        p.write_i32(VAL_CHARSEQUENCE);
        p.write_i32(0); // spanned, one StyleSpan
        p.write_string8(Some("Title"));
        p.write_i32(7);
        p.write_i32(1);
        p.write_i32(0);
        for v in [0, 5, 0x11] {
            p.write_i32(v);
        }
        p.write_i32(0);
        p.write_string16(Some("android.bigText"));
        p.write_i32(VAL_STRING);
        p.write_string16(Some("Big text"));
        p.write_string16(Some("android.extensions"));
        p.write_i32(VAL_PARCELABLE);
        p.write_i32(8);
        p.write_string16(Some("x"));
        p.write_string16(Some("android.messages"));
        p.write_i32(VAL_PARCELABLEARRAY);
        let length_at = p.position();
        p.write_i32(0);
        let start = p.position();
        p.write_i32(1);
        p.write_string16(Some("android.os.Bundle"));
        write_bundle(p, 2, |p| {
            p.write_string16(Some("text"));
            p.write_i32(VAL_CHARSEQUENCE);
            cs(p, "hi");
            p.write_string16(Some("time"));
            p.write_i32(VAL_LONG);
            p.write_i64(3);
        });
        let len = (p.position() - start) as i32;
        p.set_i32_at(length_at, len);
    });
    p.write_i32(1); // actions
    p.write_i32(1);
    p.write_i32(0); // no icon
    cs(p, "Reply");
    p.write_i32(1);
    p.write_binder(Some(intent));
    p.write_i32(0); // extras: empty
    p.write_i32(1);
    p.write_i32(1);
    p.write_string16(Some("reply_key"));
    cs(p, "Message");
    p.write_i32(-1);
    p.write_i32(0);
    p.write_i32(0);
    p.write_i32(-1);
    p.write_i32(-1);
    for _ in 0..4 {
        p.write_i32(0);
    }
    p.write_i32(custom as i32); // big content view
    if custom {
        java_remote_views(p, true);
    }
    p.write_i32(0); // heads-up view
    p.write_i32(0); // visibility
    p.write_i32(0); // public version
    p.write_i32(0); // color
    p.write_i32(1);
    p.write_string8(Some("chat"));
    p.write_i64(0);
    p.write_i32(0); // shortcut id
    p.write_i32(0); // locus id
    p.write_i32(0); // badge icon
    p.write_i32(0); // settings text
    p.write_i32(0); // group alert behavior
    p.write_i32(0); // bubble metadata
    p.write_bool(true);
    p.write_i32(0); // FGS defer behavior
    // allPendingIntents: the content intent, twice (an ArraySet of
    // parcelables).
    p.write_i32(2);
    for _ in 0..2 {
        p.write_i32(VAL_PARCELABLE);
        let length_at = p.position();
        p.write_i32(0);
        let start = p.position();
        p.write_string16(Some("android.app.PendingIntent"));
        p.write_binder(Some(intent));
        let len = (p.position() - start) as i32;
        p.set_i32_at(length_at, len);
    }
}

/// A `StatusBarNotification` of `java_notification`.
fn java_sbn(intent: Binder, custom: bool) -> Parcel {
    let mut p = Parcel::new();
    p.write_string16(Some("com.example"));
    p.write_string16(Some("com.example"));
    p.write_i32(5);
    p.write_i32(0); // no tag
    p.write_i32(10_123);
    p.write_i32(99);
    java_notification(&mut p, intent, custom);
    p.write_i32(10); // user
    p.write_i64(4); // post time
    p.write_i32(0); // override group key
    p.write_i32(0); // instance id
    p
}

#[test]
fn reads_a_builder_notification() {
    let intent = Binder::Local(0x10);
    let p = java_sbn(intent, false);
    let mut r = Reader::new(p.data(), p.objects());
    let sbn = StatusBarNotification::read(&mut r, &NoFiles).unwrap();
    let n = &sbn.notification;
    assert!(n.complete);
    assert_eq!(sbn.key(), "10|com.example|5|null|10123");
    assert_eq!(r.remaining(), 0);
    assert_eq!(n.content_intent, Some(intent));
    assert_eq!(n.flags, FLAG_ONLY_ALERT_ONCE);
    assert_eq!(n.group.as_deref(), Some("group"));
    assert_eq!(n.channel_id.as_deref(), Some("chat"));
    assert_eq!(n.extras.title.as_deref(), Some("Title"));
    assert_eq!(n.extras.big_text.as_deref(), Some("Big text"));
    assert_eq!(n.extras.messages[0].text.as_deref(), Some("hi"));
    assert_eq!(
        n.large_icon,
        Some(Icon::Image(Image::Rgba {
            width: 1,
            height: 1,
            premultiplied: true,
            pixels: vec![1, 2, 3, 4],
        }))
    );
    assert_eq!(n.actions.len(), 1);
    assert_eq!(n.actions[0].title.as_deref(), Some("Reply"));
    assert_eq!(n.actions[0].inputs[0].result_key, "reply_key");
    assert_eq!(n.binders().count(), 2);
    assert_eq!(n.when, 1);
    assert_eq!(
        n.small_icon,
        Some(Icon::Resource {
            package: "com.example".into(),
            id: 0x7f01_0001,
        })
    );
    assert!(!n.views.custom);
}

#[test]
fn reads_a_data_icon_in_place() {
    let png = [0x89, b'P', b'N', b'G', 1];
    let mut p = Parcel::new();
    p.write_i32(3); // TYPE_DATA
    p.write_i32(png.len() as i32);
    p.write_i32(png.len() as i32); // writeBlob: its length,
    p.write_i32(0); // BLOB_INPLACE,
    p.write_raw(&png, &[]); // then the bytes, padded
    p.write_i32(0); // no tint
    p.write_i32(9);
    let mut r = Reader::new(p.data(), p.objects());
    assert_eq!(
        icon(&mut r, &NoFiles).unwrap(),
        Icon::Image(Image::Encoded(png.to_vec()))
    );
    assert_eq!(r.remaining(), 0);
}

/// `Bitmap.writeToParcel` of a bitmap with a gainmap: the base image is
/// read, and the gainmap's contents and metadata are read past to the
/// next field; a truncated gainmap is refused.
#[test]
fn reads_past_a_gainmap() {
    let with_gainmap = |metadata: usize| {
        let mut p = Parcel::new();
        java_bitmap(&mut p);
        let n = p.data().len();
        // The base bitmap's own `writeBoolean(false)` becomes true.
        let mut data = p.data()[..n - 4].to_vec();
        data.extend_from_slice(&1i32.to_le_bytes());
        let mut p = Parcel::new();
        p.write_raw(&data, &[]);
        p.write_i32(1); // writeTypedObject(Gainmap): present
        p.write_i32(1); // its contents, writeTypedObject(Bitmap)
        java_bitmap(&mut p);
        for _ in 0..metadata {
            p.write_f32(1.0);
        }
        p
    };
    let mut p = with_gainmap(17);
    p.write_i32(0); // base image type
    p.write_i32(-1977);
    let mut r = Reader::new(p.data(), p.objects());
    assert_eq!(
        bitmap(&mut r, &NoFiles).unwrap(),
        Some(Image::Rgba {
            width: 1,
            height: 1,
            premultiplied: true,
            pixels: vec![1, 2, 3, 4],
        })
    );
    assert_eq!(r.read_i32().unwrap(), -1977);
    let p = with_gainmap(10);
    let mut r = Reader::new(p.data(), p.objects());
    assert!(bitmap(&mut r, &NoFiles).is_err());
}

#[test]
fn reads_past_custom_views() {
    let p = java_sbn(Binder::Local(0x10), true);
    let mut r = Reader::new(p.data(), p.objects());
    let sbn = StatusBarNotification::read(&mut r, &NoFiles).unwrap();
    let n = &sbn.notification;
    assert!(n.complete);
    assert_eq!(r.remaining(), 0);
    assert_eq!(n.extras.title.as_deref(), Some("Title"));
    assert_eq!(n.channel_id.as_deref(), Some("chat"));
    assert_eq!(n.actions.len(), 1);
    assert!(n.views.custom);
    assert_eq!(
        n.views.chronometer,
        Some(ViewChronometer {
            base: 123_456,
            count_down: true,
            started: true,
        })
    );
}

#[test]
fn reads_an_application_info() {
    let mut p = Parcel::new();
    java_application_info(&mut p);
    let mut r = Reader::new(p.data(), p.objects());
    assert_eq!(
        application_info(&mut r).unwrap(),
        Some(ApplicationInfo {
            source_dir: Some("/data/app/~~a/com.example-b/base.apk".into()),
            theme: 0x7f0f_0001,
        })
    );
    assert_eq!(r.remaining(), 0);
}

#[test]
fn keeps_what_precedes_an_unknown_view_action() {
    let mut p = Parcel::new();
    p.write_i32(1);
    p.write_binder(None);
    p.write_i64(1);
    p.write_i64(2);
    p.write_i32(0); // small icon
    p.write_i32(0);
    p.write_i32(0); // content intent
    p.write_i32(0);
    p.write_i32(1);
    cs(&mut p, "ticker");
    p.write_i32(0);
    p.write_i32(1); // a content view with an action of tag 99
    for v in [0, 0, 0, 0, 0, -1, 0, 0, 1, 99] {
        p.write_i32(v);
    }
    let mut r = Reader::new(p.data(), p.objects());
    let mut n = Notification::default();
    assert!(read_notification(&mut r, &NoFiles, &mut n).is_err());
    assert!(!n.complete);
    assert_eq!(n.ticker.as_deref(), Some("ticker"));
}

#[test]
fn writes_a_reply_intent_that_reads_back() {
    let mut p = Parcel::new();
    aim_service_aidl::WriteParcelable::write_to(
        &ReplyIntent {
            result_key: "k",
            text: "hello",
        },
        &mut p,
    );
    let mut r = Reader::new(p.data(), p.objects());
    crate::clip::intent(&mut r).unwrap();
    assert_eq!(r.remaining(), 0);
}
