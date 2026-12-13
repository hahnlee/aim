# Boot timing and socket measurements

[Boot status](../boot-status.md)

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

Two stopped-clone event logs on 7da143dda measured 250 and 260 ms for
Zygote preload, including 218 and 224 ms for 18,367 classes. A syscall
trace measured 73 ms in three child waits during preload. Two exec traces
identified three sequential [idmap2 runs](https://github.com/hahnlee/aim/issues/3184)
for vendor, product and system_ext. The product group logged a creation
warning, but all six children exited with status 0 in two follow-up
traces. The children had only mappings of an executable memfd. Exec
now discards those views in place. A retained descriptor, shared fd table
or missing viewer path still requires a fresh runner. Six alternating
pairs of stopped clones reduced median preload from 270 to 240 ms
(faster in all six) and boot completion from 2.618 to 2.577 s (four
faster). The full boot delta includes variation outside preload.

From package readiness to ActivityManager readiness took 353
and 356 ms. On an immediate reboot of fresh data, provider installation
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
(host load 8-14, 2026-10-02). Between the mount and zygote-start, init runs its exec
programs one after another (about 25-120 ms each, mostly starting
`linux-run`). A short-lived program such as `vdc` or `service` spends
about 4 ms before `linux-run`'s `main` (spawn and dyld; `linux-run`
links only libSystem and libiconv again, 1.2 ms less per start, #3008),
about 4.5 ms from `main` to its first guest instruction, and 6-15 ms in
syscalls, the largest share in the linker's 40-120 opens of its
libraries and properties and its `readlink` of `/proc/self/fd/N` after
each (8-11 us from 34 us since a path walk no longer lists `/proc` and
the fds, 2026-11-11). A process's POSIX lock holder (`aim-lock-holder`) starts
at its first lock, for a process init launches as for a fork child;
init's launches had each waited about 8 ms for one, so zygote-start
came 0.25-0.35 s later on a warm boot (2026-11-11). The app host image
has the derived image's translation cache beside its root (its entries,
copied once and kept across regenerations, indexed for the image's own
files by `linux-translate --image`):
without it every ELF of every process took the load-time rewrite, a
private rewritten copy of its code, and loading a program took 2.7 ms
instead of 1.2 ms (medians); first boots reach zygote 0.2-0.4 s sooner
(2026-11-11).

## Early service waits

The original BPF loaders run in sequence. `netbpfload` re-reads its ELF objects through
stdio with 189,000 `lseek`
and 95,000 4 KiB `read` calls. While a process has one thread and no other
descriptor refers to a read-only file's description, the layer holds its
offset. Repeated `SEEK_SET` and `SEEK_CUR` calls
that yield a valid held position update it under the offset lock without
pinning the host descriptor again. Reads still pin the descriptor. The layer
keeps up to eight
4 KiB reads by inode and exact offset on the read-only image device,
including short reads at EOF. Stdio repeatedly seeks to unaligned offsets.
Writable volumes use `pread`, and multiple buffers use `preadv`. Other
syscalls and host calls first give the offset back (#3033).

Four alternating pairs of stopped clones on the M6 (2026-12-13) measured
median [bpfloader](https://github.com/hahnlee/aim/issues/561) wait at
109 ms with read reuse and aligned arm64 pair copies, down from 135 ms.
Zygote started at 949 instead of 995 ms and boot completed at 2.595
instead of 2.628 s. All four pairs improved both BPF and boot completion.
Two earlier pairs also reduced BPF time, with one slower overall boot.
All twelve boots loaded BPF and verified odsign.

The five [`vdc` commands](https://github.com/hahnlee/aim/issues/3067)
reached vold threads within 8 µs in a Binder trace. Keystore2 maintenance
took 17.4 of 17.6 ms inside `earlyBootEnded`. Its first POSIX lock took
6.5 ms in a separate trace. The holder now sends its Mach command port to
the controller on startup, with both processes authenticated, replacing
5 ms lookup polling. In eight alternating pairs of stopped clones, median
init wait for `earlyBootEnded` fell from 26.3 to 20.9 ms. Overall boot
was effectively flat (2.597 vs 2.593 s). The [`init_user0` helper](https://github.com/hahnlee/aim/issues/3182)
accounted for 10.6 ms in `wait4` in the syscall trace.

In a syscall trace of
[mainline aconfigd](https://github.com/hahnlee/aim/issues/3065), 67 opens
over 150 µs accounted for 15 ms and 22 `copy_file_range` calls over
that threshold for 5 ms. Reducing the inode lease shards from 256 to
32 saved under 2 ms of median aconfigd wait across three pairs and
slowed all three boots. The shard count stays at 256.

Writable DATA descriptions keep their writer lease through truncation
and allocation. Read-only `O_TRUNC` still takes a temporary lease.
Four alternating pairs of stopped clones reduced median aconfigd waits
from 120 to 113 ms. The five vdc calls totaled 121 and 120 ms respectively.
Median boot completion moved from 2.621 to 2.596 s, faster in three
pairs. One baseline took 3.389 s, with delays across multiple stages.
In a separate pair, five batches of 1,500 shell truncations of one file
took 238 and 170 ms per batch at the median, including shell startup.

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

## File opens

Two diagnostic repeat boots of 3dcc9b08f measured the calling thread's
CPU time inside file syscall dispatch through approximately boot completion.
Across processes, `openat` used 910–932 ms for about 16,270 calls.
`newfstatat` used 201–204 ms, `faccessat` 175–182 ms and `readlinkat`
160–163 ms. These totals include timer overhead and overlapping work.
Successful opens under /system and /apex together accounted for 323–328 ms.

On the read-only image, regular-file admission and the translation check
reuse the path walk's original host stat. Writable paths still stat the
opened fd. In 12 alternating pairs of standalone guests, median process
CPU per 1,000 open/close cycles on `/system/etc/permissions/platform.xml`
fell from 9.26 to 8.83 ms, lower in every pair. Each guest ran one
warm-up and five measured batches. Files under /dev and /data showed
no consistent improvement.

Four alternating pairs with separate runtime directories and post-boot
probes measured median boot completion at 2.454 vs 2.490 s. Six more
pairs alternating the binaries in one directory without probes measured
2.535 vs 2.494 s, faster in four pairs. The standalone saving does not
establish a boot speedup. Two of ten measured candidate boots logged GMS
unstable crashes ([pthread aborts](https://github.com/hahnlee/aim/issues/3200)
and a [SIGSEGV](https://github.com/hahnlee/aim/issues/659)), versus none
of ten controls. Causality is unknown.

### Directory search

A diagnostic boot of bd3de96a5 measured 899 ms of cumulative thread CPU
in 16,380 `openat` calls through boot completion, including 231 ms in
path resolution and 124 ms in final permission checks. One instrumented
candidate boot measured 908, 231 and 118 ms respectively. These totals
include instrumentation and overlapping work.

Directory search now checks the FUSE route once per component and uses
the walk's directory stat on inode cache hits. Writable paths still
consult the guest mode table when the inode lacks guest attributes.
In two series of 12 alternating pairs of standalone guests, median
process CPU per 1,000 read-only open/close cycles fell from 8.73 to
8.69 ms for `/system/etc/permissions/platform.xml`, 13.35 to 13.23 ms
for a test file under `/dev` and 16.84 to 16.56 ms for the executable
under `/data/local/tmp`. Each guest ran one warm-up and five measured
batches. The candidate used less CPU in 17, 19 and 20 of 24 pairs.

After one warm-up per binary, six alternating pairs of uninstrumented
boots from clones of the same stopped guest measured 2.508 vs 2.454 s
at the median, faster in five pairs. Median time to Zygote start also
shifted from 1.037 to 0.994 s. These runs do not isolate the contribution
of directory search. All twelve verified BPF, odsign and native
SystemServer fork. A separate boot rendered all five apps with 84 native
forks and no fallback.

### Property file opens

On a writable mount, a read-only regular file created by a host service
often has neither Android inode attribute. A bounded list of attribute
names can then replace two unsuccessful reads. The guest mode table
still applies. Longer lists, errors and either owner attribute retain
the individual reads.

One instrumented boot per binary against 3e58668a0 measured 2,264 vs
2,263 opens below `/dev/__properties__` through boot completion. Cumulative
thread CPU for those calls was 206.8 vs 177.9 ms, including 50.1 vs
17.6 ms in the final permission check and adjacent setup. Timing includes
probe overhead and overlapping work.

In 12 alternating pairs of uninstrumented guests, each batch opened and
closed 150 distinct 128 KiB files with `O_RDONLY | O_NOFOLLOW | O_CLOEXEC`.
After a warm-up batch, each guest ran five measured batches on fresh
inodes. Median process CPU for mode 0444 without an Android owner
attribute fell from 4.65 to 3.10 ms (12 pairs faster). With a guest
owner, mode 0444 cost 3.83 vs 3.86 ms (three faster). Mode 0644 stays
on the previous path and measured 3.76 vs 3.70 ms (five faster).

After a warm-up per binary, six alternating pairs of uninstrumented
boots on clones of one stopped guest measured median boot completion
at 2,460.6 vs 2,439.5 ms. Three pairs were faster. All twelve verified
BPF, odsign and native SystemServer fork. A separate boot rendered all
five apps with 82 native forks and no fallback.

## Memory reports

One diagnostic boot per binary against 5cbe90286 recorded one
`/proc/<pid>/smaps` open before boot completion. It used 52.25 vs
46.10 ms of thread CPU. Walking the mappings took 14.21 vs 14.05 ms,
accounting for pages 30.19 vs 29.90 ms, and formatting 7.40 vs 1.66 ms.
Each report now reuses a buffer for `mincore` results and writes each
mapping directly into the output string. Counts are recomputed per read
of a newly opened file.

Standalone guests split 1,024 pages into alternating read-only and
read-write mappings, touching every other page. After a warm-up per
guest and five measured reads per file, median process CPU across 12
alternating pairs fell from 11.14 to 10.25 ms for a full `smaps` read,
lower in every pair. The rollup took 10.00 vs 10.02 ms and `maps`
1.55 vs 1.56 ms, each lower in five pairs.

After one warm-up per binary, six alternating pairs of uninstrumented
boots from clones of the same stopped guest measured median completion
at 2.435 vs 2.420 s. Five pairs were faster. This difference exceeds the
single measured CPU saving and cannot be attributed entirely to smaps.
All twelve verified BPF, odsign and native SystemServer fork. One
candidate and no controls logged a [GMS SIGSEGV](https://github.com/hahnlee/aim/issues/659).
A separate candidate boot rendered all five apps with 82 native forks
and no fallback.

### Referenced pages

In a diagnostic boot of 48bb56678, 30 of 2,762 `mincore` calls covered
more than 1,024 pages each and used 20.7 of 30.0 ms. The report caps
Referenced at the resident count from the VM walk. Scanning 256 pages
at a time lets it stop once that cap is reached. One boot per binary
with only phase timers measured 30.01 vs 22.02 ms for page accounting
and 46.46 vs 38.50 ms for the full `smaps` open.

Twelve alternating pairs of standalone guests each ran one warm-up and
five measured full reads per layout. Median process CPU fell from 10.68
to 8.24 ms with only the first two of 7,937 pages touched, 10.73 to
9.85 ms with the last page also touched and 9.50 to 8.66 ms with all
2,049 pages touched. Each layout was faster in every pair. The reads
include the rest of the process. Both binaries reported identical Rss
and Referenced for the test mappings (32, 48 and 32,784 kB).

Six alternating boot pairs after a warm-up per binary used clones of
one stopped guest without instrumentation. Median boot completion was
2.461 vs 2.402 s, faster in four pairs. Median time to Zygote also
shifted from 1.033 to 0.993 s. The full boot difference cannot be
attributed to page accounting. All twelve verified BPF, odsign and
native SystemServer fork. A separate boot rendered all five apps with
82 native forks and no fallback.

Adjacent resident mappings fitting together in 256 pages share one
mincore call. Accounting splits the vector at the original mapping
boundaries and retains each resident limit. A failed query retries
the mappings individually. With 1,024 file mappings, 12 alternating
standalone pairs measured median process CPU of 9.92 vs 10.07 ms for
smaps (9 faster) and 9.68 vs 9.82 ms for smaps_rollup (10 faster).
Each process ran a warm-up and five measured reads per report.

### Mapped file identity

Darwin's VM region query supplies the device, inode, size and modification
time of the mapped file. The maps walk now uses those fields directly to
find the original guest name of a translated file. One diagnostic boot
per binary against 80d338f6a measured 13.60 vs 11.86 ms of thread CPU
for the VM walk and 37.06 vs 35.22 ms for the full smaps open.

Standalone guests mapped the first page of `platform.xml` 1,024 times.
Each full maps and smaps read showed the guest path 1,024 times.
After one warm-up and five measured reads per guest, median process CPU
across 12 alternating pairs fell from 2.91 to 2.28 ms for `maps`, 10.93
to 10.29 ms for `smaps`, and 10.70 to 10.06 ms for `smaps_rollup`.
Every pair improved for all three files.

Six alternating pairs after one warm-up per binary booted clones of
the same stopped guest without instrumentation. Median completion was
2.480 vs 2.488 s. Three pairs were faster. All twelve verified BPF,
odsign and native SystemServer fork. A separate boot rendered all five
apps with 83 native forks and no fallback.

## Descriptor links

In a diagnostic repeat boot of 8b94354b5, 6,377 of 6,399 `readlinkat`
calls through boot completion queried `/proc/self/fd/N`. They accounted
for 152.5 ms of the syscall's 152.8 ms of cumulative thread CPU. Sharing
the descriptor stat with the translation lookup brought the total to
151.4 ms. Reusing each procfs mount lookup and checking process lifetime
only for existing recorded entries brought it to 142.6 ms for 6,390 calls.
These are single instrumented boots with overlapping work.

Without instrumentation, 12 alternating pairs of standalone guests read
each descriptor link 3,000 times per batch and verified the target each
time. After one warm-up batch and five measured batches, median process
CPU fell from 14.70 to 12.84 ms for `platform.xml`, 14.40 to 12.47 ms
for the executable in `/data/local/tmp` and 12.64 to 10.68 ms for
`/system/lib64/liblog.so`. All three improved in every pair.

Six pairs alternated the uninstrumented binaries on clones of the same
stopped guest after one warm-up per binary. Median boot completion was
2.476 vs 2.410 s, faster in five pairs. Time to Zygote start also varied
(1.045 vs 1.013 s), so the full difference cannot be attributed to
descriptor links. All twelve boots verified BPF, odsign and native
SystemServer fork. A separate candidate boot rendered all five apps
with 82 native forks and no fallback.

## Path lookup

A path walk now returns the final host path directly. On writable mounts
`stat` and `access` can use the last non-link stat from that same walk.
Nothing about a writable inode is kept for the next call. On the read-only
image, `access` uses the same volume-checked metadata as `stat`.

In 12 alternating pairs of standalone guests against 918cca2f9, process
CPU fell in every pair for each operation. Medians in ms per 3,000 calls
after one warm-up batch and five measured batches per guest were:

| File | stat before | stat after | access(R_OK) before | access(R_OK) after |
| --- | ---: | ---: | ---: | ---: |
| `/system/etc/permissions/platform.xml` | 3.26 | 3.08 | 4.48 | 3.01 |
| Test file under `/dev` | 10.52 | 8.64 | 10.34 | 8.41 |
| Test executable under `/data/local/tmp` | 19.36 | 17.20 | 19.19 | 17.08 |

Six pairs of repeat boots alternated the host binaries in one directory
on fresh clones of the same stopped guest after one warm-up per binary.
Median boot completion was 2.432 vs 2.458 s. Three pairs were faster.
All twelve verified BPF, odsign and native SystemServer fork. The control
warm-up logged a [GMS SIGSEGV](https://github.com/hahnlee/aim/issues/659).
A separate candidate boot rendered all five apps with 82 native forks
and no fallback.

### Canonical paths

Three diagnostic system scans recorded 2,799–2,811 main-thread `O_PATH`
host opens (17.4 ms in Darwin open per scan). Each of 42 APEX files
accounted for 50 path opens. During APEX scanning,
`PackageManagerService.getSystemPackageScanFlags` checks partitions in
reverse order. Each `containsFile` canonicalizes the same candidate again.

The [bionic node](../build.md#arm64-bionic) builds both variants from
the same inputs. In the initial disposable image trials only Runtime
APEX libc changed. Bootstrap libc and libopenjdk stayed original.
After a warm-up per variant, four alternating pairs of stopped clones
measured median system scan at 148 vs 88.5 ms, PackageManager at 225 vs
165.5 ms and boot at 2.652 vs 2.443 s. All four scans and boots were
faster. Other phases varied too, so the full difference cannot be
attributed to realpath. An older runtime without the image query booted
the candidate with a 142 ms scan. All eleven boots verified BPF and
odsign. The [compatibility investigation](https://github.com/hahnlee/aim/issues/3197)
remains open.

The default overlay now installs the build with the query. On a stopped
clone, system scan took 88 ms and PackageManager took 163 ms. With a
ten-minute screen timeout on that disposable guest, five rounds a minute
apart force-stopped and launched each app. Every launch had a fresh PID
and rendered Skia frames. Zygote recorded 108 native forks without fallback
or restoration errors after the [memfd fix](https://github.com/hahnlee/aim/issues/3198).
Zygote, SystemServer and SurfaceFlinger kept their PIDs for 310 seconds.

[Path-only descriptors](https://github.com/hahnlee/aim/issues/3193)
keep the original inode and skip both translation hooks. The
`/proc/self/fd/N` walk checks directory metadata without building the
root, process or fd listings. Four alternating pairs of stopped clones
compared this change with ee99560ae. Median process CPU for 1,000
`O_PATH` opens, fd readlinks and closes fell from 33.60 to 30.55 ms
for a compressed APEX and from 37.80 to 33.59 ms for libc, faster in
every pair for both. The system scan took 145 vs 142 ms. Boot completion
took 2.567 vs 2.514 s, with three faster pairs. Zygote also started
earlier in three pairs.

Four separate alternating pairs sampled the aimctl process tree every
5 ms. Median SystemServer CPU during the system scan moved from 202 to
198 ms. Estimated tree CPU to boot completion moved from 7.756 to 7.812 s
and elapsed time from 2.565 to 2.614 s. Short-lived processes may escape
sampling. One control used the [host-thread fallback](https://github.com/hahnlee/aim/issues/3175).
The slowest candidate (2.936 s) was already 163 ms behind at odsign
verification. The lookup gains did not consistently shorten boot.

Kernfs has no fscrypt policy. Directory walks now skip policy probes on
that mount type. A nested data mount still uses its own policy. In three
diagnostic boots per build, SystemServer main-thread samples during the
system scan showed `lstat` under `fscrypt::path_lock` in 65 of 1,780
samples before and zero of 1,746 after. Host `__open` and futex waits
accounted for 257 and 236 samples after the change. These are wall-time
samples, including waits.

Four separate alternating pairs from one stopped image reduced median
system scan from 150 to 143.5 ms and median boot from 2.595 to 2.557 s.
Three boots were faster. The full delta includes earlier boot stages.
After boot, median process CPU for 1,000 readlinks of an open file via
`/proc/self/fd` fell from 15.85 to 14.50 ms (five batches per boot).

On 2026-12-13, directory search began reusing inode attributes from the
read-only root when device, inode and ctime match. Four alternating pairs
measured guest process CPU for 3,000 stat calls after boot (median of
five timed batches per boot, then median across boots). For
`/system/etc/permissions/platform.xml` it fell from 5.24 to 4.51 ms,
for a missing sibling from 10.89 to 10.02 ms and with an extra
`permissions/../` from 13.88 to 13.02 ms. Each improved in all four pairs.
Across eight pairs including these four, median boot completion moved
from 2.564 to 2.550 s (mean 2.579 to 2.625 s, four faster) and the
median system scan from 149 to 148.5 ms. The slowest candidate boot (3.040 s) was already
232 ms behind its control at Zygote start. No consistent boot gain.

On 2026-12-12, four pairs compared aca599939 with a build that groups
visible mounts by first component and keeps the path prefix during a walk.
Each build ran first twice on the same disposable data with native logd.
All four pairs improved elapsed time. Median aimctl start to boot completion
fell from 2.751 to 2.636 s. The event log showed Zygote preload at 292
versus 288 ms, system_run to ams_ready at 727 versus 661.5 ms, including
PackageManager at 251 versus 221 ms. Most of the latter change came
from scanning system packages (175 versus 147.5 ms).

After Settings launched, three batches of 3,000 lookups per boot measured
guest process CPU. The median of per-boot medians fell from 18.1 to 9.8 ms
for stat of /system/etc/permissions/platform.xml, 31.6 to 21.9 ms for
fstatat from /system/etc through permissions/../permissions, and 20.4 to
11.8 ms for a missing file in the same directory.

Host samples every 25 ms estimated guest-init tree CPU at 7.898 versus
7.818 s to boot completion. At five seconds from guest-init start the
medians were 29.354 versus 30.518 s, higher in each pair. The first
1.5 s after completion consumed 14.166 versus 14.268 s of CPU.

Two additional pairs sampled for nine seconds and deferred Settings
until sampling ended. CPU in the five seconds after boot completion
fell from 42.894 to 41.126 s and from 36.228 to 34.886 s. Both pairs
still used more CPU in the first five seconds from guest-init start.
The earlier boot shifts the sampling window relative to app startup.

In four subsequent pairs, a shared generation counter replaced stat of
the propagation journal on each path walk. Writers invalidate the counter
under the journal lock before rename. A reader observing the change takes
the lock before loading the new table, including after a publisher exits.
The same three lookup batches took 5.8, 19.1 and 8.8 ms, down from 10.3,
23.6 and 13.6 ms. Median aimctl start to completion fell from 2.618 to
2.579 s (three pairs faster). Estimated CPU to completion fell from
7.860 to 7.637 s. CPU in the first five seconds rose from 30.097 to
30.425 s. All eight boots launched Settings.

## Log reception

In one instrumented boot, 16,003 of the first 16,384 guest syscalls on
logd.writer were recvmsg. Socket I/O reuses the type checks made when
pinning the fd, including the checks for FUSE device and file markers.
Local datagram sends read just the effective IDs. Receives reserve the frame
and payload vectors together and check O_NONBLOCK only for receive-shut
datagram sockets. The Linux credentials record fits in a 32-byte stack
buffer and is copied directly to guest memory.

A socket pin checks its original slot before scanning for other aliases
and shares one FUSE marker lookup across device and file checks. Vectored
payloads are gathered directly into the owned buffer. Four alternating
pairs of standalone AF_UNIX datagram tests (16 batches of 5,000 verified
128-byte writev/read round trips per build and load) measured 3.77 to
3.33 µs per trip, or 4.18 to 3.36 µs with 512 additional socket fds.
Boot results varied. Six pairs without log collection measured 2.608
and 2.598 s at the median, faster in three pairs. Two four-pair runs
with log collection measured 2.623 vs 2.625 s and 2.582 vs 2.622 s.

On a guest AF_UNIX datagram socket pair with SO_PASSCRED, draining batches
of 512 queued 128-byte records took 1.52 µs of receiver CPU per record
versus 1.66 µs on 32c7cb999 (median batch average including payload and
credential checks). With a concurrent reader, both builds delivered all
360,000 records in order. Elapsed time per record fell from 6.15 to
5.95 µs. With the reader paused, both accepted 1,331 records before the
first nonblocking send failure.

In four interleaved warm boots per build, median guest-init to
sys.boot_completed was 2.712 s versus 2.764 s on 32c7cb999. Estimated
guest-init tree CPU time was 8.265 versus 8.378 seconds. The measured
logd.writer CPU time to screen enable was similar (315 versus 313 ms).
All Settings cold starts succeeded after log collection, but took longer
in all four pairs (median 198 versus 161 ms). The small sample and
overlapping boot times limit attribution. Both builds still reported
liblog drops after screen enable (#3108).

An isolated logdw experiment uses the image's liblog and a private socket.
Run `cargo test --release -p aim-linux-abi --test ndk native_log_ingress -- --ignored --nocapture`.
For 512 queued 128-byte packets, median receiver CPU per record was 0.78 µs
with a Darwin socket read into Rust storage and 2.46 µs with guest recvmsg
and SCM_CREDENTIALS (20 batches each). A concurrent native reader received
all 180,000 sequenced writes in six bursts and retained the latest 512
records. This measures ingress only. The test trusts its isolated sender,
and the frame alone cannot authenticate a writer. Full boots authenticate writers as described below.

### Socket retirement and SystemServer

Before socket I/O, the syscall layer asks the Binder daemon to release
socket backings whose last carrier closed. This synchronous check now
uses a bounded Mach call with a separate reply port. If the client or
registry is busy the authenticated Unix channel handles the check.
Descriptor transfers still use that channel. The log writer continues
to sign the same payload it sends and the daemon checks the signature.

In one diagnostic boot per build, between system_run and enable_screen,
the SystemServer main thread issued 3,168 `writev` calls on its log socket.
Cumulative thread CPU fell from 42.3 to 32.5 ms and elapsed time inside
those calls from 83.5 to 67.4 ms. Both runs had phase timers and the
second also traced Binder commands and futex wakes.

In that second boot 582 main-thread Binder reads starting with
`BC_TRANSACTION` took 81.0 ms elapsed and 3.7 ms of CPU. Write-only
requests now omit the placeholder fd list. A private futex wake of one thread
unlinks the first matching waiter directly, retaining the thread before
publishing the wake. Across 12 alternating pairs of 5,000 two-thread
round trips, the median of guest p50s was 4.79 vs 4.86 µs. Six pairs
were faster, so the latency effect is uncertain.

On 2026-12-13, four pairs of serial boots alternated order against
c63680a30 on clones of one stopped guest after a warm-up per binary.
Median boot took 2.378 vs 2.399 s. Two pairs gained 42–60 ms, one
differed by 1 µs and one lost 21 ms. From PM ready to AMS ready the
median was 310.5 vs 317.5 ms, faster in all four pairs. This measures
the combined changes including [smaps](#referenced-pages). All eight
verified BPF, odsign and native SystemServer fork, with zero logd
rejections or spawn fallbacks. One control logged a
[GMS SIGSEGV](https://github.com/hahnlee/aim/issues/659).

### Standalone native log daemon

Run `cargo test --release -p aim-linux-abi --test ndk native_log_daemon_round_trip -- --nocapture`
with the extracted image. The harness starts `aim-logd` with a new private
socket directory, publishes `logd.ready` after all three sockets bind and checks
the image's log and logcat binaries. Closing the launcher's stdin pipe
stops the daemon and removes the sockets.

The daemon stores 256 KiB of logger entries per buffer (main through stats).
It serves dumpAndClose and stream requests with buffer, PID, time and tail filters.
In three isolated runs, live logcat read two messages, then a separate
liblog producer sent 30,000 numbered messages. Each PID-filtered dump
returned the last 1,807 in order (28,193 through 29,999). Older entries
were evicted as the buffer filled.

### Native logging

Full AIM boots through aimctl and cargo aim boot use aim-logd by default.
Use `aimctl start --android-logd` or `cargo aim boot -- --android-logd`
for Android logd. Compare on the same disposable data directory, stopping
the guest between runs. Images without the vendor selection retain Android
logd unless explicitly started with `aimctl start --private-logd`.

For native logging, init excludes only logd. It passes the logdw, logdr
and logd sockets from logd.rc to aim-logd and publishes logd.ready after
the daemon acknowledges startup. Normal shutdown records accepted,
rejected and evicted counts in the resident log.

On exit, init clears logd.ready and the debug PID and marks init.svc.logd
as restarting. The restart period in logd.rc defaults to five seconds
between starts. Init keeps all three sockets bound. The 2 MiB datagram
queue can hold writes during the delay, but it can overflow. Stored history
is lost on exit and active readers must reconnect. A failed start or
readiness handshake still ends the test guest.

In a headless boot, two consecutive SIGTERMs to aim-logd left the same
guest-init running. The second restart waited for the remaining period.
After startup activity settled, logcat returned all three messages sent
during the wait in order. In a busier run one marker was missing when the
main buffer had filled and evictions had begun. The check cannot distinguish
a dropped write from an evicted entry ([#3108](https://github.com/hahnlee/aim/issues/3108)).
Both runs recovered buffer queries and cold-started Settings.

At startup and on reinit, aim-logd reads Android's property areas.
Following Android's LogSize.cpp, this production image uses 256 KiB
per buffer despite ro.logd.size=1M. Low-RAM production builds use 64 KiB.
Only debuggable desktop and automotive builds use size overrides.
The native daemon counts uncompressed bytes, so equal limits retain
different amounts of history.

The original logd-reinit service exited 0 during a private boot. Verified
guest root or the logd service UID can request a reload. After logcat -G
raised main to 512 KiB, /system/bin/logd --reinit restored 256 KiB and
a recent marker remained readable. Settings then cold-started.

The control socket serves logcat -g (size, used and readable bytes), -G
(resize) and -c (clear). Only a guest root peer verified through the process
table may resize or clear buffers. Standalone tests lack that table and
deny mutations. Resizing discards the oldest entries first and lasts until
reinit or daemon exit.

In a separate boot check, the image's logcat -t returned only messages
strictly after the requested timestamp, matching Android logd at the
nanosecond boundary. A live -T reader received messages before and after
a clear and resize from 256 to 512 KiB. A new dump returned only the later
message. Settings then cold-started successfully.

Init verifies the Darwin peer PID against the boot's live process table
and derives a writer key from the PID and effective UID/GID. The syscall
layer authenticates a copy of each payload with HMAC-SHA256. Init passes
the boot key to aim-logd by pipe and retains it across daemon restarts.
Standalone benchmarks still trust their sender. Authenticated packets can
be replayed within the same boot.

In a private boot, aim-logd rejected an unsigned packet and an invalid
tag. UIDs 12001 and 12002 each read only their own records and neither
could clear main. Only verified guest root could read across UIDs.
Mixed requests including logcat -b all return supported buffers only. The
native daemon lacks full Android access policy, audit and kernel inputs,
statistics, prune policy and debug event-tag reload
([#3110](https://github.com/hahnlee/aim/issues/3110)).

With buffer reload enabled, four repeat-boot pairs on 2026-12-12
alternated which daemon ran first in two pairs each. Median daemon CPU
in the first five seconds fell from 494 to 122 ms. Estimated tree CPU to
boot completion fell from 8.182 to 7.782 s in the medians and was lower
in all four pairs. Wall time from aimctl start was 2.689 versus 2.666 s.
Tree CPU at five seconds rose from 29.405 to 29.923 s in the medians,
with two pairs favoring each daemon. This supports a daemon CPU saving.
The effect on total CPU after boot remains uncertain.

Before buffer reload, eight pairs of repeat boots with writer authentication
enabled for aim-logd reused one disposable data image at 60 Hz. Each
daemon ran first in four pairs. All 16 boots completed and launched
Settings. Medians exclude the initial Android logd setup boot.

| Measurement | Android logd | aim-logd |
| --- | ---: | ---: |
| aimctl start to sys.boot_completed | 2.724 s | 2.678 s |
| guest-init start to sys.boot_completed | 2.707 s | 2.660 s |
| Estimated guest-init tree CPU to completion | 8.279 s | 7.944 s |
| Estimated tree CPU at five seconds | 30.183 s | 29.645 s |
| Daemon CPU at five seconds | 533 ms | 130 ms |

The host sampled process CPU with proc_pid_rusage roughly every 18 ms
from guest-init start. Tree CPU to completion was lower with aim-logd in
all eight pairs. Elapsed time was lower in five, with overlapping ranges
(2.638–2.798 s and 2.629–2.821 s). Settings launched cold eight times
with Android logd and once with aim-logd, so launch times are not comparable.

The logcat dump contained the test message in seven Android logd runs
and all eight aim-logd runs. The missing marker alone cannot establish
a dropped write ([#3108](https://github.com/hahnlee/aim/issues/3108)).
The native daemon reported zero rejections and 4,468–6,891 evictions per run.
