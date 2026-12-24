# Guest init ↔ syscall layer contract

This is what `crates/aim-guest-init` (Android's init as a host process, ADR 0012
item 6) provides to each service process, and what `crates/aim-linux-abi`
(`linux-run`) must do with it. guest-init owns everything init owns: the
property areas and property service, service processes, their descriptors and
credentials, and the writable parts of the filesystem. The syscall layer
presents that state to the guest through Linux syscalls.

Tracking: #153 (migration), #173 (the `linux-run` side of this contract),
#174 (syscalls the first real service launches need).

## 1. Process launch

Each service is one host process, started in a new process group with
`posix_spawn`:

```
linux-run [--cache <dir>] --root <image> --path-map <runtime>/path-map \
          --identity-text <credentials> --by-pid <runtime>/identity/by-pid --inherit-env \
          --binder <name> [--seclabel <label>] [--gpu <dir>] \
          [--vulkan <dir>] [--display <socket>] [--spawn-forks] [--trace] <program> <args...>
```

- `<program>` and `<args>` are the guest argv after init's `${prop}`
  expansion. `argv[0]` is the program path, as init passes it.
- When the runner supports `--cache`, init looks up the host user's existing
  translation cache once and passes its directory to services. A missing
  directory, failed lookup or non-UTF-8 path leaves discovery and legacy
  migration to the runner.
- `--binder` names the binder host: guest-init embeds
  `aim-binder-host`'s server (`Server::start`) under the bootstrap name
  `dev.aim.guest-init.<pid>.binder`, one per boot, since the driver is
  kernel state (ADR 0012 item 7). The layer serves `/dev/binder`,
  `/dev/hwbinder`, `/dev/vndbinder` and their binderfs nodes
  `/dev/binderfs/<device>`, which init's `symlink`s point the former at.
- `--seclabel` is the service's `seclabel`. Without one, init would compute
  the domain from the executable's file context; guest-init does not yet,
  and the layer reports `u:r:init:s0`.
- `--gpu`, `--vulkan` and `--display` are host devices every service may
  use. Guest-init converts `--gpu-daemon DIR` to a private `--gpu` client
  directory after the daemon reports readiness. An explicit `--gpu DIR`
  instead passes through directly. The devices are ANGLE behind
  the GLES driver (`docs/gles-driver.md`), MoltenVK behind the Vulkan
  driver (`docs/vulkan-driver.md`) and the display server behind the
  composer (`docs/composer.md`).
- `--spawn-forks` is given to a service whose image property
  `ro.vendor.aim.fork.<service>` is `spawn`: its own forks are fresh
  processes, which can use Metal ([fork.md](fork.md)). The image sets it for
  zygote.
- stdin, stdout and stderr are `/dev/null`, as init gives a service
  without `stdio_to_kmsg` (zygote refuses to fork while it holds any other
  file). guest-init opens `<runtime>/logs/<service>.log` as stderr and
  passes `--stdio-null`: `linux-run` keeps that stderr, hidden from the
  guest and across its execs (`--diag-fd`), for the layer's own messages,
  then puts `/dev/null` in fds 0-2.
- Only the service's descriptors are inherited
  (`POSIX_SPAWN_CLOEXEC_DEFAULT`); see section 5.
- guest-init stops a service with `kill(-pgid, SIGKILL)` (`SIGTERM` for
  `gentle_kill`), the same as init's `KillProcessGroup`. Processes the guest
  forks must stay in that group.
- guest-init reads the exit with `waitpid`. The syscall layer must report the
  guest's exit the way Linux would. `exit_group(n)` must become host exit
  status `n`. A guest killed by a signal must end the host process with that
  signal (reset it to `SIG_DFL` and re-raise), not with `_exit(128 + sig)`.
  init's crash accounting (`critical`, `reboot_on_failure`, `onrestart`)
  depends on telling the two apart.

`linux-run` must list the new options in its usage text: guest-init runs
`linux-run --help` and passes only the options it finds there. Without them
it logs that services will see the image's own `/dev`, the host uid, no
binder and `default_android_env()`.

## 2. `--path-map FILE`: the guest filesystem view

The file is UTF-8 text, one mapping per line, tab-separated. Lines starting
with `#` are comments.

```
# aim-guest-init path map v1
root	/	<image root>
rw	/dev	<runtime>/dev
rw	/apex/apex-info-list.xml	<runtime>/apex/apex-info-list.xml
kernfs	/proc	<runtime>/kernfs/proc
...
```

| Guest | Host | Kind | Lifetime |
| --- | --- | --- | --- |
| `/dev` | `<runtime>/dev` | `rw` | per boot (tmpfs on a device) |
| `/mnt`, `/tmp`, `/storage`, `/config`, `/data_mirror`, `/linkerconfig` | `<runtime>/<name>` | `rw` | per boot |
| `/apex/apex-info-list.xml` | `<runtime>/apex/apex-info-list.xml` | `rw` (one file) | per boot |
| `/bootstrap-apex` | `<runtime>/bootstrap-apex` | `rw` | per boot |
| `/data`, `/metadata`, `/cache` | `<data>/<name>` | `rw` | persistent |
| `/data/user/0` | `<data>/data/data` | `rw` | persistent (vold's bind of `/data/data`) |
| `/proc`, `/sys` | `<runtime>/kernfs/{proc,sys}` | `kernfs` | per boot |
| `/sys/fs/cgroup` | `<runtime>/cgroup` | `cgroup2` | per boot |
| `/dev/blkio`, `/dev/cpuctl`, `/dev/cpuset` | `<runtime>/cgroup-v1/<controller>` | `cgroup:<controller>` | per boot, added by `SetupCgroups` |
| `/sys/fs/bpf` | `<runtime>/bpf` | `bpf` | per boot |
| init's `mount none SRC DST bind` between `rw` areas | SRC's host path | `rw` | added when init runs it; with `rec`, the entries below SRC are copied below DST |
| everything else | `<image>/...` | `root`, read-only | derived image |

`<runtime>` defaults to `<data>.run`, beside the data directory and not
in its image (docs/storage.md), and is recreated on every boot. Runtime
preparation creates `/dev/pts` as an actual directory for ancestor permission
checks. Its numeric entries are the guest's own devpts instance (`sys/tty.rs`):
the PTY owner numbers the guest's pairs, the lowest free index first, and
`/dev/pts/N` opens, stats and lists only the guest pair with index N, whatever
Darwin slave is behind it. A number no guest pair holds is no node (ENOENT),
never the Mac's `/dev/ttysN`; an index is free again once the owner has retired
its pair's last close, a moment after the close where devpts frees it at once. An
init bind mount rewrites the file, so processes started afterwards see it
(the data mirrors zygote binds app data from); running processes do not.
vold's bind of `/data/data` onto `/data/user/0` (`prepare_special_dirs`)
reaches every process and `/data_mirror/data_ce/null/0` through `/data`'s
shared propagation on Android, so it is an entry from the start; init's
`bind rec` of `/data/user` copies it to the mirror. A symlink there would
be followed in each process's own view, and zygote's tmpfs over
`/data/data` in an app would hide the app's CE storage (#234).

Resolution rules:

1. The **longest matching guest prefix** wins, on whole path components.
   `/apex/apex-info-list.xml` is a file inside the read-only `/apex`.
2. The passthrough host devices (`/dev/null`, `/dev/zero`, `/dev/random`,
   `/dev/urandom`, `/dev/tty`) take precedence over the `/dev` entry, as
   they do today in `vfs.rs`. A write to a random device succeeds for any
   process, as random(4) has it (Darwin's takes writes from root only):
   the layer counts the bytes (`sys/random.rs`).
3. Paths resolve **component by component**, and symlinks are interpreted
   relative to the guest root wherever they are stored. Examples are `/bin`
   in the image and `/dev/stdin -> /proc/self/fd/0` in the runtime `/dev`.
   Each intermediate result goes through the map again.
   `PathMap::resolve` in `src/paths.rs` is the reference implementation.
   A process's own mount (`mount(2)` in the layer) hides the older entries
   at and below its mount point, as mounting over a directory does.
4. `kernfs` entries are not a view of `/proc` or `/sys`. The layer keeps
   synthesizing those (`/proc/self/*` first). See section 7 for what the
   tree contains.
5. The inverse map (host path → guest path) must use the same table. This
   covers `F_GETPATH`, `/proc/self/fd/N`, `getcwd` and `dl_iterate_phdr`
   names. A host path under `<runtime>/dev` is guest `/dev/...`.
6. `rw` areas are real host directories. `mkdir`, `unlink`, `rename`,
   `O_CREAT` and so on act on the host. The `root` image is read-only to
   the guest: writes fail with `EROFS`.

## 3. `--inherit-env`

The guest `envp` is `linux-run`'s own environment, verbatim, in order.
guest-init builds it exactly as init does:

1. `PATH=` `_PATH_DEFPATH`;
2. `export` / `load_exports` values, in order (`init.environ.rc`,
   `/data/system/environ/classpath`, ...);
3. the service's `setenv` lines;
4. `ANDROID_SOCKET_<name>=<fd>` and `ANDROID_FILE_<path>=<fd>`
   (non-alphanumerics become `_`).

Without the option, `linux-run` keeps using `default_android_env()`, which
drops the descriptor variables.

guest-init publishes init's own part (1 and 2, as they stand) in
`<runtime>/environ`, one `NAME=value` per line, replaced whole at every
change. It is the environment adbd's shell inherits: `aimctl shell` and
`tools/guest-shell.sh` start the guest's shell with it and
`--inherit-env`.

Its host devices (`--gpu`, `--vulkan`, `--display`) go to
`<runtime>/devices`, one `linux-run` argument per line, which they add as
well: a shell's `screenrecord` draws with the GPU as adbd's does.

## 4. Service credentials

Darwin runs every service as the host user. Init publishes Linux credentials
in the boot's shared table before resuming a managed child. It passes the
same text via `--identity-text` and the table directory via `--by-pid`.
Older runners accept `--identity FILE` with a sibling `by-pid` directory.
Guests see the values through syscalls and procfs. The record format is

```
# aim-guest-init identity v1
service	logd
uid	1036
gid	1036
groups	1000 1032 3009
cap_effective	0x440000000
cap_permitted	0x440000000
cap_inheritable	0x440000000
cap_ambient	0x440000000
cap_bounding	0x440000000
seclabel	
priority	10
oom_score_adj	-1000
rlimit	7	32768	32768
rlimit	13	40	40
```

- Integers are decimal, capability masks are hex (bit n = Linux capability
  n). Limits are decimal or `unlimited`. The `rlimit` resource is the Linux
  `RLIMIT_*` number. Later lines for the same resource override earlier ones:
  init's `setrlimit` lines come first, then the service's `rlimit` options.
  Unknown keys must be ignored.
- The capability sets follow init. An explicit `capabilities` line fills
  every set and bounds the bounding set to it. root without that line has
  every capability permitted and effective. Any other uid has none.
- The layer reports from this state:
  - `getuid`, `geteuid`, `getresuid`, `getgid`, `getegid`, `getresgid` and
    `getgroups`;
  - `capget`, `prctl(PR_CAPBSET_READ)` and `prctl(PR_CAP_AMBIENT,
    PR_CAP_AMBIENT_IS_SET)`;
  - `getrlimit` and `prlimit64` for the guest's own pid;
  - `getpriority` (`priority`);
  - `/proc/self/status` (`Uid:`, `Gid:`, `Groups:`, `CapInh/CapPrm/CapEff/
    CapBnd/CapAmb:`);
  - `/proc/self/oom_score_adj`;
  - `/proc/self/attr/current` (`seclabel`, or `u:r:init:s0` when empty).
- `setuid`, `setgid`, `setresuid`, `setgroups`, `capset`,
  `prctl(PR_CAPBSET_DROP)` and `PR_SET_KEEPCAPS` update the in-process
  state with Linux permission rules. Peers read the updated shared record.
- **Children.** A forked child inherits the in-process state
  (`docs/fork.md`). The parent publishes the child's credentials in
  the shared credential table before releasing it. The child publishes on
  startup, after exec and when its credentials change. Each record names
  the Darwin PID and its exact start time. Under the table lock, writers
  fill inactive copies and publish the header last. Readers validate the
  process incarnation before using the text. Legacy bootstrap links are removed on
  publication without writing through them. The native POSIX broker still
  rejects links. Exit or reaping retires the record and its continuations.
  - `SO_PEERCRED` and `SCM_CREDENTIALS` on AF_UNIX sockets must report the
    peer's guest pid, uid and gid from there (`LOCAL_PEERPID` →
    the shared process table).
  - guest-init itself does the same for `property_service` peers.
  - A pid with no entry is reported as root.
  - An entry written by the layer also carries saved ids (`suid`, `sgid`)
    that differ from the effective ones; the permission checks between
    processes (`kill`, `setpriority`, the scheduler calls) read them.
  - Mount namespace registrations live in shared memory. A compact index
    publishes the PID and active copy selector in one atomic word. The
    two payload copies live separately from the index. Registration
    and retirement lock the table itself. The embedded PID must match
    the slot key, and retirement must match the exact host start time.
    The resident checks the table for surviving workers after shutdown.
    Namespace journals share a boot-scoped shared index and memory arena. Writers
    fill the inactive extent before switching the mapped generation. Each
    source and parent pair has a stable ID in the propagation table.
    Use a single build for all participants in a running session.
  - Process records share a memory index and sparse page arena.
    Readers hold the index lock through their last memory copy. Exec reserves
    a private extent, releases the index lock for mapping and initialization,
    then reacquires it to publish the new extent. Retired extents are cleared before
    reuse, and self-retired pages wait for Darwin to confirm exit.
    Each process maps its own thread table
    (tid, host thread id, `comm`) and the stack pages that hold its
    argument and environment strings, which it maps from the record.
    `/proc/<pid>/cmdline`, `comm`, `task` and `task/<tid>/stat` of
    another process read it, so a program that rewrites its argv or
    renames itself (zygote's children) shows that as on Linux. The
    record goes with the entry.
  - It is also the guest's pid namespace: `/proc` lists the processes in
    it (and the reader), and `/proc/<pid>` of any other host process does
    not exist. Every call that names a process resolves it there (another
    host process is ESRCH); `kill(-1)` and process groups reach its
    processes only. Numeric bootstrap links must postdate process creation.
    Watchers enumerate shared entries through their original directory
    descriptor even after the directory is renamed.
  - A `linux-run` started with neither `--identity` nor `--by-pid` makes a
    private table and is the init of that namespace: its descendants die
    with it and the table goes.

## 5. Inherited descriptors

- `socket` lines are created by guest-init before the launch:
  `socket(AF_UNIX, type)`, then `bind` at the mapped `/dev/socket/<name>`,
  `chmod` to the listed mode, and `listen` only for `+listen`, as init's
  `CreateSocket` does.
- `file` lines are opened with their mode.
- Each descriptor arrives at a fixed number: sockets first, from fd 3, then
  files, in declaration order. The number is in `ANDROID_SOCKET_*` /
  `ANDROID_FILE_*`. A `file` that cannot be opened is not published, as in
  init.
- The layer must not close, reuse or `CLOEXEC` fds 3 and up before the guest
  starts. Its own descriptors must be allocated above them
  (`F_DUPFD_CLOEXEC` from a high base).
- `<runtime>/sockets` records each created socket, one tab-separated line
  per creation, last line wins:

  ```
  <service>	/dev/socket/<name>	<guest type>	<host type>	passcred|-	listen|-
  ```

  - Darwin has no AF_UNIX `SOCK_SEQPACKET`. Such sockets are created as
    `SOCK_STREAM`, and the layer must give the guest seqpacket semantics
    (record boundaries, `getsockopt(SO_TYPE)` = `SOCK_SEQPACKET`).
    `/dev/socket/logdr` is one of these.
  - `passcred` (`dgram+passcred`, for example `logdw`) means the layer must
    attach `SCM_CREDENTIALS` with the sender's guest identity (section 4)
    to every received message. Darwin has no `SO_PASSCRED`.

### Unix socket paths

Guest `bind`/`connect` on an AF_UNIX path must map the path (section 2). The
host path can exceed Darwin's 104-byte `sun_path`, as in any temp or data
directory. guest-init therefore binds and connects **by the short name,
relative to the socket's directory**: it makes that directory the calling
thread's working directory with `pthread_fchdir_np(dirfd)` for the duration
of the call (`src/unixsock.rs`). The layer should do the same. It must return
the guest path, not the host path, from `getsockname`/`getpeername`.

## 6. Inode ownership and the shared fallback table

The host cannot `chown` to Android ids. The guest owner and mode of a file
with a writable host inode (the path map's `rw`, `cgroup2` and `bpf` areas,
a process's own tmpfs, and host files under kernfs) live on that inode, in
the host attribute `dev.aim.guest-inode`. guest-init writes it for init's
`chown`, `chmod`, `mkdir` modes and owners and for socket owners; the layer
for the guest's `chown`, `chmod`, `mkdir` modes and for the files a guest
creates (owned by its fs uid and gid, as on Linux). 20 bytes:

| Offset | Bytes | |
| --- | --- | --- |
| 0 | 5 | `DAGI`, version 1 |
| 5 | 1 | fields present: uid 1, gid 2, mode 4 |
| 6 | 2 | zero |
| 8 | 4 × 3 | uid, gid, mode (permission bits), little-endian |

A change merges its fields into those the inode has. Setting it needs
write access to the file, which a read-only host mode (a guest's
`open(O_CREAT, 0444)`, a socket of mode 0222) denies the owner: the writer
adds owner write for the change and restores the mode. The attribute moves
with a rename, is shared by hard links and lives as long as the file: an
owner installd gave `/data/data/<pkg>` survives the next boot (#261). A bind
shows its source's owner, and a stub in a process's own tmpfs is another
inode.

Paths with no writable host inode (the read-only image, whose directories
init `mkdir`s and `chmod`s, and `/proc` or `/sys` entries with no host file)
use the runtime's shared kernfs mapping. Writers serialize appends to a
sparse 64 MiB arena and publish the new length only after copying a complete
record. A full arena returns `ENOSPC`. Readers apply only the newly published
suffix to their local maps. The journal retires with the runtime and uses one
tab-separated line per change.

```
<guest path>	<uid|->	<gid|->	<octal mode|->
```

For each path the most recent line wins, field by field (`-` = unchanged).
The layer keys a path by its path through the entry with the shortest host
prefix (the area, not a bind into it); a file in a process's own tmpfs by
its host path. The table is small and written almost only by init at boot.

`stat`, `fstat` and `newfstatat` report the inode's attribute (its absent
fields: uid 0, gid 0, the host permission bits); without one, the table's
fields, then an image file's original owner and mode
(`dev.aim.android-inode`), then uid 0 and gid 0 with the host permission
bits. Reading an attribute costs about 15 µs on the development Mac, so
each process keeps what it read by (dev, ino) while the inode's ctime,
which every attribute change updates, stays the same. Two known
requirements:

- bionic refuses property areas that are not `root:root` or that are group-
  or world-writable. `/dev/__properties__/*` are mode 0444, and with the
  default owner they pass.
- `access`/`faccessat` must evaluate the guest identity against these
  owners and modes.

An inode's fscrypt policy (ADR 0016) is its `struct fscrypt_context` (v1
28 bytes, v2 40 bytes: the policy and the inode's nonce), in the host
attribute `dev.aim.fscrypt-context`. The layer sets it on
`FS_IOC_SET_ENCRYPTION_POLICY` and on every regular file, directory and
symlink a guest creates in a directory that has one. guest-init prepares
the filesystem's fscrypt owner with the data directory
(`aim_storage::fscrypt`): `<runtime>/fscrypt-root` locates the persistent
`<data>/fscrypt`, which holds the 32-byte `secret` that names entries of
locked directories and the table `policies` of policy roots (each an
inode with a policy whose parent has none: the key's specifier and the
inode number), which exists once any directory has been given a policy
(until then no attribute is read, and after, only on the data
filesystem's device). Every change of the keyring or the table drops
the roots whose inode is gone, as does removing a root while a key is
absent. The secret is written to `secret.next` and linked into place, so
it is whole or absent; a secret of another size fails guest-init.
A boot-scoped shared keyring publishes key specifiers and users in two
banks under a process lock. Its generation and missing-key count change
with the active bank. The keyring starts empty and stores no raw keys.

## 7. `/proc` and `/sys` values: `<runtime>/kernfs`

init's `write`, `copy`, `copy_per_line`, `hostname` and `domainname` to
`/proc/...` or `/sys/...` store values and guest permissions in a per-boot
POSIX shared memory table. Each key combines the identity of the parent
directory under `<runtime>/kernfs` with the control name.
Guest directory listings and stat synthesize the control files.
Host kernel settings are unchanged. The layer's `/proc` and `/sys`
emulation must return the recorded value for a path it serves. It may accept
later guest writes the same way. Values it does not emulate stay unused.
sysfs's device trees (`/sys/{block,bus,class,dev,devices}`) are the
exception: they hold only the devices the layer models, so a value init
wrote there is never served. On Linux the write fails for a device that
does not exist, such as init.usb.rc's `/sys/class/android_usb` on a device
without a USB gadget, whose presence would send UsbService down the gadget
path.

A dry run of the pinned image records 43 values (dry run, 2026-09-27):
`/proc/sys/kernel/*` (17, for example `panic_on_oops`, `kptr_restrict`,
`perf_event_paranoid`, `hostname`), `/proc/sys/net/*` (11), `/proc/sys/vm/*`
(5), `/proc/sys/abi/swp`, `/proc/cpu/alignment`, `/sys/module/dm_*`,
`/sys/block/zram0/*`, `/sys/kernel/debug/*` and `/sys/class/*`.

Kernel filesystems init mounts stay unmounted: `/dev/memcg` and
`/dev/stune` (not in `cgroups.json`), configfs, tracefs, pstore,
functionfs and binderfs. Commands on their files are logged as no-ops, but
for the directories of tracefs instances
(`/sys/kernel/tracing/instances/<name>`): init makes them under
`kernfs/sys`, with their owner and mode, and the syscall layer serves the
files in them.

The cgroup v1 controllers of `cgroups.json` the layer provides (`blkio`,
`cpu`, `cpuset`, `aim_storage::cgroup_v1`) are mounted by `SetupCgroups` as
libprocessgroup's `MountV1CgroupController` mounts them: the mount point is
made with the descriptor's mode and owner, then the hierarchy's root group
(root's, 0755, with its control files) is mounted over it as a
`cgroup:<controller>` path-map entry, and `/proc/mounts` lists it as a
`cgroup` filesystem with its controller (`cpuset,noprefix,...` for the
legacy cpuset). init's `mkdir` there makes a group with its control files,
`write` and `copy` set a control file as the kernel does (or fail as it
does: no file can be made, the root cpuset's masks are read-only), and
`rmdir` removes an empty group. Both cgroup versions use the same shared table
for group controls and store membership on the hierarchy root (see [cgroups](cgroups.md)).

The cgroup v2 hierarchy (`Cgroups2` in `cgroups.json`) is the one
exception: zygote aborts a fork when `createProcessGroup` cannot make
`<root>/{system,apps}/uid_N/pid_M` and write `cgroup.procs`. It is the
`cgroup2` path-map entry, a plain per-boot directory: groups can be made,
joined and removed, but no controller acts on them (no freezing, no memory
limits). `SetupCgroups` creates `apps` and `system` in it as libprocessgroup's
`CgroupSetup` does, and `/proc/mounts` lists it as `cgroup2`. The kernel
log is the layer's (`sys/kmsg.rs`): guest-init creates its ring, an empty
`/dev/kmsg` in the runtime `/dev`, and a virtual `/proc/kmsg` (mode 0400).

## 8. Property areas and the futex

- guest-init creates `/dev/__properties__` in `<runtime>/dev/__properties__`
  in bionic's format:
  - `property_info`;
  - one file per context, and `properties_serial`, each `PA_SIZE`
    (128 KiB) and mode 0444.

  It keeps its own writable `MAP_SHARED` mapping of each file, and shares
  a read-only memory entry of each through the binder host (`FILES`, the
  file's device, inode and size).
- Guest readers `open` the files read-only and `mmap` them `MAP_SHARED`.
  The layer maps guest-init's memory entry of the file (`sys/sharedfile.rs`),
  so both sides share pages; without a binder host it maps the file itself.
  A host file mapping costs 1-3 ms per call in a guest process while
  guest-init holds the file mapped writable (the host's endpoint security
  agent, #337), and every program maps about a dozen areas.
- `__system_property_wait` and `__system_property_wait_any` sleep with
  **non-private** `FUTEX_WAIT_BITSET` (`FUTEX_BITSET_MATCH_ANY`) on a
  serial word, and have a timeout when one is given.
  - The layer enters the waiter in the table of shared futexes
    (`aim_storage::futex`), which every process maps.
  - It uses the table for a non-private op on a `MAP_SHARED` mapping. A
    private op on shared memory reaches only its own process, as on Linux.
- guest-init wakes the word through its own mapping (`SharedAreaWaker`,
  `futex::UlockShared`): the guest waiters in the table, and host readers
  with `__ulock_wake(UL_COMPARE_AND_WAIT_SHARED | ULF_WAKE_ALL)`. This
  happens after every add (global serial at offset 4 of
  `properties_serial`) and every update (the `prop_info` serial word, then
  the global serial).
  - The key is the backing object and offset, so the addresses may differ.
  - `tests/property_service.rs` checks a wake across two mappings of one
    file.
- Setting properties: guests connect to `/dev/socket/property_service`
  (0666) or `property_service_for_system` (0660) through the path map. They
  speak `PROP_MSG_SETPROP2` and get init's reply codes. `ctl.*` messages
  are answered after guest-init has acted on them.

## 9. What guest-init plays itself

- **ueventd.** `ro.cold_boot_done=true` is set before the boot, and no
  device nodes are created. `start ueventd` is a no-op.
- **apexd.** APEXes are pre-flattened. `/apex/apex-info-list.xml` is
  generated from `/apex/*/apex_manifest.pb`. Each package's partition comes
  from the partition `apex` directories, and it drives vendor-APEX
  subcontexts and linkerconfig.
  - The first `start apexd` sets `apexd.status=activated` and
    `apex.all.ready=true`. Later starts (a lazy `aidl/apexservice`
    request) change nothing: `apexservice` is not served.
  - `apexd-snapshotde` sets `ready`.
  - `apexd-bootstrap` is a no-op. `perform_apex_config --bootstrap` loads
    the scripts of the APEXes whose manifest sets `vendorBootstrap`, which
    apexd would activate then; the others' scripts load at
    `perform_apex_config`.
  - `/bootstrap-apex` shows those APEXes as apexd's bootstrap mode does:
    an `apex-info-list.xml` of them and, for each, a link to its
    `/apex/<name>`. libvintf reads the vendor VINTF fragments there until
    `apex.all.ready`, so servicemanager accepts the `early_hal` HALs.
- **Image paths.** guest-init reads the image (scripts, `build.prop`,
  property contexts) with its symlinks resolved relative to the guest root,
  as `linux-run` does.
- **linkerconfig.** `perform_apex_config --bootstrap` and
  `update_linker_config` run the original
  `/apex/com.android.runtime/bin/linkerconfig --target /linkerconfig` as
  root through `linux-run`, and wait for it. init runs it again at
  post-fs-data's `perform_apex_config` because apexd has activated the
  APEXes since; here every APEX is active from the start, so that run
  would see the same list and write the same files (compared on two
  boots), and guest-init skips it (#564).

## 10. First launches (2026-09-27)

`guest-init --run --only servicemanager,logd` against the pinned image. That
`linux-run` has none of the options above.

- `linkerconfig`, `servicemanager` and `logd` all stop in `linker64` before
  `main`.
- Unimplemented:
  - `mremap` (216) from the CFI shadow (`linker_cfi.cpp:77 ~ShadowWrite
    CHECK 'res != MAP_FAILED'`);
  - `socket(AF_UNIX, SOCK_SEQPACKET|SOCK_CLOEXEC)` (198), liblog's
    `logdw`;
  - `rt_tgsigqueueinfo` (240), abort's signal.
- The processes exit with status 127.
- servicemanager is `critical`. After five crashes guest-init reports what
  init would do: `critical process 'servicemanager' exited 4 times before
  boot completed`.
- Tracked in #174.

The current state of the boot is in [boot-status.md](boot-status.md).
