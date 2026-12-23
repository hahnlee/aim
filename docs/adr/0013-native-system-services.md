# ADR 0013: Android's system services as native macOS implementations

Status: accepted 2026-09-29 (migration tracked in #153). Amended by ADR
0014: a service may also be served in the app process, its binder interface
kept for compatibility.

## Context

ADR 0012 runs the pinned Android userspace on a Linux syscall layer, and
compatibility comes from the original code. It also means that a whole
Android system boots before the first app window, and that Android manages
things a Mac already owns: windows, notifications, the clipboard, location,
appearance, power.

Wine is fast because it implements the Windows API on the host and runs each
program as one host process. An Android app's process (ART, framework.jar,
its native libraries) talks to the system almost only through binder
services, so the same is possible here, one service at a time.

An earlier runtime tried this and failed on how it was done: unversioned
reflection, no conformance bar, and everything replaced at once.

## Decision

Move system services, one at a time, from the original SystemServer to
native implementations backed by macOS. The runtime stays working at every
step.

1. **What stays original.** The app's own process is untouched (but for ADR
   0014). So is anything whose exact semantics apps depend on and that has no
   macOS owner, until a replacement passes its conformance bar.
2. **The replacement unit is a binder service.** A replacement implements
   the service's AIDL interface at the pinned image's version, with
   transaction codes generated from the pinned AIDL (never reflection), and
   is registered with servicemanager under the original name. The original
   service is then not started. Apps and the original framework code in
   their processes cannot tell the difference.
3. **Where a replacement lives.** It is Rust and runs on the host, as a
   binder process of the driver inside guest-init, using macOS for what macOS
   owns. It keeps whatever state Android persists in Android's formats while
   the original still reads them.
4. **Conformance bar.** A service is replaced only when its replacement
   passes the CTS-derived tests of that service's API, and the app checks
   (the integration gate, Settings, Chrome, Calculator and the tracked
   game set) still pass. A CTS-derived test reproduces what a CTS test
   asserts (inputs, results, status codes, messages) against the native
   service through its AIDL, without booting Android, and cites the CTS
   test and the pinned original code it follows. The service's real CTS
   modules run when it replaces the original and at milestones; a test
   the original passes must pass natively, and one the original fails
   but the native service passes counts as passing. The test results are
   recorded with the change.
5. **Order.** The clearest macOS owner first:
   1. **The shell**, which macOS provides. Done
      ([m1-shell.md](../m1-shell.md)): the image has no SystemUI, launcher or
      wallpaper picker.
   2. **Services with a macOS owner** that are leaves: nothing in
      system_server reaches them through an interface a binder cannot carry.
      `clipboard`, `vibrator_manager`, `location`, `thermalservice` and
      `uimode` are native ([system-services.md](../system-services.md)).
   3. **The core** (ActivityManager, ActivityTaskManager, WindowManager,
      and what they hold as classes: app ops, permissions, power, display)
      stays original. The Mac is connected to it at the edges instead:
      the bridge, the HALs, a task organizer, a notification listener.

## PackageManager stays original

A native PackageManager was built beside the original and withdrawn
(#3289). Its largest surface is not binder: inside system_server
`PackageManagerInternal` (134 abstract methods) is used by 111 files in 54
subsystems, with `Computer` snapshots and `PackageManagerLocal`, so a native
owner has to serve every one of them through a replica of its state. The
standalone App Host image that depended on it was removed with it (#3290).
Permissions and app ops are held by the same originals and stay with them.

## Exceptions

Each is a `replace` or `add` in `image/overlay.toml` with its reason.

- **SystemServer does not start what is replaced.** It has no configuration
  to leave a service out, so the derived image's `services.jar` is the
  original with the one `startService(Foo.class)` call of each service in
  `image/native-services` turned into `nop`s in place. The edit is symbolic
  and verified (the class, the call and its unused result), so a changed
  SystemServer fails the build. The jar's oat files name its entries by CRC;
  the `oat` node compiles them again for the edited jar.
- **Redirected call sites** (#702). `image/system-server-redirects` can name
  call sites of `services.jar` that call a static method of
  `aim-services.jar` instead. It is empty.
- **The system_server bridge** (#430, #520). What native services need from
  system_server's internals, and from being a process ActivityManager knows,
  comes through one device-specific system service
  (`dev.aim.server.DeviceServices`, `java/device-services`), which the
  platform starts by the vendor's configuration
  (`config_deviceSpecificSystemServices` in a static overlay). It answers
  the system uid only. The overlay is signed with AOSP's public test key (a
  user decision on #520). A persistent proxy app, or a process record made
  for the host, was weighed and not chosen
  ([system-services.md](../system-services.md#the-system_server-bridge-430)).
- **The notification permission** (#470, a user decision). An app's request
  for `POST_NOTIFICATIONS` shows only the Mac's prompt: the device's
  `ActivityInterceptorCallback`, the vendor's hook for activity starts,
  redirects a request for that permission alone to an invisible activity of
  ours. Every other permission goes to PermissionController. The exception
  ends if PermissionController is ever native (#550). WindowManager takes one
  callback per product, so `ProductInterceptor` hands each start to this one
  and to the window shell's `LaunchModes`, which only notes the windowing
  mode a start asks for ([notifications.md](../notifications.md)).
- **The shell's replacements.** An empty home, a static wallpaper, a static
  overlay of framework-res, the native `IStatusBar` and the window shell, a
  task organizer and transition player
  ([task-organizer.md](../task-organizer.md)). SystemUI's original APK is
  kept byte for byte under `/system/usr/share/aim/shell-res.apk`, outside
  every package scan root, only for its translated consent resources (#590).

## Consequences

- ADR 0012's "unmodified, only below the guest" principle applies to the
  app's process and to originals not replaced.
- Android upgrades cost more than a new image pin: every replaced service
  tracks its AIDL and CTS at the new version. The generated transaction
  codes and the CTS bar make that work mechanical rather than guesswork.
- Google Play services and apps that inspect the system depend on many
  services at once. They are the compatibility risk and are tested at every
  step.
- Reflection, name interception and app-specific branches stay forbidden.
- Each step records targeted measurements and its CTS results in
  [system-services.md](../system-services.md) and its PR.
