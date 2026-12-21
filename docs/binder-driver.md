# Binder driver (ADR 0012, phase P1)

The original arm64 `libbinder` talks to `/dev/binder`, `/dev/hwbinder` and
`/dev/vndbinder`. It uses ioctls and a read-only mmap'ed receive buffer.
`crates/aim-binder-driver` is that driver. Its specification is the
Android common kernel's `include/uapi/linux/android/binder.h` (protocol 8)
and `drivers/android/binder.c`. It is a library with no dependency on the
syscall layer.

`crates/aim-binder-host` runs one driver for all guest processes in a
daemon and connects each guest's syscall layer to it (#168). The syscall
layer exposes the device nodes (#167). With both, the original
`servicemanager` of the pinned image serves the original `service` and `cmd`
clients in other processes.

## Why a new crate

`aim-binder-device` and `aim-binder-process` were built for a
Darwin-rebuilt libbinder. They cannot serve the original ELF libbinder:

- **Reference counts.** Remote reference changes are dropped, so `BR_RELEASE`
  and `BR_DECREFS` never reach a node's owner across processes.
- **Buffers.** Scatter-gather payloads and fd arrays are never written to the
  receiver. `data.ptr.buffer` points into the device's own mapping, not the
  client's mmap.
- **Thread selection.** Nested calls are not routed to the waiting thread.
  There is no per-node one-way queue.
- **Missing protocol.** There is no `BR_NOOP`, no security context, no
  extended error, no node debug or node-info ioctls, and no poll.
- **Coupling.** They depend on engine-sys, the profile crate and the bionic fd
  broker, and there are two transaction engines (local and routed).

What was sound there (the command codec, object parsing, the best-fit
allocator) is small. The new crate re-derives it from the UAPI instead of
importing that coupling. The old crates retire with the old stack (#153).

## The core

- **Entry points.** `Driver::open`, `mmap`, `ioctl` / `ioctl_user`, `poll`,
  `set_notifier`, `interrupt` and `release` mirror the file operations. The
  argument of `ioctl` is the `_IOC_SIZE(cmd)` bytes of the ioctl structure.
  `ioctl_or_park` is `ioctl` for a caller that must not block in it: a read
  that would wait for work returns instead, and its resume runs, on the
  thread that brings the work (or an interrupt, or the release), when the
  caller should issue the ioctl again. Its writes are consumed by then, as
  for a read restarted after a signal.
- **The calling process.** It is reached through `GuestProcess`: user copies,
  plus `get_file`, `install_file` and `close_fd`.
- **Receive buffers.** They are written through `ReceiveMemory`.
- **Implemented protocol:**
  - `BINDER_WRITE_READ` with every BC command and BR return that Linux
    implements for protocol 8, except freezing (below);
  - `BINDER_SET_CONTEXT_MGR(_EXT)`, `BINDER_VERSION` and
    `BINDER_SET_MAX_THREADS`;
  - `BINDER_THREAD_EXIT` and `BINDER_ENABLE_ONEWAY_SPAM_DETECTION`;
  - `BINDER_GET_NODE_DEBUG_INFO`, `BINDER_GET_NODE_INFO_FOR_REF` and
    `BINDER_GET_EXTENDED_ERROR`.
- **Semantics that follow `binder.c`:**
  - deferred `BR_TRANSACTION_COMPLETE` for synchronous calls;
  - `BR_SPAWN_LOOPER` replacing the leading `BR_NOOP`;
  - one outstanding one-way transaction per node until `BC_FREE_BUFFER`;
  - nested calls routed to the thread of the target process waiting in the
    caller's chain;
  - `sender_pid` 0 for one-way calls and replies;
  - the write stream stops while a return error is pending.
- **Freezing.** There is no cgroup freezer on the device:
  - `BINDER_FREEZE` and `BINDER_GET_FROZEN_INFO` fail with `EINVAL`;
  - freeze-notification commands fail with `EINVAL`;
  - binderfs must not advertise `freeze_notification`, so libbinder never
    sends them.
- **Not modelled:**
  - scheduler priority inheritance (the node priority bits and `INHERIT_RT`);
  - `TF_UPDATE_TXN`, which only matters for frozen targets;
  - SELinux transfer hooks (SELinux is permissive);
  - binder debugfs.

## Where state lives

As in Linux, global state and per-process state are both kernel state:

| scope | state |
| --- | --- |
| global | contexts (one per device) and their context manager and its uid; nodes; transactions; death notifications |
| process | threads; nodes by user pointer; handles (lowest free descriptor, 0 for the context manager); the process work queue; waiting threads; delivered deaths; the receive allocator; `max_threads` and the spawn counters |
| thread | looper state; the work queue with deferred items; the transaction stack; return/reply error slots; the extended error |

All of it has one owner. Other processes' transactions write a target's
per-process state:

- they queue work on the target's threads;
- they allocate in its buffer;
- they walk its transaction stacks for nested calls.

Splitting that state across host processes would need cross-process
locking. The owner is the daemon (#168). A guest keeps only its fd → driver
process mapping, its receive mapping and its Mach ports. One lock guards
the core. The driver allocates a condition variable on the first blocking
read. Hosted reads park and use a callback. The first callback in a batch
fits inline. Additional callbacks follow it in order after the lock is
released. The maps keyed by driver IDs and guest TIDs use a multiplicative
hash.

In four diagnostic boot pairs against bb485c2ca, median elapsed time
summed across threads for the first 30,000 lock acquisitions fell from
20.98 to 20.22 ms. Acquisitions over 10 µs rose from 474.5 to 500.5
(medians), more in all four pairs. Timing the inline payload copies in
the daemon's first 20,000 Mach sends took about 0.4 ms per run. These
totals include timer overhead and do not measure boot latency.
In 12 alternating pairs of 20,000 small calls through the daemon,
median p50 was 11.21 vs 11.19 µs and p99 was 20.88 vs 21.21 µs
(lower in ten pairs).

### First delivery

The daemon writes one byte to the first page of each new Mach receive
mapping before publishing it. This moves the initial page fault outside
the driver lock. The rest of the mapping stays demand-paged.

Three diagnostic boots on bccf2dc41 recorded 24,485 request and reply
lock sections through `boot_progress_enable_screen`. The 795
`IServiceManager.addService` requests accounted for the most cumulative
lock time of any request type (3.03 ms). The longest individual section held
the lock for 1.08 ms, including 1.07 ms writing an eight-byte reply.
`IApplicationThread.bindApplication` held it for at least 10 µs in
22 of 25 requests. Object translation and copying together accounted
for 374 µs of their 450 µs total, including 10 µs of receiver writes.

In four alternating diagnostic pairs, the median lock hold for the
first observed delivery per destination PID fell from 5.17 to 3.08 µs.
Median receiver write time fell from 1.77 µs to one timer tick (42 ns).
Across all measured acquisitions, cumulative wait rose from 23.1 to
26.7 ms. Waits can overlap and include scheduling delays.

## Driver–process path

`aim-binder-host` has two halves. The `server` module is the daemon side,
a library that any host process can embed; `aim-binderd --service NAME`
runs it alone. The `client` module is what the syscall layer calls
(`crates/aim-linux-abi/src/sys/binder.rs`, enabled by
`linux-run --binder NAME`). The daemon is found by its bootstrap name.

- **Open.** `openat("/dev/binder")` creates a Unix socket pair. The guest's
  fd is one end, and the other end goes to the daemon as a fileport. The
  daemon answers with a **file port** that stands for the open file.
- **Threads.** All callers sharing an open description use its file port.
  One worker per CPU receives from the set of file ports. Each ioctl and
  delivery rejection carries the caller's tid as a trailing little-endian
  i32. The driver still checks a rejected buffer against the file, tid
  and transaction ID. Thread exit releases just that thread's driver state.
  The client and daemon must use the same wire format (version 6).
- **Ioctls.** Each guest binder ioctl is one `mach_msg(SEND|RCV)` on the
  file port, answered through the caller's send-once right. The service
  port still requests the Mach audit trailer for the sender PID at open.
  File requests and ioctl replies omit that trailer. Both peers borrow
  inline payloads from their receive buffer during decoding. Out-of-line
  bytes are copied before unmapping. The worker borrows the write stream
  and parcel segments from either payload while running the ioctl.
  A parked read owns its argument and retains no segments once the driver
  has consumed the full write stream. A partial write keeps an owned copy
  of the segments for the retry before the worker reuses its buffer.
  The daemon thread that receives it runs `Driver::ioctl_or_park`. A read
  that would wait for work parks instead of blocking the daemon thread,
  which goes back to waiting for requests, so no daemon thread ever
  blocks in the driver; the guest thread stays blocked in its `mach_msg`,
  as it would in the kernel. The thread that brings the work (a daemon
  thread running another guest's transaction or reply, an interrupt, the
  release) runs the parked read and sends its answer.
  The decoder checks descriptor and segment counts against the remaining
  message before allocating each list. In three instrumented pairs of
  20,000 calls with a 16 KiB request and an eight-byte reply against
  c952d5de5, process-wide allocator calls fell from 74 to 69 per call.
  Across 36 separate timing pairs, median worker CPU fell from 9.41 to
  9.24 µs per call (30 pairs lower). Median p99 rose from 22.27 to
  22.77 µs (29 pairs higher). The first 12 pairs showed a larger p99
  increase, from 22.57 to 35.04 µs. In 12 pairs with 64-byte requests,
  median worker CPU was essentially unchanged at 7.55 vs 7.56 µs.
  The driver requests a resume callback only when a read parks. The
  host then allocates the slot that handles a wake racing with the
  return from the driver. The read buffer is allocated when work arrives
  and moved into the reply. In 12 alternating pairs of 20,000 calls
  through the daemon (`tests/latency.rs`) against 1e098e308, median p50
  fell from 11.25 to 11.10 µs and worker CPU per call from 7.88 to
  7.74 µs. Latency improved in nine pairs and CPU in seven.
  In four separate diagnostic boot pairs, the first 24,000 worker
  requests took a median 177.8 vs 179.1 ms of worker CPU (lower in
  three pairs). About 31% of attempts including retries parked. In
  eight uninstrumented pairs, median worker CPU over the first 3.45 s
  rose from 442.6 to 451.3 ms, with four pairs lower. This window
  includes a variable amount of post-boot work.
- **Hand-offs.** A worker sends resumed answers before acknowledging its
  own request. A caller can then start processing the reply while the
  worker sends the server's completion in the same `mach_msg` that waits
  for its next request. If the request parked, the last resumed answer
  takes that slot. An answer retaining files always sends separately so
  it can release them promptly. The server still receives
  `BR_TRANSACTION_COMPLETE` without having to issue another read.
  The worker drains replies outside the thread-local borrow and reuses
  both queues.

  In 24 alternating pairs of 20,000 small calls against 353c01b9a,
  median p99 fell from 21.77 to 19.36 µs and p90 from 15.79 to 14.53 µs.
  Both fell in every pair. Median p50 rose from 11.21 to 11.52 µs.
  The last 12 pairs also measured CPU across the entire test process,
  including the server looper. Median CPU per call fell from 14.74 to
  14.11 µs, lower in nine pairs. Each call still used six messages
  and seven Mach syscalls.
- **Guest memory.** The daemon never reads guest memory. The shim sends the
  argument structure and gathers what the driver will read from the write
  stream: each `BC_TRANSACTION`/`BC_REPLY`'s data and offsets, and for
  `_SG` commands every `BINDER_TYPE_PTR` payload. The daemon's
  `GuestProcess` serves `copy_from_user` from those segments. It records
  `copy_to_user` as writes that the shim applies when the ioctl returns.
- **Readiness.** epoll and poll need no binder support, because the guest
  fd is a real socket. The daemon writes one byte to its end while a read by
  the polling thread would find work. Every ioctl answer says whether the
  shim must drain that byte, which keeps it level-triggered like
  `binder_poll`. The polling thread is registered from `epoll_ctl` and
  `ppoll`, the paths from which Linux calls `binder_poll`. The first poll
  installs the notifier before checking queued work. Files used only for
  blocking ioctls skip the readiness lock and socket notifications.

Across 12 alternating release pairs of 20,000 small calls against
53487a4b8, median worker CPU fell from 7.542 to 7.456 µs per call and
round-trip p50 from 10.855 to 10.750 µs (9/12 pairs each). Both builds
used six messages, seven Mach syscalls and 6.115 median context switches
per call. In eight pairs per DATA state, median guest-init time moved
from 1,789 to 1,769 ms on empty DATA and 1,424 to 1,423 ms on restart.
Only four pairs per state improved. SystemServer CPU at completion rose
in six empty DATA pairs and four restarts.

In two instrumented boots through the first second after completion,
1,188 of 1,225 separate thread registrations were for BINDER_WRITE_READ
with read capacity. The shared file port eliminates those registrations.
In 12 alternating release pairs of 5,000 BINDER_VERSION and
BINDER_THREAD_EXIT cycles on one open file with successive tids, median
cycle time fell from 8.783 to 4.720 µs and process CPU from 8.989 to
4.723 µs. Both improved in 11 pairs. Messages per cycle fell from six
to four. The baseline returned an opening thread port with OPEN but
requested a separate port for other threads. In 12 pairs of 20,000
steady-state calls, median p50 was 9.79 vs 9.77 µs and p99 was 17.15
vs 17.23 µs.

With the same baseline, median paired guest-init changes were −0.15 ms
on empty DATA (16/32 faster) and −4.08 ms on restart (9/16 faster).
The first 16 empty DATA pairs gave +25 ms and a separate 16 pairs
using two copied runtimes gave −13 ms. Across all 32 pairs the time
waiting for odsign.key.done tracked KeyMint CPU (r = 0.986).
At completion, guest-init CPU fell in 31/48 pairs. Tree CPU including
exited children changed by +28 ms on empty DATA and −32 ms on restart.
One second later, paired medians for tree CPU and summed footprint
rose by 64 ms and 12 MiB on empty DATA and by 40 ms and 18 MiB on
restart. The short samples include concurrent app starts and do not
establish sustained savings.

Two additional series alternated builds on clones of one stopped DATA
volume. At 10 s, paired median tree CPU and footprint changes were
−0.84 s and −3.9 MiB in eight pairs, then +0.82 s and +18.3 MiB in
four more pairs with the opposite starting order. In that second
series the 30 s changes were +0.66 s and +25.9 MiB (higher in 3/4
pairs each). SystemServer footprint fell in all four (−2.4 MiB).
Tree CPU from 10 to 30 s fell in three pairs. Keyboard and Play Store
CPU varied substantially across runs. The samples do not establish
the cause of the tree-wide differences.

A small synchronous call has four Mach hops on its critical path.
The caller sends to a daemon worker, which resumes the server's parked
read. The server replies through a worker that resumes the caller.
Two more messages acknowledge the server's reply and submit its next
read. Linux crosses two hops. Before parked reads (#451), each waiting
guest thread occupied a daemon thread and each direction added a wake
inside the daemon.

Run `tests/latency.rs` with `--test-threads=1` to isolate Darwin's
process-wide `TASK_EVENTS_INFO` counters. Across 12 alternating pairs of
20,000 calls against f2343473a, both the current format and an experiment
omitting the empty descriptor count and complex bit on inline messages
used six sends and seven Mach syscalls per call. Median context switches
per call were 6.19 and 6.22 respectively. These include all threads in the
test process. The experiment was dropped after median repeat boot rose
from 2.189 to 2.234 s across eight pairs.

Wake primitives between two threads, 256-byte messages, 100,000 round
trips on an M2 Pro with a host load of 9-16 (2026-09-30):

| primitive | p50 | p99 | caller's system time per round trip |
| --- | --- | --- | --- |
| Mach `SEND\|RCV`, reply through a send-once right | 2.5-2.9 µs | 12 µs | 1.5-1.8 µs |
| shared memory and `os_sync_wait_on_address` / `os_sync_wake_by_address_any`, threads | 4.9 µs | 15 µs | 2.2 µs |
| the same between processes (`OS_SYNC_*_SHARED`) | 6.4 µs | 37 µs | 4.2 µs |
| the same, spinning 2,000 iterations before waiting | 0.2 µs | 0.3 µs | none: a core spins for each waiter |

A Mach round trip is the cheapest blocking wake measured; a ulock wake
costs more kernel time on both sides and more latency. Spinning wins only
while a core stays busy for every waiting thread, which a booting device
at a load of 10-20 cannot spare, and a ring in shared memory would put
the core's data where any guest can corrupt it. So the transport stays
Mach, one message per ioctl, and the work went into the hops. The four
Mach hops of the protocol alone, without the driver, take 10.5 µs p50.

Through the daemon (`cargo test -p aim-binder-host --release --test
latency -- --nocapture`: a small call and reply between two threads of
the test process, as IPCThreadState drives them; medians of six runs
alternating with the previous build, host load 3-9):

| daemon | p50 | p90 | p99 | caller's CPU per call |
| --- | --- | --- | --- | --- |
| a thread blocked in the driver per waiting guest thread | 23.3 µs | 35 µs | 50 µs | 1.8 µs user, 2.9 µs system |
| parked reads, hand-offs, multiplicative hash | 17.5 µs | 26 µs | 40 µs | 1.3 µs user, 3.0 µs system |

The caller's system time is its one `mach_msg` per ioctl, as before;
what went is the daemon's inner wakes and much of its hashing.

End to end, between original guest processes (M2 Pro, release build,
20,000 calls after 2,000 warm-up, timed in the guest with the image's
`libbinder_ndk`; `crates/aim-linux-abi/tests/servicemanager.rs`; three
runs alternating with the previous build, host load about 30 from
parallel boots, 2026-09-30):

| call | daemon | p50 | p90 | p99 |
| --- | --- | --- | --- | --- |
| `AIBinder_ping` of servicemanager (epoll `Looper`, 3 server ioctls) | blocking reads | 40.5–40.9 µs | 48–49 µs | 69–70 µs |
| | parked reads | 35.6–36.4 µs | 44–45 µs | 62–79 µs |
| a service method, server blocked in `joinThreadPool` | blocking reads | 35.5–35.8 µs | 45–46 µs | 64 µs |
| | parked reads | 30.2–32.4 µs | 38–39 µs | 53–55 µs |

An earlier run at a lower host load gave 27–30 µs and 26–27 µs p50
before.

Linux takes about 10–30 µs per transaction.

## Receive buffers

A guest's binder mmap is a Mach memory entry. The guest maps it read-only,
the daemon maps it read-write, and the daemon implements `ReceiveMemory` over
it. Transactions are built and written into the target's mapping once, as
Linux's `binder_alloc_copy_user_to_buffer` does. The layout is:

1. data;
2. offsets at `ALIGN(data_size, 8)`;
3. scatter-gather payloads after the offsets;
4. the security context at the end.

The sender's shim gathers data, offsets and `BINDER_TYPE_PTR` payloads into
its message. The driver copies a plain parcel from that snapshot straight
into the mapping when the aligned data fills the allocation and it needs
no security context or shadow copy. The driver writes up to seven zero
bytes after the data before publishing the transaction. Object translation
and extra buffers still use a zeroed temporary image. Command streams up to 128
bytes use stack storage, enough for `BC_FREE_BUFFER` and a transaction.

Across 12 alternating release pairs of 20,000 calls against d7537dc14,
median worker CPU for a 16 KiB request and eight-byte reply fell from
9.39 to 8.84 µs per call. Median round-trip p50 fell from 12.54 to
12.02 µs for 16 KiB and rose from 10.50 to 10.67 µs for 64 bytes.
In separate instrumented pairs, mean request time in `copy_transaction`
under the lock fell in all 12 pairs at both sizes. The medians of those
means were 663 vs 187 ns for 16 KiB and 80 vs 29 ns for 64 bytes.

In one instrumented empty DATA boot and restart, 17,950 of 54,027
transactions had plain data with four bytes of padding. Their payloads
totaled 13,217,416 bytes. In separate release runs against d20e92289
with 20,000 calls per sample and eight-byte replies, median worker CPU
for 16,380-byte requests fell from 9.086 to 8.572 µs (8/8 pairs).
Round-trip p50 fell from 12.42 to 12.02 µs and p99 rose from 20.19 to
20.27 µs. For 60-byte requests, worker CPU rose from 7.105 to 7.168 µs
and p50 from 10.00 to 10.02 µs (12 pairs). Guest-init was faster in
7/12 empty DATA pairs and 1/4 restarts. SystemServer CPU at completion
rose in 8/12 empty DATA pairs while its footprint fell in 11/12.
These runs do not establish a boot speedup.

## Object translation

- **Binders and handles.** `BINDER`/`WEAK_BINDER` become handles in the
  target. A new node's `BR_INCREFS` and `BR_ACQUIRE` are queued, deferred, on
  the sending thread. `HANDLE`/`WEAK_HANDLE` become the node's own
  `ptr`/`cookie` when they reach the owner, and a handle in the target
  otherwise. Each process skips the occupied prefix of positive handles
  when looking for the lowest free number. Releasing a lower handle moves
  the search back to it. Only the context manager can take handle zero.
  The driver attaches translated references to the buffer once, including
  the successful prefix on error so that freeing the buffer rolls it back.

  Across four paired boots against 99e667755, the median number of table
  entries visited by the allocation loop for the first 8,000 new handles
  fell from 2.28 million to 8,080. This excludes internal tree comparisons.
  Through screen enable, median driver lock time for `bindApplication` fell
  from 16.01 to 13.48 µs and for `addService` from 1.77 to 1.54 µs.
  Both fell in all four pairs.

- **Buffers.** `PTR` payloads are copied and their parent pointers are
  fixed up. Fixup order is validated as `binder_validate_fixup` does.
- **Fds.** `FD` and `FDA` require `ACCEPTS_FDS` on the node, or
  `TF_ACCEPT_FDS` on the call for a reply. Files are installed in the
  reader's context, as `binder_apply_fd_fixups` does. Fds from arrays are
  closed when the buffer is freed.
- **Fd transport.** The core's `File` is opaque. In-process it is a host fd.
  Through the daemon it is a fileport (`fileport_makeport` /
  `fileport_makefd`) carried in the same Mach message: SCM_RIGHTS through the
  daemon without a second channel. The receiving shim installs it at a
  pre-reserved fd number. The placeholders are unconnected sockets
  duplicated from one another, not `/dev/null`: replacing or refilling one
  then costs well under a microsecond of host kernel time, where opening
  and closing a vnode costs 30 and 7 µs on a Mac (#451). Each thread keeps
  8 of them; a transaction with
  more files stays queued, the read returns `want_fds`, and the shim reads
  again with that many (`GuestProcess::can_install`). Linux has no such
  limit, and Chrome passes its child processes a dozen or more (#256).
- **Credentials.** They come from `Credentials`, which the process registry
  supplies at open:
  - the guest-visible pid;
  - the Android uid (`sender_euid`);
  - the SELinux label, for nodes with `FLAT_BINDER_FLAG_TXN_SECURITY_CTX`,
    such as servicemanager, which reads `getCallingSid`.

  The host uid is never used. Through the daemon, the pid comes from the
  Mach audit token of the open. The uid and label are what the guest's
  syscall layer reports (`getuid`, `linux-run --seclabel`) until the
  daemon's process registry supplies them.

## Lifetimes

- **Process release** (last close or death): the daemon's end of the
  readiness socket reads EOF once every guest fd for the file is closed,
  including at process exit and in forked children. The daemon then
  releases the process, and its file port dies with it:
  - the process's nodes die;
  - each holder with a death registration gets `BR_DEAD_BINDER`;
  - callers waiting on the process's threads get `BR_DEAD_REPLY`;
  - queued transactions fail back to their senders;
  - its references are dropped, which sends `BR_RELEASE`/`BR_DECREFS` to the
    owners.
- **Death notifications** follow `binder.c`'s states: clear before death,
  clear after delivery (`DEAD_BINDER_AND_CLEAR`, completed by
  `BC_DEAD_BINDER_DONE`), and registration on an already dead node.
- **Thread exit.** `BINDER_THREAD_EXIT` sends `BR_DEAD_REPLY` to the caller
  of any transaction the thread was serving.
- **Signals.** `Driver::interrupt` ends a blocked read with `EINTR`. Guest
  signal delivery does not reach it through the daemon yet.

## A binder process on the host

`aim_binder_host::local::LocalProcess` is a binder process of the driver
inside the host process that runs it (guest-init): the native system
services of ADR 0013 (docs/system-services.md). It plays libbinder's
`ProcessState` and `IPCThreadState` over `Driver::ioctl` directly, with no
Mach hop: host threads are its binder threads (a looper, then more on
`BR_SPAWN_LOOPER`), addresses are host addresses and its receive buffer is
heap memory. It serves `Service` objects as nodes (answering
`INTERFACE_TRANSACTION` and `PING` itself), calls other nodes and serves
calls routed back to the waiting thread meanwhile, takes strong references
to handles it keeps (`BC_INCREFS`/`BC_ACQUIRE` before the buffer that
carried them is freed) and gets death notices. Parcels are libbinder's
kernel format (`aim_binder_host::parcel`): strings with length and NUL,
binders followed by their stability, the interface token and Java's
exception replies. Services opt into accepting file descriptors, except
for `DUMP_TRANSACTION`. Calls without files skip the file table on close.

Each thread queues decoded driver returns inline per process. It removes
one return before dispatch so a nested callback can use the same queue.
Only the transaction header lives in the queue. Parcel bytes stay in the
receive buffer until `BC_FREE_BUFFER`. A status reply borrows its four
bytes from the stack until the driver copies them.

In 12 alternating pairs of 20,000 synchronous native Echo calls against
fe081edfb, the median allocation count fell from 15 to 13 per call.
The test counted Rust allocator calls across the process after warmup,
including both peers and the driver. In 12 more pairs without allocation
counting, median process CPU per call fell from 4.60 to 4.42 µs, lower
in every pair. Over the first 3.45 s of eight paired boots, including
post-boot work, median CPU for the native Binder loopers fell from 4.84
to 4.76 ms while guest-init overall rose from 1,478 to 1,488 ms.

## Tracing

`Driver::start_trace` records every transaction (`TraceRecord`): sender pid
and euid, target pid, the interface token at the start of the data (AIDL's
descriptor or HIDL's interface name), code, one-way or not, and for a
synchronous call the time from the driver taking `BC_TRANSACTION` to it
taking the target's `BC_REPLY`, split at the target's read taking it,
and then the sender's read taking the reply. Through the daemon a read
takes its work when the parked read is resumed, on the daemon thread that
brought it: the target guest thread's wake counts as the target's work,
and the sender's wake comes after the last span. guest-init
`--binder-trace FILE` appends them to a file once a second; `tools/binder-trace-report.py` names the
services and methods (docs/system-services.md, "Inventory").

## Tests

`cargo test -p aim-binder-driver` runs an in-process harness
(`tests/support`). Each guest process has its own mapping and fd table, and
threads are OS threads. Commands are built and returns parsed byte by byte,
as `IPCThreadState` does.

- **`tests/servicemanager.rs`** replays the sequence read from libbinder and
  servicemanager sources and compares the BR transcript:
  - servicemanager start (`BINDER_SET_CONTEXT_MGR_EXT` with security
    contexts, `setupPolling`, epoll-driven `handlePolledCommands`);
  - `defaultServiceManager()` (PING, `BC_INCREFS 0`, `BC_ACQUIRE 0`);
  - `addService`, `getService`, a direct call, and the service's death.
- **`tests/protocol.rs`** covers:
  - reference counting end to end, and the handle-0 and context-manager
    rules;
  - write-stream errors and the ioctl surface, including freezing;
  - one-way ordering and spam detection;
  - fds and fd arrays, and scatter-gather fixups;
  - nested-call routing;
  - death states, and peer death in both directions;
  - security contexts, poll, non-blocking reads and `EINTR`.
- **`tests/latency.rs`** measures a small call and reply:
  `cargo test --release --test latency -- --nocapture`.
- **Parked reads** (`tests/protocol.rs`): a parked read resumes on work
  queued by another process, on an interrupt and on release, and the
  reissued ioctl does not redo its writes.

Across processes:

- **`cargo test -p aim-binder-host`** (`tests/transport.rs`): the daemon
  and two binder files in one host process. It covers a transaction with
  data, an fd and a security context, readiness and its drain, the reply,
  and release on the last close, seen as `BR_DEAD_BINDER`.
  `tests/latency.rs` times a small call and reply through the daemon and
  the caller's CPU time per call.
- **`cargo test -p aim-linux-abi --release --test servicemanager --
  --nocapture`** runs the pinned image and is skipped when it is absent. The
  test plays the minimum of init: property areas and the property service
  (`aim-guest-init`), `--path-map`, and the binder host in the test
  process. It checks that:
  - the original servicemanager becomes the context manager and sets
    `servicemanager.ready`;
  - `service list`, `service check` and `cmd -l` get their answers;
  - a third process (`tests/fixtures/binder_ping.c`, built with the pinned
    NDK) adds a service, a client calls it, and the service's death removes
    it from servicemanager;
  - the latencies above are printed.
