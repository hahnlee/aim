# Boot status

The default image boots Android 16 through the original SystemServer and
PackageManagerService, reaches `sys.boot_completed=1` and launches Settings.
Device and per-app Mac windows use the same SystemServer boot.

## Latest check · 2026-12-18

Fresh DATA can reuse the template's PMS parser cache for a matching
image, SKU, locale and density. Across three serial headless pairs
(ko-KR, 320 dpi, host caches intact), median first-boot PMS time fell
from 225 to 153 ms and system package scanning from 123 to 60 ms.
Median guest-init to `sys.boot_completed=1` was 1.855 s on first boot
(previously 1.965 s) and 1.510 s on restart (previously 1.522 s).
First boots ranged from 1.839 to 2.073 s. All six verified odsign.
All 286 template parcels matched by hash after each first boot and
each pair returned the same 243 package names and UIDs.

Device and window-mode boots also reached `sys.boot_completed=1` after
standalone App Host removal.
Settings resumed and rendered in both fullscreen and freeform. The
`activity` and `package` services were present and `aim.app_host` was absent.

At ce3c2f03a, six alternating pairs of serial restarts used separate
disposable DATA clones after warm-up. The original SystemServer set `sys.boot_completed=1`
at a median **1.589 s** from guest-init (1.581–1.654 s), versus
1.600 s before reusing canonical mount paths for permission lookups.
Only three pairs improved. Zygote started at 497 ms. Guest-init CPU
through 3.45 s was 1.664 s, excluding children (previously 1.663 s).
One restart logged the known [GMS crash](https://github.com/hahnlee/aim/issues/3258)
after boot. The app run logged
[aconfigd socket failures](https://github.com/hahnlee/aim/issues/3281)
and detached normally.
BPF and odsign verification passed. ActivityManager sometimes dropped
the first [NetworkStack process](https://github.com/hahnlee/aim/issues/3261).

Settings, Clock, Contacts, Files and Calendar rendered.
The subsequent [regular file open change](boot-status/files.md#file-opens)
reduced CPU in isolated tests. Its boot comparison stopped after three
complete pairs, so the median above remains the last full measurement.
[Dialer](https://github.com/hahnlee/aim/issues/1919) still crashed.

Full boots use native [aim-logd](boot-status/logging.md#native-logging).
Use `aimctl start --android-logd` for Android logd.
[Log drops](https://github.com/hahnlee/aim/issues/3108) and
[launch variation](https://github.com/hahnlee/aim/issues/3109) affect measurements.

Eligible headless and [GPU daemon](../tools/gpu-study/README.md) clients
use [native fork](fork.md#android-zygote-study). Direct Metal requires spawn.
A missing peer acknowledgement can also trigger
[spawn fallback](https://github.com/hahnlee/aim/issues/3175).

## How to reproduce

After [building AIM](build.md), run `cargo aim boot` for a device window
or `cargo aim boot --windows` for individual app windows. For a headless
check, use a disposable data directory and the same shell throughout.

```sh
data="$(mktemp -d)/data"
target/release/aimctl --data "$data" start --headless
target/release/aimctl --data "$data" status
```

Once the guest has booted, check the property and time a cold launch.

```sh
target/release/aimctl --data "$data" shell getprop sys.boot_completed
target/release/aimctl --data "$data" shell am start -W -S -n com.android.settings/.homepage.SettingsHomepageActivity
target/release/aimctl --data "$data" stop
```

Finish any [image upgrade](https://github.com/hahnlee/aim/issues/3158)
and stop cleanly before cloning disposable data. [First boot](first-boot.md)
and [repeat boot](perf-baseline.md) measure different workloads.

## Boot trace

Run `tools/boot-trace.py "$data"` before the next boot overwrites the trace.
Use `--timeline` for individual events or `--to init.svc.zygote=running` for
the early critical path. Pass `--logcat FILE` with `aimctl logs -b all -v monotonic`
output captured during that boot for Zygote preload, SystemServer phases, the
[user 0 role interval](boot-status/timeline.md#from-ams-readiness-to-home-creation)
and upgrade warnings. Check the role interval on each run. A later
`roles.xml` can reflect changes since user start. Missing markers
do not establish a warm boot.
See [trace format and examples](boot-status/running.md#boot-trace).

## Debugging

While the guest runs, use `target/release/aimctl --data "$data" logs`.
Service output and crash diagnostics are in `$data.run/logs/`.
See [shell, logcat and UI dumps](boot-status/running.md#debugging).

## Detailed results

Dated measurements apply to the machines, images and boot modes used in
each run. The [architecture decisions](adr/0012-original-android-userspace.md)
describe which Android components run unchanged.

| Area | Evidence |
| --- | --- |
| Boot stages | [Early services and Java](boot-status/early-boot.md) · [Boot completion and app checks](boot-status/acceptance.md) |
| Performance | [Boot timeline](boot-status/timeline.md) · [Files and memory](boot-status/files.md) · [Logging](boot-status/logging.md) · [CPU, memory and first boot](boot-status/performance.md) |
| Runtime | [ART, signals, descriptors and storage](boot-status/runtime.md) · [Guest startup and shutdown](boot-status/running.md#how-to-reproduce) |
| System services | [Native services](boot-status/services.md) · [PackageManager evidence by topic](boot-status/packages.md) |
| Desktop | [Windows and tasks](windows.md) · [Pointer, scrolling and shortcuts](boot-status/input.md) |
| Device | [Network, memory pressure, Mac settings and disk images](boot-status/device.md) |

Keep the current result and its test conditions here. Update the relevant
detail page with each boot change, replacing superseded facts. Track open
work in [GitHub issues](https://github.com/hahnlee/aim/issues).
