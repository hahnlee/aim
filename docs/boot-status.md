# Boot status

The default image boots Android 16 through the original SystemServer and
PackageManagerService, reaches `sys.boot_completed=1` and launches Settings.
Device and per-app Mac windows use the same SystemServer boot.

## Latest check · 2026-12-18

Guest-init and Linux processes share the inode metadata generation and
directory creation counters in the runtime kernfs mapping. Inode locks use exact
device and inode keys in that mapping. Waiters reclaim abandoned locks
after checking the Darwin PID and exec generation. Each of 256 buckets
can hold 64 distinct active keys before returning ENOLCK.

DATA file offsets, fs-verity admission and enable operations use separate
keys in the shared lease table. Concurrent enable attempts return EBUSY.
The native fs-verity owner issues anonymous pipes for writers and writer
denials. Conflict checks scan only claims for the same inode identity.
The owner checks kernel pipe identities only on writer import. The last
close across FD transfers signals EOF to the owner.

FD-based metadata changes use the inode stat revalidated under the lock
for permission checks. File and directory creation reuse the initial child
stat for mode and policy inheritance, then recheck identity under the lock.
Path operations retain separate symlink handling.

Registered regular files retain their checked type across borrowed I/O.
When pinning these files or Binder sockets, the ABI skips host type and
FUSE marker probes under the FD lifecycle lock. Overlapping BINDER_WRITE_READ
calls on the same process and Binder port can share a private duplicate.
The last caller releases it, even after a concurrent guest close.

With daemon memfds and native graphics imports, 16 serial headless boots
reached `sys.boot_completed=1`, verified odsign and detached DATA. Against
70ca4e156 with the same GPU bundle (ABBA twice, four runs per condition),
median guest-init time fell from 1.857 to **1.805 s** on fresh DATA and
from 1.517 to **1.497 s** on restart. Fresh DATA varied from 1.772 to
2.091 s with the change. Median CPU time of surviving guest-init, linux-run
and aim-logd processes at the LMKD boot-complete notification was 5.91 to
5.66 CPU seconds fresh and 4.79 to 4.49 on restart.

[Kernel controls](boot-status/files.md#kernel-file-lookups), cgroup
membership and the memfd seal lock use per-runtime shared memory.
Proc and sysfs snapshots, proc memory offsets, SELinux status and signal
masks use shared objects. Eventfd uses a shared counter and an anonymous pipe for
kqueue notifications. Read notifications start on first observation. Inotify shares a mutation
ring across AIM processes and checks APFS generations.

Each memfd inode owns its 2 MiB Mach entries directly. Shared memory
holds inode metadata, seals and open offsets. A socket endpoint keeps
each description alive across fork, Binder and SCM_RIGHTS. Reopens get
independent offsets. The GPU daemon and display map the same Mach entries
through the endpoint’s guest-init peer. Shrink clears discarded bytes and whole shared pages
past EOF raise SIGBUS until regrowth. Standalone linux-run starts a memfd-only broker on first creation.
It uses the same Mach entries and exits after its parent and the last
transferred description are gone.

With one v2 template, DATA attachment overlaps SKU
discovery. Four alternating fresh pairs with the same template reduced
median init wait from 76.6 to 33.9 ms and boot time from 1877 to 1856 ms.

Early monotonic logcat in two separate fresh/restart pairs put odsign
key setup at 45–46/5–6 ms and subsequent verification and signing at
71–80/46 ms. Staging ART cache-info.xml alone shifted the
second odrefresh run to restart. The trace tool now flags ART cache
removal in odsign logs. Across three odrefresh launches per probe,
native fork launch to child readiness took 1.2–1.9 ms and in-place exec
through the start of descriptor closing took 0.7–1.1 ms. The first ART
version log followed that exec marker by 16–31 ms. ELF interpreter
validation now shares one file size lookup across both bounds checks.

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
