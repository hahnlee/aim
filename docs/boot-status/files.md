# Files and memory during boot

[Boot timeline](timeline.md)

## Shared ownership journal

After four warmup boots, eight interleaved pairs per mode compared the
file and shared-memory implementations. Median fresh boot was 1784.5 vs
1786.2 ms and restart was 1390.9 vs 1376.9 ms. Restart improved in six
pairs and fresh boot in four. Median footprint at completion rose by
12 MiB fresh and fell by 5 MiB on restart. All 32 boots verified odsign.
Only the file build created `fs-attrs`.

Borrowing path keys and splitting fields without a temporary vector
reduced median parse time from 25.09 to 13.33 µs for 400 synthetic records
with 250 distinct paths. Eight interleaved batches per build each parsed
the input 2,000 times. This isolates parsing and excludes boot time.

Formatting and copying 400 synthetic records to a preallocated buffer
took 14.71 µs with a temporary string per record and 9.90 µs with direct
key copies and stack-formatted fields. Output matched byte for byte.
Each median covers eight interleaved batches of 1,000 iterations.
The benchmark excludes locking, publication and boot time.

Formatting 1,000 synthetic devfs ownership keys took 73.98 µs with owned
strings and 44.92 µs with stack buffers. The keys matched byte for byte.
After four warmup batches per build, each median covers 16 interleaved
batches of 100 iterations. This measures formatting alone.

## App data setup

Binder transaction 5 and the installd target TID distinguish the deferred
PMS worker batch from the initial main-thread batch. In eight interleaved
diagnostic boots each deferred batch issued 1,085 calls each to mkdirat,
fchmodat and fchownat. Reusing the recorded guest xattr on pinned fds
under the inode lock moved median cumulative fchmodat time from 60.94 to
53.19 ms and fchownat from 49.99 to 42.76 ms. Median batch time fell from
377.70 to 361.72 ms. These timers include scheduling and instrumentation.

A store under the inode lock now remembers the attribute with the ctime
it left, so the next call skips an xattr read. On an APFS directory that
read took 5.6 µs against 0.2 µs for fstat. guest-init takes the same lock
for its own changes. In 16 interleaved diagnostic boots median fchmodat
time fell from 53.2 to 44.6 ms, fchownat from 42.6 to 35.0 ms and
newfstatat from 35.0 to 29.3 ms. mkdirat rose from 96.7 to 99.8 ms for its
extra lstat. Median batch time fell from 360.3 to 341.5 ms. In 24
uninstrumented fresh boots the medians were 1761 vs 1759 ms, with no
demonstrated end-to-end speedup.

In 16 separate fresh boots the median interval from network policy
readiness entry to phase 600 entry fell from 78.5 to 59.5 ms. Earlier
odsign waits rose from 145.1 to 161.5 ms. Overall boot medians were
1767.5 and 1770.4 ms, with no demonstrated end-to-end speedup.

In 16 interleaved fresh boots, reusing the mapped parent buffer and
deferring the guest path copy left the interval from network policy
readiness entry to phase 600 entry essentially unchanged (77.5 vs 78 ms).
Boot medians were 1794 vs 1768 ms, with odsign waits of 164 vs 141 ms
before SystemServer started. These timings establish no app data speedup.

In four diagnostic boots at 2faa1d2bd, the driver took 27.8 and 29.4 ms
from the SystemServer main thread’s `IInstalld.createAppDataBatched`
request to the reply on first boot. On the target thread, 130 mkdirat,
130 fchmodat and 130 fchownat calls took 14.8 and 15.7 ms combined.
Two restarts took 9.4 and 12.7 ms for the batch, including 4.0 and
5.1 ms for 296 newfstatat calls. The syscall timings include instrumentation.

In a separate release test at 718a15350, 296 newfstatat calls on 37
repeated writable paths spent a median 1.691 ms walking paths and
0.250 ms resolving final metadata. These are elapsed times on synthetic
paths. Using a stack buffer for host paths under 256 bytes reduced
median thread CPU from 1.975 to 1.965 ms (20 of 24 alternating pairs
lower). Both paths include diagnostic timers.

Across 32 Binder-traced boots with reversed build orders (eight per
mode per build), median first boot was 2.090 vs 1.912 s. The interval
from Zygote running to the SystemServer start marker was 550 vs 424 ms,
before the app data batch. Restart was 1.636 vs 1.614 s overall but the
second series favored the baseline. Median restart batch latency was
12.91 vs 12.86 ms. The isolated stat result cannot explain the full
boot difference.

After mkdirat, guest ownership and fscrypt inheritance can use a fresh
stat of the parent when its mount mapping agrees with the resolved child.
In a temporary release test against baeb44459, creating 130 directories
under one parent took 8.305 vs 7.743 ms of median thread CPU (19 of 20
alternating pairs lower after warmup). Cleanup was outside the timed batch.
In 16 serial Binder-traced boots, median createAppDataBatched latency
was 28.38 vs 28.40 ms on first boot and 13.06 vs 13.09 ms on restart.
Median boot times were 1.933 vs 2.039 s and 1.607 vs 1.652 s respectively
(four samples per build per mode).

For chmod and chown, a pinned descriptor now supplies the identity and
file type already checked under the inode lock. Path fallbacks still
recheck the inode. A temporary release test alternated 260 mode and
owner records on one directory fd per batch. Median thread CPU fell
from 2.878 to 2.823 ms in 24 alternating pairs (20 lower).

In 16 serial Binder-traced boots against 2faa1d2bd, median batch latency
was 27.24 vs 27.51 ms on first boot and 13.28 vs 12.86 ms on restart.
Median boot time was 1.886 vs 1.910 s and 1.619 vs 1.625 s respectively
(four samples per build per mode). These runs show no clear boot gain.

## File opens

Four diagnostic boots at 9cfb23272 sampled the SystemServer main thread
from its start-count property through the last complete syscall batch
before boot completion (78–143 ms of the tail missing). In those samples,
`openat` led syscall CPU at 31.8–39.1 ms for 695–777 opens. `ioctl` used
23.4–26.7 ms of CPU over 91–166 ms elapsed. These include timer overhead
and exclude work on other threads.

Ordinary open now selects the FUSE route or kernel filesystem from one
mount snapshot. In a temporary release test on a tmpfs mount without FUSE,
50,000 lookups per batch took a median 36.7 vs 13.3 ns of thread CPU per
lookup in 16 alternating pairs, all lower. This isolates routing only.
Across 16 serial headless boots (four per build per mode), median boot
time was 2.015 vs 1.946 s on first boot and 1.600 vs 1.667 s on restart.
The full-boot effect is inconclusive.

For an existing file, effective DAC capabilities can settle the requested
read and write checks before loading guest ownership and mode. Truncation
always requests write permission. Path search, file type, read-only mount,
encryption and verity checks still apply.

Against b93fd4b81, opening and closing 300 mode-0444 files with original
bionic took 3.09 vs 2.87 ms of process CPU with full capabilities (16 of
16 alternating pairs faster). Without capabilities the same runs took
3.30 ms each (nine faster). An initial eight pairs measured 3.08 vs
2.85 ms and 3.27 vs 3.30 ms respectively. Both trials used the standalone
linker's fallback configuration. Six alternating boot pairs measured
1.612 vs 1.603 s (five faster), including a 6 ms earlier DATA mount.
Guest-init CPU through 3.45 s rose from 1.637 to 1.664 s.

Two diagnostic repeat boots of 3dcc9b08f measured the calling thread's
CPU time inside file syscall dispatch through approximately boot completion.
Across processes, `openat` used 910–932 ms for about 16,270 calls.
`newfstatat` used 201–204 ms, `faccessat` 175–182 ms and `readlinkat`
160–163 ms. These totals include timer overhead and overlapping work.
Successful opens under /system and /apex together accounted for 323–328 ms.

A regular open on a writable mount can reuse the final path lookup
when the host parent matches the searched directory and its creation
counter stays quiet through open. Ownership checks and translation
share the raw stat. The descriptor has its own stat for verity. A change
in device, inode or ctime triggers a permission check on that descriptor.
With the original bionic, 300 read-only open/close pairs across 300
mode-0444 files on a writable mount took 3.405 vs 3.235 ms of median
process CPU as uid 10111 and 3.059 vs 2.886 ms as root against ce3c2f03a.
The new build used less CPU in 15 and 16 of 16 alternating trials,
respectively. Each process ran one warm-up and five measured batches.

On the read-only image, regular-file admission and the translation check
reuse the path walk's original host stat. In 12 alternating pairs of standalone guests, median process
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

### Descriptor stat

A diagnostic boot recorded 255 `fstat` and 295 `openat` calls across
the five original `vdc` processes. A plain regular fd borrowed for I/O
already excludes typed and FUSE owners. Its stat skips their probes,
still reads fresh Darwin metadata and handles DMA markers.
Socket metadata is looked up only for host sockets.

In eight alternating standalone pairs, median guest CPU per 1,000
`fstat` calls on the translated `/system/lib64/libc++.so` fell from
0.760 to 0.293 ms. Opening, querying and closing it 1,000 times took
9.89 vs 10.40 ms. Both improved in every pair. The translated inode,
size, mode and ownership matched between builds (ADR 0012). This saving
alone accounts for only a fraction of a millisecond across five clients.

### Directory search

Each mount table remembers which path map entries already give the
canonical guest name for ownership checks. Bind aliases and private
mounts still resolve through the host path. A mount change invalidates
the decision. The owner and mode still follow the current inode and
metadata generation. In 12 alternating release comparisons, 10,000 key
lookups across five DATA paths including a user alias took a median
0.75 ms versus 2.98 ms with full resolution.

A path walk uses the directory type it just checked when either
`CAP_DAC_OVERRIDE` or `CAP_DAC_READ_SEARCH` permits traversal regardless of
owner and mode. Other callers still check guest permissions. Mount tables
without FUSE skip route lookup until the next mount change.

In ten alternating pairs of standalone guests, median process CPU per
1,000 `fstatat` calls on a directory six components below root fell from
8.35 to 4.91 ms. For `/system/etc/permissions/platform.xml`, stat took
1.00 vs 0.90 ms and open/close took 8.62 vs 8.53 ms. Each guest ran one
warm-up and five measured batches.

Between SystemServer's system_run and enable_screen, installd made 4,269
`newfstatat` calls per diagnostic boot. Their cumulative thread CPU was
77.4 and 84.4 ms on c246c902b, then 73.0 and 79.4 ms with the change.
The separate [repeat boots](../boot-status.md) had no profiling. Median
Zygote start also shifted from 947 to 931 ms, so the boot difference
cannot be attributed to installd alone.

### ELF path walks

The resolver reads the input one component at a time, stacking directory
bases and symlink targets ahead of the remaining input. It reuses one
host path buffer per walk and checks mounts and search permissions at
each component. Only actual links need fscrypt target handling.

Median guest CPU per 1,000 open/stat/close cycles against ecd8d7b57,
eight alternating pairs with five timed batches after warm-up:

| Path | Before | After |
| --- | ---: | ---: |
| `/system/lib64/libc++.so` | 9.852 ms | 9.619 ms |
| `/system/lib64/libc.so` symlink | 11.235 ms | 10.953 ms |
| `/apex/com.android.runtime/lib64/bionic/libc.so` | 10.143 ms | 9.816 ms |
| Missing library under `/system/lib64` (open only) | 1.219 ms | 1.076 ms |

All four improved in every pair. Including [four fixed mappings](performance.md#file-mappings)
of libc++ per open took 21.44 vs 21.58 ms (six pairs faster).

### Shared translation index

The [mapped index](../storage.md#lookup-order-in-linux-run) matched all
1,739 path links on the derived image and occupied 389,760 bytes.
In 16 alternating pairs against 680902095, each fresh guest opened,
statted and closed 320 distinct libraries in `/system/lib64` twice.
Median process CPU on the first pass fell from 10.426 to 9.778 ms
(14 pairs faster). The second pass was even at 3.189 vs 3.175 ms
(eight pairs faster). The host filesystem cache stayed warm.

On a mapped index miss, linux-run checks the original header before
probing individual links. In eight alternating pairs against a3ee3312c,
CPU for opening, reading a byte and closing 137 distinct image files
fell from 3.296 to 3.007 ms (all faster). For 137 shared libraries the
medians were 3.540 and 3.477 ms (six faster).

### Kernel file lookups

Path-only opens of directory-backed cgroup, proc and sys controls use
the same path reference transport as devpts. The host fd pins the parent
directory. The reference identifies the virtual child by name and inode
identity across dup, fork, exec and descriptor transfer. It never opens
a scratch file. A stale reference cannot serve as a directory fd.
Independent [control timestamps](https://github.com/hahnlee/aim/issues/3304)
are unsupported.

Read and write opens use an immediately unlinked POSIX shared memory
object per open description. It carries the control path, access flags
and offset across dup, fork, exec and descriptor passing. Independent
opens have separate positions. Guest mappings cannot access this page.
A separate per-boot POSIX shared memory table holds control values,
UIDs, GIDs and modes. Keys include the directory identity and control
name. Rename preserves the key. Cgroup removal frees its slots.
The table reserves 16,384 slots with a 65,516-byte value limit. Small
records stay inline. Larger values use sparse, double-buffered storage.
The creator unlinks the table at exit and runtime cleanup retires a
previous boot's name after a crash. Cgroup membership shares the table. Writers publish a bank of chunks
with one final header update. Internal records never appear in directory listings.
The runtime supplies file readiness because Darwin cannot poll a shared
memory descriptor directly.

Ordinary proc and sysfs opens store the serialized write handler, if any,
and immutable initial contents after the private shared header. Aliases
share the offset. Positional reads leave it unchanged, and reopening a
proc fd generates a new snapshot. Writes to comm, oom_score_adj, SELinux
attributes, uevent and FUSE abort act on the original target.
Timer slack, IPv6 numeric controls and memfd_noexec publish a scalar
reply. SELinux access publishes the fixed decision. Each reply resets
the shared position, so aliases can read it across fork without
truncating or rewriting a temporary file. Proc memory and the mappable
SELinux status page retain separate backing.

Directory checks reuse the current walk's kernfs stat and omit sysfs
listings. Opening a proc file canonicalizes its name once. Kernel file
writes gather the caller's buffers directly into the request.

Synthetic proc files, knobs and `/proc/PID/mem` install their final
descriptor kind before `openat` [publishes it once](https://github.com/hahnlee/aim/issues/3240).
A sibling cannot close the descriptor while the open is pending.
Transaction replies skip truncation of empty files. In 24 alternating
standalone pairs against 5957f5519, median process CPU for 500
open/close cycles on `/sys/fs/selinux/access` fell from 3.64 to 3.58 ms
(19 pairs faster). Including the request and reply took 8.91 vs 8.82 ms
(17 pairs faster). Each guest ran one warm-up and five measured batches.

### Peer identity lookups

The [process table](../guest-init-contract.md)
uses one growable `MAP_SHARED` file per boot. Its 2 KiB slots contain an
atomic selector and two copies. Each copy holds up to 988 bytes of
identity text. Longer group lists use continuation slots with a common
generation. The table lock protects publication, enumeration and reuse.
Init links remain available for bootstrap. Cgroup base records still use
eight read-only mapped views.

Six alternating repeat pairs used separate runtimes and clones of one
stopped DATA seed after warm-up. Median paired differences were −15.8 ms
to `sys.boot_completed` and −15.3 ms of guest-init CPU through 3.45 s.
DATA attachment moved by −1.9 ms and POSIX owner startup by +0.43 ms
(slower in all six pairs). In the last stopped pair, 61 regular numeric
credential files became one 240 KiB table. Both retained the init link.
The CPU sample excludes other processes.

### Binder sender credentials

The driver shares the immutable credentials captured at open across
transactions and forwarded calls. For nodes requesting a security context,
it copies the label directly into the zero-filled receive image. The NUL
and padding still occupy space even when the label is word aligned.

In 16 alternating release pairs of 20,000 small Mach round trips each,
median p50 fell from 10.71 to 10.56 µs (12 pairs faster). Caller CPU
rose from 2.60 to 2.75 µs per call. Worker CPU was 7.44 vs 7.45 µs.

Four alternating Binder trace pairs against 5e617f3d4 changed only
guest-init. Median time for the SystemServer main thread's 195 synchronous
`IServiceManager.addService` calls fell from 17.38 to 15.89 ms, faster in
three pairs. About 170 calls fall between package and ActivityManager
readiness. Delivery took 3.59 vs 3.29 ms, faster in two pairs.

The same traces measured 19.05 vs 18.11 ms across 61 `IIdmap2.verifyIdmap`
calls. Delivery and return together took about 0.04 ms on both builds.
The middle span includes waking the server and its work. Separate syscall
traces on b98860fed measured 148 opens across idmap2d threads in this
interval, taking 10.6–11.0 ms in aggregate (7.4–7.7 ms CPU). These times
overlap.

Eight untraced pairs split evenly on boot time. In four more pairs with
the previous runtime moved aside before each launch, boot fell from
2.082 to 2.025 s (all four faster, including a 2.283 s control).
Guest-init CPU through 3.45 s rose from 1.155 to 1.190 s in this series.
A fixed window includes more post-boot work on earlier finishes. In the
first 900 ms after estimated boot completion, CPU was 397 vs 402 ms
without cleanup and 397 vs 394 ms with cleanup. These runs establish
neither a repeat boot speedup nor a CPU saving.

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

The guest VM walk pins registered kernfs tables and omits regions within
their host address ranges from maps, smaps and smaps_rollup. Guest aliases
such as mapped argument pages remain visible. In two diagnostic boots,
SystemServer scanned about 170,000 pages in each of two sparse kernel
tables before reaching the resident limits. Page accounting took 44.0 and
44.7 ms with the tables visible, and 6.1 and 6.0 ms after excluding them.
The first diagnostic also recorded slow individual ranges.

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

### Kernel tables in the VM walk

The maps and smaps walk steps over the runtime's kernel tables. It used
to query them and drop the result. Each table reserves 4.6 GiB, and
Darwin took 5.2 to 8.0 ms to count the pages of one in SystemServer. A basic region
query finds the next mapping below a table without counting pages. In
eight interleaved diagnostic boots SystemServer's smaps open fell from
22.4–26.2 to 13.8–14.4 ms.

In 32 interleaved restarts SystemServer entry to PackageManager start
fell from 112 to 103 ms (30 pairs faster) and median boot from 1381 to
1366 ms (25 faster, median pair difference 9 ms). In 24 fresh pairs
Zygote to boot completion fell from 1156 to 1140 ms (20 faster). The
fresh total also moved with odsign key setup and shows no reliable size.

### Sharing of mapped BPF objects

A mapping of a BPF object, like any second view of existing memory, keeps
which parts of its source fork children share. The layer read that from
`proc_regioninfo`, which also counts the pages of the source's whole
entry. A BPF object lives in one of the kernel tables above, so the two
mappings of a ring buffer SystemServer opens took 4–5 and 7 ms. It now
asks `mach_vm_region` for the inheritance alone. In 48 alternating pairs
(2026-12-22) SystemServer reached PackageManager 14–15 ms sooner in every
pair. Work in parallel absorbs part of that: Zygote start to boot
completion fell by a median of 5.7 ms on restarts (20 of 32) and 9.6 ms
on fresh boots (12 of 16), and the change in total boot time was within
the variation between runs.

### Synthetic file reads

An open synthetic /proc or /sys file keeps the mapping of its shared
object until its last alias in the process closes. Each read used to map
and unmap the whole object. SystemServer reads its 3.3 MB smaps about
1 KB at a time before PackageManager starts. In eight interleaved
diagnostic boots those 3,250 reads fell from 18.8–25.3 to 6.2–8.1 ms.

In 32 interleaved restarts SystemServer entry to PackageManager start was
shorter in every pair. Median boot fell from 1390 to 1377 ms (27 pairs
faster, median pair difference 15 ms). In 48 fresh pairs Zygote to boot
completion fell from 1150 to 1140 ms (39 faster), while the total was
1745 vs 1740 ms (28 faster), within the odsign key setup variation.

### Volumes beside DATA

/metadata and /cache share the host volume of /data, and the ABI used to
treat their files as DATA. The original fstab gives `fsverity` and
`fileencryption` to /data alone. Files on the other two now take no verity
admission or encryption policy lookup, their verity and fscrypt ioctls
return EOPNOTSUPP, and rename or link between the three returns EXDEV.

Zygote preload maps about 90 aconfig storage files from /metadata. Each
mapping took two round trips to the verity owner, about 80 µs in total,
and now takes about 7 µs. All mmap calls in preload fell from 10.4–11.7 to
3.9–4.7 ms in diagnostic restarts.

In 32 interleaved restarts preload fell from 166.5 to 160.5 ms (27 pairs
faster) and odsign started 7.9 ms earlier (26, median pair difference). In
24 fresh pairs preload fell from 166 to 156 ms (19) and odsign started
23.4 ms earlier (23). Boot completion was 8.3 ms faster on restart (18 of
32) and 20.1 ms fresh (15 of 24), within the variation of later stages.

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

Large reports group mappings into batches at VMA boundaries. Up to
four workers including the caller take the largest remaining batches first.
The caller joins all workers and emits results in address order.

In three alternating diagnostic pairs against 2ffe4fee4, SystemServer's
page scan took 7.21 vs 11.19 ms and full `smaps` generation took 17.42 vs
21.18 ms. In eight alternating standalone pairs with 32 sparse mappings
of 2,047 pages each, a full read fell from 12.12 to 6.91 ms. Host CPU
per guest rose from 370 to 377 ms including startup and seven reads
each of `smaps` and `smaps_rollup`. Guest thread clocks omit host workers.

### Mapped file identity

Inverse mount lookup borrows both root paths, checks an identical root
once and formats only the winning guest path. With 1,024 mappings of
`platform.xml`, median process CPU against 1efe37640 fell from 2.16 to
2.03 ms for maps, 5.94 to 5.81 ms for smaps and 5.70 to 5.58 ms for
smaps_rollup. All eight alternating pairs improved, with five timed
reads after warm-up. Both full reports named all 1,024 mappings.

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

## Permission to change a directory

mkdir, mknod, symlink, link and rename search every directory of their paths
and need write and search permission on the directory they change, as open
and unlink do. An existing name is EEXIST before either check, and on a
read-only mount. rename also honours a sticky directory for its source and
for a target it replaces, needs write permission on a directory that changes
parents, and refuses `.`, `..` and mount points with EBUSY. utimensat sets
times only for the inode's owner or CAP_FOWNER; a writer may set both to now.

GMS (its own uid) no longer makes `files`, `shared_prefs` and `databases` in
the data directory of the services framework, which is 0700 and of another
uid. In a boot with Settings, Chrome, Messages, Play Store and Photos
started, that was the only access newly refused.

Guest CPU of a privileged caller, two alternating boots each (#3419):

| Operation | Before | After |
|---|---:|---:|
| rename in one directory | 34.0 µs | 48.6 µs |
| mkdir and rmdir | 84.9 µs | 90.4 µs |
| link and unlink | 197.5 µs | 203.9 µs |
| symlink and unlink | 74.0 µs | 74.8 µs |
| utimensat | 7.7 µs | 14.3 µs |
| futimens | 4.4 µs | 10.2 µs |

## Directories a walk passes

A path walk remembers the directories of the data filesystem and `/dev` it
passes, as Linux's dentries do, instead of an lstat for each. The inode table
shared by the guest's processes holds a generation per directory (4,096 slots
by inode number, where a collision costs a lookup). Removing or renaming a
directory, or changing its owner, mode or encryption policy, moves it, whether
the guest or guest-init does so. The recorded owner, mode and policy stay valid with it too, where an
entry made in the directory used to void them. The last component is always
looked up. While a key is absent, as during a restart until the user is
unlocked, data directories are remembered only below an encrypted directory
whose key is present: nothing there can be locked, so only `/data` and the
directory with the policy cost an lstat.

A host program that removes or renames a guest directory by itself moves no
generation. The walk may then still check that directory's permissions, but
the operation uses the host path and misses it there.

The image's directories and links are remembered per process. One restart
looked up about 11,000 of them for the first time, 74 ms of elapsed time over
all processes, but only 4 ms in zygote and 2 ms on the SystemServer main
thread, so a cache shared by all processes could shorten a boot by no more than
that. The costliest lookup was `/proc/self/fd/N`, which bionic's `realpath`
reads: 7,600 of them took 132 ms, as an unprivileged process stat'ed the
runtime directories behind its own `/proc` directories. A process now searches
its own `/proc/<pid>`, `fd` and `task` without that, as Linux always lets it,
and 7,300 took 62 ms (one diagnostic restart each). With the data directories
remembered while a key is absent, restarts took 1280 vs 1288 ms at the median
of eight alternating pairs, whose samples overlap.

A chmod to the recorded mode no longer stores the attribute again.

The same table holds the owner and mode last read of an inode (16,384 slots by
device and inode number, valid while its ctime or generation is), so a process
started by an exec does not read again what another process read. A process
that dies while it fills a slot loses that slot for the runtime's lifetime.
bionic checks access to each of the 353 property files in every process an exec
starts: the first pass takes 755 µs instead of 1615 µs and the whole exec 6.9
instead of 8.1 ms (medians of four alternating boots). Fresh boots completed in
1552 (1503–1598) vs 1573 ms (1484–1672) at the median of twelve pairs; restarts
did not change (1335 vs 1337 ms, eight pairs).

Guest CPU of a privileged caller five to eight directories deep, two
alternating boots each:

| Operation | Before | After |
|---|---:|---:|
| create, close and unlink | 110.0 µs | 84.0 µs |
| mkdir and rmdir | 91.0 µs | 63.8 µs |
| rename in one directory | 49.0 µs | 36.2 µs |
| link and unlink | 204.7 µs | 189.1 µs |
| symlink and unlink | 75.7 µs | 50.6 µs |
| utimensat | 14.4 µs | 12.9 µs |

Eight alternating pairs of fresh boots completed in 1665 (1640–1757) vs
1621 ms (1577–1950) at the median.

## Kernel directory search

The sysfs root, its `fs` directory and the SELinux mount skip regular
control probes. Their recorded directory modes and the access transaction
are unchanged. Against fbd5e4a20, median guest process CPU for 500
open/close pairs on `/sys/fs/selinux/access` fell from 9.85 to 3.78 ms.
Including a service manager access request and checking each reply took
14.30 vs 8.04 ms. All eight alternating pairs improved in both tests.

In two separate Binder trace pairs, the SystemServer main thread's 195
synchronous service registrations took 19.53 and 18.59 ms vs 15.51 and
15.51 ms. Time from delivery to reply fell from 15.60 to 12.19 ms
at the median. Untraced full boots were slower in four of six pairs.

## Descriptor links

Procfs handles its dynamic self links and skips regular control lookups
for `/proc`, PID directories and their `fd` and `task` directories.
Directory search still checks recorded modes and process visibility.
Against ae3bc9f14, median guest CPU for 1,000 verified descriptor readlinks
fell from 15.48 to 3.34 ms for platform.xml, 14.71 to 2.62 ms for liblog.so
and 15.40 to 3.21 ms for the benchmark under /data (five batches after
warm-up, all eight alternating pairs faster).

Across six alternating boot pairs, Zygote start to SystemServer setting
`sys.system_server.start_count=1` fell from 469.7 to 435.0 ms. Zygote
itself started 19.6 ms earlier, so the full boot delta includes other
variation. Guest-init CPU through 3.45 s rose from 1,382 to 1,402 ms.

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

A link names the mount the process opened files through, as d_path does.
The host gives only the file, which a bind shows at a second path: a bind
the process opened nothing through does not name it, unless it is mounted
below one it did (`/data/user/0`). Files under `/data/user_de` no longer
read as `/data_mirror/data_de/null`, which an app cannot search. Before,
bionic's `realpath` failed on them, and Play services could not load its
Cronet library. Two mounts of one file that a process uses both of still
read as the deeper one.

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

When a policy key is absent, directory walks now keep the host C
string only for locked directories and reuse its allocation to track
unlocked subtrees. In ten alternating release pairs on 0f7a9e4ad,
thread CPU for 1,000 open/close cycles below an unlocked directory
with another tree locked fell from 26.43 to 26.35 ms (all ten faster,
five batches after warm-up). This did not consistently shorten boot.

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
