# Testing the [Metal renderer](README.md)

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
