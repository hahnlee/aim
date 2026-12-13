# Persistent Metal renderer

Standard boots use the renderer with eligible [native forks](../../docs/fork.md#android-zygote-study). Guest-init owns the daemon and its private socket.
The standalone comparison exercises both direct ANGLE and the daemon.

This macOS arm64 experiment runs the Android graphics test through two
backends. The control runs ANGLE in process. The other
uses the same guest executable, original Android EGL loader, vendor thunks,
host-call ABI and spawned guest fork, with a test library selected by
`linux-run --gpu`. It sends commands over a private Unix socket to one
long-lived ANGLE process. The comparison leaves APKs and image files unchanged.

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

## Independent sessions after native fork

The native control holds a red pbuffer current on a second thread while
the main thread launches children in alternating order. A Darwin fork child
closes the parent's two renderer descriptors. A spawned child drops them
on exec. Each opens its own SESSION and passes a worker socket, checks
that it has no current display, compiles a unique shader and verifies all
64 × 64 green pixels. The parent checks its red pixel between children
and after the last exit. Only the renderer loads Metal.

Across three runs, excluding the first pair of each, median launch through
wait was 9.240 ms for fork and 10.239 ms for spawn. Fork won all 30 pairs.
The parent renderer thread parks during launch. The fork child uses stack
storage and descriptor operations. Neither runs ART or the guest syscall
layer in this control. See [the fork constraints](../../docs/fork.md).

## Reproduce

Use the pinned NDK, built ANGLE and mounted derived image from
[the build guide](../../docs/build.md). From the checkout root, run
one guest test at a time. The build script needs the NDK wrapper and
link directory from the HAL build. It uses Ninja's compilation database to
rebuild the Metal command queue and shader translation code, then relink
a private copy of ANGLE under
`target/aim/gpu-study/angle`. Both comparison paths use this copy. The
ordinary graphics test keeps the original ANGLE build. The comparison maps
its rebuilt `libGLES_aim.so` read-only into each disposable guest, leaving the
derived image untouched. The test uses a short socket path inside Cargo's
temporary directory, subject to Darwin's Unix socket path limit.

```sh
set -e
bash tools/gpu-study/build.sh
export CARGO_TARGET_DIR="$PWD/target/aim-host-build"
cargo test --release --locked -j 1 -p aim-linux-abi --test graphics -- --test-threads=1
for n in 1 2 3; do
  cargo test --release --locked -j 1 -p aim-linux-abi --test graphics -- \
    compare_gpu_daemon --ignored --test-threads=1 --nocapture \
    >"target/aim/gpu-study/run-$n.log" 2>&1
done
python3 tools/gpu-study/report.py target/aim/gpu-study/run-{1,2,3}.log
```

Use this transport only with trusted inputs. Each guest process owns
a control socket and a session with shared EGL object tables. Each calling
thread attaches a private command stream over that socket and has a dedicated
ANGLE worker. The client retains the transferred socket until the daemon
replies `WORKER_READY` on the control socket. Build the daemon and clients
together. Before a thread sends its first command, including after a fork
reset, `eglGetError` reads the initial EGL_SUCCESS without opening a session.
A successful bind or release updates only that thread. Client
vertex pointers stay with the context across thread handoff.
Explicit context and surface destruction goes to ANGLE immediately.
The proxy reserves a destroyed object's ID until it is no longer current.
The fixture draws after requesting destruction, then unbinds. Shader
source, names and vertex bytes are copied. Void calls queue up to an
8 KiB flush threshold. Queries drain earlier commands. Each worker
packs RGBA8 into a reusable GLES pixel pack buffer,
maps it for reading, copies the pixels into the thread's POSIX shared
mapping and unmaps the buffer before acknowledging completion. The client opens
it read-only, acknowledges the open so the server can unlink the name,
then copies completed pixels into the caller's buffer. Each mapping reserves
64 MiB of virtual space. Only the pages read back need to be touched.
The test waits for every renderer thread to finish and checks daemon exit.

A worker that loses its socket releases its ANGLE thread state. Other
workers can still attach and the session retains its presentation count.
The daemon stages a mapped range before copying it into the GL buffer.
It reports a broken stream with PID and opcode. Only a Darwin process
watch armed before the session acknowledgement can confirm SIGKILL and
classify a broken connection as a cancelled worker. Missing exit evidence
or a protocol error still produces a failure. The [worker test](../../crates/aim-host-gpu/tests/worker.rs)
interrupts a 64 KiB upload after 4 KiB, both by killing the client and
by closing the sending half of a live worker. It checks two subsequent
connections in the live session.

The threaded probe parks one context with an unsubmitted draw while
the other reads its own pixels. It checks the parked draw after resuming,
then renders 128 frames per context with alternating clear colors and no
per-frame barriers. It checks that a competing bind fails without disturbing
state and verifies error isolation and cross-thread fence transfer. It drains
two distinct GL errors, destroys the worker's objects while current and
checks that a pending error follows the main context to the worker. It then
checks an Android ImageReader window with a pending fence and buffer reuse.

The client reuses a GL_NO_ERROR reply only while the same context stays
current and no command other than eglGetError has been submitted. A nonzero
reply can leave other error flags pending. Submitting work invalidates the
result even if the command buffer has already flushed.

ANGLE assigns serials when creating Metal command buffers. Separate
contexts can submit them in reverse order. Waiting on the queue head can
block the thread that needs to submit it, and retiring all earlier serials
can expose stale pixels. The [study patch](metal-queue.patch) waits for
the resource's own buffer outside the queue lock, removes only the buffer
whose completion handler ran and publishes the contiguous completed prefix.
It checks outstanding entries across gaps for commit, scheduling and fence
queries. The test uses distinct render targets and a shared program. It
does not exercise concurrent writes to the same resource.
See [#3120](https://github.com/hahnlee/aim/issues/3120).

## Settings through the daemon

A disposable headless Android boot reached `sys.boot_completed=1` with
the proxy selected for the guest. Settings used Skia OpenGL. After a
swipe, `dumpsys gfxinfo com.android.settings` counted 108 frames, one
janky. The daemon reported 108 successful presents for the same peer
PID. Captures from aim-display showed Korean text and icons and a changed
list position under the search field. This is a functional check of one
launch and scroll, with no comparative performance claim.

Reproduction requires a matching build of `linux-run` with the platform
hook and a disposable clone of the derived root with the study's
`libGLES_aim.so` at `vendor/lib64/egl/libGLES_aim.so`. An older guest
driver cannot pass gralloc descriptors to the daemon. Use a private
directory containing the study's `libEGL.dylib` and a relative symlink
`libGLESv2.dylib` to it. Start `daemon DIR/gpu.sock` and keep stdin open
until the guest stops. Pass that directory as `guest-init --gpu DIR`
with fresh data. Launch Settings, record its PID and graphics statistics,
then close the daemon's stdin after shutdown to collect session totals.
A present counts a successful buffer submission, not physical scanout.

For CPU comparisons include an idle control. During seconds 15–25 after
start, a Chromium GPU thread in the Google app consumed about seven core
seconds even without a Settings launch. A missing `eglBindAPI` made context
creation retry continuously. The proxy forwards API selection and queries
to the calling thread's ANGLE worker. The fixture checks that a failed
selection preserves the previous API (see [#3121](https://github.com/hahnlee/aim/issues/3121)).

A separate client trace of five cold Settings launches found 201
glBufferData calls, all with null data. The 176 glBufferSubData calls
submitted 1,259,036 bytes in 0.84 ms total, including queue flushes.
Neither command waits for a reply. Subsequent glGetError waits include
queued renderer work, so they cannot be attributed to copying the payload.
These measurements cover buffer commands only.

The [command list](calls.rs) covers fixed-width state and draw calls.
The [proxy](proxy.rs) and [renderer](render.rs) also handle shader
binaries, uniforms, buffer mapping, texture uploads and EGL images.
The threaded fixture checks mapped vertices at a nonzero offset, an
indexed draw, index readback and padded texture rows on both paths.

### Renderer coverage

`python3 tools/gpu-study/registry.py` regenerates the typed call list from the
pinned ANGLE registry. Both renderer builds check the compiled exports
against the 935-entry host table. The proxy provides 922 symbols. Android
handles the two display lookups, three window constructors, native buffer
conversion and native fence duplication. Metal does not expose the remaining
six Vulkan image, Vulkan storage flag and D3D stream entry points. The
explicit sets are in [registry.py](registry.py). Symbol coverage establishes
routing only. The [graphics test](../../crates/aim-linux-abi/tests/graphics.rs)
checks the exercised layouts and results.

Scalar commands preserve register widths. Flat pointer payloads use bounded
copies. The daemon checks the actual buffer binding before requesting pixel
or index data or accepting an offset. Context state tracks vertex sources,
mapped ranges and pixel layout. The daemon enables ANGLE's emulated
multi-draw extensions on Metal. A single multi-draw retains every vertex
range and uses either copied client indices or element buffer offsets.

For `glTexSubImage2D` client pixels from 8 KiB through 64 MiB, each worker
lazily opens a second shared mapping, writable by the client and read-only
to the renderer. The command carries an offset only after the full copy.
The renderer checks the unpack state, byte count and range. Before reuse
the client waits for the worker to consume prior commands. Ordinary batches
use up to 4 MiB of the mapping, larger transfers use it individually.
The [fork test](../../crates/aim-host-gpu/tests/fork.rs) queues five 1 MiB
stripes, overwrites the source and reads each stripe back. Smaller textures
stay inline, larger ones stream, and unpack buffers keep their GL offsets.

Other large uploads bypass the thread's batch queue. Transfers use a signed
32-bit byte limit (2 GiB minus one byte). The threaded test compares a
64 MiB + 16 byte buffer and checks a pixel read past the 64 MiB boundary.
Use trusted input. Malformed layouts or broken connections can still abort
the client.
See [#3117](https://github.com/hahnlee/aim/issues/3117).

Each session gets its own ANGLE display key. A private build of ANGLE makes
the EGL validation switch thread-local. Workers apply their own session's
setting before dispatch. The native comparison terminates each child display
while the parent continues checking its original pixels.

## Window buffers and native fences

The Android driver supplies the borrowed gralloc fd alongside the local
mapping. The direct path uses the mapping. The renderer proxy transfers
the fd once per cached image over SCM_RIGHTS. The server maps the same
pages and gives Metal the unmap callback, so outstanding commands can
keep the buffer alive past EGL image destruction. Only session-local
image IDs cross the socket. The server uses AIM's usual framebuffer blit
and Metal shared events. Completion sync_files travel back to the guest,
which adopts them into its fd table. A GPU wait imports a duplicate and
leaves the caller's descriptor with the caller.

The window check uses the Android ImageReader BufferQueue. The host keeps
a fence pending until the guest acquires a queued image asynchronously
and observes that its acquire fence is still pending. After release the
guest checks every pixel of 32 distinct frames and requires a repeated
buffer ID. A separate 200-frame loop times draw, swap and acquisition.
The native fence loop measures 500 draws with export and poll. Both
loops run outside the two-child offscreen measurements.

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
