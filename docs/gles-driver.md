# GLES driver (ADR 0012)

The derived image's GPU driver is `/vendor/lib64/egl/libGLES_aim.so`, a
guest ELF library that the original `/system/lib64/libEGL.so` loads like any
device's driver. Every EGL and OpenGL ES entry point in it is a thunk that
makes one host call. Standard boots forward supported calls through
the [renderer proxy](../tools/gpu-study/README.md) to ANGLE in a separate
process so forked children can compile shaders. The direct backend described
below runs ANGLE in process and can pass guest pointers unchanged.

| Piece | Where |
| --- | --- |
| Guest driver (Rust cdylib) | `hal/gles` |
| Thunks, generated from the Khronos registry | `tools/gen-gpu-thunks.py` → `hal/gles/src/thunks.rs`, `crates/aim-host-gpu/src/table.rs` |
| Host module `gpu` (id 2) | `crates/aim-host-gpu` |
| ABI (functions, argument blocks) | `aim_hostcall::gpu` |
| Graphics buffers it renders into | [graphics-buffers.md](graphics-buffers.md) |

## Loading

The original loader (`frameworks/native/opengl/libs/EGL/Loader.cpp`) tries
`libGLES_<suffix>.so`, then `libEGL_`/`libGLESv1_CM_`/`libGLESv2_<suffix>.so`,
in `/vendor/lib64/egl`, for the first set property of `persist.graphics.egl`,
`ro.hardware.egl` and `ro.board.platform`, and loads it into the `sphal`
namespace. One library serves EGL, GLES 1 and GLES 2/3.

- `ro.hardware.egl` comes from the device's init script:
  `/vendor/etc/init/hw/init.aim.rc` sets it to `aim`.
- The driver needs only LL-NDK libraries: libc, libdl and
  `libnativewindow.so` (for `ANativeWindow_dequeueBuffer` and friends).
- `linux-run --gpu DIR` names the directory of the host's ANGLE
  (`libEGL.dylib`, `libGLESv2.dylib`; the pinned build is
  `target/aim/angle`, Metal backend only). Without
  it, `eglGetDisplay` fails and GL calls do nothing.
- The ANGLE pin is `37c976ffba9d2940add977cad9945b23de14c150`
  (`upstream/angle.lock`), a checkout of
  `chromium.googlesource.com/angle/angle` (with `gclient sync`) in
  `_build/angle-source`. Use `cargo aim build angle` to build the Metal
  backend with the pinned SDK and readback patch ([build.md](build.md), "ANGLE").

## Pixel readback

For a full 2D RGBA8 or BGRA8 level at least 256 pixels on each side and
at most 16,777,216 pixels, AIM enables ANGLE's Metal staging buffer.
The GPU copies the level once instead of the CPU calling `getBytes` per
row. ANGLE still handles clipping, row order, format conversion and pack
state. The limit caps temporary storage at 64 MiB. A partial read would
also copy the entire level, so it keeps ANGLE's default path. Reads into
an application's pixel pack buffer already take a separate path.

## Opaque surfaces

The [Metal RGB8 patches](../patches/angle/) apply to the pinned ANGLE
revision under its BSD-3-Clause license. They add single-sample RGB888
window and pbuffer configs alongside the existing RGBA8888 configs.
Metal allocates BGRA8 storage, with the hidden alpha initialized to one
and masked off for writes. Metal advertises `EGL_KHR_gl_colorspace` so
Android's EGL loader accepts explicit sRGB windows. These use Metal's
sRGB pixel format. Android queues RGBX8888 buffers for the RGB888 config.

At swap, the renderer matches the destination texture view to the draw
surface's color space. A buffer can alternate between linear and sRGB
windows, so each encoding gets a separate cached framebuffer. The copy
preserves the application's pending GL errors. If the blit fails, the
driver cancels the buffer instead of queuing an invalid frame.

## Thunks

`tools/gen-gpu-thunks.py` forwards every command that the registry defines
(`gl.xml`, `egl.xml`, and ANGLE's own `gl_angle_ext.xml`/`egl_angle_ext.xml`)
and that the pinned ANGLE build exports: 935 entry points, 112 of them EGL.
The output is checked in, so a build needs neither the registry nor ANGLE.
Rerun the script after changing the ANGLE pin.

- **One call.** A thunk stores its arguments into the callee's register
  image on its stack (integer values, then float values, then the stack
  words laid out as Apple's arm64 ABI packs them, 8 bytes each) and makes
  host call `FN_TABLE_BASE + index`. The host copies the image into x0–x7
  and d0–d7, copies the stack words, and calls ANGLE's entry point; x0 comes
  back unchanged. The host side is one assembly trampoline, not per-function
  code. The call is an out-of-line `svc` stub, so a thunk saves only what
  AAPCS64 makes a caller save.
- **Agreement.** Guest and host use the same generated table. `FN_INIT`
  compares its hash and length; a mismatch fails `eglGetDisplay`.
- **Availability.** `FN_INIT` also returns a bitmap of the entry points ANGLE
  resolved; `eglGetProcAddress` returns a thunk only for those.
- **Callbacks.** Host code never calls guest code (host-call rule). Commands
  taking a function pointer are not forwarded:
  `glDebugMessageCallback(KHR)`, `eglDebugMessageControlKHR` and
  `eglSetBlobCacheFuncsANDROID` are accepted and never call back, and
  `EGL_ANDROID_blob_cache` and `EGL_KHR_debug` are withheld from the
  extension string.
- **Autorelease pools.** EGL calls create Metal objects; guest threads have
  no pool, so the host wraps each EGL call (not GL calls) in one.

## EGL on the Android platform

`hal/gles/src/egl.rs` implements what the Android platform adds to EGL; every
other call is a plain thunk.

- **Display.** `eglGetDisplay(EGL_DEFAULT_DISPLAY)` and
  `eglGetPlatformDisplay(EGL_PLATFORM_ANDROID_KHR)` are ANGLE's Metal
  display, created on first use (see "Displays and fork"). ANGLE's Metal
  backend offers OpenGL ES 3.0.
- **Configs.** `EGL_RECORDABLE_ANDROID` and `EGL_FRAMEBUFFER_TARGET_ANDROID`
  are true for every config and dropped from `eglChooseConfig` lists;
  `EGL_NATIVE_VISUAL_ID` is the `PixelFormat` of the config's color buffer
  (8888 → `RGBA_8888`/`RGBX_8888`, 565, 1010102, FP16).
- **Window surfaces.** An `ANativeWindow` surface is a host pbuffer of the
  window's size, which is the surface's default framebuffer. On
  `eglSwapBuffers` the driver dequeues a buffer, imports it (once per
  buffer), and the host (`FN_PRESENT`) blits the pbuffer into it through a
  framebuffer with `GL_MESA_framebuffer_flip_y`, so the buffer's row 0 is the
  top of the image as Android expects. Each context caches a framebuffer
  per buffer and encoding until the image or context is destroyed. The
  buffer is then queued with a fence for the blit (see "Synchronization");
  nothing waits for the GPU. A new
  window size takes effect at the next swap (a new pbuffer, rebound if
  current). `eglSwapBuffersWithDamage` presents the whole surface;
  `eglPresentationTimeANDROID` and `eglSwapInterval` go to the window.
- **Native buffers.** `eglCreateImageKHR(EGL_NATIVE_BUFFER_ANDROID)` maps
  the buffer (graphics-buffers.md, "GPU access") and the host imports the
  mapping as a linear Metal texture, then as an ANGLE `EGLImage`: sampling
  and rendering use the buffer's memory directly. `RGBX_8888` imports with
  a `GL_RGB` internal format, so alpha reads as 1.
- **Extensions added**: `EGL_ANDROID_image_native_buffer`,
  `EGL_ANDROID_recordable`, `EGL_ANDROID_framebuffer_target`,
  `EGL_ANDROID_presentation_time`, `EGL_KHR_swap_buffers_with_damage`,
  `EGL_ANDROID_native_fence_sync`.
- **Zero-copy window surfaces** (rendering into the dequeued buffer
  instead of the pbuffer) are not done: it would mean emulating
  framebuffer 0 of every context (bindings, queries, `glDrawBuffers`,
  invalidation, depth and stencil), and HWUI, lacking
  `EGL_EXT_buffer_age`, asks for `EGL_BUFFER_PRESERVED`, which a
  per-buffer target cannot give without the same copy. With fences, the
  blit costs about 0.2 % of the RenderThread's time in a Settings scroll
  (M2 Pro).

## Displays and fork

Zygote preloads the driver: `ZygoteInit.preload` →
`nativePreloadGraphicsDriver` → HWUI's `zygote_preload_graphics`, which
calls `eglGetDisplay(EGL_DEFAULT_DISPLAY)` when HWUI renders with GL. It
then forks every app without exec. ANGLE's `eglGetPlatformDisplay` already
creates the Metal device (`angle::IsMetalRendererAvailable` calls
`MTLCreateSystemDefaultDevice`, which connects to the window server through
SkyLight), and no host object of a parent is any use to a child. A child of
Darwin `fork()` could not even compile shaders ("Unable to reach
MTLCompilerService"), so app windows stayed black (#233) while
SurfaceFlinger, started by exec, drew. Standard boots run Metal in the
daemon. A [native fork child](fork.md#android-zygote-study) starts a new
renderer session on demand. Direct ANGLE still requires spawn once loaded.
The host module (`crates/aim-host-gpu`) keeps Metal out of zygote.

- `eglGetDisplay`, `eglGetPlatformDisplay` and `eglGetPlatformDisplayEXT`
  record the request and return a handle, a small number
  (`src/display.rs`); nothing reaches ANGLE or Metal.
- The first call that passes the handle (`eglInitialize`) makes the request
  of ANGLE in the renderer; every EGL call's display argument (always
  the first) and `FN_IMPORT_BUFFER`'s display are translated, and
  `eglGetCurrentDisplay` returns the handle. A failed request is retried at
  the next use; the call gets `EGL_NO_DISPLAY` and fails with
  `EGL_BAD_DISPLAY`.
- A fork child takes over the handles (`fork_state`), but none of ANGLE's
  displays: each is made again on its first use there, and initialized if
  the guest had initialized it in the parent, since the guest's EGL will
  not ask again. A spawned child also loads the driver on the first forwarded call if
  the parent had loaded it (`FN_INIT`, which libEGL's loader triggers
  through `eglGetProcAddress`, runs only in zygote).
- In such a child, a request for a display that reaches the driver starts
  making ANGLE's display on a host thread, so that the Metal device (~40
  ms, most of it `MTLCreateSystemDefaultDevice` reaching the window server)
  is ready before the first `eglInitialize`. HWUI's driver preload
  (`RenderThread::preload`) asks for the display when the app binds, long
  before its first frame, and libEGL passes the request of a child on to
  the driver rather than answering it from zygote's cached display. An
  `eglInitialize` (or any call that passes the handle) meanwhile waits for
  the thread's display under the displays' lock. Zygote itself is not a
  fork child and still makes nothing. Loading ANGLE (~15–75 ms) happens on the same preload
  thread already. Making every fork child load ANGLE up front would cost
  about 19 MB per process that never draws.

`tests/fork.rs` runs zygote's pattern on the host (load ANGLE, get the
display, fork the way the layer does, then compile a shader unique to the
run and draw in the child), and `tests/graphics.rs` runs it in the guest
(`gles_triangle fork`), where the child of the preloading parent asks for
the display again before initializing it, as an app does.

## External textures

Skia (SurfaceFlinger's RenderEngine, HWUI) samples every buffer it only
reads through `GL_TEXTURE_EXTERNAL_OES`, which ANGLE's Metal backend does
not offer. RenderEngine aborts without it. `hal/gles/src/external.rs`
emulates `GL_OES_EGL_image_external` and `_essl3` over 2D textures, as
ANGLE's Vulkan backend does:

- A unit's external binding point is kept apart from its 2D one, since
  callers cache both. It lives in the 2D binding of a hidden unit
  `u + K`, where `K` is half the host's combined units, and the
  guest is told it has `K` units. Binding, `glTexParameter*`,
  `glGetTexParameter*`, `glEGLImageTargetTexture2DOES` and
  `GL_TEXTURE_BINDING_EXTERNAL_OES` on the external target act on the
  hidden unit.
- A texture's first bind to the external target gives it an external
  texture's initial state (`GL_LINEAR` minification, `GL_CLAMP_TO_EDGE`),
  not a 2D texture's mipmap filter, which leaves a one-level texture
  incomplete: sampling one reads opaque black.
- `glBindSampler(u, s)` also binds `s` to unit `u + K`, since a sampler
  applies to every target of its unit. Skia sets filtering only through
  sampler objects, so a hardware bitmap (a buffer without
  `GPU_RENDER_TARGET`, which Skia samples as external) was sampled with
  its texture's own state: launcher icons drew as black squares (#252).
- `glShaderSource` turns `samplerExternalOES` into `sampler2D` and drops
  the extension's `#extension` lines (keeping line numbers). It records
  the samplers' names per shader. AIM stores those names with ANGLE's
  opaque program binary and looks up their locations after link or load.
  The first use sets their default to hidden unit `K`. Writes through
  `glUniform1i`/`1iv` add `K`, and `glGetUniformiv` returns the guest unit.
  A binary without AIM's versioned header is a cache miss, so the caller
  can compile from source again.
- The extension names are added to `GL_EXTENSIONS` and to
  `glGetStringi`.

## Synchronization

`hal/gles/src/sync.rs`, the host's `src/fence.rs`, and the syscall layer's
sync_file ([graphics-buffers.md](graphics-buffers.md), "Fences").

- **Native fences.** `FN_FENCE` makes a new `MTLSharedEvent`, has ANGLE
  signal it after the current context's commands (an
  `EGL_ANGLE_metal_shared_event_sync` sync) and flushes them. One
  `MTLSharedEventListener` per process (`aim_sync_file::metal`, shared
  with the Vulkan driver) signals the fence's sync_file when the event
  reaches its value, with the time the callback ran. A present
  queues its buffer with such a fence for the blit.
- **`EGL_ANDROID_native_fence_sync`.** A native fence sync made without an
  fd is a host fence for the commands issued so far; one made with
  `EGL_SYNC_NATIVE_FENCE_FD_ANDROID` takes the fd over.
  `eglDupNativeFenceFDANDROID` duplicates the fd, status queries and
  `eglClientWaitSync` poll it. `eglWaitSync` and the window swap's dequeued
  buffer acquire import pending sync_files as Metal shared events through
  `FN_WAIT`; ANGLE queues a GPU wait without signaling the imported event
  itself. The sync-file waiter retains the event and fd until completion,
  so destroying the EGLSync or closing the caller's fd does not remove
  the dependency. Already signaled fences need no GPU wait. RenderEngine
  returns a fence for its composition, and the swap's blit fence covers
  its acquire dependency too. Present fences still signal at presentation.

`eglClientWaitSync(KHR)` on a thread without a current context polls the
sync's `EGL_SYNC_STATUS` every 100 µs up to the timeout. EGL allows such a
wait, but ANGLE's Metal backend fails it with `EGL_BAD_CONTEXT`, and HWUI's
`HardwareBitmapUploader` waits that way for the fence of its upload thread
("Failed to wait for the fence 0x3006" in the launcher).

## Measured (M2 Pro, `tests/graphics.rs`, release)

| What | Time |
| --- | --- |
| `glClearColor`, ANGLE called directly on the host | 3.8 ns |
| the same through the host dispatch (no guest) | 9.2 ns |
| `glClearColor` from the guest through the original libEGL | 15.6 ns |
| `glGetError` from the guest | 25 ns |
| 64×64 clear + triangle, pipelined | 6.3 µs/frame |
| 64×64 clear + triangle + `glFinish` | 317 µs/frame |
| window surface: triangle + `eglSwapBuffers` + consumer acquire | 326 µs/frame |
| first `eglSwapBuffers` of a buffer (import) | 1.4 ms |
| 64×64 clear + triangle + native fence + poll of its fd | 167 µs/frame (`glFinish`: 239 µs, same run) |
| window surface with fences: triangle + `eglSwapBuffers` + consumer acquire | 196 µs/frame |

The per-call cost is about 12 ns above ANGLE's own: the host-call entry
(4.6 ns), the module dispatch and the register copy. Before fences, frame
times were dominated by Metal's submit-and-wait: in a Settings scroll the
RenderThread spent 6–8 % of its time in `glFinish` at each present, and
SurfaceFlinger's RenderEngine thread as much in Skia's synchronous
submit. With fences neither waits (0.2 % and 0 % in the same scroll). The
largest GPU cost left in a new app process is compiling its shaders:
ANGLE's link of each program waits for `MTLCompilerService`, about 15 %
of the RenderThread in the first scroll of a freshly started Settings.
