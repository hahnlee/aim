# Boot status

The default image boots Android 16 through the original SystemServer and
PackageManagerService, reaches `sys.boot_completed=1` and launches Settings.
Device and per-app Mac windows use the same SystemServer boot.

See the [boot flow](boot-flow.md) for the canonical call paths, dependencies
and completion markers.

## Latest check · 2026-12-19

Proc maps and smaps format headers into the final report buffer. Unnamed
regions need no split list. See [memory measurements](boot-status/performance.md#mapping-reports).

[Path lookup](boot-status/files.md#app-data-setup) uses stack storage
for short host paths during lstat. CPU for 296 newfstatat calls fell
by 0.5%. Across 32 traced boots, median first boot was 2.090 vs 1.912 s.
Restart results varied with run order.

[App data setup](boot-status/files.md#app-data-setup) reuses the resolved
parent path after mkdirat when its mapping matches. Creating 130 directories
used 6.8% less thread CPU. In 16 traced boots the install batch latency
was nearly unchanged and median boot time increased.

Chmod and chown reuse the locked
inode identity on pinned descriptors. A batch of
260 metadata records used 1.9% less thread CPU. Boot time did not improve
in 16 Binder-traced runs.

[Ashmem ioctls](boot-status/performance.md#ashmem-control-mapping) reuse
one control mapping per request. Thread CPU for 2,166 repeated pins fell
from 8.40 to 4.18 ms. In 32 boots, median restart time rose from 1.575 to
1.622 s, with most of the difference before the SystemServer start marker.

[File opens](boot-status/files.md#file-opens) now use one mount snapshot
for FUSE and kernel filesystem selection. Isolated lookup CPU fell from
36.7 to 13.3 ns. Full boot results varied by launch mode.

Private expedited [memory barriers](boot-status/performance.md#private-memory-barriers)
can now synchronize with peers waiting in kevent on host-only buffers.
Across 16 serial boots with the same single-buffer read path in both builds,
median guest-init time was 2.069 vs 2.145 s fresh and 1.629 vs 1.664 s on
restart. Median surviving-process CPU seconds were 5.405 vs 5.325 and
4.02 vs 3.97 respectively. The faster barrier did not shorten these boots.

Guest-init queries display density in parallel with runtime and property
area setup. The property preparation interval fell by about 4 ms in
48 alternating headless boots (20 of 24 pairs faster).

Guest-init and Linux processes share the inode metadata generation and
directory creation counters in the runtime kernfs mapping. Inode locks use exact
device and inode keys in that mapping. Waiters reclaim abandoned locks
after checking the Darwin PID and exec generation. Each of 256 buckets
can hold 64 distinct active keys before returning ENOLCK.

Shared timerfd deadlines, asynchronous I/O ownership, epoll groups and
CLONE_FILES membership use anonymous shared memory. Timer updates wake
kqueues over the reverse direction of the readiness socket. Guest-init
no longer creates a scratch directory for descriptor state.

Boot-scoped shared memory holds credentials, process pages, mount
journals, socket identities, fscrypt key membership and eBPF objects
and attachments. Android still sees bpffs pin inodes. Ashmem and dma-buf
descriptors use anonymous shared memory with private metadata outside
the guest mapping range. DATA retains encryption policy and volume secrets.

DATA file offsets, fs-verity admission and enable operations use separate
keys in the shared lease table. Concurrent enable attempts return EBUSY.
The native fs-verity owner issues anonymous pipes for writers and writer
denials. Conflict checks scan only claims for the same inode identity.
Lease pipes carry no data and need no nonblocking setup. The owner checks
pipe identities only on writer import. Final close signals EOF to the owner.
The three fs-verity listeners block on connections and a shared shutdown
socket. Idle SCM channels wait for a full request or EOF. Authentication
and response deadlines are unchanged.

FD-based metadata changes use the inode stat revalidated under the lock
for permission checks. File and directory creation reuse the initial child
stat for mode and policy inheritance, then recheck identity under the lock.
Path operations retain separate symlink handling.

Registered regular files retain their checked type across borrowed I/O.
When pinning these files or Binder sockets, the ABI skips host type and
FUSE marker probes under the FD lifecycle lock. Overlapping BINDER_WRITE_READ
calls on the same process and Binder port can share a private duplicate.
The last caller releases it, even after a concurrent guest close.

In 24 serial headless boots (ABCCBA twice, fresh DATA then restart per
build), all runs reached `sys.boot_completed=1`, verified odsign and detached
DATA. Median guest-init times before shared-memory migration, after migration
and after record-lock optimization were 1.835 / 1.979 / **1.984 s** fresh
and 1.468 / 1.758 / **1.653 s** on restart. At LMKD boot completion the
median CPU seconds of surviving guest-init, linux-run and aim-logd processes
were 5.570 / 5.720 / **5.135** fresh and 4.215 / 4.910 / **4.055** on
restart. These exclude exited processes. All builds used the same GPU daemon.

POSIX lock holders handle [nonblocking requests](boot-status/performance.md#record-locks)
on their receive thread. Conflicting blocking locks retain cancellable workers.

Guest FD enumeration scans only 256-slot chunks touched by publication.
A slot’s current role still controls visibility across close, reuse and fork.

Process record lookups use the PID index. Guest [memory reports](boot-status/files.md#memory-reports)
exclude the runtime's own kernel tables. Binder reads encode reserved
descriptors directly and reuse the request argument for reply copyout.
Each calling thread now retains one request buffer up to 32 KiB.

Private executable mappings read into their fresh writable pages before
rewriting. The loader, archive reader and copied-page refill reuse the
owned output of an exact read. Protected reads authenticate before copyout. See the
[WebView footprint measurement](boot-status/performance.md#private-executable-mappings).

ELF analysis skips four-word groups with no matching instruction family.
The [load-time patcher](boot-status/performance.md#branch-islands) checks
branch reach before creating writable and executable views of a stub island.

DATA writes check the writer lease before charging space and check the
verity proof once after revalidating the pinned inode. Other metadata
mutations retain their own proof checks. Truncation still removes file
capabilities but skips mode publication when no set-ID bits are present.
Across 12 alternating pairs, CPU for 1,000 unprivileged size changes
fell from 28.65 to 15.48 ms.

Single-buffer regular file reads use Darwin read or pread after the
existing offset and verity checks. In 12 alternating pairs of 32,768
cached 4 KiB reads, host thread CPU per call fell from 410 to 372 ns
sequentially and 346 to 307 ns at a fixed offset. In 16 serial boots
against 8ba6793df, median guest-init time was 1.943 vs 1.907 s fresh
and 1.645 vs 1.677 s on restart. Overall boot impact is inconclusive.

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
