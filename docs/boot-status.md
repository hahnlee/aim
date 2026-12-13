# Boot status

The default image boots Android 16 through the original SystemServer,
reaches `sys.boot_completed=1` and launches Settings. The separate
[app host](app-host.md) starts apps without SystemServer. Its results are
recorded [separately](boot-status/app-startup.md).

## Latest check · 2026-12-13

The default [Runtime APEX libc](boot-status/timeline.md#path-lookup)
is built on macOS. The [CPU count queries](boot-status/timeline.md#cpu-count)
reduced process CPU per 1,000 calls by 79% for `get_nprocs_conf` and
75% for `get_nprocs`. Boot times varied.
One boot from a [matching template](first-boot.md#image-changes-and-existing-data)
took 2.890 s. Settings, Clock, Contacts, Files and Calendar all rendered.
The known [Dialer crash](https://github.com/hahnlee/aim/issues/1919)
recurred. A [GMS unstable abort](https://github.com/hahnlee/aim/issues/3199)
did not recur in four further fresh-data boots.

A signed rebuild retained [Bluetooth permission](bluetooth.md#permission).
Full AIM boots use native aim-logd. Use `aimctl start --android-logd`
for the original service. See [limits and tests](boot-status/timeline.md#native-logging)
and [log reception](boot-status/timeline.md#log-reception)
for [log drops](https://github.com/hahnlee/aim/issues/3108) and
[launch variation](https://github.com/hahnlee/aim/issues/3109).

All builds use [native fork](fork.md#android-zygote-study) for eligible
headless and GPU proxy clients, including callers with interval timers,
input monitoring or standalone PTYs. Standard boots and template creation
use the [GPU daemon](../tools/gpu-study/README.md). Direct Metal still
needs spawn. [Pidfd waits](https://github.com/hahnlee/aim/issues/3166)
no longer force artd to spawn during first-boot dexopt.
[Zygote retains shared mappings](https://github.com/hahnlee/aim/issues/3198)
across fork after memfd cleanup removes their backing names.
Two isolated template builds and three boots from their output recorded
522 native forks without fallback. After [reusing writer leases](boot-status/timeline.md#early-service-waits),
four stopped clones reached `sys.boot_completed` in 2.551–2.666 s
(median 2.596 s). An [intermittent secondary spawn](https://github.com/hahnlee/aim/issues/3175)
remains under investigation.
[Post-OTA data](https://github.com/hahnlee/aim/issues/3158) can trigger additional dexopt work.
[Child waits](https://github.com/hahnlee/aim/issues/3167) can pause for
fork. A missing peer acknowledgement still triggers spawn.
[Inherited epolls](fork.md#shared-file-tables) wake on peer pipe
readiness without periodic requests. [Inotify](boot-status/runtime.md)
propagates O_ASYNC enabled after fork. An idle O_ASYNC watcher and
CLONE_UNTRACED no longer force spawn.

The [renderer](../tools/gpu-study/README.md#renderer-coverage) handles
client-side multi-draw indices and transfers over 64 MiB. Its build checks
922 proxy exports, 7 Android paths and 6 non-Metal entries.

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

For repeat boots, finish any image update and stop cleanly before
cloning disposable data. Restoring an older clone repeats the upgrade. [First boot](first-boot.md)
and [repeat boot measurements](perf-baseline.md) cover different workloads.

## Boot trace

Run `tools/boot-trace.py "$data"` before the next boot overwrites the trace.
Use `--timeline` for individual events or `--to init.svc.zygote=running` for
the early critical path. Pass `--logcat FILE` with `aimctl logs -b all -v monotonic`
output captured during that boot for framework phases and upgrade warnings.
Logs can roll over, so missing markers do not establish a warm boot.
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
| Performance | [Boot timeline](boot-status/timeline.md) · [CPU, memory and first boot](boot-status/performance.md) |
| Runtime | [ART, signals, descriptors and storage](boot-status/runtime.md) · [Guest startup and shutdown](boot-status/running.md#how-to-reproduce) |
| System services | [Native services](boot-status/services.md) · [PackageManager evidence by topic](boot-status/packages.md) |
| App host | [Startup and package readiness](boot-status/app-startup.md) · [Framework services](boot-status/app-host.md) |
| Desktop | [Windows and tasks](boot-status/windows.md) · [Pointer, scrolling and shortcuts](boot-status/input.md) |
| Device | [Network, memory pressure, Mac settings and disk images](boot-status/device.md) |

Keep the current result and its test conditions here. Update the relevant
detail page with each boot change, replacing superseded facts. Track open
work in [GitHub issues](https://github.com/hahnlee/aim/issues).
