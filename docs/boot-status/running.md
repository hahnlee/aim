# Boot commands, traces and diagnostics

[Boot status](../boot-status.md)

## Boot trace

Every boot writes its trace to `DATA.run/logs/boot-trace` when the app host
sets `sys.boot_completed` and again when it stops
(`crates/aim-services/src/boot_trace.rs`); it stays there until the next
boot, as the other logs do. It is always on: events are kept in memory
(the first 20000) and written whole. A line is `START END LANE WHAT ON`
in microseconds from the boot's epoch, which `ro.boottime.*` count from.
Lanes are init's main loop (`init`: each command, its waits for a
property or an `exec`, its idle queue), each service (`svc/NAME`: its
start, exit and property sets; `pid/N` for a process that is not one) and
the app host's threads (`app-host boot`, `app-host package boot`: their
stages, `package_boot::wait_for`'s waits and their property waits and
sets). `ON` is what an event waited on: `property:NAME=VALUE`,
`lane:LANE` or `stage:NAME`, or a description where nothing records the
other end.

```
tools/boot-trace.py DATA              # (or DATA.run) the critical path to sys.boot_completed=1
tools/boot-trace.py --to NAME=VALUE DATA
tools/boot-trace.py --timeline DATA   # every event, by start
```

For the original SystemServer boot, use `--to init.svc.zygote=running`
to follow init's early path. The `data-attach` lane covers template
selection and attachment. When init reaches the join before attachment
finishes, its `wait` points to `stage:data image attach` and ends before
directory preparation. The timeline shows the overlap. The path counts
the worker's time only once.

The critical path is walked back from the property's set: on a lane to
the event that ended last before it, and from a wait along its edge to the
lane that ended it, when that came after the wait began; the wait's
own step is then only the time from that end to its wake, so the steps
add up to the set's time. Consecutive
steps under 5 ms on one lane are one line, and the totals per lane
follow. Not traced yet: the layer's own stages (exec, fork) and binder
waits for a service, so a guest service's time before its property set
is one `(running)` step, and a wait whose other end the trace does not
hold goes on along its own lane. A warm boot (2026-11-11, guest-init
rebuilt, so its parse cache was stale) reached `sys.boot_completed` at
2.88 s: init to vold's start 0.38 s, vold until user 0's DE storage
0.58 s, the package scan 1.41 s, construction 0.13 s, app data 0.17 s,
then the app host's user storage, system ready and home 0.21 s.
The app data is traced in its parts, which match the original
`fixAppsDataOnBoot` and `onBeforeStartUser`/`onBeforeUnlockUser`, each
done on every boot: installd's `fixupAppData` (0.085-0.11 s warm) and the
deferred packages' `reconcileAppsData` (0.09 s) on the deferring
thread, which `package app data` waits for, then user 0's
`prepareUserData` (0.02 s) and DE `reconcileAppsData` (0.09 s) in
`user storage`, and the CE ones (0.12-0.13 s) after `sys.boot_completed`.
Their time is installd's syscalls in the layer (a sampled warm boot:
`newfstatat` 40% of it, mostly each component's lstat, then `getxattr`),
not the app host's. A path xattr call resolves its path once. A walk
reads a directory's fscrypt context once per inode and ctime, also where
it took no stat of it (a directory fd's path, after a symlink or `..`),
and a walk relative to a directory fd starts from the fd's path walked
once; `fixupAppData`'s fts, which stats relative to directory fds while
CE is locked, went from 0.12-0.14 s to 0.085-0.11 s (six alternating warm
boots a side, both orders, load 4-7, 2026-11-11), the reconciles and
`sys.boot_completed` unchanged within noise.

## How to reproduce

The dated shutdown measurements below include earlier behavior. See
[signal delivery and shutdown](runtime.md#signal-delivery-and-shutdown)
for the subsequent fix to service termination (#2765).

For a full boot, use the [standard commands](../boot-status.md#how-to-reproduce).
The command below reproduces the early service check with zygote,
SurfaceFlinger and bpfloader excluded.

```
cargo aim build        # <derived> is target/aim/derived/root
guest-init --image <derived> --data <data> --run \
    --exclude zygote,surfaceflinger,bpfloader --timeout 45
```

- `--exclude` keeps services (and `exec` programs) from starting. A
  `wait_for_prop` or `exec` that only an excluded service would end is
  satisfied after two seconds, as with `--only`. An `exec` whose failure
  reboots (`installkey`'s and `init_user0`'s `vdc`) left out is a failure:
  the boot ends. Full boots call vold directly over Binder. Filtering out
  vdc also excludes those equivalent operations (ADR 0016).
- SIGINT, SIGTERM or SIGHUP to `cargo aim boot` stops the guest and
  leaves no guest process. `cargo aim boot` catches those signals rather
  than blocking them (a blocked mask survives exec, so guest-init would
  never see its stop), guest-init unblocks them itself, and
  services start with no signal blocked and SIGPIPE's default action, as
  init's children do (#2704). aim-display, aim-apps and guest-init run in
  process groups of their own, so a terminal's Ctrl-C reaches only
  `cargo aim boot`, which stops the guest before the display. Three
  disposable boots stopped in 3.5 s each (2026-11-10). About 25 native
  services, mostly binder HALs, still outlast SIGTERM's 3 s and end at
  SIGKILL (#2765), and `cargo aim boot` leaves the DATA image that
  guest-init hands off attached after it exits (#2766).
- guest-init's guest processes die with it, even when it is SIGKILLed, as
  the processes of a Linux pid namespace whose init exits: a linux-run
  watcher outside the guest (`--pidns-watch ... TABLE`) SIGKILLs the
  members of its `by-pid` table, through the directory it holds, when
  guest-init exits. The next boot of the same data waits for the
  watcher's lock in that table before it sweeps the runtime (#2763).
- An `--image` reached through a symbolic link (`/tmp` on macOS) boots:
  package boot compares the app host's image inputs with the native
  package image by directory identity, not by path spelling (#2763).
- `<data>` is a case-sensitive disk image, `<data>.asif`, that guest-init
  attaches at `<data>` for the boot and detaches when it stops
  (docs/storage.md); `cargo aim storage` shows what it occupies. The
  attach starts at guest-init's first step, beside the linux-run capability
  query, whose first run of a new binary waits 120-330 ms for its code
  signature check. The POSIX lock, PTY and binder owners, the display
  wait and the native services' construction run beside it too (the POSIX
  owner at 0.15-0.20 s after `aimctl start` warm, was 0.33-0.39 s); only
  the verity store and the app host's package boot wait for it.
  The disk command runner waits for a kqueue exit notification with the
  command's deadline. It falls back to bounded polling if the watch fails.
  On an M6 with the original SystemServer and a headless 60 Hz display
  (#3009, 2026-12-12), eight interleaved pairs of repeat boots on one
  disposable data image gave these medians across the disk, file offset
  and argument copy changes. Attachment went from 277.2 to 274.6 ms,
  init's wait for it from 122.4 to 118.3 ms and the bpfloader wait from
  149.0 to 139.9 ms. The wait for `odsign.key.done` stayed at 64.2 ms.
  Boot completion went from 2.678 to 2.679 s.
  The ranges overlap. All 16 boots reported odsign verification success,
  loaded BPF programs and cold-started Settings.
  The guest argument copy now reads pointer words directly into local
  storage and copies strings in growing chunks starting at up to 128 bytes,
  stopping at each page boundary. In isolation, 1,000 `execve` calls
  with 128 short arguments and a missing executable took 8.4 ms (was
  74.4 ms). This measures argument handling and failed lookup only.
  The single-image attachment check filters by backing path before
  enumerating APFS media. Once an original file is open, a complete
  non-AArch64-ELF header rules out a translation index lookup, including
  during odrefresh. Across four fresh boots per build, median attachment
  time went from 378 to 375 ms and the wait for `odsign.key.done` from
  147 to 136 ms. This includes key creation and two odrefresh invocations
  on fresh data. Key creation varied widely. In four repeat boots per
  build, the same wait was 65 and 66 ms and boot completion took 2.685
  and 2.689 s. Neither an overall speedup nor a CPU saving is established.
- Guest-init keeps the shared inode-mode generation mapped and the
  append-only fs-attrs table open after first use for the lifetime of
  its filesystem owner. Each recording still advances the generation.
  In four interleaved pairs of repeat boots on one disposable data image
  (M6, original SystemServer, headless, 2026-12-12), the 738 init
  `mkdir`, `chmod` and `chown` commands before zygote took 51.2 ms
  in total at the median (was 63.6 ms), faster in every pair. Median
  boot completion went from 2.683 to 2.605 s and estimated guest-init
  tree CPU time to completion from 8.31 to 8.04 CPU seconds. Both
  ranges overlap and one pair regressed on both measures. All eight
  boots verified odsign, loaded BPF programs and cold-started Settings.
- The device has no boot animation (`debug.sf.nobootanimation`);
  `--exclude bootanim` still works but is no longer needed.
- The device is `aim` (`androidboot.hardware=aim`):
  `/vendor/etc/init/hw/init.aim.rc` and `/vendor/etc/fstab.aim` from
  `image/overlay.toml`. The emulator's `init.ranchu.rc` and helpers are
  removed; `android-image diff` lists them with reasons. The vendor
  `build.prop` still describes the emulator (#206).

## Debugging

The original logd runs, and every service logs to it. Read it with the
image's own logcat from another `linux-run` process:

```
tools/guest-logcat.sh [--linux-run PATH] <data>.run            # logcat -d -b all -v threadtime
tools/guest-logcat.sh <data>.run -d -s keystore2               # any logcat arguments
```

- A service's stdout and stderr (the layer's own messages: unimplemented
  syscalls, fatal signals with the faulting module) are in
  `<data>.run/logs/<service>.log`.
- Fatal signals in host code are symbolized there, for example
  `_platform_memmove+0x1bc (libsystem_platform.dylib)`.
- `tools/guest-shell.sh <data> [COMMAND]` is the guest's shell as adbd
  runs it: root, in the boot's pid namespace, with its binder and init's
  global environment (`PATH`, `BOOTCLASSPATH`, `ANDROID_*` and the rest
  of `<data>.run/environ`), so `app_process` tools (`uiautomator`,
  `monkey`, `am instrument`) start. `aimctl shell` is the same for an
  aimctl guest. `tools/guest-shell.sh <data> 'service list'` lists the
  registered binder services.
- A UI dump (the accessibility view tree with each view's text, id and
  bounds) of what the screen shows, for checks of Settings pages or of
  the page Chrome shows:

  ```
  tools/guest-shell.sh <data> 'uiautomator dump /data/local/tmp/ui.xml >/dev/null && cat /data/local/tmp/ui.xml'
  ```

  The XML is one line; `grep -o 'text="[^"]\+"'` lists the visible
  texts, in the guest's language (the Mac's).
