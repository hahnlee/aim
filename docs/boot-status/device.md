# Network, memory pressure, Mac settings and storage

[Boot status](../boot-status.md)

## Network (2026-09-28)

Details in [network.md](../network.md). The original EthernetService,
NetworkStack and DnsResolver bring up `eth0`, which stands for the Mac's
network: the layer's netlink and ioctls carry the configuration, and
`eth0`'s virtual router leases the Mac's address, gateway and DNS servers
by DHCP. Its default DHCP lease is 60 seconds, giving DNS-only changes a
normal 30-second renewal interval without a carrier change (#307).
First boot, `cargo aim boot`, on a Mac on Wi-Fi:

- `dumpsys connectivity`: `Active default network: 100`, Ethernet,
  `IS_VALIDATED`, LinkProperties 172.30.1.46/24 with the Mac's gateway and
  DNS servers. NetworkMonitor's HTTP and HTTPS `generate_204` probes
  answer 204. The DHCP exchange takes 72 ms; the network is validated
  1.7 s after the lease, 9.4 s after EthernetService starts and 6 s
  before `sys.boot_completed`.
- Shell: `ping -c 3 www.google.com` answers; an NDK program resolves
  `example.com` through DnsResolver and reads `HTTP/1.1 200 OK`.
- Chrome loads and draws `https://example.com` (#260 fixed the renderer).
  Its "No such process (3)" warnings (#257), DnsResolver's ESRCH for a
  network with no nameservers, are gone.

User netlink unicast waits on a full peer queue until there is space, a
signal is pending or SO_SNDTIMEO expires.

### Fixed on the way

- #268's syscall surfaces are implemented: the three interval timers,
  TTL/TOS and timestamp receive control messages, TCP_MAXSEG before
  connect, and `/proc/net/dev` in Linux's format. The latter reads the
  backing host interfaces' 64-bit counters, including host traffic;
  unavailable fields are zero (guest-only interface accounting is #1720);
  the original toybox `ifconfig -a` lists `lo` and `eth0` (2026-10-28).
- Java's `bind`/`connect` of AF_INET sockets failed with EINVAL: libcore
  tries a v4-mapped IPv6 address first and falls back on EAFNOSUPPORT,
  which Darwin does not return.
- UDP `connect` to port 0 (the "have IPv4/IPv6" probes of bionic and
  DnsResolver) failed, so every AI_ADDRCONFIG lookup found nothing.
- `SO_PROTOCOL` read 0, so libcore did not exempt UDP `connect` from
  StrictMode, and NetworkStack died of NetworkOnMainThreadException in
  DnsResolver's address sorting.
- `SO_MARK` failed, and with it every DnsResolver query; `SO_RCVBUF` 0
  failed (DhcpClient).
- The emulator's vendor overlay made `eth0` a restricted network; it goes
  from the derived image.
- UDP port 68 binds on `eth0` stay separate from the Mac's port, enforce guest namespace address/reuse conflicts and receive virtual router replies alongside packet sockets.

## Memory pressure (2026-09-29, #277)

lmkd (`daemons/lmkd`) keeps the original's protocol and kill order and
kills on the Mac's memory pressure, which the host-call module `memory`
reports (ADR 0012's lmkd row, [host-call.md](../host-call.md)). A thread's
Linux scheduling sets its host QoS: a nice value of 10 or more or
SCHED_BATCH runs at utility, 19 or SCHED_IDLE at background.
QoS application compares the pthread's live requested class and relative
priority before entering Darwin's setter (#2391); Linux nice values and
permission checks remain synchronous. Host scheduling regressions pass;
the original-bionic remote-nice/cgroup check passes 50/50 runs with 12 CPU
workers. The original gate failure did not recur in the 50-run baseline.
Its host-priority observation now uses an atomic guest-code rendezvous:
stdout can become readable before syscall cleanup finishes, and native-lock
priority inheritance can temporarily raise a background thread from 4 to 20
without changing its requested policy (a bounded native probe, #2495).
Expected priorities and Linux readback assertions are unchanged. No guest
boot was run (2026-10-31).
Cross-process `setpriority` and `sched_setparam`/`sched_setscheduler` record
each thread's state through its agent (opcodes 22 and 24), with caller
credentials checked at the owner; getters read that state back. The target
applies its Darwin scheduling, including cgroup CPU and disk bounds, at its
next syscall. Original-bionic leader/worker tests check actual Darwin thread
priorities, remote readback, foreign-UID rejection and exited TIDs (#1616;
host tests only, no guest boot rerun, 2026-10-28).

Cgroup scheduling setup retries interrupted policy locks and host
metadata, CPU and I/O policy calls at their owners (#2363). Agent channels keep
partial read/write progress and connection retries retain the original deadline.
A boot-free signal-storm regression forces EINTR on a contended policy lock,
then covers startup refresh, controller writes and cross-process scheduler/nice/
cgroup requests with signals on both peers: 20/20 runs with eight CPU workers.
The original-bionic cgroup and two remote-priority tests also pass.
Non-interruption errors still fail; no guest boot was run (2026-10-29).

Measured on a loaded host (load average 90, other agents' boots running),
`cargo aim boot` with a reused data directory, seven apps opened with
`am start -W` and then HOME:

- the Mac's level went to warn (`memory_pressure -l warn`) for 30 s; lmkd
  logged one kill a second, 48 in all, every one at oom_score_adj 900 to
  999, none below. `dumpsys activity lmk` counted the same 48, and
  `dumpsys activity exit-info` gave the killed deskclock `reason=3
  (LOW_MEMORY)`. When the level fell back, lmkd logged `memory pressure
  Warn -> Normal` and stopped.
- A dispatch memory-pressure source is not used: the kernel notifies only
  a few, large processes, and neither lmkd nor a plain host process got
  an event while the level read warn for a minute. The module polls the
  level every 250 ms instead.

ActivityManager's process groups constrain Darwin CPU/QoS and disk policy
through the cgroup controllers, with freezer explicitly unavailable. A new
thread copies its creator's record in the shared table without a file lock
([membership](../cgroups.md)). In a guest benchmark (ABBA boots, against
045ed14e6) creating and joining a thread took 59 vs 34 µs of the creator's
CPU when it was in a group of its own and 39 vs 33 µs otherwise. A restart
creates about 1,700 threads, 44% of them the first kind: in profiles of three
restarts per build, `clone` took 104 vs 53 ms in all guest processes and all
cgroup work 202 vs 137 ms. Median boot completion over eight alternating
pairs was 1,290 vs 1,279 ms on restart and 1,518 vs 1,521 ms on first boot,
with overlapping samples. Host checks cover concurrent
births, reads, migrations, independent descendant membership and TID reuse.
Dead-task pruning reads each process incarnation's thread record once within
the exclusive transaction, instead of rereading it for every tid (#2485).
Twelve focused host checks and three original-bionic cgroup/priority checks
pass, including live siblings, exits between transactions and stale process
incarnations. Three disposable warm app-host boots reduce Settings'
spawn-return-to-attach median from 1460.5 to 167.5 ms against rebuilt unmodified
source controls. First HWUI timestamps are 2692.9 to 1214.7 ms (the latter has
two presentation values and one render-completion fallback); process-cold
reopen is 1116.8 to 542.0 ms, all presentation values. This does not establish
a presentation-speed ratio or reproduce the earlier 5175.5 ms cohort's entire
gap. Boot-completion medians are 6.55/6.60 s in the source controls/patched
cohorts (2026-10-31). Cpuset
masks and uclamp maxima preserve Linux scheduling class: reduced placement
or frequency hints cannot background foreground/system audio or throttle its
I/O (#297). The audio profiles' neutral controller defaults and reduced-mask/
uclamp cases have mapping unit coverage. Non-default disk policy now leaves
Darwin QoS before application: applying it first removed QoS, then re-entering
QoS failed with EPERM on guest syscall returns. This broke logd's background
profile during startup, leaving the audio integration check without logs.
Cgroup host checks cover I/O utility/idle/important transitions and restoration,
normal/negative nice and FIFO priorities, process/thread moves and inheritance,
and concurrent remote renicing under background, utility and boosted CPU
policies. The remote-nice tests now use distinct fixture directories, avoiding
one test removing another's live fork/exec path map (2026-10-28).
The CoreAudio integration rerun could not reach service launch: the sandbox
denied the original image's `.use.lock`; no guest boot was run.
Kills name their process: another process's
`/proc/<pid>/cmdline` and `comm` come from its record (#238).

**Morning check** (one boot slot, after the throttle is lifted):

1. `cargo aim boot`, wait for `sys.boot_completed`, open several apps with
   `am start -W`, then `am start -a android.intent.action.MAIN -c
   android.intent.category.HOME`.
2. `dumpsys activity oom`: several `cch` processes (oom_score_adj >= 900).
3. `memory_pressure -l warn -s 5` on the Mac (real pressure; `-S` needs
   root).
4. `logcat -d -s lowmemorykiller`: `Kill ... oom_score_adj` lines only at
   900 and above (the highest registered first), one a second, then `memory pressure Warn
   -> Normal`; `dumpsys activity lmk` counts them.

## The Mac's settings (2026-09-29, #283, #282, #281)

Details in [mac-settings.md](../mac-settings.md). The device takes the Mac's
time zone, languages with their region, and light/dark appearance:
aim-guest-init sets `vendor.aim.mac.*` before init's first action and
when the Mac changes them, and `init.aim.rc` applies them with
`persist.sys.timezone` and `persist.sys.locale` (the first language) in
`post-fs-data` and `cmd alarm set-timezone`; the native uimode service
follows the appearance itself (#655). The service host applies the
whole language list through the system_server bridge at boot and when
the Mac's list changes (#344). A first boot on a Mac on Asia/Seoul,
`ko-KR` and Light shows KST (the Mac's clock), `ko-rKR` and `notnight`,
and `system_locales` `ko-KR`; Settings draws in Korean.

## Storage images (2026-09-29)

Fresh blank-image formatting now retries the raw-device EPERM/EBUSY diagnostic
within one 20-second deadline, preserving persistent permission errors and eject
failures (#2278; retry/deadline unit checks, 2026-10-28). The new stress test
creates 64 small images with eight concurrent workers and checks case-sensitive
mounts and cleanup. Live reproduction and repeated stress validation remain
unverified: this session's sandbox blocks diskutil's DiskManagement framework
before image creation. The process or claim responsible for the original race
has not been identified; no guest boot was run.

On a host with no attached images, IOKit can return success with a null
matching iterator. The storage reader now treats that as an empty collection
rather than resetting the invalid handle forever (#809). A real no-match IOKit
regression test passes; the original read-only image attaches in 1.1s after a
host restart, and the derived image rebuild completes (45.5s, 2026-10-03).

The boot on the case-sensitive images of [storage.md](../storage.md): the
system image (compressed, with its translation cache), the derived image
as its shadow, and the data directory as a data image. No boot
animation (`debug.sf.nobootanimation`), no `--exclude`. M2 Pro, with other
agents' builds and boots loading the host (load average 65–150), so the
times are not comparable with the sections above.

| Check | Result |
| --- | --- |
| First boot (empty data image) | `sys.boot_completed` after 48.8 s |
| Names that differ only in case in `/data` | `Foo` and `foo` coexist |
| `pm install -r -g` Chrome | Success; `/data/data/org.chromium.chrome` is 10212:10212 0700 |
| `am start -W -S` Settings (`.homepage.SettingsHomepageActivity`) | `Status: ok`, COLD, 2232 ms |
| `am start -W -S` Chrome | `Status: ok`, COLD, 2688 ms (first-run activity) |
| 1 GiB written to `/data/local/tmp`, deleted, stop | the image file went from 2.86 GB to 1.63 GB (1.44 GB used in its volume) |
| Second boot of the same data image | `sys.boot_completed` after 33–42 s; Chrome's data directory still 10212:10212 0700; Settings (6.7 s) and Chrome (5.5 s) start; no "Failed to prepare", `CANTOPEN` or "Ignoring missing CE app data dir" (#261) |

One second-boot run's Settings launch 1 s after `sys.boot_completed`
timed out (`am start -W`, 14 s); 20 s later it started, as did every
launch of the other runs.

### How to check it

```
cargo aim build                       # attaches _build/android16-image and target/aim/derived
cargo aim boot --data target/aim/boot/data
# in another shell, with the boot's binder (guest-init's pid):
linux-run --root target/aim/derived/root --path-map target/aim/boot/data.run/path-map \
    --binder dev.aim.guest-init.<pid>.binder /system/bin/sh -c \
    'echo a > /data/local/tmp/Foo; echo b > /data/local/tmp/foo; ls /data/local/tmp'
# a shell that should see and signal the boot's processes (ps, kill) joins
# its pid namespace; without --by-pid it is alone in a private one:
linux-run --root target/aim/derived/root --path-map target/aim/boot/data.run/path-map \
    --binder dev.aim.guest-init.<pid>.binder \
    --by-pid target/aim/boot/data.run/identity/by-pid /system/bin/ps -A
cargo aim storage                     # the images and what they occupy
```

`aimctl` ([aimctl.md](../aimctl.md)) runs the same boot in the background
(`aimctl --data DIR start`), with `aimctl shell` in place of the linux-run
lines above.

After a stop, `target/aim/boot/data` is empty (detached); a second
`cargo aim boot` attaches the same image, and installed apps start with
their data. Look for a data image left attached by a crash with
`hdiutil info`; guest-init detaches it at the next start.
