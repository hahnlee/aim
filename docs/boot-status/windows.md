# Window management and task lifecycle

[Boot status](../boot-status.md)

The app host's power owner serves DEVICE_POWER-guarded Binder wake/sleep requests,
with timestamp ordering, shared interactive/display queries, display-state callbacks
and registered SCREEN_ON/OFF broadcasts (#2607). Display/screen blockers follow
that state. Asleep, SurfaceFlinger powers the display off (`setPowerMode`, as
DisplayPowerController sets it) and the display-off sleep token pauses then
stops every task's activities, in window mode every task window's, without
Mac window changes; waking releases it before powering the display on, and
the visible tasks' activities resume; while not interactive, a click in a
window (the touchscreen's `touch.wake`) or a wake key wakes it through the
window policy (`app_host/input_policy.rs`), other input being consumed
(#2954; host tests only). Host regression checks cover denial, no-op and stale wake ordering;
the Mac's display sleep and session lock reach it as the agent's sleep and wake
keys (#670); no app-host check was run.
The Mac's screens put Android to sleep and wake it from the device's side: when
its main display sleeps or its session locks, aim-display presses the
keyboard's System Sleep (`KEY_SLEEP`), and System Wake Up (`KEY_WAKEUP`) when
the screens show windows again (#670). The original PhoneWindowManager calls
`goToSleep(SLEEP_BUTTON)` and `wakeUp(WAKE_KEY)`; a window-mode boot with the
original PowerManagerService went Awake to Asleep (display suspend blocker
released, SCREEN_OFF) and back (SCREEN_ON) on those keycodes, injected with
`input keyevent` because a background `aimctl start` has no input devices
(2026-11-11). A reader that opens the keyboard while the screens show nothing
gets System Sleep pressed; a press PhoneWindowManager drops before it has
booted is not repeated (host tests only). The lid switch would carry the level,
but a closed lid sleeps only with `Settings.Global.LID_BEHAVIOR` set, whose
default is none at android-16.0.0_r1.
The Mac's screen lock is the keyguard for `ACTION_USER_PRESENT`: the app host
reads the session's lock at start and hears each lock/unlock, and sends
USER_PRESENT (the keyguard's flags, user 0, no permission, most-recent delivery
group) once after BOOT_COMPLETED when the session starts unlocked, on each
unlock, and on each wake while it is unlocked (#2883). Host tests only; no guest boot (2026-11-10).
Stay-on applies the pinned caller check, writes the native global setting as
the system and notifies observers (#2628). The Mac owns the screen-off timeout;
the native power owner has no Android screen-timeout to suppress. Stay-on
schedules no guest sleep and creates no host assertion; its setting feeds into
the Mac-owned timeout model once #670 implements it. Host tests cover permissions,
values, observers and absence of assertions/scheduled sleep; original `svc`
execution and guest boots remain unverified (2026-11-02).

The app host starts the home at `systemReady` (`startHomeOnAllDisplays`,
#2705, #2629): it resolves `ACTION_MAIN`/`CATEGORY_HOME` through the package
manager and starts that activity in the root home task (activity type HOME).
Once the root home task has gone and no task is left to focus, the home is
started again (`resumeHomeActivity`).
Its undefined windowing mode resolves fullscreen even on window mode's freeform
display area (`TaskFragment.resolveOverrideConfiguration`), so its bounds fill
the display area and it cannot be resized (#2914).
In window mode the root home task stays behind the Mac desktop. It is invisible,
never sent to the display server, and its activity is launched straight
to stopped. A start that brings it to the front (a HOME intent, even one that
makes the root home task anew) brings the desktop there: the focused app's
tasks go behind it and stop, the server hides that app (`HIDE`), and the home
is resumed and focused until another task comes to the front (#2715, #2752;
host tests only, no guest boot). When an app process
dies, its stopped activities that saved instance state (or need none) stay in
their tasks, the root home task's home included, and are relaunched from that
state when next resumed or shown, unless hidden after more than two launches
in the last minute without a stop that saved state (the original
`launchCount` crash-loop guard, #2756); one whose process died during a
relaunch for a resize is kept even without state unless launched more than
twice. A relaunch waits for its process neither
resumed nor pausing, so it holds no other task, and once the process attaches
it is launched only if it should be visible: resumed as a visible top,
paused when shown otherwise; a hidden one, such as the home behind the
desktop, stays unlaunched until shown (#2736, #2716, #2757; host tests only). On fresh data GoogleSdkSetup's DefaultActivity resolves first,
provisions the device and finishes, then `dev.aim.home/.Home` runs stopped in
the next root home task. `getTasks`, organizer registration and the window dump
include the task at the bottom, also after its process died. A start of a home
intent the caller may make home goes to the root home task; `FindTaskResult` never
puts another start there. The ActivityTaskManager root-task queries
(`getAllRootTaskInfos`, `getRootTaskInfo`, their `OnDisplay` forms and
`getFocusedRootTaskInfo`) report it with the app tasks and the organizer root
tasks, whose `TaskInfo` takes its tasks' activities (#2714, #2748). On a
window-mode boot with fresh data, MultiWindowTests#testNonResizeableActivity
gets past `getHomeTask()` to
createRootTask (#2616), and testMinimumDeviceSize passes with no "Empty task"
post-assertion. No Mac window opened for either home task. Cold boot to
`sys.boot_completed` from `aimctl start` took 18.1, 20.5 and 18.5 s with this
change against 19.0, 24.1 and 18.0 s on its base, within the noise of a loaded
machine (2026-11-04).

The native `window` service serves text and Android 16 proto dumps from its
task/activity/window owners (#2605), with hash-pinned schemas and no invented
IME/policy fields. Three dump tests, the configuration round-trip and host/image
builds pass; all eight saved live protos decode with the pinned schema. The eight
diagnostic WM classes pass organizer setup (#2616): 5 pass / 63 fail / 32 skip;
remaining failures span task, shell, configuration and display owners. Installer #2606 and
#1173 remain.

Native WOC `applyTransaction` decodes the pinned WCT map, Change and reorder
layout and admits all supported operations before mutation (#2616). Bounds use
#1678's per-task owner: freeform minima and restore bounds, fullscreen geometry
inherited from the display. A root task's `setWindowingMode` and a launch's
windowing mode (`ActivityOptions.setLaunchWindowingMode`, a new or reused root
task, also one already focused, #2684, #2889) resolve as `TaskDisplayArea.validateWindowingMode` does against
the device's and the (top-most leaf) task's or activity's multi-window,
freeform and picture-in-picture support (a leaf task in an organizer root
takes its mode unvalidated): a mode it cannot take is undefined and inherits the parent's (the
display area's freeform in window mode, else fullscreen; a reused task keeps
its own), and a fullscreen display area's launch takes its source task's mode.
A valid multi-window launch or `setWindowingMode` makes a multi-window root
task of the display area (#2791; host tests only): it requests its launch
bounds, else keeps its requested ones, else fills the display area, and its
configuration and root task info are of that mode. A reused task's launch
mode (the options', else a fullscreen display area's fullscreen or freeform
source task's, else its own) changes a root task's mode as
`shouldUpdateExistingTaskWindowingMode` allows (never a pinned one's to the
display area's), and the launch bounds of that mode lay the task out
(`LaunchParamsController.layoutTask`): the options', else the activity's
`<layout>`, else default freeform bounds, a freeform source's cascaded,
turned to the activity's orientation and kept off the other freeform
tasks, a fullscreen task's as its restore bounds (also on a start that
changes nothing); a new task takes the component's persisted params first. In window
mode a start into a task with bounds of its own leaves them, applying no
layout, persisted params or conflict shift (docs/windows.md, "Launch
params"; #2913; host tests only; an unresizeable app stays freeform,
#2785). A start
that avoids the front (`ActivityOptions.setAvoidMoveToFront`, or a blocked
background start, which goes only into a task holding its caller's activity
and is otherwise aborted, its asked-for or forwarded result cancelled)
leaves its task where it is and a new task at the back (#2795; host tests
only). A PendingIntent's start is checked as its creator's and its sender's
(`BalVerdict`, with the creator's activity options under the sender's); one
only its creator allows goes into an existing task without bringing it to
the front (`balDontBringExistingBackgroundTaskStackToFg`, #2907; host tests
only). A pinned
launch on a device with freeform or picture-in-picture takes its launch bounds,
kept below the minimal size as a pinned task's are, and only a freeform or
multi-window task's Mac window resizes it (`canResizeTask`; #2833, #2851; host
tests only). The task's
configuration, Mac window bounds, visibility and lifecycle follow: a fullscreen
task (also a fullscreen launch) puts its Mac window into macOS native full
screen through the bridge's `TASK` windowing mode, and the user's native full
screen asks for fullscreen or freeform (`SET_WINDOWING_MODE`, #2688; host tests
only, no live window checked). A
task keeps its requested bounds in any mode, so a task returning to freeform
takes them, else its last non-fullscreen bounds, else fills the display. Empty
bounds (`setBounds(null)`) inherit the display and are not recorded. Reorder-to-bottom preserves visible
freeform tasks and uses a distinct bridge record instead of minimizing the Mac
window. Host regressions cover dispatch, permission denial, malformed/unsupported
requests, mode transitions, configuration and bridge records; pinned mode,
launch roots, empty transactions and sync remain explicit failures. No guest boot, CTS or live Mac window behavior was checked
(2026-11-04).

TOC `createRootTask`, `deleteRootTask`, `getRootTasks` and `getChildTasks`
serve organizer root tasks (#2616): a multi-window root on the default display
is made at the bottom (under the root home task too, which is made on top
except in window mode, as `findPositionForRootTask` places root tasks of
equal priority; #2735) with a real container layer under the display's and no
Mac window of its own, appears to the organizer by callback (not in a
registration's list) with its launch cookie, and goes with its organizer
(`TaskOrganizerState.dispose`), its tasks' activities finishing. WCT `reparent`
and `reparentTasks` (mode/type filters, top-only) move app tasks into and out
of a root: the task's layer becomes the root's child, its `parentTaskId`,
windowing mode (undefined inherits the root's multi-window) and bounds resolve
in the root, grown to its minimal size (`adjustForMinimalTaskDimensions`, as
in freeform, where `computeFreeformBounds` then keeps Android-given ones on
the display, a user-moved Mac window keeping its place; #2808, #2823), and it
keeps its own Mac window at those bounds. A root's
`setBounds` re-resolves its tasks and `reorder` brings them with it. WCT
`setAdjacentRoots`, `clearAdjacentRoots` and `setLaunchAdjacentFlagRoot` /
`clearLaunchAdjacentFlagRoot` keep the roots' adjacent sets and the display
area's flag root (`AdjacentSet`, `setLaunchAdjacentFlagRootTask`), admitted in
order (an op on a deleted root is skipped, as the original does) and dropped
with their roots. In window mode the tasks of adjacent roots are two Mac
windows tiled side by side at their roots' bounds (however large a task's
minimal size makes it): the user's resize of one
moves the shared edge of the roots, as the split divider does, a drag moves
both, and the other window follows; clearing adjacency makes them independent.
`setReparentLeafTaskIfRelaunch` marks a root whose leaf task, started again,
goes onto the display area in the display area's mode, unless the start comes
from an adjacent root, whose root it then joins (`getOrCreateRootTask`,
#2912). `setLaunchRoot` and `ActivityOptions.setLaunchRootTask` name the roots
new tasks (and reused ones of a launch root's mode, or brought to the front
with the options' root, or the root a trampoline source's own start named
until its windows drew) go into, each keeping its own Mac window
(`getLaunchRootTask`, #2935); a start with a target root leaves a reused
task's mode alone, and a new task in a multi-window root takes the options'
launch bounds. A launch with `FLAG_ACTIVITY_LAUNCH_ADJACENT`
into the flag root, other root windowing modes and nested roots (a launch root
task not created by an organizer) remain explicit failures. Host regressions cover the wire, modes,
listing, reparenting, adjacency, tiling, deletion and organizer removal; no
guest boot or live Mac window was checked (2026-11-04).

The app host's `wm` user-rotation, fixed-to-user-rotation and ignore-orientation
commands now use persisted native display policy with Android 16 output (#2630).
Effective display rotation remains 0; freeform configuration stays bound to task
bounds ([window mode](../windows.md#display-rotation-policy-2630)). Host shell,
permission, persistence/reload and fixed-rotation checks cover this path; no
guest boot or live CtsWindowManager rerun was performed (2026-11-01).

An app process's configuration now follows the activity it launched last
(`WindowProcessController`'s registration, #2629), so in a freeform task window
its Application resources report the task window's size, not the display's.
Host tests cover launch, takeover, destruction, a task resize, a global change
and the system-uid exception. On a
window-mode boot with fresh data, AppConfigurationTests'
testAppConfigurationMatchesActivityInFreeform passes, and
testAppConfigurationMatchesTopActivityInMultiWindow passes its fullscreen size
check, then stopped at createRootTask (#2616) (2026-11-04). Root creation is now
served, and so is the adjacency `TestTaskOrganizer.createRootTasksIfNeeded`
applies next. Not rerun since.

Regular-file writes and admitted fallocate allocation/in-file hole punching clear
set-ID modes without CAP_FSETID (#779, #2515); a shared generation invalidates
cached modes. Host syscall/metadata checks pass; no guest boot was run (2026-10-31).

Native verified-code preparation now reads associated dex metadata and applies
captured low-SDK, instant/declaration and test-only gates before signing, then
instant v2 admission (#1415). Snapshot, permission and ABI/reservation phases
remain open. Host validation is recorded in the task report; no guest boot (2026-10-31).

The app host collects same-task activity opens and closes/back, retains the
outgoing window, and accepts collecting `overridePendingTransition`, persistent
per-activity open/close overrides and ActivityOptions custom animation resource
IDs (#1725). Replacement ends the previous playback; window removal and process
death cancel it without stale frames or completion affecting the next transition.
Java samples the original animations and delivers options callbacks; native
playback submits matrix/alpha/clip transactions on display vsync. Sample matrices
now follow SurfaceControl's `[0,3,1,4]` slot order (#2588), with translation kept
as position in Android pixels. JVM serialization and host Binder-to-parcel checks
pass. Fresh-data window-mode Settings → Network & Internet and Cmd+[ transitions
now render moving app content in 80 scoped task-window samples, with no black
sample and zero SurfaceFlinger `invalidTransform` warnings (107 before the fix).
Cold readiness timeout and nonzero animation background colors remain under
#1725; this is sampled transition acceptance, not a frame-rate claim (2026-11-01).

Pending window-mode launches retire their shim splash on an accepted
`finishDrawing` from a real surfaced app window, following
`ActivityRecord.onFirstWindowDrawn` / `removeStartingWindow` (#2589).
Activity idle retains launch-bounds persistence and no longer completes the launch.
Host regressions cover idle without drawing, absent surfaces, starting windows,
failed draw submissions, null transactions and duplicate completions. Clock,
Settings and Files show their app UI on their first launch in each of two
independent fresh-data window-mode boots (2026-11-01).

The app host runs native package prepare-ready before default grants and opening
application startup (#2362), matching SystemServer's PMS-before-AMS ordering.
Previously it omitted that phase: slice pin access checks could read
`DEVICE_PROVISIONED` through default-home resolution while SettingsProvider's
phase was still closed. Readiness retains package/grant failures and releases
queued starts with that error. Host Binder tests cover the real settings-phase
exception, queued startup, normal slice denial after readiness and phase failure,
alongside zero/one/two HOME candidates, stale-home cleanup, system-home fallback
and preserved role/selection exceptions. Prepare-ready policy publications now
retain validated package projections; app-data reconciliation skips identical
inode receipts, and an empty compressed-release batch avoids the guest agent
(#2530). Host validation is recorded in the task report; no guest boot or
boot-time improvement was measured (2026-10-31).

The native task owner persists per-user launch parameters in Android's ABX
format: in window mode, the mode and last non-fullscreen bounds of visible
fullscreen and freeform tasks. A launch without launch bounds on the recorded
display takes the saved mode and bounds before freeform placement. It loads
them when the user unlocks, and removes package records
through the PackageList callback.
Moving a task to the back, including Back at its launcher root, now retains
its activities, pauses and stops them, and focuses the next task (#1486).
The existing display record minimizes its window; an explicit launch restores
the window and resumes the retained activity. Fullscreen and freeform lifecycle
tests cover this change; no guest boot or live window check was run.

The app host forwards cold netstats usage sessions (queries and `close`) and operation counts to retained Android 16 Java owners with the app's Binder identity, returning empty histories while no interface-associated snapshots are recorded. Native `forceUpdate` checks NETWORK_STACK or MAINLINE_NETWORK_STACK as the original does, polls the live UID map through its owner's key snapshot and lookup APIs, and refreshes resident query-cache entries. Missing maps or invalid key/value sizes are logged without replacing cached values or failing the Binder call, matching the pinned service's poll-error handling. Host regressions use real BPF map creation, updates and deletion, including empty maps; no guest boot was rerun (2026-10-28, #1671, #1765).

The app host’s cold MediaRouter2 system route and paired session queries use retained Android 16 Java policy and the original system provider through a system-UID bridge, including proxy permission checks; mirroring and other unserved manager operations remain explicit #1663 (host tests, image linkage, fresh-data app-host boot).

In window mode (2026-10-19), Files draws its Downloads root and Photos its
home with its terms-of-service dialog: their launcher activities start the
real one in a new task, which now answers the launch, so the window's
splash goes when it draws; Files' roots load once ExternalStorageProvider
gets `getVolumes`. Settings, Clock and Safety draw. Maps and Camera got
past the services their main threads waited for (`performance_hint`,
`sensorservice`; cameraserver now starts with the camera provider), and
past `TrafficStats` (`netstats getUidStats` reads netd's per-uid map, which
the Linux layer's socket accounting fills): Maps gets past its terms
(WebView) and its sign-in page to its Explore screen, whose map draws its
tiles: Play Store is visible to it as `config_forceQueryablePackages`
makes it, so it uses Play services (2026-10-20); the AOSP Camera app fails on a Mac without a camera, which
no longer declares one (#646). Gmail's first open now retains its pending
WelcomeTourActivity and task when its flag-zero TasksSyncAdapterService
enabled-state change kills the process, then resumes Welcome in a replacement
process, matching Android 16's initial-state recovery. Two fresh-data app-host
window boots opened Gmail over 60 seconds after boot completion, displayed its
welcome page, and kept the replacement PID and resumed activity through Maps
and Contacts opens; both comparison apps retained their PIDs. The 19 lifecycle
and eight package-writer host tests pass (2026-10-31). This verifies recovery
before the first client resume, not general saved-state restoration. Calendar
draws its month view (Play services' account
sign-in starts from its add-account session and shows its Google
sign-in page); Chrome draws its first-run screen with its renderer in an
isolated process, and past it starts its tabbed activity, which publishes
its dynamic shortcut, draws its new tab page with its Discover feed,
and opens and draws web pages (its renderers in isolated processes); its
GPU process no longer dies every few minutes on `getProcessMemoryInfo`,
which the app host now measures from the guest's `smaps` (2026-10-20);
YouTube Music gets its system routes and registers its router, and its
discovery binds Play services' route provider, which the app host now
serves but has not yet been run with YouTube Music (#1663); Messages
draws its
welcome page in WebView, its renderer started by the WebView zygote;
Contacts draws its empty contact list (appwidget, content trigger jobs);
Drive and Play Store reach their sign-in pages, and Play Store's
downloads start in DownloadProvider (its jobs get their network,
`allocateBytes`; 2026-10-20). The Google app gets past its splash to its
search page. An app's runtime permission request shows PermissionController's
dialog (YouTube's notification permission; `ecm_enhanced_confirmation`,
`getPermissionPolicy`), and the permission service grants, revokes and
persists runtime permissions, also for `pm grant`, `pm revoke` and
`pm reset-permissions`; YouTube itself still dies on
`finishActivityAffinity` (#1861). Clock asks the app host nothing it does
not answer but battery stats (#1513); usage stats now persist, with
their configuration changes answered and reported. Settings' home shows the storage used and free
(`storagestats`), and its storage page draws (cache quotas from
ExtServices over the persisted usage stats); `system_update`, which its
System page asks, is served (2026-10-20). Play services' persistent process gets its
installed modules, Wi-Fi scan results (none, the Mac's radio being off),
statsd, DeviceConfig writes, usb, Safety Center and app op mode watches.
Safety Center now starts the original Permission APEX service in `aim-system`
after phase 520 and before AppSearch, with subsequent boot/user-0 callbacks.
The native publisher, config/source-data owners and history writer are removed
(#2467, #1785). Host JVM lifecycle, Wi-Fi resource-filtering and pinned-image
DEX/linkage checks cover the migration, including original disabled exits and
API/state routes. A fresh app-host boot of the print-based local rebase publishes
the original service in aim-system, reports supported/available/enabled config,
returns aggregate data and renders the original Safety Center page. The initial
PermissionController process later crashed in HibernatedPackagesLiveData because
`getSystemService("app_hibernation")` returned null (#2512; pinned APK DEX line 48).
The app host now publishes that service natively with MANAGE_APP_HIBERNATION and
full cross-user checks. It keeps the original in-memory states, the global ones
loaded at PHASE_BOOT_COMPLETED and user 0's at unlocking from the original
protobufs (AtomicFile backups recovered, stale unstopped rows corrected), written
back on each change, kept by non-replacing package additions and removals and left
on use (user interaction, resumed activity, used component) and on unstop. Global
hibernation deletes OAT artifacts through the original ART owner when
`config_hibernationDeletesOatArtifactsEnabled` (an unavailable owner, as ART's
mapped failures, saves no bytes and leaves the transition successful); leaving a user's hibernation sends
the package LOCKED_BOOT_COMPLETED and BOOT_COMPLETED. The package boot's dexopt
suppression and original ART's AppHibernationManager queries from aim-system
(`Utils.canDexoptPackage`) answer from this one global state and the deletion
resource, read once as the original constructor does; host tests cover their
agreement across disabled, user-only, reload, use/unstop and deletion-off cases
(#2063 slice 6). ART's batch selection itself is not yet reached, since boot and
background dexopt remain inactive (#2063). Entering a user's hibernation (force stop,
cache deletion, storage stats), the statsd atoms and the shell command remain
explicitly unsupported (#2064, #2063). Host regressions cover these paths; no
guest boot or Safety Center rerun verifies recovery. The retained
capture follows the earlier relaunch. This is scoped
page/aggregate validation, not sustained app acceptance or listener, persistence,
stats, refresh/action or notification conformance. Install permission PREPARE now
uses the boot policy's signature lineage, known-signer, allowlist and static
protection decisions for non-system user-0 installs (#2161). Ungranted signature
and internal permissions no longer abort installation; unavailable KnownPackages
selections name the individual flag. Host branch tests include a signed APK whose
own signature permission is granted and platform permission denied. Install candidates
also apply `-g`, explicit permission states and restricted allowlists through boot
runtime/split policy and the coalesced writer's synchronous lock, restoring access
on commit failure (#2560; 94 host checks). Pre-M install candidates now use that
same legacy runtime policy (#2606): install grants and review flags, runtime-only
exclusion, installer grant review clearing and target-SDK upgrade transitions.
The install owner's image-selected 23/24 minimum, testOnly exemption and low-target
bypass remain enforced. Host install/publication/reload and AppOps regressions cover
this change; no guest boot or CTS preparer run was performed (2026-11-01).
A fresh en-US Accessibility CTS install
succeeds with storage grants; #2564 removes the accessibility wait from native
`attachApplication`, with official instrumentation results recorded above.
Official
Safety Center CTS installation and instrumentation now run; current results are
recorded above with the RoleService and native instrumentation owners. Fresh empty-data
boots of main, print and 8bd9d5e64 all spend tens of seconds in synchronous default
permission mutations; print starts after that attach returns (2026-10-31).
AppSearch is the original module, run by the app host's system process
(`aim-system`, of the system uid), so Play services finds its
`AppSearchManager`; so is the Connectivity module's NearbyService, which
the system process starts from its standalone jar and publishes as
`nearby` (2026-10-22), and the AdServices module's AdServicesManagerService,
published as `adservices_manager`, so AdServices' AdServicesCommonService
finds it at its start (2026-10-22, #1965; `sdk_sandbox` is #1982).

PMS's synchronous default grants precede AMS application startup (#2361).
The original policy runs in `aim-system` over the native access owner, whose
committed grants and default-grant fingerprint precede readiness. Its retained
`PackageManagerInternal` is now the same facade that `PackageLocalOwners`
publishes, in either initialization order (#2410). The original constructs the
policy among the bootstrap services, before PMS.systemReady; aim-system starts
with the app host, so default grants wait (60 s) for its bridge's attachment
instead of failing when package boot finishes first (#2717). With aim-system
delayed 15 s, 3/3 fresh-data boots failed systemReady before and 3/3 booted after;
undelayed, 0/20 failed before and 0/20 after (2026-11-04). Early service binds retain
pending records and return without waiting on grants under the service lock;
the boot worker resumes them only after successful readiness. Grant failures
remain boot failures and do not cross back through unrelated service bindings.
The forced late-grant baseline restarted uid-1000 RuntimeInit seven times in
40 s without boot completion. With the fix and the same three-second forcing
delay, the original grant policy completes, boot finishes in 11.965 s and
uid-1000 RuntimeInit starts once. Host/JVM regressions cover both owner orders,
all four policy reads, dead query owners, early bindings, failed readiness and
the shared-UID contacts grant. Normal boots take 10.263 s from a fresh
template clone and 6.863 s on its second boot, with one uid-1000 RuntimeInit
start each. The forcing code is removed (2026-10-29).
Permission flag mutations retain live access and publish grant/GID deltas with
native snapshot version advancement before their per-change listeners and effects.
Access writes coalesce for one second, bounded by two seconds from the first
pending change; synchronous replacements and shutdown flush them. Audio refreshes
only when a monitored effective grant changes (#2510). Owner/query host checks
and three alternating empty-userdata boots per cohort pass: median boot completion
falls from 57.496 to 12.516 s and default grants from 47.518 to 2.892 s. Two warm
boots each from identical warmed-data clones have medians 7.944/7.098 s before/after,
with no default-grant call; post-admission contention limits the warm conclusion.
Earlier independently evolved warm volumes measured
6.956/7.781 s; both comparisons and the sampling limitation remain in the task
report. The original image and vendor jar are unchanged (2026-10-31).
Native permission definition changes now project requesting/defining packages,
retained grant holders and their UID/shared-UID and factory aliases through the
same delta, including install-candidate permission pinning (#2519). Registry-only
dynamic changes preserve grant flags, as Android 16 does. Host delta/full parity
checks cover add/replace/remove, instant eligibility and tree changes; native
dynamic add/remove Binder APIs remain unsupported under #1508. No guest boot or
warm-launch timing was rerun for this change (2026-10-31).

The original Bluetooth app
runs under the app host: the native `bluetooth_manager` binds its
AdapterService, which brings the stack up over the Bluetooth HAL to
STATE_ON (media sessions serve its AVRCP target and media browser).
The app host's system process starts the original DeviceLock APEX service when `android.software.device_lock` is declared, as in the pinned image; linkage is checked, with no guest boot run (#2234).
The app host's Wi-Fi owner serves state listeners through the original Java
registry in `aim-system` and follows the Mac's radio. Privileged configured-network
queries apply Android 16 credential/access, package and scan/nearby checks, retaining
credentials and configured MACs (#2459). Permission-checked suggestion/Passpoint
matching returns empty with no registrations; OSU matching serves null/empty scans,
with nonempty scan/ANQP data explicitly unsupported. Wi-Fi wakeup reads live settings.
getCurrentNetwork checks Settings/SUW permissions and returns typed null with the
radio off; powered-on Network ownership remains explicitly unsupported (#2459).
Build/image/library checks pass (2026-10-31). With the Mac's Wi-Fi off, three
independent warm clones of a fresh exact-binary prime keep process-cold Settings
home and the Wi-Fi page alive for over 30 seconds each, with no fatal entry in
the accepted boots. The Wi-Fi intent is sent by an ordinary SDK fixture because
the app host lacks ActivityManager's am-start shell route. Contaminated attempts
are discarded; powered-on scan, connection and capability support remains incomplete.
Manifest receivers of process `system` and uid 1000, including framework-res's
BootReceiver and CertPinInstallReceiver, route to `aim-system`'s original
ActivityThread with the system-server class loader (#1518). The original init
creates BootReceiver's tracefs instance; synthesized instance controls and the
`error_report/error_report_end` enable now accept its configuration (#2493).
Its `trace_pipe` has no host event producer: nonblocking reads return EAGAIN,
blocking descriptors remain unreadable to poll/epoll, and open pipes prevent
instance removal with EBUSY, including dup/fork lifetimes. Host syscall checks
pass. Top-level `tracing_on` retains `0\n`, while new instances start at `1\n`;
host openat/read regressions cover both tracing paths and instance defaults
(2026-10-31). NDK tests cannot run in this sandbox; guest boot remains unverified.
Receiver delivery/finish and linkage were checked without a boot; unserved framework services and
providers remain explicit UnsupportedOperation.
The app host's domain-verification front end keeps verifier-status persistence native and handles URI group set/get with original Java permission, Bundle, validation and conversion helpers over runtime-only native state; paired host tests, pinned-image linkage and a fresh-data app-host boot pass (#1763). Verifier status writes retry persistence acquisition after concurrent package publications and revalidate against current package code (#2259; deterministic host regression, no guest boot rerun). Its `pm` and `cmd domain_verification` shell routes now serve all DomainVerificationShell verbs (#2187), retaining the original internal permission checks and parser. `set-app-links` and `reset-app-links` use the durable native writer; `verify-app-links` selects default/re-verify eligibility from native attached state and sends through the existing domain owner's selected original verifier proxy. The original modern proxy builds the domain-verification request broadcast; the original unavailable proxy handles an absent verifier. Host tests cover eligibility, filtering, state writes and delivery errors; pinned Java methods, exact shell output and the original modern proxy/request path over recorded JVM boundaries pass without a guest boot. Android 16's verification package argument is positional; `--package` retains the original unknown-option error.
Telecom is loaded in the system process: TelecomLoaderService's part
there binds its TelecomService and creates and publishes `telecom` on that
process's main thread, also with Bluetooth on and after the process is
restarted (2026-10-21); Phone stops at `carrier_config`, as on any device
without telephony (#1919, #1923).

App-host incoming-user checks share the pinned UserController port, including
CURRENT_OR_SELF fallback, special-user validation, Recents and shell restrictions.
Service lookups select the original profile-dependent allow mode; each user is
its own profile group on this host. This consolidation is checked without a guest
boot (#2170).

Package provider queries use the live URI-grants owner and the original Java
clone-authority policy over UserManager, retaining caller and target-user scope
and reporting bridge loss (#2181). Host tests and Java linkage are checked;
no guest boot was run (2026-10-29).

Package verifier-identity queries share the domain owner's current receiver and
permission selection; auto-revoke reads the live caller-specific AppOps mode
(#2183; focused host checks, no guest boot, 2026-10-29).
