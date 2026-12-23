//! What the bridge reads of a `StatusBarNotification` and writes back, in
//! the Java wire format of the pinned tag (`StatusBarNotification`,
//! `Notification.writeToParcelImpl`, `Icon`, `Bitmap_writeToParcel`,
//! `BaseBundle`, `Parcel.writeValue`, `Notification.Action`,
//! `RemoteInput`, `Intent`, `ClipData`, `RemoteViews`, `ApplicationInfo`).
//!
//! A notification is read in order. `RemoteViews` (custom content, ticker
//! or heads-up views) are read past, not kept: the Mac cannot show them.
//! What cannot be read ends the reading, and what came before is kept
//! ([`Notification::complete`] is false).

use aim_binder_host::parcel::{BAD_TYPE, BAD_VALUE, Binder, Parcel, Reader, Result};
use aim_host_display::notify::Image;

use crate::clip::{bundle as skip_bundle, char_sequence, uri, write_char_sequence};

mod bitmap;
mod extras;
mod outgoing;
mod views;

#[cfg(test)]
use bitmap::{PREMUL, RGBA_8888};
pub(crate) use bitmap::{bitmap, icon};
use extras::{action, extras};
pub(crate) use extras::{parcelable_image, skip_value, text_value, walk_bundle};
#[cfg(test)]
use outgoing::write_bundle;
pub use outgoing::{ComponentName, ReplyIntent, SendOptions, Visibility};
use views::remote_views;

/// `BaseBundle.BUNDLE_MAGIC` and `BUNDLE_MAGIC_NATIVE`.
const BUNDLE_MAGIC: i32 = 0x4C44_4E42;
const BUNDLE_MAGIC_NATIVE: i32 = 0x4C44_4E44;

/// `Parcel.VAL_*`.
const VAL_NULL: i32 = -1;
const VAL_STRING: i32 = 0;
const VAL_INTEGER: i32 = 1;
const VAL_BUNDLE: i32 = 3;
const VAL_PARCELABLE: i32 = 4;
const VAL_SHORT: i32 = 5;
const VAL_LONG: i32 = 6;
const VAL_FLOAT: i32 = 7;
const VAL_DOUBLE: i32 = 8;
const VAL_BOOLEAN: i32 = 9;
const VAL_CHARSEQUENCE: i32 = 10;
const VAL_BYTEARRAY: i32 = 13;
const VAL_STRINGARRAY: i32 = 14;
const VAL_IBINDER: i32 = 15;
const VAL_PARCELABLEARRAY: i32 = 16;
const VAL_INTARRAY: i32 = 18;
const VAL_LONGARRAY: i32 = 19;
const VAL_BYTE: i32 = 20;
const VAL_BOOLEANARRAY: i32 = 23;
const VAL_CHARSEQUENCEARRAY: i32 = 24;
const VAL_PERSISTABLEBUNDLE: i32 = 25;
const VAL_SIZE: i32 = 26;
const VAL_SIZEF: i32 = 27;
const VAL_DOUBLEARRAY: i32 = 28;
const VAL_CHAR: i32 = 29;
const VAL_SHORTARRAY: i32 = 30;
const VAL_CHARARRAY: i32 = 31;
const VAL_FLOATARRAY: i32 = 32;

/// `Parcel.isLengthPrefixed`: map, parcelable, list, sparse array,
/// parcelable and object arrays, serializable.
fn length_prefixed(kind: i32) -> bool {
    matches!(kind, 2 | 4 | 11 | 12 | 16 | 17 | 21)
}

/// `Notification.FLAG_*`.
/// `Notification.CallStyle.CALL_TYPE_ONGOING`.
pub const CALL_TYPE_ONGOING: i32 = 2;
pub const CALL_STYLE: &str = "android.app.Notification$CallStyle";
/// The styles `Notification.hasPromotableStyle` accepts besides none.
pub const PROMOTABLE_STYLES: [&str; 3] = [
    "android.app.Notification$BigTextStyle",
    CALL_STYLE,
    "android.app.Notification$ProgressStyle",
];
pub const FLAG_ONGOING_EVENT: i32 = 0x2;
pub const FLAG_ONLY_ALERT_ONCE: i32 = 0x8;
pub const FLAG_NO_CLEAR: i32 = 0x20;
pub const FLAG_FOREGROUND_SERVICE: i32 = 0x40;
pub const FLAG_GROUP_SUMMARY: i32 = 0x200;
/// Set by NMS (`api_rich_ongoing`), never by the app.
pub const FLAG_PROMOTED_ONGOING: i32 = 0x40000;

/// Reads a blob's file: the fd of a call or reply being read, and how
/// many bytes of it.
pub trait Files {
    fn read(&self, fd: u32, len: usize) -> Option<Vec<u8>>;
}

/// A notification's icon.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Icon {
    Image(Image),
    /// Drawable `id` of `package`'s resources.
    Resource {
        package: String,
        id: i32,
    },
    /// A `content:` or `file:` URI.
    Uri(String),
    /// A bitmap in a format the Mac does not take.
    Unreadable,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RemoteInput {
    pub result_key: String,
    pub label: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Action {
    pub title: Option<String>,
    /// Its `PendingIntent`'s `IIntentSender`.
    pub intent: Option<Binder>,
    pub inputs: Vec<RemoteInput>,
}

/// A message of a messaging-style notification.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Message {
    pub sender: Option<String>,
    pub text: Option<String>,
}

/// The extras a Mac notification shows.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Extras {
    pub title: Option<String>,
    pub text: Option<String>,
    pub sub_text: Option<String>,
    pub big_text: Option<String>,
    pub conversation_title: Option<String>,
    pub lines: Vec<String>,
    pub messages: Vec<Message>,
    pub picture: Option<Icon>,
    pub large_icon: Option<Icon>,
    /// `EXTRA_SHORT_CRITICAL_TEXT`.
    pub short_critical_text: Option<String>,
    /// `EXTRA_SHOW_CHRONOMETER`, `EXTRA_CHRONOMETER_COUNT_DOWN`: the
    /// template counts from or to `when`.
    pub show_chronometer: bool,
    pub chronometer_count_down: bool,
    /// `EXTRA_PROGRESS`, `EXTRA_PROGRESS_MAX`,
    /// `EXTRA_PROGRESS_INDETERMINATE`.
    pub progress: Option<i32>,
    pub progress_max: Option<i32>,
    pub progress_indeterminate: bool,
    /// `EXTRA_COLORIZED`.
    pub colorized: bool,
    /// `EXTRA_TEMPLATE`: the style's class name.
    pub template: Option<String>,
    /// `EXTRA_CALL_TYPE`.
    pub call_type: i32,
    /// `EXTRA_MEDIA_SESSION` is set.
    pub media_session: bool,
}

/// A `Chronometer` of a notification's custom views, from the actions
/// `RemoteViews.setChronometer` and `setChronometerCountDown` add.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ViewChronometer {
    /// Its base, `SystemClock.elapsedRealtime()` milliseconds.
    pub base: i64,
    pub count_down: bool,
    pub started: bool,
}

/// What a notification's custom views show that the Mac uses.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Views {
    /// There is a content, big or heads-up view.
    pub custom: bool,
    pub chronometer: Option<ViewChronometer>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Notification {
    /// The token its `PendingIntent`s are sent with (`mAllowlistToken`).
    pub allowlist_token: Option<Binder>,
    /// Where its parts are in the parcel.
    pub layout: Layout,
    /// `System.currentTimeMillis()` milliseconds, and when it was made.
    pub when: i64,
    pub creation_time: i64,
    pub small_icon: Option<Icon>,
    pub content_intent: Option<Binder>,
    pub full_screen_intent: Option<Binder>,
    pub ticker: Option<String>,
    pub large_icon: Option<Icon>,
    pub flags: i32,
    pub priority: i32,
    pub category: Option<String>,
    /// `defaults`, and whether it has a sound and a vibration pattern.
    pub defaults: i32,
    pub sound: bool,
    pub vibrate: bool,
    pub group: Option<String>,
    /// `Notification.GROUP_ALERT_*`.
    pub group_alert_behavior: i32,
    /// Its `BubbleMetadata`'s flags.
    pub bubble_flags: i32,
    pub extras: Extras,
    pub views: Views,
    pub actions: Vec<Action>,
    pub channel_id: Option<String>,
    pub shortcut_id: Option<String>,
    /// `Notification.FOREGROUND_SERVICE_*` (`mFgsDeferBehavior`).
    pub fgs_defer_behavior: i32,
    /// Read to its end.
    pub complete: bool,
}

/// Where a notification's parts are in the parcel it was read from, for
/// the system's changes to it (NotificationManagerService's
/// `fixNotification`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Layout {
    pub token: usize,
    pub content_intent: usize,
    pub flags: usize,
    pub full_screen_intent: usize,
    pub extras: usize,
    /// Its actions' count, and its null actions.
    pub actions: usize,
    pub null_actions: Vec<usize>,
}

impl Notification {
    /// `Notification.hasPromotableCharacteristics`.
    pub fn has_promotable_characteristics(&self) -> bool {
        let e = &self.extras;
        if self.flags & FLAG_ONGOING_EVENT == 0
            || self.flags & FLAG_GROUP_SUMMARY != 0
            || self.views.custom
            || e.title.as_deref().is_none_or(str::is_empty)
        {
            return false;
        }
        let style = e.template.as_deref();
        if style == Some(CALL_STYLE) && e.call_type == CALL_TYPE_ONGOING {
            return true;
        }
        e.colorized && style.is_none_or(|s| PROMOTABLE_STYLES.contains(&s))
    }

    /// Every binder it holds, which must outlive the parcel it came in.
    pub fn binders(&self) -> impl Iterator<Item = Binder> + '_ {
        [
            self.allowlist_token,
            self.content_intent,
            self.full_screen_intent,
        ]
        .into_iter()
        .chain(self.actions.iter().map(|a| a.intent))
        .flatten()
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StatusBarNotification {
    pub package: String,
    pub id: i32,
    pub tag: Option<String>,
    pub uid: i32,
    pub notification: Notification,
    /// Its `UserHandle`; after the notification, so known only when that
    /// was read completely.
    pub user: Option<i32>,
    pub override_group_key: Option<String>,
}

impl StatusBarNotification {
    /// `StatusBarNotification.key()`.
    pub fn key(&self) -> String {
        // UserHandle.getUserId: the uid's user when the handle is unknown.
        let user = self.user.unwrap_or(self.uid / 100_000);
        let mut key = format!(
            "{user}|{}|{}|{}|{}",
            self.package,
            self.id,
            self.tag.as_deref().unwrap_or("null"),
            self.uid
        );
        if let Some(g) = &self.override_group_key
            && self.notification.flags & FLAG_GROUP_SUMMARY != 0
        {
            key = format!("{key}|{g}");
        }
        key
    }

    /// `StatusBarNotification(Parcel)`: the notification as far as it can
    /// be read (the rest of the parcel is then unread).
    pub fn read(r: &mut Reader<'_>, files: &dyn Files) -> Result<Self> {
        let package = r.read_string16()?.unwrap_or_default();
        r.read_string16()?; // opPkg
        let id = r.read_i32()?;
        let tag = if r.read_i32()? != 0 {
            r.read_string16()?
        } else {
            None
        };
        let uid = r.read_i32()?;
        r.read_i32()?; // initialPid
        let mut sbn = StatusBarNotification {
            package,
            id,
            tag,
            uid,
            ..Default::default()
        };
        let mut n = Notification::default();
        let done = read_notification(r, files, &mut n);
        sbn.notification = n;
        if done.is_err() || !sbn.notification.complete {
            return Ok(sbn);
        }
        sbn.user = Some(r.read_i32()?);
        r.read_i64()?; // postTime
        if r.read_i32()? != 0 {
            sbn.override_group_key = r.read_string16()?;
        }
        if r.read_i32()? != 0 {
            r.read_i32()?; // InstanceId
        }
        Ok(sbn)
    }
}

/// A `readTypedObject` flag, then the object.
fn typed<T>(r: &mut Reader<'_>, f: impl FnOnce(&mut Reader<'_>) -> Result<T>) -> Result<Option<T>> {
    if r.read_i32()? != 0 {
        f(r).map(Some)
    } else {
        Ok(None)
    }
}

/// `PendingIntent.CREATOR`: its target.
fn pending_intent(r: &mut Reader<'_>) -> Result<Option<Binder>> {
    r.read_binder()
}

/// `Notification(Parcel)`, into `n`; stops (with `complete` false) at
/// what it does not read.
pub(crate) fn read_notification(
    r: &mut Reader<'_>,
    files: &dyn Files,
    n: &mut Notification,
) -> Result<()> {
    if r.read_i32()? != 1 {
        return Err(BAD_VALUE);
    }
    n.layout.token = r.position();
    n.allowlist_token = r.read_binder()?;
    n.when = r.read_i64()?;
    n.creation_time = r.read_i64()?;
    n.small_icon = typed(r, |r| icon(r, files))?;
    r.read_i32()?; // number
    n.layout.content_intent = r.position();
    n.content_intent = typed(r, pending_intent)?.flatten();
    typed(r, pending_intent)?; // delete intent
    n.ticker = typed(r, char_sequence)?.flatten();
    let mut ticker = Views::default();
    typed(r, |r| remote_views(r, files, 0, &mut ticker))?;
    n.views.custom |= typed(r, |r| remote_views(r, files, 0, &mut n.views))?.is_some();
    n.large_icon = typed(r, |r| icon(r, files))?;
    n.defaults = r.read_i32()?;
    n.layout.flags = r.position();
    n.flags = r.read_i32()?;
    n.sound = typed(r, uri)?.is_some();
    r.read_i32()?; // audioStreamType
    typed(r, audio_attributes)?;
    let vibrate = r.position();
    n.vibrate = r.read_i32()? > 0;
    r.set_position(vibrate);
    skip_array(r, 8)?;
    for _ in 0..4 {
        r.read_i32()?; // ledARGB, ledOnMS, ledOffMS, iconLevel
    }
    n.layout.full_screen_intent = r.position();
    n.full_screen_intent = typed(r, pending_intent)?.flatten();
    n.priority = r.read_i32()?;
    n.category = r.read_string8()?;
    n.group = r.read_string8()?;
    r.read_string8()?; // sortKey
    n.layout.extras = r.position();
    n.extras = extras(r, files)?;
    n.layout.actions = r.position();
    let count = r.read_i32()?;
    for _ in 0..count.max(0) {
        let at = r.position();
        match typed(r, |r| action(r, files))? {
            Some(a) => n.actions.push(a),
            None => n.layout.null_actions.push(at),
        }
    }
    for _ in 0..2 {
        // big and heads-up content views
        n.views.custom |= typed(r, |r| remote_views(r, files, 0, &mut n.views))?.is_some();
    }
    r.read_i32()?; // visibility
    if r.read_i32()? != 0 {
        let mut public = Notification::default();
        read_notification(r, files, &mut public)?;
        if !public.complete {
            return Ok(());
        }
    }
    r.read_i32()?; // color
    n.channel_id = typed(r, |r| r.read_string8())?.flatten();
    r.read_i64()?; // timeout
    n.shortcut_id = typed(r, |r| r.read_string8())?.flatten();
    typed(r, |r| r.read_string16())?; // locus id
    r.read_i32()?; // badge icon
    typed(r, char_sequence)?; // settings text
    n.group_alert_behavior = r.read_i32()?;
    n.bubble_flags = typed(r, |r| bubble_metadata(r, files))?.unwrap_or(0);
    r.read_bool()?; // allow system generated contextual actions
    n.fgs_defer_behavior = r.read_i32()?;
    // Notification.writeToParcel ends with the PendingIntents it wrote:
    // an ArraySet of values.
    for _ in 0..r.read_i32()?.max(0) {
        skip_value(r)?;
    }
    n.complete = true;
    Ok(())
}

/// `Notification.BubbleMetadata(Parcel)`: its flags.
fn bubble_metadata(r: &mut Reader<'_>, files: &dyn Files) -> Result<i32> {
    typed(r, pending_intent)?;
    typed(r, |r| icon(r, files))?;
    r.read_i32()?; // desired height
    let flags = r.read_i32()?;
    typed(r, pending_intent)?; // delete intent
    r.read_i32()?; // desired height resource
    typed(r, |r| r.read_string8())?; // shortcut id
    Ok(flags)
}

/// How deep `RemoteViews` nest (`RemoteViews.MAX_NESTED_VIEWS`).
const MAX_NESTED_VIEWS: u32 = 10;

/// What an `ApplicationInfo` says of where an app's resources are.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ApplicationInfo {
    pub source_dir: Option<String>,
    pub theme: i32,
}

impl aim_service_aidl::ReadParcelable for ApplicationInfo {
    fn read_from(r: &mut Reader<'_>) -> Result<Self> {
        application_info(r)?.ok_or(BAD_VALUE)
    }
}

/// `writeString8Array`: a count (-1 for null), then the strings.
fn string8_array(r: &mut Reader<'_>) -> Result<()> {
    for _ in 0..r.read_i32()?.max(0) {
        r.read_string8()?;
    }
    Ok(())
}

/// `ApplicationInfo.CREATOR` (`readSquashed`): none when it refers back
/// to a copy written earlier in the parcel.
fn application_info(r: &mut Reader<'_>) -> Result<Option<ApplicationInfo>> {
    if r.read_i32()? != 0 {
        return Ok(None);
    }
    // PackageItemInfo: name, package, label, non-localized label, icon,
    // logo, meta-data, banner, user icon, archived.
    r.read_string8()?;
    r.read_string8()?;
    r.read_i32()?;
    char_sequence(r)?;
    r.skip(8)?;
    skip_bundle_or_null(r)?;
    r.skip(12)?;
    // Task affinity, permission, process, class name.
    for _ in 0..4 {
        r.read_string8()?;
    }
    let theme = r.read_i32()?;
    // Flags, private flags and more, the screen width limits.
    r.skip(24)?;
    if r.read_i32()? != 0 {
        r.skip(16)?; // storage UUID
    }
    r.read_string8()?; // scan source dir
    r.read_string8()?; // scan public source dir
    let source_dir = r.read_string8()?;
    r.read_string8()?; // public source dir
    for _ in 0..3 {
        string8_array(r)?; // split names, source dirs, public source dirs
    }
    // Split dependencies: a SparseArray of int arrays.
    for _ in 0..r.read_i32()?.max(0) {
        r.read_i32()?;
        skip_value(r)?;
    }
    for _ in 0..3 {
        r.read_string8()?; // native library dirs
    }
    r.read_i32()?;
    r.read_string8()?; // CPU ABIs
    r.read_string8()?;
    string8_array(r)?; // resource dirs
    string8_array(r)?; // overlay paths
    r.read_string8()?; // SELinux info
    r.read_string8()?;
    string8_array(r)?; // shared library files
    for _ in 0..2 {
        // Shared libraries, optional shared libraries.
        for _ in 0..r.read_i32()?.max(0) {
            typed(r, shared_library_info)?;
        }
    }
    for _ in 0..3 {
        r.read_string8()?; // data dirs
    }
    r.skip(12)?; // uid, min and target SDK
    r.read_i64()?; // version code
    r.skip(12)?; // enabled, enabled setting, install location
    r.read_string8()?; // manage space activity
    r.read_string8()?; // backup agent
    // Description, UI options, backup content, extraction rules, cross
    // profile, network security config, category, sandbox version.
    r.skip(32)?;
    r.read_string8()?; // class loader
    string8_array(r)?; // split class loaders
    r.read_i32()?; // compile SDK
    r.read_string8()?; // its codename
    r.read_string8()?; // app component factory
    r.skip(16)?; // icon, round icon, hidden API policy, hidden until installed
    r.read_string8()?; // zygote preload
    // GWP-ASan, MTE, heap zero init, raw external storage access.
    r.skip(16)?;
    r.read_i64()?; // creation time
    for _ in 0..r.read_i32()?.max(0) {
        r.read_string16()?; // app class names by process
        r.read_string16()?;
    }
    r.skip(12)?; // locale config, cross-uid activity switch, page size compat
    for _ in 0..r.read_i32()?.max(0) {
        r.read_string16()?; // known activity embedding certificates
    }
    Ok(Some(ApplicationInfo { source_dir, theme }))
}

/// `SharedLibraryInfo(Parcel)`, read past.
fn shared_library_info(r: &mut Reader<'_>) -> Result<()> {
    r.read_string8()?; // path
    r.read_string8()?; // package
    if r.read_i32()? != 0 {
        string8_array(r)?; // code paths
    }
    r.read_string8()?; // name
    r.read_i64()?; // version
    r.read_i32()?; // type
    versioned_package(r)?; // declaring package
    // Dependent packages: a list of values.
    for _ in 0..r.read_i32()?.max(0) {
        skip_value(r)?;
    }
    for _ in 0..r.read_i32()?.max(0) {
        typed(r, shared_library_info)?; // dependencies
    }
    r.read_bool()?; // native
    for _ in 0..r.read_i32()?.max(0) {
        versioned_package(r)?; // optional dependent packages
    }
    aim_service_aidl::read_string_list(r)?; // certificate digests
    Ok(())
}

/// A `VersionedPackage` by `writeParcelable`: its class, then the package
/// and version.
fn versioned_package(r: &mut Reader<'_>) -> Result<()> {
    if r.read_string16()?.is_some() {
        r.read_string8()?;
        r.read_i64()?;
    }
    Ok(())
}

/// `AudioAttributes(Parcel)` with the flags Notification writes it with.
fn audio_attributes(r: &mut Reader<'_>) -> Result<()> {
    for _ in 0..4 {
        r.read_i32()?; // usage, content type, source, flags
    }
    // FLATTEN_TAGS: one string, else an array of them.
    if r.read_i32()? & 1 != 0 {
        r.read_string16()?;
    } else {
        aim_service_aidl::read_string_list(r)?;
    }
    // ATTR_PARCEL_IS_VALID_BUNDLE
    if r.read_i32()? == 1980 {
        skip_bundle_or_null(r)?;
    }
    Ok(())
}

/// `writeBundle`: -1 for null, else the bundle.
fn skip_bundle_or_null(r: &mut Reader<'_>) -> Result<()> {
    skip_bundle(r).map(drop)
}

/// An array of `n` elements of `size` bytes each (-1 for null).
fn skip_array(r: &mut Reader<'_>, size: usize) -> Result<()> {
    let n = r.read_i32()?;
    if n > 0 {
        r.skip(n as usize * size)?;
    }
    Ok(())
}

/// `NotificationStats(Parcel)`: nothing the bridge uses.
pub struct NotificationStats;

impl aim_service_aidl::ReadParcelable for NotificationStats {
    fn read_from(r: &mut Reader<'_>) -> Result<Self> {
        // seen, expanded, direct replied, smart replied
        // (lifetime_extension_refactor), snoozed, viewed settings,
        // interacted; dismissal surface and sentiment.
        for _ in 0..9 {
            r.read_i32()?;
        }
        Ok(NotificationStats)
    }
}

/// `NotificationRankingUpdate(Parcel)` with `ranking_update_ashmem`: the
/// ranking map's shared memory (closed after the call) and the smart
/// actions. The bridge takes importance from the channel instead.
pub struct RankingUpdate;

impl aim_service_aidl::ReadParcelable for RankingUpdate {
    fn read_from(r: &mut Reader<'_>) -> Result<Self> {
        if r.read_string16()?.is_some() {
            r.read_fd()?; // SharedMemory
        }
        skip_bundle_or_null(r)?;
        Ok(RankingUpdate)
    }
}

/// `NotificationChannel(Parcel)`, up to its importance.
pub struct Channel {
    pub importance: i32,
}

impl aim_service_aidl::ReadParcelable for Channel {
    fn read_from(r: &mut Reader<'_>) -> Result<Self> {
        // id, name, description: each a byte flag, then the string.
        for _ in 0..3 {
            if r.read_i32()? != 0 {
                r.read_string16()?;
            }
        }
        Ok(Channel {
            importance: r.read_i32()?,
        })
    }
}

#[cfg(test)]
pub(crate) mod tests;
