# Android logging during boot

[Boot timeline](timeline.md)

## Log reception

In one instrumented boot, 16,003 of the first 16,384 guest syscalls on
logd.writer were recvmsg. Socket I/O reuses the type checks made when
pinning the fd, including the checks for FUSE device and file markers.
Local datagram sends read just the effective IDs. Receives reserve the frame
and payload vectors together and check O_NONBLOCK only for receive-shut
datagram sockets. The Linux credentials record fits in a 32-byte stack
buffer and is copied directly to guest memory.

A write to an AF_UNIX datagram socket borrows the guest's descriptor, as
regular file I/O does: Darwin's send on one never waits
([#3434](https://github.com/hahnlee/aim/issues/3434)), so a close waits only
for the call. Other socket I/O pins a duplicate. A socket in the descriptor
table is known to carry no FUSE marker and is not asked. In a guest benchmark
(ABBA boots, against 64348efc6) `__android_log_write` took 1.84 vs 1.03 µs
and a `writev` to a datagram socket pair 1.36 vs 0.60 µs of thread CPU.
In restart profiles (three boots per build), log writes from the start of
SystemServer to boot completion fell from 16 to 6 ms on its main thread, and
`writev` in all guest processes from 104 to 61 ms per recorded boot. Median
boot completion over eight alternating pairs was 1,505 vs 1,488 ms on first
boot and 1,300 vs 1,288 ms on restart, with overlapping samples.

A socket pin checks its original slot before scanning for other aliases. Vectored
payloads are gathered directly into the owned buffer. Four alternating
pairs of standalone AF_UNIX datagram tests (16 batches of 5,000 verified
128-byte writev/read round trips per build and load) measured 3.77 to
3.33 µs per trip, or 4.18 to 3.36 µs with 512 additional socket fds.
Boot results varied. Six pairs without log collection measured 2.608
and 2.598 s at the median, faster in three pairs. Two four-pair runs
with log collection measured 2.623 vs 2.625 s and 2.582 vs 2.622 s.

On a guest AF_UNIX datagram socket pair with SO_PASSCRED, draining batches
of 512 queued 128-byte records took 1.52 µs of receiver CPU per record
versus 1.66 µs on 32c7cb999 (median batch average including payload and
credential checks). With a concurrent reader, both builds delivered all
360,000 records in order. Elapsed time per record fell from 6.15 to
5.95 µs. With the reader paused, both accepted 1,331 records before the
first nonblocking send failure.

In four interleaved warm boots per build, median guest-init to
sys.boot_completed was 2.712 s versus 2.764 s on 32c7cb999. Estimated
guest-init tree CPU time was 8.265 versus 8.378 seconds. The measured
logd.writer CPU time to screen enable was similar (315 versus 313 ms).
All Settings cold starts succeeded after log collection, but took longer
in all four pairs (median 198 versus 161 ms). The small sample and
overlapping boot times limit attribution.

liblog counts a record as dropped when its write fails. Two causes were not
a full queue (#3108). Darwin's `MSG_DONTWAIT` fails with EAGAIN while another
thread is inside a call on the same socket, so datagram sends omit it (they
never wait for room), and a receive that finds data queued tries again. The
key issuer answers and closes at once, after which Darwin refuses a socket
timeout with EINVAL; that no longer fails the sender.

An isolated logdw experiment uses the image's liblog and a private socket.
Run `cargo test --release -p aim-linux-abi --test ndk native_log_ingress -- --ignored --nocapture`.
For 512 queued 128-byte packets, median receiver CPU per record was 0.78 µs
with a Darwin socket read into Rust storage and 2.46 µs with guest recvmsg
and SCM_CREDENTIALS (20 batches each). A concurrent native reader received
all 180,000 sequenced writes in six bursts and retained the latest 512
records. This measures ingress only. The test trusts its isolated sender,
and the frame alone cannot authenticate a writer. Full boots authenticate writers as described below.

### Socket retirement and SystemServer

Before socket I/O, the syscall layer checks whether the Binder daemon
can release a backing whose last carrier closed. In a diagnostic boot,
82 of 85 samples taken every 1,000 Mach checks found an empty registry.
The daemon now shares a read-only Mach memory entry. It marks the registry
active before publishing a carrier and clears that bit only after dropping
the last backing. A reactor failure permanently disables the shortcut.
Clients also check that the service port still has a send right. Otherwise
they use the bounded Mach request with its private reply port and the
authenticated Unix fallback on contention.

In 20 alternating pairs against abb5dc650, the in-process
`socket_retirement_barrier` test ran 20,000 checks per build after
2,000 warm-ups. With an empty registry, median time per check fell from
2.675 to 0.103 µs and caller CPU from 1.566 to 0.103 µs, lower in all pairs.

Across eight alternating pairs of serial boots after a warm-up per build,
median Binder control thread CPU through estimated boot completion fell
from 46.3 to 11.4 ms. In the first 3.45 s including post-boot work,
control CPU fell from 128.3 to 27.3 ms while Binder worker CPU rose from
454.7 to 474.1 ms. Total guest-init CPU fell from 1,556 to 1,493 ms,
lower in all eight pairs. The median paired boot saving was 65 ms.

In one diagnostic boot per build, between system_run and enable_screen,
the SystemServer main thread issued 3,168 `writev` calls on its log socket.
Cumulative thread CPU fell from 42.3 to 32.5 ms and elapsed time inside
those calls from 83.5 to 67.4 ms. Both runs had phase timers and the
second also traced Binder commands and futex wakes.

In that second boot 582 main-thread Binder reads starting with
`BC_TRANSACTION` took 81.0 ms elapsed and 3.7 ms of CPU. Write-only
requests now omit the placeholder fd list. A private futex wake of one thread
unlinks the first matching waiter directly, retaining the thread before
publishing the wake. Across 12 alternating pairs of 5,000 two-thread
round trips, the median of guest p50s was 4.79 vs 4.86 µs. Six pairs
were faster, so the latency effect is uncertain.

On 2026-12-13, four pairs of serial boots alternated order against
c63680a30 on clones of one stopped guest after a warm-up per binary.
Median boot took 2.378 vs 2.399 s. Two pairs gained 42–60 ms, one
differed by 1 µs and one lost 21 ms. From PM ready to AMS ready the
median was 310.5 vs 317.5 ms, faster in all four pairs. This measures
the combined changes including [smaps](files.md#referenced-pages). All eight
verified BPF, odsign and native SystemServer fork, with zero logd
rejections or spawn fallbacks. One control logged a
[GMS SIGSEGV](https://github.com/hahnlee/aim/issues/659).

### Standalone native log daemon

Run `cargo test --release -p aim-linux-abi --test ndk native_log_daemon_round_trip -- --nocapture`
with the extracted image. The harness starts `aim-logd` with a new private
socket directory, publishes `logd.ready` after all three sockets bind and checks
the image's log and logcat binaries. Closing the launcher's stdin pipe
stops the daemon and removes the sockets.

The daemon stores 256 KiB of logger entries per buffer (main through stats).
It serves dumpAndClose and stream requests with buffer, PID, time and tail filters.
In three isolated runs, live logcat read two messages, then a separate
liblog producer sent 30,000 numbered messages. Each PID-filtered dump
returned the last 1,807 in order (28,193 through 29,999). Older entries
were evicted as the buffer filled.

### Native logging

Full AIM boots through aimctl and cargo aim boot use aim-logd by default.
Use `aimctl start --android-logd` or `cargo aim boot -- --android-logd`
for Android logd. Compare on the same disposable data directory, stopping
the guest between runs. Images without the vendor selection retain Android
logd unless explicitly started with `aimctl start --private-logd`.

For native logging, init excludes only logd. It passes the logdw, logdr
and logd sockets from logd.rc to aim-logd and publishes logd.ready after
the daemon acknowledges startup. Normal shutdown records accepted,
rejected and evicted counts in the resident log.

On exit, init clears logd.ready and the debug PID and marks init.svc.logd
as restarting. The restart period in logd.rc defaults to five seconds
between starts. Init keeps all three sockets bound. The 2 MiB datagram
queue can hold writes during the delay, but it can overflow. Stored history
is lost on exit and active readers must reconnect. A failed start or
readiness handshake still ends the test guest.

In a headless boot, two consecutive SIGTERMs to aim-logd left the same
guest-init running. The second restart waited for the remaining period.
After startup activity settled, logcat returned all three messages sent
during the wait in order. In a busier run one marker was missing when the
main buffer had filled and evictions had begun. The check cannot distinguish
a dropped write from an evicted entry ([#3108](https://github.com/hahnlee/aim/issues/3108)).
Both runs recovered buffer queries and cold-started Settings.

At startup and on reinit, aim-logd reads Android's property areas.
Following Android's LogSize.cpp, this production image uses 256 KiB
per buffer despite ro.logd.size=1M. Low-RAM production builds use 64 KiB.
Only debuggable desktop and automotive builds use size overrides.
The native daemon counts uncompressed bytes, so equal limits retain
different amounts of history.

The original logd-reinit service exited 0 during a private boot. Verified
guest root or the logd service UID can request a reload. After logcat -G
raised main to 512 KiB, /system/bin/logd --reinit restored 256 KiB and
a recent marker remained readable. Settings then cold-started.

The control socket serves logcat -g (size, used and readable bytes), -G
(resize) and -c (clear). Only a guest root peer verified through the process
table may resize or clear buffers. Standalone tests lack that table and
deny mutations. Resizing discards the oldest entries first and lasts until
reinit or daemon exit.

In a separate boot check, the image's logcat -t returned only messages
strictly after the requested timestamp, matching Android logd at the
nanosecond boundary. A live -T reader received messages before and after
a clear and resize from 256 to 512 KiB. A new dump returned only the later
message. Settings then cold-started successfully.

Init verifies the Darwin peer PID against the boot's live process table
and derives a writer key from the PID and effective UID/GID. The syscall
layer authenticates a copy of each payload with HMAC-SHA256. Init passes
the boot key to aim-logd by pipe and retains it across daemon restarts.
The daemon reuses the keyed HMAC state of the last verified PID and
effective UID/GID. Each packet still requires a valid tag. A failed
check leaves the previous sender intact.

In eight alternating pairs of 100,000 checks against 6deaf3f49, identical
128-byte payload workloads switching sender every eight messages took
507 vs 1,044 ns per check at the median. In six alternating boot pairs,
aim-logd CPU sampled near boot completion fell in all six. Packet counts
through shutdown differed (23–31 thousand, no authentication rejections),
so the boot runs alone cannot establish per-packet cost.

Standalone benchmarks still trust their sender. Authenticated packets can
be replayed within the same boot.

In a private boot, aim-logd rejected an unsigned packet and an invalid
tag. UIDs 12001 and 12002 each read only their own records and neither
could clear main. Only verified guest root could read across UIDs.
Mixed requests including logcat -b all return supported buffers only. The
native daemon lacks full Android access policy, audit and kernel inputs,
statistics, prune policy and debug event-tag reload
([#3110](https://github.com/hahnlee/aim/issues/3110)).

With buffer reload enabled, four repeat-boot pairs on 2026-12-12
alternated which daemon ran first in two pairs each. Median daemon CPU
in the first five seconds fell from 494 to 122 ms. Estimated tree CPU to
boot completion fell from 8.182 to 7.782 s in the medians and was lower
in all four pairs. Wall time from aimctl start was 2.689 versus 2.666 s.
Tree CPU at five seconds rose from 29.405 to 29.923 s in the medians,
with two pairs favoring each daemon. This supports a daemon CPU saving.
The effect on total CPU after boot remains uncertain.

Before buffer reload, eight pairs of repeat boots with writer authentication
enabled for aim-logd reused one disposable data image at 60 Hz. Each
daemon ran first in four pairs. All 16 boots completed and launched
Settings. Medians exclude the initial Android logd setup boot.

| Measurement | Android logd | aim-logd |
| --- | ---: | ---: |
| aimctl start to sys.boot_completed | 2.724 s | 2.678 s |
| guest-init start to sys.boot_completed | 2.707 s | 2.660 s |
| Estimated guest-init tree CPU to completion | 8.279 s | 7.944 s |
| Estimated tree CPU at five seconds | 30.183 s | 29.645 s |
| Daemon CPU at five seconds | 533 ms | 130 ms |

The host sampled process CPU with proc_pid_rusage roughly every 18 ms
from guest-init start. Tree CPU to completion was lower with aim-logd in
all eight pairs. Elapsed time was lower in five, with overlapping ranges
(2.638–2.798 s and 2.629–2.821 s). Settings launched cold eight times
with Android logd and once with aim-logd, so launch times are not comparable.

The logcat dump contained the test message in seven Android logd runs
and all eight aim-logd runs. The missing marker alone cannot establish
a dropped write ([#3108](https://github.com/hahnlee/aim/issues/3108)).
The native daemon reported zero rejections and 4,468–6,891 evictions per run.
