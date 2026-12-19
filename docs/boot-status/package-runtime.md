# File locking, runtime behavior and Binder transport

[Boot status](../boot-status.md) · [PackageManager evidence](packages.md)

Concurrent close mediation drains nonblocking record-lock operations instead
of cancelling them with EINTR, and preserves sleeping F_SETLKW operations and
their backing registrations (#2394). Ticket admission covers dispatch; reply
waits and native queue backpressure have no guest-visible deadline, and the
controller no longer rejects requests at an arbitrary concurrency cutoff.
A deterministic shared-range F_SETLK/close schedule reproduced host EINTR;
the close, retained-waiter and queue-pressure regressions pass. The six-process
shared/pending/reserved/exclusive stress program compiles with the pinned NDK
and passes 50 native macOS runs with four CPU-load workers. Four SQLite launches,
including two with four CPU-load workers, and both NDK lock tests stop before
guest execution:
Mach registration reports EADDRINUSE, and a direct native registration check
returns bootstrap status 1100 (BOOTSTRAP_NOT_PRIVILEGED). Native broker and
linux-abi close integration checks stop at the same registration boundary.
SQLite's reported disk I/O error has not been reproduced or verified fixed
here; no guest integration pass or guest boot is claimed (2026-10-29).
The initial coherent image build completed 27 nodes but boot-image/oat workers
failed to execute dex2oat/profman with ENOENT. Their ordinary scratch path-map
has neither a proof-store locator nor a native coordinator owner. Optional
configuration now applies only when both entries are absent; declared, dangling
or malformed stores remain errors. Its focused owner-configuration check passes,
and actual unchanged profman profile extraction exits successfully with 1,078
output lines. The original-PMS derived image rebuild then completes with four
rebuilt nodes, 29 fresh nodes and no failures (51.5 seconds). Native-C image
staging uses the same committed source and retains its explicit native service activation.
Its build completes with 29 rebuilt nodes, four fresh nodes and no failures
(123.2 seconds). Both images have verified overlay receipts and share a detached,
read-only common host runtime. The first empty-data native template stops before
guest launch because its long runtime control socket exceeds Darwin SUN_LEN.
A short-output replay passes that setup, then stops during init signal collection:
Darwin returns EINVAL even for read-only sigaction queries on SIGKILL/SIGSTOP
(#1200). These uncatchable dispositions are now excluded, and all 26 guest-init library
checks pass. A fresh short-path diagnostic replay publishes native init PID
readiness and starts eight original guest services, then times out after 300
seconds with settings, permission capture and boot completion all absent. An
actual read-only vdc trace waits for servicemanager.ready; all owned boot/display
processes are gone after the failed template. The separate long-runtime
control owner now allocates a retained private short native directory (#1201);
authenticated attach, admission, real ENABLE publication and explicit/Drop
cleanup pass against a runtime path beyond SUN_LEN. A separate bounded syscall-
traced boot reaches zygote-start and launches 26 guest services, but an untraced
readiness failure remains unresolved (#1203); tracing is not an acceptance fix.
Its processes are reaped. The coherent corrected host rebuild completes five
nodes with four fresh nodes and no failures in 63.1 seconds. A detached common
runtime records all five actual binary hashes. Its fresh long-output native
template still times out at 300 seconds before readiness; no terminal socket
cleanup errors occur. Short raw runs can progress without syscall tracing, so
trace alone is not the distinguishing cause. Their multiple complete/partial
boot reports are consistent with native init's explicit same-PID reboot exec.
The CLI now reports the actual reboot request and fatal reason even in quiet
mode; the new runtime replay must identify that request (#1203). No template
is published or counted from these diagnostics. Darwin terminal socket shutdown can return ENOTCONN
without discarding queued rights (#1202). The native owner now drains actual
recvmsg rights to EOF under private descriptor admission, with bounded retries
only before consumption. The five-by-1,000 concurrent close regression passes;
the full storage suite passes 53/0 with three ignored and the host suite 50/0.
The actual original setprop property transport exposes a separate generic socket
I/O regression (#1204): connect succeeds, then writev returns EBADF. File I/O
had already captured a guest-authorized pin but passed its private alias through
a second guest-FD admission. Socket read/write now borrow that retained pin,
without publishing private aliases. Two actual scalar/vector/offset-minus-one
and close/reuse checks pass, including hidden-FD rejection; the full default-
parallel ABI suite passes 234/0 with thirteen ignored. The rebuilt immutable runtime passes the original, untraced setprop/getprop
and bionic serial proof at both short and deep socket paths: real peer
PID/UID, publication, response and file/guest values/serials agree. A repeat
against the immutable `aee732eb` runtime passes both 82-byte and 281-byte
paths (one actual integration test, 1.61 seconds). The fresh
long-output native template now advances to the BPF stage but repeatedly
requests reboot,bpfloader-failed (#1206). The original netbpfload launches
successfully, then aborts via bionic fdsan when a returned BPF object FD is
rejected by generic close as EBADF. A bounded original trace verifies OBJ_GET
returns FD11, no intervening close, then close(11) fails and fdsan reports
double-close. BPF FD producers lacked guest publication. The owner now initializes map,
program and BTF objects privately, then publishes a new CLOEXEC guest duplicate
under lifecycle admission. Input object commands retain the admitted pin, and
invalid info buffers return EFAULT. Three focused object/pin/reopen/close and
error-cleanup checks pass. A concurrent raw rights receipt intentionally lacking
CLOEXEC is tested in a fresh kernel process, preserving the actual EOF assertion
without unrelated helper inheritance. The coherent default-parallel ABI suite
passes 235/0 with thirteen ignored. The rebuilt original netbpfload completes its load stage: actual
bpf.progs_loaded is 1 and original loader logs contain the pinned maps/programs.
The fresh empty-data native boot launches 69 services without the former BPF
reboot, but reaches 300 seconds with no settings capture, permission capture or
sys.boot_completed. The captured zygote SIGKILLs follow the original restart chain: composer
exits 1, its onrestart restarts SurfaceFlinger, and that onrestart restarts
zygote (#1210). Actual managed compositor syscall logs show display event
read(fd4,32) returns EBADF after a successful display handshake and service
registration. The host-call event FD had no guest publication. Its owner now
retains the native connection privately, allocates real socket identity at
creation, and publishes only a new guest duplicate. A real native HELLO/WINDOWS
proof passes unchanged 32-byte events through guest read/poll/stat/close and
rejects the private original. Standalone original zygote using copied boot
linker configuration and classpaths also reaches ART threads and remains live
through its 15-second diagnostic bound; this is not native boot acceptance.
The memory watcher (#1211) and Bluetooth wake (#1212) had the same missing
publication pattern. Both now use private endpoints and lifecycle-protected
guest handoff, including fork-child hook setup. Actual guest pipe IO/private
denial checks pass for memory and an injected Bluetooth backend (no physical
radio claim). The coherent default-parallel ABI suite passes 238/0 with thirteen
ignored. The rebuilt managed composer remains connected with native vsync delivery;
zygote completes 18,367-class preload and accepts command sockets. SystemServer
fork then fails with Broken pipe (#1213). A real 257-inode owner probe reproduces
that error before any child spawn: the old per-inode fork lease opens more than
the admission listener's 256-worker cap. Fork admission now sends one typed vector
on one authenticated connection and reserves the whole set atomically. Real
257-inode abort/EOF, malformed vector, complete-child handoff and missing-one-
child rejection checks pass. The default-parallel suites pass storage 57/0 with
three ignored and ABI 238/0 with thirteen ignored. Final-close lease fixtures
run in fresh processes to exclude unrelated raw-fork aliases while retaining
the original actual lock/close assertions. The rebuilt batch protocol runtime
(`aee732eb`) launches 69 services in a fresh native empty-data template attempt,
but reaches the 300-second bound without settings/permission captures or
`sys.boot_completed`. Its zygote log reports failed fork descriptor inheritance
for descriptors starting at 10240. A separate managed repetition captures
repeated netd aborts in the original `DnsProxyListener` constructor before the
original BPF loader publishes its configuration map (#1214). The replacement
netd now waits for the real `bpf.progs_loaded=1` property before original DNS
resolver initialization, restoring the pinned startup dependency. Android
compilation and two readiness-loop checks pass; actual resolver startup with
this change remains unverified. The managed repetition does spawn a SystemServer child, which reaches original
zygote JNI specialization and aborts when `createProcessGroup` finds no
initialized cgroup controller and tries `/system/uid_1000` on the read-only
system filesystem. The original libprocessgroup first fails to read
`/proc/mounts`: procfs symlink resolution omitted the dynamic mount-table node.
That owner now resolves the link through the actual process mount namespace;
a focused test verifies equality with `/proc/self/mounts`, live mount addition
and removal, unchanged readlink and write rejection (#1215). The committed
`6ba935d0` C snapshot builds coherently (22 built, 11 fresh, zero failed;
57.4 seconds). A new disposable managed boot reaches `sys.boot_completed=1`
and original SystemServer boot phase 1000. Original shell reads both mounts
paths with the actual cgroup2 entry; `netd` is found after real BPF readiness.
`dumpsys --pid package` and `package_native` return native init PID 1, while
`activity` returns original SystemServer PID 43196. This isolated C diagnostic
runtime is not the final matched CTS cohort. GMS persistent reports an ANR
after boot. A cold original Settings launch returns `Status: timeout` after
21.284 seconds; the original ActivityTaskManager subsequently reports it
displayed and fully drawn after 23.598 seconds. Media and Google companion
processes also report ANRs. This is observed rendering, not a passing bounded
launch or functional app acceptance. A second fresh managed C diagnostic with
the existing Binder trace enabled reaches boot completion and cold-launches
Settings with `Status: ok` (TotalTime 14.291 seconds, WaitTime 14.294 seconds).
Its actual transaction graph attributes the 15-second startup lifecycle wait
to the delivered original Java dexopt callback; sampled native PM delivery is
sub-millisecond rather than a saturated native queue. This does not establish
idle GMS stability, functional Settings checks, comparative performance,
matched CTS or template acceptance. Both owned diagnostic boots and displays
terminate and are reaped normally. Fork inheritance now captures only canonical
guest descriptors and explicit private owner receipts instead of enumerating
every host descriptor. Spawn aliases stay below Darwin OPEN_MAX; high private
targets are restored before runtime allocation, with fallible actions and
rollback. Event/timer/inotify, ptrace, sync-fence and vfork private endpoints
retain their actual owners; closing them clears visibility before slot reuse.
An inotify watch now owns and closes its watch/entry descriptors on Drop.
Two actual spawned-child tests verify private high-slot IO, guest flags/close,
event/timer/inotify behavior, pending fences, closed-slot reuse and vfork parent
blocking until real child exec/exit. Both parents verify child completion
receipts. The coherent default-parallel ABI suite passes 241/0 with fifteen
ignored, including two controlled helpers executed by their parent tests.
The rebuilt runtime and full matched acceptance remain pending. Original Perfetto traced_probes
asserts after a stdout pipe close returns EBADF (#1207); both standalone and
managed syscall-traced repetitions succeed, and a real active-POSIX-holder
buffered pipe EOF/close proof passes, so POSIX presence alone is not the cause.
Native accepted-then-closed verity transport sockets produce EINVAL while setting
timeouts before peer authentication (#1208). Authentication now precedes setup,
with actual ENOTCONN for a disconnected peer and no admission-policy relaxation.
Closed-peer and authenticated transfer checks pass; storage passes 54/0 with
three ignored. These transport proofs do not establish the zygote failure cause.
Broader BPF execution/hook gaps remain #202. Full image/CTS acceptance remains pending.
Darwin GC also flushes message-only socket references behind live unregistered
receive queues under concurrency (#1191). The class5 carrier now uses a regular
inode/OFD lease; the native backing is retained exactly while that lease remains
in an actual queued/imported descriptor. Completed synchronous drain releases
retired backing. Native host tests pass 50/0, and the focused guest syscall
fixture passes real 4-by-4 concurrent init/refresh, I/O, reexport and immediate
EOF after queued discard. The full ABI default-parallel suite passes 231/0
with thirteen ignored definitions. Each invoked subprocess helper verifies its
actual execution; unexecuted ignored definitions remain not run.
Private SCM receivers and Mach fileport conversions now set CLOEXEC before
retaining their descriptors; real exec-child checks prove final backing/writer
release while that child is still alive (#1194). The source host all-targets
compile check passes. The storage default-parallel suite passes 50/0 with three ignored definitions;
controlled helpers are checked for actual execution. Raw-fork ownership fixtures
create their resources in separate exec processes so unrelated tests cannot
inherit socket/lease references. No test-suite serialization was used.
Concurrent verified reads exposed native lock-node openat(O_CREAT) returning
ENOENT during simultaneous opens of a retained existing directory (#1186).
Atomic existing-open/create-exclusive admission with a bounded EEXIST reopen
fixes the actual race; seven primitive checks and the strict four-thread
duplicate verified-read/position test pass without skips. No filesystem error
is swallowed or converted to successful admission.
Original AppSecurity's thirty fs-verity failures (#226) were recorded while
FS_IOC_ENABLE_VERITY answered ENOTTY; their replay against the current ENABLE is
pending. A shared storage core streams Merkle construction, measures from a fixed
header, authenticates returned bytes and binds durable metadata to actual inode
incarnation. Nine focused checks plus a real short-read temporary cleanup
regression pass; five actual writer/enable/alias/fork/crash/SCM lease checks pass.
FS_IOC_GETFLAGS and FS_IOC_SETFLAGS answer regular files and directories with
ext4's rules where statfs reports ext4 and shmem's on tmpfs and memfd; device nodes
(ashmem, dma-buf), procfs, sysfs, selinuxfs, cgroup and bpf answer ENOTTY as on Linux.
Flags are the host's immutable and append-only flags, fs-verity and fscrypt's
`FS_ENCRYPT_FL` (also `STATX_ATTR_ENCRYPTED`); only immutable is
settable (on ext4, with CAP_LINUX_IMMUTABLE), since Darwin's append-only refuses a
touch Linux allows, and changing any other flag, casefold among them, is EOPNOTSUPP.
An immutable or append-only inode refuses chmod, chown and xattr writes with EPERM. Shared private
descriptor wrappers now enter owner serialization before allocation and close the
actual FD before releasing its hidden role; registered carrier extraction cannot
detach that role. One genuine isolated lifecycle test and five lease regressions
pass without skips. ABI startup registration and complete descriptor publication/
pinning remain required; callbacks alone do not protect raw syscall races. Native init now
records a versioned locator for persistent inode proofs outside mapped /data; a
real disposable-layout test verifies runtime reset preserves the store, custom
runtime layout resolves it correctly, and foreign symlinks are rejected.
The original staged-install baseline also cannot execute its Linux x86_64
deapexer helpers on Darwin (#1166). A nonboot build node now produces pinned
original AOSP deapexer/protobuf with real Darwin arm64 debugfs and fsck.erofs,
using isolated pinned source copies and statically linked compression libraries.
Actual ext4 and EROFS LZ4/LZMA/ZSTD/deflate extraction preserves content, modes
and symlinks; corrupt inputs reject, and an unchanged original APEX extracts
successfully. Provenance and validation receipts retain input/output hashes.
The pinned original Tradefed module metadata option selects a detached Darwin
host-tool ZIP through its actual dependency resolver; a real Java fixture and
selected-bundle original APEX extraction pass. CLI selection records component,
Python runtime, original dependency and selected dependency hashes. Four focused
selection checks and six existing comparison checks pass. Affected official CTS
replay remains pending; no official CTS archive, JAR, APK or image is modified.
The native network validation discrepancy exposes original DnsResolver socket
fchown failing with EINVAL before its address-family source probe (#1162). Socket
allocation now owns durable Linux sockfs UID/GID/mode keyed by the retained
Darwin socket cookie, including native init-created inherited sockets. Actual
fstat/fchown, duplicate/SCM transfer and guest fork preserve that inode owner;
unknown unregistered adoption fails explicitly. Four focused checks pass with
no skips, including a different-UID SCM receiver denied foreign chown and native
init socket inode ownership distinct from its bound pathname. Actual network
validation on the newly deployed runtime remains pending.
An identical-signed-bytes executable control runs original sh successfully from
a new vnode while the frozen original executable path dies before main. This
narrows #1146 to executable publication/vnode generation behavior; it does not
prove a permission workaround or a resolved reboot. The host build graph now
compiles to a private Cargo directory and publishes detached executable inodes
by atomic rename at the existing public CLI paths. Four focused checks pass,
including actual signed Mach-O verification/execution and retention of an old
open generation. This fixes publication lifetime ownership, not a proven Darwin
denial mechanism or a complete boot-cohort upgrade (#1146). Originals and frozen CTS
binary bytes remain unchanged; controls are cleaned after verification. Latest whole native library verification
passes 805/0, eleven ignored; the ignored cases are not counted as run. Original PMS on a cloned native
data image boots, preserves Chrome/Calculator UIDs and APK paths/permissions,
launches Chrome cold in 1517ms and renders example.com without observed ANR.
The historical original campaigns each record Parsing 11/0, Preferred 2/0
and PackageSetting 2/0, but their image receipts differ from the current image.
A fresh final original 66-module campaign now runs against frozen inputs with
new disposable data, preserved binary/image/template SHA provenance and
first-boot evidence. Its first boot completes in 52.645s; no module outcome
is claimed until the official XML and campaign receipt complete.
C14 passed shared and nonshared APEX permission UID handling.
The absent projection requires matching parsed APEX name/path and uid -1;
ordinary missing owners still fail, and the focused regression passes.
C12 passed the pinned Settings suspension
policy connection; C11 passed separate restriction/Settings APEX inventories.
The compressed-stub factory runtime retention fix passed controlled C10/C11.
Focused restriction inventory and factory code/sparse-user retention regressions
both pass. Full native unit verification passes 785 tests, zero failures, with
eight ignored tests still not run.
The host parsing module has run and failed; full C CTS/app acceptance
remains incomplete.
On the M4 C branch, the native Binder
endpoint has source bodies and dispatches for all 298 public methods across
IPackageManager (224), Native (14), Installer (26) and Session (34). The source
owner inventory records 192 conditionally connected methods and 106 partial;
no public-method producer factory is entirely absent. The full C handoff and
runtime activation reach boot completion in controlled C46. Image,
app-data, permission, staged/stream and completion producers are being integrated.
The post-scan runtime constructor now calls the native persistence, installer,
preferred, archive, metadata, mutation, maintenance, verification and user owners
in one sequence and retains their workers. Native mutation reservations apply
original consumer records through the shared Store's persistence/publication gate.
The install environment now has one production callback owner path; app-data,
permission reservation metadata and query publication are constructed together,
without rebinding a second owner in pipeline attachment. Historical SessionInfo
transport uses typed arrays so Binder and FD capability tables survive delivery.
NativeServices now retains that runtime and can publish bootstrap-bound native
endpoints under `package` and `package_native` after assembly; partial construction
and shutdown detach the owner before worker teardown. This entry is not invoked
by the image's current boot path. Initial scan and Java BootstrapFactory source
are connected through generated BootSession dispatch and a native service-host
begin entry. The native entry now derives boot policy/resources from retained original
leaves after UM creation, retains actual Settings readers, and applies accepted
scan facts before runtime construction. Production Java factory assembly
remains under integration; the default image does not invoke this
entry and activation is incomplete. The original PMS still runs.
guest-init now recognizes an explicit `package` native-service request and
provides its canonical image/mounted data owner without publishing package
endpoints early. The default native-services manifest does not request it.
Compressed system stub admission now runs native gzip extraction, ABI library
copy and signed full-code scanning before Capture. It retains the same
destination receipt owner through runtime and invokes original F2fs release
on only those owned paths before systemReady. Controlled C10 boot passes compressed-stub runtime completion; full service
publication and CTS/app acceptance remain unverified.
The native initial scan now separates admitted raw code/Settings visibility from
permission-projected Capture construction. The raw graph remains available to
the original permission owner's startup queries while the projection is consumed
once outside its mutex. This is implemented source, with no live boot evidence.
The web-instant Settings watcher now publishes its actual UM-scoped disabled
map into immutable native capture generations; boot-state records read the
requested retained capture, rather than a mutable current-policy fallback.
The latest source inventory finds concrete producer bodies for Computer 153/153
and Internal 134/134; production Java construction and capture attachment
are still being connected, so these are not validated running interfaces.
These counts are source progress,
not boot or conformance results. Implementation has moved to consolidated
build and test verification; original-image linkage and C acceptance remain
unproven. Native-interface
audio playback capture reads actual visible ApplicationInfo flags; the module
metadata provider getter reads its configured owner. Shared/declared library consumers, paths, APEX directories, protected
broadcasts, initial non-stopped packages, sandbox name, user stopped/suspended/
quarantined state, harmful warnings and app metadata source are exposed. Activity
filter enumeration uses registered filters with current MIME groups in manifest
order. Permission-controller selection is explicit at the complete policy gate;
unselected captures reject that getter. Library equal-hash ordering follows the registry owner insertion order (#992).
Module-provider XML and selected-language scalar resources are decoded from the
accepted provider APK; overlays, isolated splits and styled labels remain #993. App metadata missing-package errors
now preserve the original ParcelableException cause and envelope. Generic opaque
exception payloads reject Binder/FD objects until a capability owner exists;
class/message bytes are forwarded without native class lookup. Three binder-host
envelope/capability refusal tests pass. Actual original
Parcel reading and reverse write/decode/rewrite pass in the full package oracle
(103.62s, no skips), including suspension extras, all 128 page-size compatibility
flag combinations against original framework strings, provider XML/text/APEX module values and
ArrayMap equal-hash insertion order. That comparison exposed a common reply helper that rebuilt exceptions
from only code/message; it now retains the complete exception.
SystemConfig UID permission assignments use actual bionic/partition UID names and
exact UID values; they do not grant root unconditionally. Missing external owners remain
explicitly unsupported (#987). Splash-theme, minimum-aspect and update-available
setters use an installed disk owner, validate the exact generation, prepare a
complete replacement, persist, publish committed changes and invalidate the
original package-info cache outside the publication lock. Old captures remain
immutable. Harmful-warning and installer-owned category-hint setters use the same durable
publication owner; warning text consumes original spans before persisting its
string, and category no-ops keep the current generation. Update ownership can
be relinquished by its actual owner, system or shell; a removed owner is a no-op
and original root has no exemption. Durable settings preserve installer fields. Shell-debugging policy
now comes from a current UM-only leaf, independent of DPM startup, for harmful
warning reads/writes. Each call checks the retained bootstrap before publication. Scalar request decisions now run after acquiring the installed disk
owner, against the latest generation. Concurrent splash/aspect setters both
persist and publish, with two version updates and cache invalidations (#989). Enabled/stopped/MIME
decisions and persistence exist, but their required effects are not connected
(#988). Installer/session state and pinned metadata codecs exist with explicit
policy/storage/callback owner contracts. A retained bootstrap can install a native
installer Binder with real session storage, five oneway callbacks and per-call
original UM/DPM policy reads. It handles 15 of 26 top-level methods and 29 of 34
session methods; default publication and durable install/commit recovery remain
#986. FileBridge shutdown now carries cancellation with each worker's server
socket, independently of session registration and client EOF (#2415, #1617
item 1). Removed-session and leaked-dup guard-drop checks, incomplete-payload
error handling and the original native FileBridge transfer pass together in
200 alarm-bounded rounds (1,400 passes). The installer lib cohort has 110
passes and one SDM pipeline test blocked by the original image's lock-file
sandbox denial; no missing-input skips or guest boot (2026-10-31).
The original policy/FileBridge oracle passes in 20.16s without skips using
fixture UM/DPM owners and the original FileBridge output stream. A separate
original ART test passes in 57.66s with an explicit native true-mode writer:
Binder imports its typed proxy FD, writes and reads back 17,003 bytes, duplicates
its shared offset, transfers and retransfers it through original SCM_RIGHTS,
executes a new original ART process image with the inherited capability and
rejects every writer with EPERM after abandon.
Host fork-receipt tests verify the proxy class before registry refresh, child
I/O and revocation, and independent last-close references (#1005, 2026-10-28).
The fork SCM re-export test compiles but its fixture and the existing SCM
fixture are blocked here by `bootstrap_check_in` returning `0x44c`; no guest
boot was run.
The image selector remains unchanged; this is not default installer publication. This does not prove live SystemServer policy or SELinux
restorecon. The complete derived-image build passes (118.5s, 12 rebuilt/30 fresh nodes); the original
first-system-scan test passes all six restart cases (174.25s, no skips). Session names, real read-only file descriptors, split markers, sealing, transfer
and loader metadata use concrete stage/record owners; child graphs persist and
recover. Thirty-five installer owner tests pass; APKLite projection has two passing tests.
Domain limits and APKLite platform inputs require their original owner bindings. Legal guest symlink and complete virtual
credential/mode handling remain #1001; host symlinks are refused. Other FD-bearing
installer records reject before allocation until their capabilities are owned. Actual original ART
comparison passes five SessionParams/SessionInfo cases (20.47s), including nullable
fields, maps, three URI classes, DataLoader, inline Bitmap and populated Gainmap.
The comparison found and fixed the Java Bitmap gainmap tail; related
notification/media codec work is #991.
A read-only native publication page now accompanies facade captures. Native
publication release-stores its version before returning; bootstrap teardown clears
it. Java reads with acquire ordering, refreshes only on version changes and keeps
old snapshot scopes. Host tests verify read-only fd transport and mutation-driven
version changes. A separate system-only IPackageComputer lease retains the exact
capture after the scan lease closes and newer versions publish. Typed metadata
queries keep actual caller UID (permissions) separate from filter UID (visibility).
Unused scan leases release their query capture without creating a child endpoint;
claimed endpoints release their graph on close. Java Data/Store/scope reference
counts keep an old computer alive until the last owning scope closes. This is a
typed adapter with 22 private Binder methods. Concrete facades match the actual
image API (153 Computer declarations and 134 abstract PackageManagerInternal
methods); unbound methods require explicit typed owners. The retained IPM query
transport refuses writes. Full facade lifecycle integration remains incomplete. Names normalize through the captured
rename table and visible library owner; UID target SDK uses actual retained/shared
UID owners. A paged, version-bound UID registry supplies current, shared and
retained slots; Java getters do not infer those selections from names. The
integrated service units pass 688 tests (six input-dependent tests
not run); the explicit retained native scan passes in 2.33s without skips.
Its public UID/name/instant/SDK/installer calls and explicit uninstall filtering
are implemented separately from internal UID lookup (no public user/flag checks)
and original caller-based name normalization. Java internal read helpers use
captured parsed code/state and preserve their distinct defaults.
The full derived-image build passes with 9 rebuilt/33 fresh nodes and no failures.
Native registration state preserves instrumentation/property/provider collision
order and normalized provider authority aliases across capture publication and
scalar updates (#997/#999/#1000). Provider PackageInfo/facade base normalization
remains #1002; profile AppOps preflight remains #998. Concrete installer policy,
AtomicFile session XML and stage owners now create/open/list/recover/abandon real
sessions with mandatory creation metadata and SELinux label providers. Inode/byte
claims reject external replacement, post-rename failures report committed state,
and recovery denial overrides grants independently of XML ordering. Nineteen
focused installer tests pass, including same-byte/inode substitution refusal,
committed claim-refresh failure and grant/deny order/legacy priority; complete live policy, callback ownership, async
persistence, original XML interoperability and install/commit remain #986.
Original ART installer codecs pass five cases (20.47s). The complete original
first-system-scan passes (184.79s), including snapshot/version-page/expanded Java
Computer adapter assertions and all six reused-data native-file restarts with unchanged
120s bounds. Earlier restart failures (#990) coincided with host free space below
the syscall layer's 1GiB write reserve and repeated keystore exits. Removing 24.7GiB
of verified inactive task-owned test images cleared the failures without changing
settings/guest code. APFS TRIM retention remains #771. These are component/native-file
checks; native default, full SystemServer facade, CTS and app gates remain
incomplete (#798). The native Store retains the original ABX restriction
file backup/reserve and system ownership protocol.
Two original-PMS boots on disposable native-written data (2026-10-02)
reached `sys.boot_completed=1`: Settings read as disabled (`enabled=2`),
then after a native reset to default, Settings launched successfully
(`am start -W`, 85 ms). This checks file compatibility; the native
PackageManager service and SystemServer facade are not activated. The
native restrictions reader retains each suspension's owner, original dialog
fields, quarantine flag and typed PersistableBundle extras, including the
legacy format (#706). Extras retain scalar/array types, nested bundles,
nullable keys/string-array slots and raw double bits. XML errors preserve
previously read SuspendParams fields; runtime errors escape. User ownership
is resolved with an explicit cross-user image policy before duplicate
replacement and quarantine aggregation. A disposable original-PMS oracle
(2026-10-04, 11.16s) verifies 66 dialog restore/save cases and 248 extras/parameter
cases across text/ABX parsers, including malformed inputs, partial arrays,
defused types, CDATA, NaN payloads and Java floating-point syntax/rounding.
The native PersistableBundle Parcel writer also passes 130 original ART
read/write roundtrips, checking every decoded value, the exact consumed byte
range and byte-identical reserialization after forcing original unparceling.
This includes Java hash order/collisions, null/empty keys, nullable array slots,
nested bundles and raw NaN payloads. Caller-built duplicate keys fail explicitly.
Native enabled-state persistence preserves text CDATA extras across an ABX
write and reread. XML document identity compares floating-point payload bits,
allowing unchanged NaNs and rejecting external signed-zero changes. All 386
units pass (3.14s), as do 11 XML units; the ignored
integration test was not run. Binary XML strings decode as ART's JNI
`NewStringUTF` does (to the first zero byte, sequences sized by the lead byte,
a cut-short tail as '?') and encode as `GetStringUTFRegion`; a string with an
unpaired surrogate is an explicit error in ordinary reads and a `JavaString`
in `read_next_lossless`, which PersistableBundle keys, strings and string
arrays carry to XML and Parcel. Package-restrictions reads, Parcel reads and
the other XML owners still reject such strings (#843). A private snapshot lease now carries persisted and runtime user-state
inputs through generated AIDL methods 9/10 in 64 KiB chunks, with active/factory
scope and user ID pinned to its captured version. The real Binder test retains
a large old user state after publication and rejects invalid request ranges.
