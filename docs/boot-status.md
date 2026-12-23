# Boot status

The default image boots Android 16 through the original SystemServer and
PackageManagerService, reaches `sys.boot_completed=1` and launches Settings.
Device and per-app Mac windows use the same SystemServer boot.

See the [boot flow](boot-flow.md) for the canonical call paths, dependencies
and completion markers.

## Latest check · 2026-12-19

The loader maps argument and environment pages from the shared process
record with explicit Mach sharing. Against 25c6c6f1c, median guest-init
time fell from 2.013 to **1.751 s** with empty DATA and from 1.647 to
**1.428 s** on restart. All 32 pairs improved after warming the host
binaries. On identical DATA clones, 60-second footprint rose by 41 MiB.
See [process record measurements](boot-status/performance.md#process-record-mapping)
and the [earlier CPU and memory comparison](boot-status/performance.md#native-runtime-comparison).

The [ownership fallback table](guest-init-contract.md#6-inode-ownership-and-the-shared-fallback-table)
uses per-boot shared memory. Writers copy the key directly and format
the remaining fields in a 35-byte stack buffer. Readers borrow path keys
from the immutable published records. Writable files retain their APFS xattrs.
Character device lookups format the devfs identity on the stack and reuse
the key when updating ownership.

[App data setup](boot-status/files.md#app-data-setup) reuses resolved
parent buffers for mkdirat and defers guest path copies until fallback.
It uses short stack buffers for lstat and pinned inode
identities for chmod and chown. Under the inode lock, these mutations
reuse the guest xattr when device, inode and ctime match. [File opens](boot-status/files.md#file-opens)
use one mount snapshot for FUSE and kernel filesystem selection.
The loader reads [translation index fields](boot-status/performance.md#translation-index-fields)
directly from the mapped index or link target.
[Executable module diagnostics](boot-status/performance.md#executable-module-lifetimes)
retain live address ranges across unmap, replacement, remap and fork.

[Ashmem ioctls](boot-status/performance.md#ashmem-control-mapping) use
the control mapping of the open description. Private expedited [memory barriers](boot-status/performance.md#private-memory-barriers)
can synchronize with peers waiting in kevent on host-only buffers.
Proc maps and smaps write headers into the [report buffer](boot-status/performance.md#mapping-reports).
The VM walk [steps over kernel tables](boot-status/files.md#kernel-tables-in-the-vm-walk).
Mapping a BPF object [does not count its table](boot-status/files.md#sharing-of-mapped-bpf-objects).
Open synthetic files [keep their mapping](boot-status/files.md#synthetic-file-reads) across reads.

Native reboot re-execs guest-init with the same PID. Its namespace
watcher now releases the old table on exec or exit. A guest Linux init
keeps its namespace across ordinary exec. Ten consecutive Android
reboots reached boot completion with distinct boot IDs on one init PID.

Mount changes replace the path map atomically. Readers already holding a
descriptor keep their complete snapshot. In 48 serial headless boots
bpfloader exited successfully and odsign verification passed every time.

The rc tokenizer borrows script bytes, copies plain and quoted runs in bulk and
supplies init's trailing newline and NUL at the input boundary. This saves
one full-file copy per script. Six interleaved pairs of 15 original-image
loads produced identical parsed debug output with median load times of
2.613 and 2.598 ms. Across eight fresh boots the script stage measured
3.979 vs 4.054 ms and total boot 1.795 vs 1.804 s. The odsign wait varied
from 120 to 202 ms, so these runs establish no boot speedup.
Bulk copying quoted runs preserved the original image's parsed output.
Ten interleaved batches of 15 loads per build measured 2.662 vs 2.656 ms
at the median, within run-to-run variation.

The original image declares `vendor.uwb_hal` in both `init.ranchu.rc`
and the UWB APEX (#3363). Duplicate diagnostics identify both locations.
The AIM overlay removes both sources, so the conflict is absent at boot.

Guest-init reads APEX metadata and Mac settings before joining host
discovery. In 32 alternating boots against b0802f763, preparation fell
from 82.68 to 80.60 ms fresh and 95.07 to 92.46 ms on restart (15/16
pairs faster). Full boot medians were mixed at 1.930 vs 1.948 s fresh
and 1.600 vs 1.597 s on restart.

Guest-init starts the GPU daemon after publishing properties and checks
its handshake after Binder registration. In eight interleaved fresh
headless boots against e7d2a46ef, median renderer startup on the critical
path fell from 8.57 to 0.33 ms (spawn plus remaining wait). Median
preparation fell from 95.11 to 85.77 ms. Full boot varied more widely.

Guest-init queries display density in parallel with runtime and property
area setup. The property preparation interval fell by about 4 ms in
48 alternating headless boots (20 of 24 pairs faster).

Guest-init and Linux processes share the inode metadata generation and
directory creation counters in the runtime kernfs mapping. Inode locks use exact
device and inode keys in that mapping. Waiters reclaim abandoned locks
after checking the Darwin PID and exec generation. Each of 256 buckets
can hold 64 distinct active keys before returning ENOLCK. The control,
notification, memfd, eventfd and file position locks use the same check, so
a holder that exited is gone before its parent reaps it.

Shared timerfd deadlines, asynchronous I/O ownership, epoll groups and
CLONE_FILES membership use anonymous shared memory. Timer updates wake
kqueues over the reverse direction of the readiness socket. Guest-init
no longer creates a scratch directory for descriptor state.

Boot-scoped shared memory holds credentials, process pages, mount
journals, socket identities, fscrypt key membership and eBPF objects
and attachments. Android still sees bpffs pin inodes. Each open
[BPF description](boot-status/performance.md#bpf-map-access) keeps its
access mode and reuses the first validated map. Ashmem and dma-buf
descriptors use anonymous shared memory with private metadata outside
the guest mapping range. DATA retains encryption policy and volume secrets.

As in the original fstab, only /data has fs-verity and file encryption.
[/metadata and /cache](boot-status/files.md#volumes-beside-data) are
separate filesystems on the same host volume.
DATA file offsets, fs-verity admission and enable operations use separate
keys in the shared lease table. Concurrent enable attempts return EBUSY.
The native fs-verity owner issues anonymous pipes for writers and writer
denials. Conflict checks scan only claims for the same inode identity.
Lease pipes carry no data and need no nonblocking setup. The owner checks
pipe identities only on writer import. Final close signals EOF to the owner.
The three fs-verity listeners block on connections and a shared shutdown
socket. Idle SCM channels wait for a full request or EOF. Authentication
and response deadlines are unchanged. [Fork and unmap requests](boot-status/performance.md#verity-identity-batches)
transfer up to 128 fs-verity frames at a time on the same authenticated stream.

FD-based metadata changes use the inode stat revalidated under the lock
for permission checks. File and directory creation reuse the initial child
stat for mode and policy inheritance, then recheck identity under the lock.
Path operations retain separate symlink handling.

Registered regular files retain their checked type across borrowed I/O.
When pinning these files or Binder sockets, the ABI skips host type and
FUSE marker probes under the FD lifecycle lock. Overlapping BINDER_WRITE_READ
calls on the same process and Binder port can share a private duplicate.
The last caller releases it, even after a concurrent guest close.

Guest-init prelaunches one unassigned POSIX lock holder during DATA
attachment. If startup fails the first admitted client retries on demand.
In [16 interleaved fresh boots](https://github.com/hahnlee/aim/issues/3346)
against fc33b2a3d, replacing the holder executable with identical bytes
before each pair gave median IVold.EarlyBootEnded times of 67.39 vs
10.76 ms on the first boot and 10.68 vs 9.21 ms on reuse. Each median
covers four runs. DATA attachment and other waits also varied.

POSIX lock holders handle [nonblocking requests](boot-status/performance.md#record-locks)
on their receive thread. Conflicting blocking locks retain cancellable workers.

Guest FD enumeration scans only 256-slot chunks touched by publication.
A slot’s current role still controls visibility across close, reuse and fork.

Process record lookups use the PID index. Guest [memory reports](boot-status/files.md#memory-reports)
exclude the runtime's own kernel tables. Binder reads encode reserved
descriptors directly and reuse the request argument for reply copyout.
Each calling thread retains one request buffer up to 32 KiB.
ARM64 signal frames expose the same virtual x18 shadow stack cursor
as ptrace. Sigreturn accepts aligned cursor changes within the thread's
shadow stack. [Raw x18 use](adr/0012-original-android-userspace.md)
still depends on Darwin register behavior. For [tagged user addresses](https://www.kernel.org/doc/html/latest/arch/arm64/tagged-pointers.html),
fault classification, sigcontext, mprotect, madvise and munmap use the
untagged address. A handler can request tag bits in si_addr with SA_EXPOSE_TAGBITS.
Bionic can enable tagged buffers per thread with PR_SET_TAGGED_ADDR_CTRL.
The setting survives clone and fork and resets on exec. User copies, scalar
and vectored file I/O, socket payloads and extended attributes strip the tag
before host I/O. The GPU proxy also strips tags from guest buffers passed
to Darwin sockets. MTE control bits remain unsupported.

Binder threads share the [open file’s Mach port](binder-driver.md#driverprocess-path)
and send their tid with each ioctl. Registration costs fell, while
post-boot CPU and memory varied across matched DATA clones.
Binder installs readiness notifications on first poll and checks for
work already queued before registration.
Writable regular files carry the lease daemon's anonymous pipe writer
through Binder and SCM_RIGHTS. The receiving inode owner checks the
claim before adoption. Rejecting that pipe during transport previously
caused [partial Binder writes during TTS disconnect](https://github.com/hahnlee/aim/issues/3332).
[Plain Binder parcels](binder-driver.md#receive-buffers) go directly from
the transport snapshot to the receive mapping even with alignment padding.

The [APK reader](boot-status/performance.md#apk-member-index) probes the
22-byte ZIP footer first and retains eight bytes per directory entry.
When an executable mapping arrives without an open record, the loader
checks the ELF header before allocating for the entire file.
Private executable mappings read into their fresh writable pages before
rewriting. The loader, archive reader and copied-page refill reuse the
owned output of an exact read. Protected reads authenticate before copyout. See the
[WebView footprint measurement](boot-status/performance.md#private-executable-mappings).

The [app heap limits](boot-status/performance.md#app-heap-limits) follow
the Mac's memory.

ELF analysis skips four-word groups with no matching instruction family.
The [load-time patcher](boot-status/performance.md#branch-islands) checks
branch reach before creating writable and executable views of a stub island.

[DATA reads](boot-status/performance.md#data-writes) with one buffer use
Darwin read or pread after offset and verity checks. Writes check the
writer lease before charging space; while it is held the file has no
verity, so reads and writes through a writable description look no proof up. Truncation still removes file
capabilities but skips mode publication when no set-ID bits are present.

[Kernel controls](boot-status/files.md#kernel-file-lookups), cgroup
membership and the memfd seal lock use per-runtime shared memory.
Proc and sysfs snapshots, proc memory offsets, SELinux status and signal
masks use shared objects. Eventfd uses a shared counter and an anonymous pipe for
kqueue notifications. Read notifications start on first observation. Inotify shares a mutation
ring across AIM processes and checks APFS generations.

[Write protection checks](boot-status/performance.md#write-protection-checks)
use Mach basic region information when one writable-capable region covers
the request. Across 48 boots the overall effect was inconclusive.

Each memfd inode owns its 2 MiB Mach entries directly. Shared views
inherit sharing explicitly and source write checks query only basic Mach
region information. See [memfd measurements](boot-status/performance.md#memfd-shared-views). Shared memory
holds inode metadata, seals and open offsets. A socket endpoint keeps
each description alive across fork, Binder and SCM_RIGHTS. Reopens get
independent offsets. The GPU daemon and display map the same Mach entries
through the endpoint’s guest-init peer. Shrink clears discarded bytes and whole shared pages
past EOF raise SIGBUS until regrowth. Standalone linux-run starts a memfd-only broker on first creation.
It uses the same Mach entries and exits after its parent and the last
transferred description are gone.

Guest-init reuses the fscrypt owner prepared for each DATA mount. Policy
changes still read live state under the shared lock. In eight interleaved
fresh headless boots against 1b09ab55a, the median sum of init commands
with an encryption option fell from 24.72 to 22.47 ms.

On fresh DATA with a matching parser cache, guest-init merges the staged
system directory alongside the rest of the template. In 16 interleaved
headless boots against 3d705428c, median time from IVold.User0 reply to
init resuming fell from 21.66 to 13.44 ms. All eight pairs improved in
this interval. The concurrent worker joins before staging cleanup.

With one v2 template, DATA attachment overlaps SKU
discovery. Four alternating fresh pairs with the same template reduced
median init wait from 76.6 to 33.9 ms and boot time from 1877 to 1856 ms.

The image runs stock odsign with serial key setup and ART checking.
The unshipped [overlap experiment](../patches/odsign/parallel-check.patch)
applies at the root of AOSP system/security android-16.0.0_r1. It starts
one odrefresh check during key setup only without fs-verity, joining
before error cleanup or digest verification. Only the isolated control
flow has been tested, without a platform build or boot measurement.

Early monotonic logcat in two separate fresh/restart pairs put odsign
key setup at 45–46/5–6 ms and subsequent verification and signing at
71–80/46 ms. Staging ART cache-info.xml alone shifted the
second odrefresh run to restart. The trace tool now flags ART cache
removal in odsign logs. Across three odrefresh launches per probe,
native fork launch to child readiness took 1.2–1.9 ms and in-place exec
through the start of descriptor closing took 0.7–1.1 ms. The first ART
version log followed that exec marker by 16–31 ms. In-place exec now
reuses the verified ELF descriptor from classification for interpreter
validation, with one file size lookup for both bounds checks. Across 12
interleaved pairs of 60 bionic self-execs, median time per exec fell from
1.807 to 1.784 ms. Eight fresh boots showed no clear end-to-end gain.

The arm64 memory-lock syscalls strip pointer tags before page alignment
(#3350). All 35 failing keystore2 munlock calls in a diagnostic boot had
a tagged address. Three fresh boots after the fix passed odsign verification
without the early ZVec munlock ENOMEM messages. The same normalization
applies to msync and the source of mremap (#3353), preserving the fixed
destination. For process_vm_readv and process_vm_writev (#3355), local
buffers follow the calling thread's tagged-address control while remote
ranges are untagged independently. Each iovec list is copied in one fault-checked
transfer and uses inline storage for up to eight entries. Across six
interleaved runs per build of 30,000 self-reads, bulk import moved the
median per eight-entry call from 2.851 to 2.826 µs.
This microbenchmark does not establish a boot gain. The bionic memory and ptrace
suites and two fresh boots passed.

Four instrumented odrefresh launches reached the first guest syscall
40–62 µs after the descriptor-close marker. Across six separate launches,
the first 4,096 guest calls spent 8.8–10.5 ms in openat and 2.3–3.5 ms in
faccessat per launch. A separate path trace of both launches in one boot
attributed 361 opens and 347 access checks per launch to
`/dev/__properties__`. This call window can extend past the first ART log.

Cached directory search borrows the guest path for fallback ownership
lookups. Across 32 interleaved boots the median from Keystore initialization
to the first odrefresh ART version log was 31 vs 30.5 ms fresh and 32 ms
for both on restart. Fresh key setup varied separately. Eight additional
Binder traces showed KeyMint generation calls spanning 29–102 ms. The
fresh boot difference cannot be attributed to this path change.

VFS walks stream the directory base before the relative path and reserve
a stack for symlink expansions. Each active host or FUSE link keeps one
target buffer and a cursor, avoiding per-component copies. Walks share
cached read-only image targets through reference-counted byte slices.
Writable and FUSE targets retain their owned buffers. During fscrypt directory
checks each walk reuses a path buffer and selects the mount at each
component. Directory and link checks use a stack buffer for C strings up
to 255 path bytes. Locked directories retain an owned name for translation. The host buffer includes the
base length. In two interleaved comparisons of eight batches per build
(10,000 calls per batch, resolving `../bin/linker64` from `/system/lib64`),
median faccessat fell from 3.029 to 2.956 µs and 2.960 to 2.922 µs.
Openat plus close moved in opposite directions by less than 0.03 µs.

VFS walks size the guest buffer for the root slash, directory base and
input path before appending components. In eight interleaved pairs of
10,000 original bionic calls relative to a directory fd, including the
base in the initial allocation moved median faccessat from 3.375 to
3.303 µs and openat plus close from 12.632 to 12.540 µs. Reverse lookups
now borrow the fixed root and its cached canonical path while resolving
symlink aliases afresh per view. This removed two common path copies but
showed no consistent open latency change or established boot speedup.

Init builds the property trie from borrowed names, contexts and types,
sorts references and binary-searches the sorted string tables. Borrowing
the builder strings reduced median property-info creation from 649 to
511 µs across six interleaved pairs of 50 original-image builds. All
100,328 bytes matched. This measurement covers input
parsing and serialization.

Property file workers return mappings in context order, avoiding a
temporary name map. Eight interleaved pairs creating 351 synthetic contexts
took 15.562 vs 15.534 ms at the median. In 16 fresh boots, the broader
property stage rose from 43.3 to 48.5 ms while the preceding layout stage
also rose (15.5 to 21.9 ms). The isolated test did not reproduce that
slowdown. No boot gain can be attributed to this change.

Native property readers index the selected context directly. Guest-init
shares mapped areas in index order without searching by name. With 351
synthetic contexts, the median cached AreaReader lookup across six
interleaved runs per build (20,000 reads each) fell from 4.263 to 0.467 µs.
Eight fresh boots showed no clear end-to-end change (1.787 vs 1.783 s).

The init property writer compares immutable trie names in place. In six
interleaved runs per build of 128,000 lookups over 128 synthetic names,
median time per lookup fell from 232 to 27.5 ns. Across eight fresh boots
the broader property preparation stage moved from 48.6 to 47.5 ms.
Concurrent disk attachment and variable odsign waits prevent attributing
the full boot difference to property lookup.

Writable opens use the same 256-byte stack buffer policy as symlink
checks for parent paths, falling back to owned storage for longer names.
Two eight-boot comparisons disagreed on direction (20 ms slower and
24 ms faster). No consistent boot gain was established.

Ordinary path components now use one mount lookup for FUSE routing and
host translation. Each component still checks search permissions and
reselects the mount. Across 16 interleaved fresh boots (eight per build),
median sampled process CPU at boot completion moved from 5.394 to 5.333 s.
Boot medians were 1.818 and 1.804 s, but the two batches disagreed on
direction. Median odsign wait rose from 148 to 164 ms, then reversed
from 172 to 151 ms in 16 more interleaved fresh boots with early logcat.
The interval from the missing Keystore key message to initialization
ranged from 23 to 131 ms. Subtracting that interval per run left median
waits of 101.2 and 100.5 ms. Both odrefresh launches reached their first
ART logs in comparable times measured from key initialization and the
first exit respectively (32 and 31 ms medians on both builds). The first
batch lacked key timings. No consistent boot or odsign change was established.

Device and window-mode boots also reached `sys.boot_completed=1` after
standalone App Host removal.
Settings resumed and rendered in both fullscreen and freeform. The
`activity` and `package` services were present and `aim.app_host` was absent.

Settings, Clock, Contacts, Files and Calendar rendered in earlier checks.
[Dialer](https://github.com/hahnlee/aim/issues/1919) still crashed.
Known intermittent failures include a [GMS crash](https://github.com/hahnlee/aim/issues/3258),
[aconfigd socket failures](https://github.com/hahnlee/aim/issues/3281)
and ActivityManager dropping the first [NetworkStack process](https://github.com/hahnlee/aim/issues/3261).

Full boots use native [aim-logd](boot-status/logging.md#native-logging).
Use `aimctl start --android-logd` for Android logd.
[Log drops](https://github.com/hahnlee/aim/issues/3108) and
[launch variation](https://github.com/hahnlee/aim/issues/3109) affect measurements.

Eligible headless and [GPU daemon](../tools/gpu-study/README.md) clients
use [native fork](fork.md#android-zygote-study). The child inherits signal
dispositions and restores the calling thread's mask and alternate stack.
Direct Metal requires spawn.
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
