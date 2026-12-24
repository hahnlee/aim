# AIM boot flow

This is the source of truth for the default Android 16 boot graph. Start
here to find who starts work, who waits and what proves completion.
[Boot status](boot-status.md) records the latest result and
[timing studies](boot-status/timeline.md) keep measurements.

Keep the stage IDs stable. When a change moves, removes or parallelizes
work, update the affected edge, owner and evidence in this file in the
same change. Delete obsolete paths. For a conditional path, retain its
condition until both the producer and its last consumer are gone.

Solid arrows show calls or required ordering within a path. Dotted arrows
show observations or side work. Sibling paths can overlap. The diagrams
group repeated calls and show the main dependencies of a successful boot.

```mermaid
flowchart TD
    H["H · aimctl resident"] --> P["P · guest-init preparation"]
    H --> D["Display server"]
    D --> B["Binder host and GPU setup"]
    P --> B
    P --> A["DATA attachment"]
    B --> I["I · init actions and services"]
    A --> F["F · filesystem and APEX setup"]
    I --> F
    F --> V["V · BPF and ART verification gates"]
    V --> Z["Z · Zygote forks system_server"]
    Z --> S["S · SystemServer and user startup"]
    I -.-> N["Native services and SurfaceFlinger"]
    N -.-> S
    S --> C["C · sys.boot_completed=1"]
    C -.-> U["Post-boot actions and user state"]
```

## H and P · Host and guest preparation

[aimctl main](../crates/aimctl/src/main.rs) dispatches to
[resident](../crates/aimctl/src/resident.rs). Device and per-app windows
share this boot. The headless guest-init runner enters at P with its own
launch configuration.

```mermaid
flowchart TD
    Start["aimctl start"] --> Run["run · lock DATA and publish state"]
    Run --> Sup["supervise"]
    Sup --> G["guest-init · Boot::prepare"]
    Sup --> Display["start_display"]
    G --> Disk["DataMount::start_with_sku"]
    G --> Density["CoreGraphics display density"]
    G --> SKU["Sensor and camera SKU discovery when needed"]
    G --> Layout["Runtime layout and property areas"]
    Layout --> Inputs["Read APEX manifests and Mac settings"]
    SKU --> Props
    Density --> Props["Publish initial properties"]
    Inputs --> Props
    Props --> SpawnGPU["Spawn GPU daemon"]
    SpawnGPU --> RC["Publish APEX list and load init scripts"]
    RC --> Owners["Process admission and PTY owners"]
    Owners --> Wait["wait_for_display"]
    Display --> Wait
    Wait --> Host["Binder host and native services"]
    SpawnGPU --> GPU["Collect GPU daemon handshake"]
    Host --> GPU
    GPU --> Prep["DataMount::prepare"]
    Disk --> Prep
    Prep --> Ready["prepared"]
    G -.-> CLI["Guest PID and path map visible to start"]
```

* **H** — The caller can return once the resident exposes the guest and
  path map. Android services may still be starting. The guest-init trace
  excludes earlier CLI work.
* **P** — [Boot::prepare](../crates/aim-guest-init/src/boot.rs) starts
  DATA attachment in parallel with layout, properties and service setup.
  The edge into [DataMount::prepare](../crates/aim-guest-init/src/mount.rs) passes the attachment handle. With
  an unconditional init mount, the filesystem action can collect the
  result later. Otherwise preparation waits before services start.
  `APEX list written` describes host preparation. Guest activation follows
  at F. The `prepare` lane measures intervals between marks, so
  `display server up` and `GPU daemon ready` include only the remaining
  wait at each point.

On native reboot, guest-init execs its replacement with the same PID.
The watcher observes NOTE_EXEC, retires old namespace members and releases
the lock before the replacement sweeps the runtime. A standalone Linux
init watcher observes only NOTE_EXIT.

## I and F · Init, service launch and storage

[Boot::run](../crates/aim-guest-init/src/boot.rs) drives the action queue.
The [executor](../crates/aim-guest-init/src/executor.rs) applies commands,
the [supervisor](../crates/aim-guest-init/src/supervisor.rs) tracks children
and [HostLauncher::launch](../crates/aim-guest-init/src/launch.rs) starts
processes with their assigned namespace and credentials.

```mermaid
flowchart TD
    Early["early-init, init, late-init"] --> Queue["Queue matching rc actions"]
    Queue --> Cmd["Execute one command"]
    Cmd --> FS["Filesystem or property operation"]
    Cmd --> Launch["Service start or exec"]
    Launch --> Stack["linux-run · load ELF and build initial stack"]
    Stack --> Record["Share argv and environment pages with the process record"]
    Record --> Guest["Enter original Android executable"]
    Launch --> Native["Image-selected native executable"]
    Guest -.-> Events["Property requests and child changes"]
    Native -.-> Events
    FS -.-> Events
    Events --> Pump["handle_event, poll_processes, pump_outbox"]
    Pump --> Queue
    Cmd --> Gate["wait_for_prop or blocking exec"]
    Pump --> Resume["Condition met or exec finished"]
    Gate --> Resume
    Resume --> Cmd
```

**I** — Early work includes logd, cgroups, lmkd, servicemanager and
hwservicemanager. When servicemanager publishes readiness,
`Boot::handle_set_request` calls `register_native_services` and
`start_status_bar`. This is separate from creating the Binder host at P.
A blocked action can still receive property and exit events. A
`[late-init] trigger` records queue insertion. Use the command's own
bracketed action name to locate execution.

**F** — Follow `early-fs`, `fs`, `post-fs`, `late-fs` and `post-fs-data`.
The filesystem path brings up DATA and vold. Watch keystore2 and apexd
alongside it. The post-data actions wait for `apexd.status=activated`,
`keystore.module_hash.sent=true` and the end of
`system_aconfigd_mainline_init`. The later `apexd.status=ready` can
trigger more actions. Check [image replacements](../image/overlay.toml)
when identifying the executable behind an rc service name.

The `IVold.User0` transaction ends before [template placement](../crates/aim-guest-init/src/mount.rs).
The corresponding init wait includes placement. With a matching parser
cache and existing system directories, one worker merges `data/system`
while init merges its siblings. Both finish before init resumes.

## V and Z · Gates before SystemServer

```mermaid
flowchart TD
    Post["post-fs-data"] --> Loader["Start bpfloader"]
    Loader --> Maps["BPF programs loaded and loader stopped"]
    Loader --> Art["Continue init · wait for mainline_aconfigd_init, derive_sdk and art_boot to stop"]
    Art --> Sign["Start odsign"]
    Sign --> Key["odsign.key.done=1"]
    Sign --> Verify["odsign.verification.done=1"]
    Key --> Load["load-bpf-programs checks"]
    Maps --> Load
    Load --> Net["bpf-progs-loaded · start netd"]
    Net --> ZStart["zygote-start checks"]
    Verify --> ZStart
    ZStart --> Zygote["Start statsd and Zygote"]
    Zygote --> Fork["ZygoteInit.forkSystemServer"]
    Fork --> Java["SystemServer.main"]
```

**V** — The load action checks both `bpf.progs_loaded=1` and
`init.svc.bpfloader=stopped`. The loader can run alongside later
post-data commands and odsign. Check `odsign.verification.success`
separately from completion. A satisfied wait costs little even if its
producer ran for a long time. Attribute delay from arrival at the gate
until the last required event, without adding overlapping service times.

**Z** — `init.svc.zygote=running` records service state. ART startup and
preload precede the [native fork](../crates/aim-linux-abi/src/sys/fork/native.rs).
The child publishes `sys.system_server.start_count` after entering
SystemServer. Neither property timestamps the fork itself. Init continues
through firmware, early-boot and boot actions while Android starts
SurfaceFlinger, installd and other services. Later app forks reuse Zygote.

### What the image changes in init's order

The derived `init.rc`, `otapreopt.rc` and their neighbours differ from the
original (`image/overlay.toml` gives each reason) so that independent work
runs side by side:

- `aim_vold`, `installkey` and `init_user0` call the original vold over
  Binder as PID 1 instead of starting `vdc`; an encryption failure still
  enters recovery.
- After APEX configuration the system aconfigd oneshot checks the flag
  configuration. The mainline oneshot follows it, beside `derive_sdk`. vold
  prepares user 0 only after `/data/media` is relabeled and casefolded
  (#529, #3231).
- `derive_classpath`, `art_boot` and then odsign run beside all of this:
  odsign reads nothing the flag writers, SDK derivation, media setup or vold
  produce. Its key still precedes keystore's boot level.
- The BPF loader starts once KeyMint has the module info and the APEX
  override is installed. netd waits for its programs and its exit.
- The Conscrypt self-test is a oneshot beside the rest; the APEX-ready
  trigger waits for it, and `reboot_on_failure` is kept.
- The A/B mover and verifier run only with a boot slot, which AIM has not.

## S · Framework and user startup

The original Java SystemServer owns the framework sequence and
PackageManagerService (PMS). See [service ownership](adr/0013-native-system-services.md)
and [framework surfaces](adr/0014-in-process-framework-surfaces.md).
The diagram expands selected synchronous dependencies within the phases.

```mermaid
flowchart TD
    Main["SystemServer.main → run"] --> Boot["startBootstrapServices"]
    Boot --> PM["PackageManagerService.main · scan and reconcile packages"]
    PM --> Core["startCoreServices"]
    Core --> Other["startOtherServices"]
    Other --> AM["ActivityManagerService.systemReady and callbacks"]
    AM --> Net["NetworkPolicyManagerService.systemReady"]
    Net --> Data["PMS.waitForAppDataPrepared"]
    PM -.-> Reconcile["Deferred reconcileAppsData"]
    Reconcile --> Data
    AM -.-> Prep["WebViewFactoryPreparation"]
    Data --> Phase["PhaseThirdPartyAppsCanStart · join WebView preparation"]
    Prep --> Phase
    Phase --> User["User 0 startup · RoleService"]
    User --> Hash{"Stored package state matches?"}
    Hash -->|yes| Return["Role callback returns"]
    Hash -->|no| Grant["Grant default roles via RoleControllerService"]
    Grant --> Return
    AM -.-> Conn["ConnectivityService readiness"]
    Conn --> Monitor["PermissionMonitor.startMonitoring · BPF maps"]
    Other -.-> WM["WindowManager and display readiness"]
    WM -.-> Exit["service.bootanim.exit=1"]
```

* **Packages and roles** — PMS workers parse packages. During user startup,
  `RoleServicePlatformHelperImpl.computePackageStateHash` includes component
  state. A repeat boot may still need grants. In traced waits the role
  controller signalled an event, the foreground looper returned from
  `epoll_pwait`, read eight bytes and woke the waiting main thread via
  futex. Correlate thread IDs, descriptors and wakeups before attributing
  a wait to this branch.
* **Third-party startup** — [SystemServer](https://android.googlesource.com/platform/frameworks/base/+/android-16.0.0_r1/services/java/com/android/server/SystemServer.java#3348)
  waits for app data before logging `PhaseThirdPartyAppsCanStart`. In eight
  fresh boots, deferred reconciliation of 260 packages finished in the same
  logged millisecond as this marker every time. The first phase 600 callback
  followed within 1 ms. WebViewLoader can still be running at that point.
* **App data** — During package setup, SystemServer calls
  `IInstalld.createAppDataBatched` (transaction 5 on the pinned interface).
  Match the caller PID and main TID to the target PID and TID in the
  Binder trace. Other threads submit separate batches. On the target,
  [mkdirat, fchmodat and fchownat](../crates/aim-linux-abi/src/sys/fsops.rs)
  create directories and set [inode metadata](../crates/aim-linux-abi/src/sys/attrs.rs).
  After mkdirat, `mkdir_parent` checks that the guest parent maps to
  the host parent and reads its current directory metadata. On mismatch
  or failed validation, `created_with` walks the parent again before
  inheriting group and encryption policy. Existing directories mainly
  require stat checks. For `newfstatat`, [resolve_for_stat](../crates/aim-linux-abi/src/vfs.rs)
  checks directory search access and follows links. The last eligible
  stat feeds [stat_resolved_known](../crates/aim-linux-abi/src/sys/fs.rs)
  before applying guest ownership and mode.
* **Connectivity** — SystemServer waits for the connectivity worker to
  finish permission monitoring setup. Its BPF map updates are distinct
  from the program loader at V. [Worker measurements](boot-status/timeline.md)
  describe both this wait and the role path.
* **NetworkStack started twice** — Events can show two `am_proc_start` for
  `com.android.networkstack.process` and an `am_drop_process` for the first
  (#3261). This is a race in Android's
  [ActivityManagerService.systemReady](https://android.googlesource.com/platform/frameworks/base/+/android-16.0.0_r1/services/core/java/com/android/server/am/ActivityManagerService.java#9075).
  Its callback binds the NetworkStack service, which starts the process, and
  `startPersistentApps` then starts every persistent app that has not
  attached yet. `ProcessList.startProcessLocked` forgets the first pid, so
  that child is dropped and killed when it attaches. In 12 restart boots the
  child needed 13 to 17 ms to attach and the second start came after 16 to
  37 ms, so either can win. One working process remains, and the image is
  not changed for it.
* **Shared lock held by a killed process** — A boot could stop here with
  SystemServer, Zygote and children of init spinning (#3425). The
  [cgroup control table](../crates/aim-storage/src/kernfs/table.rs) is locked
  in shared memory, and a waiter judged the holder by `kill(pid, 0)`, which
  succeeds on a Darwin zombie. A process killed while it held the lock kept
  it until its parent reaped it, and a parent waiting for the same lock never
  did. Android kills processes in this phase, the dropped NetworkStack among
  them. These locks are now a
  [ProcessLock](../crates/aim-storage/src/kernfs/inode_lock.rs), which takes
  a zombie and a reused pid for gone (#3427); a new shared lock must be one
  too. Killing children that write `cgroup.procs` while their parent writes
  it stopped the guest after 26 rounds before that change, and not in 600
  with it.
* **Display** — The host listener, GPU handshake, SurfaceFlinger startup,
  boot animation exit and first presented app frame have different owners.
  Measure presentation separately. A sysctl write such as
  `sys.sysctl.extra_free_kbytes` alone identifies no framework phase.

## Shared native calls across I–S

Follow the [Linux ABI dispatch](../crates/aim-linux-abi/src/sys/mod.rs)
from the calling thread. These paths recur across services.

| Guest operation | Native path | Evidence to correlate |
| --- | --- | --- |
| Binder ioctl | [BinderFile::ioctl_reserving](../crates/aim-binder-host/src/client.rs) → Mach request → [Worker::call and Call::run](../crates/aim-binder-host/src/server.rs) → driver dispatch or park → answer | Caller, transaction, server thread and reply |
| Ashmem ioctl | [ashmem::ioctl](../crates/aim-linux-abi/src/sys/ashmem.rs) → pin using the mapping from [Region::from_stat and Region::access](../crates/aim-ashmem/src/lib.rs) | Request code, region size and pin range |
| File access | [Filesystem dispatch](../crates/aim-linux-abi/src/sys/fs.rs) → [open_mount](../crates/aim-linux-abi/src/vfs.rs) for ordinary opens → FUSE, kernel filesystem or host file | Descriptor kind, bytes, host I/O and CPU |
| Private executable mmap requiring a copy | [mmap_kernel → populate](../crates/aim-linux-abi/src/sys/mem.rs) → [VerifiedSource::fill_mapping](../crates/aim-linux-abi/src/sys/verified_source.rs) → rewrite → final protections | File range, anonymous tail and process footprint |
| POSIX record locks | [Client::lock](../crates/aim-linux-abi/src/sys/posix_locks.rs) → [shared lock table](../crates/aim-storage/src/kernfs/record_lock.rs), and Darwin fcntl for an open file description's | Command, lock type, owner and cancellation |
| Looper wait | [epoll_pwait](../crates/aim-linux-abi/src/sys/epoll.rs) → host kevent → event read → callback | Ready descriptor and producer timestamp |
| ART synchronization | [membarrier](../crates/aim-linux-abi/src/sys/mem.rs) → peer synchronization | Barrier mode and running versus parked peers |

A sleeping thread contributes elapsed time while another thread may be
doing the necessary work. Follow the producer before optimizing the wait.
[Native measurements](boot-status/performance.md) cover the fast paths.

## C · Completion, use and shutdown

1. Use the first **set** of `sys.boot_completed=1` as the guest boot
   endpoint. The init idle row and the actions triggered by that property
   can contain the same text. A resident keeps serving requests.
2. Inspect `[sys.boot_completed=1]` actions, `dev.bootcomplete=1` and
   `sys.user.0.ce_available=true` independently. User storage availability,
   app launch and first frame need their own evidence.
3. On [resident stop](aimctl.md#the-resident-guest), aimctl requests a PMS
   flush of user 0 restrictions before stopping guest-init. Guest-init
   stops services. With detach handed off, the resident reaps the guest
   and verifies DATA detach. The persisted package state affects S on
   the next boot.

For a reproducible check, use [disposable DATA](boot-status.md#how-to-reproduce)
and run `tools/boot-trace.py "$data"` before the next boot. Compare the
[trace lanes](boot-status/running.md#boot-trace) with the same image and
launch mode. A missing marker leaves the interval unknown. Confirm a
removed edge in the owner code and the relevant rc or property consumer
before deleting it from this map.
