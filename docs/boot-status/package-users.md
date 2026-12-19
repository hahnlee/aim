# User visibility, parcels and permission state

[Boot status](../boot-status.md) · [PackageManager evidence](packages.md)

User-state lookup
applies the original user-existence/cross-user/visibility contract against the
same capture, retaining nullable package names. Visibility denial returns the
original name-not-found service-specific error; missing users/cross-user
permission deny with SecurityException. Native projections preserve all-web-host
hash order, verified-over-selected priority and per-user link handling (default
allowed), including an attached package with an empty web-host map. The UserState
parcel uses the original 0x8 flag byte, UUID/name, typed UserHandle and shared
map/blob codec. Sixteen original add/migrate user-state replies for users 0/10
match exact native bytes. Native Binder tests cover empty-map/default-allowed
replies, null/missing names, tails and app cross-user denial (0.91s). The original
ART Binder client now reads both large Info and UserState replies with an FD,
checking all 4,000 user domains, user ID and link handling (14.08s, no skips). Info uses the same
captured package-name resolution (Settings renames and visible static libraries)
and native attached owner/policy, with requested-name lookup kept distinct from
resolved code. It returns null without auto-verification domains and the original
service-specific name-not-found code with a null message for unavailable code.
The publisher fixture covers null info, missing/null package names, malformed
requests and app DUMP denial. Native info keeps signed Java name-hash order and
hash-collision insertion order. Eight original add/migrate Info reply parcels
match exact native bytes. Host maps use the original UTF-16 size estimate including
reply headers, inline maps/short blobs and FD-backed blobs. The new aim-ashmem
crate shares backing-file flags/state encoding with the existing syscall owner;
only a disposable unlinked region is created. Five ashmem ABI tests pass,
including native region size/device/protection and rejected writable mappings.
The original ART creator reads 4,000 entries from a native FD-backed Info packet:
the test passes its FD to a disposable client and installs the file object at its
native Parcel offset. A separate original ART client now resolves the actual
native DomainQueries endpoint through ServiceManager, calls its generated Info
transaction and reads all 4,000 domains through the original creator. It asserts
the reply contains an FD (12.76s, no skips). This uses a test-only native code
metadata copy with added auto-verification hosts; no APK/image/extracted tree is
modified. seInfo/shared-process values are recomputed at their owning stages,
then the normal runtime/domain completion and validated capture publication run.
The test registry implements pinned checkService2's Service/ServiceWithMetadata
framing. Failure-only AndroidRuntime logging identified the earlier SIGKILL as
this registry's missing checkService2 response; that scaffold failure is fixed.
This proves real Binder FD transport; it does not prove full native PMS startup
or the named app/CTS migration gates. Native codec tests cover the exact 32 KiB boundary, UTF-16 surrogate pairs,
small inline blobs with a large prefix and empty-map behavior. The full original
parcel fixture passes (30.55s, no skips); service units pass 488 cases (five
excluded from the default run, 0.49s); binder-host units pass 14 cases (0.02s).
The image/original-PMS template build passes (six rebuilt, 36 fresh, 53.5s);
final host build is fresh (13 nodes, 0.3s). Same-process service
lookup now retains and dispatches the returned local object (#961), with the
original BBinder calling identity rule: an incoming caller's UID/PID is retained
through a nested local call, then restored; outside a call, the host service's
own Android credentials apply. Local request FDs close after dispatch and reply
FDs close with the received reply; retained files remain valid. Native tests
exercise app identity through the actual domain-to-permission call, local service
replacement and malformed replies; binder-host tests cover owned/inherited
identity, file retention/close and transaction failures. The complete binder-host
suite passes (14 unit cases, one backend integration, six transport cases).
Remote handle references and death notifications retain their driver path;
local objects have no remote process death registration. Local lookup is repeated
so replacement does not keep a cached old node. The existing native node release
gap remains #568. The retained bootstrap bridge now delegates
UID-specific verifier checks to the current original domain owner's proxy,
rejecting missing owner/proxy and negative UIDs instead of inventing identity.
Native authorization combines this producer, original permission front-end checks
and captured users/AppsFilter, checking bootstrap/query identity before and after
callbacks outside the publication lock. Native tests cover current root/system
queries, denied app internal calls, stale-capture rejection, per-user verifier
UID replies and malformed responses; publisher fixture passes (0.74s). Original
ART verifies seven controlled-proxy UID delegations, the actual original unavailable
proxy, missing owner/proxy failures, negative UID and actual foreign-UID denial.
Active installed verifier component selection and app permission-front-end
integration against live system_server remain unproved. The fixture runs the image's original collector with a controlled
compatibility override and original mutable ApplicationSharedMemory owned by
the disposable oracle process.
The original ART fixture now invokes DomainVerificationService.addPackage and
migrateState over one native parsed package and four persisted-state inputs:
pending state, immutable
system linked-app state, and restored state with matching/mismatched signatures.
All eight persisted attached states match the native owner, including migrated
state codes, filtered user hosts and link-handling booleans. Six signature-digest
cases match original PackageUtils (zero/one/multiple signers, reversed order,
duplicate signer and empty certificate bytes). The complete parcel fixture passes
(30.18s, no skips); release units pass 488 cases (four excluded from the default
run, 0.49s). The full build passes (17 nodes rebuilt, 25 fresh, 0.7s);
the image/original-PMS template build passes; final host build is fresh (13 nodes, 0.2s).
URI-group migration, pre-verified transitions and missing-owner recovery
are unit-tested/source-compared but have not run against the original service.
Verifier delivery, production boot domain-state publication and native domain
Binder registration remain unproved. Native cache read/write and facade serialization
now reject null max/min aspect ratios for activities and receivers, matching
the original ParsedActivityImpl Float-unboxing failure (#958). The original
parcel fixture checks zero/nonzero values with exact roundtrip bytes and both
independently null fields for both component kinds. Release units pass 488
cases (four excluded from the default run, 0.49s). The full build passes
(17 nodes rebuilt, 25 fresh, 0.7s); final host build is fresh (13 nodes, 0.2s).
The earlier original policy fixture
compares actual PlatformCompat at SDK 28/29/30/36. All test targets compile;
compilation does not count them as executed. The image/original-PMS template
build passes (57.7s; nine rebuilt, 33 fresh).
The facade is not registered, and
native visibility/version-page refresh and default native activation remain unproved;
original debug-build application remains unrun (#946). System.complete_package_scan now resolves
native library dependencies from the exact retained bootstrap bridge, completes
runtime from native usage/seInfo/dependency owners plus explicit retained inputs,
and publishes through that same bridge/base gate (#937). Original policy calls
run without the publication lock; failure does not replace the previous version.
The pinned-image bootstrap fixture scans the actual framework APK through saved
system/data phases, supplies explicit fixture migration/fixed/process owners,
then verifies complete publication and actual service-host Binder code access.
Missing permission inputs and original policy rejection preserve the prior Store.
The daemon's initial, saved-system and saved-system/data scan APIs now require
the caller's explicitly captured bootstrap bridge (#943), carrying the same
identity to completion/publication. They reject missing or changed owners before
policy reads and recheck that identity before returning a completed scan; they do
not recapture a newer bridge between phases. The fixture rejects a distinct
wrapper of the same Binder in all three entry points without changing the saved
candidate. Actual Binder replacement/current-owner death fail the same identity
check. The explicit pinned-image integration passes (0.66s); ordinary release
units pass 470 cases (0.47s), with three ignored/not run. The host build passes
(14.7s; three rebuilt, 39 fresh). This is an invoked native completion boundary in
the bootstrap fixture, not the running NativeServices boot producer or native
package activation. This does not prove original-service adoption or CTS. Mapped APK signing
source IO classification is verified (#920). The runtime scan diagnostic now performs
collection before its saved-record reconciliation as well: it retains original
GSF current flags 23 and compares complete package settings. Original PMS runtime
comparison passes for 243 active/3 disabled packages, 16 shared UIDs and 23
libraries, with saved sequential loops covering 240 system and 3 selected data
APKs from parsed-only system and data inputs (39.87s). This is an owner diagnostic, not native `package` default boot or
CTS acceptance. The normal AST importer now derives public keys after completing the current
certificate list. Invalid DER clears prior package/shared UID signing after
table mutations; missing counts retain existing targets, and each initiator
container gets a fresh signing owner. Original Settings comparisons add 24
text/ABX cases for invalid current/past certificates, repeated replacements,
shared UID and initiator owners, and later certificate-table references. All
85 default-owner cases compare serialized public-key class/byte hashes as well
as signatures and current flags. Public test certificates replace invalid
placeholder bytes in signature persistence units; no private keys are retained.
Broader CertificateFactory encoding acceptance remains unproved (#916). Full frontend error ownership must distinguish native failures
from guest XML/certificate failures before file cleanup (#914/#912). Active/disabled package attributes, shared UID headers,
library versions/optionality and split revisions now use only the default-value
getters the pinned owner uses (#915), including malformed values. Public/private
flags use original string parsing rather than typed integer conversion. Actual
Settings.readSettingsLPw matches 174 text/ABX cases (24.02s): package metadata,
install-source fields, flags, loading, library/split arrays, shared groups, and
main/reserve retention agree; valid values remain intact. Signature/permission/keyset readers now match the original explicit default
getters, certificate-table append and cloned past-signature flags, repeated
signature/history replacement, permission protection/icon defaults, and
keyset-version presence checks. Keyset public-key identifiers are read before
optional bytes, and invalid public keys are ignored while valid keys are
canonicalized. Actual original Settings.readSettingsLPw matches 85 additional
text/ABX cases with real certificates and public keys, including original keyset
writer output (24.02s). Required-getter failures in these cases occur before
other owner mutations; the whole-document callback does not prove partial
package/permission/keyset mutation recovery. The pre-M public flags now migrate hidden/cannot-save-state/privileged bits
to private flags, and the older system string uses original case-insensitive
true/default semantics. The original comparison adds 42 text/ABX cases for
legacy flags, negative values, malformed and typed attributes, and precedence
over older fields. Remaining getter edges still need audit (#915). Full Settings recovery, current-version initialization
and nonregular/open-IO cases are not proved. Passive Store::open
and Store::create remain strict and do not adopt malformed artifacts.
Ordinary units pass 455 (0.51s; three ignored, including the crash helper explicitly
run by its parent), XML units previously passed 15, and all current integration targets compile.
The current full image/template build passes (69.0s, nine rebuilt, 33 fresh);
the final production build passes (14.6s, three rebuilt, 39 fresh).
The prior original-APK initial scan fixture passed (68.36s), writing/reopening
both fresh and existing native settings and checking immutable input metadata,
ABX/reserve equality and repeat-write stability; it was not rerun for recovery.
The prior controlled Binder fixture (9.52s) was not rerun either. This is global
setting persistence, not a complete Settings.writeLPr boot transaction: remaining
global owners, user writers, packages.list and coherent publication still need
integration. Disabled serialization is not covered by the original ART writer
comparison. Original PMS remains live; native CTS/apps/template/APEX/rollback
acceptance remains unrun.
The syscall layer translates Darwin directory-unlink EPERM to Linux EISDIR
without following symlinks (#913). This lets original bionic remove fall back to
directory removal. Expanded NDK file tests actually run and pass (1.55s), covering
empty/nonempty directories, directory symlinks, invalid flags, missing paths and
libc remove. The original ResilientAtomicFile failure/retry ART oracle now removes
its own reserve directory and passes with the complete package oracle (24.02s).

Failure-only AndroidRuntime log collection now exposes original crash-handler
SIGKILL after ENOSPC (#902/#903): the latest policy WRITE failure is a
Files.write IOException, not evidence of an external kill. Crash reporting also
fails service lookup with BinderProxy EBADF (#907). Prior failures without these
logs remain causally unproven. Task-owned Rust compilation intermediates had
accumulated under debug/deps; removing those rebuildable objects recovered host
free space from about 1 GiB to 40 GiB before the passing untraced oracle. The host
storage reserve and guest image capacity remain unchanged. Transfer ownership remains
#890; native PMS is still inactive. First shared code uses the supplied
compatibility owner for its scan label when no group member has loaded code,
then seeds the group SDK when the first parsed member commits (#894). Retained
loaded groups keep their SDK; compatibility failure rejects the candidate while
preserving the original group allocation. The original ART oracle passes in
31.59s, including typed original Settings.addPackageSettingLPw final registration,
SELinuxMMAC labels and SharedUserSetting commit SDK, unchanged archive bytes with
controlled shared identity, unread policy and
a declared-target compatibility decision. Original Settings group removal/pruning
and re-registration also agree for changed groups with and without disabled factory
references, and for a non-shared replacement. Native scans use a disposable updated
path to unchanged original archive bytes, preserve pendingRestore, query the new
group's compatibility owner, restore distinct active/factory group identities and
retain old settings/loaded code on seInfo rejection while keeping only the newly
allocated empty group. The full initial scan regression
passes in 68.24s, including grouped container registration and the first APK
allocation at 10001 after group 10000. All integration targets compile, 436 units
pass (one ignored/not run). The original-image API check and full image/template
build pass in 71.3s (nine rebuilt, 33 fresh). These fixtures do not prove a live PlatformCompat call
or a manifest-declared shared APEX in the original image. The generated, system-UID-guarded bootstrap bridge now delivers completed native
containers to original ApexManager.notifyScanResult (#891). It restores original
PackageImpl objects and signer capability flags, validates the complete frame
before invoking the owner, and propagates transport and owner failures. The
original ART oracle uses a fresh original ApexManager implementation and verifies
module and active-package mappings for all 42 results; it does not notify the
running original PMS singleton. Missing counts, unaligned and trailing payloads
reject. Complete daemon ordering remains #885/#836/#798; the running daemon still
does not invoke native initialization. All 436 units pass (one ignored/not
run), including generated Binder notification and reply/error handling. Actual original ART also continues to verify the user/APEX
inventory exporters, static-library identity, complete package parcels and signer
lineage. The full image/template build, including the original-image API reference check,
passes for the typed notification boundary. All integration targets compile after
the separate shared-ID capture change. Its original-image API reference check and
full image/template build pass (67.2s; nine rebuilt, 33 fresh); subsequent host
rebuilds also pass. The full original ART oracle passes in 29.50s, and the system
scan regression passes in 65.25s.
A disposable default window boot reaches sys.boot_completed at 4.870s; generation
60 contains 42 all-package and 42 active APEX inputs, one resolved scan user,
290 package user scopes, 16 shared-process aggregates and 290 runtime owners
with no feed errors. No owned probe processes
or mounts remain. This is user policy inventory, not complete PackageUserState
value export (#862). Original UserManager construction/facade boot ordering and
permission/writer callbacks remain #858/#798; full native scan initialization and
publication are not yet invoked by the running daemon (#836/#798). Restored
legacy-domain migration inputs also now discard packages unknown to Settings,
matching the existing user-state ownership filter (#877), and a missing user
restrictions file produces no migration inputs.
Production device-services image API checking passes (14.0s), and system-server
symbolic call-count/signature and DEX verification pass (1.1s). The complete
derived image/oat/template build passes (55.8s), with disposable template settings
at 7.4s, sys.boot_completed at 10.2s and permissions at 22.7s. The template
builder cleans its owned processes/mounts. The native bootstrap now reads the
original PackageBackwardCompatibility policy over its attached Binder, rejects
owner errors/malformed/trailing replies before replacing any current endpoint,
and uses the retained image property for LibraryCompatibility. All 356 units
pass (4.90s), including one-time reads, cached input use, failed-policy attach
preserving the current endpoint, replacement/death and no late listeners. The
full build passes (15.2s; template cached), followed by an explicitly run
disposable original-PMS boot and snapshot/usage/shared-UID runtime oracle
(11.35s) using the rebuilt native guest-init. Attachment cannot succeed without
the original policy response, and failed attachment aborts the PMS-main wrapper;
boot completion therefore verifies the real early policy transaction. Owned
process/mount cleanup completes. Native scan consumption, actual native-library/
seInfo compatibility and GID calls remain unverified (#834/#838/#798).
A Binder-driver test passes
(0.02s), exercising synchronous attach, invalid/null/foreign callers and tokens,
wrong endpoint rejection, policy/GID inputs and failures, replacement, actual
endpoint death, cleanup and absence of late listeners. All three native
resource-client tests pass (0.01s); AIDL generation and image API linkage pass
(14.2s combined). These protocol/linkage checks supplement the verified early
original-PMS handoff. Native facade boot ordering,
other booted owner transactions and callback delivery remain unverified, and
original PMS remains active. The full late bridge now retains its Binder and
nonce mapping as one owned source (#835/#841). Death only clears the current
source when its retained Binder identity matches; old deaths cannot erase a
replacement. Reattaching the same endpoint reuses its single Binder death
registration while replacing the mapped source. Invalid mappings, owner errors
and trailing shared-memory replies leave the current source/listeners unchanged.
Permission caches match both mapping identity and numeric nonce (#840), so equal
nonces across system_server generations cannot reuse an old answer; an in-flight
old query cannot insert into a newer source's cache. Without a map every check
still queries its owner. Real fileport/mapped-store and Binder-release tests
verify replacement, same-endpoint reattach, old/current death and retaining the
current endpoint after the caller drops its temporary handle. Controlled mapped
cache tests verify equal-nonce replacement and a blocked old reply. Regression
controls using the previous unconditional cleanup and nonce-only cache both fail
on these tests. All 358 regular units pass (3.39s). The full host/image build
passes (19.0s; template cached), followed by the explicitly run disposable
original-PMS snapshot/usage/shared-UID runtime oracle (11.59s) with the rebuilt
guest-init; original boot completion and owned process/mount cleanup pass.
This verifies the restart/cache infrastructure and original boot, not native PMS
facade activation or its CTS/app/template/rollback gates.
The facade now has Java PackageManagerLocal unfiltered/filtered snapshot scopes
(#836), constructed from captured immutable replica records and a native owner
bound to that version. Maps are copied and immutable; package objects retain
identity. Closing a parent makes its children unreadable, and child close leaves
siblings/parent usable. Single-package lookup delegates internal-name resolution
and filtering to the owner and rejects a returned key absent from the captured
replica. List filtering is cached per scope and delegated with the exact captured
version, candidate, caller UID and user. ART's uncommitted package bypasses
single-lookup filtering but still participates in list filtering; it is not added
to the list if absent from the captured inventory, matching the pinned original.
An explicit original-runtime test passes (14.42s), using original sealed
PackageSetting records/interfaces and controlled owner replies to check lifetime,
identity, immutable maps, old/new version isolation, aliases, missing names,
uncommitted candidates, owner errors and replica mismatch. This verifies snapshot
plumbing, not native visibility-policy conformance or complete native records.
All Java oracle classes, including these scopes, compile/dex/link against the
original image (3.04s), and device-services API linkage passes (13.4s). The first
attempt could not boot because its disposable display socket path exceeded
Darwin SUN_LEN; a shorter owned fixture prefix fixes that test setup (#795).
Native replica DTO/adapters, version-page capture/publication and original
permission/ART callback integration remain incomplete (#836/#833); these scopes
are not installed as PackageManagerLocal in SystemServer. Original PMS is active.
Cache transport does not preserve historical Signature capability flags: original
Signature.writeToParcel carries only certificate bytes. Native to_facade_entry
now pairs the cache with collected certificate/capability metadata, rejecting a
package/signing mismatch. PackageObjects reconstructs original PackageImpl and
restores a new SigningDetails after checking lineage presence, lengths and each
certificate. Signature arrays and the key set are detached from decoded inputs.
SigningScan's active and disabled inventories now retain a single
Arc<LoadedPackage> containing final AndroidPackage and complete collected
SigningDetails. Record.signing is collected code; saved package and shared-UID
signing remain in their separate owners. Final metadata registration rejects a
package/signing mismatch before changing retained state. Active-to-disabled
copy shares the entire Arc, and withdrawal removes both fields together while
older snapshots retain both. Detached candidate changes do not alter them.
The 572-parcel original-image oracle reads these retained entries directly and
passes (19.29s), including two native first-scan objects after their scan owner
is dropped. The collected GSF lineage flags are 21/23; original
checkCapability confirms individual/combined grant and denial masks, and a
revoked copy denies installed-data access. Malformed metadata rejects and input
mutation does not change restored flags or decoded objects. All 344 units pass
(3.15s); the first-system scan passes (43.64s), including real metadata-gate
rejection and unchanged retained state for mismatched signing. The disposable
original-PMS saved-scan also passes, retaining collected signing/capabilities for
all 243 active packages and three disabled factories, with owned process/mount
cleanup. All oracle DEX
linkage passes (2.92s), and device-services builds against original APIs (13.7s).
This verifies retained-code reconstruction, not callback delivery. Native query
replica publication and actual permission callbacks remain unimplemented
(#837/#833/#836). The private captured lease now adds method 8 for saved package
and shared-UID signing, separate from the collected PackageCode envelope. It
reads the captured active/disabled setting and actual shared UID owner, retaining
scheme, all current certificates and nullable historical certificates with exact
capability flags. Unknown saved signing remains original UNKNOWN, not a collected
code fallback. Native certificate/public-key reconstruction failures are explicit.
Java PackageSigningState is immutable and reconstructs detached original
SigningDetails through the checked original constructor, including its derived
public-key set. Lease reads validate version/name/active-or-factory scope and
certificates before caching; rejected and remote-failed reads can retry. Saved
setting restoration verifies version/name/UID/shared UID/scope before changing
its signing. This restoration never overwrites PackageImpl's collected signing.
All 358 regular units pass (3.11s), including native method-8 unknown/absent/null/
trailing framing and old captured version retention. The explicitly run original
runtime oracle passes (15.68s): all 288 cache entries and enriched variants plus
two native scan objects (578 parcels), with exact native/Java saved-signing bytes,
generated Proxy/Stub framing, original public-key reconstruction, unknown handling,
invalid-certificate retry, closed leases, and rejected restore isolation. Controlled
native versions change GSF's saved package historical capability from 21 to 20
and its shared UID to 17 while retaining the older 21 and unchanged collected
code. Original checkCapability verifies the independent grant/denial; mutation of
returned original Signature arrays does not mutate the DTO. All oracle references
link (3.20s); device-services image API checking passes (13.7s). Owned runtime
process/mount cleanup completes. These native and original-Java transport tests
remain separate; full PackageState/SharedUserApi construction, bootstrap export,
permission callbacks and native PMS activation are still incomplete.
Native scan_snapshot::Store now captures the whole SigningScan owner in a
versioned Arc, retaining settings, UID/group signing, keysets, libraries,
scanned user state and active/disabled code together. Capture validates duplicate
settings, UID membership, saved-group signing, loaded name/path/UID/signing and
user-state availability. Admitted scans are marked pending until metadata
finalization; pending candidates cannot be captured. Publication requires the
exact captured base and increments the version without wraparound. Stale/foreign
bases, invalid graphs and version exhaustion leave the current capture intact;
concurrent writers from one base have one winner. The 346 unit tests pass (3.13s),
and the original first scan passes (43.65s), checking real retained Arc identity,
old/new owner isolation, invalid code paths and unfinished metadata rejection.
The final disposable original-PMS saved scan passes (373.79s), validating one
capture over all 243 active packages and three disabled factories, preserving
their retained Arc identities and checking owned process/mount cleanup.
A private IPackageScanSnapshot Binder endpoint now leases one such capture,
serving its version, active/factory names and code envelopes in chunks of at most
64 KiB. Encoded envelopes are cached per lease; close releases the capture and
buffers and subsequent reads fail. System UID, interface token, argument tail
and range checks precede state changes. PackageScanLease reassembles and validates
length/version/name before caching immutable PackageCode DTOs; owner/transport,
short-chunk and wrong-version failures do not publish a partial cache entry.
PackageObjects restores original PackageImpl and collected capability flags from
the envelope. Native Binder-driver verification passes (0.02s), including a
150,000-character payload across multiple chunks, old-version pinning after new
publication, caller/token/range rejection, idempotent close and actual capture
release. The 572-parcel original-image oracle passes (19.57s), including real
native framework/GSF envelopes, original Java generated Proxy/Stub framing with
a controlled page owner, failures/retries, DTO identity/input isolation and exact
native/Java DTO bytes. All 347 units pass (3.13s); all oracle classes link against
the original image (2.84s), and device-services builds against original APIs
(15.6s). Fixtures generate the private Java AIDL into their disposable directory;
they do not depend on the builder's temporary work directory.
These tests verify native Binder and original Java transport separately. The
service host can now export a complete published scan lease (#936), but the
running bootstrap producer and SystemServer consumer are not yet connected. Complete
PackageState DTO/adapters, metadata/visibility pages, lease/snapshot-scope wiring
and actual permission/ART callbacks remain #836/#837/#833. The private bootstrap
AIDL now queries the original LegacyPermissionDataProvider for an appId over an
explicit user inventory, including pre-created users. Native immutable inputs
retain each user's missing marker, nullable/empty permission names, original
ArrayMap hash/collision order, runtime/grant bits and signed API flags. Null,
malformed, truncated, noncanonical and owner/transport failures reject; they do
not become empty state. The native Binder-driver test covers endpoint replacement,
owner rejection/death, malformed replies and retained earlier inputs. The actual
original ART LegacyPermissionState codec/copy oracle passes (16.07s with the
complete package oracle), including all truncated lengths and detached mutable
replicas; device-services links against original APIs. This validates the
transport and original objects separately, not a live SystemServer permission
query. The live exporter differs from SettingBase's legacy migration state.
A separate native Migration owner now ports original user-ID checks, permission
name replacement/hash ordering, missing markers, reset/copy behavior and install,
legacy-runtime and decoded-runtime merges. Install permission reads now consume
the original pull stream through Migration.read_install_events: each item mutates
all enumerated users immediately, nested items remain visible, unknown subtrees
are skipped and later XML errors retain earlier grants/missing markers. The AST
install entry uses this same owner instead of a separate recursive reader. Legacy
runtime XML keeps its distinct unknown-subtree behavior; both retain original
default-valued attribute getters. The install oracle now invokes the original
Settings.readInstallPermissionsLPr through a compile-only package helper; runtime
migration still uses a ported loop over original owners. Complete incremental
constructor/factory/detached UID binding and user-file restoration remain
#914/#858/#798. Package child handlers now receive the actual AppIds owner after
registration through read_package_with_ids. Native InstallRead routes package
perms to its own non-shared SettingBase or the UID owner visible at that event
(including a non-shared UID target), and shared-user perms to its supplied group
owner. Missing UID targets leave children in the original package loop and do not
replay grants after a later shared-user tag. Fixed markers are assigned only after
complete permission reads. Registration now invokes required package/shared owner
hooks before page-size validation, signature reads or other body events. Native
InstallRead constructs empty original SettingBase migration owners for newly
registered records and retains existing owners on repeats/retries. Missing
retained owners or constructor collisions report Owner errors, rather than infer
an empty prior state. Controlled fixtures start with empty owner maps; constructor
pre-seeding is removed. Pending package records now retain their individual
install-permissions-fixed marker in Package itself, instead of a name-keyed set.
They do not occupy the active UID permission map before attachment; duplicate
pending names and a pending record shadowing an active package no longer collide
with its constructor owner. Attempt reset drops pending records/markers directly,
retaining active/shared migration owner effects. Repeated active records preserve
that object's marker. Persistence comparisons exclude this runtime marker.
Factory updated-package records now have a native incremental reader and
InstallRead permission owner. The reader constructs locally with SYSTEM/priv-app
flags and the original disabled domain ID, does not register a UID, reads only
permissions/static/SDK-library children, and replaces the disabled setting only
after the body completes. Each factory own migration state is fresh; shared
permissions affect the UID owner visible at that event even if a later file error
prevents factory publication. Factory fixed markers remain false. Native factory read/query preserves distinct null/empty identities and last-
null-key replacement, missing code paths remain FatalInput, null-name
serialization fails as original, and nullable factory scan/permission
publication remains explicit UnsupportedOperation (#917).
Complete factory/group post-read binding, detached/retained object/user
identity and native PMS/SystemServer lifecycle remain #914/#858/#798.
Fifteen text/ABX factory fixtures agree with actual original Settings.readSettingsLPw
on SYSTEM/priv-app flags, appId/shared status, disabled domain ID, version/path,
false install-fixed markers, own permission bytes and active UID-owner bytes.
They cover prior/later shared targets, a non-shared UID target, active/factory name
separation, duplicate factory replacement, negative IDs, ignored signature children
and partial group mutations retained without failed factory publication. The
complete original ART oracle passes without skips (69.53s); 534 units pass
(5 excluded, 0.50s). AST imports and the stream now share the same factory publication owner: later
same-name records replace the old value without moving unrelated records (#976).
The text/ABX unit checks replacement path/version/appId/private flags and stable
neighbor placement. Successful factory oracle inputs compare complete AST/stream
factory records after excluding constructor domain/shared-ID fields; those
runtime IDs are independently compared against actual original Settings.
The native Store opens a disposable duplicate-factory settings file as one last
version and preserves its original bytes. 534 service units pass (5 excluded,
0.50s); the full original ART oracle passes without skips (69.53s), including
factory metadata/permission parity and successful AST/stream record comparisons.
Runtime build passes (3 rebuilt/39 fresh, 15.5s); final host is fresh (0.2s).
