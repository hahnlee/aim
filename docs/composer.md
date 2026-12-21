# Composer (ADR 0012, phase P4)

The original SurfaceFlinger composes the guest's display, and a macOS window
shows it. The derived image's vendor partition provides the composer HAL,
as a device vendor would:

| Piece | Where |
| --- | --- |
| `android.hardware.graphics.composer3.IComposer/default` V4 (Rust guest service) | `hal/graphics/composer`, `/vendor/bin/hw/android.hardware.graphics.composer3-service.aim` |
| Host module `display` (id 3) | `crates/aim-host-display` (library) |
| Display server `aim-display` (window, Metal layer, display link) | `crates/aim-host-display/src/bin/aim-display` |
| ABI (functions, argument blocks, events) | `aim_hostcall::display` |
| `GL_OES_EGL_image_external`, which RenderEngine needs | `hal/gles/src/external.rs` ([gles-driver.md](gles-driver.md)) |

```text
SurfaceFlinger ──binder──▶ composer HAL ──host-call──▶ module `display` ──socket──▶ aim-display
 (RenderEngine: GLES        (guest ELF)                (in the HAL's            (AppKit main thread:
  over ANGLE into the                                   linux-run)               NSWindow + CAMetalLayer,
  client target)            ◀── vsync records on an fd the HAL reads ◀────────── CVDisplayLink)
```

## Decision: a separate display server process

ADR 0012 left open whether the composer becomes a host-native exception. It
does not: the composer HAL is an ordinary guest service over the original
libbinder_ndk, like the other HALs. Its host side is the module `display`,
but the window lives in a separate host process, `aim-display`, not in
the composer's `linux-run`:

- **AppKit needs the main thread.** A `linux-run` process's main thread is
  the guest's main thread (Linux has the leader's tid equal to the pid, and
  guest code blocks it at will). Running AppKit there would mean moving
  every guest off its main thread.
- **The window outlives the composer.** The composer (and with it
  SurfaceFlinger, `onrestart`) may restart; the window and its display link
  stay, as a panel stays when the HWC process dies.
- **One AppKit owner.** Input (P5) arrives as AppKit events on this window
  and becomes the syscall layer's evdev devices, read by inputflinger in
  another process ([input.md](input.md)). The window's owner feeds them;
  it is aimd's role once that daemon exists, as the binder host is.
- **The cost is small.** A buffer crosses once, as its fd (`SCM_RIGHTS`);
  a present is one 56-byte record. Nothing is copied on the way.

`linux-run --display SOCKET` names the server. guest-init passes it (and
`--gpu`) to every service when `linux-run` lists the option
([guest-init-contract.md](guest-init-contract.md)).

## Buffers and presents

- **Import.** A client target buffer is a memfd, which on the host is a
  file. The HAL passes its fd, format, size and stride
  (`FN_IMPORT`), the module sends the fd to the server, and the server
  maps it once (`MAP_SHARED`, read-only), wraps the mapping with
  `newBufferWithBytesNoCopy`, and makes a linear `MTLTexture` over it, as
  the GPU module does ([graphics-buffers.md](graphics-buffers.md)). A
  buffer is named by its gralloc buffer id, which is unique across
  processes. The HAL releases it when its last client-target slot is
  reused.
- **Present.** A present carries two fences as `SCM_RIGHTS`: the client
  target's acquire fence, and the writer of a new present fence whose
  sync_file the HAL returns to SurfaceFlinger. The server waits for the
  acquire fence (up to 3 s), so the HAL's present does not block
  SurfaceFlinger. One render pass samples the texture into the layer's
  next drawable. That is the one copy per frame, and a necessary one:
  drawables belong to Core Animation, and `CAMetalLayer` has no RGBA8
  format, so the pass also swizzles. It scales when the window is resized
  (the display mode stays fixed, `resizeAspect`). The server waits for the
  pass to finish before it reads the next request, so a buffer is free
  again once the next present has been processed. The drawable's presented
  handler signals the present fence with `presentedTime` (converted to
  `CLOCK_MONOTONIC`), or the handler's time when Core Animation dropped the
  frame. Core Animation runs these handlers under a lock that adding one
  waits for, so the server adds them holding none of its own (#436).
  The fence's time is the display's first vsync at or after that time, as
  a panel's present fence signals at the refresh that starts showing the
  frame; a dropped drawable, or a window host's read of the frame, is not
  at a refresh by itself. While the Mac shows no windows (its screen
  locked or its main display asleep), Core Animation shows no drawable and
  runs no presented handler until it does again, possibly hours later, so
  the server follows the screen's locking and the displays' sleep: the
  drawables waiting when it stops, and those of a present while it lasts,
  are not shown, and a fence none of whose drawables was shown signals at
  the vsync with `-ENODEV`, which SurfaceFlinger reads as no present time
  (#1931).
- **Display mode.** The window's content in backing pixels: by default the
  main screen's visible frame, `--size WxH` otherwise. In window mode
  (`--mode windows`) it is the main screen in backing pixels, and each task
  window shows its task's layers ([windows.md](windows.md),
  [layers.md](layers.md)). Its density is the
  screen's (backing pixels per inch from `CGDisplayScreenSize`), its
  refresh period the display link's nominal one. Android pixels are backing
  pixels, never points.

## Native H.264 stream on macOS

Pass `--video-stream` to `aimctl start` or `aimctl run` to enable a local
stream for that guest. A standalone `aim-display` accepts the same flag.
For a compositor socket named `display`, connect to `display.h264` in the
same directory. The server appends `.h264`
to the complete socket path. The endpoint has mode 0600 and checks the
connecting process's effective user ID. Two connections can overlap during
a settings change, each with its own encoder.

Send the four bytes `AIMV`, followed by four unsigned 32-bit big-endian
integers in this order.

| Field | Value |
|---|---|
| Version | 1 |
| Maximum dimension | Longest output edge in pixels. Zero uses the display size. The encoder scales to fit, rounds dimensions down to even pixels (minimum two), and never upscales. |
| Maximum FPS | Zero accepts every compositor present the encoder can take. A positive value caps submission rate. |
| Bitrate | H.264 target bits per second. Zero chooses a target from the output area and nominal refresh rate. |

The server replies with the scrcpy v4 video preamble. It sends a zero byte, a
64-byte NUL-padded device name, the four bytes `h264`, then the big-endian
32-bit values `0x80000000`, width and height. Each following packet starts
with a big-endian 64-bit flags/PTS field and a big-endian 32-bit payload size.
Bit 62 identifies an Annex B SPS/PPS configuration packet. Bit 61 identifies
a keyframe. Frame timestamps use the Mac's monotonic clock in microseconds.
A new connection starts with the latest real frame when available. Write the
single byte `0x11` to request fresh SPS/PPS and an IDR, including on a still
screen. Close the socket to unsubscribe.

The device window and headless Metal renderer use the same path for a client
buffer or a complete stack of layers. A subscription adds a render pass to
the compositor's Metal command buffer at the negotiated resolution. Its
IOSurface-backed Core Video pool and its encoder-to-socket pipeline each
have a three-frame limit. VideoToolbox accepts a surface after the GPU has
finished writing it. A busy encoder or socket can skip new inputs. Each
subscriber owns its own encoding and writing queues. The server requires
the macOS 12 or later hardware H.264 encoder in low-latency mode.

Run `cargo test -p aim-host-display --test video -- --nocapture` on a Mac
with Metal and hardware H.264. The test also uses FFmpeg to decode and check
the pixels of both composition paths across a settings change and reconnect.

## Vsync

`CVDisplayLink` on the main display (a display's refresh, not a timer;
#68). Its callback is late by a varying amount, and its `inNow` is the
callback's own time, with about 1 ms of jitter. Its `inOutputTime` comes
from the link's model of the display's timing and is exact to the tick. The
vsync reported is the model's last refresh before the callback. It is
in the guest's `CLOCK_MONOTONIC`, which counts the same host ticks.

Host code never calls guest code, so vsyncs travel as 32-byte
`display::Event` records on the server connection, whose fd the HAL
receives from `FN_CONNECT`. A thread in the HAL reads them and calls
`IComposerCallback.onVsync` while SurfaceFlinger has vsync enabled; the
flag is held over each call, so none follows `setVsyncEnabled(false)`
(HWC2's `setVsyncEnabled(DISABLE)`). A stop reaches the server after the
call returns: the server changes a client's flag under the lock it sends
vsyncs under, then sends `VSYNC_STOPPED`, which no vsync of that client
follows until it starts them again. The server runs the display link only while a client has vsync enabled, as a
display controller raises its vsync interrupt only while the driver asks
for it; the first vsync comes 5–14 ms after enabling. The server declares
its activity latency-critical, so App Nap does not throttle the link while
the window is in the background.

SurfaceFlinger's vsync model (`VSyncPredictor`) learns from present
fences and asks for hardware vsync only to resync: after a mode change,
when an app asks for frames after a pause, or when a present fence does
not fit the model. It keeps vsync on for good when it ignores present
fences, which it does when the HAL reports
`PRESENT_FENCE_IS_NOT_RELIABLE` or `debug.sf.vsync_reactor_ignore_present_fences`
is set. The emulator's vendor properties, which the image starts from,
set it; `init.aim.rc` clears it (#452).

## The HAL

- **One display**, id 0, `INTERNAL`, one configuration (id 0). Hotplug is
  delivered synchronously from `registerCallback`: SurfaceFlinger
  configures the displays hotplugged during registration.
  `getDisplayConfigurations` and the legacy `getDisplayConfigs` and
  `getDisplayAttribute` describe the same mode.
- **Client composition in device mode.** Validation turns every layer
  that is not `CLIENT` into `CLIENT` (`ChangedCompositionTypes`) and states
  the client target format (`RGBA_8888`, brightness 1). SurfaceFlinger
  composes with RenderEngine (Skia on GLES, ANGLE on Metal) into the client
  target, and a present shows it.
- **Device composition in window mode** ([layers.md](layers.md)):
  `FN_CONNECT` answers the server's mode. Layers the server can draw stay
  `DEVICE` or `SOLID_COLOR`, the `CLIENT` ones are made contiguous in z,
  and a present (`FN_LAYERS`) sends every layer with its buffer, geometry
  and visible region; each Mac window draws its own task's layers. Each
  buffer a present replaced is released on its present fence.
- **The cursor** is the one layer left as it asked: a `CURSOR` layer (the
  mouse pointer's sprite, [input.md](input.md)) stays `CURSOR`, the
  display's hardware cursor, which is the Mac's own cursor over the
  window. It is not drawn. Its buffers are imported like the client
  target's (per slot, as SurfaceFlinger sends a handle once), and each
  buffer and position (`setLayerBuffer`, `setCursorPosition`, the display
  frame) goes to the server with `FN_CURSOR`, which shows the image as the
  Mac's cursor ([input.md](input.md), "The pointer icon"); a destroyed
  cursor layer shows none.
- **Fences.** The client target's acquire fence (RenderEngine's fence for
  its composition) goes to the display server with the present, and the
  present fence comes back (see "Buffers and presents"); SurfaceFlinger
  releases the previous client target on it. Client composition needs no
  release fences of its own: SurfaceFlinger releases the layers' buffers
  on RenderEngine's fence. `getCapabilities` reports no capabilities:
  present fences are reliable, and SurfaceFlinger predicts vsync from
  them ("Vsync").
- **Frames in flight.** A frame is on screen, and its present fence
  signals, about two vsyncs after SurfaceFlinger presents it (Core
  Animation shows a drawable at the compositor's next refresh). With two
  client targets, RenderEngine waited for the one it drew into two frames
  ago to be released on a present fence, and with GL backpressure
  SurfaceFlinger skipped a vsync while the previous present fence was
  pending: it presented every other vsync, and apps waited about 30 ms in
  `dequeueBuffer` for each frame. `init.aim.rc` sets
  `ro.surface_flinger.max_frame_buffer_acquired_buffers` to 3 and
  `debug.sf.enable_gl_backpressure` to 0. A Settings scroll went from
  92–96 % janky frames (p50 57–61 ms, presents 33 ms apart) to 4–7 %
  (p50 18–19 ms, presents 16.7 ms apart) on the same boot (host load
  average 3–60 before, about 25 after, 2026-09-29); with only one of the
  two it stayed at every other vsync.
- **Device mode keeps client composition.** In a Settings scroll
  SurfaceFlinger's RenderEngine thread spent under 1 % of its samples in
  GL once composition no longer waited for the GPU; device composition
  would save little there. Window mode needs it for its windows to show
  only their own tasks.
- **Unsupported** (`EX_UNSUPPORTED`, and SurfaceFlinger takes its fallback):
  virtual displays, readback, identification data (SurfaceFlinger uses the
  port), content sampling, per-frame metadata, HDR conversion, overlay
  properties, LUTs, picture profiles and boot display configs.
- A new `createClient` (a restarted SurfaceFlinger) resets the display.

## Boot

With the derived image built (`cargo aim build`, which mounts it at
`target/aim/derived`, root `target/aim/derived/root`):

```sh
aim-display --socket /tmp/display.sock &
guest-init --image IMAGE --data DATA --run \
  --gpu _build/angle-source/out/AimRelease --display /tmp/display.sock \
  --only logd,servicemanager,hwservicemanager,vold,vdc,keystore2,vendor.keymint-default,vendor.graphics.allocator,vendor.hwcomposer-3,surfaceflinger,bootanim
```

- vold, vdc, keystore2 and the KeyMint HAL encrypt `/data`: a subset
  without them ends at `installkey` (ADR 0016).

- SurfaceFlinger needs `hwservicemanager` from the image: it registers
  the deprecated HIDL `IDisplayService` and waits for
  `hwservicemanager.ready`. Everything else it asks for is optional, and it
  continues without it: configstore, the power HAL, statsd and
  displayservice.
- SurfaceFlinger starts `bootanim` itself (`ctl.start`). The original
  `/system/bin/bootanimation` plays `/product/media/bootanimation.zip`
  in the window at 60 fps when it survives its start. It is often
  SIGKILLed about 0.25 s after it starts, while it preloads the zip. Nothing
  in the syscall layer or the guest sends that signal, the kernel gives no
  exit reason, and no crash report is written. The kill needs binder
  traffic, since it does not happen while the binder host is stopped. Until
  that is found, a manual `bootanimation` that survives its first second
  keeps running, and `screencap` works every time.

## Measured (M2 Pro, 60 Hz virtual display, 1080×1920)

| What | Value |
| --- | --- |
| Vsync interval (display link model), mean and SD | 16666.8 µs, 0.4 µs |
| Display link callback after the reported vsync | about 10 ms (the model's phase) |
| Vsync record sent to `onVsync` returned, in the HAL | 92–116 µs mean, 0.8–3.2 ms max (idle system) |
| Frames presented, bootanimation | 59.7–59.9 per second |
| Present, request to GPU done (drawable, pass, wait) | 0.62–0.74 ms mean, 2.4 ms max |
| GPU time of the present pass | 0.13–0.16 ms |
| RenderEngine shader cache (134 shaders), cold / warm ANGLE cache | 12.7 s / 0.43 s |

Before the App Nap fix, the display link dropped to about 5 Hz when the
window was in the background, and presents waited up to 400 ms for a
drawable.

## Evidence

`aim-display` prints its window number (`screencapture -l N`), and
SIGUSR1 writes the last presented buffer to its `--capture` file.
`crates/aim-host-display/tests/display.rs` covers the protocol: import,
present, capture back, and vsync intervals within 1% of the period.
