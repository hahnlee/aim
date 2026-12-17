# CTS results, package queries and ABI coverage

[Boot status](../boot-status.md) · [PackageManager evidence](packages.md)

The frozen original CTS baseline also finds
actual cross-app file access (#1143) and missing procfs network tables (#1144);
those lower owners are being corrected separately with original results preserved.
The frozen native campaign completes Parsing 11/0 and PreferredActivity 2/0,
then a real Setting reboot repeatedly fails interpreter resolution (#1146).
Failed/incomplete and device-offline module records are preserved; the runner
stops at a module boundary. Bounded diagnostics locate Darwin EPERM on the mount
journal's existing-file write-open, not ELF absence or flock. Subsequent controls
contradict a global write-denial interpretation: native C/Rust helpers can open
the same journal, and linux-run's entry/initialization probes can create,
write-reopen and delete control files, while its journal open fails before ABI
initialization. Flags, variadic arguments and a sandbox denial are not proven
causes. The exact process/file-dependent condition remains unresolved. An independent real-signal errno-preservation defect is fixed
with a two-delivered-signal regression (1/0/0); EPERM still reproduces after it,
so this is not claimed as the reboot fix. Diagnostics leave no owned processes
or temporary files behind.
Current Source lower-owner cohort passes 174 ABI tests (four ignored), 805 PM
library tests (eleven ignored) and 65 complete Binder tests. Guest DAC now
checks ancestor search, final access, owner/groups/capabilities and checked
metadata persistence; metadata mutations use hidden real inode anchors and a
cross-process inode lock (#1143). Anonymous memfd metadata is identified by its
actual inode/seal owner rather than a diagnostic host pathname. C105 exposed
the old classification as EROFS during gralloc ftruncate before SurfaceFlinger
could start. The regression verifies actual memfd resize, shared mmap and
write/readback, ordinary unmapped FD resize, and retained image EROFS. Current
C107 reaches boot_completed=1 with original SystemServer and both native package
service names. The syscall owner binds current-process procfs FD magic links to
a retained descriptor, matching original bionic's O_PATH chmod fallback (#1150).
The focused regression verifies UID ownership, rename retention, hidden/closed
FDs and symlink errors. Later original SystemServer fails lchown of
/sys/fs/cgroup/apps/uid_90000/. with EPERM while creating an isolated Chromium
process, then dies with ProcessList's createProcessGroup assertion (#1153).
Original processgroup reads the controller root /sys/fs/cgroup, not /apps;
our SetupCgroups had applied cgroups.json ownership only to its children. The
mounted root therefore retained0:0/0755, causing a1000:1000 SystemServer without
CAP_CHOWN to request0:0 on its1000:1000 child. C108 preserves that exact denial
and actual SystemServer credentials. SetupCgroups now applies the configured
mode/UID/GID to the same mounted root before children, as original
MountV2CgroupController does. A real inode regression verifies root identity,
root-before-child ordering, the configured 1000:1000/0775 and an alternate tuple.
SetupCgroups also applies the descriptor to `cgroup.procs` at the root and
in `apps` and `system`, so the common ancestor has the configured migration
permissions.
No stat, DAC or capability guard is relaxed. C109 actually confirms root 1000:1000/0775, keeps the original WebView isolated
process alive, completes relro1/1 and DOM verification, and renders inspected
HTML/SVG. The unchanged immutable runtime pair then completes two real guest
reboots (SystemServer 42633→43583→45430); both return boot_completed=1 and the
original native service names, with no interpreter EPERM or process-group fatal.
WebView DOM verification passes again after the first reboot. After the second,
Calculator cold launch 1663ms renders its actual UI; Chrome cold launch 2624ms
reaches first-run, continues without an account, and renders example.com with its
sandboxed process alive and no observed ANR during this bounded replay. The
browser reports offline network validation, so no general network pass is claimed.
This does not establish the fresh-first-boot Chrome gate. Debug boots and helpers
are reaped; diagnostic logging is removed. The C109 fresh native full 66 campaign
used this exact immutable host pair, explicit --linux-run through Tradefed,
pre-spawn hashes and actual readiness before invocation. Full CTS remains
incomplete; the old cohorts' failures and missing tests are retained. The C109 fresh
campaign's first invocation cannot allocate a device because original adbd
exec-out fails opening /dev/pts/3 (#1154). It records NOT RUN with no XML;
its runner, wrapper, guest and display are normally stopped. Runtime preparation
now creates the actual devpts namespace directory, preserving DAC traversal and
real terminal identity. Two real PTY/runtime-directory regressions pass. Fresh C110 reaches genuine
boot readiness, but five exec-out getprop probes return an error payload with
Permission denied opening /dev/pts/3, despite exit0. There are no property rows,
so the content gate fails and no CTS invocation/XML is created. The missing
ancestor is fixed, while actual slave allocation ownership/mode remains under
#1154 investigation. Its guest/display/ADB are normally stopped, with data and
provenance preserved. PTMX allocation now records the actual allocator filesystem
UID/GID and Linux default0600 mode against the real devfs inode/generation/birth
identity. Guest chmod/chown and repeated unlock/grantpt preserve that binding;
a reused slave allocation receives its new owner's state. The genuine shellUID2000
open/foreign-denial/reuse/durable-error regression passes. This does not count as
full CTS acceptance. Locked-slave O_PATH now holds a directory-relative character
reference with the allocation inode/generation/birth identity, without a host
slave descriptor (#1161). Descriptor stat, procfs metadata, empty-path chown,
exec restoration and typed transfer use that reference; I/O and foreign metadata
changes remain denied. Host syscall dispatch checks confirm EBADF for fchmod,
fchown, read, write, ioctl, all four f*xattr calls, truncate/allocation, directory
reads, seek, sync, flock, fd-only utimensat and epoll_ctl on the original,
duplicated and exec-restored reference. Epoll rejects O_PATH before classifying
the reference's backing directory. Xattr's common descriptor guard also rejects
FUSE O_PATH before user-memory, namespace or filesystem work. Original bionic's
fchmod, fgetxattr, fsetxattr and flistxattr wrappers retry EBADF through
/proc/self/fd, so t_pty checks their raw syscalls separately and preserves
the permitted chmod fallback.
A standalone original-bionic regular-file probe confirms syscall EBADF and
successful wrapper chmod through procfs.
The standalone NDK xattr test passes its owner, O_PATH and foreign-permission
groups (2026-10-29). A test-only manifest excluding the unrelated services
dependency executes the syscall crate's host suite: 363 pass, 22 fail, 24 ignored;
the expanded character-reference and FUSE xattr checks pass. Failures include
native service registration and socket EPERM. Standard test builds stop at an
unrelated missing media-consent Ask.label field. The expanded original-bionic
t_pty checks retain foreign-UID DAC and lock preservation, but its rerun still
stops at native PTY service registration (Address already in use); they provide
no executed PTY guest acceptance.
No guest boot was run for this change. C111 now completes actual adbd exec-out getprop on its first
probe: exit0,27949 bytes,660 parsed property rows,SDK36 and boot_completed1,
with no PTY error. Its fresh full66 campaign allocates the device and starts the
first official Parsing module completes with actual XML:11 passed,0 failed,
done=true, SHA86d5e8020002161d5fa7d50b84582f7337acaa0e0a78fc0cb4f76d401aba8cdb.
PreferredActivity also completes with official XML2/0, done=true, after two
real Tradefed reboots; SHA0f6827de97f9eb7c4c51ce432046ca0a52ad79af3d64ba9b2c1f3f712e80e18b.
Setting also completes with official XML2/0, done=true,
SHA5c278472e8b4437ca2273afb0b55f041199b0b564ca894d7f43c92089f90cfd1.
Its second body has a device-unavailable detection warning, so only observed
reboots are claimed. C111 PackageManagerHost now retains complete official XML:
134 bodies end99 pass/33 fail/2 assumptions, SHA
92c48ae689967dfaabdea2603fea5746b5d65ce312a0ca1a7e92d85645f7d65e.
All33 failed cases pass in the original exact-case baseline; both assumptions
match original outcomes. Source wrapper edits during its Bash wait invalidate
the invocation lifetime and produce exit127 (#1178), so this is retained body
evidence, not clean acceptance. The cohort stops normally after this module;
owned guest/display/runner and image/data leases are absent. Its restricted permission tests reveal missing native runtime permission dump
rows before mutation assertions (#1061). Native dump now reads the existing
original permission owner for live granted/denied/flags, revalidates native
UID/code/shared-user/user-inventory/install identity, and emits the pinned
runtime permission format once per shared group. Eight owned regressions pass;
actual affected CTS replay remains pending. No permission state is synthesized
or changed to make the diagnostic pass. PackageManagerHost observes unknown get-max-users in cross-user test bodies
(#1163), so those fast-ended bodies are not counted as full coverage before XML.
Native shell now calls the original UserManager.getMaxSupportedUsers through
its authenticated typed leaf and prints the exact original prefix. Actual Binder
CLI output/exception/tail tests and complete private Java original linkage/stub
code checks pass; matched image deployment remains pending and C111 is unchanged.
Package shell read coverage (#2327) includes package/feature/library/permission/
permission-group/instrumentation/user lists, activity resolution, all three intent
queries and path. App-host cold permission resources and ResolveInfo dumps now
use the original Java leaf in aim-system with scoped caller-bound read queries.
Host FD/exit-status tests cover this boundary. Explicit-component activity
resolution and activity/receiver queries attach the parser over Binder and run
production PackageIntentParser with the hash-pinned original Java syntax on the
host JVM, retaining status/stdout/stderr assertions. Android value/parcel
boundaries and ResolveInfo presentation remain doubled. Java compilation/DEX
linkage covers the cold leaf; its original resource/dump execution, matched-image
deployment and guest boot remain unverified.
The read bridge also transfers stdin/stdout/stderr and authenticated shell identity
for dump/dump-package and the original privapp/OEM/signature/shared-UID allowlist
commands. Dump aggregation uses caller-bound capabilities for each real service;
the package dump still has its reduced native format, so full ComputerEngine/
Settings dump parity remains #2327. `list staged-sessions` enters the same native
installer as `get-stagedsessions`. No new guest execution is claimed.
Domain shell wiring (#2187) carries both `cmd domain_verification` and `pm`
through the original Java DomainVerificationShell/DomainVerificationDebug over
native captured state. The pinned JVM oracle asserts exact successful output
for verified, unverified and selected domains and both Java entry paths; its
outer PM route and Android runtime boundaries are doubled. Native Binder tests
cover FD, caller, error and result transport. `set-app-links-user-selection`
and `set-app-links-allowed` retain original internal authorization and persist
through the native domain write owner; host checks cover filtering, all-user/
all-package handling, retained captures, disk reopen and failure replies.
`set-app-links` and `reset-app-links` also persist through that writer, with
internal state overrides, original selection revocation and verifier/user reset
rules. `verify-app-links` uses native attached-state eligibility and the existing
domain owner's selected original proxy, including its unavailable-agent behavior.
The device-services stubs now match the shipped image's domain API, including
its nine-method shell callback without the AOSP tag's unused user-state getter
(#2187, 2026-10-29). All 104 prior stub members were audited against services.jar;
debug/helper and package-shell access modifiers match the image too. The package
shell's three-argument constructor and both debug printState overloads already
have the correct descriptors. Device-services compilation and pinned-image
linkage pass. The JVM oracle checks the image callback's complete method set and
removes only the absent declaration from its hash-pinned AOSP source, preserving
the parser, formatter and behavior assertions.
The pinned JVM oracle executes the original modern proxy and request class with
the production delivery bridge, selector and connection; it records the explicit
component, request extras, foreground flag, user and temporary allowlist, and
checks permission filtering, bridge authorization and delivery failures. These
are host/JVM checks; no live native-to-ART delivery, guest execution or CTS rerun
was performed for this shell change.
The same frozen PMHost cohort exposes activity filter priority and public
restrict-update error mismatches (#1169/#1170). Native activity registration now
applies the pinned privilege/protected-action/setup-wizard and factory-filter
priority rules; native install stages retain original public failure text and
status while logging their own stage diagnostics separately. The complete PM
library suite passes 815/0 with eleven ignored; matched-image CTS replay remains
pending.
C111 live feature resource and replacement code-cache cases expose missing
post-install replacement lifecycle (#1177/#1179). Native installation now
captures prior visibility before replacement, classifies final installed users
against original installed-or-data state, clears actual code cache/profiles for
replacement, completes ART, then delivers original replacement/new broadcasts
and code cleanup with dont-kill retention. Captured code/signers/UID/user owners
are revalidated; failed ART completion retires the plan without broadcasts.
The focused lifecycle/user regression and private javac/D8/original linkage
plus generated transaction24/25 checks pass. Actual affected CTS replay is pending.
Five C111 UseProcess cases accept packages whose application/component process
is absent from a nonempty declared process map (#1180); all exact original cases
pass. Native scan now validates application and activity/service/receiver/provider
process keys in the pinned order before live UID mutation, and during image/data
scan with their existing rejection cleanup. Null/empty process maps retain their
original allowance. The pinned DEX status -122 and public failure text are kept;
two focused policy/atomic-batch checks pass without skips. CTS replay is pending.
The same official base-only split test exposes an unsupported query branch
for activities declared in absent dynamic splits (#1176). Native post-resolution
filtering now follows the original captured installer/drop policy, constructing
typed auxiliary failure/package/version/split metadata when an installer exists
and applying original label/icon selection before visibility filtering. Three
focused cases and the complete PM library suite pass826/0 with eleven ignored;
actual affected CTS replay remains pending.
C111 required split-type removal and required-base tests accept invalid final
inventories (#1174), while malformed type syntax loses its original parse status
(#1175). Native install now validates actual submitted/retained split requirements
and providers before inheritance copies; inherited bases contribute requirements
but not provided types. Missing splits retain legacy -28, malformed type syntax
retains MANIFEST_MALFORMED -108 through typed storage/native failure mapping.
Thirteen focused split regressions pass, including unchanged official APKs and
real inherited-copy admission. Actual affected CTS replay remains pending.
Shared-UID live installs now pass the native permission preparer (#1173):
first/matching members retain the shared appId, signer/lineage checks and rebuilt
process-group inventory. Permission evaluation and trimming use the shared user's
request union; removal preserves surviving requests and deletes the last UID.
Six new host regressions cover the C111 foreign-cert sequence, matching members,
lineage capabilities, grants, removal and settings/access persistence/reload.
This is sandbox-only source validation (2026-11-01); no guest boot or actual
SharedUserIdTest/CtsWindowManagerDevice* replay was run.
C111 also exposes retained updated-system-app state after factory restore rejects
an APK inside APEX (#1171). Native restore resolves the actual original APEX
inventory before parsing, retains its partition, application privilege and
PARSE_APK_IN_APEX policy, supplies the pinned all-users/default permission
installation parameters, and transfers captured legacy permission ownership to
the active factory setting before candidate validation. The fresh matched
`1377773e` cohort completes the official eight PrivilegedUpdate cases 4/4: the
reboot case passes, but cleanup fails in original permission preparation before
factory publication. Its temporary package-removal view closed the Rust-owned
candidate scan endpoint, so the following candidate transaction and rollback
reported `package scan snapshot is closed`; the failed rollback also retained a
prepared reservation and blocked later attempts. A fresh `5b63cb3c` replay
preserves the scan endpoint but exposes the same ownership error in its cached
query child: the removal view closes `IPackageComputer`, and the following
candidate transaction reports `package computer is closed`. Scan captures now
return an independent computer lease on every request, all Java permission views
borrow their Rust-owned scan endpoints, and failed rollback still retires the
reservation while returning its error. Successful factory activation also
clears `FLAG_UPDATED_SYSTEM_APP` from both transient and saved setting owners.
Eight focused factory-state tests, the aim-services library check, and the full
device-services Java/AIDL/D8/original linkage build pass. The fresh matched
`934918d1` replay completes the same selector 4/4: all four priority/restrict
cases, including factory restore across reboot, pass. The remaining four cases
fail in their next `setUp`, before their bodies, because factory restoration
advances canonical package metadata from 516 to 533 while the still-valid query
user owner retains its older package generation. Install-user capture incorrectly
required equality of the complete package metadata generation and rejected each
following APK with `install user snapshot changed`. Install-user admission now
requires the same boot lineage and exact equality among the live scan-user IDs,
live UM model IDs and the canonical permission-user inventory; unrelated package
metadata lag no longer invalidates the user owner, while an actual inventory
change still rejects. The focused deferred-publication and install-user tests
pass with the aim-services library check. A fresh disposable `0c696ec6` replay
then completes the official selector 8/8 with zero failures and a complete
module: all four priority/restriction cases, both disable cases and both
updated-system-app reboot/removal cases pass. Its owned supervisor reports
complete cleanup with no remaining process or uncertainty. The
old failed C109/C110 cohorts remain NOT RUN evidence. A separate rollback on
a fresh empty-DATA template exposed a device-init race before this selector:
`keystore2` is an `early_hal`, while the original `post-fs-data` action records
`/data/misc/keystore` as `0700 keystore:keystore` only after it starts. The
first database attach could therefore observe the new host inode before its
guest owner metadata and fail `open(persistent.sqlite)` with EACCES. The AIM
device then prepared `/data/misc` and `/data/misc/keystore` right after its
early DATA mount; with file-based encryption (#2848) it no longer can, as
`/data/misc` takes the system DE key's policy, which exists only after
`installkey`, and the original `post-fs-data` makes both as on a device.
The FBE boots of 2026-11-10 logged no keystore database EACCES. A fresh empty template for image identity
`b5e085834cf101c7` then reaches Settings at 200.2 s, `sys.boot_completed=1` at
313.8 s and runtime-permission publication at 313.9 s, publishes the required
70-file template (ASIF SHA-256 `40e134935ee9641c99d069966dc40bb503bfa6ddf9f3fa5fa9f1fe0e092f01df`),
and leaves neither owned boot process nor DATA attachment. Its complete
first-boot log contains no keystore database failure or abort (#1253).
A separate rollback on
a clone of native-written data constructs original PMS (package owner PID equals
SystemServer 50573), preserving five selected packages' UID/codepath/version,
persisted signatures and runtime permissions; Calculator, WebView and Chrome
render. Strict component parity is incomplete because native internal Version
metadata is 0/0 with missing fingerprints, making original PMS apply its pre-Q
AppDetails migration (#1157). Native boot now retains the actual current
VersionInfo and commits SDK/database versions and original fingerprint updates
at boot completion; pre-Q component migration follows the retained original
lifecycle predicate for non-system user0 only. Actual persistence/reload and
build-only-change regressions pass, and the combined PM library suite passes
803/0 with eleven ignored. C110 actual rollback on a clone constructs original PMS and preserves both
Version rows plus the selected five packages' UID/codepath/version/signatures,
permission maps and component/restriction state. The prior AppDetails delta is
gone; representative Calculator/WebView/Chrome rendering passes. Its owned
processes and attachments are cleaned. This proves selected rollback parity,
not all-package parity; fresh empty-data template fingerprints expose a separate first-scan handoff:
readLPw's forceCurrent Version owners are discarded when a new APK scan owner
replaces prepared settings. The first-scan owner now retains those authoritative internal/external Version
rows. A genuine absent-file recovery→first scan→initial restriction claim→real
commit/reopen regression passes, with fingerprints and the next lifecycle flags
preserved. Fresh template runtime replay remains pending; the earlier
existing-data rollback does not cover this path. A standalone isolated template command now
uses explicit existing image/immutable-host/display/empty inputs and an exclusive
new output; it holds the image read lease, records hashes before boot, refuses
protected-path overlap and checks drift before publication. Focused CLI isolation
passes; the two native template builds and structural/runtime/BootStats parity
remain incomplete. The first genuine empty-data C110 template boot reaches
boot_completed at131.94s and captures original permission state at127.67s,
but times out at300s waiting for the settings shipped set because packages.list
is absent (#1160). The failed output/raw boot and input provenance are retained; no
published template is counted. A second identical build waits for the constructor
output correction, then two completed builds still must satisfy the original
structure and runtime parity gates. Donor/clone cleanup is verified and the clone is
retained. GMS idle traffic is not accepted: the fresh native boot also records a
CrisisAlerts persistent-process fatal (#1155), under independent investigation. The frozen original full66 campaign stops after module16 with all sixteen
retained XML hashes verified:428 pass,84 fail,51 assumption and3 ignored; fifty
modules are uninvoked. Ten campaign rows are recorded, not accepted/pass counts.
All fifteen test-executing invocations retain SELinux/thread checker failures;
clean invocation acceptance is zero. Shortcut completes9 pass/3 ignored but its
wrapper exits127 after an in-place source script edit during Bash wait (#1178).
Official body evidence remains intact; the original guest/display/logcat/runner
exit normally and its image lease is released. Future campaigns now capture detached immutable wrapper/helper/harness script
generations, validate hashes, modes and external JAR targets before each launch,
and preserve exact bundle/command provenance. Resume rejects changed generations;
fresh output directories remain exclusive. Three lifetime/resume/output checks,
six comparison checks and four host selection checks pass. Actual next-cohort
invocation acceptance remains pending.
Current Source has no aggregate
cargo aim test --integration result. That command builds the complete graph,
then runs normal test binaries; 49 ignored integration tests (48 service tests
and one property ABI test) and ten explicit original ART/PM library gates
require separate invocation. The two HAL client inputs in #1156 are now built
in Source through their graph owners and verified as AArch64 ELF; their actual
runtime gates remain not run. Historical Main logs and old skip markers do not
prove this cohort ran. Full
integration waits for frozen build/image leases; no missing-input skip is counted
as executed. The standalone service-AIDL generation command is verified in
the isolated C worktree: existing getUserIds code9 is unchanged and the appended
active-user leaf is generated as code10 with typed request/reply helpers. Source
shared generated SHA remains unchanged. This is contract preparation only; the
new Java leaf still needs a coherent image build before runtime deployment. The private complete Java service DEX and
stub DEX now pass the original boot/systemserver linkage checker and generated
own-AIDL transaction-code verifier through the read-only check-service-java CLI.
No image or graph build occurred; this is contract proof, not runtime deployment. The final constructor contract is now registered in
Source: generated codes9/10/11 agree with the complete private Java DEX and
original linkage. Actual package rows/GIDs are prepared before taking the disk
lock, original active/runtime user inventories are retained and revalidated,
then packages.list is committed and every actual runtime user is queued before
the worker starts. Real list ownership/persistence and permission main/reserve
write regressions pass; coherent Source compilation also passes. The Java leaf
and host caller require a matched image rebuild, so the current C111 cohort
continues using its frozen prior contract and is not deployment evidence. The registered-constructor PM library rerun now
passes805/0 with eleven ignored. A fixture's one-shot publication gate try_lock
had falsely rejected a concurrent legitimate writer; its bounded actual lock
acquisition retains keyset/query ordering and catches a retained installer permit
(#1164). No production publication behavior is relaxed.
Inherited capability refresh now pins each open description and revalidates its actual kernel endpoint before managed
FD publication; disappearing descriptors cannot abort binder initialization or
grant a class to a reused number (#1152). The concurrent replacement regression
and full ABI run pass: 174/0, four ignored. The frozen original
Install CTS preparation exposes a FUSE notification backpressure deadlock
(#1151): broker send holds its connection mutex while daemon reads wait on it.
The owner now coalesces level notifications, sends outside that mutex, and
uses an explicitly nonblocking notification socket with a poll-based lifetime
wait. Draining precedes packet acknowledgement and queued requests re-arm
readiness. Eleven ACK/clone/death/abort regressions and the actual full-buffer
backpressure test pass. C107 actually returns mounted FUSE statistics from
df -k /sdcard; this is not a complete Install CTS rerun. Path-only descriptor capabilities preserve
actual backing identity and ARM64 flags through SCM/Binder; guessed hidden
kernel descriptors fail as nonexistent guest FDs. Typed import failure rejects
the actual delivered transaction, closes descriptors and releases its buffer,
including nested and oneway work (#1147, matching host/runtime wire version 3).
Exec preserves projected-mount identity for future parent events (#1148).
The actual translation-cache test uses a fresh process so unrelated tests cannot
preinitialize its process-wide runtime (#1149); its original execution assertions
remain. Procnet exposes actual registered guest socket identities/endpoints,
but unavailable TCP timer epoch/probe metrics return a real unsupported error;
#1144 remains incomplete and no full network-table CTS pass is claimed. A real isolated
public-ABI integration test passes for IPv4/IPv6 TCP listening and connected
traffic with supported inactive timers, and UDP bind/connected traffic. It also
verifies that an unsupported TCP keepalive state returns EOPNOTSUPP without
hiding the unrelated UDP inventory. The official seven baseline failures occur
at the host file-pull assertion; this integration result is not their CTS replay.
The regular descriptor Binder transport now retains backing and existing writer
lease fileports in the same driver file owner, with wire version4 and explicit
Path/Regular classes. Native extracted descriptors retain that original owner
through their lifetime and forwarding. Thirty-five host regressions pass, including
actual Binder reply-buffer and immediate final-reference writer release; the PM
library suite passes829/0 with eleven ignored. Matching ABI installation/close,
publication and a new coherent runtime remain required; C111 used wire3.
A current-source guest fixture now runs with the actual authenticated native
coordinator and strict fork Ready ACK. Its owned protected ELF includes explicit
TLS instructions, is asserted to translate, and produces authenticated derivative
page-cache entries. Actual translated execution, pre/post-fork TLS, private COW,
SIGBUS/address, data/BSS and corrupt-original EIO checks pass. The current ABI
also compiles across all targets, including test and executable initializers.
The owned protected fixture declaring 4KiB alignment now retains valid
16KiB-congruent load offsets and separate code/RELRO pages; actual original
linker execution passes TLS, private COW, fork, SIGBUS and authenticated composed
page checks. Its former packed main-executable layout is rejected with EINVAL:
the RX load offset is not 16KiB aligned, and the original linker would remove
EXEC while protecting the overlapping RELRO page. Genuine packed 4KiB DSO
compatibility remains unrun. Kernel user-buffer copies now resolve cold verified
pages before Mach copies; three real memory/proof/error checks pass. These
results do not establish image CTS/app acceptance.
The in-progress pager is now exercised by an actual NDK/original-bionic guest:
normal mmap, closed source FD, private COW, growth/move, protection changes,
MADV_DONTNEED revalidation, corrupt-page/EOF SIGBUS with exact address, shrink
and fork COW isolation pass in the bounded fixture. These use genuine host-built
Merkle proofs. A real native ENABLE issuer now performs authenticated remote
prepare, durable publication and queries, with verified reads, writable-open
refusal and repeated-ENABLE rejection. The same fixture retains an ioctl-only
mode3 descriptor through ENABLE, verifies logical access flags, and rejects
read/write/truncate/allocation/mmap access. The complete new image/CTS replay and
native writer coverage remain incomplete.
Five native SCM owner checks now pass, including actual Client/server Mach
create/resolve/drain RPCs, kernel-queued rights, bounded reply failure and final
writer release. The authenticated one-descriptor carrier uses synchronous EOF
drain; no worker-held lease remains beyond that admission point. New control
commands retain IOCTL wire4; ABI consumer/admission integration is pending.
A real SCM syscall fixture also verifies one-FD carrier queue/reexport/discard,
actual writer lifetime and read-only access, with explicit synchronous drain
before admission. Automatic production admission and coherent deployment remain
required; neither result substitutes for the complete fs-verity gate.
Prepared inode proofs now expose a complete authenticated read-only metadata
view before publication, and commit publishes that same blob inode without a
header/tree rebuild. Seven storage checks pass, including pre-publication reads,
same-inode commit, abort cleanup, corruption and directory-sync rollback. This
supports mapping transition transactions. Actual authenticated remote transitions
pass two-pager preparation/publication, unpublished-receipt rejection and failure
after durable publication. Production startup now joins the real data mount before
the first guest, constructs the same persistent proof store, and starts both the
native coordinator and process worker with that store. The guest-init compile
check passes; this startup ordering has not yet been booted. Corrupt or mismatched
metadata recovery now quarantines prepared mappings instead of restoring
unverified pages. Two actual subprocess checks pass for corrupt and valid but
mismatched metadata after EOF: dirty and clean mappings both resolve to SIGBUS,
and each worker exits within its three-second bound. A separate pager check
confirms retained private COW bytes through a private Mach alias, blocked guest
access, bounded waiter wakeup and released VM epoch. Separate inode leases now
let read-only ENABLE callers share write denial while competing for the distinct
ENABLE slot; eight primitive tests pass with writer/alias/SCM lifetime checks.
The lease directory groups lock files by device, kind and [shard](timeline.md#runtime-cleanup). An inode's
lease is the open-file-description lock of the byte at a hash of its whole
identity, so a regular file's creation no longer makes three lock files
(#3013).
Native ENABLE dispatch is implemented and its real issuer checks pass. The
complete image/CTS gate remains pending.
Native POSIX lock startup has an explicit `host/aim-lock-holder` dependency
under both `host/guest-init` and `host/linux-run`; isolated template inputs
require and hash that same helper beside the frozen linux-run/guest-init
binaries. The actual build graph
loads both nodes and compile-checks successfully; the explicit helper build
completes in 3.0 seconds with no failures. The Source release helper exists,
and the actual frozen common runtime now includes that helper with verified hashes (#1193).
Standalone linux-run now uses its detached PID-namespace watcher as the native
POSIX controller, admitting the launch incarnation and its descendants and
retaining holders across exec (#1189). The Darwin process-lock fallback is
removed. Fork admission authenticates process birth and the admitted XNU
parent without requiring matching parent/child mount namespaces. Both native
receipts remain birth-bound; their reader also rejects empty or malformed
namespace names. Native admission checks pass for inherited and new mount
namespaces, foreign actors, forged births, stale and malformed receipts
(2026-10-29). The two process tests using `--identity` now supply a real native
controller and private receipt table, including launcher admission before an
orphaned guest is released; guest-visible admission evidence remains rejected.
Identity files have no guest path: the process fixture now checks the live
child's private identity file and its removal natively, with an inherited-fd
barrier, while the guest checks the child's credentials through `/proc`.
