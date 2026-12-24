# First boot, CPU time and memory

[Boot status](../boot-status.md)

## Cumulative comparison

Four serial headless ABBA/ABBA pairs compared 2e3fc8037 with 5ffd38e80
on disposable clones of one stopped DATA volume. Median guest-init
time to sys.boot_completed=1 was 1,536 vs 1,527 ms (3/4 faster).
At the LMKD completion marker, median SystemServer CPU was 1.067 vs
1.058 s. Tree CPU including exited children was 5.345 vs 5.347 s and
summed footprint was 1,414 vs 1,423 MiB. Each resource metric improved
in only two pairs. This small restart sample does not establish overall
CPU or memory savings. All eight boots completed odsign verification
and BPF loading with a single SystemServer start.

## BPF map access

An open description retains the object ID, access mode and first validated
map. Dup shares it. Descriptor import recovers identity and access from
the inherited handle. The fork receipt stores no map pointer. Updates
still check the shared freeze bit and operations still lock the map.

Across 16 alternating pairs against 2f45bb5fd, the median cost per array
lookup over 20,000 calls fell from 1,438 to 86 ns on the creation fd
and from 15,635 to 86 ns on a reopened pin. All pairs improved. In 64
serial boots, guest-init medians were 1.877 vs 1.856 s with empty DATA
and 1.500 vs 1.501 s on restart. SystemServer retired fewer instructions
at completion in 25 of 32 pairs. Median init waits for bpf.progs_loaded
were only 4–5 µs on both builds.

With both archive changes included, 12 alternating pairs of clones of
one stopped DATA volume against 6c7459cb4 gave guest-init medians of
1.505 and 1.507 s. Median paired SystemServer CPU changes were −47 ms
one second after completion and −239 ms at 60 s. At 60 s the live tree
used 22 MiB less summed footprint and 0.38 s less CPU by median paired
difference. Including exited children changed the CPU delta to +0.53 s.
At 10 s it was +1.07 s. These runs do not demonstrate a consistent
whole-boot or total CPU reduction.

In a separate 14-pair comparison of BPF changes alone against 2f45bb5fd,
median paired total CPU changes were +69 ms at boot completion, −219 ms
at one second, −347 ms at three seconds and +350 ms at ten seconds.
At ten seconds SystemServer used 201 ms less CPU and 2.87 MiB less
footprint, while the tree used 28 MiB more. The process mix at completion
varied even on clones. These are snapshots of overlapping startup work.

Reversing the starting order in 12 more clone pairs, total CPU fell by
38 ms at completion and 345 ms one second later by median paired
difference. SystemServer instruction counts at completion fell in all
12 pairs. The lower CPU cost at one second reproduced in both orders.

## APK member index

Native library lookup checks the final 22 bytes before searching the ZIP
comment window. ZIP32 local offsets and stored lengths occupy eight bytes
per entry. Empty and compressed entries still delimit the preceding member.
Address arithmetic widens to 64 bits before adding the local header.

Across 245 image APKs with 168,041 entries, requested reads fell from
25,417,493 to 15,333,648 bytes and combined index capacities from
4,032,984 to 1,344,328 bytes. With the files open and one warm-up per
build, median elapsed time per pass fell from 1.740 to 1.258 ms in 16
alternating pairs, all faster. These totals describe the corpus, not
simultaneously resident memory. Four separate diagnostic boots through
ten seconds after completion recorded 96 archive scans and 423,876 entries.

In 64 uninstrumented serial headless boots against 6c7459cb4, guest-init
medians were 1.808 vs 1.802 s with empty DATA and 1.469 vs 1.461 s on
restart. Only 15 of 32 pairs were faster. Summed CPU including children
was lower in 20 pairs. The local savings have no clear boot-time effect.

When no open record exists, executable mapping checks the first 20 bytes
before reading a whole file for ELF analysis. A definite non-AArch64
result goes straight to archive lookup. A short or failed probe keeps
the previous path. In 16 alternating pairs on a 128 MiB sparse non-ELF
file against 24b763b2e, median source selection took 9,969 vs 40 µs and
peak test process footprint was 130 vs 2 MiB. The NDK APK test compares
the same library's sites on both standalone and embedded descriptors.
Four diagnostic boots did not encounter this path. All 32 separate
headless boots completed, with no boot speedup attributed to this change.

## Verity identity batches

Fork admission and bulk unmap transfer the existing 80-byte frames in
bounded groups. The receiver checks peer liveness on each read, rejects
descriptors and duplicate identities, validates every frame and stops at
the advertised count before the handoff. A split frame can span reads.

Against 01ec9b0a3, eight alternating pairs per DATA state with temporary
timing around the fork lease request reduced the median of per-boot
Zygote medians from 319 to 78 µs with empty DATA and 350 to 81 µs on
restart. All 16 pairs improved. The median batch contained 90 identities.

In 64 separate uninstrumented headless boots, median guest-init time
moved from 1.850 to 1.825 s with empty DATA (9/16 pairs improved) and
1.483 to 1.474 s on restart (10/16). At completion, summed CPU time
including children moved from 6.189 to 6.218 s and 5.353 to 5.266 s.
A second build comparison (32 boots) gave 1.809 vs 1.822 s with empty
DATA and 1.445 vs 1.434 s on restart. The lease improvement was more
consistent than the end-to-end change.

On 12 pairs of identical DATA clones, median paired changes at 60 s
were −3.04 CPU seconds including children and −14.5 MiB summed
footprint. Child CPU exceeded 30 s in nine control runs and five
candidate runs. Median live-process CPU rose from 75.8 to 80.6 s.
This workload mix does not establish a system-wide CPU or memory gain.

## Executable module lifetimes

[Executable module diagnostics](https://github.com/hahnlee/aim/issues/3328)
keep disjoint address ranges sorted by address. Partial unmaps retain the
original symbol offset. The private fork record carries that offset and the
optional file offset. Translated names share storage with the runtime and
diagnostics format offsets only when reporting a PC.

Against 2e3fc8037, a guest repeatedly mapped the first page of
system/lib64/libc++.so private RX, checked the ELF header and unmapped it.
Median Darwin peak footprint from /usr/bin/time -l was 4.86 vs 3.97 MiB
at 10,000 cycles and 39.01 vs 3.95 MiB at 400,000 cycles (six pairs each).
At 100,000 cycles, twelve pairs gave 13.72 vs 3.97 MiB and median thread
CPU of 405.16 vs 395.50 ms. This measures one process under mapping churn.

After warmup, 64 serial headless boots gave median guest-init times of
1.795 vs 1.802 s with empty DATA and 1.455 vs 1.449 s on restart.
Median paired changes were −1.47 and +1.30 ms. At completion the summed
footprint medians were about 8 MiB higher in both groups. These results
do not establish a system-wide memory or boot improvement.

## Translation index fields

Entry lookup borrows the digest and summary while the mapped index or
link target is alive. Digest-only callers copy just the digest. In 12
alternating pairs, 100,000 pre-open lookups of system/lib64/libc++.so
took a median 53.615 ms versus 56.677 ms on c301dfc92. All pairs improved.

Across 32 serial headless boots after warmup, empty DATA and restart
medians moved from 1.791 to 1.777 s and 1.448 to 1.442 s respectively.
Only 4/8 and 3/8 pairs improved. Zygote running to SystemServer start
count moved from 349.1 to 347.8 ms and 359.3 to 358.9 ms. These runs
do not establish a boot speedup.

## Write protection checks

For mprotect adding write permission, one Mach region whose maximum
protection includes write can establish eligibility for the entire range.
Other requests still check shared mappings individually. A regression test
places a sealed memfd after a writable page and checks EACCES across both.

On the first 16 KiB of a populated 16 MiB private anonymous mapping,
median thread CPU for 1,000 repeated writable requests fell from 6.700
to 0.748 ms across 12 pairs. Alternating read-only and writable permissions
for 1,000 cycles took 1.954 vs 2.050 ms. Against 569f5567a, 48 serial
headless boots with reversed order in the second half gave 1.751 vs
1.748 s fresh and 1.428 vs 1.434 s on restart. Of 12 pairs per mode,
six fresh starts and five restarts improved.

## Memfd shared views

The source consists of shared Mach entries. Views request shared
inheritance directly. To check write access, the runtime reads current
protection with a basic Mach region query and verifies that the returned
range contains the source address.

In 12 alternating pairs on a populated 2 MiB memfd, median thread CPU
for 2,000 one-byte positional writes fell from 8.485 to 5.720 ms. For
500 shared 16 KiB mappings with access and unmap it fell from 3.505 to
2.363 ms. Both improved in every pair. Against e9e862406, four pairs
per boot mode gave mixed median boot times (1.764 vs 1.783 s fresh,
1.428 vs 1.411 s restart). Live process CPU at the LMKD marker fell
in all eight pairs (5.186 vs 5.149 s fresh, 4.366 vs 4.321 s restart).

## Process record mapping

Every loaded program exposes its live argument and environment strings
through shared process record pages. The arena uses MAP_SHARED, so the
loader can pass VM_INHERIT_SHARE directly to mach_vm_remap. Previously
it queried PROC_PIDREGIONINFO for the source, including resident page
accounting for the large arena, to recover the same inheritance. General
mremap still handles mixed inheritance region by region.

In four diagnostic boots per build, median elapsed time for this remap
fell from 6,559 µs (695 calls) to 3 µs (694 calls). The release comparison
below used separate, uninstrumented builds and the same Android image.
The baseline includes the watcher and atomic path map fixes (2cc0d6092).
After a warm-up per host build, each ABBA block ran serially. Each new
volume was immediately restarted with the same build.

| Guest-init marker or interval | Before | After | Faster pairs |
| --- | ---: | ---: | ---: |
| Empty DATA to Zygote | 703 ms | 611 ms | 16/16 |
| Empty DATA to boot completion | 1.973 s | 1.764 s | 16/16 |
| Restart to Zygote | 541 ms | 452 ms | 16/16 |
| Restart to boot completion | 1.660 s | 1.435 s | 16/16 |
| Cloned DATA to boot completion | 1.658 s | 1.495 s | 8/8 |

On restart the Zygote-to-SystemServer interval fell from 458 to 360 ms.
The launch command through the LMKD marker took 1.731 vs 1.485 s.
Across eight additional pairs cloned from the same stopped volume,
60-second live CPU time was 52.24 vs 52.04 s and footprint was 4,355
vs 4,400 MiB (149 vs 151 processes). The live process sets varied.
These measurements establish a startup gain without a consistent
60-second resource reduction.

A second series against 25c6c6f1c included both fixes and reversed
the order to BAAB. Median empty-DATA boot went from 2.013 to 1.751 s
and restart from 1.647 to 1.428 s. All 32 pairs improved. The 16 new
restarts ranged from 1.400 to 1.478 s. From launch to LMKD notification,
restart took 1.724 vs 1.479 s. At that marker the median sum of live
CPU time and reported child CPU time was 5.61 vs 5.16 s on restart.

Eight matched clone pairs in this series took 1.643 vs 1.483 s. At
60 seconds the median live count was 151 on both builds, CPU time
53.07 vs 52.51 s and physical footprint 4,370 vs 4,412 MiB. The
increase in footprint appeared in seven pairs. A sub-1.5 s restart
is not guaranteed: two clone runs in the first series exceeded it.

## Native runtime comparison

On 2026-12-19, release builds 5fa5fd07c and 4c31169cd ran serially on
the same Mac and Android 16 image. After warming each host runtime,
the order alternated ABBA. Each fresh start used a new DATA volume,
immediately restarted with the same build. A separate series cloned one
stopped volume before every start. All 80 headless runs reached
`sys.boot_completed=1`, passed odsign verification and detached DATA.

| Median from guest-init to boot property | Before | After | Faster pairs |
| --- | ---: | ---: | ---: |
| Empty DATA | 2.003 s | 1.990 s | 11/16 |
| Restart | 1.633 s | 1.644 s | 8/16 |
| Identical DATA clones | 1.713 s | 1.696 s | 5/8 |

No consistent boot speedup. Property preparation was shorter in all 32
fresh/restart pairs, but only by 2–3 ms at the median.

At 60 s after LMKD boot completion, the median live process count in
the cloned runs was 150 for both builds. The sample sums Darwin
`proc_pid_rusage` counters over the live aimctl process tree. CPU is
cumulative user plus system time excluding exited children. Summed
physical footprint is not a measurement of free memory on the Mac.

| Median at 60 s | Before | After | Lower pairs |
| --- | ---: | ---: | ---: |
| Physical footprint | 5,220 MiB | 4,472 MiB | 8/8 |
| CPU time | 71.17 s | 67.18 s | 7/8 |
| Retired instructions | 450.4 billion | 432.0 billion | 8/8 |
| Package idle wakeups | 51,099 | 28,242 | 8/8 |

At the LMKD marker footprint first rose from 1,237 to 1,389 MiB on
clones. Matching WebView zygote PIDs showed 4 vs 158 MiB then, and
430 vs 157 MiB one second later. The entire tree at one second used
3,254 vs 2,868 MiB. At 60 s WebView zygote and the WebView APK process
each accounted for about 273 MiB of the reduction. CPU time fell from
1.93 to 0.66 s for the lock holder and 5.58 to 4.69 s for guest-init.

One additional 10-minute run per build used the same clone, new build
first. Between minutes 5 and 10, guest-init averaged 2.031% vs 0.471%
of one CPU core and 562.8 vs 57.6 package idle wakeups per second
(baseline vs new). At 10 minutes the full process tree used 5,057 vs
4,469 MiB across 151 vs 152 live processes. These are single observations.

A separate smoke check rebuilt after the procfs test change in a90c73489.
The first launch of that host build took 2.672 s on empty DATA, including
1.452 s to Zygote. Four more empty volumes on the same build gave a
1.974 s median. The paired measurements above exclude first launch of
each host build. They include first boot of Android on empty DATA.

## Private executable mappings

For copied mappings the host reads the file range directly into the new
writable mapping. Only a successful read proceeds to rewriting. EOF padding
stays zero. A protected read authenticates the range before copying it.
The separate fault-driven verity path is unchanged.

In serial headless boots from clones of the same stopped DATA, the Darwin
physical footprint of `webview_zygote` fell from 432.4 to 159.7 MiB
(peak 432.7 to 160.0 MiB). The old process retained 272.5 MiB of empty
large malloc regions. This is one process, not a system-wide RSS sum.

## ELF analysis

The translator filters groups of four A64 words using the bits common to
each family, then classifies candidate words and the tail individually.
The pinned Trichrome arm64 member produced identical site records for all
9,241 locations. Across 12 alternating pairs, median thread CPU for analysis
fell from 37.12 to 14.13 ms, excluding file reads, hashing and patching.
A cache hit bypasses analysis entirely.

## Branch islands

Darwin may place an anonymous mapping far from its hint. The patcher checks
the address before creating an alias and tries the low end of the branch
window if the hints near the image fail. Unreachable sites still trap.

First-fit placement packs mappings together, so nothing may be free beside
a large library. An address space reservation of 64 MiB or more without a
hint therefore gets an island just before it. The library WebView uses has
136 MiB of code inside such a reservation, made by zygote. In a boot, 6,641
of its 9,241 sites trapped, or all of them, and now 274 do, past the
branch's reach. Three boots each, alternating, three cold starts of Messages
per boot (its first screen is a WebView page), medians, CPU five seconds
after the start:

| | Before | After |
| --- | ---: | ---: |
| Start | 383 ms | 170 ms |
| CPU, Messages | 2.14 s | 0.78 s |
| CPU, WebView renderer | 5.50 s | 0.86 s |

Boot time and memory are unchanged.

In 12 alternating pairs from a stopped DATA clone, median CPU used by
`webview_zygote` by ten seconds after boot fell from 137 to 61 ms,
and retired instructions from 1.46 to 0.59 billion. The footprint stayed
near 160 MiB. In an isolated rewrite of 9,241 Trichrome sites with both
sides reserved beyond branch range, CPU fell from 45.62 to 11.97 ms.
With space beside the image the same test took 2.83 and 2.84 ms.

## Syscall dispatch

The Rust dispatcher samples an atomic socket-close generation on entry
and return. Drains still serialize and acknowledge only the generation
seen before the drain. A concurrent close stays pending (#1229).

On the M6, an arm64 guest replayed the 49,129 offsets recorded for
`netd.o` during [BPF loading](timeline.md#early-service-waits). Median
process CPU in eight alternating pairs against b68a5ea30, with five
timed batches per guest after warm-up:

| Operation per offset | Before | After |
| --- | ---: | ---: |
| Held `lseek(SEEK_CUR)` | 1.473 ms | 1.232 ms |
| `SEEK_SET`, `SEEK_CUR`, 4 KiB read | 7.047 ms | 6.327 ms |
| Copy the same ranges from one private file mapping | 1.345 ms | 1.341 ms |
| Assembly-only `getpid` control | 0.076 ms | 0.076 ms |

Times cover a whole batch. Both seek workloads improved in every pair.
The mapping includes map and unmap per batch. It tests an alternative
access pattern, not an Android loader change.

### Guest pathname copies

The runtime publishes newly copied bytes in a vector only after a complete
fault-checked transfer. It searches each initialized pathname chunk with
Darwin `memchr`, stopping at the same page boundaries as before.

Against 4885dc635, eight alternating guest pairs measured CPU for 30,000
`readlinkat` calls with a zero output size. Each returned EINVAL after
copying the path, before filesystem lookup. Median times across runs
(five batches after warm-up) were 1.207 → 1.090 ms for 15 bytes,
1.820 → 1.109 ms for 111 and 11.656 → 4.455 ms for 1,023.

## Private memory barriers

For private expedited membarrier, a parked guest thread can synchronize
through its wait word. A successful compare-exchange acquires the park
entry and releases to the exit swap, including through a wake. This leaves
the wake token intact. A blocking epoll kevent with host-only buffers also
publishes a wait word. The peer acquires the barrier through an exit swap
before copying events to guest memory. Running peers and SYNC_CORE still
use Mach.

In four instrumented boots, alternating the kevent shortcut across calls
within each process gave median SystemServer peer walk times of 80.4 µs
without it (421 calls) and 15.7 µs with it (423 calls). The latter avoided
a median 65 Mach state queries. These samples cover private memory barriers
with more than 25 thread table entries, including work after boot until
shutdown. They measure the walk, not the full syscall or role service.

In two diagnostic boot pairs against 6141ca81e, the SystemServer main
thread spent 9.13 and 9.49 ms on private barriers between PMS and AMS
readiness, then 7.77 ms in each candidate. Of 12,404 and 12,329 peer
checks, 2,728 and 2,699 synchronized through the wait word. In six
separate uninstrumented pairs guest-init CPU through 3.45 s was 1,402
vs 1,435 ms (three lower).

## SystemServer main-thread ioctls

In the [four syscall samples](files.md#file-opens), BINDER_WRITE_READ
used 5.3–6.3 ms of CPU and 72–144 ms elapsed. ASHMEM_PIN,
called 2,162–2,166 times, is [now cheaper](#ashmem-control-mapping).

Four separate headless Binder traces at 1eb895fef followed synchronous
transactions from the SystemServer main thread through the end of trace
collection shortly after boot. Summed request-to-reply time was 20–25 ms
for IServiceManager (292–296 calls), 15–26 ms for IIdmap2 (85–86) and
13–32 ms for IInstalld (7). First boots also spent 15–17 ms on a single
IKeystoreMaintenance call. Driver delivery accounted for under 0.04 ms
per boot for IIdmap2 and IInstalld individually. This leaves target wake,
service work and nested calls in the measured interval. These traces
have different endpoints from the syscall samples and cannot be added.

### Ashmem control mapping

The descriptor table holds a region's identity and its control pages,
mapped by the first request that needs them and shared by the duplicates
of the descriptor. A request runs under the descriptor's slot borrow
instead of a duplicate, and `fstat`, `fd` links and the I/O paths identify
a region without a host call. The pages stay mapped until the last
descriptor in the process closes, so they show in `/proc/<pid>/maps`
for that long. `fstat` no longer maps them.

Per call in a guest benchmark (ABBA boots, medians of three runs per boot,
against 0745d1c4d):

| | before | after |
| --- | --- | --- |
| first region of a process | 77 µs | 12 µs |
| pin of a pinned region | 2.7 µs | 0.06 µs |
| unpin and pin | 6.5 µs | 0.33 µs |
| `ASHMEM_GET_SIZE` | 3.0 µs | 0.05 µs |
| `fstat` | 2.9 µs | 0.64 µs |
| map and unmap | 9.2 µs | 2.0 µs |
| open, size, map, pin, unmap, close | 23 µs | 11 µs |

Median time to boot completion over eight alternating pairs per mode was
1,498 vs 1,484 ms on first boot and 1,310 vs 1,306 ms on restart: within
the spread of the samples.

In Time Profiler samples of restarts (two before, three after), from the
start of SystemServer to boot completion, ashmem fell from 15 to 0.3 ms on
its main thread and from 22 to 1.3 ms in the whole process. Its
`/proc/<pid>/maps` grew by about 110 of 7,700 lines.

## Binder worker CPU

One diagnostic boot sampled 55,296 completed receive iterations in the
first 3.3 s of worker activity. Mach exchange and message decoding
accounted for about 49% of worker CPU, request preparation 8% and driver
execution including resumed calls 34%. These include timer overhead.
99.3% of requests carried only inline bytes. Using simple Mach messages
for those left median p50 at 11.21 µs in 12 alternating pairs, so the
transport format stayed unchanged.

With reply queue reuse alone, 20 alternating pairs of 20,000 small calls
against 3b1dcf0b1 measured the same p50 (11.21 µs). Median p90 fell from
15.42 to 15.29 µs (15 pairs faster). Worker CPU per call went from 7.889
to 7.856 µs, lower in only nine pairs.

Across eight boot pairs, median worker CPU to estimated boot completion
was 127 vs 125 ms (baseline vs candidate), then 244 vs 239 ms in the
following 900 ms. Over the first 3.45 s it was 452 vs 470 ms and total
guest-init CPU was 1,552 vs 1,597 ms. The fixed window includes varying
amounts of post-boot work.

### Mach receive costs

Two diagnostic boots timed the first 4,608 successful receives on each
of 12 workers. Subtracting the mean cost of adjacent thread CPU clock
reads (144 and 147 ns), decoding the Mach envelope fell from about 266
to 38 ns per receive when borrowing inline bytes. These estimates exclude
Binder ioctl parsing. The Mach trap, including a combined reply when
present, took 4.02 vs 4.07 µs of CPU. Skipping unused audit trailers on
thread ports did not produce a measurable kernel saving.

In 20 alternating pairs against 95d8ec2c4, 20,000 small calls per run
measured median p50 at 11.23 vs 11.10 µs and worker CPU per call at
7.881 vs 7.825 µs. Each metric improved in 12 pairs.

Across 16 boot pairs, worker CPU in the first 3.45 s fell from 475 to
463 ms (11 pairs lower). Through estimated boot completion it was 126 vs
125 ms, then 253 vs 248 ms in the following 900 ms. Boot time showed
no clear improvement. The median paired difference was +5 ms.

## DATA writes

A writable description holds a writer lease, which is granted only for a
file without verity and which an enable cannot pass. Its reads and writes
therefore look no proof up. The lease is a shared open-file-description lock
on a byte for the inode in one of 64 lock files, so taking one costs 5.5 µs
with the open and close of the lock file, with none or 4,000 others held (one
lock file for all took 47 µs at 4,000), and asks no other process.

Guest CPU per call on a DATA file, best of nine batches in each of two
boots per side, alternating (2026-12-22):

| Call | Before | After |
| --- | ---: | ---: |
| `write`, 100 bytes | 4.90 µs | 1.32 µs |
| `write`, 4 KiB | 4.96 µs | 1.38 µs |
| `pwrite`, 4 KiB | 4.77 µs | 1.43 µs |
| `pread`, 4 KiB, `O_RDWR` | 1.21 µs | 0.61 µs |
| `read`, 4 KiB, `O_RDWR` | 1.78 µs | 0.94 µs |
| `pread`, 4 KiB, `O_RDONLY` | 1.21 µs | 1.23 µs |

The guest's system time until 7 s after boot completion was a median 20.2 s
instead of 21.5 s in five boots per side; the ranges overlap (17.7–21.1
against 20.5–22.7).

Truncation skips mode publication on files without set-ID bits.
Across 12 alternating pairs, CPU for 1,000 unprivileged size changes
fell from 28.65 to 15.48 ms.

Single-buffer regular file reads use Darwin read or pread after the
existing offset and verity checks. In 12 alternating pairs of 32,768
cached 4 KiB reads, host thread CPU per call fell from 410 to 372 ns
sequentially and 346 to 307 ns at a fixed offset. In 16 serial boots
against 8ba6793df, median guest-init time was 1.943 vs 1.907 s fresh
and 1.645 vs 1.677 s on restart. Overall boot impact is inconclusive.

A write drops S_ISUID and S_ISGID, so each descriptor keeps the mode its
last write found, until a guest-wide epoch moves. Only recording a mode with
one of those bits on a regular file moves it; every created file, chown and
chmod used to, and the next write of each descriptor in the guest then read
its inode's attributes again. A `pwrite` of 100 bytes after a chmod of
another file takes 1.4 µs more than the chmod alone, where it took 6.4 µs
(five boots per side). In ten further boots, five per side, guest CPU
until 7 s after boot was 41.3 s before and 41.0 s after, with overlapping
ranges.

## Mapping reports

In 12 alternating pairs an arm64 process split 2,048 anonymous pages
into alternating read-only and writable regions. Each process read
maps, smaps and smaps_rollup in three batches. Writing VMA headers
directly to the report and skipping empty splits reduced Darwin peak
physical footprint from 8.74 to 8.52 MiB (all pairs). The CPU difference
was small and varied between runs.

## Guest descriptor enumeration

A sticky bit for each 256-slot chunk avoids scanning all 65,536 slots
for each listing. A private descriptor is never listed. In 12 alternating
pairs with a guest descriptor duplicated at or above 768, median thread
CPU for 2,000 complete `/proc/self/fd` listings fell from 55.38 to
22.12 ms. The same processes took 66.07 and 66.16 ms for 30,000
dup/close pairs. Each guest ran four batches.

## Requests on known descriptors

The guest's fd table already says what most descriptors are. A FUSE marker
is asked of a descriptor (`getsockopt`) only when the table has no entry or
a socket for it, and a nonblocking record lock on a regular file borrows the
descriptor instead of duplicating it and does not stat it for its fasync.
Guest medians, both builds in alternating boots:

| Request | Before | After |
|---|---:|---:|
| `F_OFD_SETLK` | 0.99 µs | 0.31 µs |
| `BINDER_VERSION` | 2.39 µs | 1.75 µs |
| eventfd write | 1.11 µs | 0.89 µs |
| eventfd write and read | 2.38 µs | 2.17 µs |
| socket write and read | 3.55 µs | 3.58 µs |

Boot time and guest CPU after boot show no clear change.

A pin asks for the host type (`fstat`) only of a descriptor the table does
not know. A regular file's transfer does not compare the descriptor's inode
with its description's: the pin holds both, by a borrow that a closer waits
for or by a duplicate taken with the table entry. The comparison is a debug
assertion; the test suites and a full boot ran with it enabled. Guest CPU
per operation, four alternating boots:

| Operation | Before | After |
|---|---:|---:|
| eventfd write and read | 1.73 µs | 1.02 µs |
| `pread`, 4 KiB | 0.58 µs | 0.35 µs |
| `pwrite`, 4 KiB | 1.41 µs | 1.17 µs |
| seek and write, 100 B | 1.59 µs | 1.36 µs |
| socket write and `read` | 3.21 µs | 2.85 µs |
| socket `send` and `recv` | 2.73 µs | 2.38 µs |
| socket `sendmsg` and `recvmsg` | 2.75 µs | 2.40 µs |

## Removing names

`unlinkat` walks its path once. The search check of each directory uses the
walk's own stat of it, and the parent and the target are read by the host
paths the walk ended at; only a mount root or a locked directory's no-key
name takes a second walk for the parent. Each directory used to be checked
by a walk from the root, so the cost grew with the square of the depth.
Guest CPU eight directories deep on /data, four alternating boots:

| Operation | Before | After |
|---|---:|---:|
| create, close and unlink | 160.1 µs | 109.4 µs |
| mkdir and rmdir | 134.0 µs | 85.3 µs |

## Socket creation

An internet socket takes its creator's v2 cgroup once, for the creation
program and for the ancestry the socket keeps. It used to read the group in
every cgroup hierarchy, twice, with an open and a lock of each. A pin also
duplicates its descriptor to the highest hidden base without asking for the
descriptor table's size, which only a smaller table needs. Guest CPU per
operation, four alternating boots:

| Operation | Before | After |
|---|---:|---:|
| `AF_INET` stream socket and close | 142.9 µs | 34.6 µs |
| `AF_INET6` datagram socket and close | 140.0 µs | 33.4 µs |
| `AF_UNIX` stream socket and close | 7.9 µs | 7.7 µs |
| eventfd write and read | 1.02 µs | 0.82 µs |
| socket `sendmsg` and `recvmsg` | 2.40 µs | 2.20 µs |
| pipe write and read | 4.75 µs | 4.58 µs |

## Read destinations

A read that consumes what it copies (an eventfd, pipe or socket, or a file
at its current offset across pages) first checks that its destination is
writable. Up to four pages are checked by an exclusive store of the value a
word on each already has, contained as the kernel's own copy; a larger range
or a fault walks the Mach regions, which decides the error. Guest CPU per
operation, four alternating boots, the ranges of all rows but the last two
apart:

| Operation | Before | After |
|---|---:|---:|
| eventfd write and read | 2.38 µs | 1.98 µs |
| pipe write and read, 4 KiB | 5.25 µs | 4.83 µs |
| socket write and `read` | 3.55 µs | 3.16 µs |
| seek and read 8 KiB across two pages | 1.59 µs | 1.19 µs |
| the same, read-only file | 2.24 µs | 1.81 µs |
| seek and read 32 KiB | 1.81 µs | 1.42 µs |
| seek and read 8 KiB in one page | 1.18 µs | 1.19 µs |
| seek and read 128 KiB (walks) | 3.99 µs | 4.00 µs |

## Cgroup members

Reading `cgroup.procs`, `tasks` or `cgroup.events` of a group other than the
root looks only at the tasks the hierarchy's membership lists in it: a task
it does not list is in the root. Listing every task of the guest means one
remote read of each process's thread record. Guest CPU per open, read and
close with about 60 processes running, two boots per side, alternating
(2026-12-22):

| Group | Before | After |
| --- | ---: | ---: |
| An app's, `cgroup.procs` | 1,637 µs | 49 µs |
| `cpuset` background, `cgroup.procs` | 1,650 µs | 716 µs |
| Root, `cgroup.procs` (still lists every task) | 1,624 µs | 1,821 µs |

SystemServer's OomAdjuster reads the app groups. In a CPU profile of the 9 s
from boot completion these reads took 15 ms instead of 584 ms.

## Record locks

The client reuses the fstat result for both file size and inode identity.
Unlock does not need a blocking wait. The native holder runs GETLK and
SETLK inline. SETLKW acquisitions still run separately so that the holder
can process unlocks and cancellation while waiting for another owner.

Across 12 alternating pairs of arm64 guest processes, median elapsed time
for 2,000 cycles of SETLK read lock, GETLK write query and SETLK unlock
fell from 207.44 to 130.97 ms. Calling thread CPU fell from 40.24 to
24.88 ms. Each guest used one descriptor and reported the median of
three batches. Both measures improved in all pairs.

## File mappings

Private mappings replace the old file record under one lock and take
ownership of both paths. An offset lookup no longer copies the paths.
Against 80dff08a5, eight alternating pairs measured 2.151 vs 2.110 ms
median guest CPU for 1,000 read-only page maps and unmaps of libc++.so
(all eight faster), 2.416 vs 2.401 ms with execute permission (six faster).
Five batches followed a warm-up in each guest.

Within one `mmap`, device checks, private file mapping, diagnostics and
mapping records share a Darwin stat of the pinned descriptor. Mapping
records use one `F_GETPATH` for both host and guest names. Later fd
queries still follow renames. Translation checks the executable source
separately. When no applicable limit is finite, `mmap`
and `mprotect` skip the limit calculation but still account for changes
so a later finite limit sees the current mappings.

A private mapping can borrow a plain read-only descriptor classified by
earlier I/O when the main thread is the only guest thread and the fd
table is unshared. Other mappings keep a duplicate across VM operations.

Median guest CPU per 1,000 iterations on translated `/system/lib64/libc++.so`
in eight alternating pairs, five timed batches per guest after warm-up.
The single-page loops called `fstat` before timing and left new pages
untouched. The four-page loop opened and statted the file, reserved
space, mapped R, RX, R and RW pages at fixed addresses, closed the fd,
checked the ELF magic and unmapped the range.

| Operation | 0af00f210 | Reuse mapping metadata |
| --- | ---: | ---: |
| Private read-only map and unmap | 2.701 ms | 2.223 ms |
| Private read-execute map and unmap | 2.691 ms | 2.431 ms |
| Four-page loop | 21.291 ms | 19.682 ms |
| Change read-only to read-write and back | 1.008 ms | 1.000 ms |

All three mapping loops used less CPU in every pair. Guest-init CPU
over the first 3.45 s rose in seven of eight boot pairs with the same
guest-init binary. In eight more pairs with Darwin thread sampling it
rose in four. Faster boots left more time for Binder and POSIX work in
the fixed window. The median paired CPU difference was −1.2 ms up to
estimated boot completion and −1.2 ms in the following 900 ms. The
estimate adds the boot trace timestamp to guest-init process start.
The samples do not establish a CPU regression.

## Main-thread waits

Three restarts at 6e02b2279 with every syscall of the main threads timed
by the clock and by the thread's own CPU time. The difference is the wait.

| Wait | ms |
| --- | ---: |
| Zygote, in class preload: three idmap2 runs, fork to exit | 37–38 |
| SystemServer to AMS ready, about 420 ms: Binder, 1,245 ioctls | 71–82 |
| — servicemanager, 192 `addService` at about 110 µs | 21 |
| — idmap2d, 61 `verifyIdmap` at about 240 µs | 15 |
| — installd, one `createAppDataBatched` | 11 |
| SystemServer to AMS ready: futexes, none over 6 ms | 27–30 |
| AMS ready to screen enabled: futexes | 9–26 |

The rest is CPU time. The Binder waits are many short round trips, none
for a service that is late.

`OverlayConfig` runs idmap2 once for each partition with a static overlay of
framework-res. The lightweight shell's overlay was alone in `/system_ext`; in
`/product` it is mapped with the others. Class preload went from 155 to
143 ms (medians of seven first boots each). That is within the spread of
boot completion (1,494 and 1,498 ms).

## Read-ahead advice

Zygote's main thread calls `MADV_WILLNEED` 1,294 times during a boot and
SystemServer's 1,480 times, nearly always for 128 KiB.
Linux starts the reads and returns. Darwin's `MADV_WILLNEED` returns when
the pages are in memory, so on a host that had not cached the image those
threads waited for the disk. The runtime returns at once for a resident
range, asks Darwin for the read of a file with `F_RDADVISE`, which does not
wait, and leaves `MADV_WILLNEED` for memory without a named file.

Against ee96d0ae7 on macOS 27.0, first boots with the host's cached pages of
the image dropped (`msync(MS_INVALIDATE)`) and 4 GiB of other data read past
the cache before each:

| | before | after |
| --- | ---: | ---: |
| Boot completed, four alternating pairs, median | 1,727 ms | 1,688 ms |
| Range | 1,717–1,772 ms | 1,681–1,726 ms |

Without the 4 GiB read, the drive's own cache can answer. Two instrumented
boots of that kind spent 128 ms and 409 ms in these calls on the two threads
before the change, and two spent 91 ms after it. Restarts with the image
cached took 1,273 and 1,281 ms (six pairs, overlapping).

A clone of the image is not a cold image: the translation index does not know
its files, so every executable mapping scans its ELF file again.

All memory calls together (`mmap`, `munmap`, `mprotect`, `madvise`, `mremap`,
`brk`) take 41–46 ms of zygote's main thread and 20–22 ms of SystemServer's
in a restart with the image cached. No kind of call takes more than 7 ms of
either, and most of that is Darwin's own mapping work.

## Discarding private pages

In a diagnostic boot, Darwin reported 28,591 of 29,517 private
non-executable regions discarded by Zygote as empty before boot
completion. Of those, 28,025 were 256 KiB. Only 12 of 208 regions in
SystemServer were empty. Counts are per region, not per syscall.

For a writable anonymous region marked `SM_EMPTY` with no resident or
compressed pages, the runtime tries Darwin `MADV_ZERO` instead of replacing
the mapping. Refusal falls back to remapping. In a native test on macOS
27.0.1, zeroing 16 MiB of written memory left all 1,024 pages resident,
so populated private regions still use replacement to release the pages.
Copied file ranges are restored in address order after either operation.

The runtime asks for the range's map entries with
`mach_vm_region_recurse`'s short information, which says whether an entry is
empty and whether a file backs it. Only a file-backed entry is asked for its
path. `proc_pidinfo`'s region queries, with or without the path, count the
resident pages of the whole entry, however little of it is discarded. Host
time per query on macOS 27.0:

| Entry | `proc_pidinfo` | Short information |
| --- | ---: | ---: |
| Untouched, 16 MiB | 0.6 µs | 1.4 µs |
| Populated, 1 MiB | 2.3 µs | 2.9 µs |
| Populated, 16 MiB | 11.9 µs | 1.8 µs |
| Populated, 128 MiB | 62–81 µs | 0.8 µs |

ART's collector discards region by region in a heap that is one entry. In
four boot pairs in alternating order (2026-12-22), Settings Intelligence,
which indexes Settings after boot and collects throughout, used a median
0.64 s of CPU until 7 s after boot completion instead of 1.57 s (0.62–0.67
against 1.42–1.81). The boot time and the whole guest's CPU did not change
beyond their spread.

## VM protections

Protection checks use Darwin region information without vnode paths.
The guest accounting tree splits at protection boundaries and changes
writability in place. Removing a range subtracts the clipped pieces
directly. The host still applies every requested protection.

Median guest process CPU for 1,000 iterations on the M6, eight
alternating pairs against c4f88f14b, five timed batches after warm-up:

| One page per iteration | Before | After |
| --- | ---: | ---: |
| Private file, read-only to writable and back | 1.664 ms | 1.189 ms |
| Anonymous, read-only to writable and back | 1.115 ms | 0.918 ms |
| Anonymous, repeat read-only | 0.448 ms | 0.369 ms |
| Anonymous map and unmap | 0.976 ms | 0.926 ms |
| Private file map and unmap | 3.856 ms | 3.783 ms |

The guest also checked that adding write permission to a shared mapping
of a read-only descriptor returned `EACCES`.

## Compiled oat files (2026-09-30)

The boot image extension holds all 31 mainline BCP jars, as the original's,
and the 29 oat files with code (system_server's class path,
`org.apache.http.legacy`, six `speed` apps) are compiled for it by the `oat`
node (docs/art-exception-patches.md, "Other oat files"); the image's
dexoptanalyzer finds them usable, the originals not. The `verify` odex files
left (111; "Apps with a profile" below) are still rejected ("Read barrier state mismatch": no CMC without
userfaultfd, #442) and their vdex used.

## First boot (2026-09-30, #241, #375)

The template builder now starts `aim-display --mode headless`, with a fixed
1080x1920 display and the default 60 Hz software clock (#607). Resident
headless guests can select the rate with `aimctl start --headless --refresh-rate HZ`. No task, panel or native
UI surface opens a host window. Host clock and build-argument checks pass;
the GPU protocol/window check has no Metal device here and is not run. No
build-time guest boot was rerun (2026-10-28).

A phone without a SIM ([vendor-hals.md](../vendor-hals.md#radio)) against
the same tree without telephony (2026-12-24, `cargo aim bench`, medians of
three fresh boots each):

| Check | Without telephony | Phone without a SIM |
| --- | --- | --- |
| `boot.completed_s` | 2.11 | 2.13 |
| `boot.enable_screen_s` | 1.82 | 1.84 |
| `settings.cold_start_ms` | 103 | 91 |
| `com.android.phone` PSS (single boot; four boots) | 49 MB | 59-71 MB |
| Radio HAL and modem PSS (four boots) | - | 6.7 and 4.0 MB |

`idle.cpu_cores` ranged 0.17-1.19 without and 0.69-0.99 with telephony, so
it shows no difference either way. Over 35 idle seconds after a restart the
phone process used 0.05 s of CPU, the HAL and the modem none, and the crash
log stayed empty. Telephony was off before because the phone process waited
for radio services that never came, and ANRs followed.

After a first boot, in an earlier measurement of the device without
telephony:
The first two minutes are Android's and Google's own work:
Play Store and GMS update themselves from the network 40-70 s after boot
(`installPackageLI` stops them and their clients), dex2oat compiles the
updates (about 28 s of CPU), GMS and the Google apps start (about 90 s),
system_server takes 18-21 s. guest-init takes 14-19 s: it hosts the binder
driver, whose transport cost is #451. After two minutes the guest is
nearly idle. The kills of cached processes in the first run came from
lmkd reacting to the Mac's memory pressure, not from the guest.

## Other processes in /proc (2026-09-30, #238, #379)

Guest TIDs are allocated across the pid namespace below Linux's `pid_max`
(4194304), cyclically, and reclaimed at thread exit; a process entered
without a namespace table is its own namespace.

Each process keeps a record beside its by-pid entry
(`docs/guest-init-contract.md` section 4): its threads, and the stack
pages of its argument strings, mapped from the record. Another
process's `cmdline`, `comm`, `task/` and per-thread `stat` read it.
One boot each of main (aeb32a54) and the branch in the main tree, a
fresh data image (main's boot was its first, the branch's its second),
host load 3-25:

| Check | main | branch |
| --- | --- | --- |
| `ps -A -o NAME` of zygote's children | 66 of 121 lines empty, `pidof system_server` empty | none empty; system_server, SystemUI, phone, Settings named |
| `/proc/<system_server>/task` | 1 entry | 224 threads; `top -H -p` lists them with TIME+ per thread |
| "Render thread does not belong to process" | 1 | 0 |
| logd host syscalls per log line, 30 s after `sys.boot_completed` | 9.0 (452,613 for 50,095 lines) | 1.2 (33,445 for 28,016) |
| the same over the next 30 s | 5.0 (29,896 for 5,980) | 1.0 (77 for 78) |
| Settings scroll, 10 swipes: frames, janky, p50/p90 | 419, 0.72 %, 8/9 ms | 417, 0.24 %, 8/9 ms |

## Guest kernel time (2026-09-30, #446)

On a read-only image volume, permission checks, stat and translation
lookup can reuse the path walk's host metadata for regular files and
directories. Guest permissions still apply on every lookup. On the M6
(2026-12-12), 8,000 stats of `/system/build.prop` took 12.7 ms (was
16.4 ms), opens with close took 76.0 ms (was 84.3 ms), and stats of
a missing path took 16.0 ms (was 15.5 ms). Binder moves transaction
buffers into the outgoing request, fork validates transfers at spawn
and file descriptor pins check inherited FUSE markers only on sockets.
With these changes together, three interleaved pairs of repeat boots
at 60 Hz headless reached boot completion in 2.704 s (median, was
2.795 s). Estimated guest process tree CPU through boot completion
fell from 8.75 to 8.48 core-seconds. Over the first 20 s it was
40.88 and 40.60 core-seconds, within the run-to-run spread.

Process CPU clocks now sum guest-thread samples under the thread lifecycle
lock and retain each exited thread's total before waking joiners (#2497).
Precise calling-thread readings are published so later rounded Mach samples
cannot lose already observed CPU time; remote process clocks read the same
owner through agent opcode 25. Short nested intervals reproduce the old
calculation's undercount in 26/50 loaded runs and pass 50/50 after the fix,
including live-thread sums, exited-thread retention and remote readback.
The load was 12 owned CPU workers. The complete original-bionic NDK binary
passes 59/59 tests, with no missing-input skips; no guest boot was run
(2026-10-31).

On the M6 (2026-12-24, fresh data, headless, boot completion in 1.8-2.0 s),
guest processes spend 38-39 % of their CPU in the kernel over the first
10-40 s after boot completion (about 17 of 44 s at 12 s). Kernel time by
syscall over that boot, from a temporary per-syscall profile, which adds
its own cost and counts exited processes (16.7 s in all):

| Syscall | Calls | Kernel time | Per call |
| --- | --- | --- | --- |
| openat | 60,000 | 2.8 s | 47 µs; creating a file in `/data` 135 µs (1.7 s) |
| write | 431,000 | 1.9 s | 4.4 µs |
| ioctl (binder) | 423,000 | 1.7 s | 4.1 µs |
| read | 846,000 | 1.4 s | 1.7 µs |
| futex | 727,000 | 0.8 s | 1.2 µs |
| fcntl | 127,000 | 0.7 s | 5.8 µs |

Writer leases taken as locks instead of from the storage daemon, and the
lock controller's identity checked once instead of at each reply, lowered the
kernel's share from 39.4 to 38.1 % (medians of three alternating boots each,
12 s after boot completion).

These shares leave out the native processes. With guest-init and the holders
counted, the kernel's was 41.3 %. A process's own record locks are now in
the shared inode table, where they were with a holder process for each
locking process, asked through guest-init. That took 1.9 s off the 19.2 s of
kernel time, 32 of 156 processes, and the share to 39.6 % (medians of four
alternating boots each).

No single owner is left. Time Profiler with kernel stacks (`xctrace record
--recording-options`, `recordKernelStacks`) over the 14 s from the start of
a boot puts 21.9 of the guest's and guest-init's 64.9 s of CPU in the
kernel:

| Kernel time | Seconds |
| --- | ---: |
| Binder's Mach messages, half in guest-init | 3.2 |
| Writes of regular files, by apps in pieces of about 500 bytes | 1.7 |
| Page faults: 1.1 M, 1 µs each at the median | 1.7 |
| Interrupts and preemption of guest code | 1.6 |
| Opens | 1.5 |
| Reads, most of them apps hashing whole packages 8 or 16 KB at a time | 1.2 |
| `lstat`, most of it the answer to a stat, access or open | 1.2 |
| Process and task information | 0.7 |
| Everything else, no call above 0.5 s | 9.1 |

1.9 s of the opens, stats, renames and attribute calls is macOS evaluating
its platform sandbox policy, which applies to every process and costs about
the same on any volume and path. The small calls around these are cheap:
7.9 M host calls are made in all, but an `fcntl` takes 0.02 µs, an `fstat`
or `getsockopt` 0.13 µs and an `lstat` 0.4 µs. `MADV_WILLNEED` maps the
resident pages of a file at once, for 0.25-0.35 µs a page where a fault takes
0.33-0.47 µs, and copies a fork child's pages ahead of any use.
A cgroup write asks once for each process with an entry whether it lives,
where it asked for each of their threads three times.

Under 25 %, the aim of #446, would take 8.6 s of kernel time at the same
26 s of user time, half of today's.

On a settled boot of a reused data image, main (80965c99) against the
fixes of #446, measured 7 minutes after `sys.boot_completed`, then over
the next 60 s of idle:

| Check | Before | After |
| --- | --- | --- |
| Guest CPU 7 min after boot | 77 s, 48 % system (GNSS HAL 20 s) | 53 s, 51 % system |
| Faults in that time | 1.22 M | 0.93 M |
| Guest CPU per idle minute | 1.4-6.8 s, 33-49 % system | 1.6 s, 46 % system |
| Cold start: Settings, Calculator, Chrome | 0.23, 0.30-0.33, 0.31 s | 0.21, 0.30-0.32, 0.30 s |

The GNSS HAL's CoreLocation thread no longer spins while updates are on.
Content files of `/proc`, `/sys` and selinuxfs are reused, ART's JIT
memfd is no longer copied, and ashmem and `faccessat` make fewer host
calls. A credential change rewrites the process's by-pid entry in place
(`PR_CAPBSET_DROP` 175-357 us to 4.5-4.9 us, #449), and a private
mapping of a plain file maps the file copy-on-write instead of copying
it (4 MiB: 309-344 us to 12 us, #450).

Where the remaining kernel time went before the fixes below, from a
per-syscall profile of host user and kernel time (a temporary build; M2
Pro, host load 7-16, a reused data image, boot to 4 minutes after
`sys.boot_completed`), largest first:

| Item | Kernel time | Per call | Owner |
| --- | --- | --- | --- |
| page faults and other time outside syscalls | 5.4 s of 23.5 s | | Chrome alone 1.75 s in its start (#500) |
| openat | 3.8 s | 81 µs | host open under the security agent (#418); logd reading `/proc/<pid>/cmdline` of zygote's children, empty to it, on every log line (#238, fixed since: see "Other processes in /proc") |
| BINDER_WRITE_READ | 2.5 s | 14 µs, 7 µs of it the Mach round trip | #451 |
| mmap of files | 1.9 s | 40 µs small, 1.5-5 ms at 16 MiB and more | ART's JIT memfd and private memfd mappings, fixed below (#501) |
| faccessat, madvise(DONTNEED) | 0.9 s each | 25 µs, 5.5 µs | each app re-reading owner attributes zygote had read, fixed below (#505); #502 |
| membarrier, ashmem PIN | 0.5 s, 0.4 s | 140 µs, 16 µs | #503, #504 |
| fork (zygote's clone) | 0.5 s | 10 ms | #421 |

A binder read reserves placeholder fds for the files a transaction may
carry. They were opens of `/dev/null`, and installing a file over one
closed a vnode: about 40 µs of kernel time per file received. They are
sockets now (docs/binder-driver.md, "Fd transport"), and a
BINDER_WRITE_READ went from 14.8 to 8.7 µs of kernel time in the caller
up to `sys.boot_completed`, and from 25.8 to 10.0 µs while Settings
started twice and Chrome once (0.98 to 0.33 s in all; one boot each). Memfd backing names and
their startup and shutdown sweeps have since been removed (#1008).

A binder read that waits for work no longer blocks a thread of the
binder daemon: it parks, and the daemon thread that brings the work
answers it (docs/binder-driver.md, "Driver–process path"). A call
crosses four Mach hops and no wake inside the daemon, and the driver's
maps no longer hash with SipHash. On a settled boot (one each, host load
10 and 6), the synchronous calls of a Settings and a Chrome cold start
went from p50 61 to 51 µs, and guest-init's CPU over the starts from
0.74 to 0.60 s. What is left in the caller is one Mach round trip per
ioctl, about 7 µs of kernel time in a boot (#451). Since no daemon thread
blocks, one per CPU serves every guest binder thread (#553): guest-init
has 33 threads after a boot and a Settings and a Chrome start, where it
had one per guest binder thread.

membarrier now interrupts only the guest threads that are running, as
Linux does, instead of every thread of the task (host unit benchmark, 60
parked and 2 spinning threads: 115 to 58 µs of kernel time per call,
#503). ashmem PIN and UNPIN work on the region's shared
[control pages](#ashmem-control-mapping) (#504).

Executable memfd backing is reclaimed when this process has no descriptor
(including syscall pins) or view left (#552, #2390). Successful VM mutations
maintain the live shared ranges and file offsets through conversion, partial
unmaps, replacement, remap aliases, deferred cleanup and fork state. Only the
last close or last unmap triggers reclamation; reclaim no longer queries Darwin
process information. Host lifetime and concurrent close/unmap checks pass
(2026-10-29). A 16-thread host benchmark with 2,048 resident VMAs and frequent
setpriority calls takes a median 11.6 ms for 2,048 mmap/munmap pairs, against
2,098.7 ms before. Maps startup has not been remeasured and no guest boot was run. The original-bionic syscall fixtures stop at PID-namespace
watcher startup with `Address already in use`, before executing guest code.

The large file mappings were ART's JIT cache: its memfd's first
executable view looked for the memfd's other views by walking the whole
VM map, 3.5-4.8 ms of kernel time in a process with 3,000 mappings. The
process now records where it maps a memfd (48-50 µs). A private mapping
of a memfd maps it copy-on-write instead of copying it (16 MiB: 1.6 to
0.16 ms). A fork child starts with its parent's owner attributes (an
app with zygote's; still checked against each inode's ctime), so its
first stat of a file zygote knew costs 2.6 µs instead of 20 µs (#478,
#505). On a reused data image, one boot each (host load about 12),
before and after:

| Check | Before | After |
| --- | --- | --- |
| All guest processes at `sys.boot_completed` + 60 s: CPU, system | 48.2 s, 23.3 s | 36.9 s, 16.3 s |
| The same after the cold starts below | 55.6 s, 26.0 s | 42.8 s, 18.6 s |
| Settings cold start (3): time, the app's system CPU | 206-234 ms, 0.11-0.13 s | 177-199 ms, 0.09-0.10 s |
| Calculator cold start: time, system CPU | 331 ms, 0.17 s | 296 ms, 0.13 s |

## Vsync off at idle (2026-09-30, #452)

SurfaceFlinger kept hardware vsync on for good, because it ignored
present fences (docs/composer.md, "Vsync"): at 120 Hz, the composer and
SurfaceFlinger handled every vsync while nothing changed. Present fences
now signal at the vsync that shows the frame, SurfaceFlinger predicts
vsync from them, and aim-display runs its display link only while vsync
is enabled. Present times round strictly forward onto the modeled timeline:
the former one-eighth-period tolerance could backdate a fence before content
readiness, although both timestamps use the same host uptime clock (#2279).
The 60/120 Hz boundary regression fails with that tolerance and passes without
it; standalone presentation validation is pending because the main display is
asleep (2026-10-28). No guest boot was run.
On a settled boot of a reused data image (host load 5-7), one
idle minute, before (c0a2b9b7) and after:

| Check | Before | After |
| --- | --- | --- |
| Composer HAL, SurfaceFlinger CPU | 0.40 s, 0.28 s | 0.01 s, 0.02 s |
| aim-display (host) CPU | 0.22 s | 0.01 s |
| All guest processes | 2.6 s | 1.4 s |
| Settings cold start (3) | 255, 214, 224 ms | 239, 215, 213 ms |
| Settings scroll (10 swipes) | 0 % janky, p50/p90/p99 7/9/12 ms | 0 % janky, 7/9/13 ms |

During the scroll the display link did not run: SurfaceFlinger scheduled
all 253 frames from its model.

## Shared code stays mapped (2026-09-30, #444)

Fork children map code without execute and make it executable after
(docs/fork.md), so they no longer make every guest process refault the
shared libraries' code. On a settled boot of a reused data image (host
load 2-3), before and after:

| Check | Before | After |
| --- | --- | --- |
| `free(malloc(64))` loop, faults per iteration during a cold start | 0.16-0.72 | 0 |
| Guest CPU 7 min after boot | 1,565 s, 96 % system | 78 s, 46 % system (#446) |
| `isDeclared` after 300 ms idle | 1.7-2.3 ms | 1.1-1.7 ms, no faults |
| Cold start (`am start -W -S`): Settings, Calculator, Chrome | 0.97-1.01, 1.45-1.46, 1.06-1.14 s | 0.23, 0.31, 0.29-0.34 s |

One of the two boots with the fix hit SurfaceFlinger's hung task
snapshot (#436): the display server deadlocked adding a drawable's
presented handler while Core Animation ran an earlier one, so a present
fence never signaled and RenderEngine waited on it for ever. Fixed
(docs/composer.md, "Buffers and presents"); 20 force-stops of a visible
Settings in one boot then passed.

## App heap limits

The original image has the heap limits of a 2 GB phone. aim-guest-init sets
them for the Mac's memory instead (`crates/aim-guest-init/src/heap.rs`):
AOSP's 4 GB phone profile below 16 GiB, its 6 GB one below 32 GiB, and
above that a larger one. The free space a collection leaves
(`heapminfree`, `heapmaxfree`) decides how often the next one runs; app
heaps here stayed far below the limits.

On a 32 GiB Mac, alternating boots from stopped DATA clones each opened ten
apps and scrolled two. Medians of three, from two sessions; each is compared
with its own 2 GB runs:

| | 2 GB | 4 GB | 2 GB | 6 GB | 32 GiB Mac |
| --- | --- | --- | --- | --- | --- |
| Collections in system_server and two GMS processes | 46 | 26 | 49 | 13 | 11 |
| Their time | 1,131 ms | 704 ms | 1,071 ms | 413 ms | 423 ms |
| Guest instructions | 347.5 G | 343.1 G | 349.4 G | 338.0 G | 332.1 G |
| Physical footprint at the end | 5,669 MB | 5,703 MB | 5,657 MB | 5,814 MB | 5,880 MB |

App start times overlapped and Settings scrolled without jank in all of
them. The smaller profiles were not measured on Macs of their size.

`heapsize` cannot follow the memory further: 960 MiB starts, 1 GiB does not.
Concurrent copying reserves twice the size in one piece, and the boot image
at `ART_BASE_ADDRESS` splits the 4 GiB window into about 1,790 and 2,036 MiB.

## Apps with a profile

28 of the image's apps ship a baseline profile and no code. The original
leaves them to background dexopt, which needs a device idle on power and,
in a guest that has just started, has not run; until then they are
interpreted and compiled by the JIT at every start. The `oat` node compiles
them with that profile (docs/art-exception-patches.md, "Other oat files").

Four alternating pairs on fresh clones of each image's template, 32 GiB
Mac, medians, first start after boot; CPU and instructions are the app
process's in the 2 s after the start:

| App | Start, ms | CPU, s | Instructions, G | Footprint, MB |
| --- | --- | --- | --- | --- |
| Maps | 274 to 227 | 0.65 to 0.44 | 4.3 to 3.1 | 131 to 131 |
| YouTube | 257 to 200 | 0.86 to 0.69 | 6.1 to 3.9 | 204 to 206 |
| Contacts | 141 to 104 | 0.88 to 0.56 | 4.0 to 2.2 | 86 to 82 |
| Calendar | see below | 1.02 to 0.80 | 6.2 to 4.6 | 183 to 182 |
| Photos | 117 to 113 | 0.66 to 0.54 | 5.5 to 4.4 | 110 to 123 |
| Play Store | 136 to 141 | 0.52 to 0.43 | 3.5 to 3.0 | 123 to 123 |
| Clock | 93 to 94 | 0.19 to 0.18 | 1.3 to 1.2 | 66 to 64 |

A second start gains the same CPU (3.9 to 3.0 s over the seven apps, Gmail
in YouTube's place) but no clear start time. Boot time and the guest's
footprint do not change. Calendar without an account opens the sign-in page
over itself; the page is drawn 284 to 233 ms after the start (five boots
each), while the covered window, which `am start -W` reports, is sometimes
drawn 0.1 s later than before.

The compiled code adds 0.6 GB to the derived image. Compiled in the guest
instead, the same apps' code is translated in each process:
`speed` for all methods took 26 to 530 MB more footprint per app and started
slower, and Calendar's `speed-profile` code started in 0.4 s.

ART accepts the code of all 28. Messages' original odex names a class
loader context without `SatelliteClient.jar`, which the package manager
adds, so the node derives the context from the manifest. Its starts
are not compared.
