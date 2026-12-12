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
help. We found no public or private API that attaches a fork child to
such a domain.

Earlier Darwin fork builds also held the layer's locks across fork,
used `__objc_fork_ok`, re-aliased the stub islands and waited for exiting
threads. The spawn path starts with fresh host runtime state.

### Moving Metal out of the child

The [GPU study](../tools/gpu-study/README.md#independent-sessions-after-native-fork)
moves GLES compilation and EGL autorelease pools to a separate process.
In a disposable Settings boot with the proxy, `vmmap` showed no
`Metal.framework` in zygote64, system_server, SurfaceFlinger or Settings.
The latter three mapped the proxy. That early run used spawned children.
Vulkan forwards guest pointers to MoltenVK in process and was not exercised.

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

### Standalone native fork study

The [standalone test](../crates/aim-linux-abi/src/sys/fork/native.rs)
requires the default `native-fork` feature and the CLI option `--native-fork-study`.
Use only disposable standalone test roots. The option rejects boot path
maps, external process tables, Binder and graphics configuration. The
study covers ordinary SIGCHLD forks and vfork with one guest thread and
no active host modules. Open timerfds and POSIX timers require spawn. An idle timer worker
is joined and its queue retired before fork. Timed waits restart it lazily
in each process. The runner joins the external signal router and verifies that only the
calling host thread remains before invoking Darwin fork. Failure to reach
that state within 5 ms returns EAGAIN.

The parent publishes the child's mount and identity records and waits for
acknowledgement. The child re-establishes executable aliases, its own
process record, main thread and signal state, rebuilds the guest kqueues
and attaches to the POSIX lock owner. Both processes restart their signal
routers. The integration test checks the native acknowledgements as well
as the guest results and exercises the timerfd fallback.

```sh
cargo test --release --locked -p aim-linux-abi \
  --test process -- native_fork_study --test-threads=1 --nocapture
```

With the same release runner and NDK guest, 4,000 mappings and 300 MiB
touched, median parent return time was 5.47 ms with spawn and 1.48 ms
with native fork. Through exit and wait the corresponding times were
6.67 ms and 2.31 ms. Each number is the median of four run medians, ten
samples per run, alternating the order of each pair. All 80 native
launches acknowledged readiness. This measures neither ART nor app launch.

### Android zygote study

Standard boots (`cargo aim boot`, `aimctl start`) use native fork when
eligible. Guest-init starts one GPU daemon, waits for readiness and passes
a private client directory to services. The runner requires a path map,
Binder, a Unix socket and the proxy library layout. The daemon owns Metal
and exits when guest-init closes its control pipe after service teardown.

For a spawn control with the same renderer, pass `--spawn-only` to
`linux-run`. The option follows spawned children. To use direct ANGLE
and spawn together, pass `--gpu DIR` to guest-init instead of
`--gpu-daemon DIR`. The userdata template uses direct ANGLE.
Building aim-linux-abi with `--no-default-features` removes native fork.

Three disposable headless boots reached `sys.boot_completed` in 3.75–3.99 s.
In each, system_server and Settings, Clock, Contacts and Calendar acknowledged
the same zygote parent. All twelve app launches submitted frames.
[MediaProvider](https://github.com/hahnlee/aim/issues/3128) faulted in
`do_forget` in all three runs. [GMS UI](https://github.com/hahnlee/aim/issues/3129)
aborted once.

Service logs recorded 88, 88 and 89 native children and 13, 13 and 14
fallbacks. Each `[native-fork] spawn` record identifies the first blocker.
Per run, eight had live guest peers (three zygote, two vold, one artd,
one traced_probes and one Calendar), two odsign forks held Binder files,
and three were debuggerd's private thread and traced clones. One WebView
fork still had host workers. The other five WebView children used fork.

A joiner may wake before the last pthread exits. With no guest peers,
the runtime rechecks surplus host threads for up to 10 ms before choosing
spawn. A vfork parent waits on a private pipe until the child exits or
successfully replaces its image. In-place exec releases the writer at
the descriptor commit. All three dmesgd vfork calls used Darwin fork.

Eligibility depends on live state. Multiple guest threads, active host
modules, a cached PTY owner, open Binder or timer descriptors, POSIX
timers, tracing and unexpected host workers keep the spawn path.
The native path joins the timer, signal and verity workers and checks
that only the caller remains. Verity pauses between transactions. The
parent retains its authenticated channel and hands the mapping lease to
the child's new registration before releasing the child. The child
reconnects Binder, discards inherited Mach names for shared property
files, reattaches to the lock owner and restores cgroup membership.
The signal router handles process-agent requests because dispatch
sources do not survive fork. The namespace watcher relays clock changes
to absolute realtime timers. Runtime reader/writer locks use pthreads.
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
5. **Handover.** A host thread of the parent serves the port. The child
   sends its reply port and receives the memory entries and the blob in one
   message. If the child dies first, a no-senders notification ends the
   wait. `fork` returns once the child has restored the copied task state
   and acknowledged that it is ready to resume. A parent that exits, execs
   or dies of a signal waits for its other handovers (`wait_handovers`),
   since those children cannot start without it.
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
child. umask and rlimits come with `posix_spawn`.

`vfork` takes the same path. The parent waits on a close-on-exec pipe
whose write end the child holds until it execs or exits. A thread with
its own file table (debuggerd's pseudothread) is a fork too: it is a task
of its parent's in `/proc/<pid>/task` (the parent's process record lists
it), and its own children's parent is the parent's process, as
crash_dump checks with `getppid` (its record names that thread group).
So is `clone(CLONE_FILES)` without CLONE_VM (debuggerd's snapshot of the
crashing process), whose file table is a copy (#595).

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
an app-host boot (about 7,000 entries, 4,900 of them untouched) took
29-36 ms with the start, the walk and the child's one allocation per
untouched entry in sequence, and takes 20-28 ms now (2026-11-11, six
boots each, load 11-16): the walk 5.5-6.3 ms and the memory entries
about 1.9 ms in the parent, then mapping 3.3-4.3 ms (was 6.6-8.6) and
restoring the state 5-8 ms in the child.
