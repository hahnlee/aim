# ADR 0012: Original Android userspace on a Linux syscall layer

Status: accepted. ADR 0013 moves system services to native
implementations. This ADR still governs the app process and every original
not yet replaced. ADR 0014 allows framework classes in the app process to be
replaced by natively backed ones.

## Context

The first runtime reached Android apps by rebuilding and reimplementing
Android for Darwin: patched Mach-O builds of ART, HWUI and libbinder,
facades for the bionic ABI, hand-written Binder endpoints that mimicked AOSP
owners through reflection, and platform libraries resolved by name inside
the loader. Every Android release had to be re-fitted to those patches, and
the original services could not run on top of them. It was deleted on
2026-09-28 (git history keeps it).

There is no VM: Android runs as ordinary processes on the Darwin kernel.

## Decision

Run the pinned Android userspace **unmodified**, the way Wine runs Windows
programs, and implement only what lies below it.

1. **Guest world, all arm64 ELF.**
   - The pinned image with the exceptions below, including `linker64`, bionic, ART
     (rebuilt, below), framework and services,
     SurfaceFlinger, inputflinger, audioserver, servicemanager and apps.
   - They are loaded by the original Android dynamic linker, with the image's
     linker configuration. The runtime has no by-name special cases.
2. **Boundary 1: Linux syscalls.** Linux syscalls are a stable, documented
   ABI; Windows syscalls are not, which is why Wine stops at ntdll.
   - `svc #0` in guest code is redirected at load time to an in-process
     syscall layer on the host.
   - That layer implements Linux semantics on Darwin: files and the device
     view (`/proc`, `/sys`, `/dev`, path mapping), memory (including ART's
     dual-mapped JIT cache), threads (`clone`, futex over `__ulock`), signals
     with Linux contexts, sockets, and the binder driver.
3. **Boundary 2: host-call.** A narrow, versioned C ABI through which guest
   components reach host implementations.
   - **HALs** follow Wine's `.drv` pattern. A guest ELF service (Rust,
     `aarch64-linux-android`, the original Rust AIDL backend over the original
     `libbinder_ndk`) is started from `/vendor/bin/hw` like any vendor HAL. It
     calls a host-side implementation (Rust) over host-call, which uses
     CoreAudio, Metal, AppKit and IOKit.
   - The composer is a guest HAL like the others. Its host module talks to a display server process,
     `aim-display`, which owns the macOS window, because AppKit needs a
     main thread and `linux-run` gives that to the guest
     ([composer.md](../composer.md)).
4. **Exceptions, kept minimal and explicit.** Where the original cannot run
   as-is, we patch or rebuild it from AOSP source with the smallest
   maintainable change, and list it as a `replace` in the overlay manifest.
   Reflection-style bypasses are never an option.
   - **Runtime APEX libc:** Native and Java callers share bionic's
     [realpath query](https://github.com/hahnlee/aim/issues/3196). The
     [Mac build](../build.md#arm64-bionic) produces an arm64 Android ELF.
     The VFS can confirm an already canonical path on the immutable image
     in one host call. For every other result, including an unavailable
     module, bionic runs its original descriptor walk. `get_nprocs_conf` and
     `get_nprocs` can [query their sysfs CPU counts](../host-call.md#cpu-topology)
     directly, falling back to the original file parser. The linker,
     bootstrap libc and libopenjdk stay original. The NDK archive shares
     private interfaces with Android 16 dynamic startup code, so matching
     the public ABI and booting alone cannot establish
     [compatibility](https://github.com/hahnlee/aim/issues/3197).
   - **ART:** macOS arm64 cannot map anything below 4 GiB (a fixed
     `__PAGEZERO`), but ART stores managed references as absolute 32-bit
     addresses. `libart` (with its compiler and dex2oat) is therefore built
     from AOSP source with the base-relative compressed-reference patches, as
     Android ELF. The copying collector batches adjacent free regions in
     one discard per run under its region lock, preserving the release
     policy and ranges. The regenerated primary boot image uses `speed` to compile
     more framework code ahead of time, keeping the original profiles for
     image layout. Mainline extensions retain `verify`. The patch series, its
     build and the boot image plan are in `docs/art-exception-patches.md`.
     An oat file with code is valid only for the boot image and runtime it
     was compiled against, so ART rejects the code of the image's other
     compiled oat files too (29 of 168: the system_server class path,
     `org.apache.http.legacy` and six `speed` apps); the `oat` node
     uses each original header except for the services.jar filter
     (`speed` for full AOT coverage). It writes an
     overlay manifest `image/overlay.toml` includes. The 28 `verify` apps
     that ship a profile in their APK are compiled with it
     (`speed-profile`), as a device vendor may preopt them, instead of
     waiting for background dexopt; the APKs are unchanged. The other
     `verify` ones stay: their vdex is used as it is. The runtime still differs from the
     original's in one respect: without userfaultfd it uses the copying
     collector with read barriers instead of CMC, so ART also opens no
     original odex (#442). The derived product's `product/etc/build.prop`
     therefore sets `ro.dalvik.vm.enable_uffd_gc=false`, matching that collector
     configuration so odrefresh can validate the system preopts (#2432).
     The `product-properties` node generates this explicit replacement from
     the pinned original, changing only that property and rejecting input drift.
   - **SystemServer (ADR 0013):** `services.jar` without the start of each
     service a native implementation replaces (`image/native-services`):
     that one call's instructions become `nop`s in place, checked
     symbolically at build time, and its oat files are compiled again for
     the edited jar (ADR 0013, "Steps").

5. **Derived system image.** The original archive plus a checked-in overlay
   manifest (additions, and explicitly listed replacements and removals)
   with its own identity. The original's identity is the archive's sha256,
   recorded beside the tree when it is extracted.
   - **Case-sensitive disk images** ([storage.md](../storage.md)).
     Android's filesystems are case-sensitive and the Mac's is not: an
     extraction onto the host lost 7 files of the pinned image that differ
     from others only in case. The original is extracted into a
     case-sensitive APFS volume, which becomes an uncompressed read-only
     disk image (4.7 GB for the 3.8 GB tree and its translations); the
     derived image is that image with the overlay in a shadow file. The
     guest's writable data is a sparse case-sensitive image per data
     directory. All are attached hidden by the user, without admin rights.
     The system image is a local build artefact, never distributed.
   - Our HALs, the vintf manifest and the GPU libraries live in `/vendor`,
     as a device vendor's would.
   - **GPU drivers:** additions, not replacements. The original `libEGL`
     and `libvulkan` loaders stay; they load the device's drivers, which
     are ours: `/vendor/lib64/egl/libGLES_aim.so` and
     `/vendor/lib64/hw/vulkan.aim.so`, guest ELF thunks generated from the
     Khronos registry that forward EGL/GLES to ANGLE and Vulkan to the
     pinned MoltenVK release on the host over host-call
     (`docs/gles-driver.md`, `docs/vulkan-driver.md`).
   - The Vulkan driver hands MoltenVK's dispatchable handles to the loader
     unwrapped: they already begin with the loader word and magic the
     loader expects. What Android adds to Vulkan is the driver's own:
     `VK_ANDROID_native_buffer` under the loader's swapchain,
     AHardwareBuffer memory (YUV buffers through external formats) and
     sync-fd semaphores on the GPU, with graphics buffers imported into
     Metal without a copy. MoltenVK's alike queue families (one queue
     each) are presented as one family with all their queues, as HWUI
     asks for two queues of one family.
   - The emulator's vendor HALs talk to QEMU or fake hardware. The overlay
     removes their `.rc` and vintf fragments where we replace them or where
     the Mac lacks the hardware. Hardware the device does not have is then
     not declared, so the original services take their no-HAL paths.
   - A command lists what the derived image adds to, replaces in or removes
     from the original, each with its reason.
6. **init.** guest-init plays init, driven only by the original inputs:
   - it runs the `.rc` services with their sockets, users and restarts;
   - it writes the property areas in bionic's format and serves `setprop` on
     the original socket protocol;
   - APEXes are pre-flattened into the derived image;
   - SELinux is permissive.

   The original init may replace it later.
7. **Cross-process kernel state.** guest-init holds it, as wineserver does:
   the binder driver core, the process table and uids.

8. **Ahead-of-time translation cache (after Rosetta 2).** Darwin owns x18
   and TPIDR_EL0 and does not honour Linux `svc #0`. The few instructions that
   depend on them are rewritten once per original file, never in the image:
   - `svc #0` becomes a branch into the syscall layer;
   - `mrs`/`msr tpidr_el0` access a per-thread slot;
   - shadow-call-stack push/pop keep their protection through a per-thread
     shadow-stack pointer held in memory, not in x18.

   Translated copies live in a cache keyed by the original file's sha256 and
   the translator version. The system image carries the cache of its own
   files, indexed by path within the image (decision 5); linux-run looks
   there first, then in the user's cache, and rewrites at load time only
   what neither has. The loader maps them file-backed, so pages are
   shared across processes, no code is patched while threads run, and
   code/data identification can use section and symbol information. Only code
   without a cache entry is rewritten when it is mapped: code created at run
   time (an app's own JIT), libraries inside APKs, and 4 KiB-aligned ELF files.

   Translation ABI:
   - **Stubs:** each translated file gets one extra R+X PT_LOAD appended
     after its last segment. It holds the moved program header table and all
     stubs, so the original linker64 reserves and maps them itself.
   - **Host state:** stubs reach it only through Darwin TSD keys 764–767, use
     `b` (never `bl`) and never touch x18.
   - **CTR_EL0:** reads return a fixed value (64-byte lines, IDC/DIC clear).
   - **What the guest sees:** `fstat` reports the translated file's size and
     inode.
   - **Integrity hashes:** files carrying a BoringSSL FIPS module get their
     integrity hash re-injected, as BoringSSL's build does (found by its
     `BORINGSSL_bcm_*` marker symbols; load-time rewriting does the same in
     memory).
   - **Measured on the full image:** 1,721 ELF files translate in 8.2 s
     (520 MiB cache). With a warm cache, starting `linker64 linkerconfig`
     takes 7.8 ms against 12.2 ms with load-time patching. Text pages are
     shared across processes (same vnode and VM object).

Performance changes to guest code require an explicit overlay exception.
A gap is closed in the syscall layer, the binder driver, a HAL or the graphics
libraries. The goal is running Android apps with the least code of our own.

## Consequences

- Upgrading Android becomes mostly a new image pin. What must track Linux is
  the syscall layer; what must track the vendor interfaces is the HALs.
- The design of each part is in its guide: [binder](../binder-driver.md),
  [host-call](../host-call.md), [ART](../art-exception-patches.md),
  [fork](../fork.md), [composer](../composer.md) and
  [init](../guest-init-contract.md). [Boot status](../boot-status.md) has
  the measurements.

## Platform probes

What Darwin does with the state Linux programs rely on, measured before the
syscall layer was written, and how the layer answers it.

- **x18:** Darwin zeroes x18 on every syscall, yield and signal, and on about
  1% of preemptions. `tools/android-image-extract scan-x18` finds no
  shadow-call-stack code in the linker, bionic, ART, the framework's native
  libraries or the boot image. The few x18 instructions there (bionic's SCS
  bookkeeping and register-context save/restore) never rely on its value
  persisting. The binaries built with SCS (the Bluetooth JNI among them) run
  because the translation keeps their shadow stack in memory (decision 8).
  A few app libraries use x18 as an ordinary register, which is an
  app-compatibility risk. The guest does not advertise SME, so libc's SME
  helper never holds a value in x18.
- **Executables linked below 4 GiB:** a non-relocatable `ET_EXEC` lives at
  its link address, and linux-run's `__PAGEZERO` covers 0 to 4 GiB (arm64
  macOS kills an executable with a smaller one at exec), so one linked there
  cannot run; the loader says so (#340). The pinned image has one,
  `snapuserd` (Virtual A/B snapshot merges, which AIM does not run); the
  NDK's `-static` links at 0x200000. Bionic has no static-pie startup (only
  the linker relocates itself), so a `-static-pie` program fails as it does
  on a device.
- **TPIDR_EL0 (bionic's thread pointer):** not preserved. Darwin writes a
  per-CPU value there on context switch. At load time, alongside `svc #0`,
  `mrs`/`msr tpidr_el0` are rewritten to load and store a per-thread slot:
  0.9 ns against 0.3 ns native.
- **Syscall redirection:** each `svc #0` becomes a `b` to a per-site stub
  within ±128 MiB. x30 is kept, as Linux does, and x18 is never used. A `brk`
  plus SIGTRAP path covers sites out of range. With the translation cache,
  simple calls (getpid, read, write and similar) take a lean path of about
  3 ns. Calls that run host code keep the full save, at about 21 ns.
- **clone:** a Darwin pthread with a small host stack resumes the
  guest frame; SETTLS, PARENT_SETTID and CHILD_CLEARTID work. The time until
  the child runs is 12 µs at p50, against 13 µs for `pthread_create`. The
  layer defers bionic's stack-teardown `munmap`.
- **futex:** an in-process waiter table for private futexes,
  covering bitsets, requeue and exact counts, with kqueue timeouts that have
  no leeway. A non-private op on MAP_SHARED memory uses a table that all
  processes share, keyed by backing object and offset. Its waiters sleep on
  words of their own: `__ulock_wake` on the futex word cannot tell how many
  it woke, or choose by bitset.
- **Signals:** Linux frames are built for guest handlers, and
  faults are classified through the VM map to give exact SIGSEGV/SIGBUS codes
  and addresses. `rt_sigreturn` goes through a trap. A fault round trip costs
  5.3 µs.
- **JIT dual mapping:** a named memory entry is mapped RW and RX
  under the hardened runtime with `allow-unsigned-executable-memory`. `mrs
  ctr_el0` traps and is emulated; the guest must not see HWCAP_CPUID.
- **Syscall cost:** a lean integer-only path costs about 3–4 ns. The full
  save is only for clone, signals and sigreturn.
- **16 KiB pages:** match a Linux 16K kernel. Large reservations are cheap.
  Nothing maps below 4 GiB, hence the ART exception above.

## Appendix: what we implement, and where

Only components bound to Linux kernel features or hardware are replaced, and
only at a stable, versioned interface. Everything else stays original.

### Replaced native daemons (exceptions at stable AIDL)

| Daemon | Boundary | Why |
| --- | --- | --- |
| netd | `INetd` | iptables, policy routing and eBPF; ours sets interfaces through the layer's ioctls and rtnetlink and keeps networks and routes as bookkeeping (host sockets carry the traffic). The device has one Ethernet network, `eth0`, standing for the Mac's network; Wi-Fi is stage 2 (docs/network.md, #265) |
| vold | `IVold` | mounts, loop devices, fscrypt and dm-crypt; ours mounts FUSE the way vold does and hands the fd to the original MediaProvider, and keeps FsCrypt.cpp's file-based encryption keys (stored as KeyStorage.cpp stores them, sealed by keystore2's KeyMint, installed through the syscall layer's fscrypt ioctls; ADR 0016) |
| lmkd | lmkd socket | PSI and memcg, which Darwin does not report. The guest reports the Mac's whole RAM, so ours kills on the Mac's memory pressure instead: the host-call module `memory` wakes it on each change of the Mac's level and reports free memory (docs/host-call.md). It keeps the original's protocol (ActivityManager waits on the socket under its lock, so an absent lmkd stalls it) and kill order: warn kills processes that have been cached for 10 s (oom_score_adj >= 900; ActivityManager calls a starting app cached while the activity before it pauses, #322), critical down to perceptible (>= 200), ActivityManager's minfree levels deeper when free memory runs out; the highest oom_score_adj first, one kill per second while the pressure lasts, reported with `LMK_PROCKILL` and `LMK_STAT_KILL_OCCURRED` (#277) |
| apexd | `IApexService` | loop devices and dm-verity; the image is pre-flattened, so ours only reports the active packages (keystore2's module hash, PackageManager) and sets `apexd.status` |

The replacements are Rust (`daemons/`), built against the image's
libbinder_ndk from the AIDL at the pinned tag (the `daemon/*` nodes of
`cargo aim`, docs/build.md).
IVold is an unstable interface: its methods that take a raw
`FileDescriptor` are refused until the Rust backend can express one.

### Added system daemon: the task bridge (window mode)

`aim-windows` (`daemons/windows`, `/system_ext/bin/aim-windows`) is an
addition, not a replacement: in window mode it reports the default
display's freeform tasks to the display server, so each is a macOS window,
and carries out what the windows ask (move and resize, focus, close,
launch). It is a client of the platform's own binder interfaces
(`IActivityTaskManager`, `IWindowManager`) and implements the platform's
`ITaskStackListener`; these Java AIDL interfaces have no NDK backend, so
the few transactions are hand-written with the pinned AIDL's codes and
parcel layouts. Freeform windowing is enabled the way a device vendor
enables it, with the `android.software.freeform_window_management`
feature. No framework code is patched, and no APK is added
([windows.md](../windows.md)).

### Added system tool: the keyboard's layout

`aim-keyboard` (`daemons/keyboard`, `/system_ext/bin/aim-keyboard`) is an
addition too: init runs it with the Mac's keyboard layout, and it sets
that InputDevices layout as the built-in keyboard's layout override,
through one hand-written `IInputManager` transaction (the pinned AIDL's
code), as a device vendor's settings component would. Android's
`KeyboardLayoutManager` still picks and applies the layout; nothing in the
framework is patched ([input.md](../input.md), "Layouts").

### Native logging

The vendor/build.prop replacement selects `ro.vendor.aim.logd=native`
for full AIM boots. Init passes the original logd.rc sockets to aim-logd
and excludes only the logd service. Android's logd-reinit still runs.
This reduces CPU spent processing logs. Template generation keeps its
existing service selection. Use `--android-logd` for Android's
original access policy, audit inputs, pruning and statistics.
See [limitations and measurements](../boot-status/logging.md#native-logging)
and [#3110](https://github.com/hahnlee/aim/issues/3110).

### Kept original on the syscall layer

servicemanager, installd, zygote/app_process (see [guest fork](../fork.md)),
SurfaceFlinger,
inputflinger, audioserver, cameraserver, MediaProvider and DnsResolver.

- **Scoped storage:** the original MediaProvider FUSE daemon serves
  `/storage/emulated`. `/dev/fuse` is implemented in the syscall layer, since
  FUSE is a documented kernel protocol like binder. Bulk I/O may later get a
  passthrough exception.
- **Input:** input is not a HAL. The syscall layer exposes virtual evdev
  devices (`/dev/input/event*`) fed by AppKit: the display server's windows
  are a touchscreen, a keyboard and an absolute mouse (hover, buttons,
  scrolling where the pointer is), one Unix socket per open file,
  configured by `.idc` files in the vendor partition; the mouse's pointer
  sprite is the composer's hardware cursor, the Mac's own
  ([input.md](../input.md)).

### Vendor HALs (ours)

allocator/mapper (memfd buffers the host imports into Metal without
copying) and composer (Metal, AppKit), audio (audio.core V3 on CoreAudio
through a lock-free ring the render callback never waits on; the original
audioserver loads it, [audio.md](../audio.md)),
camera (provider V1: one LIMITED device per Mac camera, frames from
AVFoundation converted into the stream buffers by the host module, a test
pattern while macOS withholds access, [camera.md](../camera.md)), sensors
(ambient light and lid angle, IOKit HID),
health (IOKit), thermal (`NSProcessInfo` thermal state, HID temperatures),
GNSS (CoreLocation fixes, no raw measurements), and Codec2 over
VideoToolbox (a performance exception; the original software codecs also
work). Power stays the original vendor APEX's example HAL: macOS offers
nothing unprivileged for it to drive ([vendor-hals.md](../vendor-hals.md)).

- **KeyMint and Gatekeeper:** the AOSP software implementations.
- **DRM:** the AOSP ClearKey HAL.
- **Bluetooth is required.** Its HAL (`IBluetoothHci` V1) is a virtual
  LE-only HCI controller over CoreBluetooth, in the host-call module
  `bluetooth` ([bluetooth.md](../bluetooth.md)). The controller reports
  BR/EDR as unsupported, scans with `CBCentralManager` into (extended)
  advertising reports, and connects a device only after discovering its
  GATT tree. An ATT server per link then answers the stack's ATT requests
  from that tree, or turns them into `CBPeripheral` reads, writes and
  subscriptions. The Generic Access and Generic Attribute services, which
  CoreBluetooth hides, are rebuilt. Advertising maps the local name and
  service UUIDs onto `CBPeripheralManager`; macOS owns pairing. A USB dongle
  path can add Classic audio. The SCS-built Bluetooth JNI loads through the
  load-time rewrite, which turns its shadow-call-stack instructions.
- **Radio:** the image's ranchu radio HAL, unmodified, over a modem of ours
  (`hal/modem`, AT commands on a pty) that has no SIM and reaches no network
  ([vendor-hals.md](../vendor-hals.md#radio)). The device declares telephony
  because apps, Google's Dialer first, assume a phone's services; what the
  modem lacks is reported as absent, never invented.

Undeclared, so absent: NFC, vibrator (its HAL, and the
framework's vibrator control service that only a vibrator HAL's vendor
side calls), IR, UWB and Thread, plus `update_engine` and `snapuserd`
(the image is pre-flattened).

USB: the device is a USB host (`android.hardware.usb.host`, the Mac's
ports), so UsbService runs; no USB device is passed through yet, so none
appears in `/dev/bus/usb`. It has no USB gadget, hence no accessory or
peripheral mode and no `/sys/class/android_usb`.

### Kernel features to emulate

binder, FUSE, `/proc` and `/sys` per the device contract, the netlink subset
the remaining original daemons use, evdev, and memfd/ashmem.

- **uevents:** NETLINK_KOBJECT_UEVENT sockets receive the kernel's
  uevents (`ACTION@DEVPATH`, the variables, `SEQNUM`) with the kernel's
  credentials; a modeled device's sysfs `uevent` attribute lists its
  variables and synthesizes an announcement when written. sysfs's device
  trees hold only the modeled devices.

- **Network devices** (docs/network.md): `lo` and `eth0` with the
  interface ioctls, NETLINK_ROUTE (link and address dumps, changes and
  groups) and AF_PACKET. `eth0`'s far end is a virtual router whose DHCP
  lease is the Mac's own address, gateway and DNS servers, so the original
  EthernetService and IpClient provision it; guest sockets stay host
  sockets.

- **eBPF:** the `bpf()` syscall with maps backed by shared memory. Cgroup
  socket-create/bind bytecode and referenced map identities survive the loader's
  descriptors; single non-overridable attachments execute at INET/INET6
  creation, using the current real UID/GID. The bounded interpreter supports
  the image programs' instructions and read-only helpers, rejecting other
  instructions at attachment; it is not a full BPF verifier or interpreter.
  Other attachment modes remain unsupported. This keeps policy in the
  loaded program, below unmodified userspace, instead of recognizing its
  name or duplicating Android permission policy. The original tethering
  APEX's NetBpfLoad loads and pins the programs ([boot flow](../boot-flow.md#what-the-image-changes-in-inits-order)). Replacement netd
  attaches the pinned socket-create and bind4/bind6 programs to the cgroup2 root.
  Bind returns EPERM on denial, before address validation or host binding;
  raw sockets keep their protocol-specific bind path. Socket cgroup ancestry
  survives task migration, fork state and receipt-based descriptor adoption.
  Decoded bind programs are cached by immutable file identity while map
  lookups remain live. Procfs
  preserves the path-map kernel mounts' source/type for its discovery
  (#2268). The
  per-uid counters of netd's `cgroupskb/*/stats` and interface counters of
  its xt_bpf programs are filled from the socket layer (#224, #1720).
  Other hooks and ring-buffer producers remain unexecuted (#2268).
- **Mount namespaces** retain authenticated per-process owner inventories,
  stable mount IDs and private/shared/slave propagation. Native init has
  bootstrap and default owners. Its pinned original per-service selection
  rules are explicit image data in
  `image/vendor/etc/aim/init-mount-namespace-policy.conf`, with source provenance;
  the launcher applies typed namespace choices and retains service selections
  across restarts (#1228, #1247). Transient helpers inherit the actual current
  owner; the default becomes ready after its original linkerconfig succeeds.
- **The pid namespace** is the process table (`by-pid`, which guest-init
  and every fork write): `/proc` and every call that names a process
  (`kill` and its group and `-1` forms, `tgkill`, pidfds, `sched_*`,
  `*priority`, `getpgid`/`setpgid`/`getsid`, `capget`, `process_vm_*`)
  see its processes only, and a Mac process is ESRCH (`sys/pidns.rs`);
  a parent outside (guest-init) is 0 for `getppid`. Guest pids are host
  pids. A `linux-run` started without a table (tests,
  a debugging shell) gets a private one: a namespace of itself and its
  descendants, which die with it as with a namespace's init. A shell joins
  a boot's namespace with `--by-pid <runtime>/identity/by-pid`. Between
  guest processes the kernel's permission rules hold, on the credentials
  of the table: `kill` and pidfd signals need a matching real or saved
  uid or CAP_KILL (SIGCONT also within the session), renicing and
  rescheduling a matching uid or CAP_SYS_NICE, reading another's limits
  (`prlimit`) matching ids or CAP_SYS_RESOURCE. Another process's limits
  and memory cannot be changed or read (EPERM): Darwin reaches them only
  from inside the process.
- **cgroup v2 and bpffs** are areas of the path map: the unified cgroup
  core owns process membership and population; no v2 resource controller
  or freezer is advertised (see [cgroups.md](../cgroups.md)).
- **cgroup v1 hierarchies** (`blkio`, `cpu`, `cpuset` of `cgroups.json`)
  are the layer's, as the android16-6.12 kernel's: groups with their
  control files, values checked and stored as the kernel's, tasks moved
  with `tasks` and `cgroup.procs` (with the opener's credentials), new
  threads and fork children in their creator's groups, and
  `/proc/<pid>/cgroup`. CFS bandwidth control, which Darwin cannot
  enforce, is not offered. Controller values constrain Darwin task/thread
  scheduling and disk policy ([cgroups.md](../cgroups.md), #297).
- **Extended attributes** are host attributes under their own prefix;
  `security.selinux` is the original inode's label, a `genfscon` label, or
  `unlabeled`.
- **A thread with its own file table** (bionic's debuggerd pseudothread)
  runs as a process, listed among its parent's tasks; its children's
  parent is the parent's process. `clone(CLONE_FILES)` without CLONE_VM is
  a process clone. Process agents propagate descriptor changes across
  its group on both paths. See [coverage and limits](../fork.md#shared-file-tables)
  (#595).
- **A process's agent** (`sys/ptrace/`): Darwin lets no process stop,
  read or write another, so each process serves its peers through a
  socket next to its by-pid entry: ptrace (SEIZE, INTERRUPT, CONT, DETACH,
  GETREGSET, PEEKDATA, clone events; no signal-delivery-stops, #594),
  `process_vm_readv`/`writev`, and `/proc/<pid>/{maps,smaps,smaps_rollup,fd}`.
  A traced thread stops where the layer delivers signals.
- **`smaps` and `smaps_rollup`** (`sys/smaps.rs`) have Linux 6.12's
  fields from Darwin's page counts of each VM map entry
  (`proc_regioninfo`), which are per entry, not per page. Shared or
  private follows the entry's share mode (copied on write: the top
  object's pages private, the shadows' shared); a shared page's mappers
  are its objects' references, so Pss of shared memory can be lower than
  Linux's; dirty pages go to the private ones first; Swap is the
  compressor's pages; Referenced comes from `mincore`. LazyFree, KSM, THP
  and hugetlb are 0, and VmFlags has only what protections, sharing, the
  stack and mlock tell.
- **Answered "unsupported" (Android falls back):** cgroup v1 controllers
  other than `blkio`, `cpu` and `cpuset`, the other namespaces, SELinux enforcement (permissive), userfaultfd (ART
  uses its copying collector) and BINDER_FREEZE.

### Application JITs

- Code that becomes executable (`mprotect`/`mmap` with PROT_EXEC) is scanned
  and rewritten like translated files: `svc #0`, `tpidr_el0` and
  `ctr_el0`.
- RWX requests map to a `MAP_JIT` region whose per-thread write/execute state
  is switched on fault (`sys/jit.rs`). Darwin cannot place `MAP_JIT` at a
  fixed address and refuses to change the protection of RWX pages, so pages
  made RWX (V8 reserves its code range PROT_NONE, then `mprotect`s it RWX)
  are unmapped and mapped again as `MAP_JIT` at the same address, and RWX
  pages given another protection are replaced by a copy. Darwin restores
  the writable state when a signal handler returns, so the switch back to
  executable runs outside the handler, through the resume trap. A JIT that
  alternates constantly pays for two signals per switch.
- Code in RWX memory that stores into RWX memory (self-modifying code such
  as Widevine's self-decrypting code) could never finish such a store: the
  thread cannot fetch it while writable, and faults again once executable.
  The handler performs the store itself (the plain A64 stores: single and
  pair, general and SIMD&FP registers, every addressing mode, and
  store-release) and moves the thread past it, one signal per store.
- Code a JIT writes into memory that is already RWX is not scanned.
  V8 pre-commits its whole code range RWX and writes code into it
  afterwards, so no `mprotect` or `mmap` marks the moment it becomes code.
  Darwin gives no way to find what was written: once a thread is switched
  to writable it writes every `MAP_JIT` page without a fault, the pages'
  protection cannot change, and a page's modified bit stays set after its
  first write. Scanning the whole region at each switch back to executable
  would cost as much as the region (V8's is 128 MiB) thousands of times a
  second, and would rewrite constant-pool words that look like the
  instructions. V8 and ART emit no instruction that needs rewriting; a JIT
  that emits a raw `svc #0` or reads `tpidr_el0` from code it writes into
  RWX memory (some emulators, FFI trampolines, Wasm runtimes) is, like one
  that allocates x18 below, an app-compatibility risk handled case by case.
  A read of `ctr_el0` there traps on Darwin, and the SIGILL handler answers
  it with the value rewritten code gets (#659).
- A JIT that allocates x18 as a general register is an app-compatibility
  risk handled case by case.

ART's own JIT uses dual mapping and emits no instruction that needs
rewriting: it keeps the thread in x19 and makes no raw syscalls.

### References

- **Model:** FreeBSD's Linuxulator (`sys/compat/linux`, BSD-2-Clause) is the
  reference implementation for syscall translation: futex, epoll over
  kqueue, eventfd/timerfd, linprocfs/linsysfs and netlink. Code may be
  ported with attribution.
- **Validation:** the Linux Test Project (LTP) arm64 syscall tests,
  run under `linux-run`, measure the layer's fidelity.
