# CTS campaigns and compatibility checks

[Boot status](../boot-status.md) · [PackageManager evidence](packages.md)

The frozen b04c9e67 original/native pair uses the same pinned 66-module CTS
inputs. The original campaign is terminal and all owned processes are reaped:
26 pass / 41 fail / five assumptions in verified associated XML, plus ten
DexMetadata passes retained separately after an association error. Seven rows
are recorded and 59 remain not-run-complete; this is not acceptance. Later
original commands cannot load libdl after pre-reboot dexopt namespace changes
(#1236); Compilation APK/DM writes also fail fstat with ENODATA (#1235).

The native b04c9e67 campaign is terminal: all 66 modules were attempted, with
three all-pass recorded modules, five recorded failing modules and 58 not-run
or incomplete modules. Owned processes and leases were released; this is not
acceptance. Parsing reports 9 pass / 2 fail against
original 11 / 0 (#1110); Setting 2 / 0, UsesLibrary 3 / 0, DexMetadata 1 / 9
(#1225, #1226), Compilation 3 / 26 (#1232, #1233, #1234, #1061). Host classpath
failure (#1222), concurrent XML association failure (#1223) and actual device
preparation timeout (#1227) leave affected rows NOT RUN. Original zygote
SIGABRT (#1224) and native adbd fdsan abort (#1221) remain separate failures.
Neither campaign proves the acceptance gate.
The inverse VFS view now compares the implicit root with bind aliases (#1236),
so binding `/` under the pre-reboot dexopt path cannot rename ordinary library
paths. Actual syscall readlink through an open file, nested mount precedence,
alias retargeting and user/storage mirror checks pass (four tests). Mount teardown
also removes ART's temporary bind and detached subtree from the namespace record,
routes and mountinfo (#2305). Unmount publication follows the containing mount:
slave copies receive shared-parent cleanup, private copies retain their mounts,
and the independent chroot bind survives. Focused host journal and route tests
cover ART android-16.0.0_r1's normal unmount and MNT_DETACH fallback; no guest boot
or CTS replay was run. The terminal original campaign cannot be counted as
corrected; a new replay remains needed.
The retained b04 native logs also contain 45 adbd and one zygote
`fork child: damaged state` failures (#1241). The next runtime now reports the
first invalid fork-state module and byte offset, expected/received version, and
distinguishes state restoration from unread or truncated final descriptor tails.
Encoding and restore order are unchanged; one focused truncation, invalid UTF-8,
version and tail regression passes. This adds diagnostics, not a verified fix;
actual failing original-process replay with these diagnostics remains NOT RUN.
Binder socket transfer now preserves the genuine allocation receipt and actual
backing through native fileports (#1235), with strict class-5 metadata validation
and no receiver-side allocation guess. The original install-write ENODATA was
reproduced on an incoming socket that had lost this receipt. File-carrying reply
references now release after send, before waiting for the next request, so they
do not anchor peer EOF. Two owned-process Binder identity/payload/dup/EOF and
multicast regressions pass; host library gate is 56 pass, zero fail, one ignored
controlled helper. Binder wire version 5 requires a coherent runtime rebuild.
The coherent aa0c8884 original-PMS replay failed before installation because
initial path-map parsing rejected the bootstrap read-only `ro` entries (#1242).
The parser now retains them as image areas; a fresh-process initialization test
passes actual read access and EROFS on writes without changing the backing.
The coherent 7f837348 replay passed initial map parsing but failed boot after
keystore2 exited with status 1 four times. Its actual namespace receipts exist;
external readiness instead failed with missing self admission (exit 127, #1243),
a separate failure. APK installation remains NOT RUN. The original full-default
linkerconfig was also not generated after the restricted bootstrap run (#1245); its
causal relation to keystore2 requires a corrected replay.
External managed-runtime commands now deliberately enter the live authenticated
init namespace through `--mount-namespace-from-init` (#1243). The native POSIX
owner separately admits the audited actor and creates its real lock holder;
stale/foreign/missing records and absent capabilities fail. Actual process IPC
and final lock-release checks pass, as do selected all-target compilation and
shell syntax checks. Corrected boot readiness and CTS replay remain NOT RUN.
Native launcher retirement now removes an owned child's mount receipt only
when its recorded PID and birth match (#1244). Normal exit, signal exit,
already-reaped children and launcher shutdown are covered by host checks;
replacement births, foreign identities, malformed records and symlinks are
preserved. Registration and retirement serialize receipt replacement. No guest
boot was run (2026-10-28).

The f242504e combined ABI gate passes 249 with zero failures and 21 ignored;
controlled child entries run through their parents, and input-dependent/manual
gates remain separate. Native create-user now forwards original pinned parser
options to the retained original UserManager, preserving actual caller and PFDs
(#1238). Four focused dispatch/transport/caller tests and complete Java/AIDL,
D8 and original API linkage pass; real user creation/removal and the relevant
AppOps CTS setup remain NOT RUN.
Shell install now passes the retained incoming APK file owner directly after
actual sizing (#1239), preserving allocation metadata and writer lifetime
through the generated session WRITE transaction. One actual Binder leaf
regression passes; the frozen Attribution setup failure has no stderr/session
receipt proving this cause, and actual corrected installation remains NOT RUN.
Instant caller query resolution now applies the original post-filter rather than
throwing for every instant result (#725): retain its own package or visible
non-instant activities, after existing web/split handling, with actual UID/user
and captured identity preserved. Four focused public-query/policy regressions
pass; resolve-for-start behavior is unchanged. Actual AppOps instant replay is
still NOT RUN.

The isolated namespace owner now retains stable mount-object IDs, parent and
shared/slave relations, clones real mount inventories, and separates native
init bootstrap/default views (#1228). The pinned original apexd enables early
virt bootstrap; its original ELF initializer and bootstrap use were checked.
Fork publishes an authenticated child namespace before resuming it, including
CLONE_NEWNS and parent exit; private APEX/linkerconfig changes stay isolated.
The default namespace now records each actually activated APEX module as its
own read-only mount (#1246). Actual module open/proc-fd readlink stays under
`/apex`, writable opens return EROFS, and native bootstrap/default inventory
and stable mount-ID proofs pass (two focused tests). The coherent 79cf9cec replay confirms the actual bootstrap/default helper
namespace receipts and a 238499-byte full default linkerconfig. The original
BPF loader exits zero and sets bpf.progs_loaded=1. Original SystemServer then
dies in HintManagerService after Power HAL discovery returns no SupportInfo
(#1247); actual HAL addService failures and init namespace selection remain
under investigation. The original-init prerequisite mismatch is verified:
ServiceManager was admitted to bootstrap before default readiness, hiding
active vendor VINTF inputs. Native init now consumes the pinned original
service policy from explicit image configuration, preserving per-service
restart choices, typed transient helpers and updatable-service deferral. An
actual selected-default child reads the unchanged original Power VINTF bytes;
five focused tests and the full guest-init library pass (33 pass, two controlled
helpers ignored and exercised by their parents). Corrected HAL registration,
The 0b4b2631 replay confirms ServiceManager/HW-manager default placement
before readiness and successful original security HAL registration. It stops
when bootstrap keystore cannot link libandroidicu from libsqlite (#1251). The
bootstrap APEX view used symlink directory entries, which original libapexutil
skips when scanning DT_DIR mountpoints. Native init now supplies real directory
mountpoints with unchanged read-only module backing; actual enumeration and
bootstrap/default namespace regression pass. Corrected linkerconfig scanning,
The matched 52a67bf0 original replay reaches sys.boot_completed=1 at 272.7 s.
Its actual APK install then fails before session creation with abb_exec closed
and VFS namespace EIO, followed by adbd fd17 fdsan abort (#1252, #1221). Native
namespace replay now installs receiving mount records before importing shared
FUSE routes and restores prior state on failure. Exact fresh-start EIO is
reproduced before the correction; corrected rollback/retry, 19 namespace/FUSE
checks and actual FUSE protocol pass. The later matched DA6 replay below verifies corrected ABB transport and real
APK installation, as well as native publication and boot.
Native 52 repeatedly fails constructor finish with EEXIST and retains only
pending copies, with no published capture or epoch (#1254). The copied
directory host GIDs differ from the source although guest metadata and bytes
match. Storage copy now preserves actual host UID/GID before mode/xattrs/times,
propagating ownership errors; two strict constructor copy/seal tests and the
generic copy test pass. First live seal failure and corrected native publication
The matched DA6 replay seals all five settings files and three directories
with actual content/host UID+GID/xattrs/guest metadata, publishes package and
package_native at authenticated native init guest PID 1, and reaches boot
completion. Capture epoch is 11 and controller version is 330000000. Original
DA6 also completes boot and real APK streaming install/path/uninstall/absence
checks. These checkpoints are verified; full conformance remains incomplete.
Later original SystemServer exits with SIGKILL and fresh full66 startup helpers
are also killed. The unchanged, validly signed DA6 linux-run --help terminates
with SIGKILL before guest startup; an exact-path/SHA Exosphere execution event
is timestamped inside that invocation (#232, #902). After explicit user
approval, the official Exosphere UI applies a file-content hash exception for
that exact DA6 binary. The same unchanged file now executes --help with exit
zero. Fresh matched original/native boots reach boot completion, and native
full66 validation starts with a new strict constructor capture. During its
first module, original adbd aborts on a double-close of fd29 in its deferred
fdevent close path (#1221). Its descriptor trace confirms native close succeeds
before an interrupted POSIX-controller receive returns EINTR to the guest,
followed by EBADF on the retry. The close notification now waits again on the
same pending request with the original deadline. Three focused owner tests
pass, including authentic EIO preservation, real interruption, one request,
actual lock release and safe descriptor reuse. The running DA6 campaigns
retain their frozen runtime; corrected adbd/CTS replay remains unverified.
The resumed DA6 pair completes Parsing with official XML: 11 pass, zero fail
on each side, with identical per-test names/results and done=true. The partial
DA6 pair ends after three complete modules: original 15 pass/0 fail, native
14 pass/1 fail. PreferredActivity expects two live duplicate records before
reboot and one after restoration; native passes the first condition but keeps
two after a reboot request, with no accepted sys.powerctl event or observed
SystemServer replacement (#1119, #1255). Setting passes both tests on each
side, while cleanup DELETE_FAILED_INTERNAL_ERROR is observed on both (#1256).
The fourth PMHost module fails preparation through repeated adb svc timeouts
before any test body (#1227); its XML declares zero tests and done=false.
The other 62 modules remain unattempted. Both partial campaigns are stopped
and all owned processes, listeners and leases are cleaned; full acceptance
remains unproven. Corrected runtime638 builds and its unchanged-file --help
preflight exits zero. A fresh production-style native638 boot completes.
Actual adb shell svc help prints its original help but does not deliver an
ADB terminal response within 180 seconds; only the owned ADB client is
terminated, so svc exit acceptance remains unproven (#1227). Actual adb reboot
returns zero, takes adbd offline and removes the original SystemServer; the
restarted device returns online and completes boot with a new original
SystemServer and verified native package owner guest PID 1 (#1255).
Main already retains guest CLOEXEC descriptors and PTY carriers across host
exec, restores their owners, and closes the exec receipt immediately before
guest entry (899907955). A dedicated in-place/host-exec PTY regression now
checks stdio inheritance, an independent action after last-master close with
SIGHUP blocked, and SIGHUP termination on unblocking. A POSIX timer selects
host exec, as in the interval-timer tests; the translation cache does not
select the exec path. Exec-stage assertions now read a hidden `--diag-fd`
because the child replaces stderr with the PTY slave before exec. The reported
integration gate passed both C cases but lost that trace evidence. The revised
test compiles. Boot-free probes with cached linker64 reproduce the lost stages
on redirected stderr and retain both stages on the hidden fd. This sandbox's
focused PTY run stops at allocation with ECHILD, before either exec path.
Setting's second reboot still needs a new SystemServer
identity; no guest boot or reboot replay was run (#1255).
The optional constructor export is independent: its existing output directory
cannot be reclaimed on automatic reboot. Init now consumes only capture
option/value positions recorded by the initial parser, preserving the first
immutable output and all other arguments. Two focused argument tests pass;
actual capture-enabled reboot replay is still required (#1257).
The first isolated native697 template reaches an immutable five-file
constructor capture (epoch 11/controller330000000), then its build fails
because settings/data does not exist (#1260). The builder now creates its
private copy root before copying; a focused filesystem test verifies all five
nested files preserve bytes, actual and guest ownership, mode and mtime.
Two corrected-producer native697 template boots complete construction,
permissions and boot at 242.6/233.4 seconds. Both copy all five sealed
constructor files, but publication fails when normal volume detach is
dissented by a scanning process (#532). No template publication is accepted.
Storage now retries generic transient busy/dissent within the existing
deadline, retaining persistent failure and never forcing eject; four focused
retry tests pass. Real successful publication and two-template comparison
are not yet complete. The first detachfix template is actually published
with 70 files, constructor epoch11/controller330000000 and SKU light_hinge.
A real capture and source-copy receipt verify all 70 files retain bytes,
manifest hashes, host modes, all xattrs and mtimes. A concurrent second
build times out at300 seconds before permissions and boot completion; it
is not accepted. A fresh quiet second build completes boot at240.2 seconds
and permission capture at245.6 seconds, then publishes another70-file
template. Both file-copy receipts pass, but strict structure comparison
retains six XML differences in roles, runtime access state and package
restrictions; compiled and original/runtime parity remain unverified.
The first template captured permissions before boot completion
(247.8 versus258.0 seconds), while the second captured afterward. The
builder now requires observed boot completion before freezing permission
files (#1219); its real-file lifecycle regression passes. Two corrected
templates publish70 files each, with permissions captured after boot.
Their HOME holders and named permission/app-op/package state values agree.
The pinned unique-key persistence schema comparison rejects duplicates and
retains unknown/ordered records;16 focused tests pass. It reduces the actual
comparison to two roles.xml/reserve differences in packagesHash. The original
hash uses live installed paths, component iteration and owner/demo/wallet
inputs not fully captured, so its binding and full structure remain unproven.
The current matched original template completes the unchanged300-second
boot gate after the regular-file owner correction (#1263). Earlier failed
attempts and their absent boot/permission capture remain preserved. The command helper previously discarded stderr and treated
nonzero exits other than SIGKILL as successful stdout (#1264). It now retains
all exit/signal/output failures, bounds nonblocking pipe capture and reaps only
its directly started child PID; two real-process regressions pass. Actual
original replay with this producer immediately exposes exit127: Binder host
is not running when the first getprop starts. No guest commands/services have
started, so this is not an original PMS failure. The path-map and init
registration precede Binder startup. The builder now checks a bounded existing
FILES response from the launched init, validates its audit PID and process
birth before/after, then runs the real query (#1265). Two actual Mach tests
pass; the existing300-second limit and nonzero-exit handling remain unchanged.
The current corrected runtime retains the authenticated startup guard and
completes original boot at286.2 seconds, captures permissions after observed
boot completion at286.2 seconds, and publishes70 files with producer exit0.
Original settings use the documented legacy early-file capture at185.8
seconds; immutable native constructor provenance is not claimed. Filtered
main/events logs show original system scan29.486 seconds and the following
data-scan-start to scan-end bracket64.813 seconds. This bracket includes
compressed TrichromeLibrary, Chrome and WebView stub installation; it is not
an empty-directory wait. Earlier retained initialization timing120.059 seconds
is a corresponding but separately measured phase, not the same marker pair.
An actual regular-file owner fixture confirms a cost candidate: three1MiB
512-byte read samples have a440ms median before retained inode admission
and338ms afterward. The owner now retains the exact store/inode capability
while reacquiring the real cross-process lock and current proof on each I/O;
it does not cache metadata or remove writer checks. Focused actual-file
tests preserve shared offsets, pread position, writer exclusion, proof enabled
after open, and EIO for corrupted data or metadata. The host fixture
measurements are distinct from the actual286.2-second boot result and do not
alone attribute the whole boot-time difference. Original template publication
is now verified. The matching corrected-runtime native pair also publishes70
files each, with observed boot238.5/234.7 seconds and post-boot permission
capture244.6/234.8 seconds. All210 copied files preserve bytes, modes, xattrs
and mtimes. Strict native comparison fails6 XML files; original structural
correspondence fails8/10. Native1 and original HOME are dev.aim.home, while
Native2 HOME is GoogleSdkSetup; its notification AppOp follows that role.
This is an actual value difference, not incidental map order. All owned
processes and attachments are normally cleaned. Runtime parity and consumer
checks remain unverified. The filtered original
alarm stack logs a non-protected UPDATE_CT_LOGS broadcast, not an established
permission denial; no absence of Android errors is claimed. The pinned stub-output
checker now accepts only the original decompression basenames and
ABI-selected lib directories and excludes top-level host-volume internals
consistently (#1262). Thirteen focused tests pass; real six XML differences
are not normalized away. The structure
capture tool now reads real Darwin xattrs with libc NOFOLLOW calls (#1261);
12 tests include actual local-file capture and error propagation. Read-only
attachments of both published native templates verify54 actual OAT/VDEX
pairs: OAT259/VDEX027 headers, AArch64 ELF bounds, APK/JAR DEX SHA1 and
Adler32, VDEX ZIP CRC lists and first OAT source bindings pass. Both images
retain their original hashes and are normally detached. These offline checks
do not establish ART loading, boot-image/context binding or complete OAT
checksum acceptance. Runtime compiled-code validity, two-template structure and original/runtime parity remain
unverified. Separate bounded lifecycle diagnostics reproduce svc help
output without terminal EOF. A full wait observer once permits natural exit,
but scalar wait recording alone and an idle-worker-only variant both fail
the unchanged180-second bound (180.009 and180.010 seconds). The latter two
signal-free75-second snapshots record SIGQUIT wait entry for the real adbd
child without an observed shutdown chain. Adding an idle worker alone has
not corrected the problem; neither marker absence nor the successful full
observer establishes its cause. These experimental runtimes are not
production corrections or CTS passes. Original-bionic SIGQUIT wait/join and fork/exec under UID2000
pass in an isolated test. The native PTY owner now retains original output
through actual endpoint lifetime rather than unbounded terminal drain
(#1259). Original bionic verifies natural exit with268 unread bytes then
EIO, real fork/exec under UID2000, controlling-terminal operations and
runtime-directory reuse. Nine independent original-bionic read-contract
cases pass for VMIN/VTIME, NONBLOCK/FIONBIO and interbyte timing; blocking
SIGALRM wake and handled/blocked/ignored/orphan job-control cases also pass.
Actual SCM_RIGHTS, fork/exec and native Binder endpoint proofs preserve
ownership, logical flags and hangup without retaining weak observers.
Source integration checks pass for ABI/guest-init/holder. The default
job-control stop cause reported through wait remains open (#1284), and
production Android svc/full CTS replay with the new owner is not yet run.
Native Binder loopers previously retained registered service/file owners
after the outer boot owner dropped, and an actual guest-init stop reported
self-dissent during data-volume detach (#1266). Shutdown now closes looper
admission, interrupts only its known driver threads, joins callbacks before
driver retirement, and releases its owned services/files. Three Binder
fixtures and one NativeServices drop fixture pass, including concurrent
shutdown, borrowed buffer lifetime, self-worker EDEADLK and safe FD reuse.
The current template cohort uses the earlier frozen runtime; actual Android
detach with this shutdown correction remains unverified.
The source also prunes genuinely empty shared owners immediately after system
scanning (#1267), retaining active, disabled and displaced members; three
focused tests pass. Persisted legacy permission migrations are now separate
from the original modern permission projection (#1219): nine focused tests
preserve modern grants/GIDs and genuine fresh/restored legacy serialization.
Neither correction is included in the frozen three-template cohort above.
The source now completes admitted nonincremental system loading before
factory retention (#1220), preserving the original default zero and live
incremental progress; four loading tests pass. It also invokes the existing
shared-UID ABI reconciliation after system/data/stub scanning (#810), before
final metadata publication. Thirty-two ABI tests pass without forcing an
architecture or changing raw parsed code. Actual template replay with these
two corrections now reaches boot231.8 seconds and post-boot permissions238.0
seconds, but the resulting63-file template is invalid. All three compressed
system APK installations fail with "disabled library original disagrees with
saved identity": the current factory settings have completed loading, while
the retained scan record still contains the earlier setting values. No active
data APK remains and the template lacks three APKs plus four OAT/VDEX files.
The identity validator remains intact; the factory-record owner must carry
the actual current setting with its admitted code. The builder also needs a
generic required-payload check instead of accepting zero selected data stubs
(#1269). The source now constructs a current disabled-factory record only
after validating its admitted identity, code and signing; the existing full
setting comparison remains. An actual system-scan/loading/disable/existing-scan
fixture passes and rejects five foreign-record variants. The builder now
derives required compressed payloads from the image and actual pre-boot
settings, checks real APK identity/ZIP CRC and full gzip bytes, and rejects
missing required payloads. A real binary-AXML APK filesystem fixture passes;
the corrected runtime and producer have now completed a fresh template at
boot236.6 seconds/post-boot permissions242.8 seconds with producer exit0.
The new source-derived required-payload check passes and70 files publish,
restoring the missing APK/OAT/VDEX set. Copy integrity and strict structural
correspondence are being audited; full template/runtime acceptance is still
unproven. Actual copy checks now verify all70 files preserve bytes, modes,
xattrs and mtimes. Precise permission counts remain different: packages.xml
contains zero legacy permission items, but runtime-permissions.xml still
contains88 package rows,16 shared-user rows and2984 permission items, against
the original16 shared-user rows and zero items. The separate runtime XML writer
now uses validated persisted package/shared legacy owners instead of the
computed modern permission projection, retaining modern query grants/GIDs.
Two focused serialization tests pass for fresh/restored rows, metadata and
identity rejection. Actual corrected-runtime replay now reaches boot244.1
seconds/post-boot permissions244.2 seconds and publishes70 required files.
Its actual post-boot runtime XML has zero package rows,16 shared-user rows
and zero permission items, matching the original row shape; version0 and the
PermissionController fingerprint remain. The earlier2984-item difference is
preserved as failure evidence. All70 files in this replay preserve source
bytes, modes, xattrs and mtimes; its owned processes and readonly mounts are
normally cleaned. Full permission semantics and complete template parity
are not yet accepted. Diagnostic comparison against the earlier original
still differs in six XML files; a new matched original/native pair is not run.
The source now writes the captured original global permission definitions
and native domain owner through the complete Settings serializer, including
a final publication before constructor capture (#1271). Three focused tests
verify fresh/restored disk writes, reopening, extension preservation and
duplicate rejection without changing modern grant/GID owners. This source
correction is not included in the b04 replay above; actual replay is not run.
An Original permission fixture then exposed a writable-data clone inheriting
its immutable template's0444 mode and attaching read-only before Android
started. The data owner now sets only the new private image to0600 before
publication. A real disposable APFS image test passes write/sync/detach and
preserves the template's hash, mode and inode (#1272). A fresh Original
permission gate using the corrected42 runtime now passes in342.91 seconds:
authenticated Binder readiness precedes property queries, boot completes
within the300-second bound, the authored APK installs, and actual original
ActivityManager decisions deny PID19847/UID10213, allow genuine registered
UiAutomation delegation and deny again after it is dropped. System UID
permission and APK uninstall also pass. Owned processes and mounts are
cleaned. The subsequent Native installer proxy attempt reaches the original
boot and then fails before its proxy/permission assertions: its UID10100
external namespace entry correctly lacks CAP_SYS_ADMIN and returns EPERM
(#1282). Retained Boot references then cause a Data destructor double panic
(#1283); the fixture reports SIGABRT. Its frozen controller subsequently
stops the guest normally, with no owned PID or mounted volume left. The fixture now enters through an authenticated
privileged launcher, drops actual UID/GID/groups/capabilities before executing
original app_process, and checks the resulting Binder caller identity. Weak
Boot capture and ordered native/boot/data cleanup prevent the retained-owner
cycle and preserve original failure evidence. Two lifecycle tests and the
authored NDK launcher compilation pass. The corrected099 runtime replay
now reaches original boot and actual native Binder with UID10100/PID35009.
Credential proofs confirm UID/GID10100 for the app and1000 for the original
permission reader, with empty groups and capabilities. The original reader
then exceeds its15-second bound, so proxy semantic acceptance still fails
(#1287). The authored reader now flushes main/getService/checkPermission/reply
phase receipts with actual PID/UID; the native reader accepts only the exact
complete receipt bound to its credential proof and actual permission result.
Java/D8 linkage and Rust compilation pass; traced Android replay is unrun.
Cleanup preserves the original error and data without a double panic; all
owned PIDs and image attachments are gone. The kernel admission guard
remains unchanged.
The63 required manual-body roster now records36 scoped passes, three
failures and24 unrun bodies. Historical failures included duplicate
Java DataLoaderParams declarations before Android startup (#1295), an
unauthorized UID1000 namespace entry after readiness (#1282), and a
Suspension oracle command that writes66 files but does not return within
the900-second aggregate gate budget (#1294). All owned processes,
namespaces and mounts are gone after cleanup; partial output does not
establish complete runtime assertions. Full aggregate acceptance remains
unproven. The three shared bootstrap fixtures now inject failures into their
actual captured-persistence metadata/directory owners and retain separate
malformed live-getter checks (#1289); all three actual host bodies pass.
The all-fixture Java gate now includes the pinned public API36 compile
classpath and exact original AM permission signature; all fixtures compile
and link against the original framework (#1249).
Fourteen integration fixture files now use a shared birth-bound Binder
readiness owner and bounded property queries within the300-second boot
budget (#1285), replacing15 duplicated property loops. Two actual host
Binder tests pass and all14 fixture targets compile; their affected Android
bodies remain unrun. A separate first Native099 template fails initial getprop admission
with EPERM before constructor/boot/svc assertions (#1286), despite the same
producer and image inputs previously passing on4bb. Its owned processes and
attachments are gone; earlier4bb shutdown evidence remains valid for4bb.
Captured receipts show init changed namespace9ms after the client joined.
The owner now records the actual namespace captured at entry, bound to both
process births, and validates that receipt instead of rereading mutable init
membership. Required mount-entry capabilities are CAP_SYS_ADMIN and
CAP_SYS_CHROOT (#1288); retained UID alone is not authority. The actual Mach
regression fails with the old comparison and passes with the correction,
including stale/foreign/changed-namespace and missing-capability denials.
Native entry retirement preserves live/reused/foreign records; a failed
process-info query alone cannot authorize removal. Source integration passes
one actual parent test with six owned actor subprocesses and ABI/guest-init
compilation. Corrected whole-runtime Native replay now passes initial admission, boot
260.3s and70 mandatory-validated file copies with zero owned PID/mount
residue. A second Native replay boots250.6s and the same-runtime Original
boots295.6s; each publishes70 files with unchanged copy metadata and normal
detach. Domain identities are now compared through validated persisted
owner mappings, including the42 domain owners absent from PackageSetting
IDs (#1291); canonical UUID encoding, bijection and cross-owner references
are checked. Eighteen comparator tests pass. Strict Native-pair comparison
still fails four XML files (primary/reserve roles hash and restrictions);
each Native-to-Original comparison still fails six. No parity acceptance
or ART load/checksum/context acceptance is claimed.
Initial system-package scans now apply the pinned sysconfig update-owner
policy (#1292): fresh non-APEX system packages receive their configured
owner, existing records retain only a matching owner, and session installs
retain their separately authorized source. Three actual scan/factory
regressions pass. A whole committed-source441 runtime now publishes70
files in261.9 seconds with every copy field equal. Actual captured GMS
updateOwner is com.android.vending; owned producer/init/display births,
namespace members and mounts are gone after normal cleanup. Cross-runtime
comparison with prior7a templates still fails and remains qualified; this
one replay does not establish pair reliability or full acceptance.
Eighteen fixture files shorten only disposable path components (#1293).
A canonical-path audit of27 remaining bodies reduces Unix socket path
length violations from22 to zero (maximum101 bytes, limit103); related
lib/integration targets compile. Their Android bodies remain unrun.
The quiet proxy replay still exceeds its15-second original reader bound
without phase output, including a literal flushed before PID/UID lookup.
A separate bounded syscall diagnostic proves successful app_process exec
and ART boot-image loading, with no oracle DEX open or stdout/stderr writes;
it does not establish the later permission/Binder stage. Its failure and
clean shutdown are retained, with owned PID/mount residue zero.
