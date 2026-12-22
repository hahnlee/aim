# Boot timing and socket measurements

[Boot flow](../boot-flow.md) · [Boot status](../boot-status.md)

Related measurements cover [files and memory](files.md) and [logging](logging.md).

## APEX manifest scan

At 9cfb23272, overlapping the manifest scan with property file creation
reduced median time to `prepared` from 107.8 to 105.4 ms over 16 serial
headless boots. The eight stopped guests had identical APEX lists.
Median time to `sys.boot_completed=1` rose from 1.927 to 1.990 s on first
boot and from 1.593 to 1.612 s on restart (four samples per build per
mode). Zygote started earlier in both groups. The later variation exceeded
the preparation saving, so the scan remains sequential.

## Runtime cleanup

Guest-init moves the previous runtime aside and removes it in the
background. It now attempts removal directly. On permission denial it
restores owner access on restricted directories and retries. This avoids
changing the mode of files with other hard links ([#3207](https://github.com/hahnlee/aim/issues/3207)).

In eight alternating pairs against 7b6b9c60b, only guest-init changed.
The last observed CPU time of the short-lived `runtime-sweep` thread
fell from 521 to 334 ms (median, sampled about every 10–13 ms).
Guest-init CPU over the first 3.45 s fell in every pair, including its
native services and excluding child processes. CPU in the first 900 ms
after estimated boot completion was similar (496 vs 486 ms).
Cleanup overlaps boot, so its CPU saving does not translate directly
into elapsed time.

Native init and the syscall layer share socket UID, GID and mode through
one file-backed `MAP_SHARED` table per runtime. Each lookup checks the full allocation
receipt. A table lock serializes updates and a release store publishes
the completed copy. The table grows in 16 KiB increments. INET cgroup ancestry uses additional
slots keyed by the same receipt, with block zero published last. Before guest close or replacement,
the descriptor owner checks the socket cookie and Darwin's
`PROC_FP_SHARED`. A successful last close retires the slot for reuse and
retires the associated INET group slots. Queued rights and other aliases keep the
record live. [Unobserved final closes](https://github.com/hahnlee/aim/issues/3251),
including abrupt process death, still rely on runtime cleanup.

Eight serial alternating pairs of the earlier sharded build against
9e7be97ec used clones of one
stopped DATA image. Each build swept its own previous runtime. Median
socket directory entries after stop fell from 3,669.5 to 301. Sampled
sweep CPU fell from 307 to 194 ms in all eight pairs. Remaining guest-init
CPU through 3.45 s rose from 1,239 to 1,277 ms. This window includes
post-boot work and excludes child processes. Boot completion fell from
2,050 to 1,973 ms (six faster, median paired change −60 ms), including
one 2,455 ms candidate. DATA attachment also fell from 285 to 266 ms.
An initial fresh image missed the 9 s check. A second reached completion
at 3.967 s. Neither fresh boot nor warm-ups enter the repeat series.

## Data image attachment

[DATA startup](../storage.md) waits for diskutil to attach the device
and mounts the APFS volume with `mount_apfs` when owned by the caller.
In six alternating pairs against Disk Arbitration on ee452b1d2, both
builds reused the same stopped DATA file. Median attachment including
mount fell from 263 to 218 ms, init wait from 69 to 25 ms and Zygote
start from 561 to 509 ms. All six boots finished sooner (median 1.673
vs 1.748 s). Guest-init CPU through 3.45 s rose from 1.504 to 1.550 s
in the same window, which includes more post-boot work on faster boots.
One [GMS unstable fault](https://github.com/hahnlee/aim/issues/3265)
followed completion. The final mount check reads flags and both names
from one statfs result.

Keep the disposable DATA file in place between normal restarts. In a
separate six-pair diagnostic on ee452b1d2, replacing it with a fresh
APFS clone of the same stopped contents raised median mount time from
79 to 100 ms and boot time from 1.735 to 1.780 s. The first boot after
cloning remains useful for fixed-input comparisons.

With `--logcat`, [boot-trace.py](../../tools/boot-trace.py) matches
monotonic odsign messages to the service PID. Capture early before the
buffer rolls over. New-key time is part of key setup and includes work
through keystore initialization. Missing endpoints omit that interval.

The tool reports the DATA worker's
duration and init's recorded wait separately. For normal split attachments
it also reports template selection (SKU discovery overlaps attachment for a single v2 candidate), preparation
(locking, cloning if needed and stale attachment cleanup), diskutil device
attachment and APFS mounting with validation. Combined recovery commands,
resizes and older traces retain the total and wait only. In six repeat boots of
a9a324f11 on clones of one stopped image, the medians were 277 and
18 ms. Zygote started at 773 ms and boot completed at 2.051 s.
Directory and fscrypt setup and verity startup follow the wait.

[Earlier mount requests](https://github.com/hahnlee/aim/issues/3244)
at volume appearance delayed diskutil exit and increased attachment
time in both pairs. Starting at diskutil's first device line saved a
median 3 ms of init wait across three pairs, but all three boots took
longer and used more guest-init CPU. A separate instrumented build
measured 194 ms in diskutil and 89 ms mounting the volume. It booted
later in all six pairs, so only the offline summary ships.

The POSIX, PTY and verity endpoint files identify live processes. Their
writes no longer wait for disk sync. PTY still publishes by hard link
and init still waits for verity before exposing the persistent paths.

In ten alternating repeat pairs on two paths using one stopped seed
(1fa7741d7 vs aaf25e7e8), median POSIX startup went from 13.2 to
1.1 ms and verity from 8.3 to 0.34 ms. Both improved in every pair.
Attachment finished at 318 vs 330 ms. Init reached its wait earlier
and blocked for 43 vs 76 ms. Zygote started at 831 vs 821 ms.
Guest-init CPU over 3.45 s rose from 1456 to 1476 ms.

## Renderer startup

The `prepare` lane of [boot-trace](https://github.com/hahnlee/aim/issues/3081)
records consecutive intervals from guest-init entry through runtime layout,
properties, APEX and script loading, and owner startup. The renderer
handshake needs only its own bundle and socket. It runs during data attach.
Early init runs alongside the attach through the first `mount_all`.
The [mount](../storage.md) publishes fscrypt and verity before the
persistent paths become visible.

Three alternating pairs of GPU boots from clones of one stopped image
(2026-12-13, one warmup per runtime) compared the previous build with
[overlapping early init](https://github.com/hahnlee/aim/issues/3066).
Median attach completion moved from 337 to 361 ms, but init waited
50 ms instead of 180 ms. Early mount finished at 377 instead of 489 ms
and zygote started at 1.057 instead of 1.123 s. Boot completion moved
from 2.810, 2.732 and 2.763 s to 2.700, 2.698 and 2.694 s respectively.
All six boots verified odsign and BPF and presented frames on all 24
launches. One [secondary fork](https://github.com/hahnlee/aim/issues/3175)
used spawn on the third new boot.

Zygote runs [idmap2](https://github.com/hahnlee/aim/issues/3184) for
vendor, product and system_ext in sequence. On ccae0a938 one instrumented
boot measured 13.9, 17.4 and 13.2 ms from exec entry to exit, all status
zero. The product warning spanned at most 0.66 ms between cache lookups.
The original `framework-res__emulator__auto_generated_characteristics_rro.apk`
matches the assembled copy byte for byte. Its 40-byte `resources.arsc`
declares zero packages. Standalone `idmap2 create` with the same public
and product policies failed to load package index 0. Android leaves this
overlay unmapped and continues. Four uninstrumented repeat boots measured
208–240 ms for preload and 83–88 ms from preload end to SystemServer run.

Exec discards mapping-only executable memfds in place. A retained
descriptor, shared fd table
or missing viewer path still requires a fresh runner. Six alternating
pairs of stopped clones reduced median preload from 270 to 240 ms
(faster in all six) and boot completion from 2.618 to 2.577 s (four
faster). The full boot delta includes variation outside preload.

In one set of diagnostic restarts (2026-12-22) the three idmap2 runs took
about 36 of the 158–165 ms preload: 8.0 ms in fork and 28 ms waiting. Each
child spent about 2.2 ms before exec, 2 ms in exec and 6–8 ms in the
linker and idmap2 itself.

### ART region release

In six alternating pairs against e4af06903, batching adjacent free
regions reduced median boot from 1.626 to 1.608 s (six wins, median
paired gain 24 ms). Zygote CPU through 3.45 s fell from 526 to 489 ms,
excluding children. Separate traces of the Zygote main thread between
preload end and SystemServer run counted 16,392 `MADV_DONTNEED` calls
before batching, 4,193 after batching free regions and 95 after also
batching full clears. Time inside the calls fell from 11.06 to 3.41 to
1.15 ms. All three traces requested about 4.31 GiB across multiple GCs.

### Boot image compilation

Six alternating pairs per comparison used the same host binaries and
separately warmed clones of one disposable DATA image (2026-12-18).
With `speed` on both the primary boot image and services.jar, boot fell
from 1.638 to 1.603 s against `speed-profile` (five wins, median paired
gain 30 ms). Zygote preload fell from 186 to 173 ms and package manager
startup from 153 to 131 ms. Guest-init CPU through 3.45 s rose from
1.627 to 1.669 s, excluding children. The derived shadow grew from
296 to 534 MiB. Compiling only services.jar gave 1.626 vs 1.629 s for
the original filters. Compiling only the primary image gave 1.622 vs
1.607 s for both.

Two ART runtime trials against 169d72c10 retained the default build.
Each used six alternating pairs after warm-up. Inlining ARM64 LSE
atomics measured 1.600 vs 1.602 s, with two [delayed Home binds](https://github.com/hahnlee/aim/issues/3286)
in the control. Raising file read-ahead from 128 KiB to 2 MiB measured
1.598 vs 1.595 s. Separate Zygote and SystemServer main-thread traces
showed 231 vs 2,786 `MADV_WILLNEED` calls for about 344 MiB in both
builds. Combined syscall time stayed at 9.8 ms. One candidate logged
a [GMS unstable abort](https://github.com/hahnlee/aim/issues/3287).

### From package readiness to ActivityManager readiness

On d5b6098f6 the SystemServer main thread spent 88–90 ms of CPU in
Linux syscall dispatch between the two markers. In two instrumented boots
1,113 Binder ioctls took 60–68 ms, including about 6 ms of caller CPU.
Aligning driver sends with the caller's ioctls placed 481 synchronous
transactions in the interval. Of those, 61 idmap verifications took
18 ms and 170 service registrations took 14–20 ms. The transaction
times overlap the ioctls. The main thread also made 104 clones and
spent 37–40 ms in 74 private futex waits just after thread creation.

Hash map iteration skips ranges that have never held a key. In two
diagnostic pairs after warm-up, the 14 BPF_MAP_GET_NEXT_KEY calls on
the main thread took 1.48 and 16.15 ms before, 0.047 and 0.048 ms after.
Each run returned three keys and eleven ENOENTs. Six uninstrumented
alternating pairs on the same disposable DATA file measured 253 vs
251 ms from PMS to AMS (five pairs faster), and 1.637 vs 1.627 s to
boot completion (four faster). Guest-init CPU at 1.6 s was 589 vs
591 ms, rising to 1.640 vs 1.652 s at the 3.45 s sampling cutoff.
One [GMS unstable fault](https://github.com/hahnlee/aim/issues/3258)
followed completion on the new build.

#### Native thread policy inheritance

On 2026-12-18 six alternating pairs used clones of one stopped DATA seed
against 66727f210. Inheriting the creator's published constraints instead
of refreshing every thread at pthread startup reduced PMS-to-AMS time
by 23.5 ms and full boot by 50.6 ms (median paired differences).
Other phases varied, including Zygote launch and Home startup.
[Guest-init CPU](https://github.com/hahnlee/aim/issues/3248) sampled
near boot completion was 593 vs 592 ms. At 3.45 s it was 1307 vs 1365 ms.
From 900 ms after completion to the cutoff it was 298 vs 354 ms. This
last window varies with boot duration. Child CPU is excluded.

Thread creation holds one shared policy lock across all mounted cgroup
hierarchies, retaining each hierarchy's state and fragment locks.
When computing [host policy](https://github.com/hahnlee/aim/issues/3247),
each thread's owner is checked once and the group paths are borrowed
from the membership snapshots. Two instrumented boots per build measured
median policy computation at 366–369 vs 421–513 µs per refresh.

Two series of eight alternating pairs used clones of one stopped DATA
image. Against the existing linux-run, median PMS-to-AMS time fell
from 301.5 to 295.5 ms (six pairs faster). Boot took 2.045 vs 2.022 s.
Rebuilding both sides with the same host/linux-run command gave 300 vs
306.5 ms (all eight faster) and boot took 2.055 vs 2.089 s (six faster).
[Guest-init CPU](https://github.com/hahnlee/aim/issues/3248) through
3.45 s rose from 1500 to 1565 ms and from 1483 to 1540 ms respectively.
This excludes child processes and includes work after boot completion.

#### Thread ID allocation

A process claims a free thread ID slot in the shared table with one
compare-and-swap. Only taking over a dead owner's slot holds the file
lock. In alternating guest runs a pthread create and join took 90 vs
141 µs (62 vs 83 µs CPU), and 46 vs 87 µs per thread with four
threads creating at once. Six alternating fresh boots took 1517 vs
1528 ms, no measurable change.

[Thread inheritance](../cgroups.md) reuses mappings of the base membership.
In a standalone release probe alternating across four stopped hierarchy
files, 2,000 locked lookups for the same unlisted creator took 17.08 vs
12.85 ms of process CPU (12 of 12 pairs faster). This excludes fragment
updates. Mapping on each lookup had slowed three of four earlier boots.

Against 29cf97a4f, eight alternating pairs measured 1.876 vs 1.871 s
(five faster), including one [secondary fork fallback](https://github.com/hahnlee/aim/issues/3175).
Guest-init CPU through 3.45 s rose from 1,571 to 1,617 ms. Through estimated
boot completion it was 693 vs 696 ms and in the following 900 ms it was
448 vs 446 ms. The remaining interval measured 432 vs 474 ms, higher in
four pairs. Neither a boot speedup nor an overall CPU saving is established.

On an immediate reboot of fresh data, provider installation
to `StartDropBoxManager` took 22 ms with no [SettingsState errors](https://github.com/hahnlee/aim/issues/3185).
After Google Play services populated DeviceConfig, the next boot took
49 ms in that interval. The original SettingsProvider checked undotted
keys as aconfig overrides and logged the same 1,914 names as an older
stopped clone. Three sampled DeviceConfig values survived reboot. The
interval includes parsing and other provider work, so it cannot isolate
logging cost. Use event differences because the
[clock origin](https://github.com/hahnlee/aim/issues/3173) is the Mac's boot.

In a separate diagnostic boot, the SystemServer main thread logged
234 ms between `StartPackageManagerService` and `DexUseManagerLocal`.
PackageManager reported 151 ms for the [system scan](https://github.com/hahnlee/aim/issues/3176)
(283 packages, cached counter 286) and 1 ms for three data packages.

Three diagnostic stopped-clone boots sampled Darwin thread CPU against
Android event timestamps. During the 152–157 ms system scan, the main
thread used about 124–131 ms of CPU and four package parsers used about
80 ms combined, overlapping the main thread. During 238–326 ms of Zygote
preload, its main thread used about 148–164 ms. These samples include
profiling overhead.

## From AMS readiness to Home creation

SystemServer waits for WebView preparation before phase 600. A worker
maps the Trichrome APK and pins 20 MiB. For unwired ranges of at least
16 MiB, the caller and one scoped worker now run Darwin `mlock` on
disjoint page ranges. Both must finish before returning. If one fails,
the other half is unwired. The guest limit check still covers the whole
request. In separate diagnostic runs, median time inside the pin fell
from 15.4 ms (six boots) to 7.7 ms (four boots).

In eight alternating pairs against ec793fb82, median time from AMS
readiness to Home creation fell from 107 to 102 ms (five pairs faster).
Repeat boot medians were 2.174 and 2.155 s. Other intervals also varied.

During user 0 startup, Android 16 compares the stored role package hash
with current package state before granting default roles. In six
[diagnostic boots](https://github.com/hahnlee/aim/issues/3221) where
the main thread waited, the role controller thread used 16–18 ms of
CPU by the time it signalled the foreground thread. The latter read
the event within 0.08 ms of the write and woke the main thread.

On 65240fc9d, two clones of one stopped guest saved
[different role hashes](https://github.com/hahnlee/aim/issues/3224).
Replaying Android 16's `RoleServicePlatformHelperImpl` over 286 packages
reproduced both. Only the Google app's `EnterOpaActivityFromDeeplink`
changed between enabled and disabled. Both states gave a 0–1 ms
RoleService interval in four repeat boots each.

PackageManager can defer a restrictions write past the permission
module's role update. [Resident stop](../aimctl.md#the-resident-guest)
now asks PackageManager to flush user 0 before stopping guest-init.
A role update can also lag the package change, so the next boot can
still grant roles. Compare the interval on clones of one stopped guest.
Missing markers leave the interval unknown. In four pairs, disabling
Clock survived all four restarts with the flush and none on b6e95510a.
The role interval still took 23–29 ms in two of the four flush runs.

Android 16 waits for `PermissionMonitor.startMonitoring()` on the
[ConnectivityService thread](https://github.com/hahnlee/aim/issues/3223).
In three diagnostic repeat boots per build, its worker used a median
6.53 ms of CPU on c9d773dcf and 5.69 ms with borrowed BPF descriptors,
from reading the looper event to signalling SystemServer. During the
main thread wait, all six runs made 336 successful map updates and 99
deletes returning `ENOENT`. Median elapsed time in these calls fell
from 1.54 to 0.36 ms. Five Binder ioctls took 0.12–0.23 ms in total.
Median main thread wait fell from 6.39 to 4.92 ms. An earlier prototype
recorded a [GMS unstable crash](https://github.com/hahnlee/aim/issues/3229)
after screen enable.

## Boot timeline (2026-09-30)

One disposable data directory, first and second boot, host load about 9
on the M2 Pro (docs/system-services.md, "Shrinking SystemServer", has
the SystemServer detail): `boot_progress_start` 4.5 and 7.1 s,
`system_run` 6.8 and 9.2 s, `pms_ready` 12.0 and 10.2 s, `ams_ready`
15.5 and 11.0 s, `enable_screen` 16.2 and 11.5 s, `sys.boot_completed`
16.6 and 11.8 s. SystemServer's services take about 0.7 s of a second
boot; the shell (the launcher's first draw, then SystemUI's keyguard
and wallpaper) holds boot completion for 0.67 s after home starts.

guest-init's report breaks the time before zygote down: each command
carries the time it ran, and its `timeline:` lines give the preparation
steps (runtime layout, property areas, scripts, binder host), the data
image's attach and mount, every wait of init's queue with its length,
and every property a service sets, since guest-init started (also
`ro.boottime.*`'s epoch). The data image attaches on a thread while the
boot prepares its runtime directory, property areas, APEX list and init's
scripts and starts early services. Six alternating disposable
app-host boots (host load 17-45, 2026-11-11): the attach ends at
0.31-0.52 s and the boot is prepared at 0.35-0.57 s, against 0.55-0.73 s
when the preparation waited for the attach first; second boots reached
`sys.boot_completed` 0.16-0.61 s sooner. aimctl starts guest-init beside
aim-display instead of after its socket appears (about 0.1 s); guest-init
waits for the socket before the binder host and native services, and
logd and keystore2 start about 0.05 s sooner (2026-11-11). `start zygote` runs about 2.1 s
after guest-init starts on a second boot and 2.4 s on a first (host load
5), and `boot_progress_start` about 0.75 s later. Until user 0's CE
unlock and the removal of the previous boot's `/data/per_boot`, a key
some policy names is absent, so path walks ask the fscrypt owner whether
a directory is locked; they now skip the read-only image root's tree on
its own volume (a read-only bind of data still asks) and ask only down
to the first encrypted directory whose key is present (ADR 0016). The
package boot's app-data passes before the unlock, whose installd calls
walk `/data/user_de/0/...`, take 20-30% less (deferred 217 packages
0.19 s against 0.24-0.28 s warm); in three alternating rounds second
boots reached `sys.boot_completed` 0.16-0.48 s sooner (host load 5-10,
2026-11-11). Linkerconfig runs for both `perform_apex_config --bootstrap` and
post-fs-data's full APEX activation, as pinned init does. The native bootstrap
and default mount owners select different APEX inventories; skipping the
second helper left the default configuration at its one-byte placeholder in
the failed `7f837348` boot (#1245, related to #1228). The owner regression now requires both
helper invocations and propagates a failed second helper. A fresh boot has
not yet verified the correction. A first boot
clones the image from the template of the `userdata/template` node
(docs/first-boot.md). Native init now uses `aim.<derived sha256>` as the
build incremental and recomposes its build fingerprint (#575); identical
content retains its fingerprint, and a changed overlay changes PMS's upgrade
input. An existing-data upgrade (data from the previous image, booted with a
changed overlay) completes in 15 s, delivers `PRE_BOOT_COMPLETED` and attaches
the system process once, with the native permission boot's update rules (#2282;
2026-10-28).
The template's attach ends at 0.41-0.53 s and the mount waits
0-0.07 s (host load 12-14; creating the image held the mount up by
0.6 s before, #563). The template build boot puts its display socket in
a short temporary directory so a long worktree path fits Darwin's Unix
socket limit; the directory is removed when the boot stops. From the
template's PackageManager and permission state (docs/first-boot.md),
PackageManager takes 0.57 s from
`pms_start` to `pms_ready` (3.90 s on an original first boot: the scan,
the stubs' decompression) and 0.47 s to `ams_ready` (2.64 s: boot
dexopt), and `sys.boot_completed` comes at 4.9 s (10.6 s without the
template; host load 9-18, 2026-10-01). Those times had the parser cache
in the template; it depends on the device's locale and is no longer
shipped (#722), so the scan parses every package: 0.63-1.03 s against
0.42-0.48 s on a repeat boot, `pms_start` to `pms_ready` 0.85-1.35 s
(host load 8-14, 2026-10-02).

On 2026-12-14, guest-init started Mac sensor and camera discovery
during runtime setup and read display density on the main thread before
joining the worker. Across eight pairs vs fd917e93b, median property
setup fell from 90 to 49 ms. Data attachment ran concurrently (337 vs
306 ms), leaving 34 vs 42 ms of init wait. Zygote started at 901 vs
884 ms, faster in four pairs. Guest-init CPU rose from 823 to 841 ms
through boot and fell from 1485 to 1475 ms over the first 3.45 s.

In five diagnostic repeats on ae025136b, 18 synchronous programs took
a combined 72 ms from linux-run main to their first guest syscall.
The five vdc processes spent 38 ms in ioctl. The first host-to-guest lookup builds a view of the
visible mounts. Darwin's `getattrlist` now confirms an exact full path
in one call. Aliases and incomplete replies still use `realpath`.
Across four diagnostic boots per build, checking 1,017 mount paths
in those 18 processes took 1.98 vs 15.89 ms on 2c458509e (median
summed wall time, included in the waits above).

The loader reads the program header table at `e_phoff`. Translation
can move it past the original image. For the translated `linker64`
this cuts header reads from 2,261,672 to 680 bytes per load. Across
18 pre-Zygote programs, median total header time fell from 6.40 to
0.15 ms and loading including stack setup from 17.31 to 10.50 ms
(four instrumented repeat boots per build, 2026-12-14).

Guest-init prepares one unassigned `aim-lock-holder` while DATA attaches.
The first admitted lock client claims it. Subsequent holders start on
demand, including for fork children. Starting a holder synchronously for
every init launch delayed Zygote by 0.25–0.35 s on a warm boot (2026-11-11).

## Early service waits

After system aconfig setup, [mainline flag initialization](https://github.com/hahnlee/aim/issues/529)
now runs alongside [SDK derivation](https://github.com/hahnlee/aim/issues/3231)
and `init_user0`.
A separate path trace showed mainline flag storage
under `/metadata/aconfig` and vold preparing user storage under `/data`.
The mainline socket service still starts after the flag writer exits.

Six alternating pairs against 4a4bbd3d4 used separate image copies
and clones of each build's stopped data seed. From the start of
mainline initialization, median time to BPF launch fell from 123 to
82 ms and to Zygote from 331 to 289 ms, both faster in all six pairs.
The individual operations took slightly longer (75 to 80 ms for flags
and 44 to 46 ms for vdc). Zygote started at 829 vs 871 ms. Median boot
fell from 2.301 to 2.283 s, with four pairs faster. Guest-init
CPU through 3.45 s fell from 1396 to 1368 ms, excluding child processes.

Classpath generation and `art_boot` start right after APEX configuration,
and odsign as soon as both exit, beside the flag writers, media setup and
`init_user0` instead of after them. In eight alternating pairs of fresh boots
odsign started at 322 instead of 402 ms and init had its key at 491 instead of
540 ms, though it took longer to make beside that work. Zygote started at 497
instead of 547 ms, and boot completed in 1539 (1514–1788) instead of 1594 ms
(1546–1690) at the median.

Guest-init's kqueue watcher flags SIGCHLD before waking the boot loop.
The loop checks restart deadlines on every step, but scans child PIDs
only on notification or at the 100 ms safety poll. The synchronous
linkerconfig wait uses bounded kqueue waits, falls back to polling if
registration fails, and preserves all
[other exits in the same batch](https://github.com/hahnlee/aim/issues/3206).
A separate trial with a 10 ms interruptible helper wait and a wake
channel measured 2.341 s vs 2.281 s across eight alternating pairs.
With only the atomic wake hint, guest-init CPU over the first 3.45 s
fell from 1758 to 1750 ms vs ee69e47d4 (seven of eight pairs faster).
This includes native services in guest-init and excludes child processes.

Guest-init reuses up to four idle fs-verity admission workers. Every
connection authenticates separately. A busy worker cannot queue another
request behind a held mapping or fork. Across eight alternating native
pairs, 128 admission, publication and unmap cycles took 6.59 vs 9.43 ms
and 6.30 vs 9.49 ms of process CPU on c57eb053a (seven pairs faster).
In eight repeat boot pairs, Zygote preload stayed near 229 ms and the
median paired change from Zygote start to boot completion was −3 ms.
Before PackageManager starts, SystemServer also reads
[smaps](files.md#referenced-pages) on its main thread.

With the loader starting as soon as the full APEX override is installed,
median time from configuration completion to Zygote fell from 260 to
214 ms against 443bf21c1. BPF publication itself took 152 vs 158 ms
and the interval to odsign start grew from 103 to 111 ms. Each image
used clones of its own stopped DATA seed (ten runs each, 2026-12-18).

An earlier init script started the BPF loader after user 0 DE setup,
restorecon and APEX readiness. In eight alternating pairs vs 420e737de
(2026-12-14), each image used clones of its own first boot from empty
data. The loader took 125 vs 102 ms and odsign key waits took 73 vs
57 ms. Both BPF publication and successful exit preceded the network
barrier in all candidates, leaving zero blocked time vs 102 ms. From
`init_user0` exit to netd start took 136 vs 211 ms. Median Zygote
start was 855 vs 939 ms. Guest-init CPU through boot was 827 vs
847 ms, with no consistent change over a fixed 3.45 s window.

The original BPF loaders run in sequence. In one diagnostic boot,
`netbpfload` made 100,140 held 4 KiB reads at just 356 distinct
(inode, offset) pairs. Bionic stdio discards buffered input on each
successful seek, even for nearby offsets.

While a process has one thread and a read-only file description is
unshared, the layer holds its offset (#3033). For immutable image files
up to 1 MiB, a 4 KiB read behind the previous read end can establish a
private Darwin mapping. Sequential scans avoid the setup. Scalar reads
up to 4 KiB can then copy from the mapping without a host fd pin. Guest
memory checks still apply. A cached read splits at the destination's
16 KiB page boundary. Each part uses a fault-contained copy, avoiding
a Darwin VM region walk. A fault on the second page advances the offset
only by the bytes copied. A miss or initial fault falls back to pinned
I/O. Sharing the descriptor, fork or close drops the mapping.

In a diagnostic boot on a2d293485, 94,881 `netbpfload` 4 KiB reads took 6.3 ms
inside the syscall handlers when each fit in one page. When 49,130
crossed a page boundary in a second boot, those alone took 24.3 ms.
Replaying the 49,129 `netd.o` offsets with two seeks and one read each
on the M6 took 6.2–6.6 ms of median guest CPU vs 26.9–28.1 ms across
three crossing buffer positions (12 alternating pairs each). Page-aligned
buffers took 5.97 ms in both builds.

The five [`vdc` commands](https://github.com/hahnlee/aim/issues/3067)
reached vold threads within 8 µs in a Binder trace. Keystore2 maintenance
took 17.4 of 17.6 ms inside `earlyBootEnded`. Its first POSIX lock took
6.5 ms in a separate trace. The holder now sends its Mach command port to
the controller on startup, with both processes authenticated, replacing
5 ms lookup polling. In eight alternating pairs of stopped clones, median
init wait for `earlyBootEnded` fell from 26.3 to 20.9 ms. Overall boot
was effectively flat (2.597 vs 2.593 s). The [`init_user0` helper](https://github.com/hahnlee/aim/issues/3182)
accounted for 10.6 ms in `wait4` in the syscall trace.

On 2f794ca4b the five vdc waits totaled 114.2 ms in one traced boot.
Synchronous IVold calls accounted for 46.5 ms, including 28.3 ms for
init_user0. The remainder includes loading, service discovery and exit.
Skipping repeated inherited descriptor adoption did not reduce the waits
in four alternating pairs (112.5 vs 114.7 ms median, three slower).
The experiment was reverted.

In two diagnostic boots on 600f487d4,
[mainline aconfigd](https://github.com/hahnlee/aim/issues/3065) spent
24–32 ms in 332 opens. Path walks took 1.7–2.5 ms and applying guest
attributes for access checks took 0.8–1.1 ms. Two separate traces
attributed 8.7–10.0 ms to regular file admission and 2.5 ms to
translation checks after open.

For regular files, `O_CREAT` uses the permission check's lookup under
the directory lock to distinguish existing files from missing ones.
A new file inherits its group and encryption policy from the checked
parent. Writable DATA descriptions retain their writer lease through
truncation and allocation. Read-only `O_TRUNC` takes a temporary lease.
The fs-verity store reuses the type check's stat on the same borrowed
descriptor to identify the inode. Writer admission rechecks identity.

The native fs-verity owner retains pipe readers and drains kqueue EOF
events before each claim or import. Writer imports must match both the
kernel pipe identity and the full inode identity. An unavailable configured
owner fails admission. Standalone stores without an owner use separate
writer and denial lock ranges in one file per device.
The shared lease table uses a 62-bit inode hash and two tag bits
to separate offsets, admission and enable operations. Enable can outlive
admission and excludes competing builds without waiting for them.

With verity enabled, 180 guest open/close cycles took 16.35 vs 19.23 ms
for creation, 11.03 vs 13.83 ms for `O_CREAT | O_TRUNC` on existing
files and 6.13 vs 6.73 ms for reads. The first two improved in all 36
pairs and the last in 35. An earlier 32-shard trial slowed all three boots.

The fs-verity store encodes the 36-byte inode binding as 72 lowercase
hex digits in a fixed buffer for both lookup and publication. In 12
alternating pairs on the M6, constructing 50,000 proof paths took
3.71 vs 46.21 ms on d72f0bd4f. Including `symlink_metadata` on missing
proofs took 27.73 vs 71.48 ms. Both improved in every pair. In two
diagnostic boots per build, the 96 mainline aconfigd copy reads spent
0.25–0.31 vs 0.36–0.56 ms looking up proofs, including EOF probes.

Implicit-offset copies into the runtime's own buffer skip guest memory
validation while retaining descriptor and fs-verity checks. A
[read-only destination](https://github.com/hahnlee/aim/issues/3209)
can still advance the input offset on failure.

For a nonempty DATA file of at most one Darwin page (16 KiB) opened
read-only without truncation, `F_RDADVISE` requests asynchronous
read-ahead during open. It does not move the file offset or supply
bytes to the guest. In two diagnostic boots per build, the 48 mainline
aconfigd copies spent 0.58–0.65 ms in host `readv` vs 5.32–5.70 ms
on b0641bb2f, excluding EOF probes. In four further alternating pairs,
median `copy_file_range` time fell from 6.22 to 2.33 ms but `openat`
rose from 23.54 to 27.30 ms. Their sum improved in only two pairs
(30.16 vs 29.63 ms). One instrumented clone hit the
[normal detach deadline](https://github.com/hahnlee/aim/issues/3210)
after capture.

The 144 `chmod`/`chown` operations on pins take about 0.017 s (#3007).
A pin is an empty file of its own, as bpffs gives each pin its own
inode, instead of a hard link to its object: a clone of the object's
template, which names it in a host attribute the guest cannot set, made
whole in one call for about a third of a link's cost on the Mac. The bpffs
area makes no other files and opens a pin as no file; no link or rename
moves a pin out of it or gives an object fd a name, and no
`/proc/self/fd` link reopens an object (ENXIO). BPF_OBJ_GET checks its
flags and the caller's access to the pin, a frozen map changes through no
fd, and a map is mapped only when its header lays its elements out inside
its file (#418, #561).

## Service launch

In six balanced blocks of three boots (2026-12-12), moving launcher and
cgroup planning before the data mount wait did not reduce the median
gap from attachment to SetupCgroups (15.0 to 17.3 ms). Passing the host
translation cache directory to linux-run reduced the sum of 16 short
service waits before zygote in five blocks (262.3 to 248.6 ms). These
are init's service waits excluding bpfloader and mainline_aconfigd_init.
In 100 alternating pairs of toybox true launches, the explicit cache
path was faster 73 times (median paired difference −1.88 ms).

Four further pairs compared the final build with its predecessor. All
eight reached boot completion and launched Settings. The 16 waits fell
from 265.0 to 254.3 ms at the median but only two pairs improved.
Guest-init trace start to completion fell from 2.740 to 2.614 s, faster
in all four pairs (median paired difference −44 ms). Attachment and
post-zygote timing also varied. The cache alone cannot explain the gap.

## CPU count

Bionic's `get_nprocs_conf` uses the [CPU topology query](../host-call.md#cpu-topology).
A diagnostic repeat boot recorded 149 opens of the possible CPU list
and six of the online list in the first six seconds. These counts include
direct readers. Four alternating pairs measured guest process CPU for
1,000 calls at 57.80 vs 12.16 ms (median of five batches per boot, then
median across boots). The default mount vs a cloned candidate measured
2.396 vs 2.431 s to boot completion.

With both images on separate cloned mounts and no microbenchmark, six
alternating pairs measured 2.450 vs 2.423 s. Four pairs favored the
candidate. Median time to Zygote start also moved from 988 to 964 ms.
The CPU saving is reproducible, but boot timing varied across runs.

For `get_nprocs`, four further alternating pairs used cloned mounts
and the same stopped data snapshot. After one warm-up boot per image,
median guest process CPU per 1,000 calls fell from 55.01 to 13.51 ms,
lower in every pair. Each probe checked the count against the online
sysfs range. Median boot took 2.454 vs 2.461 s, faster in two pairs.
The previous runtime returned ENOSYS for the new function and the new
libc obtained the same count by reading sysfs.
