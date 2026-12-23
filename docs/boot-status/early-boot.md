# Early boot and the Java framework

[Boot status](../boot-status.md)

The original programs of early boot run on the syscall layer. netd, vold,
lmkd and apexd are ours ([ADR 0012](../adr/0012-original-android-userspace.md#replaced-native-daemons-exceptions-at-stable-aidl)).
[Boot flow](../boot-flow.md) has the order and the waits.

## Programs that end with an error by design

| Program | Status | Why |
| --- | --- | --- |
| system_aconfigd_mainline_init | exit 1 | "aconfigd_mainline is enabled, skipping mainline init" |
| misctrl, `kcmdlinectrl update-props` | exit 1 | no `/misc` partition |
| `recovery-refresh` | exit 254 | no pstore |
| `chattr +F /data/media` | exit 1 | `FS_IOC_SETFLAGS` with casefold is EOPNOTSUPP: `/data` has no casefold |

update_verifier and otapreopt_slot do not run: the device has no A/B slots.
wificond runs without a Wi-Fi driver, so NETLINK_GENERIC resolves only
`nlctrl` (#265). minijail and zygote's seccomp filters are accepted and not
enforced.

## Behavior init and the services rely on

- **Crashes.** A crashing native process gets its symbolized backtrace in
  `logcat -b crash`, and `debuggerd -b <pid>` prints a process's stacks:
  debuggerd's `crash_dump64` runs on the layer's ptrace and cross-process
  `/proc` (#557). tombstoned writes the tombstone to
  `/data/tombstones/tombstone_NN` (an `O_TMPFILE` it names with `linkat`,
  #642); its memory map names only the guest's files (#597).
- **apexd's part.** `apex.all.ready` is set at activation (libvintf reads the
  vendor APEXes' VINTF fragments from `/apex` only then, and before it from
  `/bootstrap-apex`, which lists the `vendorBootstrap` APEXes), a lazy
  `aidl/apexservice` start does not reset `apexd.status`, and
  `perform_apex_config --bootstrap` loads the scripts of `vendorBootstrap`
  APEXes (the gatekeeper HAL). The info list includes `lastUpdateMillis`,
  which apexd fills with the APEX file's `st_mtime` in seconds despite the
  name; odrefresh asserts it for the ART APEX (#2418).
- **SELinux.** selinuxfs has the classes and permissions of the image's
  policy and an `access` that allows everything, so `selinux_check_access`
  answers quietly (#203).
- **Processes in `/proc`.** It lists thread-group leaders of the guest's pid
  namespace only. `/proc/<pid>` belongs to the process's effective ids and its
  `status` has its credentials and capabilities from the process table
  (#377). guest-init is PID 1 and an outside parent is 0 (#364, #1158).
  `schedstat` gives the main thread's file the whole process's CPU time and
  wait, the only wait Darwin counts; other threads have no such file. `io`,
  `ns/` and the kernel's memory and interrupt files, whose values the runtime
  does not have, do not exist (#3438). Queued signals to native init return
  EOPNOTSUPP rather than discard siginfo.
- **Signals between processes.** They carry the sender's namespace pid and
  real uid and follow the kernel's uid and capability rules (#362, #383): an
  app gets EPERM for a system uid process.
- **Inode flags.** FS_IOC_GETFLAGS and FS_IOC_SETFLAGS answer regular files
  and directories with ext4's rules where statfs reports ext4 and shmem's on
  tmpfs and memfd. Device nodes, procfs, sysfs, selinuxfs, cgroup and bpf
  answer ENOTTY. Flags are the host's immutable and append-only flags,
  fs-verity and fscrypt's `FS_ENCRYPT_FL`. Only immutable is settable (with
  CAP_LINUX_IMMUTABLE), since Darwin's append-only refuses a touch Linux
  allows; changing any other flag is EOPNOTSUPP. An immutable or append-only
  inode refuses chmod, chown and xattr writes with EPERM.

## BPF programs

NetBpfLoad loads and pins the image's programs, and netd attaches the
socket-create and bind4/bind6 programs to the cgroup2 root once
`bpf.progs_loaded=1`; an attachment that fails keeps netd from publishing its
service, as in the original. Their verdicts are EPERM before address
validation or host binding. Host tests run the image's real bytecode. Skb
policy and map writes, other hooks and ring producers do not run (#2268);
traffic counters are filled by the socket layer (#1720).
