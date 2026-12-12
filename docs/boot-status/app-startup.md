# App host startup and package readiness

[Boot status](../boot-status.md)

The app host image ([app-host.md](../app-host.md)) boots without
system_server. In the original measurement, `--only` selected 33 services and
one-shots (the current selection has 44 entries), and zygote accepted
commands 4.2-4.3 s after guest-init starts (odsign is done at 2.36 s,
zygote's preload takes 1.0 s); without `--only`, 7.2-8.0 s. apexd, keystore2 and
odsign cannot be left out: init waits for properties they set
(`apexd.status`, `keystore.module_hash.sent`, `odsign.*`), two seconds
each when excluded. SurfaceFlinger waits for the power HAL at its first
frame, so `vendor.power-default` stays too. audioserver (with its HAL)
starts beside them: it takes wake locks of `system_suspend` and registers
listeners with the app host's `activity` and `sensor_privacy`, and aborts unless the app host's
`audio` gives it `getNativeInterface`; the app host then initializes the
stream volumes in it. Native package readiness now separates the complete initial
scan publication (including roles and reconciled permissions), runtime-owner
construction, and deferred app-data reconciliation (#2405, continuing #2399).
AppOps/permission metadata reads and scan-only package queries wait only for the
first stage. Runtime-owner calls and aim-system's pre-attach ApplicationInfo
query retain the construction result barrier (#2392); storage startup waits for
reconciliation and application forks still wait for default grants. The
WebView relro creator's isolated uid is recorded before its zygote start, as
`newProcessRecordLocked` does. All three start paths register pending records before
zygote (#2416); early attaches match sequence and Binder UID and supply the PID.
Failed starts are removed. Killing a pending start rejects attach without a PID-0
signal or exit record, then kills the returned PID as an invalid start. PID lookups
exclude pending records; running-app listings require a thread, isolated-process
queries retain PID 0. Host race, kill/force-stop and listing tests pass; no guest
boot was run (2026-10-31). AudioPolicy's load time fell from 3.3–3.8 s to 2.6–2.8 s (2026-10-29).
Package boot now shares immutable image inputs across scanning, initial projection
and construction (#2421): three matched warm second boots reduce median raw scan
from 2.028 to 1.214 s; median `boot_completed` is 6.216 s
against 6.978 s before (2026-10-30). The image scan parses every scan
directory's packages in one parallel batch and takes the results in scan
order. While init's post-fs-data still runs `init_user0` and applies the
locale, which the scan's first writes under /data wait for, the app host
parses the scan's packages ahead for the configuration the boot will have
(the Mac's locale, the display density and the SDK extensions `derive_sdk`
sets just before `init_user0`), reading the parser cache but not writing
it; the scan takes each parse whose cache key its own configuration gives
(#2985): a fresh boot's system image scan takes 0.44-0.52 s instead of
1.2-2.0 s (load 7-16). A rejected saved package is rolled back from an undo record of the
entries its scan writes, not a copy of the whole scan owner per package, and
keyset registration and seInfo assignment change the owner in place (#2996);
the system image scan takes 1.10-1.15 s fresh and 0.15-0.19 s warm (from
0.28-0.53 s warm, 2026-11-11, load 9-12); the APEX modules are parsed and
verified in parallel. The parser cache serves a data app's package, parsed
from the single directory inside its random /data/app directory, for the
scanned path with that stamped descent (the original's cache never serves
these); a warm boot's data app load takes 0.3 ms instead of 70-110 ms. A
package scan builds only that package's seInfo input, and the raw scan's
AppsFilter is made at the first raw visibility query, which the app host
never asks: a warm raw scan takes 0.47-0.63 s (from 0.56-0.74 s,
2026-11-11, load 9-12).
The in-process services read properties from the areas mapped once, with
bionic's serial protocol, and the package boot's live property capture is
reused until the global property serial changes (a boot makes about 4,500
lookups, 11,000 before); a query capture projects its packages with the
snapshot's validated legacy reader; roles, `notifyPackageUse` and known
packages check visibility with the queries' retained AppsFilter, and the
boot's permission and GID queries read the image's declarations in place;
app standby's idle check informs the restriction owner once per check. A
query capture whose system owners change (roles, keysets, the launch,
archive, metadata and instant registry owners) keeps its packages'
projections and derives only what reads those owners, also when it is
published as a new generation of an unchanged scan (#2995); the module
metadata load reuses the roles' AppsFilter. The initial
scan takes 0.14 s fresh and 0.19 s warm, the construction 0.23 s and
0.17-0.24 s warm at load 9-12 (2026-11-11). Branch perf/boot-2 on main
`a3638eae3` (2026-11-11), timed from `aimctl start` on throwaway data
directories at 1-minute load 4-9 (a build that also logs its stage times):
`sys.boot_completed` at 5.10, 5.19 and 6.20 s fresh and 3.53, 3.55 and
3.89 s warm, aimctl's readiness at 5.9-8.0 s and 4.3-4.4 s. Opening
Settings at readiness shows its window 0.44-0.57 s after `aimctl open`,
0.10-0.12 s when opened again 25 s later; other apps'
`setComponentEnabledSetting` calls wait 25-150 ms for the package install
gate meanwhile (#2983), Settings' own calls before its window do not.
Package boot now starts from configured
inputs (#2431): initial resource size comes from the display server's observer
hello and density from `ro.sf.lcd_density`; the first full SurfaceFlinger query
must agree. Persistent properties, the applied initial locale, APEX, user-0 DE
readiness (published by guest-init once `init_user0` has succeeded and the
data template's files are placed; the scan waits for it before its first write
under /data), restorecon and installd stay
waits at their consumers. Property readiness now blocks on the shared
`properties_serial` word through guest-init's property owner, and restorecon
blocks on agent attachment; both keep the named 60-second timeout (#2450).
Host property-wake, timeout and attach regressions cover these waits; no guest
boot was run for this change (2026-10-30).
Main at `0309a89af` (2026-11-09), timed from guest-init's boot start on
the app-host image, four fresh-data boots and the second boot of each, one
guest at a time on a shared 12-CPU Mac (1-minute load 8-23): runtime
publication (the app host's package construction) at a median 7.32 s fresh
(7.30-8.87) and 5.12 s warm (4.63-5.80); `sys.boot_completed` at 7.97 s
fresh (7.94-9.59) and 5.67 s warm (5.03-6.40); app admission (user 0's CE
storage prepared, just before it unlocks) at 7.99 s fresh (7.98-9.57) and
5.62 s warm (5.05-6.46). An earlier series at load 15-27 was slower
(`boot_completed` 7.94-13.57 s fresh, 5.03-7.22 s warm). On 2026-10-30 warm
boots reached 3.720, 4.378 and 4.731 s and a fresh boot 7.602 s, with the
host load not recorded. Admission now follows `boot_completed` within
0.07 s. Those boots had no file-based encryption, so the original
`fixAppsDataOnBoot` prepared DE and CE data, then migrated and recreated
every system app's data on each boot, which ended package construction
(1.14-1.34 s fresh, 0.50-0.68 s warm; batching through installd's
`createAppDataBatched` did not shorten it). The guest is now an FBE device
(ADR 0016, #2848): fstab.aim's `fileencryption=` makes `mount_all` set
`ro.crypto.state=encrypted` and `ro.crypto.type=file`, `installkey` has
vold make the system DE key, init's `mkdir encryption=` gives the
top-level directories its policy, vold gives user 0's DE and CE storage
theirs, and the app host unlocks CE with the keychain's secret, so the
boot prepares DE data only (`reconcileAppsData ... 0x1`) and CE data at
the unlock (#2761). Branch fix/2848 on main `3e18a88f1` (2026-11-10),
timed from `aimctl start` (a little later than guest-init's own start)
on throwaway data directories, three fresh boots from the FBE data
template and the second boot of each, one guest at a time (1-minute load
14-22): `sys.boot_completed` at 6.52, 7.01 and 7.38 s fresh and 4.88, 5.24
and 5.46 s warm, aimctl's readiness at 7.8-8.6 s and 6.1-6.7 s. The second
boot of a data directory installs the same system DE, user 0 DE and CE keys
(the CE key unlocked with the keychain secret) and a new per-boot key. The
app host writes nothing under `/data/system_ce/0` before user 0 unlocks
(#2902): usage events reported while it is locked wait in memory, and
shortcuts, widgets and launch params wait for the unlock, so vold prepares
a fresh directory's CE storage at the first try (no ENOTEMPTY, no destroy
and retry) and what services write there after the unlock is kept across
a warm boot (a fresh and a warm boot of one throwaway data directory,
2026-11-10). What the app host writes host-side under an encrypted
directory takes its policy as the kernel would give it (#2901), and
`mount_all` gives what an earlier build wrote there without one its
directory's policy, once per data directory (#2906); three fresh boots
of throwaway data directories left no inode below an encrypted directory
without a policy (`fscrypt::policy_less`, 2026-11-10). A data
directory's CE storage belongs to the image that first mounts it:
`mount_all` refuses a data directory the derived image
(the original LockSettingsService) booted to the app host image, and the
reverse, naming both (ADR 0016). A locked directory's entries keep their
extended attributes by their no-key paths, as on Linux, and permission
checks (chdir, O_TMPFILE, a create's directory, a unix socket's bind and
connect) stat them by their host paths (#3021), so installd's
`fixupAppData` before the unlock finds each app's `user.inode_cache` and
leaves its cache directories' GIDs alone; until then it gave every CE
cache directory the app's GID on each warm boot and the CE
reconciliation set the cache GID back (about 880 chowns, 440 chmods and
as many log lines). Instrumented warm boots (three alternating rounds,
host load 6-15, 2026-11-11): installd's syscall time 0.43-0.55 s against
0.68-0.97 s; the CE reconciliation 118-276 ms against 316-498 ms. Settings'
warm median first presented frame was 1.094 s after open (2026-10-30). Raw capture now waits for user-0 DE storage
about 0.2 s on warm data. guest-init sets `vendor.aim.user0.de_ready` once
`init_user0` has succeeded and the data template's files are placed, and
`init.aim.rc` applies the Mac's locale at early-init, so fresh data no longer
waits for the end of post-fs-data (0.85 s, odsign's key wait among it) for
the locale (#3071): the scan starts at about 1.1 s instead of 1.7-2.0 s, and
fresh `sys.boot_completed` is 3.42-3.49 s against 3.60-3.89 s (three
alternating fresh boots each, host load 8-16, 2026-11-11). The scan then
parses on the critical path (1.45 s), as the template's parser cache is
keyed to another guest-init (#3070).
Full modes, HDR/color/refresh and DisplayManager information still query
SurfaceFlinger; the app host finds it as libbinder's `waitForService` does
(SurfaceComposerClient's composer services), waiting for its registration
without a bound. init starts aim-system (class main) independently of
SurfaceFlinger, as the original's zygote-start precedes `class_start core`, so
aim-system's first `getOverlaySupport` no longer fails with "no
SurfaceFlingerAIDL" under load (#2750; host regression, no guest boot,
2026-11-09). The app host's other owners look services up as their originals
do (#2755): the suspend blockers' `system_suspend`, the Power HAL of
HintManager and the health HAL with `waitForDeclaredService` (none if the
VINTF manifests do not declare it), apexd's `apexservice` with
`waitForService`, whose `getService2` has init start the lazy apexd;
`getService` and `checkService` lookups (dumpstate, statsd, keystore2)
stay single. vold and installd are looked up as `connectVold` and
`Installer.connect` do: again each second, logged ("vold not found; trying
again"), an installd call for at most `CONNECT_WAIT_MS` (10 s). The original
retries vold without a bound on a background thread while the boot goes
on; the app host's boot thread prepares the user's storage itself and holds
the held app starts meanwhile, so it waits 30 s for vold, then fails the
boot and the held starts (continuing on vold's connection, as
`onDaemonConnected` does, would lift the bound). audioserver's `media.audio_policy` and
`media.audio_flinger` with `waitForService`, as AudioService's start tasks
and retries leave no bound (#2809, #2810). HintManager resolves its Power HAL once, beside its
construction, and the suspend blockers `system_suspend` at the first take;
both keep the answer, none included (host tests only, no guest boot,
2026-11-10). Host lib suites (2,105 services and 45 display checks), 15 host
integration checks and the matched boots pass; three M4 checks remain not run
because their cohort input is absent (2026-10-30). The media services (mediaserver, mediaextractor,
mediametrics, media.swcodec) start too: Codec2's software decoders take
their buffers from `/dev/dma_heap/system`, which the syscall layer serves. The health HAL
(`vendor.health-aim`) starts for the app host's battery service, which
is its client. netd (hosting DnsResolver) and bpfloader, whose loaded
BPF programs netd waits for, start for apps' name lookups: the app
host's connectivity service gives them the Mac's network and DNS
servers, and `ping www.google.com` in the guest resolves (2026-10-18).
tombstoned starts too, so a crash's tombstone (`/data/tombstones`) and
the stack traces a process dumps on SIGQUIT (`/data/anr`) are kept
(2026-10-20). installd starts too: on a data directory's first boot the
app host prepares user 0's storage and creates every installed
package's CE and DE data directories through it (285 packages, their
inodes in the package restrictions), and AccountManager creates
`accounts_de.db` and `accounts_ce.db`, so the Contacts provider, AdServices
and Play Store no longer stop at missing directories or databases
(2026-10-20). Native account validation now reconciles cached users' CE
attachment on unlock and removes obsolete-authenticator accounts transactionally,
retaining installed UIDs during updates. Committed caches precede visibility,
removal and account-list broadcasts, with the sender user preserved (#1504,
#1460 3a.1; host persistence/rollback/reentry checks, 2026-11-01; no guest boot).
Explicit add (including initial visibility/extras), remove and visibility writes
now share that DE/CE owner and commit-before-publication delivery (#1504/#1460 3b).
Signed-caller, locked-user, rollback/reopen, cascade and CTS-derived setup/teardown
host checks pass; no guest boot or real CTS run was performed (2026-11-01).
Explicit grant/revoke now require a live account and installed target UID, persist
in DE, and deliver app-permission callbacks after commit (#1504/#1460 3c).
The AccountManagerInternal adapter, now published before private sync construction, shares the SyncAccounts capability;
access, listeners and consent delegate to the native owner (#1504/#1460 3d).
Consent retains the platform Activity; host lifecycle/API and Java linkage checks pass, with no guest boot or CTS run.
The typed SyncAccounts adapter, now injected into the private sync owner, uses a system-UID-only capability
on that same native owner (#1460/#1504 3a.2). Snapshots propagate owner/database
failures, and both Java linkage cohorts check the image's injected seam.
The native JobScheduler now supplies aim-system's JobSchedulerInternal own-job
and persistence reads, with source/namespace selection. Framework services use
their attached system process, including the original manifest SyncJobService
(#1460 slice 4a; host/JVM/linkage checks, 2026-11-01; no guest boot).
Its pending-job lists now commit prior scheduler writes before returning, so
retained SyncManager can confirm namespace/attribution migration only after the
jobs are durable. Source UID lookup uses installed package/user state and proxy
quota uses the target user. Host restart and failed-write checks cover slice 4b
(#1460/#1490, 2026-11-01); retained verifyJobScheduler and matched-image sync
execution remain unverified.
JobStore now applies AtomicFile backup/temporary recovery and counts completed
serialized jobs even when a write fails. Failed batches retain dirty UIDs and
legacy migration state; retry syncs legacy deletion even after unlink succeeded.
Host fault/restart and concurrent-update checks cover split and legacy stores
(#1460 slice 4e/#1490, 2026-11-01); these are per-file atomic writes, with the
pinned duplicate/namespace merge behavior during partial migration. Matched-image
restart and sync CTS acceptance remain unverified; no guest boot was run.
Scheduler lifecycle checks now cover internal stop reasons, bind/start and
callback races, soft failures, retry boundaries and disconnect rescheduling.
Failed stop sends close and reschedule immediately; stale-callback diagnostics
retain the first stop time (#1460 slice 4c/#1490/#1934, 2026-11-01; host tests
only, no guest or CTS acceptance).
Periodic sync window checks cover flex boundaries, missed windows and failure
retries. Charging readiness now reads native battery-stats charging and health
charging policy; host tests exercise charging/storage/network loss and recovery.
Expedited sync jobs retain admission as within quota and preserve extras through
persistence and native Binder start/completion (#1460 slice 4d/#1490, 2026-11-01;
host tests only). Standby/doze and EJ quota accounting/demotion remain
unimplemented. Quota-driven regular fallback awaits #1490; no guest or CTS
acceptance.
Typed usage/idle locals now delegate retained sync scheduling to native owners
(#1460 slice 5a/#1723/#2016). Host/JVM and image-link checks cover bucket reads,
non-doze promotion/hold and temporary allowlisting without FGS privilege.
Temporary allowlisting now retains caller/reason/type attribution, caps durations,
resets membership deadlines while preserving the first reason and pending timeout,
and delivers ordered native listener transitions (#1460 slice 5c/#2016).
Type 1 never creates or extends an FGS allowance. Host tests cover missing
packages/users, boundary expiry, renewal and listener reentry. Native AM/power
membership and queued/synchronous network transitions now consume that allowance
(#1460 slice 5d/#2016). Service admission follows temporary membership, forced
standby and legacy battery/app-op/caller rules; existing background-job battery
saver restrictions exempt temporary members. Network queries serve unblocked
paths and explicitly reject unimplemented standby/battery-saver firewall effects
(#1711/#1489). Light/deep doze remain unimplemented and are never fabricated.
Host tests cover owner expiry, types and read permissions. No guest boot or
matched-image sync/CTS acceptance was run.
Standby history now writes the original version-1 XML, expiry records and
elapsed/screen durations through atomic files, including scheduled and
exempted-start sync holds (#1460 slice 5b/#1723, 2026-11-01). Host tests cover
round trips, hold extension/expiry after reopening, disabled/restricted apps and
write faults. Writes join the usage-stats flush and shutdown paths; late standby
writes are rejected after shutdown. Native connectivity now sends sticky
CONNECTIVITY_ACTION broadcasts for the actual Mac default-network transitions,
including initial connection, loss, reconnect and replacement; duplicates and
DNS-only updates stay silent (#1460 slice 5e/#1509). Native receiver/query tests
and a pinned retained SyncManager receiver/backoff JVM fixture cover this path.
Native battery-stats now keeps per-UID named sync DualTimers with original
nesting, name overflow and battery/background time bases (#1460 slice 5f/#1928).
Generated Binder permission and host timer checks cover this path. Sync and
temporary-allowlist notes now produce pooled battery-history events with the
pinned presence tracker, names and mapped UIDs (#1460 slice 5g/#1928).
Host tests decode live and persisted history, including duplicate/failure
transitions, timer nesting and the original cross-user allowlist UID asymmetry.
Native power retains complete wake-lock UID/name arrays and attribution chains,
checks WAKE_LOCK/UPDATE_DEVICE_STATS before mutation, and sends acquire/change/
release attribution to native battery timers (#1460 slice 5h/#1928). Named
partial/full/draw pools, screen-off/background bases, aggregate partial timers
and PID spans have host coverage. Native power updates its existing display
assertion attribution in place as sources change. The system-sleep assertion
remains #669; Android's display now sleeps with the Mac's (#670).
A pinned retained SyncManager JVM cleanup fixture now drives the native binding,
PowerManager and battery owners (#1460 slice 5i/#1928). Failed bind/start/stop,
finish/cancel/death, concurrent adapters, WorkSource clearing and loop exceptions
leave no active native sync/wake timer or compatibility blocker. Independent
Binder registry, suspend-probe and token owners verify each blocker is acquired
and released exactly once, including token-owner shutdown. These host fixtures
do not establish live adapter accounting or macOS sleep behavior; no guest boot
was run. Whole batterystats.bin remains #1928.
Cross-owner retained-handler fixtures also connect scheduling, standby holds,
type-1 temporary membership, native connectivity broadcasts/backoff rescheduling,
job persistence and unsupported-owner errors to those cleanup owners
(#1460 slice 5j/#1723/#2016/#1509/#1928). Host JVM/native tests cover this scope;
matched-image adapter accounting, restoration and sync CTS remain unverified.
No guest boot was run.
Private ContentService/SyncManager construction follows publication of the
native local owners in aim-system (#1460 slices 6a/6b). Its inactive capability
is attached to the actual system-process generation and withdrawn on death; the
native discovery bridge borrows its sole cache. The owner now receives the
system process's boot phases and user start. The native user lifecycle now
synchronously delivers unlocking before its USER_UNLOCKED dispatch. Startup
subscribes and replays the native user-0 unlock snapshot before entering the
main looper, covering broadcasts queued during construction and process restarts.
Replay marks the original user unlocked, invokes original account validation and
refresh, then posts completion on the original handler through a pinned DEX seam.
Only a live attached generation can acknowledge completion; SyncJobService
admission, including restored or rescheduled jobs, waits for it. Broadcast-queue
idle is not a readiness signal. Public sync forwarding remains inactive.
The original storage/cache cohort now takes a process-lifetime writer lease and
requires an account snapshot before opening stores (#1460 slice 6d). Shutdown
commits native jobs, then the original SyncManager writes its state from its own
ACTION_SHUTDOWN receiver while aim-system is still alive, and native jobs are
committed again after guest exit. Pinned-source JVM recovery
and ownership fixtures and native persistence tests cover host behavior only.
The stopped disposable ASIF snapshot/restore tool retains the whole data cohort
and checks its digest and supplied matched-runtime identity. Actual store recovery,
shutdown/reboot and single-cache-writer boot acceptance remain unverified.
Native generation/death and restored-job admission tests, JVM startup/replay
fixtures with pinned original unlock/receiver/account-handler bodies, pinned DEX
verification and device-services linkage pass (#1460). Scoped full-access fresh
ART boots verify at-boot snapshot replay, native lifecycle delivery before the
original USER_UNLOCKED receiver's account validation, original-handler completion,
and one native acknowledgement per generation, including an owned aim-system
restart after unlock (2026-11-02). The late-delivery check delays only the native
lifecycle in a test runtime; production source and binary were restored and
hash-matched. Clean cold/warm boot medians against origin/main (three each) are
12.629/5.267 s versus 12.114/5.830 s: the +515 ms cold difference is flagged.
A candidate-only captured GMS unstable SIGSEGV in libdroidguard.so leaves the
no-new-fatal acceptance bar unestablished; no causal regression is inferred from
that unmatched observation. Persisted jobs, restored binds, force-run, account
races and failure injection remain slice 6 acceptance; no new CTS run was made.
vdc runs post-fs-data's `init_user0`, without which
`/data/data` did not exist when the package side's start asked for the
core apps' data. A second boot of the same data directory keeps the
apps' data (no directory destroyed or recreated). The app host finishes the boot
as `finishBooting` does (2026-10-22): `sys.boot_completed=1` and
`dev.bootcomplete=1` are set, so init's `on property:sys.boot_completed=1`
triggers run (keystore2's `wait_for_boot_completed` returns), then
`LOCKED_BOOT_COMPLETED` (the direct boot aware apps' processes start
before user 0's CE storage is prepared), `USER_UNLOCKED`, after a system
update `PRE_BOOT_COMPLETED` (8 system receivers in turn, then on), and
`BOOT_COMPLETED`, whose receivers (Clock's alarms, WorkManager's
reschedules, Settings, Play services, ...) start about 40 processes at once
(#2005). Some receivers fail once per boot on gaps of their owners
(#1521, #1843, #1919, #2001-#2004).
The upgrade notification now follows each pre-boot receiver and is cancelled
after the final receiver, through a system-process Java helper that creates the
original UPDATES channel on fresh data. Storage sends its permission-protected
`ACTION_VOLUME_STATE_CHANGED` after its boot-completed phase for the original
broadcast-worthy type/state combinations (#2006; host matrix tests and Java
compilation/linkage, 2026-10-29; no guest boot or notification UI check).
The times above are from before these joined. Calculator, started through
the app host, draws its first frame about 0.36 s after its process starts,
its window is on the display, and taps on the display's touchscreen
reach it (7 + 8 = shows 15); its overflow menu opens under its button, and
its licenses activity starts in its task (Calculator paused, the new
activity launched), whose WebView then finds no `webviewupdate` service
(#1491).
Clock starts too, and with it Google Search, Play services, Photos and
MediaProvider, whose processes its providers, jobs and broadcasts start
(2026-10-18): its clock page draws, its tooltip and its menu are popups
at their places, and its alarm page lists its alarms. A 5-second timer
started on its timer page counts down, fires (AlarmManager, then its
foreground `TimerService`) and rings: mediaserver plays its ringtone
once audioserver has the app host's permission state. With vold among
the services, the emulated volume's `ACTION_MEDIA_MOUNTED` has
MediaProvider attach external storage. The time's-up screen and an
alarm's own activity open in tasks of their own (not yet seen live: the
timer page in front shows the ringing timer itself). Apps around Clock
stopped at DownloadProvider's `grantUriPermission`, which the app host
now makes (not yet seen live), and still stop at app ops the app host
does not decide (#1558).
