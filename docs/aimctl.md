# aimctl: the resident guest and its apps (#473)

`aimctl` (`crates/aimctl`) is the user's manager of a guest that stays up
in the background, one per data directory, and of its apps. It is built on
what the boot already uses: guest-init and its data image
([storage.md](storage.md)), aim-display, the per-app shims of aim-apps in
window mode ([windows.md](windows.md)), and linux-run joining the guest's
pid namespace. Apps are installed, opened and removed by Android's own
`pm` and `am`, run in the guest.

```sh
aimctl start                  # the guest in the background
aimctl status                 # boot state, uptime, CPU, memory, data image
aimctl shell [COMMAND...]     # a shell in the guest, or one command
aimctl apps                   # the launcher apps: package and label
aimctl install APK [SPLIT...] # pm install -r of copies of the APKs
aimctl uninstall PACKAGE      # pm uninstall
aimctl open PACKAGE           # the app, in its own window in window mode
aimctl logs [--follow] [LOGCAT OPTION...]
aimctl stop
aimctl run                    # what start runs: the guest in the foreground
```

Both `start` and `run` open a device window by default. Use `--windows`
for one window per app, or `--headless` for a 1080×1920 virtual display.
For example, `aimctl start --headless --refresh-rate 120` requests a
120 Hz guest vsync clock. The headless rate accepts integers from 1 to
1000 Hz and defaults to 60 Hz. Both visible modes follow the Mac display.

Full AIM boots use native `aim-logd`. Use `aimctl start --android-logd`
or `aimctl run --android-logd` for Android's original service, including
its full access policy, statistics and pruning. The choice lasts one boot.
The legacy `--private-logd` option forces the native daemon on full images.
App hosts keep their own service list.

Every command takes `--data DIR`, the data directory; the default is
`~/Library/Application Support/aim/data`. Tests and checks use a
disposable one. `aimctl` runs the programs beside it (`guest-init`,
`aim-display`, `aim-apps`, `aim-logd`, `linux-run`, as `cargo aim build` puts them in
`target/release`) on the derived image, ANGLE and MoltenVK that `cargo aim
build` built (docs/build.md).

`start` and `run` also accept `--image DIR`, `--host-runtime DIR` and
`--userdata DIR` to select an image root, host programs and data-template
directory. The selection is saved with the resident state and forwarded
when `start` launches `run`; later shells and app scans use that same image
and runtime. Shells enter the running init's authenticated mount namespace.
`aim-apps` itself still runs beside aimctl; its image and display host use
the saved selection. Existing state files without a selection use the
normal build paths.

Captured guest commands preserve unsuccessful exit status and stderr. Their
deadline also bounds inherited output writers; command timeout terminates and
reaps only the directly started child PID (#1268). The separate resident-stop
session fallback is not covered by this command-runner correction.

## The resident guest

`aimctl run` is the guest's keeper: it starts aim-display in the selected mode and, beside it, guest-init
on the data directory (which waits for the display server's socket before
anything that connects to it), then in window mode `aim-apps shims
--watch` (a shim per launcher app, following installs), and stops them when guest-init ends or
it gets SIGTERM, SIGINT or SIGHUP: guest-init stops its services and
detaches the data image (three minutes at most, then it is killed), then
the display server and the shims' keeper get SIGTERM (ten seconds, then
SIGKILL; an app-modal alert of the display server is ended first). The
shims quit with the display server.

Before final DATA cleanup, the keeper allows up to ten seconds within
the remaining cleanup budget for registered processes to exit. It checks
both PID and birth time and scans the registry again after waiting.
Registration alone never authorizes a signal. A live worker at the
deadline prevents detach and makes the cleanup receipt report failure.

On a stop request the keeper first checks `sys.boot_completed` (one
second). If set to 1, it asks PackageManager to flush user 0's pending
package restrictions through `IPackageManager.flushPackageRestrictionsAsUser`
(two seconds). Both commands run inside the stop deadline. A missing
service, timeout or Binder error is logged and teardown continues.
This saves package settings independently of the permission module's
role updates.

`aimctl start` runs `aimctl run` in a session of its own, with its output
in the log, and returns once guest-init has laid out the guest (the first
start creates the data image). `aimctl status` then says `booting`, and
`running` once Android set `sys.boot_completed`. `aimctl stop` sends the
keeper SIGTERM and waits until it is gone; a keeper still there after four
minutes is killed with its session (the display server, the shims' keeper
and guest-init), and `stop` says so.

Beside the data directory `DATA` (its image `DATA.asif`, guest-init's
`DATA.lock`) lies `DATA.aimctl/`:

| File | What |
| --- | --- |
| `lock` | held (`flock`) by `aimctl run` while the guest is resident |
| `state` | the keeper's pid, guest-init's pid (its binder is `dev.aim.guest-init.<pid>.binder`), the mode and the start time |
| `log` | the output of the keeper, guest-init, aim-display and aim-apps |
| `display`, `capture.bmp` | aim-display's socket and captures (SIGUSR1) |
| `apps/` | the shims (window mode), registered with Launch Services; they also show the guest's notifications ([notifications.md](notifications.md)) |

**One guest per data directory.** A guest is resident while the keeper
holds `lock`; a `state` left by a keeper that was killed is not one.
`start` and `run` refuse a data directory with a resident guest, and one
whose data image another guest-init holds (`DATA.lock`, as `cargo aim
boot` on it does).

## The app host

With `--image` an app host image ([app-host.md](app-host.md),
`tools/app-host-image.sh`), the resident guest boots without
system_server: guest-init starts only the services the image lists in
`/system/etc/aim/app-host-services` (`--only`). `aimctl status` says
`running` once UserManager reports user 0 unlocking or unlocked. Agent
startup precedes package construction and CE storage preparation; until the
user unlocks, Android resolves only direct-boot-aware activities. `aimctl
open PACKAGE` asks the app host to start the package's launch activity
(`aim.app_host`), which it resolves as `getLaunchIntentForPackage` does;
it returns in about 0.3 s, and the app's first frame follows about 0.6 s
after the command (Calculator, 2026-10-17). With `--windows` the app
host is the display server's task bridge ([windows.md](windows.md), "The
app host"): each app opens in its own window, and `open` opens its shim
as with a whole Android.

## Talking to the guest

`shell`, `logs`, `install`, `uninstall`, `open` and `status` run guest
programs with `linux-run --root <derived> --path-map DATA.run/path-map
--binder dev.aim.guest-init.<pid>.binder --by-pid DATA.run/identity/by-pid`,
so they see the guest's files, reach its services, and see and signal its
processes (`ps -A`, `kill`), as `adb shell` does on a device. Like adbd's
shell they inherit init's global environment (`DATA.run/environ`:
`PATH`, `BOOTCLASSPATH`, `ANDROID_*`, ...), so `app_process` tools such
as `uiautomator` and `am instrument` run; an interactive shell also gets
the terminal's `TERM`.

If a shell child fails, aimctl reports its host PID, captured kernel birth,
raw wait status, exit code and signal on stderr before mapping the status to
the CLI exit code. This distinguishes a child's explicit exit 137 from SIGKILL
(#1311); the wait does not depend on inherited output writers closing.

- **install** copies the APKs (APFS clones) into the guest's
  `/data/local/tmp`, runs `pm install -r` on them (several APKs are one
  app with its splits) and removes the copies; the APKs themselves are
  never changed. Runtime permissions are not granted: the app asks for
  them as on a phone. In window mode the shim of a new launcher app
  appears within the keeper's poll (two seconds), and an uninstalled
  app's shim goes.
- **apps** lists the launcher apps as aim-apps finds them: the image's
  and `/data/app`'s APKs with an enabled MAIN/LAUNCHER activity, less the
  packages and components disabled for user 0.
- **open** in window mode opens the app's shim (`open`), which launches
  the app in a new task and hosts its windows under its own Dock icon; in
  device mode, or before the shim exists, it runs `am start -W` of the
  launcher activity.
- **logs** is `logcat -d`, or `logcat` with `--follow`; other options go
  to logcat (`aimctl logs -b events`, `aimctl logs -s ActivityManager`).
- **status** measures guest-init and the linux-run processes on the
  guest's path map (`ps`: resident memory summed over them, so a
  shared page counts in every process that maps it; recent CPU in percent of a core)
  and the data image (what its file occupies, and what the guest's
  files use while it is attached).

`install`, `uninstall` and `open` wait for `sys.boot_completed`; the
framework calls have time limits (ten minutes for `pm install`, two for
the others).

## Checked (2026-09-30)

One session in window mode on a fresh data directory, M2 Pro, other agents'
builds loading the host:

| Step | Result |
| --- | --- |
| `start --windows` | back after 2 s (`booting`); a second `start` refused ("already running") |
| `status` | `running` 17 s after start; 89 processes, 441 MB image |
| `shell getprop ro.build.version.release`, `shell ps -A` | `16`; 95 lines, the guest's processes |
| `install` Calculator (a copy of `_build/installed-apps`'s APK) | `Success`; the APK's sha256 unchanged |
| `apps` | 19 launcher apps, Calculator among them; a shim for each |
| `open com.android.calculator2` | the shim opened; Calculator the resumed activity, displayed in 428 ms |
| `logs -s ActivityTaskManager`, `logs --follow` | the launch's `START` and `Displayed`; 494 lines in 5 s |
| `uninstall com.android.calculator2` | `Success`; gone from `apps` |
| `stop` | `stopped` after 22 s; no process of the guest left, the data image detached |

`pidof` of a running app finds nothing: other processes see an app's
`/proc/<pid>/cmdline` empty (#238).
