# Settings attachment and package state

[Boot status](../boot-status.md) · [PackageManager evidence](packages.md)

Pending fixed markers now compare through actual readLPw attachment as well as
readSettingsLPw. The native probe mirrors readLPw's second file read before
binding, with no user-file effects; the initial one-read probe diverged when a
group became visible between reads. Retained positive-userId reads now copy the existing shared relationship along
with its shared appId. Allocation status comes directly from the record reader
before retained metadata is copied, rather than inferring a new object from its
shared flag (#974). The reread probe checks no-change, ABX/text permission writes
and XML failure after a completed permission container; actual original Settings
retains the same PackageSetting object and updates the UID-owned group state.
The expanded actual-original reread variants pass in the full ART oracle (63.27s);
#974 is verified within this retained relationship/permission-destination scope.
Twenty-two controlled text/ABX fixtures now compare this binding adapter against actual Settings.readSettingsLPw
UID-owned LegacyPermissionState bytes and the active package fixed marker. They
cover prior/later shared-user records, a shared package targeting a non-shared UID,
nested items/unknown subtree skipping, partial permission retention after
file-error retry, repeated retained packages, rejected UID registration and
constructor state retained after invalid page-size input, and the same pending
package recreated from reserve after a corrupt main read. The complete original
ART oracle passes without skips (69.53s);
538 service units pass (5 excluded, 0.54s). Current runtime build passes
(3 rebuilt/39 fresh, 15.5s); the prior image/API/template build passed (85.7s).
Eight text/ABX install cases now compare the native event reader with the actual
original Settings method; the four legacy-restoration graph cases use that same
original install method. Eight runtime migration cases still use the ported loop.
A native truncated-subtree unit retains earlier grants for users 10 and 0, nested
items and the missing marker while excluding an unknown subtree. The first Java
fixture compile failed on duplicate helper signatures; the redundant install loop
was removed. Full original ART comparison passes without skips (69.53s), 532
service units pass (5 excluded, 0.50s), and the original API check/full image and
first-boot template build pass (9 rebuilt/33 fresh, 85.7s).
Its explicit active/factory/shared owner graph can now be assigned to SigningScan
with resolved users and captured by the existing Store. Missing/foreign owners,
invalid user inventories and later package/UID inventory mismatches reject without
replacing prior state. Older captures retain earlier permissions. Setting pages
carry the migration projection and Java rebuilds detached original
LegacyPermissionState objects; an unresolved marker makes the getter fail instead
of supplying an empty substitute. Detached Migration/State and Java permission
capture/restore now admit the exact INVALID_UID (-1) SettingBase identity (#896).
A non-shared APEX still owns real legacy permissions without an application UID;
negative live PermissionManager lookups remain rejected before Binder/provider
calls. The original ART oracle passes in 30.73s, including populated original
PackageSetting legacy state at appId -1, native/Java byte equality and restoration,
foreign IDs, lower negative IDs and trailing-frame rejection. The native verified
non-shared APEX owner captures a complete explicitly supplied package/shared
legacy inventory and retains the negative-ID projection. The first fixture omitted
policy-seeded shared owners and was rejected; it now supplies every controlled
owner rather than infer empty permissions. All 436 units pass (one ignored/not run),
all integration targets compile, and the original-image API check/full image and
template build pass in 73.0s (nine rebuilt, 33 fresh); final host rebuild passes in 16.7s
(three rebuilt, 39 fresh). The initial system scan
regression also passes in 67.78s. The real native Binder test now retains a
150,000-character legacy permission across a changed publication. Original ART
agrees on 16 text/ABX pinned reader-loop ports using original parsers/owners,
original SettingBase/PackageSetting copies,
empty/populated native captured getters and unresolved-owner rejection (16.17s
with the complete package oracle); device-services original API linkage passes
(14.2s). Native restoration now reads those migration owners from the original
saved files, preserving XML event-time UID visibility, separate active/factory
SettingBase state, install-permissions-fixed markers and per-user runtime
version/fingerprint. Modern runtime maps use the last duplicate named entry;
missing markers follow the saved internal SDK and shared role. Legacy fallback
selects AtomicFile backup only when the main file exists and retains the original
asynchronous rewrite request without writing permission files. Changed Settings
or scan identities reject atomically. Settings metadata restoration now includes
configured platform/OEM UID seeds and traverses the original non-consuming
attribute-only/deprecated XML branches (#859/#860). Original ART agrees on four
text/ABX Settings reader-loop ports with original PackageSetting/SharedUserSetting
owners, including fixed markers and complete initialized group inventories
(16.51s with the complete package oracle). Unit tests pass 389, with one ignored
integration test not run by that command; all integration targets compile and
original Java oracle linkage passes (3.72s); device-services builds against
original APIs (13.8s). The explicit saved-scan diagnostic boots original PMS on
disposable data, freezes it, restores migration owners using the actual image
SystemConfig, rescans 243 active/3 disabled packages and publishes the captured
Store successfully (393.16s). These are pinned reader-loop ports,
not direct calls of private original Settings methods.
Install-permissions-fixed now has a separate native current-state owner for each
active/factory setting. Saved restoration supplies the original consumed marker;
explicit imports must supply the whole setting inventory, and a new migration
import invalidates old bits until supplied again. Updates preserve older Store
captures and do not alter restoration provenance. Existing setting pages carry
known true/false or an unresolved marker; Java rejects missing/invalid markers
and its original-named getter rejects unresolved state. Original ART validates
both boolean values, original PackageSetting getter/copy semantics and absent,
invalid and unresolved transport markers (19.25s with the complete package
oracle); the real native Binder-driver capture test retains its old true value
across changed publication. Units pass 389 (3.16s; one ignored/not run), all
integration targets compile and device-services original API build passes
(18.7s).
A production CapturedPackageSetting constructor now assembles the captured
metadata into detached original concrete PackageSetting owners: identity/flags,
raw ABIs, times/version, update/query/restore bits, loading, domain/metadata,
install source/signing, keysets, SDK/static arrays, nullable MIME groups, retained
paths and migration permissions/fixed bits. Missing active domain or permission
ownership, wrong version/scope and setter values that cannot reproduce the
capture reject. Factory disk inputs use original DISABLED_ID when their metadata
has no domain UUID. Null and allocated-empty path sets stay distinct. The pinned
image removes setKeySetData, so construction populates its original keyset
object with the already validated pinned methods. Original ART compares concrete
getters, independent mutable replicas, active/factory metadata, legacy
permissions, null/empty paths and version/scope/unresolved rejection (18.72s
with the complete package oracle); full original Java oracle linkage passes
(3.72s), and device-services builds against original APIs (13.6s).
The captured scan AIDL now enumerates explicit sparse PackageSetting user IDs
(method 13). Unknown settings return null, initialized empty owners return an
empty array, and unresolved owners reject. Native Binder tests retain the old
inventory after publication, distinguish empty/unknown state, reject invalid
requests and refuse publication with missing loaded user ownership. A lease
fetches all explicit records, validates sorted distinct IDs and each
version/name/appId/user/scope, then constructs detached original
PackageUserStateImpl objects with scalar, nullable component/suspension, archive,
overlay and label/icon inputs. Absent users use the original default without
adding sparse entries. Original ART validates concrete getters, sparse ordering,
mutable replica isolation, duplicate/missing/foreign inventories, transport
failure and closed leases (16.36s with the complete package oracle). Units pass
389 (3.16s; one ignored/not run), all integration targets compile, all original
Java oracle linkage passes (4.19s) and device-services builds (14.4s).
Original library overlay getters return initialized WatchedArrayMap owners,
whose equality and sealed mutation contracts differ from ordinary Java maps;
the user replica now returns detached original snapshots for initialized maps,
including allocated-empty, and the original empty getter for uninitialized maps
(#863). ART compares original class/equality and sealed mutation rejection while
values remain detached. The pinned image removes bulk library/label setters;
assembly uses retained original mutations. Captured raw states that those APIs
cannot reproduce (including allocated-empty label owners) reject and remain
#862. PackageScanLease.newScannedSetting now combines active metadata and all
explicit users with freshly decoded original PackageImpl code, saved signing,
eight usage timestamps, complete base/override seInfo and finalized active library
dependency metadata from the same capture.
Code name, active UID, path and long version must match the setting before code
attachment; absent collected owners reject, while unknown settings return null.
Collected code signing remains distinct from saved setting signing. Original ART
checks combined concrete getters, detached mutable code/usage/user state,
missing code/signing/usage/seInfo/dependencies, UID/path/version mismatches and
closed leases. Dependency assembly additionally checks detached lists/objects,
empty-owner clearing, malformed/canonical-byte rejection, paged failures and retry
(16.91s with the complete package oracle). All original Java oracle linkage
passes (4.12s), and device-services builds against original APIs (14.9s).
The current PackageSetting leaving-shared-user bit now has a separate nullable
native owner (#861). Original disk-reader/new-setting construction initializes
false, copies retain the current value, and ScanPackageUtils enrichment explicitly
sets or clears it from accepted parsed code. Complete active/factory import
validates the owner inventory before mutation; unknown input remains unresolved.
It is transported as -1/0/1 and restored with the original setter; unresolved,
truncated and invalid markers reject. Disk persistence excludes this runtime bit
and does not alter the current owner. Native Binder pages retain the old true
value after a false publication. Original ART checks true/false concrete getters,
copied mutable owners and unknown/malformed rejection (16.71s full package oracle).
Units pass 392 (3.14s; one ignored/not run), all integration targets compile,
original Java linkage passes (4.02s), device-services builds (16.6s), and the
actual first-system image scan checks every accepted setting's enriched bit
(42.90s). Live original-state export/import wiring remains #861/#836.
The runtime flags owned by original PackageStateUnserialized now have a native
setting owner: hidden-until-installed, updated-system-app, APK-in-updated-APEX
and nullable APEX module name. Fresh settings use the original constructor's
false/null state, copies retain current values, and XML reads reconstruct fresh
owners; saved ApplicationInfo flags do not stand in for these fields. Complete
active/factory imports validate the inventory before any mutation. Scan completion
retains the current update bit for ABI/application metadata; factory enabling and
ex-system data rescanning explicitly clear it at the original owning stage.
Disabled-factory scans read the runtime owner rather than a saved flags bit.
A generated captured-snapshot method transports version/name/UID/factory and these
fields. Java leases retain immutable inputs and reject identity/scope/trailing,
invalid boolean, truncated and unaligned data. Original Parcel rounds unmarshalled
storage to words, so byte alignment is checked before unmarshalling. Native Binder
checks old-capture retention, absent names/factories, null/trailing requests and
closed leases. newScannedSetting restores the captured fields through original
PackageStateUnserialized setters after joining the existing code/signing/user/
usage/seInfo/library owners. Original ART checks 48 active/factory combinations
per package (all booleans and null/empty/populated APEX names), original getters,
exact bytes, original copy isolation, rejected UID/version/scope mutations,
malformed transport and detached combined settings with populated runtime fields.
The actual first-system image scan passes (42.08s), including retaining an update
and clearing it when its factory disappears. The full original package ART oracle
passes (18.99s), and original Java oracle linkage passes (3.91s). All 402 units
pass (3.56s; one ignored/not run), all integration targets compile (5.97s), and
the full boot build passes (66.0s; nine rebuilt nodes), including the original-PMS
userdata template. No owned runtime processes or disposable data mounts remain;
the reusable derived system image stays mounted read-only.
Captured settings expose a typed PackageStateReplica implementing the
pinned PackageStateInternal interface. Each lease retains one record per package
and suspension policy; its original parsed object and immutable user replicas
retain identity. Original getters supply scalar/ABI/page-size semantics from a
privately assembled setting. Returned arrays, MIME sets/maps and sparse user
containers are detached; mutable signing, install, permission, keyset, library
and transient owners are reconstructed from retained immutable inputs. Closing
the lease releases its caches without invalidating a caller's retained replica.
Hidden API enforcement is calculated by the native scan from captured code,
system ownership and the image SystemConfig allowlist, with the original
missing-code, platform-signing and system/non-SDK-request rules. Its generated
snapshot method rejects unknown/null names, trailing requests and closed leases;
the Java lease accepts only the original disabled/enabled policy values.
All 403 native units pass (3.16s; one ignored/not run), and all integration targets
compile. Original ART compares the active replica's scalar/array/collection
getters against the assembled original setting, retained identities, missing-user
defaults, later policy changes, mutable permission/keyset/usage/transient owners,
invalid policies and use after lease close (20.12s full package oracle).
Original Java linkage passes (4.33s); the actual first-system image scan passes
(44.90s), and the full boot build passes (60.0s), including the original-PMS
userdata template. No owned runtime processes or disposable data mounts remain.
Shared UID process aggregation now has a native owner ported from
SharedUserSetting.addProcesses/updateProcesses and ParsedProcessImpl.addStateFrom.
The value's process name selects the aggregate; the enclosing map key does not.
Denied permissions union in original ArraySet hash/collision order, class values
overwrite by package with ArrayMap ordering, and incoming memory/tagging/embedded
DEX modes replace the previous values. The original immutable empty class-map
failure rejects a native candidate before publication; null process names also
reject atomically. Complete captures require every known group and every active
member, including unparsed entries, in the owning operation's actual iteration
order. Both shared-UID membership and code/process inputs are retained; changed
inputs reject queries and snapshot publication until recomputed. Old captures
remain usable. Sorted package names do not substitute for original identity-set
iteration. The disposable original ART snapshot/usage/shared-owner oracle passes
(12.19s): exact process fields/ordering after additions, no-op input, incoming
updates, original exported reverse iteration, member removal, absent removal and
empty rebuild, plus the original immutable-empty-map error. The retained image
has no SharedUserSetting.getProcesses convenience method; the oracle accesses its
original declared processes field, checked against the image. All 407 units pass
(3.19s; one ignored/not run), including complete/duplicate/foreign inventories,
atomic rejection, parsed/unparsed distinctions and stale code/membership checks.
All integration targets compile (13.87s); original Java linkage passes (8.84s),
the actual first-system image scan passes (50.66s), and the final full build passes
(18.5s; three host nodes rebuilt, 39 fresh). The original-PMS userdata template
also rebuilt successfully in the preceding full build (61.9s). No owned runtime
processes or disposable test mounts remain.
Shared UID captures now transport the complete native group inventory and each
record's name, app ID, privilege, saved signing, active member names and seInfo
SDK projections through generated snapshot methods 18-20. Native records reject
membership differences against active settings. Java binds loaded active member
PackageStateReplica identities into the image's retained six-method SharedUserApi;
missing or foreign members reject construction. Returned ArraySet containers and
signing objects are detached, and replicas retain their inputs after lease close.
The pinned original SharedUserSetting snapshot copy omits seInfoTargetSdkVersion,
so its frozen getter is zero independently of the live boot-label SDK; both are
captured separately, as confirmed by original ART. The original package oracle
passes (28.12s): native record roundtrips, original frozen getters for populated
and empty groups, member identity, container isolation, unknown/missing owners,
short chunks, incorrect versions and use after close. All 408 native units pass
(3.21s; one ignored/not run), including real Binder inventory, bounded chunks,
unknown/null names and invalid ranges. All integration targets compile. Original
Java linkage passes (4.03s). The full build passes (68.8s; nine rebuilt nodes),
including the original-PMS userdata template. The native updateProcesses operation can now consume the original feed's forward
ArraySet member order after checking complete group membership, setting identity
and collected process/code inputs, then rebuild in original reverse traversal.
Failures retain the prior owner; captures invalidate on setting path/version or
collected-code changes. A typed com.android.server.pm bridge now directly exports
SharedUserSetting's current processes field from the same original unfiltered
snapshot, preserving incremental history, ArrayMap/ArraySet ordering, nullable
class values, denied permissions, all three modes and embedded-dex state. Native
record decoding and batch publication reject malformed frames, duplicate keys,
wrong group identities/order and incomplete aggregate inventories. Native import
validates member/code ownership and retains the original aggregate independently
of reverse rebuild; validation no longer reconstructs a captured incremental owner.
All 418 units pass (3.23s; one ignored/not run). Original ART exports actual
aggregates at empty, incremental add, noop, rebuild, removal and cleared phases;
native decoded values equal the original owner at every phase (13.88s full facade
oracle). All integration targets compile; the full image/original-PMS template
build passes (73.5s; nine rebuilt nodes, final host rebuild 12.7s). A disposable
original-PMS template window boot reaches boot_completed at 5.022s and publishes
68 generations without feed errors, with all 16 shared process aggregates and 290
runtime records (285 active, five factory). No owned runtime processes or probe
mounts remain. Runtime daemon wiring, broader shared owners and full snapshot map
publication remain #870/#836. Native PackageImpl cache decoding/encoding now rejects null feature
flag arrays, null feature flag strings and null ParsedProcess value names, matching
the original constructors (#871/#872). Snapshot validation applies the same
required-field checks to active/factory loaded code before publication; an invalid
candidate retains the previous capture. Allocated-empty feature arrays, canonical
true/false/unknown flag states, empty process names and nullable enclosing map keys
remain distinct and preserve exact original read/write bytes. Controlled fixture
packages now supply the original constructor's allocated-empty feature state;
production code does not replace missing inputs with defaults. All 408 units pass
(3.14s; one ignored/not run), including malformed cache decoding, encoding rejection
and publication atomicity. The full original package ART oracle passes (24.10s):
three invalid constructor inputs reject with the original NullPointerException,
while three valid owner forms reproduce their complete cache bytes. All integration
targets compile (16.22s), original Java linkage passes (7.03s), the actual first-system
image scan passes (51.39s), and the full build passes (22.1s; three host nodes rebuilt,
39 fresh, including the retained original-PMS template). No owned runtime processes
or disposable test mounts remain. Native PMS activation and acceptance remain
unproved.
PackageStateInternal assembly now covers active/factory settings and genuine
unloaded code through explicit scoped runtime captures (#873). The native owner
accepts the complete setting inventory atomically, retaining usage, nullable base/
override seInfo, library objects and nullable file slots separately per scope.
Identity/code changes or disagreement with assigned active usage/seInfo/libraries
reject publication until recaptured. Generated snapshot methods 21/22 page these
records with an explicit code-presence bit; Java rejects a missing code record
for a loaded setting, restores actual runtime inputs through retained original
setters, and caches replicas by name, scope and suspension policy. The image has
no array-wide usage setter; its retained reason setters restore all eight values.
A complete sparse user import now takes original factory-to-active aliases
explicitly, rejects partial/foreign/negative inventories or differing alias
values, and preserves independent factory states while updating actual aliases.
The Java lease assembles complete active, factory and shared maps into
PackageSnapshots.Data only after every listed owner resolves; duplicate/null names,
missing records and shared members outside the active inventory reject the map.
Original ART verifies unloaded active/factory getters against independently
populated original runtime owners, distinct usage/version/SDK/user scopes, null
seInfo, nullable library-file slots, detached usage, full immutable maps, malformed
inventories, short chunks, version/scope mismatches and use after lease close
(20.49s full package oracle). All 411 units pass (3.13s; one ignored/not run),
including atomic import/stale publication, explicit user aliases and real Binder
paging of large factory records retained across a newer publication. All integration
targets compile, original Java linkage passes (4.47s), the actual first-system
image scan passes (42.62s), and the full build passes (60.6s; ten rebuilt nodes),
including the original-PMS userdata template. The running original PackageFeed
now exports separate active/factory runtime records from the same unfiltered
snapshot as its package/code records. Each carries identity, code presence, raw
base/override seInfo, all eight usage values, exact original library owner parcels,
nullable file slots and transient flags. Native decoding rejects malformed counts,
booleans and tails, and complete-batch assembly requires matching package/code
identity, getter values and every setting scope before publishing. A native import
matches the scan's path/UID/version/code scope, imports runtime and transient owners
atomically, and retains the prior owner on partial/foreign sources. Original ART
exports populated loaded and unloaded active/factory owners; Rust reads the actual
bytes, compares complete runtime values and imports them into a validated native
capture (19.00s full package oracle). All 413 units pass (3.17s; one ignored/not run),
including full runtime batch completeness, code/scope mismatches and atomic import.
All integration targets compile, original Java linkage passes (5.11s), and the
full build passes (67.9s, including the original-PMS template; final host rebuild
13.2s). A 60-second disposable template-backed window boot with package shadowing
reaches sys.boot_completed=1 at 4.888s and publishes 66 feed generations without
feed errors; the final inventory has 290 runtime owners (285 active, five factory).
An earlier probe excluding bpfloader never received the feed because netd repeatedly
aborted and restarted zygote; the default boot configuration succeeds. No owned
runtime processes or probe mounts remain. Native boot runtime assembly now joins
completed seInfo/dependency owners with the usage owner, preserving all eight
reasons, raw base/override labels, nullable file slots and original library records.
Factory and unloaded scopes require their own retained identity-bearing inputs;
missing, extra, foreign and usage-inconsistent sources reject before any owner
changes. The actual image scan publishes this completed runtime through Store (45.04s);
the original ART replica oracle uses the same boot assembler (21.81s). All 414
units pass (3.39s; one ignored/not run), and the host/image build passes (18.6s;
three rebuilt, 39 fresh). Running daemon bootstrap wiring, runtime copy/update
ownership, complete live user value export, native visibility and publication into
running SystemServer remain #873/#862/#836. The unfiltered original snapshot now
exports every active/factory sparse user ID and actual factory-to-active object
alias (#862). Native import binds that provenance to complete existing user
values with exact package/path/UID/version and user inventories; partial, foreign
or inconsistent sources reject atomically. The original ART oracle verifies
sealed snapshots retain actual aliases and distinguishes equal independent
objects (22.42s). All 421 units pass (3.47s; one ignored/not run), Java oracle
linkage passes (4.19s, including the shared-process producer dependency fix
#875), and the full image/template build passes (85.1s). A disposable default
window boot reaches sys.boot_completed at 6.729s and generation 74 contains
290 user scopes, zero factory aliases, 16 shared-process aggregates and 290
runtime owners, with no feed errors or remaining owned processes/probe mounts.
The query feed captures the original Java loading getter and declared
components' per-user label/icon overrides (#716). Sixteen focused feed tests
cover publication, clearing, null/zero values and malformed override rejection;
device-services builds with original-image API linkage (2026-10-28). No guest
boot or CTS was run for this change. Full raw user values and component-map
allocation remain outside this query feed (#862), and native daemon bootstrap
remains unwired. Legacy domain migration
inputs now stay in the restrictions reader separately from PackageUserState
values (#876); the resolver reads that separate inventory. They no longer
participate in user alias equality/copying or user-state snapshot transport.
Aliases between identical user states with different retained migration inputs
accept and update without changing those inputs. All 422 units pass (5.72s;
one ignored/not run), original ART verifies the revised captured-user transport
and original user-state assembly (19.75s), and the full image/template build
passes (59.9s; nine rebuilt, 33 fresh). Nullable library file slots now retain their distinction through the query feed,
native dependency owners and ApplicationInfo parcels (#874). Null, empty strings,
paths and repeated null slots survive original ART decoding (19.38s package
oracle); provider dependency deduplication retains the first null occurrence.
All 414 units pass (3.50s; one ignored/not run), all integration targets compile,
the actual first-system image scan passes (42.78s), and the host/image build
passes (16.5s; three rebuilt, 39 fresh). Other live query/write differences remain #865-#868. Live APEX/
hidden-state delivery, permission boot ordering, original writer requests,
callbacks and full PackageState/SharedUserApi export remain #858/#836. The native
service switch is not activated and original PMS remains active.
The native usage owner now reads PackageUsage's original v0/v1
package-usage.list formats for known package settings, preserving each of the
8 reason timestamps and the original partial-update behavior on malformed rows.
Missing files mark historical usage unavailable; an empty file does not, and
legacy AtomicFile backups take precedence. Latest/foreground time, invalid reason
handling and omission of zero/nonpositive-only usage rows match the original.
The disposable original-runtime snapshot/usage oracle passes (14.39s): original
PackageUsage reads native v1 bytes and legacy/malformed/missing inputs, then its
v1 output is read natively with exact timestamp equality. The oracle overrides
only its file location with a disposable file; it does not write PMS's live
usage file. Native scan captures now require this usage owner at construction
and publication, validate exact active package membership and retain the same
version for scan/code and timestamps. Caller mutations cannot alter old captures;
stale or invalid usage publication preserves the current graph. The original
first-system scan passes (43.24s), including old/new timestamp isolation; all
350 units pass, and all integration tests compile. The saved-scan fixture now
loads its real disposable usage file before capture; that updated fixture has
not been run in this change. IPackageScanSnapshot now also transports a usage
envelope with version/name, historical availability and all eight timestamps.
PackageScanLease caches immutable PackageUsageState objects only after complete
version/name/trailing-data validation. PackageObjects binds the envelope to an
original PackageSetting before restoring it through the image's reason-specific
setters; detached arrays cannot mutate either owner. Native Binder verification
passes (0.03s), preserving old timestamps after a new scan version is published,
with absent-name/null-name/trailing-data checks. The 572-parcel original runtime
passes (21.36s), including generated usage Proxy/Stub framing, owner failure and
retry, trailing-data/version/name rejection, DTO identity/input isolation and
exact native/Java bytes. Original usage getters match the transported values,
and rejected restoration preserves the original state. All 350 units pass
(3.17s), all oracle classes link (2.83s), and device-services builds (14.2s).
The compile-only PackageUsage declaration now matches its original
AbstractStatsBase inheritance, also checked by the production build. These are
separate native-driver and original-Java tests; the bootstrap has not exported
the endpoint into SystemServer, and full PackageState replicas, live
notifyPackageUse and persistence scheduling remain #836/#798.
