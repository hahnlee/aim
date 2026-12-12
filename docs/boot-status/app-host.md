# App host and framework services

[Boot status](../boot-status.md)

## The app host boot (2026-10-16)

The statusbar shell dispatches panel commands to its registered IStatusBar with
per-command permissions (#2561); other commands and legacy collapse without an
ATM policy owner fail explicitly. Host Binder validation is in the task report;
no guest boot, CTS or visible panel behavior was verified (2026-11-01).

SettingsProvider publishes `device_config` over its existing Config and sync-mode
owners (#2531). Host Binder command/permission/state checks pass; full namespace
and local-override enumeration remain explicitly unsupported. No guest/CTS/app run (2026-10-31).
Allowlisted DeviceConfig writes now enforce the image's protection/API flags,
pinned namespace/prefix/individual-flag lists and native package APEX namespace
files, including override keys and whole RESET/SET_ALL batches (#1776). Host
policy checks cover both image flag branches; no guest or CTS rerun (2026-10-31).

ActivityManager serves core instrumentation sessions, process binding, results and
watcher retirement (#2511; host regressions only, no guest/CTS/app run, 2026-10-31).
The activity shell now checks root/shell identity, preserves the original
`am instrument` entry path, sends ordered broadcasts through the native owner,
and waits on actual broadcast queue idle/barrier notifications (#2511, slice B1).
Other subcommands (including `start`) and wait flush options explicitly fail
with #2511. Host validation only; no guest/CTS/app run (2026-10-31).
Shell permission adoption now shares one session-scoped delegate across native
permission and AppOps checks, with shell/root admission and finish/death cleanup
(#2511, slice C). Adoption, replacement, drop and finish/death cleanup now
invalidate aim-system's private permission-cache nonce through the retained
PackageManager Java owner (#2540); Context cache misses already reach the native
delegate through activity's checkPermissionForDevice. Host Binder/cache-model
regressions and live Safety Center validation are recorded below (2026-10-31).
SDK sandbox instrumentation still explicitly fails with #2511.

Launcher package/UID reads on both ActivityClientController and ActivityManager
retain the starting caller and Android 16 access rules (#2508, #2528).
ActivityManager force-stop checks FORCE_STOP_PACKAGES and full cross-user access,
sets stopped state and invokes the existing kill owner; lifecycle cleanup remains
#1570. Host Binder regressions only, no guest/CTS/app rerun (2026-10-31).

A launching activity's window theme is read through file-only APK access and
an indexed resource table that decodes only the entries and global-pool
strings it needs (#2441, #2656),
with resolved styles keyed by package, user, code version, theme and
configuration and dropped on any package change: Settings' first lookup takes
about 5 ms instead of 0.16-0.43 s. Account authenticator scans read their
metadata the same way: a user-0 scan (Gmail's three authenticators) took about
33 ms instead of 0.19-0.38 s, so #1460 slice 6d's account snapshot adds about
40 ms, not 210 ms, before the original SyncManager is built (3 cold and 3 warm
boots each, 2026-11-04). A scan now opens each package's resources once for
all of its authenticators instead of once per service (#2664; host tests only,
not yet measured on a boot).

Native package mutations prepare and validate their query candidate outside
the package-bootstrap lock and recheck the capture before persisting, retrying
if a runtime grant or context publication changed it (#2442). The mutation's
longest bootstrap hold fell from 0.11-0.21 s to 0.02-0.06 s; persistence
still runs under the lock.

Native package effects now serve user-0 suspension eligibility through device
policy, HOME/dialer roles, required-package, protection, uninstall-block and AppOps
owners (#2154). Caller-owner UID admission also bypasses user suspension restrictions.
Host exclusion/identity tests pass; profile roles remain #2015. No guest boot (2026-11-01).

Enabled-only mutations project changed packages and UID/shared-UID aliases from
that capture (#2478). Enabled-setting restrictions now coalesce for ten seconds;
SYNCHRONOUS and shutdown flush pending state. Host timer/failure checks cover the
writer; no guest boot was rerun. The projection's earlier parity/no-op/CAS checks
and three Contacts first-open/reopen boots passed (2026-10-31).

Service binds queue process preparation outside service state and return
before zygote IO (#2442, 2026-10-30). Pending services attach in request order;
host regressions cover joining, failed starts, early death and unbind. Three
matched boots reduce Settings' bind-held service state from 45–97 ms to <1 ms.
Maintenance usage prepares visibility and its query projection outside
bootstrap, sharing internal usage's canonical CAS and usage-only rebase
validation (2026-10-31); its longest bootstrap hold falls from 51–123 ms to
about 1 ms. Persistence still runs under the bootstrap lock.

The app host watches each started process for exit (NOTE_EXIT) until it
attaches, since there is no ApplicationThread Binder death before then
(#2433): a process killed before attaching retires its start at once, and a
provider caller waiting for it no longer sleeps until the ten-second attach
timeout. The watcher thread delivers every such exit, including a process gone
before its watch registered, so a starter holding its own state (a broadcast
queue's cold start) never re-enters that lock through the death (#2718).

View start timestamps use the authenticated UID and PackageManager's first
package for that UID, as Android 16's AMS does; oneway Binder reports carry no
sender PID (#2445). Ten disposable resident device-mode sequences before and
after the fix each delivered all 40 Settings/Clock reports with positive
present-fence timestamps. The former PID match discarded all 40. After the
fix, all 20 Clock starts, including ten process-cold reopens, record their
timestamps; all 40 killed process records retire. Settings shares UID 1000,
whose first package is `android`, so its reports follow that package's
once-per-start attribution rather than making separate Settings records.
Host regressions cover oneway identity, duplicate timestamps, package/UID
selection and death/reopen (2026-10-30).

The app host publishes AMS's plain `gfxinfo` Binder (#2388), checks DUMP and
usage-stats access, selects live processes by pid/process name and sends the
unchanged arguments (including `reset` and `framestats`) to their original
ApplicationThread/HWUI. Per-process pipes preserve header/body ordering and
bound an unclosed writer to five seconds. `aim-system` also publishes the
image's original `android.graphics.GraphicsStatsService` before application
attachment opens, retaining its shared buffers and text/proto dump owner.
Host Binder/fd and JVM startup tests, full Java compilation and pinned-image
linkage cover this slice. Disposable app-host window-mode boots now verify
plain dumps, reset and framestats against Settings' original HWUI: two settled
six-swipe trials each render 263/267 frames with zero jank and 5 ms histogram
percentiles (2026-10-29). A later trial loses its activity to the existing
`wifi.getPrivilegedConfiguredNetworks` UnsupportedOperation (#2261), so it is
not a passing scroll trial. Chrome and Maps reach first-run terms; content
scrolling remains unmeasured. Window-mode display statistics now include the
time through the window hosts' existing sample wait, about 0.8–1.0 ms during
Settings scrolling; this is buffer-read acknowledgement, not physical presentation
or GPU execution time. No rendering-speed improvement is established.

The GLES driver queues the release fence of a dequeued window buffer, and a
native EGL server wait, as a Metal shared-event dependency, instead of polling
the fence on the app's RenderThread. A traced first-launch Maps stall spent
about 32 ms inside eglSwapBuffers on that poll. Settled Maps panning already ran
at a 16.667 ms median interval, so no steady-state frame-rate gain is claimed.
Host ordering tests and the original-libEGL guest graphics test cover it,
including 240 three-buffer handoffs with every pixel checked (2026-10-29).

The app host applies supported finishDrawing transactions to SurfaceFlinger,
preserving buffers/fences, barriers, display/input state, cache operations and
callbacks with the host's ordered apply token (#1431). It requests no BLAST
sync; older and repeated draw seqIds still apply. WindowInfo and DisplayLuts
now preserve their pinned writer layout, nested Binder objects and owned LUT
FDs; input dispatch remains #1434. Host parcel checks cover empty and large
regions, LUT entries, callback rebasing and malformed lengths. These and the
Binder apply-path checks use the captured original layer state plus constructed
full parcels; a complete original Transaction oracle and guest validation
remain unrun (2026-10-31; no guest boot).
The package bootstrap bridge delegates preferred-activity change broadcasts,
timestamp formatting and the background-handler barrier to the existing Java
PackageBootstrapBridge in aim-system (#2330). The system process attaches it
before setSystemProcess; both bridge boundaries require system UID, and a
missing/dead Java owner fails explicitly. Host transport, Java helper and
system-process lifecycle tests cover this slice; no guest boot was run
(2026-10-29). The install-existing leaf now also uses this bridge: aim-system
starts the original non-isolated Installer over installd and installs local
permission/user/storage adapters over the native owners. The retained Java
keeps batch recovery, CE/DE inode receipts and 32-bit library linking; the
permission owner persists and publishes restricted exemptions with its usual
revocation effects. Host Java, transport, permission-publication and lifecycle
checks pass; no guest boot was run. Preferred per-user runtime permission reset
also uses the Java bridge's local adapter and the native permission owner: one
mutation over non-APEX packages requests persistence and publishes grants before callbacks
and revocation kills. Cross-profile preferred access retains UserManagerService's
Java maximum-access rule over the user owner's UserProperties (user 0 on this
device; absent users contribute ACCESS_LEVEL_ALL). Both boundaries admit only
system UID. Host tests cover transport, Java adapters, persisted properties and
permission publication/effects; no guest boot was run (#2330, 2026-10-29).
Process-start security logging also uses the retained ProcessLoggingHandler,
including enabled logging through the real native APK checksum owner. Role
hash diagnostics use live package/user adapters, with package iteration and its
component/enabled-state reads sharing one scan lease. Dexopt diagnostics retain
ART/PackageManagerLocal when those owners exist; aim-system does not start them
and reports their absence explicitly. Host transport, JVM helper, checksum and
original-image linkage checks cover this slice; no guest boot was run
(#2330, 2026-10-29). Package shutdown now delegates through the system-UID
Java bridge: the live native CompilerStats writes its recorded times atomically,
then aim-system's original DexManager and DynamicCodeLogger persist their loaded
state, followed by PackageWatchdog unless crash recovery is refactored. These
original owners load against the native user/package adapters before attachment;
the dynamic-code local accessor returns that same logger. Statistics I/O failures
remain logged by their owners, while transport and unexpected owner failures
propagate before package usage/settings flushes. Host transport, persistence,
Java ordering/admission and lifecycle tests cover this slice; no guest boot was
run (#2330, #2167, 2026-10-29).
Window focus observers follow the focused task's top resumed activity and its
latest window (#2320). Notifications use the window's IWindowId token, with
oneway gain before loss as in Android 16 r1; unregister and Binder death remove
observers. Host checks cover lifecycle, task focus, removal, ordered delivery
and callback reentry. No guest boot was run (2026-10-28).

Foreground services follow the original Java type policy, with native timers for shortService and the time-limited types (onTimeout, then stop or ANR).
Manifest shortcut rescans now parse launcher activity metadata through the native resource owner and reconcile updates, pinned removals, share targets and count limits, persisting package state before scan markers (#1669, 2026-11-01). OTA scans force all installed, enabled apps as the pinned Android 16 code does. Capability tags retain the pinned parser's null-binding behavior. Host regressions cover parsing, update/removal, reload and OTA selection; no guest boot or CTS rerun was performed. Locale relabelling, removed-package cleanup and the other open #1669 surfaces remain unsupported.
Usage-event queries hide shortcut invocations unless the caller holds ACCESS_SHORTCUTS or its package is user 0's HOME role holder; package-scoped queries retain their events (#1870; host tests only, no guest boot rerun).
`aimctl open` checks user readiness before opening a window shim, so an open during app-host startup returns the booting error before showing its splash (#1875; host regression, no guest boot rerun).
User 0's unlock time is recorded and returned; device_policy answers ManagedProvisioning's single-user boot queries (cross-profile filters and packages) from the original resources; a broadcast's caller package is checked against every package its process hosts.
On owner-less data, device_policy reads the original Java content-protection default and image policy flags, and rejects non-admin user-control and keyguard policy setters with the original caller exceptions (#1521; host tests only, no guest boot rerun). Pending-update reads now check Android 16 permissions/owners and return matching persisted OwnersData info (null when absent or stale); the provisioning-config read checks MANAGE_USERS and reads DevicePolicyData (#1521; host tests, no guest boot rerun, 2026-10-31).
The image's original RoleService now owns role selection, grants, persistence and listeners (#2540, #1657), with live native local reads, legacy-browser persistence, user/account qualification, preferred-role forwarding and permission-checked UID termination. The local legacy-browser migration adapter now clears and restores calling identity before native persistence (#2636); host call-shape, permission, Binder admission and persistence tests cover the PermissionController cold visibility-query failure. Disposable acceptance observes one PermissionController start and a live final process without a fatal in three fresh-data boots each of the slice-5 candidate and its storage fix. The same boots have no GMS keyset-rewind fatal (#2637); one fixed cold boot separately crashes GMS unstable in libdroidguard.so, whose native compatibility cause remains unresolved (2026-11-02). The latest en-US `-g` Safety Center CTS run is 476 pass / 0 fail / 52 assumption skips (#2560), preserving all prior passes. Canceled PendingIntents retain their query metadata (#2545); instrumentation unstops its target through the package owner, with state-checked unhibernation and package-unstopped notifications, restoring refresh/dismiss/resolve receiver delivery (#2544). The English title/scrolling test passes after the input-transaction and locale fixes; legacy fallback migration logs CancellationException (#1657, 2026-11-01).
RoleController's default role grants change restricted-permission allowlists through the native `permissionmgr`, which now serves `addAllowlistedRestrictedPermission` and `removeAllowlistedRestrictedPermission` (#1508). Before, the unimplemented removal crashed aim-system at its first start on every fresh-data boot (three system-process crashes per boot); thirteen fresh-data cold boots of the change show none, at main's boot time (2026-11-04).
Its `replacePreferredActivity` calls no longer crash aim-system either (#3055): a preferred mutation applies to the current native resolver, as the original's do under mLock, and is prepared again when another publication supersedes it; while a package removal or install that persisted a newer scan is still projecting its queries, the preferred owner publishes a query view that the installation projects from, instead of failing the usage-only rebase. Before, fresh-data boots crashed aim-system 1–8 times; three fresh and one warm boot of the fix show no fatal exception (2026-11-11).
`device_policy` serves
`isUsbDataSignalingEnabled` after package-identity validation, using the original
Java policy readers over the retained engine XML, including a resolved disabled
global policy (#1521). Host tests and pinned-image Java linkage cover these
reads; no guest boot was run (2026-10-29).
The app host initializes camera privacy's allowlist from original Java SystemConfig and serves its permission-checked queries and updates; AppOps applies the software camera privacy state per package on automotive images while retaining global hardware restrictions (#1563; host tests and pinned-image Java linkage, no guest boot, 2026-10-28).
The native appops owner accepts user 0's setMode/setUidMode switch writes with permission checks, persisted defaults and the pinned started-op pause/resume rules; other users (#1594) and storage mode-change effects (#1455) remain unsupported (host tests only, no guest boot).
The permission owner also grants and revokes development permissions through
its existing transaction path, persisting their flags and publishing the UID's
new grants/GIDs before queuing a restart when a permission with GIDs changes
its effective grant (#1857). Focused host permission tests pass; no guest boot
was run (2026-10-29).
Permission-checker preflights read raw app-op modes with the attribution source tag/device; attributed delivery keeps evaluated checks (#1595; focused host tests, no guest boot).
The native appops owner accepts user 0's setMode/setUidMode switch writes with permission checks, persisted defaults and the pinned started-op pause/resume rules; UID state changes split running access durations and restart paused event accounting without watcher callbacks (#1594). Other users and storage mode-change effects (#1455) remain unsupported (host tests only, no guest boot).
The app host serves `user.isUserSwitcherEnabled` through retained Android 16 Java
policy over its live user restrictions/inventory, including conditional cross-user
and user-list permission checks. `input.hasKeys` uses the input owner's actual
evdev capabilities and active key layout, with the original argument and source
selection rules. Host/JVM checks only; no guest boot was run.
Legacy network activity listeners register through the original RemoteCallbackList and hear the default network's activity.
Connectivity diagnostics callbacks register in the system-UID Java bridge with
Binder death/unregister cleanup, shared native request quotas and per-delivery
permissions (#1509). The accepted Mac Ethernet uplink supplies cached `SKIPPED`
reports with zero probes; new uplinks and explicit reevaluation publish fresh
reports, while DNS-only changes retain the cached report. Agreeing connectivity
reports notify only the reporter's matching permissioned callbacks; reevaluation
notifies all matching permissioned callbacks before its fresh report. There is no
data-stall detector. Host Binder/JVM tests and pinned-image Java linkage are
checked; no guest boot or live Settings check was run (2026-10-29).
The native `virtualdevice` service (#2490) serves the original's empty live-device
reads and guards persistent-ID reads through the companion-association owner;
persisted associations retain its explicit #1790 error. Creation and other
unserved calls retain named UnsupportedOperation errors. Both focused host tests
and four AIDL integration tests pass. No guest boot, Settings check or CTS was
run (2026-10-31).
The native `time_zone_detector` (#2490) serves Android 16 AIDL using the Mac's
passive automatic-source slot and the alarm owner's zone/confidence. Host tests
cover forbidden user configuration, distinct grants, confidence writes and location
callbacks with duplicate/unregister/death/already-dead cleanup. No guest boot,
Settings check or CTS was run (2026-10-31).

The system process now starts the image's original PrintManagerService when
FEATURE_PRINTING is declared, before StatsPullAtomService and phase 480, and
delivers its subsequent boot phases and initial user-0 callbacks (#2501).
The original publishes `print` and retains its UserManager/PackageManager checks,
settings/package observers, listener records and original PrintSpooler APK binding
path. No native print endpoint or original-class replacement is added. JVM
lifecycle/feature-guard checks, original DEX route checks and the device-services
build/linkage check pass; no guest boot, Settings check or CTS was run.
The restriction-triggered `print()` path still lacks DevicePolicyManagerInternal's
disabled-reason owner in aim-system (#2501).

Cold app-host reads now serve `window.isKeyguardSecure` through the existing
lock credential owner, display-content window contexts through the window-context
registry, `power.isAmbientDisplayAvailable` from `config_dozeComponent`, internal
ringer mode from the volume owner and immersive level from the HAL's absent
spatializer. Mount cache-quota reads share StorageStatsService's quota map after
its original identity/permission checks. Host checks cover denials, window/audio/
ambient results, quota hints and owner errors; successful public quota and Mac
lock reads remain unverified. No guest boot or app-open check was run for this slice.

The audio owner serves product strategies through the original Java AudioProductStrategy and audioserver policy configuration, with MODIFY_AUDIO_ROUTING checks. It also routes arbitrary AudioAttributes through AudioSystem, retaining full typed device lists and anonymizing Bluetooth addresses according to the caller’s BLUETOOTH_CONNECT grant or system UID (#2468; host Binder/JVM checks, no guest boot, 2026-10-31). Its device spatializer query checks MODIFY_DEFAULT_AUDIO_EFFECTS and rejects null devices; the HAL has no effects or supported spatialization modes, so availability is false. ContentService's sync-adapter type reads retain the original SyncAdaptersCache's package-scan metadata, UID ownership, persistence and package-change receivers, and filter packages for the Binder caller; cross-user reads require INTERACT_ACROSS_USERS_FULL (#1460). Focused native/JVM tests and pinned-image Java linkage pass; no guest boot was run (2026-10-29). The derived services.jar now adds pinned typed account constructor seams and a local-notify helper for the retained sync owner (#1460 slice 1, 2026-11-01). Focused DEX/linkage and source/image/oat rejection checks pass; forwarding remains inactive; private construction is described below. The matched services.jar/oat/derived cohort now builds, and scoped full-access ART lifecycle and restart delivery are verified below (#1460, 2026-11-02). Public sync forwarding remains inactive; no new CTS run was performed.
The slice-2 local adapters now use the existing native package capture for
stopped/launched reads and the native visibility bridge for the retained PMI
overloads. Both grant/package startup orders retain one package facade and one
original default-grant policy, including its sync-provider registration.
ActivityStats delegates active/process/start queries to native owners. Its UID
restriction getter now reads native AppRestrictionController settings initialized
from standby and AppOps, then restored from the pinned per-user XML (#2575).
AppOps, bucket, package and UID notifications update that state and its standby
effects. Public restriction writes and abuse trackers remain outside this slice;
a package hibernating for the user makes restriction levels explicitly unsupported (#2064).
Device-services and AIDL builds pass, including pinned-image
linkage and concrete-method checks for these retained calls. Adapter JVM fixtures
and the missing-abstract-method regression pass. These are scoped method checks,
not completeness checks of all ActivityManagerInternal methods. Sync forwarding remains inactive; no guest boot or new CTS run (#1460).
Package and appwidget labels are made safe for presentation by the original TextUtils.
Appwidget provider metadata now uses indexed resource entries and a shared XML/label
resource context instead of repeatedly decoding whole APK tables under its group
lock. Pinned Clock/Google widget metadata and localized-label parity, string-error
and owner regressions pass. Three warm app-host boots reduce Clock's first
`onStart` from the earlier 209–579 ms to 20–76 ms (reopen 6–9 ms); median
launch-to-resume is 356 ms versus the earlier 889 ms. Overall first-frame timing
does not improve in this cohort, and some HWUI values are completion fallbacks.
The worker's Google public-provider lookup still waits for its real search-process
cold start; provider blocking and timeout behavior are unchanged (2026-10-31).
BatteryStats answers apps' uid health snapshots through the original Java health writer,
and records camera and flashlight notes. Transaction 16 now serves the current-session
history/process-state query used by Settings from native timers and history (#1928).
Unmeasured component power remains unset. Host/JVM validation is recorded in the
change report; Settings and guest behavior have not been boot-validated.
The app host routes `lock_settings.generateKey` and `removeKey` through retained Android 16 Java and its original keystore owners with `RECOVER_KEYSTORE` checks (#1888; host tests, fresh-data app-host boot).
statsd receives the retained Java UID map, receivers and live statsd_java updates, with a permission-checked deletion-history dump. aim-system starts the image's original StatsPullAtomService and delivers its boot phases; the fork is removed. The reported fresh-data boot gets past phase 600's netstats `forceUpdate`, then dies on MobileDataStatsHandler's `getUidStatsForTransport(TRANSPORT_CELLULAR)`. The native netstats owner reads its recorded UID counters through the shared BPF map owner and refreshes cached queries. It accepts the real creator's page-aligned map files and logs poll failures without returning an exception to the caller, as the pinned service does. `getUidStatsForTransport` now checks NETWORK_STACK or MAINLINE_NETWORK_STACK and selects interfaces from connectivity's since-boot transport inventory, retained after network loss. The Mac uplink is published as guest Ethernet, so cellular and Wi-Fi selections are empty and return the original's empty, interface-redacted NetworkStats. Other transport arguments are rejected as in Android 16; a nonempty selected interface set still needs per-interface UID/tethering/provider accounting (#1671). aim-system now publishes ActivityManagerInternal's three stats methods over a typed bridge to the live native process and PendingIntent owners (#2274); the process owner records cached-app high watermarks and resets every field on a resetting pull. All bound app processes are still TOP with OOM adj 0, so there are no cached or frozen apps. `getPackageProcessState` takes the lowest set state across every process hosting the package, including secondary shared-process packages, or depending on it (#2326; host regressions, no guest boot rerun, 2026-10-29). Original memory pullers retain their procfs RSS/swap reads. aim-system also runs the image's original PinnerService before Nearby and StatsPullAtomService, with its constructor, onStart, boot phases and initial user-0 switch/unlock callbacks. The original publishes its Binder/local owner and retains its receivers, UID listener, pin worker and pinned-file statistics; HOME pinning keeps the configured 60 MiB budget. A Java ActivityTaskManagerInternal supplies Android's normal-boot HOME intent; ActivityManagerInternal.isUidActive uses the existing native UID owner through ActivityManager Binder. PackageManager already serves HOME resolution. aim-system receives IPC_LOCK and system_server's supplementary groups as ZygoteInit gives them, so the Connectivity module's dump reads netbpfload's 0460 root:net_bw_acct pins (`dumpsys connectivity trafficcontroller`). Linux mlock now aligns ranges, charges overlaps once, enforces the guest limit with its capability exemption and performs real host wiring; MADV_WILLNEED requests host read-ahead. Host memory tests include a real 60 MiB lock. Original pin-worker/statsd execution remains unverified without a guest boot. The pinned CPU-thread-group registration is disabled and its callback returns PULL_SKIP, so BatteryStatsInternal is not needed for that image. Targeted host/JVM/DEX checks and device-services image linkage pass; no guest boot was rerun, and the separately reported restart failure #2276 is unchanged.
The app host serves `background_install_control` natively, persisting its per-user set in `/data/system/bic/states`.
`dumpsys connectivity` checks DUMP and sends a typed native network/request/UID
snapshot to the system-UID NetworkActivityBridge for Android 16 section order
and original parcelable formatting (#2333). It supports `--short`, `-a`,
`networks`, `requests`, diagnostics/priority and trafficcontroller selection.
The native Ethernet provider retains its ID across link loss, registers its
offer while carrier is present and tracks the requests needing it. The snapshot
includes its prospective score and the agent's FullScore policies, keep-connected
reason, factory serial and observed lifecycle times; netd creation is recorded
only after networkCreate succeeds. Revalidation preserves the first validation
time. Absent owners use Android 16's empty-state text. Diagnostics reuse the original
NetworkDiagnostics with its five-second budget; ancillary configuration and
read-only pinned BPF maps are read in the module loader. Host snapshot/denial,
selector and formatting checks pass with parcelable/module-leaf doubles, as does
pinned-image Java linkage; no guest boot or live dump was run (2026-10-31).
Staged APEX inventory queries now reach the retained `NativeStagingBridge` in
`aim-system`, using the image's original `ApexManager.getStagedApexInfos` for
apexd inputs and failure handling (#2158). System-UID-only attachment and queries
retain the current Java owner; system-process restart replaces it. Host forwarding,
system-process startup and pinned-image Java linkage are checked without a guest
boot; staged APEX activation has not been exercised.
The app host retains framework-res's localized default zen rules on fresh data or a policy without `<zen>` and includes them in the next notification policy save.
A fresh data directory is provisioned: the native settings provider creates its
tables with `device_provisioned` and `user_setup_complete` set, and the original
SettingsProvider uses the same static vendor resource defaults (#713).
Without those defaults, fresh original SystemServer data reproduced
`adb_enabled=0` at systemReady followed by GoogleSdkSetup writing value/default
1 with restore preservation. The original setup APK now skips its emulator
provisioning pass. Fresh no-port data keeps ADB 0 and adbd stopped; a named port
and a no-port restart of its stopped data keep ADB 1 and loopback listeners.
Explicit debugging enable/disable still works. The compiled resource-map check
and all three disposable state checks pass. The retained-data boot also records
a SystemServer restart at ProcessList's WebView process-group creation assertion;
its ADB state survives, but this is not whole-boot health acceptance (2026-11-02).
Settings provider inserts and updates convert Float, Double and byte-array values through the original Java scalar `toString` in aim-system, over a system-UID-only bridge (#1583; host storage/JVM tests and pinned-image linkage, no guest boot).
URI grants publish indirect package visibility of their provider to the target, including basic grants needing no permission record and restored persisted grants. Persistable grants retain visibility across package updates (#1569; focused host tests, no guest boot).
The app host prepares user 0's CE storage before starting vold's user and mounting the emulated volume at unlocking, and logs external storage failures without aborting boot completion (#2227; host tests only, no guest boot rerun).
Storage crate queries use the original Java Installer, installd and CrateInfo conversion in aim-system, after native caller permission and package visibility checks (#1826; focused host tests, JVM lifecycle and pinned-image Java linkage, no guest boot, 2026-10-29).
The app host treats an absent `/data/system/overlays.xml` as empty overlay settings and reports guest paths at the data-file error sources used by its native settings and package readers (#2233; host tests only, no guest boot rerun).

Notification-listener access uses per-user approvals and legacy settings after null/ownership checks; stream masks use original Java audio policy (#2491). Account authenticator writes create missing parents (#2492). Host/JVM and pinned Java linkage checks pass; no guest boot was run (2026-10-31).

The app host persists private-notification policy changes, defaulting to allowed,
with CONTROL_KEYGUARD_SECURE_NOTIFICATIONS checks and flag-gated broadcasts to
STATUS_BAR_SERVICE receivers (#2468). Host contract checks pass; no guest boot (2026-10-31).

The app host's selected services now include the original software gatekeeper
(`vendor.gatekeeper_nonsecure`), whose declared `ISharedSecret/gatekeeper` must
participate in keystore's negotiation alongside KeyMint. Vold's `earlyBootEnded`
now forwards to the original `android.security.maintenance` service with the
pinned generated transaction code, system/root admission and propagated errors;
keystore initializes its boot-level key cache there even without metadata
encryption (#200). The original init/odsign ordering and both odsign completion
waits remain. Over three boots (2026-10-30), keystore's shared secret negotiation
concludes and `earlyBootEnded` reaches TRUSTED_ENVIRONMENT KeyMint; odsign
initializes its keystore key. The second boot's `boot_completed` stays at about
7 s (7.3-7.9 s, against 6.7-7.4 s without the change): the SharedSecret retries
had run in a background thread. The derived product declares
`ro.dalvik.vm.enable_uffd_gc=false`, matching its ART copying collector, so
odrefresh accepts the shipped boot and system-server artifacts on `/system`
instead of recompiling them (#2432). A fresh resident boot only writes
odrefresh's cache metadata (no dex2oat): app-open admission at about 8.5 s,
against 16.1 s before; warm second boots reach it at about 5.9 s (three boots
each, 2026-10-30).

ActivityManager now decodes and merges persistent locale, font-scale and layout
updates with permission/attribution checks, settings/property persistence and the
existing process/activity/broadcast path (#2555). Native-service property writes
request on-disk persistence at guest-init's property owner. Focused host checks
pass; fresh locale/persistence and official CTS checks below pass (2026-11-01).

Native `window.captureDisplay` now forwards the logical display's WM root
subtree and caller's capture listener to original SurfaceFlinger `captureLayers`
(#2570). Crop bounds and scales stay in Android pixels; SurfaceFlinger owns
secure/protected capture and GraphicBuffer results. The listener decoder now
reads Java's internal native-object presence flag before its Binder (#2587).
Task removal explicitly detaches its container before releasing its handle
(#2586). Twelve focused host checks pass, including retained-display removal,
three close/reopen cycles and the original listener's 32-byte body. A fresh
window-mode guest (2026-11-01) opens Settings, Clock and Files; three native
Clock close/reopens leave no retired task containers. Original app_process
captureDisplay returns a nonblack 3840×2160 Android-pixel PNG, matching the
logical display. Five sampled attribution states match the previous after-state;
task captures retain their own content. No CTS rerun was made.

`IAppTask.finishAndRemoveTask` now uses the native stack's bottom-first finishing
and result delivery, removes recents membership immediately and releases the
native task and detached surface, notifying its organizer after activity destruction
(#2627). Caller UID/system/root checks and missing-task exceptions follow pinned
AppTaskImpl. `setExcludeFromRecents` updates the base intent; task launch methods
remain explicit (#1588). Host checks cover these paths; no guest boot or CTS rerun
was made (2026-11-01).

The app host starts the original AccessibilityManagerService with native overlay
and window callback ownership and ordered initial-user initialization (#2529).
App attach no longer waits for accessibility's user-initialization completion
(#2564); its optional bindApplication cache entry follows publication/death,
and the original framework can query ServiceManager when it is absent.
Interaction connections now use native
window display/owner-user/focus lookups and SurfaceFlinger accessibility-ID
metadata, including registration before surface creation and removal (#2541).
Display-space window transformations now come from native frames, with an
identity matrix for absent windows and the inactive magnifier's default spec
(#2546, #2529). Native `syncInputTransactions` now waits for activity transitions
when requested, serializes with eager placement/input updates, and commits live
channel membership under the agent dispatch lock (#2549). Both original
five-second waits remain; input timeout is silent and animation timeout logs.
Native `IInputManager.injectInputEventToTarget` (`input#12`) now decodes pinned
key/motion parcels, checks INJECT_EVENTS with the live instrumentation-source
fallback, and dispatches through the agent's window owner (#2551). UID targeting,
display selection and all three modes use one injection deadline; foreground
FINISHED sequences are tracked separately from selection and queued publication.
Full socket buffers retain outbound messages until writable. Forty focused
transport/input/instrumentation checks pass. With #2555's verified en-US
precondition, one fresh full Safety Center CTS run is 476 pass / 0 fail / 52
assumption skips (2026-11-01), preserving all 475 prior passes. The English
title/scrolling UI test now passes.
The 21 DeviceConfig-toggle skips follow the original fixed
`safety_center_enabled_no_device_config` flag on Android 16; the 31 tests for unsupported devices skip because
`config_enableSafetyCenter=true`. Neither policy changed.
The #2566 controller serves `dismissKeyguard` with message permission checks and
`onDismissError` for the native not-showing keyguard; its screen/lock flags retain
state. App-switch allowances follow Android 16's store-only contract, including
user-stop and system-process-death clearing (#2569). Stop/resume remains shared;
the all-top process model remains #1738. `setInputFilter` now installs/uninstalls
the original filter through a Java host. The native agent routes hardware key/touch
events with policy flags and re-injects asynchronously. Stream cancellation/queue
retirement and the separate accessibility-tool motion marker remain #2529 gaps.
Native `activity_task` serves `startActivityAsUser` and `startActivityWithConfig`
through the shared starter (#2578): package/isolation/cross-user checks and result
codes. `startActivities` and multi-intent PendingIntents share ordered preflight
and task admission before process attachment (#2583). Debug/profiler and
voice/assistant/game-session/recents starts retain `START_CANCELED` with diagnostics
naming their missing owners. `startActivityAsCaller` uses the source activity's
launch identity, checks its token/process and caller permission, and supports
`ignoreTargetSecurity`. Resolver subclasses use boot-classpath visibility;
background starts retain the delegated/real-caller options and opt-outs (#2583).
`startNextMatchingActivity` queries ordered visible matches as the Binder caller,
starts as the attached source process and transfers its result target with the
pinned finishing rules (#2583). Configuration-changing `startActivityWithConfig`
admits the start, enforces CHANGE_CONFIGURATION and publishes through #2555's
global owner before client launch. Runtime font scale survives later updates;
settings persistence remains explicit. Only-if-needed returns without redelivery
for qualifying reused activities. These additions have host-only checks; no
guest boot or official CTS was run.
`startActivityAndWait` tracks launch-specific first draws, existing-task visibility,
configuration relaunches, cancellation and the ten-second timeout (#2583).
Host-only checks cover these paths; no guest boot was run.
The activity shell serves ordinary `start`/`start-activity` through original Intent
syntax and the native starter, including `-W` and Android WaitResult output
(#2511). Profiler/options paths remain explicit errors. Wait checks are host-only;
no guest boot or CTS run validates this change (2026-11-01).
Accessibility window records now declare all 72 bytes, including Binder stability
(#2584). The old 68-byte size made Java reject every nonempty callback with four
unread bytes. Native focus already reached a real home once launched; the shell's
unsupported `am start` had first prevented HOME from starting at all.
Fresh en-US `-g` Accessibility CTS is 109 pass / 0 fail / 4 flag-assumption skips;
all 113 starts/results pair. All seven CaptioningManagerTest cleanups now pass,
with no previous pass regressing. An empty Mac desktop still has no fabricated
Android home window. Safety Center remains 476/0/52 with all 528 results paired.
aim-system lives until the owned stop; neither run has a Java or native fatal,
ANR or tombstone. Accessibility ran under recorded unrelated build interference;
Safety had none. These are correctness results, not timing measurements.
Unserved local operations remain explicit #2529 errors; conformance is partial (2026-11-01).
