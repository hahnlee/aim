# Guest fork

A guest process is a Darwin process running `linux-run`. Linux programs
fork without exec all the time; zygote does it for every app. This page
describes how the syscall layer (`crates/aim-linux-abi/src/sys/fork/`)
makes such a fork on Darwin.

## Why direct Metal needs spawn

A child of Darwin `fork()` that does not exec cannot reach XPC services:
launchd refuses its lookups ("Connection init failed at lookup with error 3
- No such process"). Metal compiles shaders in `MTLCompilerService`, an XPC
service, so an app forked from zygote could not link a GL program ("MSL
compilation error: Unable to reach MTLCompilerService"). A shader Metal had
cached from an earlier run hid this in testing. A shader unique to the run
fails in every forked child, even when the parent never used Metal. A
`posix_spawn`ed process compiles it. launchd answers the child's lookup
with ESRCH, apparently because it has no XPC domain for a process that did
not exec. libSystem's `atfork` child handler already runs libxpc's fork
hooks, and calling `_vproc_post_fork_ping` again in the child does not
help. On macOS 27 launchd does create the domain, but leaves it closed:
libxpc marks the requests of a fork child. `xpc_add_bundle` and
`xpc_init_services` do not open it. We found no public or private API that
attaches a fork child to such a domain.

So the image starts apps as fresh processes: `ro.vendor.aim.fork.zygote=spawn`
makes guest-init run zygote with `--spawn-forks`, and its forks, SystemServer
included, are spawned. What they fork themselves is native again, as are other
services' forks. A cold start of Settings takes about 11 ms more for it
(TotalTime, medians of 16 starts in three alternating boots each: 104, 102
and 100 ms with native fork, 113, 113 and 120 ms with spawn), and a boot
0.1 s (`boot_progress_enable_screen` after `aimctl start`, medians of five
alternating boots: 1.40 and 1.50 s).

A relay would keep native fork ([#3404](https://github.com/hahnlee/aim/issues/3404)).
In a test program, a fork child of a parent with several threads compiled a
shader and made a pipeline when its `xpc_connection_create` for
`com.apple.MTLCompilerService` was interposed with a connection to an exec'd
helper that forwards the messages and libobjc's abort was disabled (a
`__DATA,__objc_fork_ok` section in an executable with Objective-C code does
that as well as the environment variable). It is not used:
it intercepts a name in the runtime (AGENTS.md), and only simulator-only
private functions (`xpc_endpoint_create_mach_port_4sim`) hand the child an
endpoint.

Earlier Darwin fork builds also held the layer's locks across fork,
used `__objc_fork_ok`, re-aliased the stub islands and waited for exiting
threads. The spawn path starts with fresh host runtime state.

### Moving Metal out of the child

The [GPU study](../tools/gpu-study/README.md#independent-sessions-after-native-fork)
moves GLES compilation and EGL autorelease pools to a separate process.
In a disposable Settings boot with the proxy, `vmmap` showed no
`Metal.framework` in zygote64, system_server, SurfaceFlinger or Settings.
The latter three mapped the proxy. That early run used spawned children.
Vulkan forwards guest pointers to MoltenVK in process, so a Darwin fork
child has none: its driver fails to open with `ENODEV`. Loading MoltenVK there
ended Messages and GMS UI processes: libobjc aborts a child that
initializes a class first when the parent had several threads.

A separate single-threaded diagnostic forked without exec against the live
boot. The child's `bootstrap_look_up` succeeded for the Binder, POSIX lock
and PTY endpoints, and `notify_register_file_descriptor` succeeded for
clock changes (three trials each). This only tests lookup or registration.
It does not exercise authenticated attach, notification delivery or
multithreaded child safety. The [host-call registry](../crates/aim-linux-abi/src/hostcall.rs)
also serves separate HAL processes for audio, Bluetooth, camera, sensors,
health and location. Their framework use alone says nothing about zygote.

Native fork leaves the guest runtime with copied locks and just the
calling thread. The spawned path rebuilds process-local clients, workers,
kqueues and translation aliases before resuming the guest. A successful
GPU connection covers none of those invariants.

### Standalone native fork

Runners without GPU or Vulkan libraries use Darwin fork when eligible.
The [process tests](../crates/aim-linux-abi/tests/process.rs) use disposable
standalone roots and the regular runner arguments. They cover ordinary
SIGCHLD forks and vfork without active host modules.
The timer worker pauses between batches. The parent keeps its kqueue,
including expirations that arrive during fork. The child discards POSIX
timer IDs and pending signals, rebuilds shared timerfd watches and starts
a new worker on demand. [Interval timer and input workers](https://github.com/hahnlee/aim/issues/3162)
publish their idle count outside runtime locks. Fork freezes that count
until the parent resumes. The child clears its interval timers and CPU
clock samples and resumes input monitoring at the boot-shared cursor.
The thread that follows the Mac's network parks between refreshes; fork waits
up to 100 ms for one that starts or refreshes (#3547).
After joining the external
signal router, the runner allows 5 ms for exiting host threads to retire.
A host thread count mismatch at this stage causes EAGAIN.

The parent publishes the child's mount and identity records and waits for
acknowledgement. The child [registers inherited memfd views](https://github.com/hahnlee/aim/issues/3160)
before the parent can release its mappings. After the last descriptor closes,
[backing file cleanup](https://github.com/hahnlee/aim/issues/3198) can
remove the name. Those mappings still survive fork and conversion to
executable memory. A missing name with an open descriptor remains an error.
The child inherits the [calling thread's
nice value](https://github.com/hahnlee/aim/issues/3161) and uses an explicit
pthread policy if Darwin refuses QoS changes. The child re-establishes executable aliases, its own
process record, main thread and signal state, rebuilds the guest kqueues
and attaches to the POSIX lock owner. Both processes restart their signal
routers. The integration test checks the native acknowledgements as well
as the guest results. `fork_posix_timer` checks the parent's blocked
periodic signal and overrun count across four forks. Each child verifies
that the old ID is invalid and receives a signal from its own timer.

Darwin copies all of the memory, so before the guest runs in the child, of
either way to fork, it unmaps what `MADV_DONTFORK` names and gives
`MADV_WIPEONFORK` ranges fresh zeros (`mem::at_fork`). BoringSSL knows a fork
by such a page: `RAND_bytes` of 16 bytes takes 0.07 µs with it, and 0.8 µs
where it has to ask the kernel for randomness on each call. A `CLONE_VM`
child keeps both kinds of range, as the memory is its parent's on Linux.

```sh
cargo test --release --locked -p aim-linux-abi \
  --test process -- native_fork --test-threads=1 --nocapture
```

With the same release runner and NDK guest, 4,000 mappings and 300 MiB
touched, median parent return time was 5.47 ms with spawn and 1.48 ms
with native fork. Through exit and wait the corresponding times were
6.67 ms and 2.31 ms. Each number is the median of four run medians, ten
samples per run, alternating the order of each pair. All 80 native
launches acknowledged readiness. This measures neither ART nor app launch.

### Android zygote study

Standard boots (`cargo aim boot`, `aimctl start`) use native fork when
eligible, except for zygote's own forks since #3404; this section measured
native ones. Guest-init starts one GPU daemon, waits for readiness and passes
a private client directory to services. The runner requires a path map,
Binder, a Unix socket and the proxy library layout. The daemon owns Metal
and exits when guest-init closes its control pipe after service teardown.

Direct ANGLE still requires snapshot spawn for XPC. Guest-init selects
it with `--gpu DIR` instead of `--gpu-daemon DIR`. Both template builders use the
GPU daemon. All builds include native fork.

Five repeat boots from a stopped, updated data clone took 2.641, 2.890,
2.822, 2.804 and 2.720 s to `sys.boot_completed`. Three interleaved boots
from the older clone took 3.746, 3.659 and 3.645 s. The same binary
launched 455 and 284 native children respectively with no fallback.
The [older seed](https://github.com/hahnlee/aim/issues/3158) triggered
permission regrant, code cache clearing and `boot-after-ota` dexopt.
One matched log pair measured 658 vs 226 ms from PMS start to ready
and 758 vs 362 ms from PMS ready to AMS ready. Earlier 3.6–4.3 s
measurements from this seed included update work.

Before the texture transport change, five additional boots sent SIGABRT
to GMS during startup. Each dump identified the original PID and TID,
with five native descendants per target and 503 native children overall.

Separate probes sent SIGABRT five seconds after startup without launching
apps. Two of ten probes switched to spawn. The pending peers were in
`writev` buffer preparation, descriptor cleanup and guest code. With
[range filtering and QoS donation](https://github.com/hahnlee/aim/issues/3157)
ten more probes recorded 916 native children, no fallback and ten matching
dumps. The samples do not isolate either change or rule out contention.
An earlier Darwin `poll` timeout lacked a caller stack, so its descriptor
type remains unknown.

BPF loading and odsign verification succeeded. Settings, Clock, Contacts
and Calendar shared system_server's zygote and presented frames on all
32 launches. Contacts triggered 16 instances of the
[Dialer crash](https://github.com/hahnlee/aim/issues/1919).
No [shutdown fault](https://github.com/hahnlee/aim/issues/3125) or
interrupted guest fault was logged.

A GMS UI texture upload (op 76) previously ended early after 223 frames,
without confirmed SIGKILL. The [renderer](../tools/gpu-study/README.md)
now stages 8 KiB through 64 MiB client textures before publication.
GMS UI presented 100–115 frames per boot in all eight runs without a
failed or cancelled worker. The original log lacks the upload length.
The [worker test](../crates/aim-host-gpu/tests/worker.rs) interrupts an
unpublished texture and a [streamed buffer](https://github.com/hahnlee/aim/issues/3133)
and still requires a live client's truncated message to fail.

An earlier [GMS abort](https://github.com/hahnlee/aim/issues/3139)
traced to the [GPU client](https://github.com/hahnlee/aim/issues/3151).
Both ends of a new worker stream saw EOF on its first `eglGetError`.
The proxy now reads initial error state locally, and keeps the transferred
socket until the daemon confirms receipt. Sending SIGABRT tests crash
handling independently of that transport failure.
Earlier runs collected complete `debuggerd -b` backtraces from Settings,
Contacts, system_server, Play Store and GMS. Each used five native
descendants. The crash helper also reported a [GMS unstable fault](https://github.com/hahnlee/aim/issues/659)
with the original PID and TID after the [inotify wait fix](https://github.com/hahnlee/aim/issues/3144).

The [Play Store abort](https://github.com/hahnlee/aim/issues/3149) preceded
the crash helper clone. The original PID exited 5 ms before crash_dump64
reported its missing proc entry. Three boots without the CPU sampler saw
no abort. A fourth boot produced complete sequential backtraces for
system_server, Play Store and GMS with five native descendants each.
The initial Play Store signal remains unexplained.

Other observed failures include
[a Clock abort](https://github.com/hahnlee/aim/issues/3140),
a [boot.oat null fault](https://github.com/hahnlee/aim/issues/3135),
a [SurfaceFlinger restart](https://github.com/hahnlee/aim/issues/3134)
and [MediaProvider faults](https://github.com/hahnlee/aim/issues/3128).
None of them came back in 12 restart boots with four cold launches each on
2026-12-24.

The first fatal signal or exit_group owns the process status. Peers stop
at guest boundaries. Host _exit ends blocked calls and pure guest loops.
If a synchronous fault with an installed, unblocked handler reaches a
guest peer during teardown, the runner logs the fault and parks the peer
without building a signal frame. Blocked and unhandled faults still take the
fatal path. Fork children clear inherited exit and pending fatal state.
`fork_group_exit` checks both normal and signal status with a live peer.

For a process clone, the parent installs the pidfd and writes the parent
TID. The child sets its own TID and thread pointer before resuming.
`clone_process_options` checks these outputs together with `clone3` and
waits through the pidfd. With CLONE_NEWNS the parent publishes the cloned
namespace before the child attaches to the POSIX lock owner.
`clone_new_mount_namespace` checks that a bind mount stays in the child.

A private-files clone restores the caller's thread group after creating
its own process record. Its next fork starts a new group. A traced clone
can use Darwin fork when only the caller is traced, its options still
match the event and no stops or exits are pending. The child drops copied
tracer connections and enters the initial ptrace stop under its new TID.
`native_fork_debugger` checks the private file table, /proc membership,
parent PID, clear-TID wake and repeated PTRACE_EVENT_CLONE delivery.
For debuggerd's snapshot clones, see [shared file tables](#shared-file-tables).

Inherited EGL display recipes survive nested forks and require a fresh
host on exec. If the only active module is the daemon GPU client, both
library names resolve to the same proxy and it exports `aim_gpu_child_v1`,
the child discards all copied worker channels, queued commands, readback
mappings, contexts and the session socket. It recreates displays on demand.
[Memory counter reads](https://github.com/hahnlee/aim/issues/3163) leave no host
objects. Starting a pressure watch creates a worker and pipes and still requires
spawn, as do direct Metal calls and other stateful host modules.
The [GPU test](../crates/aim-host-gpu/tests/fork.rs) checks a pixel before
fork, in the child and again in the parent.

Native fork copies the classified descriptor table. The child opens a
fresh Binder transport while waiting for POSIX lock admission. After
authenticating the broker reply, it recovers each Binder file port by
presenting its inherited readiness socket to the daemon. The daemon
checks both kernel socket identities against the live open file.
The PTY client reconnects to the namespace owner and imports each
inherited description through its carrier. Standalone holders publish the same locator before returning to
the guest. Duplicates share the restored description. The process test
`native_fork_binder_pty` exercises both devices across repeated forks,
including a worker forking while the leader waits for Binder work.
It also checks that two children read the same inherited file at successive
offsets and that the parent observes both advances.

The PTY owner counts a pair's endpoints in its own memory. A lock on a file
would not do: a process the owner is starting holds copies of its
descriptors until its exec, and Darwin releases an exec'd process's locks
late (up to 58 ms after the process was reaped, in 0.7 % of 5,800 rounds of
a C probe under load). The last close of a slave could then be taken for a
live one, and its hangup lost.

The caller asks [guest peers](https://github.com/hahnlee/aim/issues/3131)
to pause at supported waits or on syscall return. The Rust trampoline
also checks before dispatch so a peer can pause before [contending for
VM locks](https://github.com/hahnlee/aim/issues/3152). `fork_during_mapping`
exercises both a private-table clone and a fork with four background
threads changing anonymous mappings and mapping a file across close.
The child repeats both operations.
Samples during a GMS pause showed mapping changes rebuilding the full
verity identity set while other threads waited for the VM epoch and
descriptor registration. Publication now checks the relevant identity.
Reconciliation scans the set after a retirement or identity replacement.
Concurrent retirements and failed coordinator requests leave a scan pending.
The fork lease still takes the full snapshot. User copies skip unrelated
verity ranges before incrementing reader counts and recheck the range
after pinning a possible match.

After 250 µs the caller requests a temporary Darwin QoS override at its
own priority for outstanding peers. Each override ends before a retry
or fork. The caller samples remaining threads with Mach thread_get_state. A PC in the guest range
prompts a host signal so a tight loop can pause without making a syscall.
The handler checks the interrupted PC, trampoline region and host state
again. Only an explicit acknowledgement counts. The caller rechecks
membership after the pause because a peer could have started another
thread. All attempts share a 50 ms limit. If Mach reports every
outstanding peer as runnable after 5 ms, the caller sleeps between
checks and resamples every 5 ms. A single runnable sample previously
allowed a full 50 ms wait. One GMS test timed out with a single pending
peer and recorded a fallback decision without a completed spawn or dump.
A blocked host call may need a paused peer. In that case the caller
drops all partial claims and lets peers run for 1 ms,
doubling that interval on each retry. A changed wait or thread table
also requires a fresh snapshot. No acknowledgement survives a retry.
On a final timeout, diagnostics sample the PC and up to six host return
addresses per pending peer. Symbol lookup waits until peers resume.
`partial_claims_release_peers_needed_by_a_host_call` requires two releases
before the blocked worker can acknowledge.
The [request bit](https://github.com/hahnlee/aim/issues/3143) is separate
from the wait kind. Entering a wait preserves a pending request.
Cancellation leaves an active wait wakeable. Once the host call returns,
the peer clears the kind before acknowledging.
The caller retries outstanding poll and pipe wakeups within the same
deadline in case the first signal arrived before the blocking call.
Private futex waits, signal waits and sleeps disarm deadlines before
acknowledging. A shared futex waiter disarms its signal callback before
pausing and rechecks the word and deadline after a carrier interrupt.
Binder drops its pin and retries an interrupted ioctl if no guest signal
is pending. Pipe, inotify, timerfd and eventfd reads, accept, simple
epoll waits and [poll or select](https://github.com/hahnlee/aim/issues/3145)
on pipes, sockets, eventfds, timerfds and
[epoll or inotify descriptors](https://github.com/hahnlee/aim/issues/3155)
can retain resources for the parent.
The child reserves the missing kqueue slots, including private aliases,
until it drops the vanished readers' pins.
Interrupted waits recheck signals and deadlines. For
[masked waits](https://github.com/hahnlee/aim/issues/3156), ppoll and
pselect keep the temporary mask across retries. `fork_masked_poll`
checks EINTR, the mask during the handler and restoration on sigreturn.
The child drops its copies of resources, thread contexts and stack-backed
futex links without releasing the parent's TIDs.
`fork_join` requires native fork during a pure guest
loop, a sched_yield loop, a blocking pipe read and after join. The parent
keeps its pipe, edge-triggered epoll and signal waits. `fork_socket_poll`
and `fork_pipe_poll` check a parent waking on a child write. The socket
test also blocks in a [stream read](https://github.com/hahnlee/aim/issues/3154).
An untimed scalar Unix or Internet stream reader pauses after returning
from host I/O, keeping its pinned description. It retries only EINTR
without a pending guest signal. A configured receive timeout still
precludes this pause to avoid extending the original deadline.
`fork_queue_poll` requires a single parent edge after a private-table
clone and a fork while polling an epoll descriptor. `fork_inotify_read`
and `fork_inotify_select` exercise both launches with a watch. The second
child verifies the watch, closes its copy and modifies the file to wake
the parent.
[`fork_service_waits`](https://github.com/hahnlee/aim/issues/3146) exercises
a shared futex, timerfd and eventfd reads and accept together. After
a private-table clone, a second child wakes all four parent threads.
`fork_waiters` checks five nice-19 futex waiters and two threads in nanosleep
and sigsuspend across a private-table clone and nine native forks, including
one with a disarmed POSIX timer. The waiters keep their priority and only
the final directed signals may interrupt the sleepers.

Blocking [child waits](https://github.com/hahnlee/aim/issues/3167) in
`wait4` and `waitid` can pause after a host interrupt. A pending guest
signal still interrupts the wait. A successful wait publishes its result
before pausing. `fork_child_wait` makes a sibling release the target
and checks both direct reaping and a `WNOWAIT` peek followed by one reap.

[Pidfd polling](https://github.com/hahnlee/aim/issues/3166) can pause during
fork while another thread waits for process exit. Darwin discards kqueues
at fork. The child releases each copied reap watch reservation before
its number can be reused, then rebuilds the watch and its epoll aliases.
`fork_pidfd_poll` distinguishes the parent's exit notification from the
child's poll and epoll hangups after reap.

A [spawn-only artd run](https://github.com/hahnlee/aim/issues/3137)
failed while publishing FD 27 with EBADF. A subprocess regression test
reproduced that error by publishing a new slot after the parent pinned
the descriptors for spawn. The parent now captures the guest slots once
and uses them for the transfer list, kqueue placeholders, typed state,
asynchronous I/O registrations, visibility and flags. A later publication
stays in the parent. The service log alone cannot identify the producer
of FD 27.

[Shutdown](https://github.com/hahnlee/aim/issues/3062) retires the PID
namespace before services stop. Both paths check the live init identity
against the admitted controller before creating a child. A retired
namespace returns ENOMEM (pid_namespaces(7)). The child still authenticates
the owner independently if shutdown races with creation. Three spawn-only
controls completed boot without an init lookup or FD publication failure.
One child failed to acknowledge restoration during shutdown.

A [shared timerfd](https://github.com/hahnlee/aim/issues/3130) stores its
deadline, interval, readiness and cancellation state under a record lock
in an unlinked file. Each process watches writes on its timer kqueue.
`fork_timer` verifies that a child can move the deadline and exit before
a parent poll wakes, and that only one process consumes the expiration.

A joiner may wake before the last pthread exits. After 10 ms of mismatched
counts, the caller checks whether any of the last 32 departing threads
still exist by kernel ID. Only a confirmed exit in progress extends the
wait, with a 100 ms limit. A missing ID never authorizes fork. The host
count must match twice with the agents frozen for the second check.
Matching counts require no delay.

A vfork parent waits on a private pipe until the child exits or
successfully replaces its image. In-place exec releases the writer at
the descriptor commit. All three dmesgd vfork calls used Darwin fork.

The runner logs `[native-fork] fallback` with the reason and flags
before attempting spawn. A completed spawn records the child PID.
Fork errors record the path and errno. A missing completion by itself
does not prove native execution (see [#3139](https://github.com/hahnlee/aim/issues/3139)).

Eligibility depends on live state. Unacknowledged guest peers, an unavailable
PTY owner, unsupported trace states and
unexpected host workers
keep the spawn path. The native path joins the signal and verity workers
and checks the host thread count against the caller, paused peers, the
paused timer, network and O_ASYNC workers and idle process agents.
An [O_ASYNC watcher](https://github.com/hahnlee/aim/issues/3171) may
pause only in kevent. The child forgets vanished kqueue numbers before
rebuilding the registrations. [CLONE_UNTRACED](https://github.com/hahnlee/aim/issues/3172)
suppresses automatic attachment while the parent stays traced. Agents pause in poll between
requests or in a lock-free wait for a trace status change. The child closes inherited control sockets
and starts listening on demand under its own PID. Verity pauses between transactions. The parent retains its
authenticated channel and hands the mapping lease to
the child's new registration before releasing the child. The child
reconnects Binder, discards inherited Mach names for shared property
files, reattaches to the lock owner and restores cgroup membership.
The signal router handles process-agent requests because dispatch
sources do not survive fork. It starts no agent while a fork holds the
idle ones: the peer rings until the agent listens
([#3564](https://github.com/hahnlee/aim/issues/3564)). The [clock and link watchers](https://github.com/hahnlee/aim/issues/3148)
survive nested forks in `fork_watchers`. The namespace clock relay shares
the timer kqueue. The child registers its own vnode filter. A routing
watcher can pause between refreshes. The child closes the inherited
routing socket and starts a watcher with a separate socket.

Darwin discards kqueues on host exec even after clearing FD_CLOEXEC.
[`kqueue_host_exec`](https://github.com/hahnlee/aim/issues/3147) checks
that close-on-exec epoll, inotify and pidfd aliases survive failed exec
and close on successful exec. They stay out of the inherited descriptor
inventory and the delayed close receipt.
For [surviving queues](https://github.com/hahnlee/aim/issues/3150), the
new runner reserves the missing slots before runtime setup. The exec
receipt carries alias groups, status flags, inotify watches and queued
records, pidfd identities and epoll interests. The runner restores pidfds
and inotify before registering epoll interests, then suppresses edges
consumed before exec. `queue_survivors` checks these across a forced host
relaunch, including a standard stream and a child awaiting reap.

Runtime reader/writer locks use pthreads.
A [system_server sample](https://github.com/hahnlee/aim/issues/3127)
showed the thread table trapping in dispatch semaphore wait and signal
after fork while cgroup policy lookup raced thread creation.

Three serial pairs used the same release binary, GPU daemon and clones
of one data seed, in fork/spawn, spawn/fork, fork/spawn order. Each boot
ran five cold Settings launches with `am start -S -W` two seconds apart,
then two opposite 350 ms swipes. Match each `[native-fork] ready`
parent and child in the zygote log to the boot property writer and app
PIDs, then check the daemon's presents per PID. All three system_server
and 15 Settings PIDs were direct native children of their boot's zygote,
among 205 such children. All six runs stopped and detached DATA.

| Measure | Spawn | Darwin fork |
| --- | ---: | ---: |
| Median init trace to sys.boot_completed | 3.188 s | 3.120 s |
| Median Settings TotalTime (15 launches) | 131 ms | 104 ms |
| Median host time for the launch command | 449 ms | 414 ms |
| Median observed CPU through 29.4 s | 107.4 core-s | 99.6 core-s |
| Median per-run gfxinfo p95 / GPU p95 | 5 / 2 ms | 6 / 2 ms |
| Janky / rendered frames across final app sessions | 3 / 359 | 3 / 359 |

The final sessions used Skia OpenGL. Their frame counts matched the
daemon's submissions, without measuring physical scanout. Boot times
ranged from 3.172 to 8.375 s for spawn and 3.116 to 3.197 s for fork.
CPU sums sampled process trees including the daemon and can miss short
processes. At 12 s the medians were 64.2 and 76.7 core-s respectively.
Background work varied even without launches. These runs cannot
establish a CPU saving or a reliable boot improvement.

Before draining pooled proc snapshots, a native child faulted once in
[libselinux](https://github.com/hahnlee/aim/issues/3126). Both modes
also showed [MediaProvider faults](https://github.com/hahnlee/aim/issues/2647)
and [framework faults](https://github.com/hahnlee/aim/issues/3125)
across the wider sample. An idle spawn control localized five framework
reports to shutdown. An idle native control also logged a
[Google Play services fault](https://github.com/hahnlee/aim/issues/659)
before shutdown. Settings coverage does not establish compatibility
with other apps, Vulkan or arbitrary host frameworks.

## How spawned fork works

The design is the one Cygwin uses on Windows. The parent spawns a fresh
`linux-run`, and the new process becomes a copy of the parent.

1. **Guest memory lives in a known range.** Every mapping the guest can see
   is placed in `[0x80_0000_0000, 0x800_0000_0000)` (`sys/arena.rs`). This
   covers guest mmaps, the loaded program, interpreter and stack, the
   program break, binder buffers, memfd memory and stub islands. The heap
   reference window at 1 TiB is inside the range. Host allocations never
   land there: Darwin places them first-fit from low addresses, and
   libmalloc's regions sit between 0x70_0000_0000 and 0x80_0000_0000.
   A non-fixed guest mapping gets the start of the range as its hint.
2. **Snapshot.** Once the child is started (step 4), the parent walks the
   VM entries of the range and makes a Mach memory entry for each one,
   while the child execs and sets up its runtime:
   - a copy-on-write copy (`MAP_MEM_VM_COPY`) of private memory. A copy of
     an inaccessible entry is taken after briefly making it readable. The
     stack pages holding the argument strings, which the process maps
     from its record (`sys/procrec.rs`), are private memory to the guest
     and copied too; the child maps its copy from a record of its own;
   - the memory itself (`MAP_MEM_VM_SHARE`) of shared memory: MAP_SHARED
     files and memory, memfds, ashmem and binder buffers. The execute
     permission Darwin refuses for a shared file entry is left out;
   - nothing for an entry that was never touched. The child allocates it
     afresh.

   Adjacent private entries (JIT memory aside) are copied as one: one
   memory entry for the run, which the child maps once and then gives
   each part its own protection: the 4,124 entries of
   `fork_latency_with_a_large_address_space` take 10 memory entries.
   Adjacent untouched entries are likewise allocated as one: zygote's
   4,900 untouched entries are 350 allocations and 130 protection
   changes in the child.

   Copies are taken before `fork` returns, so what the parent writes
   afterwards stays its own.
3. **State.** The layer's per-process state is written into one blob
   (`sys/fork/state.rs`). What goes with the descriptors is saved with the
   fd table before the spawn; the rest, the records of the memory among
   it (stub islands, the program break, mapping names, file copies, memfd
   and ashmem views), after the memory is copied. From before the fd
   table is saved until then, the fork holds the VM epoch exclusively, as
   Linux holds mmap_lock for writing while it copies the mappings: no
   mmap, munmap, mremap, madvise, mprotect or brk, and no memfd reclaim,
   runs meanwhile, and the verified mappings' page states are held still
   (no page faulted in or discarded) while the memory is copied. So the
   child's records and page states are those of the memory it holds. Each
   module saves and restores its own part:
   - the fd table: each fd's kind (eventfd, timerfd, socket, epoll,
     inotify, pidfd, directory stream, memfd), with dup'ed fds sharing one
     object, and the hidden fds;
   - identity and the by-pid entry, the executable, the stack areas,
     personality, prctl state, the program break, file-copy records,
     memfds and where they are mapped and SELinux attributes;
   - the owner attributes read so far (`sys/attrs.rs`), so an app does
     not read again what zygote read (a first stat of an image file costs
     about 20 µs, a known one 1.5-2.6 µs);
   - signal dispositions, and the forking thread's mask, alternate stack,
     name and scheduling attributes;
   - the translation runtime's file table, stub islands and diagnostics
     modules;
   - the working directory and the process's own mounts;
   - the GPU module's display handles.
4. **Spawn.** `posix_spawn` starts `linux-run [runtime options]
   --fork-child KQUEUES`, the same executable with the same runtime
   options. The spawn uses `POSIX_SPAWN_CLOEXEC_DEFAULT` and inherits
   every open fd except kqueues (Darwin cannot pass those). KQUEUES lists
   the guest's kqueue fd numbers (epoll, inotify, pidfd), and the child
   holds them with `/dev/null` from its first moment so nothing else takes
   them. The child gets a send right to a port of the parent's through its
   registered ports. The parent writes the child's by-pid entry before
   the handover, so the child is in the pid namespace at once and keeps
   that file as its own. The child of a traced thread whose options
   report the clone (PTRACE_EVENT_FORK, _VFORK or _CLONE) starts traced
   and stops before its first instruction (`sys/ptrace/`).
5. **Handover.** The calling thread serves the port. The child sends
   its reply port and receives the memory entries and the blob in one
   message. The parent waits for restoration and sends the final
   acknowledgement before returning a PID. If the child dies before
   requesting state or before confirming readiness, a no-senders
   notification wakes the caller. It reaps the child and returns an error.
   Spawn registers the handover before creating the child. Native fork
   registers it in the parent before resuming peers. Orderly exit waits
   for registered handovers. SIGKILL can still remove the parent at any time.
6. **The child** maps every entry at its address. Only the heap window is
   mapped over; any other collision is an error. Code is mapped without
   execute permission and made executable after, as `mmap` and `mprotect`
   make it: Darwin takes a page faulted through an entry mapped
   executable from every other mapping of that page, on every such
   fault, so apps forked from zygote made each other refault the shared
   libraries' code without end (#444). It then restores the
   state and rebuilds what the state names:
   - kqueues for epolls, inotifies and pidfds on their numbers, one per
     open file and duplicated onto each of its fds, then each fd's own
     close-on-exec flag and its open file's O_NONBLOCK and O_ASYNC, as the
     parent recorded them per fd;
   - the timerfds' expiries on the timer kqueue;
   - its by-pid entry;
   - a new binder connection;
   - writable views of the stub islands.

   The forking thread becomes the child's main thread (tid = pid). The child
   takes over its registers, thread pointer and the used part of its shadow
   call stack, applies CLONE_SETTLS, CLONE_CHILD_SETTID, CLONE_CHILD_CLEARTID
   and a new stack, and resumes the guest with 0 in x0.

The spawned process is the parent's Darwin child, so `waitpid`, `waitid`,
pidfds, SIGCHLD, the process group and the session behave as for any
child. Darwin passes the umask and host resource limits through
`posix_spawn`. The guest identity carries Linux resource limits, including
RLIMIT_NOFILE.

`vfork` takes the same path. The parent waits on a close-on-exec pipe
whose write end the child holds until it execs or exits. A thread with
its own file table (debuggerd's pseudothread) is a fork too: it is a task
of its parent's in `/proc/<pid>/task` (the parent's process record lists
it), and its own children's parent is the parent's process, as
crash_dump checks with `getppid` (its record names that thread group).
So is `clone(CLONE_FILES)` without CLONE_VM (debuggerd's snapshot of the
crashing process).

## Shared file tables

With CLONE_FILES and separate address spaces, the Darwin processes start
with matching guest slots. Each holds a membership record lock on a private
unlinked file. A second lock serializes changes. Process agents check the
sender PID against both locks before applying changes. An ordinary fork
drops the membership file. In-place exec detaches before resetting the
image. Host exec holds the transaction through the descriptor snapshot
and releases both locks on success. Exit releases them automatically.

The `clone_files` guest test exercises both Darwin fork and spawn. It
checks close, dup3, descriptor flags, close_range, nested clone and
unshare. It also sends a new pipe and a regular file over SCM_RIGHTS,
checking pipe data and the shared read offset. It verifies isolation on
private fork and both kinds of exec. An active POSIX timer forces the
host relaunch case. Standalone descendants retain the same runtime for
[exec receipts](https://github.com/hahnlee/aim/issues/3136).

The caller's RLIMIT_NOFILE applies to a new slot. A member with a lower
limit can still receive it, and lowering a limit preserves existing slots.
For dup3, each member checks an occupied target before replacement. For a
vacant target the agents use F_DUPFD and unwind provisional aliases if any
member refuses the slot. `clone_replace` checks both cases across different
limits, including offsets, close-on-exec flags and a private fork at limit
zero. Open and accept check capacity before creating or truncating a file
or accepting a connection. [Concurrent allocation](https://github.com/hahnlee/aim/issues/3141)
can still take the last slot between that check and publication.

An eventfd transfers its private pipe writer and the shared memory
containing its counter and read generation. A timerfd transfers its
private socket peer and the lock file holding its shared timer state. The test races
16 counter allocations per process, reads the other process's counters,
checks semaphore mode and consumes a timer after its creator exits.
It also checks a new memfd, Unix sockets, socketpair and accept4.

Open and accept wait outside the table lock. If a peer has already
allocated the same host slot, the publisher moves its open description
to another slot and retries without repeating the operation. Dup and
F_DUPFD use the peer's own source descriptor to preserve local queue
state. The `clone_file_slots` test races 72 opens, accepts and duplicates,
checks flags, offsets and socket data, then connects from a sibling
while accept waits. It also receives a regular file and a pipe via guest
SCM_RIGHTS. The receiver publishes only whole descriptors that fit,
writes the final slot numbers into the control message and reports
MSG_CTRUNC for the remainder. A failed copyout rolls back peer installs.

Each pidfd carries its target PID and start time. Peers rebuild their
own exit and reap watches. For signalfd they share the mask file and
wake readers on mask changes, keeping separate pending signals and
readiness sockets. `clone_poll_files` exercises CLONE_PIDFD, pidfd_open,
flag changes, signal delivery, a mask change during poll and child exit.

Darwin kqueues stay local. Each process creates its own epoll or
inotify queue at the shared descriptor number. Agents relay epoll
control operations and disable one-shot interests after delivery. Shared
waiters poll without the table lock, then take it before a nonblocking
kevent read. The winner sends the delivered edge-triggered filters to
each peer. Its agent drains matching notifications and rearms unrelated
filters retrieved in the same batch.

Both ordinary fork and CLONE_FILES compare current readiness with pending
filters before rebuilding the queue. Native fork snapshots after peers
pause. Spawn snapshots under the descriptor lifecycle guard. The child
consumes notifications that rebuilding would replay for previously
reported levels. `epoll_fork` checks a consumed edge beside a pending
one through a duplicate, then drains and rewrites the first pipe.

With [private file tables](https://github.com/hahnlee/aim/issues/3153),
each inherited epoll has a separate unlinked lock file. The lock spans
the snapshot and child admission. Membership follows the epoll description
across dup and host exec. Agents verify the sender's locks and resolve
the local queue and target before applying control changes or consuming
edges. Pipes and sockets retain their Darwin inode across fork. Kqueues
have inode zero and carry a generated identity instead. `fork_edges`
races waiters using different epoll numbers. `fork_epoll_control` replaces
a watched slot before ADD and checks one-shot delivery, MOD and DEL
through a remaining alias. `exec_edges` checks consumption across exec.

When a waiter has [no local alias](https://github.com/hahnlee/aim/issues/3168),
the peer agent takes pending events under the same transaction. A private
registration wakes an existing wait with EVFILT_USER. After a missing
registration or stale slot, blocking waits [subscribe to peer readiness](https://github.com/hahnlee/aim/issues/3169)
under the queue lock and release it before sleeping. Each peer polls its
kqueue and a dedicated stream. Closing the stream wakes the other side
on readiness or cancellation. No extra descriptor keeps the pipe open.
Zero-time waits query peers directly.

`fork_epoll_remote` checks delayed ADD, edges, one-shot rearm and last
close. `fork_epoll_last_alias` checks slot reuse, delivery in both directions
and EOF on writer exit. `fork_epoll_peer_exit` covers cancellation and
timeout across peer exit. `bench_epoll_remote` measures 40 delayed writes
and a 500 ms idle wait after deletion.

A slot generation invalidates stale interests on close or replacement.
Even a no-op kevent change can [requeue an edge](https://github.com/hahnlee/aim/issues/3142),
so duplicate ADD checks the generation without touching the queue.
`clone_edges` checks inheritance, duplicate ADD, slot reuse, two pipes
with maxevents one, explicit rearm and competing waiters on an immediate
and a delayed write.

Inotify passes the watched vnode by SCM_RIGHTS. Readers compare whole
records before removing matching events from a peer. A blocking read
releases the table lock before sleeping. `clone_watches` checks a child's
registrations, the parent's one-shot delivery and rearm, changes to the
inotify mask, and consumption of IN_MODIFY and IN_IGNORED across processes.

Known limits: a new
edge on the same filter during peer delivery may coalesce with the old
one. Directory events can coalesce differently between queues. An agent
failure after admission of an occupied slot can still interrupt replacement
across members. The guest SCM_RIGHTS check covers a file and a pipe. It
does not establish support for all device types.

## What a child does not get

- Other threads, pending signals and POSIX timers. Linux does not pass
  these on either.
- ANGLE's displays and the rest of the parent's host objects. The child
  loads ANGLE and makes each display again on first use, initialized if the
  parent had initialized it (`docs/gles-driver.md`). Audio, display and
  sensors clients connect on first use.
- Knob fds (writable `/proc` files) stay plain fds, since their action is
  code. Evdev fds are also plain until reopened.
- The snapshot is taken entry by entry while other guest threads run.
  Their mapping changes wait for it, but their stores to memory do not: on
  Linux, the whole address space is copied at one instant. Zygote forks
  single-threaded.
- Guest `MAP_FIXED` mappings outside the guest range and `MADV_DONTFORK`
  are not handled.

## Cost

Measured on an M2 Pro (release build, 2026-09-29) with `tests/process.rs`
(`process_latency`, `fork_latency_with_a_large_address_space`, p50 of
three runs each) and `linux-run --help` spawned 200 times:

| | Darwin `fork()` (debug) | spawned fork, frameworks linked | spawned fork, frameworks opened on use |
|---|---|---|---|
| `linux-run` start (spawn, exit, wait) | | 7.2 ms | 4.7 ms |
| fork+exit+wait, small process | 1.0 ms | 7.4–8.0 ms | 5.9–6.2 ms |
| fork+exec+exit+wait | 73 ms | 21.3–22.2 ms | 17.0–17.3 ms |
| fork+exit+wait, 4,000 mappings + 300 MiB touched | not measured | 23–27 ms | 21–23 ms |
| `fork` in that parent | not measured | 7.9–8.7 ms | 7.3–7.4 ms |

Most of a small fork is process start. Spawning `/usr/bin/true` costs about
4 ms on this machine. `linux-run` used to link Foundation, Metal,
CoreAudio, AudioToolbox, CoreLocation, IOKit and CoreFoundation for its host
modules, and dyld loaded and initialized all of them in every guest
process and fork child. The modules now declare what they call with
`aim_hostcall::dylib!`, which opens the framework with `dlopen` on first
use, so `linux-run` links only libSystem (and libiconv, which Rust's
standard library links): `otool -L` lists two libraries instead of ten.

In the child, `linux-run`'s own start-up after `main` (path map, heap
window, binder connection, receiving and mapping the parent's memory,
restoring the state) takes about 1 ms of the ~6 ms before it resumes the
guest; the rest is exec and dyld. In a debug build, each mapping cost
about 1.7 µs to snapshot in the parent and 1.2 µs to map in the child.
Since adjacent copies are taken as one, a release fork of the 4,124
entries above spends about 3.7 ms walking them (one `proc_pidinfo` each),
0.6 ms making memory entries and 2.5 ms in the child mapping and
protecting them; `fork` in that parent went from 15-18 to 10-14.5 ms
(2026-11-11, load 9-13). The walk now runs while the child starts, which
took that `fork` from 8.6-9.0 to 6.8-7.2 ms (load ~16). A zygote fork in
a boot of the retired App Host image (about 7,000 entries, 4,900 of them untouched) took
29-36 ms with the start, the walk and the child's one allocation per
untouched entry in sequence, and takes 20-28 ms now (2026-11-11, six
boots each, load 11-16): the walk 5.5-6.3 ms and the memory entries
about 1.9 ms in the parent, then mapping 3.3-4.3 ms (was 6.6-8.6) and
restoring the state 5-8 ms in the child.
