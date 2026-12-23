# Boot status

The default image boots Android 16 through the original SystemServer and
PackageManagerService, reaches `sys.boot_completed=1` and launches Settings.
Device and per-app Mac windows use the same SystemServer boot.

See the [boot flow](boot-flow.md) for the canonical call paths, dependencies
and completion markers.

## Latest check · 2026-12-19

First boots and restarts of disposable data reach `sys.boot_completed=1` in
about 1.5 and 1.3 s after guest-init starts, headless
([conditions](boot-status/device.md#memory-pressure-2026-09-29-277), medians
of eight). 271 binder services register. Installing, updating and
removing an app persists across a restart, and stopping leaves no process
behind. Settings, Clock, Contacts, Files and Calendar rendered in earlier
checks. CTS was not run on this build.

Known problems:

- ActivityManager can drop the first [NetworkStack process](https://github.com/hahnlee/aim/issues/3261).
- [Log drops](https://github.com/hahnlee/aim/issues/3108) and
  [launch variation](https://github.com/hahnlee/aim/issues/415) affect measurements.
- A missing peer acknowledgement can turn a native fork into a
  [spawn fallback](https://github.com/hahnlee/aim/issues/3175).

## How the runtime works now

**Boot.** Guest-init runs the original rc scripts with a native action queue
([boot flow](boot-flow.md)). It attaches DATA, reads APEX metadata, discovers
sensors and cameras and queries the display density in parallel, starts the
GPU daemon after publishing properties, and prelaunches one POSIX lock
holder. A first boot starts from a [template](first-boot.md) whose files it
moves in after user 0's storage exists. Native reboot re-execs guest-init
with the same PID; its namespace watcher releases the old table on exec or
exit. The image runs stock odsign with serial key setup and ART checking.

**Shared state.** What a kernel would hold for all processes is in per-boot
shared memory: credentials, process pages, mount journals, socket
identities, fscrypt key membership, eBPF objects, cgroup membership, inode
metadata for the read-only image, inode locks, timerfd deadlines and epoll
groups. A process that dies holding a lock is detected by its PID and exec
generation. DATA keeps its ownership and encryption policy in APFS xattrs
([ownership](guest-init-contract.md#6-inode-ownership-and-the-shared-fallback-table)).
Mount changes replace the path map atomically, and readers keep their
snapshot.

**Files.** As in the original fstab, only `/data` has fs-verity and file
encryption; [/metadata and /cache](boot-status/files.md#volumes-beside-data)
are separate filesystems on the same host volume. Writers of regular files
hold an anonymous pipe of the native fs-verity owner, which enable operations
check; its close is the release. Path walks, opens and app data setup are in
[files](boot-status/files.md).

**Memory.** Ashmem, dma-buf and memfd descriptors are anonymous shared memory
with their metadata outside the guest mapping. Each memfd inode owns its Mach
entries, so the GPU daemon and the display map the same pages; shrink clears
discarded bytes, and shared pages past EOF raise SIGBUS until regrowth.
Arm64 syscalls strip pointer tags as the
[tagged address ABI](https://www.kernel.org/doc/html/latest/arch/arm64/tagged-pointers.html)
says, and `PR_SET_TAGGED_ADDR_CTRL` survives clone and fork and resets on
exec. MTE is not supported. Signal frames expose the virtual x18 shadow stack
cursor; [raw x18 use](adr/0012-original-android-userspace.md#platform-probes)
still depends on Darwin.

**Processes.** Eligible headless and [GPU daemon](../tools/gpu-study/README.md)
clients use [native fork](fork.md#android-zygote-study); direct Metal requires
a spawned child. Binder threads share the
[open file's Mach port](binder-driver.md#driverprocess-path) and send their tid
with each ioctl.

**Logging.** Full boots use native [aim-logd](boot-status/logging.md#native-logging).
Use `aimctl start --android-logd` for Android's logd.

[App heap limits](boot-status/performance.md#app-heap-limits) follow the Mac's
memory.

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

Finish any image upgrade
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
| Boot stages | [Early services and Java](boot-status/early-boot.md) · [Device and app checks](boot-status/acceptance.md) |
| Performance | [Boot timeline](boot-status/timeline.md) · [Files and memory](boot-status/files.md) · [Logging](boot-status/logging.md) · [CPU, memory and first boot](boot-status/performance.md) |
| Runtime | [ART, signals, descriptors and storage](boot-status/runtime.md) · [Guest startup and shutdown](boot-status/running.md#how-to-reproduce) |
| System services | [Native services](boot-status/services.md) |
| Desktop | [Windows and tasks](windows.md) · [Pointer, scrolling and shortcuts](boot-status/input.md) |
| Device | [Network, memory pressure, Mac settings and disk images](boot-status/device.md) |

Keep the current result and its test conditions here. Update the relevant
detail page with each boot change, replacing superseded facts. Track open
work in [GitHub issues](https://github.com/hahnlee/aim/issues).
