# Data templates, authorization and storage

[Boot status](../boot-status.md) · [PackageManager evidence](packages.md)

Two native empty-data templates publish 70 guest files each and reach boot
completion at 196.2 and 196.8 seconds under concurrent load. Parity is not
accepted: preferred state differs (#1218), permission/role completion is missing
(#1219), loading state is incomplete (#1220), and shared-UID ABI inheritance is
missing (#810). The isolated native constructor now publishes an immutable settings bundle before
public service registration, retaining the actual unsigned 64-bit query epoch and
PermissionController version. The builder consumes its bytes, file and ancestor
metadata and xattrs; the original image retains its existing capture path without
claiming constructor provenance. Capture and permission-completion tests pass
(one storage, two builder), and related all-target compilation passes. Actual new
image/template replay and consumer checks remain necessary. The nine pinned ART shell commands
now delegate to the original ArtManagerLocal shell owner with actual transferred
PFDs and authenticated inbound caller identity (#1226). Three transport tests
pass, including real driver forwarding of the shell caller, descriptor lifetime,
and original exception/tail handling; complete Java/AIDL, D8 and original-image
linkage pass. One source-derived dispatch guard test and the three transport tests pass;
Rust/Java guard drift is checked against the pinned original command set. Actual
profile creation and official CTS replay remain NOT RUN.
Installer authorization now retains an uncached reader of the original Context
permission owner, not granted permission values (#1230). Public create-session
retains actual PID/UID; commit and emergency decisions re-read current installer
and target UID permissions. The existing typed Maintenance leaf is available
before ActivityManager publication and preserves original Context semantics.
Seven focused tests pass, including grant/revoke/re-adopt and real driver reply,
epoch and descriptor checks. Actual Java delegation and official replay remain
NOT RUN.
SDM admission now reads the original cloudCompilationVerification flag through
its generated Bootstrap getter (94), performs full v3 crypto verification, and
matches current signer certificates to the already verified APK (#1233). Four
focused tests cover actual crypto/admission and live flag owner errors; complete
Java/AIDL, D8 and original-image linkage pass. Official SDM replay remains NOT RUN.
The original ART install completion result now preserves actual per-dex external
profile errors into per-child ADB warnings and PackageInstaller.EXTRA_WARNINGS
(#1234). Atomic package success remains separate from dexopt warning/error
status. Original improveInstallFreeze selects the exception policy: asynchronous
failures log the actual Throwable and continue without a fabricated DexoptResult;
synchronous failures propagate the same Throwable. Six DTO/ledger/real Binder
regressions and a production Java policy oracle pass; Java/AIDL, D8 and original
method/field linkage pass. Actual ART execution and official warning replay
remain NOT RUN.
The separate original-PMS svc reproduction confirms actual Svc execution with
no output or shell-v2 exit frame before the 140-second bound (#1227). The isolated
901eea52 carrier-owner runtime still times out untraced. A later diagnostic
SIGQUIT to a freshly verified owned Svc PID captures original ART main in
DestroyJavaVM/Runtime destruction waiting on SignalCatcher pthread_join; the
client then exits zero. This is post-signal evidence, not an untraced pass or
proof of the pre-signal wait location. All diagnostic processes and mounts are
reaped. Standalone original-bionic regressions now pass thread-directed blocked
SIGQUIT before/after wait readiness, competing-waiter isolation, SI_TKILL and
bounded join, plus the separate external SIGQUIT case. These do not reproduce
the managed ART hang; no production signal defect is demonstrated.

Isolated acceptance fixes retain the running pair unchanged. The complete PM
library gate passes 867 tests with zero failures and eleven ignored tests not
run. Visibility recapture passes five focused tests, loading completion three,
shared-UID ABI inheritance three, and dex-metadata sidecar handling six, including
preflight of all temporary names and restoration after rename failure.
Complete private Java/AIDL compilation, D8 conversion and strict original-image
linkage pass. These source checks do not establish deployed Binder, template or
CTS success. The corrected official-XML collector passes three actual paired-XML
regressions and six comparison tests; it binds exact command, device and wrapper
lifetime and retains ambiguity as an error. Current frozen campaign association
failures remain NOT RUN until a fresh campaign uses the correction. The carrier retirement owner now retains failed retirement until a real ACK,
without replacing a completed syscall result (#1229). A new actual release
triggers synchronous retirement; socket observations cross its owner barrier,
while pipe-only readiness and getpid retain their results. Actual lease/discard/
reconnect/EOF and dead-service noninterference regressions pass. The complete ABI
library gate passes 242 with zero failures and 16 ignored; controlled helper
entries execute through their parents, and the two standalone performance benches
remain not run. Its FUSE CLI helper input is the hash-pinned frozen b04 executable,
not proof of a newly deployed runtime. The poll FD fixture is process-isolated
from other tests' global FD state. Actual Perfetto/adbd crash replay remains
unverified (#1207, #1221). The isolated native carrier now uses an opaque PIPE
writer token with a retained reader and one process-owned kqueue reactor (#1231).
Actual final kernel reference loss drives EOF, including queued rights and a
SIGKILL recipient that never authenticated. Reciprocal pipe identity protects
registration, and ordinary pipes remain unclassified. Host library gate passes
54 with zero failures; its one ignored child helper executes through the parents.
Actual ABI import/re-export/discard/reconnect/ACK/EOF regression passes. No known
pre-auth failure is waived. The live b04 cohort still uses the older carrier;
all common runtime binaries must be rebuilt coherently before runtime replay.

The inactive UM redirect gate verifies all 14 original PMS
call sites. An isolated experimental C worktree has built redirected services.jar and its
matching oat/vdex and derived image; the default image remains original. Experimental C boots now reach the redirected native PM main.
The first attempts exposed startup ordering defects: native image mapping
must open the actual mounted guest `/data` only at PM entry, and the headless
mode Binder query must follow original UM registration. C now reaches the
raw-scan entry after UM creation. Initial APK scanning follows the original
`InitAppsHelper` `/data/app` scope and does not require the later mount service;
adopted volumes stay on the post-mount listener path. Early scan now uses original parser/AppsFilter constructor
state; provider-backed policies bind at the later original systemReady phase.
First-boot Settings/restriction publication precedes protected preferred/browser
reads. These controlled C startup fixes are not yet CTS/app acceptance. Adding an adb bootconfig
key now preserves the default `hardware=aim`; without it the wrong init/fstab
prevented zygote startup. These fixes are under controlled boot verification;
C now parses original system APKs with actual display density and the captured
resource locale in both initial-scan and runtime APK owners (#721), alongside
the native SystemConfig features. The host-only pinned framework APK regression
passes Korean/English resource selection, changed density and rejection of
missing locale/density; no guest boot was rerun (2026-10-28). The current
C44 passes RoleController/window startup, but GMS provider startup still hits
another prepared-mutation race. All common prepare callers now serialize native
capture/prepare under the same gate where owner side effects permit it; installation
codes use fieldwise latest rebase after their actual lower-owner work (#1055).
Application-data plans retain their true source capture. Latest selection, conflict
checks and publication share the coordinator lock, and callbacks run after release.
Two exact interleaving regressions pass. Caller-preserving native CLI read/install/
mutation cohorts compile with original helper APIs (#1052). C45 full Java/linkage/
Rust/oat/image build passes; native full gate 726/0, eight ignored not run.
Native component-use, event, verification and installer visibility now reuse the
resolver of their immutable query capture (#1056). Host cache-isolation and
publication/concurrency tests pass (2026-10-28); no guest boot or timing rerun.
C46 reaches `sys.boot_completed=1` with zygote running and native PM active.
Native read CLI lists the actual packages and resolves paths/features; HOME resolves
to `dev.aim.home/.Home`. Original Settings cold start completes with `Status: ok`
(13.501 s under the concurrent host load). Local Calculator installation reaches
the installer but fails its device-policy generation check; this is not an install
pass. Original
Googlesdksetup provider startup fails when its own getProviderInfo returns absent;
this remains under owner-level correction. C47 Java/DEX linkage, Rust/oat and derived-image build pass with saved factory
runtime capture for persisted disabled-system packages. C49 repeats the C46 data and reaches `sys.boot_completed=1`, after fixing
completed-scan persistence on restored boots and bounding installed-application
Binder replies. `dumpsys --pid package` and `package_native` both return the
actual native guest-init owner PID, distinct from original SystemServer.
Repeat-data boot completion is verified. Afterward Settings launch times out and
SystemServer watchdog reports blocked foreground/main/UI/AM handlers; its traces
are preserved. A local Calculator installation rejects a host path at the original
installer context boundary. The host-to-guest installer context mapper and snapshot lock scopes are corrected
in C50; C50 still hits a main-thread startup Watchdog while original connectivity
systemReady waits, so it has no app/CTS pass. Actual snapshot traces and the native
usage coordinator path are under investigation. C51 integrates the raw-FD/vold/
FUSE owner cohort: eleven focused syscall/backend/cache tests pass, including a
SIGKILL writer and actual write-before-release; its helper is exercised by the
parent test. C52 reaches boot completion and Settings launches with `Status: ok` (21.631 s
under host load), HOME resolves to AimHome and both public service PID queries
identify guest-init. The actual FUSE mount rejects the original trailing-comma
options (#1081); its parser correction passes a focused regression. Calculator
installation reaches permission-candidate runtime validation but fails setting/code
identity. Contacts provider enumeration null-metadata rejection is corrected at the query
owner with a passing focused regression (#1082); actual replay is pending. Post-boot app ANRs and a subsequent foreground/main Watchdog remain. A native
sample confirms each component/usage publication repeatedly serializes the whole
parsed APK inventory under the publication path; owner-local immutable code reuse
and usage-only projection now pass focused regressions (#1083, #1085). C53
includes install-candidate runtime rebinding (#1084) and provider metadata lookup
(#1082), reaches boot completion with native PM ownership and starts the original
MediaProvider ExternalStorageService/FuseDaemon through its original JNI and real
raw-FD handoff. The subsequent per-user bind layout lacks `/mnt/installer/0` and
fails a FUSE bind (#1086 scope); it is not a mounted storage pass. Calculator
installation advances to a missing candidate library dependency inventory (#1084).
A later original scheduler request for isolated UID packages raises unsupported
and kills SystemServer; exact UID-query semantics are under correction.
C54 reaches boot completion and Settings starts cold successfully (9.008 s),
with no SystemServer fatal/Watchdog observed during that check. The selected
isolated/compute/SDK UID regression passes (#1089). Installer and Android-writable
view roots exist (#1090), but a real FUSE target lookup for Android/data still
returns ENOENT, so the volume is unmountable. Local install now advances past the
library graph and fails the legacy permission package inventory. These producer
gaps are under correction; original MediaProvider mount, CTS and full app
acceptance remain unverified. The first actual host parsing-module run reaches
UsesSdkTest over authorized adbd/Tradefed and fails on the legacy candidate
inventory and `<extension-sdk>` support. The run is interrupted after an image
rebuild force-detaches the live derived mount; its partial results are not a
module pass. The experimental image now includes main's adb init configuration,
Active-image rebuild refusal now has a live guest lease check: exclusive image
mutation is refused while guest-init retains its reader. Readers now wait for an
in-progress builder's exclusive lease, with read-specific lock errors (#2358).
Two-process host tests cover waiting, fail-fast rebuild refusal and releasing
leases before changing modes; no guest boot was run (2026-10-29).
C55 reaches boot completion
and original MediaProvider reports emulated;0 mounted, with real installer/FUSE
Android data paths. Settings starts cold (26.448 s under load). adb/Tradefed now
runs the parsing module; extension-sdk parsing reaches commit and two official
manifest-fixture regressions pass (#1097). Install-context/candidate generation
and usage-runtime rebasing still fail, and adb shell storage remains an empty
caller view pending namespace alias correction. The completed official parsing module reports zero passed and eleven failed tests;
its XML is retained. Install snapshot/usage rebasing, init bind-source propagation,
setgid creation inheritance and blocked default SIGCHLD handling have focused
regression passes (#1100, #1098, #1099, #1101). C56 includes these fixes and
C56 reaches boot completion and mounts through original MediaProvider again;
Settings starts warm successfully (4.714 s). Calculator install now fails the
final scan publication with Stale, and the caller storage view remains an empty
anchor because init bind provenance is absent from the generated path-map. The
official parsing module replay exercises all eleven tests and all fail at original
permission PREPARE (exception -4, null message); official XML confirms zero passed, eleven failed and one completed module.
C56 shutdown completed before the next image rebuild. Atomic install publication
and failed-session reopening regressions each pass (#1100, #1103); C57 includes those fixes and the init path-map preservation correction; its
controlled repeat-data replay reaches boot completion and original FUSE mounting.
Both guest-shell and real adb shell UID 2000 see the actual media_rw directory
inventory rather than an empty anchor. Calculator install advances past final
publication Stale but fails post-install permission lifecycle/live state matching
for an unrelated existing package. Zygote later aborts in GetOpenFdsIgnoring/Restat
and restarts the system; this is under kernel investigation. C57 CTS diagnostic
option trial is rejected during configuration, so its tests are not run. A later
unmodified-harness single UsesSdk test executes and fails; exact PREPARE logging
identifies original AppIdPermissionPolicy.trimPermissionStates line 1585 throwing
NullPointerException from onPackageAdded. Receipt UID scope and original permission
owner lifecycle are under correction. Final single-test XML confirms zero passed, one failed and one completed module.
C57 is stopped before rebuild. An interrupted internal mount-journal lock
regression passes (#1104); whether it caused this zygote abort needs replay.
C58 starts with fresh disposable data and reaches boot completion. The first
Calculator PREPARE completes but install-base validation rejects a changed
publication; a subsequent unchanged official CTS-generated APK immediately
reproduces trimPermissionStates NullPointerException. This establishes a failed
PREPARE cleanup gap in one fresh boot; neither installation passes. C58 Settings
starts warm successfully (4.601 s) and storage shows actual FUSE content. C58
is stopped. C59 includes committed-aware original permission rollback, UID receipt
scope, exact install identity diagnostics and the typed original DVS XML/settings
bridge; Java/image linkage and native tests pass before controlled replay. C59
fails construction because existing-install completion reaches domain reconciliation
before domain initialization. Its runtime initializer now follows persistence
installation and precedes installer construction. C60 reaches boot completion
without that failure or the previous null DVS connection. Calculator installation
advances to PACKAGE_ADDED, but original OverlayManager then throws native
`internal mutation base changed` from overlay publication and kills SystemServer.
Native durable commit and query publication precede this PACKAGE_ADDED event;
committed reservation release retires permission scopes without rollback. The
CLI completion is interrupted and is not counted as a pass. C60 is
stopped. Internal mutation publication now retries pure verified operation
preparation if usage/context publication wins the final prewrite CAS; bootstrap
and persistence identity and true field conflicts remain checked. Rust compile
passes; C61 reaches boot completion and retains Calculator at its actual
/data/app path. Explicit Calculator cold start passes (2.197 s). The implicit
MAIN/LAUNCHER difference is original AMS MATCH_DEFAULT_ONLY behavior, confirmed
with the same explicit query flag returning no activity. Repeated official CTS
generated APK install fails final query publication scan-owner validation but no
longer raises PREPARE NullPointerException or rollback errors. SystemServer remains
alive during these checks through the final pre-shutdown query. Canonical
scan/usage exact-base CAS and latest install query recapture are implemented;
six usage-owner regressions and the full native cohort pass. C62 still detects
postcommit target-code replacement by a nonusage publisher. Freezer-specific
canonical/query-lag preservation passes seven actual owner regressions; C63 still
reproduces target-code replacement by another publisher. Caller/location and exact
identity diagnostics at C64 identify internal_grant_implicit_access as the actual
stale publisher (system_package_internal_implicit.rs:56), replacing the new
committed path with the previous path at the same version. C64 remains alive
through replay and is stopped. Typed visibility/query-lag publication is being
corrected with eight passing owner regressions. C65 reaches boot completion,
installs and publishes the actual new CTS-generated APK path, but postpublication
monitor validation rejects a newer coherent query snapshot. SystemServer remains
alive through the final path query and C65 is stopped. Receipt-based monitor
validation uses actual target identity/receipt and passes its regression. C66
returns Success for the unchanged official generated APK. Its full parsing module
then reaches SDK assertions and finds missing minExtensionVersions dump output;
an asynchronous original DVS save races new native package attachment and kills
SystemServer with an attached-universe validation error. These two gaps are under
correction; the module is not a pass. Dump field and DVS baseline merge
regressions pass. C67 completes the official module with five passed and six
failed tests; the remaining failures are native install/context owner changes.
No SystemServer fatal is observed during the completed run. Typed unrelated user
state rebase and isolated context publication pass regressions and the full
native cohort. C68 progresses through seven tests with one blank install failure
before an asynchronous DVS export of a retired UUID kills SystemServer during
test eight. The run is stopped after stalled recovery and remains partial, not
a completed module. Previous-baseline/no-delta UUID validation now passes three
regressions; C69 adds that fix and owner-specific install exception provenance,
reaches boot completion, and official CtsPackageManagerParsingHostTestCases XML
confirms all eleven tests passed, zero failed and the module completed
(2026.10.08_17.02.43). SystemServer remains alive after the run. Full C CTS/app
acceptance remains incomplete. C70 verifies Calculator update and Chrome install
both return Success, and original libchrome loads directly from its unchanged
APK after ABI preparation. Chrome first-run later hits an input-focus ANR;
launch acknowledgement is not an app pass. Timestamp formatting and
instrumentation CLI are implemented. C71 actual instrumentation list succeeds,
and PreferredActivity now executes device tests but fails preferred-add permission
semantics (zero host tests passed, two failed). PackageSetting actual device
checks of first install time and code path pass, including code path after real
reboot; both host tests fail cleanup because SDK-library removal policy has no
real flag producer. A typed original hidden Flags leaf fixes that gap. Preferred
Context permissions now use authenticated live original AMS checks, including
shell permission delegation. C71 is stopped before the next rebuild.
The original DVS verifier proxy and immutable signer owner fixes pass Java/image
linkage before their next runtime replay. C72 preferred add/delegated permission
checks pass before reboot, but duplicate preferred restoration and removal
cleanup fail. The exact original preferred XML admission rule and library/runtime
removal recompletion now pass native regressions. C73 finds a nonshared UID
incorrectly cast as SharedUserApi; C74 corrects that and identifies strict
settings removal mismatch. C75 shows native query Settings have 42 UID-less APEX
metadata records and transient/shared-UID runtime fields absent from parsed
packages.xml. Shared UID and removal Binder lifetime are fixed; persistent
settings projection now reuses the actual writer/parser with strict persistent
field equality. Its projection/removal regression and actual System DVS disk
fixture pass. C76 reaches boot completion and actual preferred-test APK uninstall
returns Success, with no DVS fatal observed. PreferredActivity full CTS replay
completes with one passed and one failed host test: reboot duplicate state passes,
but uninstall leaves one live preferred entry. PackageSetting device/date/code
checks pass, while cleanup detects canonical removal CAS and postcommit query
publication races. C77 adds actual preferred removal callbacks (including factory
KEEP_DATA), atomic single-file metadata/setting removal, latest canonical query
publication and consistent persistent owner checks. All native tests pass before
replay. C77 reaches reboot preferred verification but an old DVS export after
actual package deletion is rejected as foreign and terminates SystemServer.
Exact unchanged previous-baseline deleted attachments are now handled without
reinserting deleted records; foreign UUID/signature and altered retired fields
remain rejected (six regressions pass). C78 stops before module execution because
installer session recovery checks a missing prepared stage at XML read boundary.
Original readFromXml does not impose that existence check, and successful
nonstaged sessions must be removed from active persisted inventory; both owner
lifetimes are corrected: read-boundary regressions pass six tests, ordinary
root/child success retirement preserves history/allocated IDs and passes its
regression. C79 boots the same failed-history disposable data successfully, with
all native tests passing. PreferredActivity device checks pass before reboot,
but the replay cannot finish: original MediaProvider hits a startup ANR and dies,
while vold retains the FUSE callback device fd during bind setup. Actual sdcard
stat blocks in FUSE read_reply and Tradefed reports external storage unavailable
after 239 seconds. This incomplete invocation is not a module pass. The vold
callback now transfers its original fd and releases its local owner before bind
setup (#1127). The actual broker/duplicated-fd/pending-LOOKUP daemon-close
regression passes (one test, no skips), and the derived image rebuild succeeds.
C80 reaches reboot completion with the actual FUSE storage accessible (17
media_rw-owned directories), and its second preferred host test passes live
addition, state checks and reboot verification. Its first test starts with one
preferred entry retained from the aborted C79 run: original CTS setup installs
without clearing preferences, while teardown deletes the package. The following
initial-zero check passes after that actual deletion. A clean full module replay
completes in C80: official PreferredActivityHost XML records two passed tests,
zero failures and done=true (2026.10.08_19.39.52). Both host tests perform actual
reboot verification and cleanup. Broader 66-module/app acceptance remains
incomplete. Removal persistence lock order is also corrected (#1128): disk is
locked before canonical snapshot publication and released before query callbacks;
the actual four-publication regression passes without skips.
C81 integrates that lock-order correction. PackageSetting device first-install
time and code-path checks pass across both reboots; official XML records two
passes, zero failures and done=true (2026.10.08_19.49.49). Original bugreport
collection finishes after 380 seconds; this was not a proven deadlock. Its duplicate-uninstall warning is the original
host cleanUp followed by automatic APK teardown; the first removal and absent
package assertion pass. The separate WifiUtil postcheck install reports a blank
original exception during committed package-added effects; this remains an open
validation failure. Explicit retained Settings policy, native boot owner and
signing transport gates each pass with zero skips after test owner initialization
and keyed URI-group assertions are brought current. The full original-ART parcel
oracle fixture compilation gaps are corrected (#1130): complete own AIDL and
original compile-only API closure, immutable-cache ownership and duplicate methods
are reconciled. The current compile gate passes; actual ART execution is pending.
C82 adds package-added callback provenance and passes the Java/image build.
An unchanged official WifiUtil install succeeds on the fresh runtime epoch, but
current ParsingHost replay fails its first install: packageAdded cannot find the
committed generated package in the query snapshot (actual NPE at the typed bridge
state lookup). Original DVS subsequently rejects that same package as foreign and
terminates SystemServer. The incomplete invocation is not a current module pass;
the Java cache owner concurrency is corrected (#1129): only same-thread
recursion retains an older graph, independent captures publish monotonically, and
version/capture RPCs run outside the Store monitor. Domain lifecycle admissions
carry exact captured generations and native receipts; unchanged queued removed
records are accepted only until acknowledged absence, with foreign/altered states
still rejected (eight owner regressions pass). The current native service suite
passes 787 tests, zero failures, eight ignored; coherent original image and
updated oracle compilation pass. The full original-ART parcel integration passes
one test, zero failures, zero ignored in 231.46 seconds after genuine reader header
owners are connected in its fixtures. It exercises original modern domain events,
Settings defaults, incremental signatures/permissions, keysets, nullable URI rules,
UUID modes, TimSort and user selections. C83 ParsingHost reaches eight successful
test completions without the earlier snapshot/DVS fatal; official current C83
ParsingHost XML then records 11 passes, zero failures and done=true
(2026.10.08_20.20.45). The explicit original libcore TimSort gate also passes,
one test with zero failures/ignored. A separate Bluetooth component mutation
exposes keyset allocation-counter regression during concurrent installs; that
owner race is corrected with exact unchanged pool/role validation and complete
durable KeySets retention (#1132); its real allocation/retirement regression
passes. Internal graph preparation remains outside publication/disk locks.
Chrome C83 renders FirstRun but still reaches FocusEvent ANR and exits. The
resolveService owner now uses its exact captured native computer endpoint without
eager whole-Java-graph construction (#1131), preserving caller/filter identity
and install candidate scope. Coherent original/native builds pass; actual C84
Chrome and keyset runtime verification are pending. The original domain transport
fixture also seeds persistence from its actual current capture before commits;
its prior stale-capture failure is awaiting a full actual replay.
C85 replaces whole-graph usage revalidation with a sealed validated usage delta
(#1133); ten targeted and 789 aggregate native tests pass. Chrome still reaches
FocusEvent ANR. Its actual SystemServer trace identifies queryIntentReceivers
materializing the whole Java package graph while AMS holds its lock; the next
typed query-only owner correction passes compile. C86 then identifies
filterAppAccess/canQueryPackage/isSameApp/getApplicationInfo full-graph capture
under AMS; those pure DTO/bool paths are converted together to exact native
query captures (#1131), preserving caller identity, aliases and candidate scope.
Actual C87 replay remains pending. The domain fixture is repaired to use its
actual persisted domain state and retain captured uninstall-block ownership;
the exact host-only lifecycle/persistence reproduction passes in 6.64 seconds.
The actual original ART domain transport replay passes 1/0/0 in 213.27s,
including the 4,000-entry original Binder oracle, and keyset transport passes
1/0/0 in 125.27s. The root-only crash child helper is not an independent gate.
All seven meaningful originally excluded library gates have now been explicitly
executed successfully. Actual ART pure-query and mapped-page usage-isolation gates now pass; the
package-add concurrency fixture uses a real external APK installation. C96
exposes the mixed scan/query lease (#1140); the corrected C97 replay passes.
C87 native ParsingHost campaign records 11/0 with module complete; the current
original campaign records Parsing 11/0, Preferred 2/0 and PackageSetting 2/0.
Both stop normally between modules before the next image revision. Chrome
C87 still reaches ANR in full Java package-owner reads. The owner now exposes
a metadata revision inherited only by sealed usage-only snapshots, plus an exact
versioned bulk usage capture. Java reuses immutable metadata while rewrapping
changed active usage and rebinding shared/UID members; detached original settings
and previous snapshots retain isolated usage values. Eleven targeted Rust cases,
full device-services compilation and 790 aggregate native tests pass (nine
ignored in that aggregate, including the separate host reproduction and crash
child helper). Actual original ART query/usage gate passes 1/0/0 in 68.56s: the real mapped
version page and internal usage producer preserve latest/previous usage, detached
settings and transient-state isolation. Latest complete oracle ABI compilation
also passes. C88 quiet Chrome cold launch reaches 2612ms and web launch returns
1915ms, but another ANR occurs, so the app gate remains incomplete. Isolated UID
query-only capture now retains unchanged validated metadata while updating the
query version (eleven owner regressions pass). Existing binder-trace can now
record non-destructive pending/returning nested transactions every 250ms
(#1134, actual nested byte-protocol regression passes). C89 host build and actual live Binder trace capture complete; Chrome remains
unverified because the captured runtime reaches ANR. Package-add concurrency now has a genuine external-install publication seam;
C96 exposes a mixed scan/query lease (#1140), corrected and verified on C97.
C89 trace captures 4,086,703 completed calls over 259.63s; 96.638% are
ScanSnapshot/Computer metadata/lookup calls. The Chrome bindServiceInstance
request is delivered in 1.792us yet waits up to 14.487s inside the service,
without evidence of driver delivery starvation. Base-aware query publication now
compares the complete native owner, normalizing only active usage, and retains
metadata revision only on exact equivalence. Real metadata changes still receive
a new revision and full validation. A full-suite empty-graph regression exposed
usage normalization on unchanged input; that boundary is corrected. Latest
aggregate native tests pass 792/0, ten ignored. C90 still reaches ANR.
C92 bounded creator diagnostics prove both duplicate app-data state publications
and actual per-package component user-state changes trigger whole metadata graph
reconstruction. Duplicate unchanged receipts now retain metadata revision while
persisting/publishing normally (13 regressions pass). Replica deltas compare each
package's and shared UID's records by content, ignoring only the capture version
and active usage, through unique lease-owned comparison capabilities (#1400): a
capture, including an install's permission candidate and a mutation reservation,
refetches only the owners whose records changed; an expired base uses full
capture. Store queries run on the current capture's Computer, and native passes
read system_server's per-package owners in one `transactBatch`. Current
whole native suite passes 794/0, eleven ignored and full Java builds pass. C93
completed Binder calls fall to about 282,898 over 173.9s versus roughly four
million before; Chrome still ANRs. Its actual main thread waits 3.5335s in
registerReceiverWithFeature during the five-second FocusEvent window. C94 real native runtime scoped-user ART oracle passes at UID1000 using
original public IPM on disposable Calculator: stopped/component changes, old/new
state and code isolation, and expired comparison fallback complete with exit0.
C97 also passes the real shared-UID branch using original Downloads UI
(shared android.media, UID10103): changed members rebind to the current record,
old views stay isolated, comparison expiry holds and original stopped/component
settings are restored. The process exits0 with member_rebound_verified. C94 quiet cold launches take 1.34–1.56s but still reach FocusEvent ANR. C95
uses the same native image with pending/completed Binder tracing: its 8.69s
registerReceiver call begins after the first timeout and therefore does not
establish the cause of that timeout. A no-SIGQUIT pre-timeout host sample of
original Chrome finds 715/1934 main-thread samples in procfs maps, including
682 repeated mount-root canonicalizations. Each procfs maps read now captures
one inverse namespace view and resolves each visible host alias once (#1135),
retaining direct/canonical prefix precedence and observing mount/symlink changes
on new reads; all six VFS regressions pass and the C linux-run build succeeds.
C96 boots the same native image with this lower-layer change. Its new pre-timeout
sample shows procfs maps below 2% of main samples versus about 37% before.
Two early cold attempts still ANR; a later quiet cold launch completes in 1810ms,
stays alive without observed ANR, opens the web URL in 449ms and actually renders
the page (capture checked after dismissing the original Chrome notification prompt).
This establishes the quiet app flow, not early-boot or complete app acceptance;
remaining FUSE/path work and the full CTS/app/template gates are still pending.
The actual package-add concurrency oracle now runs at UID1000 with an unchanged
official CTS APK and catches new canonical metadata paired with an older Computer
(#1140). Query-bound capture now retains the published query owner's own scan;
raw boot metadata capture remains separate. A real System/ServiceHost Binder
regression passes across canonical-before-query publication. Installation publishes
the APK but its subsequent bound-session close fails after registry retirement;
live Binder session capabilities now retain the actual terminal owner/count
through registry retirement with weak indexing and last-capability cleanup;
two focused regressions pass. C97 actual original APK installation returns
Success with exit0 and no post-commit cleanup exception; the original ART
package-added concurrency oracle exits0, proving retained old reentry, independent
new installed capture and monotonic publication. The shared-UID oracle also
exits0 with member_rebound_verified and restores original user settings. A separate actual FUSE path-walk
LOOKUP reference leak is corrected (#1139); ten real protocol regressions pass,
with C97 runtime integration complete. A fresh frozen native 66-module campaign
starts in separate disposable data alongside the original campaign. The first
fresh native Parsing attempt records 7/4, including an early invocation before
boot completion and real subsequent failures after SystemServer watchdog/keyset
divergence. It stops at the module boundary with XML/logs/dumps preserved; it
is not acceptance evidence. Fresh-template native CPU samples show repeated
grantImplicitAccess AppsFilter construction inside the bootstrap mutex while
AMS holds its monitor. Typed visibility-only capture now retains validated
metadata and its static resolver relations. Resolution/preparation run outside
the bootstrap mutex, with epoch/base checks before publication; 17 visibility
regressions and two strict fast/full parity cases pass. Fresh runtime replay is
pending. The keyset mismatch comes from native installation
persisting canonical metadata before publishing queries while the metadata
actor uses the previous query owner. A typed installation permit now serializes
durable/canonical commit through query publication with metadata mutations,
including compressed activation without recursively locking the same gate;
original callbacks run after release (#1142). Real SPKI/durable publication,
already-held permit, foreign permit rejection and callback release regression
passes; strict pool/role checks remain. Latest full native suite passes 799/0,
eleven ignored, and the C host build passes. A new fresh native cohort verifies
boot_completed and both package services before invoking CTS; Parsing completes with official XML 11/0; PreferredActivity is running,
including a real reboot, without the previous watchdog/keyset crash observed
so far. The full 66-module result is still incomplete. C98 separately passes a newly authored ordinary WebView consumer:
the original com.google.android.webview 133.0.6943.137/694313732 provider completes
relro 1/1, starts its renderer, returns the exact JavaScript DOM marker and renders
local HTML/SVG in an inspected capture. Reproducible probe source is in
tools/webview-probe; originals remain unchanged. Settings storage/default-app and
Chromium app-info screens render. C107 with the pinned instant-view
permissions/HOME/AppPrediction policy (#987) and the original SUSPEND_APPS plus
other-user-only FULL cross-user rule (#1145) renders the original app-permission
screen (Calculator notifications listed, 2650ms cold launch) and Wellbeing
dashboard (704ms warm launch); foreground activity receipts and inspected
screenshots confirm both. Later isolated Chromium process-group creation kills
SystemServer (#1153), so this is bounded UI evidence, not full app acceptance.
