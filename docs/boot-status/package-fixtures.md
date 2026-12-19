# Installer fixtures, process cleanup and reboot checks

[Boot status](../boot-status.md) · [PackageManager evidence](packages.md)

The installer fixture prepares one credential-verified original AMS
permission reader before publishing its native installer (#1287), with a
separate60-second startup budget, the original15-second request limit and
60-second proxy total. Actual quiet replay reaches READY in21.234 seconds
with UID1000/groups0/caps0, receives eight exact original denial replies
(status -1) and completes the native proxy assertions under UID10100.
BYE sequence9 arrives, but natural child exit exceeds the5-second limit:
the whole body fails in342.54 seconds (#1294). Grant status0 is not tested
in this replay. Explicit Native-to-reader-to-Boot cleanup reaps the held
child and preserves failed DATA; owned PID/mount residue is zero. Seven
host boundary/child tests and original Java/D8 linkage pass. A separate
diagnostic attempt fails its initial readiness query with exit137 before
the resident process or trace starts (#1296). A later minimal-init root
query exits with SIGKILL in3.46ms before its UID/FD91 checks. The actual
Exosphere window reports linux-run execution blocked as an unconfirmed
program configured for blocking. On2026-10-10, after the user's explicit
confirmation, the official UI saved a file-path inspection exception for
the frozen441bc68b linux-run; reopening settings confirmed the exact path
and exception type. A new minimal-init replay then entered the actual
namespace and the original getprop returned servicemanager.ready=true
with exit0. After staging the unchanged helper, the UID1000 command
fails in the original linker's deliberate early-abort path: the target
runner supplied --guest-fds91, replacing rather than extending the
default0,1,2 inventory. Original symbol/disassembly and CLI parsing
identify this harness error. The corrected0,1,2,91 replay passes all
three actual UID1000/2000/19001 contracts: real/effective/saved UID/GID,
zero groups/caps, exact stdin with EOF and inherited regular FD91's
bytes/device/inode. This is the minimal-init helper contract, not the
Boot client API, Binder caller identity or PMS/CTS acceptance.
The new resident body fails its300-second boot-readiness deadline (#1298),
before launching the reader, and reports one failure in326.30 seconds
without the previous double panic. Its held processes and owned data
mount are gone; the stop command succeeds with its original failure
preserved. Reader natural exit remains NOT RUN.
These replays do not prove acceptance or establish the cause of every
historical exit137.
The bounded nonquiet diagnostic captures the full init report with the
same original image/runtime and direct child supervision. Servicemanager,
APEX activation, classpath and ART boot preparation complete before
zygote launches. Zygote stays live until the300-second stop with no
system_server child observed in one-second snapshots; activity/AMS
services are never published. The61 init errors concern missing files,
optional properties and a root remount; none proves the blocking cause.
All owned processes and mounts are gone. The next evidence must identify
the original zygote's wait before system_server publication (#1298).
Generic tracing alone does not identify that wait: multiple restarted
zygotes share an append log, and the441 runtime records ordinary syscalls
only after completion. The dispatcher now emits an entry and matching
completion with host PID, Linux TID and call sequence under the existing
--trace option (#1299). The coherent5ee905a9 runtime compiles and an actual
original-bionic pipe read proves entry is visible while input is held,
then the same PID/TID/call completes with11 bytes after release; the child
exits0 and is reaped. Original boot validation is pending. This is
diagnostic instrumentation, not a fix for the boot stall or slice C
acceptance.
The bounded5ee original boot identifies a live idmap2 child in execve
and its zygote parent waiting for that exact child. Generic exec-stage
tracing in the nextd4de replay shows the child reaches host exec; its
same PID/birth changes argv from fork-child to idmap2, proving actual
replacement. Missing later logs do not prove an exec or startup deadlock.
Fork restoration marks private transfers close-on-exec, including the
hidden diagnostics FD that should survive exec (#1302). Restoration now
clears that flag only for the hidden diagnostics FD, retaining ordinary
guest and other private descriptor flags and reporting failures.
Compilation and actual fork/host-exec retention verification pass on
the coherent6a3ecd11 runtime: the same child PID/birth retains its hidden
diagnostics after host replacement, while an ordinary guest CLOEXEC FD
closes and the parent's flag stays set. Both processes exit0 and all
owned resources are gone. The original boot wait remains unresolved
(#1298).
The same diagnostic stops normally at its1GiB log guard: netd repeatedly
gets one epoll event with an infinite timeout (#1301). The sole watched
descriptor is eventfd11, with a preceding eight-byte write and no captured
read; normal unread level readiness is not excluded. Existing --trace now
records bounded ctl interest/data, raw kevent and returned event fields,
and eventfd create/read/write scalars without additional consuming I/O.
The actual EventFd/Darwin kqueue host regression and full ABI library
compilation pass; Android reproduction and the blocking cause remain
unproven. Both owned987MB log copies
are losslessly compressed to26MB each, with decompression SHA verified.
The fresh matched Original/Native images share one verified device-services
producer key053f8636 (#1300). All eight installed vendor artifacts have
equal SHA,size,0644mode and nanosecond mtime; both final mounts are read-only.
Original retains its PMS, while the Native image's formal19redirect/14UM
symbolic checks and experimental service list pass. A default-overlay
intermediate was rejected before execution. These image checks do not
prove native runtime construction, template parity, rollback or CTS acceptance.
The first exact parcel replay on this matched Original image reaches
boot readiness (captured property1) and executes the original codec oracle.
The whole body still fails its900-second limit (#1304). Ten captured
original DTOs pass the existing Rust decode/tail/reencode checks, and file
ordering proves nine Java cases progressed; the final Java check, stdout
and natural exit remain unverified. Owned processes and data mount are
gone after birth-checked cleanup. The self-authored oracle now writes
progress around each unchanged assertion and final stdout. Stub/oracle
javac, D8 and pinned Original linkage pass for the corrected byte-write
implementation; the initial writeString linkage failure is preserved.
The later exact instrumented parcel replay on the new6bd Role image and
whole f742 runtime passes the complete body in307.66s: all52 ordered
progress stages, original assertions/stdout, Rust DTO verification and
natural exit0. No test is ignored or skipped; owned processes,namespaces
and mounts are gone. The prior900-second failure remains historical.
The separate resident proxy natural-exit gate (#1294) is not proven by this
codec body.
The next manual package-parcel body stops before its oracle with recurring
original vendor BoringSSL reboot requests (#1312). A bounded nonquiet replay
records 80 vendor self-test processes terminated by SIGKILL, together with
bootstrap linkerconfig, prng and runtime cleanup helpers. It does not prove
an original FIPS assertion failure or the sender of those historical signals.
Its initial cleanup60 fails; subsequent independent checks find all147 held
births and the data attachment gone, without extra signals or forced unmount.
The capability owner previously interpreted failed or empty linux-run help as
missing options and launched a reduced identity/namespace/environment contract.
It now requires normal help status (0 or documented usage2), a usage header and
an explicit --root token, returning an error before data attach or services
otherwise (#1313). Five new actual host-helper/Boot admission regressions and
one existing capability-default test pass; no Android replay uses this fix yet.
A later exact f742 help query in the worktree returns SIGKILL with empty output,
while a read-only host-security popup reports that linux-run execution is
blocked. This identifies that executable's obstruction, not all prior signal
senders or other checkouts. On2026-10-11, the primary checkout's existing
release linux-run help exits0. A normal release build of all six runtime
binaries from d37eda49 also passes there in62s, and its linux-run help exits0
with the required namespace, FD and POSIX-control options. Android replay with
this primary build remains NOT RUN; no security policy or original self-test
is changed.
The2026-10-11 primary snapshot replay at1bf96053 compiles the complete
vendor/AIDL dependency closure and links against the image's recorded
SystemServer classpath (#1314). Its current primary controller removes stale
worktree build paths. The supervisor now observes empty pending PID fields
without aborting the boot (#1315). The full body passes authenticated init
readiness and actual sys.boot_completed=1, then fails at its first original
app_process snapshot command with exit137 and stderr `Killed` (#1316), before
snapshot assertions. The body takes364.40s; the supervisor seals the result
in368.76s with all owned births, namespaces and mounts gone. Same-path runtime
help subsequently exits0. A PID-associated unified-log query finds no
termination sender; the open security popup has no PID/time association.
This is a failed oracle replay, not conformance acceptance or proof that host
security caused this particular termination.
The subsequent bounded syscall/crash diagnostic boots in277.276s and identifies
the actual exception: `Snapshot already closed` at the oracle's creation of a
filtered scope after its parent closes (#1316). The original app_process then
requests SIGKILL against its own PID; the parent shell exits137 naturally,
without reaching the diagnostic90s/16MiB cap. The pinned Android16r1
PackageManagerLocalImpl permits that creation and checks closure on reads.
The vendor snapshot adapter now follows that behavior; corrected full-body
replay passes as qualified below; rebuilt image acceptance remains NOT RUN. Original crash reporting
also reports Binder checkService2 EBADF after app_process has closed Binder
during JNI exception unwinding. Matching original source and the absence of
later Binder ioctls explain this secondary error; #1317 is closed without a
runtime or guest change.
Native stop succeeds and all held births/mounts are independently gone;
diagnostic logs and disposable DATA remain preserved.
The normal faa6423f replay of the snapshot fix fails earlier in boot readiness:
the query reports POSIX close EPROTO/EIO and libdl header mmap ENOENT (#1318).
Its224.69s body and failed cleanup60 remain recorded. Root subsequently
rechecks the owned init birth and its four remaining namespace service births,
ends only those processes and normally ejects the disposable DATA. All283 held
births, namespace members and mounts are gone; failed DATA remains preserved.
The older readiness failure remains separate from the later successful snapshot
replay; rebuilt native image acceptance remains NOT RUN.
POSIX transport errors now record raw Mach status and malformed message
identity/size, and controller retirement errors record the affected actor birth
before preserving the original error. File mmap failures distinguish verity
admission, pinned mapping and cache setup. Four actual POSIX owner/control tests
pass after building their required holder helper; syscall library compilation
passes. The full snapshot replay now uses these diagnostics successfully;
#1318 retains the earlier separately qualified readiness failure.
The clean7a48307b runtime rebuild (all eight runtime/controller binaries) passes
in57.09s and its help exits0. Its first replay is cancelled by an observer
FileNotFoundError while an ephemeral identity file retires (#1315): the
supervisor stop starts before the failing readiness query. Only that replay's
verity/POSIX endpoint errors have this proven observer cause. The observer now
tolerates only such vanished inventory entries, preserving all other failures.
The first corrected-observer replay is explicitly aborted by its disk guard
at333.71s with8,545,263,616bytes free, below the8GiB running floor, before any
Rust panic. Its subsequent verity admission ENOENT, Scudo map failure and
SIGABRT follow that controller stop; they do not establish an independent
owner failure for that replay. The historical failed body348.13s/seal348.74s
and zero owned residue are retained. Redundant .proc payload capture produced
three368MB JSON files; lossless archives preserve them, and current observation
retains actual births/namespaces/credentials without those duplicate dumps.
Failed fixtures now retain unmounted evidence on panic (#1319); cleanup errors
remain distinct. The complete b3a4d1e0 snapshot body passes in389.84s with the
7a48307b runtime and pinned historical Role6bd image: all four original Java
oracles, original assertions/stdout, natural exit0, zero failed/ignored/skipped,
owned births/namespaces/mounts0 and fixture removed (#1316 closed). This proves
the snapshot scope fix, not rebuilt-image, full CTS or app acceptance.
The full preferred backup serialization body passes in313.96s atb958fb5c,
natural exit0, no failures/skips, owned births/namespaces/mounts0. The next
new-setting body completes its reported shared-UID/ABI/ZIP/page-size stages but
is externally stopped at900.02s by its whole-body budget before a Rust panic
(#1320). The interrupted result911.89s is not a semantic pass; no remaining
body was launched after its cleanup marker. Root verifies zero live namespace
members and normally ejects its DATA, preserving the original timeout evidence.
The native-path oracle now batches the same72 input rows in one original ART
process, with fresh original objects and four output fields per row; every
per-case native assertion and missing/extra-row check remains. The full844ade22
replay reaches all original/native comparisons, the72 path rows,48 library
policy cases, GSF scan/copy rollback,16 final flags and the Settings launch;
it fails only in normal cleanup at1407.81s because DATA remains mounted.
This is not a full PASS. Source/timing evidence for59..67 ART calls after the
path stage justifies a2400s bound for this body; boot300s and cleanup60s stay.
The controller now retains exact owned process births, signals individual
PIDs, finishes only its own DATA backing after guest reap, checks actual
detach and writes a run-bound cleanup receipt before reporting success
(#796/#1318). Eight controller tests pass, including a foreign same-group
peer and stale birth; five disk tests pass. A disposable original-image DATA
attach/stop with thee28f1d82 controller passes: the run-bound receipt is ok,
and independent kernel/IORegistry checks find no live owned births,
namespaces, mounts or DATA attachment. This early stop does not prove Android
boot completion. At0b6107a1 all three complete original oracle bodies now pass:
setting adoption293.84s, permission lifecycle296.80s and new-setting1386.24s.
Each exits naturally0 without failed/ignored/skipped cases; owned births,
namespaces and mounts are0, and each fixture is removed. The new-setting
body includes72 path cases,48 library policies, GSF scan/copy rollback,
16 final flags and Settings launch. This qualifies the controller fix and
these comparisons against the pinned historical Role6bd image, not a current
rebuilt native image or full CTS/app acceptance.
The Archive oracle retains bounded per-case stderr progress and separate outer
child wait/EOF observations. The shell controller now also records its inner
linux-run child's kernel birth and raw wait status on failure (#1311).
Host checks distinguish explicit exit137 from SIGKILL and retain the receipt
with an output writer still open (2026-10-28). The original Archive invocation
has not been replayed; its historical exit137 remains unexplained.
The CTS campaign now requires identical runtime, wrapper and selected
JDK/adb/aapt2/helper provenance across both peers. Its Rust process owner
uses actual birth-checked positive PIDs and foreground adb; six lifecycle
tests and Python/Bash syntax gates pass. Actual harness admission and the
complete66-module paired campaign remain unrun (#1321/#1322/#1323).
Current C completion explicitly
defers games and Play Store catalog transactions per the user (#704/#1273);
other CTS/app/template/rollback gates remain required.
The first template on the matched Native image completes settings in110.3s,
boot in250.1s and permissions in256.6s and publishes70 mandatory files.
Actual dumpsys reports package and package_native owned by guest initPID1,
paired with the authenticated host init birth. All70 copied payloads match
bytes,mode,mtime andxattrs, and owned processes,namespaces and mounts are
gone. A second unchanged-cohort Native run reaches settings in125.77s but
fails the300-second boot/permission limit without publishing a template;
its owned resources are also gone. An isolated third run completes boot
in247.8s and permissions in254.6s; all70 copied files match bytes,mode,mtime
andxattrs and all owned resources are released. Strict first/third comparison
fails four XML files: roles primary/reserve differ in packagesHash, and
user0 package restrictions primary/reserve differ in five CE/DE inode values.
packages.xml matches. All five changed inode fields on each side bind to
their actual package CE/DE directories on the retained read-only raw DATA
volumes (10/10). The fields remain checked; hash preimages and consumer
inode rebinding remain unverified. The matched Original template attempt
captures settings in193.1s but fails the unchanged300-second limit without
boot completion, permission capture or publication. Matched Original parity
is NOT RUN; partial settings do not substitute for a template. Matched Original/template parity,
rollback, apps and full66CTS remain
unproven. The instrumented Original parcel replay also fails boot-query
readiness before launching its oracle; its progress checks are NOT RUN.
The UID1000-only vendor diagnostic now calls the original
RoleServicePlatformHelperImpl.computePackageStateHash on the live Context
and package/user owners (#1306). Its appended AIDL codes, full vendor
Java/D8/original linkage and regenerated Rust caller compilation pass;
denied/missing owners fail. The same 6bd vendor capability is deployed in
both controlled read-only f742 images, with all eight installed vendor files
matching in SHA, mode and mtime. The native host source exposes a UID1000-only
Binder dump requiring a regular output FD; four host guard tests pass,
including unread-pipe rejection and writer release. Actual unchanged-state
stored-hash binding and execution of the new DUMP runtime remain NOT RUN.
Existing template hashes are preserved.
On the frozen d8ca9469 runtime, a corrected matched Original readiness
probe observes boot completion in222.0s. Standard key authorization, the
isolated host ADB server and device connection pass, but the first actual
adbd exec-out getprop exceeds its15-second probe limit without output
(#1227); svc and full66 are NOT RUN. All owned processes, listeners and
DATA attachments are released. The previous attempt stopped at a host
server invocation error and used a mismatched readiness root; its results
remain qualified harness diagnostics.
Both successful current Native templates pass offline checks of all54
OAT/VDEX pairs and66 DEX entries against the actual source DEX, including
OAT259 verify-filter checksums. All270 corrupted-input controls reject;
ASIF hashes remain unchanged and owned read-only mounts are detached.
Boot-image aggregate checksum, loader context resolution and actual ART
loading remain NOT RUN.
The isolated original-adbd owner diagnostic distinguishes raw shell-v2
from exec-out's PTY path: raw SDK query returns36/exit0 in1.19s, while
exec-out times out at15s with no output. The child writes three bytes and
the parent's exec-error socket returns EOF, but PTY epoll MOD enters
without returning (#1309). Its eager spare-watch drop occurs under the
same lifecycle lock used by private FD retirement. The spare watch now
survives until the lock is released; actual typed PTY ADD/MOD/DEL,
subsequent I/O and hangup checks pass. The whole-source f742ab18 original
adbd replay now returns SDK36 and exits0 naturally through raw shell-v2
in1.274s and PTY exec-out in1.365s, with MOD return, master read and HUP/DEL
observed. All owned resources are released. This closes the kernel owner
defect; its --only diagnostic does not establish full boot/svc/CTS acceptance.
Binder public close now flushes existing loopers independently of final
description release (#1307), preserving pinned ioctl references and queued
transactions. Hidden/duplicate Binder lookup uses its actual descriptor
(#1308); replaced-target flush errors remain diagnostic without changing
successful dup3, while ordinary close errors remain errors. Focused driver,
Mach transport and alias/close checks pass; actual app_process natural-exit
acceptance remains unverified.
The full66 CTS runner's comparison now reconstructs the same staged-install
host-tool module argument as execution (#1305). Ten host comparison checks
pass, including refusal of missing,changed and foreign selectors and
incomplete campaigns. This is harness verification, not CTS execution.
Three collector regressions now pass against the unchanged, recovered official
Original/Native XML and owning wrapper logs in an isolated target overlay.
They verify association only; historical CTS results remain separate.
A later diagnostic invokes no readiness query before its300-second
readiness failure, then exceeds60-second stop and aborts from a shared
Boot::Drop double panic (#1297). Owned processes and mounts are normally
cleaned by the supervisor. Shared cleanup now bounds its directly spawned
stop child to60 seconds, records status/stdout/stderr and preserves the
original failure during unwinding. Data is retained after cleanup failure
or a live mount; ordinary cleanup failures remain test failures. Three
actual Darwin child/mount/unwind checks pass. Android cleanup replay is
not yet rerun after the user-approved execution-policy exception.
Shared fixture clients now enter the authenticated namespace as root and
use the authored credential launcher to drop real UID/GID/groups/caps
before the original program (#1282). The17 nonzero call sites preserve
stdin and inherited FDs; three Binder overrides precede the launcher.
Staged helper type, mode, guest ownership and bytes are revalidated per
call, and compilation has a30-second bound. Two target host boundary tests
and pinned NDK compilation pass; actual affected Android bodies require
replay. The duplicate DataLoaderParams compile declaration is selected
through the existing replacement list (#1295); exact javac/D8/original
framework linkage passes without changing oracle assertions.
The Settings restrictions writer now emits its actual default-apps owner,
including the empty container and pending browser, on initial and later
writes (#1270). Two actual fresh/recovered Store write-and-reread tests pass
with existing browser and extension state preserved. This correction also
requires new runtime replay; earlier XML differences remain failure evidence.
Pending browser edits now retain a separate last-restored/committed
restrictions baseline (#1275), so a legitimate in-memory change no longer
looks like a foreign disk mutation. Nine focused lifecycle tests pass,
including actual write failures, committed reserve failure, recovery and
foreign-file rejection. Runtime replay with this correction is not run.
The a4 production replay containing the global writer and shutdown changes
fails the unchanged300-second constructor gate: no constructor settings,
post-boot permissions, boot completion or template is obtained. Repeated
scan epochs are observed; the attempted logcat read followed guest cleanup
and returned no-running-guest, so the actual constructor exception is not
recovered. This replay does not prove global parity or Android detach fixes.
Its owned processes and remaining ASIF attachment are normally cleaned.
The next63 replay captures the actual constructor exception while live:
the keyset-only writer rejects permission trees/definitions and domain state
as unrelated changes, because those global serializers have not yet run.
It also fails the unchanged300-second gate with no published template.
The source now applies the validated global owners before keyset validation,
retaining the full keyset and whole-document guards (#1271). A formal
versioned-keyset fresh/restored Store regression reproduces the original
failure and passes after this ordering change, preserving all keyset state
on write and reopening. Actual corrected42 replay now captures constructor
epoch12/controller330000000, reaches boot237.9 seconds and permissions244.5
seconds, and publishes70 required files. All70 source-copy bytes, modes,
xattrs and mtimes match. Its actual packages.xml contains1492 permission
definitions plus one permission tree, both domain sections and the actual
default-apps container; post-boot runtime XML remains0 package/16 shared-user/
0 permission rows. A new matched original/native pair is not run. Guest-init
still dissents during DATA detach (#1266), and the producer detaches after
it exits; shutdown acceptance remains failed despite the bootstrap fix.
All owned processes and readonly mounts are normally cleaned.
The archive factory also held strong installer backreferences through its
removal policy and Drafts operations, forming NativeOwners/Archiver/Removal
cycles that retain the actual Settings Store (#1266). Those backreferences
now use explicit Weak ownership and report a typed closed-owner error after
retirement. A real graph fixture passes live policy/draft operations, retired
errors and Store/three claim-FD release with an external System reference.
Actual4bb replay with this additional correction boots in235.2 seconds,
captures permissions at241.0 seconds and publishes70 required files with
all copied bytes/modes/xattrs/mtimes preserved. Guest-init reports no
self-dissent and the producer reports no left-attached volume. Exact owned
PID births, namespace members and ASIF attachments are absent after normal
cleanup. Four closing IPC transport errors remain separately recorded;
they do not retain the data volume. Matched Original parity, a second native
run, compiled/consumer checks and full CTS acceptance remain not run.
The earlier63-file publication remains invalid evidence. Actual b04 shutdown
observation finds permission-directory/main/reserve descriptors still open
before and after native stop and at self-dissent (#1266); the producer
detaches only after guest-init exits. The source now retires the attached
bootstrap for both constructor paths: BootSession stores its Runtime outside
NativeServices' separate runtime slot, so the former slot condition skipped
cleanup. A real attached Store regression fails before the fix and passes
after it, closing all three claim FDs even with an external System reference;
two focused shutdown tests pass. Actual Android detach with this correction
is not yet run. The earlier frozen XML
differences are not relabeled as resolved.
Twelve actual CE/DE directory references in its source boot images match
their inode values through the real guest path-map; differing integer values
are not ignored or rewritten. Consumer recreation/rebinding remains unverified.
Both earlier interrupted full66
attempts invoked zero tests and were cleaned up; their evidence is preserved.
Kernfs area encoding is retained instead of being imported as writable. Actual
original-bionic fork/NEWNS, two-process view, mountinfo and parent-exit proofs
pass. Combined guest-init: 27 pass, zero fail; storage: 60 pass, zero fail. The
combined ABI gate is not green: 243 pass and two Binder/socket failures remain
under separate owner review. New image CTS and #1236 replay remain NOT RUN.
