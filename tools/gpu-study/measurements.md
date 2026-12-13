# [Metal renderer](README.md) measurements

## Performance decision at b6ecf6c04

At that revision the daemon remained experimental. Four graphics test runs gave median times
of 62.42 ms directly and 24.70 ms remotely to the first pixel, and 0.772
and 0.422 ms for 1080p readback. Fenced frames took 44.69 and 51.67 µs,
and window frames took 203.95 and 229.10 µs respectively.

Settings showed little end-to-end difference. Four boots from the same
seed ran direct, remote, remote, direct without client tracing. Five cold
launches per boot at two-second intervals starting at 15 seconds gave
median Android TotalTime of 128.5 ms directly and 128 ms remotely.
Sampled process-tree CPU including the daemon averaged 12.35 and 13.19
core seconds during seconds 15–25. One idle boot per path measured 12.31
and 8.99 core seconds. Background variation precludes a CPU conclusion.

## Original measurements on macOS 27.0.1, 2026-12-12 (d9294ea94)

Three daemon starts, eight pairs per start with alternating order. Each
program forks twice, once after obtaining a display and once after
initializing it. Each child compiles a new shader variant. All 48 final
1920 × 1080 RGBA image pairs matched byte for byte. The ordinary direct
graphics test also passed, including window swaps and native fences.

| Median | Direct | Daemon | Daemon faster |
| --- | ---: | ---: | ---: |
| Fork request through first 64 × 64 readback | 60.194 ms | 24.617 ms | 48/48 |
| Draw and read back, mean of 100 | 304.1 µs | 316.8 µs | 14/48 |
| Per draw, 500 draws and one readback | 4.39 µs | 8.19 µs | 0/48 |
| 1080p draw through glFinish | 365.3 µs | 393.35 µs | 13/48 |
| 1080p readback after glFinish | 5.914 ms | 6.017 ms | 9/48 |
| Whole two-child workload | 478.454 ms | 394.697 ms | 23/24 |
| Estimated CPU for that workload | 295.181 ms | 288.993 ms | 17/24 |

The first-pixel clock ends on offscreen readback. The 1080p phases average
12 iterations after one warm-up. Whole-program time includes launching the
fixture, both children, saving comparison frames and the harness's 20 ms
exit polling. CPU combines reaped child usage and the live renderer's
user and system time. External compiler services and GPU time are excluded.

The daemon was already running for these pairs. Its socket became ready in
273, 8 and 10 ms. The first untimed-for-comparison fork smoke workloads
took 284, 274 and 260 ms directly and 524, 279 and 286 ms remotely,
respectively, excluding daemon launch. Initial runs always used direct
first. They show startup cost and variation, not a balanced cold benchmark.

A separate native control connected a new socket before each launch and
compared a single-threaded Darwin fork child with a fresh executable using
the same daemon. It timed launch through unique shader compilation, one
draw, validating all 64 × 64 pixels, exit and wait. After discarding one
warm-up pair per run the medians were 9.626 ms for fork and 10.817 ms for
spawn (26 of 30 favored fork). The fork child uses only local buffers and
descriptor I/O before exiting. This leaves the wider post-fork runtime
and XPC limitations in [the fork design](../../docs/fork.md) unresolved.

## Removing a synchronous query per draw

The guest's external sampler support checks the current context after
`glUseProgram`. Each query used to flush the command queue and wait for
the server. Counting commands showed exactly 500 such round trips per
500-draw batch in each of 16 samples. The client now records the thread's
binding on successful `eglMakeCurrent`, including unbind, and clears it
on successful `eglReleaseThread`. A failed change
leaves the old binding intact. This eliminated all 500 queries in each
of 16 instrumented samples. No shared command queue was needed.

Repeating the three runs without instrumentation gave these medians.
All 48 final image pairs again matched byte for byte.

| Measurement | Direct | Daemon | Daemon faster |
| --- | ---: | ---: | ---: |
| First pixel | 61.474 ms | 24.871 ms | 48/48 |
| Draw and read back | 317.4 µs | 317.5 µs | 26/48 |
| Per draw in the 500-draw batch | 4.240 µs | 3.655 µs | 33/48 |
| 1080p draw through glFinish | 361.95 µs | 383.95 µs | 16/48 |
| 1080p readback | 5.966 ms | 6.018 ms | 14/48 |
| Whole workload | 482.649 ms | 384.743 ms | 24/24 |
| Estimated CPU | 297.892 ms | 284.046 ms | 21/24 |

The two runs of the experiment had separate direct controls. These are
offscreen timings with a running daemon. They do not establish a full
Android boot or application frame-rate gain.

## Reusing a pixel pack buffer

Profiling the original daemon placed 5.92 ms of a 1080p read inside
ANGLE. Its Metal client-memory path runs a row loop in
`readPixelsCopyImpl` in `FramebufferMtl.mm`. A bound pixel pack buffer selects
`readPixelsToPBO` instead. The probe owns the pack binding and uses
default RGBA8 packing. It grows the buffer on demand and releases it
before changing contexts. The native socket control still uses the
original path.

The updated fixture verifies an offset 67 × 45 rectangle across a
triangle edge and reads the full image again. It also times 100 draws
with a finish after each and no intervening reads, after one warm-up.
That phase follows the mixed run on the same context. Whole-workload
times therefore include more work than in the earlier tables.

| Median | Direct | Daemon | Daemon faster |
| --- | ---: | ---: | ---: |
| 1080p readback | 5.931 ms | 0.424 ms | 48/48 |
| 1080p draw through finish, alternating with reads | 365.4 µs | 237.8 µs | 46/48 |
| 1080p draw through finish, no intervening reads | 256.385 µs | 169.32 µs | 46/48 |
| 64 × 64 draw and readback | 301.45 µs | 243.50 µs | 43/48 |
| Per draw in the 500-draw batch | 4.245 µs | 3.060 µs | 38/48 |
| First pixel | 60.211 ms | 24.491 ms | 48/48 |
| Whole workload | 532.978 ms | 282.343 ms | 24/24 |
| Estimated CPU | 328.327 ms | 134.789 ms | 24/24 |

All 48 full-image pairs matched. A separate run of the updated fixture
with the previous daemon measured 5.972 ms per 1080p read (16 cases).
The direct control still uses client memory. These comparisons combine
transport and backend choices. In particular, the drawing times include
scheduling and GPU completion and do not isolate a change to GPU execution.

## After main's Metal readback change (#3118)

Build ANGLE on main at a48bf5588 before running this branch's fixture
against the same output directory. Three starts with eight alternating
pairs each matched all 48 full images. The median first pixel took
62.316 ms directly and 24.413 ms remotely. Median readback took 0.775
and 0.483 ms. Whole workload time fell from 389.921 to 282.635 ms and
estimated CPU from 166.690 to 136.685 ms. The 1080p draw-only loop
waiting on glFinish each frame took 172.895 µs directly and 196.955 µs
remotely. These measurements precede the explicit destruction checks.

## Reusing Metal shader translations

The private ANGLE build keeps successful vertex and fragment translations
with empty compiler logs in process memory. ANGLE's shader binary omits
the Metal reflection used at link time. The cache retains that reflection
alongside the compiled state and copies both on a hit. The key uses ANGLE's
shader hash with the final Metal options, and lookup also checks the source.
A miss follows the normal ANGLE compile path. The threaded fixture
recompiles one shader with a uniform, invalid code and a constant color,
then checks the restored uniform and pixels.

Both study paths use this build. Only the daemon can reuse a translation
across guest processes. Its trusted clients share the cache until daemon
exit. Nothing is written to disk. The eviction budget is 8 MiB, charging
source and translated text plus 64 KiB per entry for metadata. This caps
the count at 128. The actual heap footprint depends on shader metadata.

## GLES fences

The proxy forwards GLES 3 sync objects using the pinned ANGLE
`Context::fenceSync` representation (a share-group integer ID).
`glFlush` sends the current batch without a reply. `glWaitSync` queues a
server wait, while `glClientWaitSync` returns ANGLE's result. The fixture
checks polling, 64-bit timeouts, deletion, scalar queries and error
handling. These are GL fences inside a session, separate from Android
native fence file descriptors.

With the #3118 build, three starts and eight alternating pairs per start
matched 48 synchronous and 48 fenced full images byte for byte. Waiting
on every frame with `glFinish` took 166.35 µs directly and 181.01 µs via
the daemon. Allowing three frames in flight took 47.16 and 52.19 µs per
frame, including the final drain. This measures throughput. An application's
`glFinish` still waits for completion. Without new work a finish took
0.016 and 2.837 µs respectively.

The fenced loop also reports time spent waiting for and deleting the
oldest fence, issuing draws, creating a fence, flushing, and draining the
last three frames. Each phase is divided by all 100 frames. The total
includes clock reads. Compare totals directly since phase medians need
not add up. On the proxy, fence creation submits queued draws and the
wait can include an earlier flush. These are caller-visible costs, not
isolated GPU or socket times.

## Deferring a fence reply

The native socket control compares three ways to send 300 frames at
1080p with at most three outstanding. Sync reads the ANGLE fence ID
before sending the flush. Batched sends both commands together and
reads the ID immediately. Deferred sends the same batch and reads
outstanding IDs alongside the next wait reply, in stream order. Each
wait uses a real ID. The final waits are timed and the full final images
must match. After warm-up, each of the six orders runs twice per start.

This measures a native caller that owns its command stream. Android
GLES still returns the actual glFenceSync result immediately. ANGLE can
return null on allocation or setup failure even with valid arguments.
Another context in the share group can query a returned handle before
the producer flushes. The guest test checks that visibility and the
errors for invalid conditions and flags.
