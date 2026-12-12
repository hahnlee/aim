# Window mode and input

[Boot status](../boot-status.md)

## Window mode (2026-09-29, #294)

Android FRONT reorders inactive task windows directly above the frontmost
AIM task window, using the server and shims' reported window numbers
AIM windows behind another Mac app stay behind it; the active
host still makes its task key, and minimized windows stay minimized.

`cargo aim boot --windows` ([windows.md](../windows.md)): the display is the
Mac's main screen in backing pixels; the window shell makes tasks freeform
on a fullscreen display area, and the task bridge reports them. The obsolete
SystemUI bar margin, caption sizing and no-shell task placement were removed
(#681; host geometry tests and build/linkage checks, 2026-10-28). The Java
display-mode and launch-params migrations remain for existing data directories.
Neither mode was booted again. The observations below predate that cleanup,
on an M2 Pro with other agents' boots loading the host (load average 37 to 125):

| Check | Result |
| --- | --- |
| Settings, Calculator (installed with `pm install`) and Chrome from `am start` | three native windows, each showing its task, no Android caption; a window the server shows itself is titled as the launcher names its task (Settings: "Settings", 2026-09-30), not with its package |
| A click in a window | one touch at the display pixel under it (point × 2); Settings opened the page clicked |
| Raising a window | `mCurrentFocus` becomes its task |
| Resize (Accessibility, 412×756 to 640×820 points) | the task's bounds 1280×1592 pixels; Chrome lays out for the width |
| Move | the task moves with the window |
| Cmd+[, mouse button 4, two-finger swipe right | Back (`KEY_BACK`; button 4 is now the mouse's `BTN_SIDE`); SubSettings back to Settings each time |
| Esc | `KEY_ESC` reaches the app; no Back (Android 16 closes system dialogs instead) |
| A task restored from recents at boot | no window |

The current image has no SystemUI; the window shell places task surfaces
and the bridge reports their bounds without a synthetic resize (#681).

**Per-task composition** (2026-10-01, #692, [layers.md](../layers.md)):
window mode now composes each Mac window from its own task's layers
(device composition in the composer HAL) instead of cropping one display
buffer. Fresh window-mode boots (ops checks layers-1, -2, -5): every app
layer `DEVICE` in `dumpsys SurfaceFlinger` (6 of 6, none `CLIENT`); Clock
overlapping Settings (about 80 %) and Chrome (its left part), in either
stacking order, each window showed only its own app; Chrome's first-run
page filled its window (no dark strip, #691), and a force-stopped Chrome
relaunched into a new window within 1 s; a Clock task moved by `am task
resize` took its window and content along with no panel left behind;
`input tap` in the Clock window switched its tab. No composition errors,
SurfaceFlinger aborts or ANRs in logcat. Device mode stays client
composition (`CLIENT`). On a first boot PackageManager installs GMS about
30-40 s after boot completes; a Chrome running then kills itself
(`DynamiteLoaderV2Impl: Module config changed, forcing restart`) and its
window closes with its task.

**App shims**: the keeper now reselects cached launcher entries when user-0
package restrictions change, honoring component overrides and manifest defaults
(#2527; fixture selection/bundle checks, 2026-10-31). It polls the main, backup
and reserve paths every two seconds; the app host can defer its write for ten
seconds. No guest boot or live launcher-query comparison was run for this change.

In the 2026-10-01 boots, `aim-apps shims --watch` wrote 19 shims into
`target/aim/boot/apps`, the packages `cmd package query-activities -a MAIN
-c LAUNCHER` lists (Gboard's launcher activity, disabled at run time, and
GMS's, disabled by a resource, left out). Opening Calculator.app,
Settings.app and Chrome.app started each app in its own process with its
name and icon in the Dock; a click in the Calculator shim's window, behind
Chrome's, focused its task and typed 7, and keys typed 5 5.

Window-mode boots of 2026-09-30 (#352, #354, #356, #357):

| Check | Result |
| --- | --- |
| Shims per launcher activity | 22 shims; the Google app has two, "Google" (primary, `dev.aim.app.com.google.android.googlequicksearchbox`) and "Voice Search" (its own bundle identifier); each connects as the host of its activity |
| Server window | `am start` of Settings with no shim running: a window of the server titled "Settings"; opening Settings.app moved the task into the shim's window |
| Server in the Dock | none: `lsappinfo` type `UIElement`; the Dock shows the shims' icons (Google, Voice Search, Clock with its hands at 10:10) |
| Uninstall | `pm uninstall` of Calculator (its shim open): the bundle removed within 4 s, its host exited, and Launch Services no longer lists it; at the end of the boot `aim-apps clean` left no bundle or registration of `target/aim/boot/apps` |
| system_server restart | none in five boots on one disposable data image (2026-09-30); before, every boot after the first restarted zygote (#490): system_server reached BiometricService before gatekeeperd, whose HAL's first start had aborted, and died ("Gatekeeper service not available"), and zygote killed itself with it. The task bridge still restarts with zygote (`init.svc.zygote=restarting`) |

VoiceSearchActivity opened no window of its own (no freeform task with
bounds was reported for it).

Window-mode boots of 2026-10-01 (#463):

The PiP window's zoom button now requests the window shell's exit WCT and
restores its entry bounds (#673; 2026-10-28). Host zoom-routing and JVM WCT
checks cover this path; no guest boot or live PiP check was run. The PiP
feature declaration remains gated as described in [task-organizer.md](../task-organizer.md).

| Check | Result |
| --- | --- |
| Splash (D4) | opening YouTube.app cold: its window with the YouTube icon on YouTube's splash color (white; Clock's black), YouTube's UI in it about a second later. The host shows the splash before it sets up its renderer, notification center and connection (#605): 0.22-0.26 s from `open` to the window on screen on an idle Mac, against 0.28-0.31 s before (a probe shim); the first recording's 1.1 s was at load 7. The color is the launcher activity's `windowSplashScreenBackground` or `windowBackground`, light and dark (#606) |
| HOME (D6) | `am start -c HOME` over Settings: the empty home in front, Settings' window gone from the screen (a window of the server: minimized; a shim's app: hidden) |
| The lightweight shell, the image in both modes since 2026-10-01 ([m1-shell.md](../m1-shell.md)); measured before as a check-only image against the one with SystemUI | boots to `sys.boot_completed` (fresh data 5.7 s, repeat 4.6-5.8 s, against 5.9 s and 4.7-4.9 s with SystemUI); HOME is the device's own empty `dev.aim.home/.Home`, with no Settings `FallbackHome` restarts (the platform's `SystemUserHomeActivity` is never resolved as home, #643); no SystemUI, launcher or wallpaper picker process; `googlequicksearchbox:search` runs, bound by the default assistant's `:interactor` (#604); the overlay's services absent; standard Mac title bars (caption 0, #545); its own static wallpaper (`java/image-wallpaper`) in ImageWallpaper's place: CtsWallpaperTestCases, whole module in two shards, 115 pass / 6 fail against the default image's 117 / 4, the same four plus the two `_onLockScreen` visibility tests, now explicitly not applicable because the shell has no Android lock-screen surface (#650; [system-services.md](../system-services.md#lock-screen-wallpaper-visibility-650)); `android.software.secure_lock_screen` stays declared for credentials, device policy and authentication-bound keys; no CTS rerun for this classification; CtsNotificationTestCases' NotificationManagerTest 111/0/4 and NotificationManagerZenTest 71/0/1 as with SystemUI, in 2.5x the time (#680), and its bubble tests fail or hang without bubbles (#679); screen pinning (`am task lock`) shows a pin in the menu bar of the task's shim, or of the display server for a task without one, and `am task lock stop` (the call its Unpin makes) removes it; AimHome and AimImageWallpaper run from the image's odex (`pm art dump`: verify, prebuilt) |

**Notifications** (2026-09-30, #4, [notifications.md](../notifications.md)):
guest-init's notification bridge registers with NotificationManagerService
once it is published; the first boot's notifications ("Android is
starting", Play Store's) appeared in Notification Center from the "Android
System" and Play Store shims, which the display server opened in the
background, and `cmd notification post` from the shell uid from "Android
System". CtsNotificationTestCases' NotificationManagerTest passes as
without the bridge (114 of 114). Custom views are read past (Clock's
timer keeps its actions), resource and `file:` icons are drawn on the Mac,
and full-screen intents launch while the Mac is locked (not exercised on a
locked Mac).

**Media** (2026-10-01, #463, [media.md](../media.md)): guest-init's media
bridge follows the media session Android's media keys go to and publishes
it as the Mac's Now Playing from the app's shim (VLC: `now playing
org.videolan.vlc (Playing)`, then `nothing` after a force-stop). Screen
capture requests start the device's consent activity
(`/system/app/AimMediaProjection`, named by the framework overlay in place
of SystemUI's), which asks with a sheet on the app's window and creates
the projection through MediaProjectionManagerService. The Mac's Now
Playing UI and an answer to the sheet were not exercised (no clicks);
CtsMediaProjection* methods that wait for or inspect SystemUI's consent
are explicitly not applicable to the Mac sheet (#632,
[system-services.md](../system-services.md#media-projection-consent-632)); non-UI
checks and the platform's `PROJECT_MEDIA` pre-grant path remain applicable.
This classification adds no executed CTS results.

URI artwork now loads through the system-uid Java process's original
ImageDecoder, with Android 16's URI order and bitmap fallback (#588;
host metadata tests and Java compilation, 2026-10-28; no guest boot rerun).
The system user's next alarm now supplies its show-intent creator's menu
bar item through a system-uid Java receiver (#591). Host transition and
callback-identity tests and Java linkage pass; no guest or live menu bar
check was run (2026-10-28).
The capture sheet takes its localized strings from the original SystemUI
resource APK through the consent activity's Android locale. The unmodified
container now lives at `/system/usr/share/aim/shell-res.apk`, outside package
scan roots: `/system/framework` reinstalls it as privileged SystemUI without
its `/system_ext` permission allowlist. Two reported template gate runs reached
settings but neither permissions nor boot completion after 300 s; pinned AOSP
sources explain the fatal system-ready allowlist check (#590). Host overlay
checks and Java linkage cover the relocation (2026-10-29); no live sheet or
guest boot rerun verifies recovery.

## Pointer, scrolling and shortcuts (2026-09-29, #214, #288)

Input device lifetimes now emit kernel add/remove uevents for `inputN` and `eventN`, and `inputN/uevent` reports the live identity and capability bitmaps.
Evdev capability and axis queries reuse one control connection per open file while reading current device state.

A window-mode boot of the derived image with the mouse device
([input.md](../input.md)); the input went through the server's path for a
window host's records (`hosts::apply`, the calls `aim-display`'s AppKit
handlers make), not through posted AppKit events.

| Check | Result |
| --- | --- |
| `dumpsys input` | `aim-mouse`: classes `TOUCH`, Touch Input Mapper in `POINTER` mode, sources `MOUSE`, X 0–3839 and Y 0–2351, `VSCROLL` and `HSCROLL`; `disable_touch_input_mapper_pointer_usage` unset (the pointer-usage path) |
| Hover over Settings | the row under the pointer highlights |
| 15 trackpad deltas of 40 pixels up | Settings scrolls; `getevent -lt`: `REL_WHEEL_HI_RES` −37/−38 each, a whole `REL_WHEEL` −1 every third |
| A diagonal gesture up and left (20 and 40 pixels per event) | both axes: `REL_WHEEL_HI_RES` −18/−19 and `REL_HWHEEL_HI_RES` +37/+38 per event, its first 8 points' horizontal part sent once decided |
| Right click in the Settings search field | the text field's context menu (undo, select all, autofill) |
| Typing, Cmd+A, Cmd+C, Right, Cmd+V | `KEY_LEFTCTRL` around `KEY_A`, `KEY_C`, `KEY_V`; the field reads "ifiifi" |
| Pinch out with rotation (12 steps of +5 % and 3°) | Pointer location shows two pointers spreading along arcs |
| A two-finger swipe right, then momentum | `KEY_BACK` down/up only, no `REL_HWHEEL`; SearchActivity back to Settings |
| The pointer sprite | `CURSOR` in SurfaceFlinger's HWC layers; absent from the presented frame (the display server's capture), present in `screencap` |

**The Mac cursor, smart zoom and text shortcuts** (2026-09-30, #387,
#391, #394): a window-mode boot, a window host of the server's protocol
sending the records `aim-display`'s handlers send and reading the cursor
records every host gets; Settings' search field (SettingsIntelligence,
Gboard as the input method).

| Check | Result |
| --- | --- |
| The mouse over the window, then over the field, resting at each | the host gets the arrow (48x48, hot spot (9, 7): its tip) and over the field the I-beam (48x48, hot spot (24, 22): its middle), each time the pointer crosses; typing hides the pointer, and the host gets the default cursor |
| Typing "hello world", then a double tap (smart zoom's four touches) on "hello" and z | "z world": the double tap selected the word |
| Cmd+Right, Option+Delete | "z ": the word before deleted |
| abc, Option+Left, x | "z xabc" (keys a third of a second apart; with no gap Gboard applied its composed letters after the move) |
| Cmd+Delete | "abc": deleted to the line's start |
| Cmd+Left, Cmd+Shift+Right, q | "q": the selection replaced |

A device-mode boot then, keys written into the keyboard as the display
server sends them:

| Check | Result |
| --- | --- |
| The Mac on 2-Set Korean (`2SetHangul`) | `vendor.aim.mac.keyboard_layout` `keyboard_layout_english_us`; `aim-keyboard` set it (logcat) |
| G K S R M F in the Settings search field, Gboard on Korean | `KEY_G` … `KEY_F` in `getevent -lt`; the field reads 한글 |
| Ctrl+Space, then the layout set to `keyboard_layout_english_us_dvorak` (as the Mac's Dvorak would) | Gboard on English; Q W E R T Y and H J K L type `',.pyf` and `dhtn` |
