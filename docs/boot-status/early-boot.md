# Early boot and the Java framework

[Boot status](../boot-status.md)

## Early boot (2026-09-28)

Everything but the Java world and the services noted below, on an M2 Pro.

- **Result:** 40 services running after 30 s, 48 binder services
  registered with the original servicemanager, and 8,800 lines in logd.
  With selinuxfs's classes (#203) logd holds about 1,070 lines after
  44 s instead of 9,360 after 32 s: 8,390 of those were "Unknown class".
- **Boot time:** init's queue first went idle after 12.0 s, and the last
  early service started at 13.5 s. About 8 s of that are four two-second
  grace periods for waits that only excluded or absent services end:
  - vdc `checkpoint markBootAttempt` and `prepareCheckpoint` and
    `keymaster earlyBootEnded` wait for vold;
  - `keystore.module_hash.sent` waits for keystore2, which waits for
    apexd's `apexservice`.

  Without them the early boot takes about 5.5 s.

### Services

States are init's `init.svc.*` after 30 s. "Restarting" means the service
keeps exiting and init restarts it every 5 s.

| Service | State | Why |
| --- | --- | --- |
| servicemanager, hwservicemanager | running | |
| logd | running | its kernel-log listener's sources are the layer's kernel log (`/proc/kmsg`, `syslog(2)`, #207; readiness #1944), not yet seen in a boot; its audit listener's `NETLINK_AUDIT` registration and status are served (#201; rules #1952), not yet seen in a boot |
| vndservicemanager | not declared | the image has no `vndservicemanager` service |
| prng_seeder | running | |
| keystore2 | running | waits for `apexservice` (`IApexService.getActivePackages`) for the module hash (#200) |
| vendor.keymint-default | running | software KeyMint |
| vendor.gatekeeper_nonsecure | running | registers `IGatekeeper/default` at its first start: `/bootstrap-apex` declares it before `apex.all.ready` |
| gatekeeperd | running | |
| credstore, vendor.identity-default | running | |
| vendor.health-aim | running | our health HAL |
| vendor.graphics.allocator | running | our allocator HAL |
| vendor.authsecret_default, vendor.cas-default, vendor.drm-widevine-hal, vendor.power-default, vendor.power.stats-default | running | vendor APEX HALs |
| neuralnetworks_hal_service_* (3) | running | CPU sample drivers |
| system_suspend | running | no `/sys/power/suspend_stats` |
| tombstoned | running | |
| statsd | running | |
| traced, traced_probes | running | |
| hidl_memory | running | |
| media, mediametrics, mediadrm, drm | running | |
| media.swcodec, mediaextractor | running | their minijail seccomp filters are accepted but not enforced |
| cameraserver | running | no camera HAL declared |
| installd, idmap2d, incidentd, storaged | running | |
| wificond | running | NETLINK_GENERIC resolves only `nlctrl`: no `nl80211` family without a Wi-Fi driver (#265) |
| gpu | running | |
| boringssl_self_test64, boringssl_self_test64_vendor, boringssl_self_test_apex64 | exit 0 | |
| system_aconfigd_platform_init, system_aconfigd_socket_service, mainline_aconfigd_init, mainline_aconfigd_socket_service | exit 0 | |
| system_aconfigd_mainline_init | exit 1 | "aconfigd_mainline is enabled, skipping mainline init" |
| derive_sdk, derive_classpath, art_boot, logd-reinit | exit 0 | |
| update_verifier | inactive | A/B slots only. AIM has no boot slot. |
| usbd | exit 0 | no USB HAL |
| odsign | stopped after verification (SIGKILL) | its keystore key initializes (#200); odrefresh accepts the shipped system preopts after correcting the product's GC property, creates cache metadata on fresh data without dex2oat, and finds it valid on later boots; verification succeeds (#2418, #2432) |
| misctrl | exit 1 | no `/misc` partition |
| exec `recovery-refresh` | exit 254 | no pstore |
| exec `chattr +F /data/media` | exit 1 | `FS_IOC_SETFLAGS` with casefold is EOPNOTSUPP: `/data` has no casefold |
| exec `otapreopt_slot` | exit 1 | not an A/B device ("Slot property empty") |
| exec `kcmdlinectrl update-props` | exit 1 | no `/misc` partition |
| lmkd | restarting (exit 0) | no PSI or memcg (P3 replaced it; see "Memory pressure") |
| netd | restarting (SIGABRT) | `libnetd_updatable_init`: no cgroup v2 directory; then eBPF and netlink (#202, #201; P3 replaces it) |
| audioserver | restarting (SIGSEGV) | null dereference after "Found no HAL version": needs the audio HAL (P5) |
| vold | excluded | the original drives block devices, dm-crypt and fscrypt (P3 replaced it: `daemons/vold`) |
| bpfloader (netbpfload) | excluded: exit 1, then init reboots (`reboot_on_failure`) | no bpffs at `/sys/fs/bpf` (#202) |
| surfaceflinger | excluded: SIGABRT | guest-init passes no `--gpu` (#204), so RenderEngine gets `EGL_BAD_DISPLAY`; with it, RenderEngine runs on ANGLE and SurfaceFlinger aborts with "failed to get hwcomposer service" (the composer is P4) |
| zygote | excluded | ART (P2) |

A crashing native process gets its symbolized backtrace in `logcat -b crash`,
and `debuggerd -b <pid>` prints a process's stacks: debuggerd's `crash_dump64`
runs on the layer's ptrace and cross-process `/proc` (#557). tombstoned writes
the tombstone to `/data/tombstones/tombstone_NN` (an `O_TMPFILE` it names with
`linkat`, #642); its memory map names only the guest's files (#597).

### Fixed on the way

- The binder host no longer reads the argument of `BINDER_THREAD_EXIT`
  (libbinder passes 0). keystore2 crashed in the layer when a hwbinder
  thread exited.
- `/proc/self/fd` (and any synthesized `/proc` directory) has a link and
  `fstat` that match its path, so bionic's `realpath` works. prng_seeder's
  inherited-fd scan aborted.
- `/proc/mounts`, `/proc/<pid>/mounts` and `mountinfo` read the actual target
  process's registered mount owner. Source now registers native guest-init's
  host incarnation as guest PID 1, retains host identities for authentication,
  and translates public PID boundaries consistently (#1158). Separate-process
  tests cover PID inputs/outputs, init signal immunity and real Binder/Mach
  identity. Root combined verification passes ABI180/0 (seven ignored entries, three
  subprocess helpers actually run), Binder driver7/0 and host30/0,
  guest-init22/0, storage14/0 (its helper actually run), and PM805/0
  (eleven ignored). A further invalid-signal precedence regression passes.
  These source gates do not establish runtime conformance.
  A fresh official Apex CTS run remains required; the frozen original
  campaign's recorded failure is unchanged. Queued signals to native init return
  EOPNOTSUPP rather than discard siginfo; its caught ordinary signals use Darwin.
- `prctl(PR_SET_SECCOMP, SECCOMP_MODE_FILTER)` is accepted.
- A `#!` script as `linux-run`'s program runs its interpreter.
- guest-init plays apexd more closely: `apex.all.ready` is set at
  activation (libvintf reads the vendor APEXes' VINTF fragments from
  `/apex` only then, and before it from `/bootstrap-apex`, which lists the
  `vendorBootstrap` APEXes), a lazy `aidl/apexservice` start no longer
  resets `apexd.status`, and `perform_apex_config --bootstrap` loads the
  scripts of `vendorBootstrap` APEXes (the gatekeeper HAL, class
  `early_hal`). Its info-list writer includes `lastUpdateMillis`, which
  apexd fills with the APEX file's `st_mtime` in seconds despite the name;
  odrefresh asserts it for the ART APEX (#2418).
- guest-init resolves symlinks in the image relative to the guest root, as
  a GSI's `/system_ext -> /system/system_ext` needs.
- guest-init's shutdown stops services without running `onrestart`.
- selinuxfs has the classes and permissions of the image's policy and an
  `access` that allows everything, so `selinux_check_access` answers
  quietly (#203).
- `/dev/ashmem` exists (#195): audioserver's `MemoryHeapBase` no longer
  fails with "Unable to open ashmem device".
- POSIX timers, a writable `trace_marker` (#192), per-thread `comm` files
  (#198), and `/proc/<tid>`, the scheduler calls and `tgkill` for every tid.
- `/proc` lists thread-group leaders only, and a value written under
  `/proc/<pid or tid>` goes with its process or thread (#378).
  `/proc/<pid>` belongs to the process's effective ids and its `status`
  has its credentials and capabilities from the process table (#377).
  Its `schedstat` gives the main thread's file the whole process's CPU time
  and wait, the only wait Darwin counts; other threads have no such file.
  `io`, `ns/` and the kernel's memory and interrupt files, whose values the
  runtime does not have, do not exist (#3438).
  Signals from another guest process carry its namespace pid and guest
  real uid; a child stays in the table as a zombie until a parent in the
  namespace reaps it, so SIGCHLD and `waitid` report its uid (#383).
- The process table is the guest's pid namespace for every call that
  names a process, not only `/proc` (#341): `kill` (also `-1` and process
  groups), pidfds, the scheduler and priority calls and the rest reach
  guest processes only, and a Mac process is ESRCH. `getppid` and
  `/proc/<pid>/stat` give 0 for a parent outside (#364), and the authenticated
  native guest-init parent is exposed as PID 1 (#1158), and `sysinfo` counts the namespace's processes (#366). A `linux-run` started without a table (tests, a debugging
  shell) is alone in a private namespace with its descendants (#361);
  `--by-pid` joins a boot's. Signals, renicing and rescheduling another
  guest process follow the kernel's uid and capability rules (#362): an
  app gets EPERM for a system uid process, system_server's CAP_KILL and
  CAP_SYS_NICE reach apps. `prlimit` reads another guest process's limits
  under the same kind of rule (#363); setting them is EPERM.
- guest-init's wait for linkerconfig ends at `--timeout` and on SIGINT or
  SIGTERM (#196).

## Java world (P3, 2026-09-28)

The original zygote and system_server on the ART exception, on an M2 Pro.
`guest-init --run` with the derived image of `image/overlay.toml`: our Rust
apexd, vold, netd and lmkd (`daemons/`, the `daemon/*` nodes) replace
the originals (lmkd since the second part below; it kills on the Mac's
memory pressure since #277, see "Memory pressure").

- **zygote** preloads 18,367 classes in 0.31 s and forks system_server
  0.07 s after its preload ends, listening on init's `zygote` and
  `usap_pool_primary` sockets;
  its seccomp filter is accepted and not enforced.
- **system_server** runs its bootstrap and core services, then
  `startOtherServices`: PackageManager scans 245 packages and first-boot
  dexopt runs through artd and dex2oat64 (137 results), about 8 s from
  `StartPackageManagerService` to `startOtherServices`. 197 binder services
  are registered. ActivityManager is ready 15 s after the fork and starts
  SystemUI, the network stack, phone, Bluetooth, the WebView relro creator
  and the setup wizard (`top-activity`) through zygote; SystemUI's shell
  runs.
- **Memory** (host RSS, shared pages counted in each process): system_server
  about 220 MB, zygote 33 MB, surfaceflinger 32 MB, artd 39 MB; 52 guest
  processes take about 730 MB together.
- **Not reached in this first part: `sys.boot_completed`.** On the last runs the host's
  coreaudiod stopped answering (its log repeats `BeginWriteOperation:
  still waiting`; a plain host program's `AudioObjectGetPropertyData`
  hangs too), the audio HAL never registers `IConfig/default`, audioserver
  waits for it, and system_server blocks in `AudioService.<init>` until its
  watchdog kills it (#217).

### Fixed on the way

- ART (`0005`): nterp's `new-instance`/`new-array` decode the class after
  the read-barrier mark entrypoint, and `ExecuteNterpWithClinitImpl` decodes
  the declaring class. libadbconnection is rebuilt (zygote loads it).
- Mount namespaces use shared, generation-published owner journals. Fork and
  exec inherit the owner; `unshare(CLONE_NEWNS)` clones its current mount state
  and propagation settings. Shared/slave/private propagation, bind/FUSE policy,
  tmpfs, move and `umount2` retain actual ownership. Native init's live path-map
  changes update that owner, including writable data mirrors (#1158).
- `--stdio-null`: services get `/dev/null` on fds 0–2 as init gives them,
  and the layer logs to a hidden descriptor (zygote refused its
  non-allowlisted stdout).
- cgroup v2 and bpffs are areas of the path map; `bpf()` creates maps in
  shared memory and pins them, and loads programs and BTF. Single,
  non-overridable cgroup socket-create attachments now execute the loaded
  bytecode at INET/INET6 creation and return EPERM on denial (#2268).
  Replacement netd attaches the pinned create and bind4/bind6 programs after BPF readiness;
  attachment failure prevents its service publication, as in the original.
  The image's permission program reads its live map without writing it;
  program and map references survive loader FD closure and map unpinning.
  Host regressions cover actual image bytecode, UID/profile permissions,
  attachment replacement/detachment, family scope and exec'd consumers.
  Retained app-host boot artifacts show NetBpfLoad (logged to kmsg), its
  pinned create program and permission map, and cgroup2 in both mount
  namespaces. Their procfs inventory lost the source of
  path-map cgroup2/bpffs mounts and reported ordinary filesystems instead;
  netd could not discover its cgroup2 target and returned ENOENT. The inventory
  now retains the kernel mount source/type. The supplied fresh boot gets past
  discovery but fails BPF_PROG_ATTACH with EINVAL: reading the loaded program's
  uncached map opened its backing file read-only, so the shared writable
  mapping needed for its header lock failed with EACCES, hidden as EINVAL.
  The syscall owner now opens that private map reference read/write and
  preserves mapping errors. A host regression loads the real netd.o create
  section with NetBpfLoad's attributes and ELF map relocation, closes the
  loader descriptors, reopens the pin and attaches to a cgroup2 directory
  with no preexisting map mapping, then checks live socket permission changes.
  Both replacement netd's compact attrs and original BpfHandler's full attrs
  pass. Earlier tests mapped the permission map before attachment and missed
  this fresh-process path. No guest boot was rerun after this correction
  (#2268, 2026-10-29). Bind4/bind6 now execute the original image's bytecode
  before INET/INET6 host binding, returning EPERM for blocked ports. The raw
  network-order port and socket protocol populate bpf_sock_addr; raw sockets
  retain their protocol-specific bind path. Socket creation cgroup ancestry
  survives task migration, serialized fork state and receipt-based adoption.
  A bounded cache retains decoded programs by file identity while map lookups
  remain live. Host image-program regressions cover loader pin/reopen/attach,
  both families, TCP/UDP, live bitmap updates, port byte order, error ordering,
  independent hooks and replacement/detachment. Supplied app-host logs from
  this bind change report 18 failed process attachments and a separate fatal
  POSIX shutdown with ECHILD. A host regression reproduces a new bind/fork
  deadlock: bind holds the socket cgroup mutex while a cold program open
  needs descriptor lifecycle admission; fork holds that admission while
  serializing the same socket mutex. Bind now copies the retained ancestry
  before entering BPF, preserving policy without that lock inversion. Eight
  concurrent cold-bind workers and fork descriptor snapshots complete after
  the fix; the original code hits the fixture's 20-second timeout. No guest
  boot was rerun, so app-start recovery and the ECHILD cause remain unverified.
  Skb policy and map writes, other hooks and ring
  producers remain #2268;
  traffic counters retain the socket layer's existing approximation (#224).
- A forked child gets the stub islands' executable views back as views of
  writable memory (SIGILL in system_server's first JNI call).
- xattrs, with `security.selinux` from the original image (re-extract with
  the current android-image-extract, #229), from `genfscon` for bpffs and
  cgroup2, or `unlabeled`; `stat` reports an image file's original owner
  and mode. installd's restorecon and the tethering module's
  `verifyClatPerms` need them.
- `init_user0` calls `IVold.initUser0` over Binder. Vold prepares `/data/data`
  and user 0's storage. `/data/user/0` was a symlink to `/data/data` (#221);
  it is now a path-map bind (see #234 under "Open").
- Fork is a freshly spawned linux-run that takes over a copy-on-write
  snapshot of the guest memory and the layer's state (`docs/fork.md`): a
  Darwin `fork()` child cannot reach XPC services, so apps could not
  compile shaders (#233), and it needed the layer's locks held across the
  fork (artd's dex2oat child hung on fs-attrs) and `__objc_fork_ok` (zygote
  children died of SIGKILL when two threads met in an Objective-C
  `+initialize`). A thread with its own file table runs as a process
  (#228; the debuggerd pseudothread closed every fd of system_server).
- Binder: a zero-length user copy succeeds (a restarted
  `BINDER_WRITE_READ` failed with EFAULT, and libbinder aborted).
- An empty `SCM_RIGHTS` passes nothing; PF_KEY sockets open (NetworkStats'
  `synchronizeKernelRCU`); `setpriority` honors `RLIMIT_NICE`; fwmarkd
  listens; the GNSS HAL answers UNSUPPORTED for its nullable extensions.
