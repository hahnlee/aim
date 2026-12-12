# Code verification and shared user identity

[Boot status](../boot-status.md) · [PackageManager evidence](packages.md)

Inputs::load/load_verified_code and the default Image/DataImage loaders still
verify code afresh. Apks::collect_signing_details now implements the pinned
certificate collection choice: matching saved code path/time, no forceCollect,
DB version at least SIGNATURE_MALFORMED_RECOVER, and nonempty saved signers with
nonzero scheme reuse the saved signing; misses collect from APKs. Pre-N-MR1
upgrades compare the code directory timestamp; ordinary clusters compare the
latest base/split APK timestamp. Its timestamp reads follow File.lastModified's
zero on stat failure, while missing native path mappings reject explicitly.
Actual original ScanPackageUtils.collectCertificatesLI agrees on 78 cases with
signed code on disposable data: monolithic/cluster/split/missing paths, cached
current flags 37, DB boundaries/future version, forceCollect, skipVerify, absent/
empty/unknown saved signing, path/time mismatch and legacy timestamps, plus
missing base/split APKs and a directory base with target SDKs 28/30/36 and both
verification modes. Mapped signing-source open failures now return package
INSTALL_PARSE_FAILED_NO_CERTIFICATES (-103); absent native mappings remain fatal
owner errors. A disposable data scan fixture confirms rejection cleans the outer
scan path and recovers its retained system factory (7.40s). The fixture now
parses the real data inventory, removes its owned base APK symlink, then submits
the uncollected inventory to the sequential owner. Complete
signatures, lineage flags and public-key serialization class/byte hashes agree
in the AppIds/signing oracle (27.94s). Original PrepareFailure constructor checks
also confirm verifier IO maps to INSTALL_FAILED_INTERNAL_ERROR (-110), while an
existing PackageManagerException preserves its package error. Explicit Image/DataImage::load_collected
entry points now consume the collection choice before reconciliation; their
scan partition fixes the permitted skipVerify input. Immutable original system
and data scan fixtures retain cached flags 41 and preserve paths/rejections
(0.57s and 0.39s); mismatched skipVerify/partition inputs reject. DataImage::parse
returns Code<()> inputs without certificate verification. The original boot
bridge's data phase uses these inputs and collects signing only after selecting
the current setting and volume owner. Only Code<SigningDetails> exposes collected
package conversion. Parsed and verified inventories agree on paths, locations,
rejections and complete parsed packages in the immutable-image fixture.
The sequential initial-system and data scan now resolve the current selected/
original-rename setting, volume VersionInfo, upgrade state and strict data
allowlist before collecting signing. Scan settings persist those volume owners
in original ArrayMap order, replacing legacy version tags, before the keyset
commit. The first-system scan fixture passes (9.93s), including settings commit
and reopening the persisted owner. Updated-system KeepData selection now fully
verifies strict-allowlisted factory APKs instead of copying input signing, after
committing the disabled metadata refresh. That refresh accepts uncollected
Code<()> and finalizes the factory package with SigningDetails.UNKNOWN, regardless
of input signing or a later strict setting recollection. Native facade and
snapshot validation preserve the singleton parcel tag separately from an empty
known signer array with scheme zero. The actual original PackageImpl cache oracle
checks singleton identity and preserves every decoded field for both variants
(24.01s). Its inventory fixture now supplies detached volume owners alongside
package/shared-UID owners (#922); version emission follows the pinned writeLPr
block, while full boot writer execution remains #914. Source-conformance checks retain
non-strict saved signing, discard input current flags 37 for strict signing, and
compare the complete owner after a strict verification failure with the completed
metadata-only scan. That failure preserves earlier metadata and reports the
original preparation error -110. Updated-system factory restoration now collects
after resource cleanup and setting enable, using the pre-enable selected active
setting for cache decisions and explicit upgrade/pre-N-MR1 policy. Input flags
37 are replaced by fresh factory signing; a mapped invalid signing source fails
with -103 while earlier cleanup/enable effects remain. Missing-update factory
recovery reparses its physical code after enable, then collects using its current
selected setting. Guest parse/certificate/validation/authorization failures and
ABI selection failures are returned in DataImagePackages.factory_rejected while
later factories continue, as checkExistingBetterPackages does (#921). Native
mapping/serialization/owner failures stop the scan. A source-conformance fixture
uses real GSF and framework-res APKs: GSF parse or signing failure is reported,
then the platform factory recovers; missing parse/signing mappings stop before
that recovery, retaining earlier enable effects and preserving system code.
Image::parse now returns uncollected Code<()> system inputs as well. The boot
bridge supplies these to first_boot_parsed and scan_saved_parsed_system_image;
platform signing is established by the actual framework scan rather than an
inventory verification pass. The shared sequential loop begins with UNKNOWN
signing, collects normal admissions after current owner selection, and leaves
non-strict KeepData factories uncollected. A real GSF source mapped to a directory
fails the explicit fresh verifier but passes parsed inventory and non-strict
KeepData metadata refresh; strict KeepData fails with -110 after committing the
UNKNOWN factory package. Parsed and verified system inventories preserve all
locations, rejections and parsed fields (0.71s). Explicit fresh-verification
loaders remain diagnostic APIs. Initial request-stage shared UID preparation now precedes collection (#923).
It selects the installed setting for leaving-shared-UID policy, allocates with
zero flags/private flags, and records the setting without active membership or
signatures. An allocation failure reports the original -4 error without creating
a partial group. Normal system certificate failures are reported and later
candidates continue; missing native inputs stop scanning. A controlled request
DTO backed by unchanged GSF code verifies failed collection retains an unused
UID 10000 and later GSF gets 10001. Fatal mapping failures preserve that prepared
owner while stopping before GSF admission. Inconsistent disabled settings are
also removed before collection, retaining removal on both guest and native
failures (#924). Actual original Settings.getSharedUserLPw confirms zero defaults,
lookup instance/flag stability and -4 exhaustion across 10,000 allocated slots;
the AppIds/signing oracle passes (28.69s), including the 78 collection cases and
259 saved signature owners. Its Settings test uses explicit process exit because
the constructor starts BackgroundThread (#925). Broad source/admission failure
continuation and full request/frontend ownership remain incomplete (#914/#918).
Initial system source selection now resolves the original independently of an
incoming setting, and uses the original name for disabled-factory lookup (#919).
The normal unchanged-shared-UID admission still copies the incoming setting,
as scanPackageNew does: a controlled request over unchanged GSF code verifies
incoming UID 10002 and its user states survive while the original UID 10003,
setting and unloaded identity remain unchanged, with no renamed-package entry.
Disabled factory refresh also selects that original name while retaining the
incoming parsed APK name, as the copied disabled ScanRequest does. Its ABI and
page-size metadata carry an explicit setting/parsed owner binding, preserving
saved factory ABIs without permitting unrelated setting updates. Source version
and path use the original setting; the old shared UID still comes from the
incoming installed setting. Controlled unchanged-GSF requests verify both
KeepData (original factory UID 10003 and UNKNOWN code signing, no incoming
admission) and RestoreFactory (enable original UID 10003 before admitting incoming
UID 10002 and its user states). With no incoming setting, KeepData retains the
original factory without active admission; RestoreFactory now creates the accepted
package from the enabled original, retaining UID 10003 and its user states,
recording the incoming name as realName and renaming the parsed package to the
original internal name. Both restored and ordinary original-name creation derive
ABI afresh from the null installed-setting request instead of reusing the
original's saved ABI. Successful creation records renamed and transferred
packages; a final metadata rejection preserves the original setting without
publishing either record. The controlled first-system scan covers all four
incoming-present/absent and KeepData/RestoreFactory combinations and ordinary
creation (12.17s), and release units pass 463 cases. Disabled loaded code now retains a
private binding of the selected setting name, UID, path and version to its parsed
name (#926). Snapshot validation and code capture require that binding for
unequal names and reject foreign identities or active-scope use; copied captures
retain their original binding. The private code envelope carries both names and
the factory scope and bound setting UID, and the Java lease/object restorer checks these without
renaming PackageImpl. A complete native Store/capture/publish test accepts the
selected pair and rejects a changed parsed name. The original Android parcel
oracle passes (25.25s), comparing original PackageSetting.setPkg with restoration
of known and UNKNOWN code under a different setting name, plus scope/version/name
rejections (including a foreign factory UID) and exact frame roundtrips.
An original ART constructor oracle now exercises Settings.createNewSetting with
all four independent/shared original and null/shared target-group combinations.
It verifies that the original branch retains the source UID/shared owner even
when a different target group is passed, preserves existing user states without
applying new-install instant/preload flags, resets its signature wrapper to
UNKNOWN and replaces its ABI/path/version metadata without changing the source
metadata. Existing per-user state objects remain aliased to the original;
mutations propagate to that instance. The full setting/helper comparison passes
(68.15s). The focused original constructor/registration oracle also verifies
sealed snapshot isolation, independence of new users and final UID-slot owners,
plus three old shared-group removal cases and six shared-to-independent/shared
original recreation/registration/removal cases, plus six original readLPw recovery
cases (9.34s). Ordinary scan admission shares the APEX prior-instance owner during
candidate construction (#927), then matches Settings.addPackageSettingLPw:
registered ordinary APK slots point to the final accepted setting, discarding the
prior independent slot instance; INVALID_UID/APEX admission leaves the original
slot intact; shared UIDs keep both setting instances in the group. The actual
original registration oracle checks the active Settings map and UID slot for all
four source/target combinations, including two same-name shared members. Existing
users alias retained shared instances, new users do not, and older native captures
stay unchanged. The first-system fixture verifies both UID forms through Store
capture/publication, rejects a foreign UID owner without replacing its capture,
and keeps the original slot untouched when metadata fails. Retained slot removal
preserves prior captures. The actual original
UID/signing oracle passes (28.87s); release units pass 463 cases. When an incoming
independent setting declares the original setting's shared UID, initial system
scan now recreates/adopts the original setting instead of rejecting the changed
relationship (#919). UID 10003, old users and the prior shared member stay with
the original; the incoming UID 10002 setting stays unchanged and unloaded. The
accepted copy preserves pendingRestore from the incoming request. A validated
Original ABI binding reads the incoming saved ABI, which ScanPackageUtils caches
before setting recreation; upgrade/stub requests derive afresh. Wrong parsed,
UID, non-system and updated scopes reject the binding. Native fixtures verify
successful recreation, Store capture/publication and final metadata failure
without a retained member or renamed/transfer record. These are controlled native
requests, not complete original PMS request-execution comparisons. Ordinary
original recreation also accepts an incoming shared setting when the requested
shared owner changes (#919/#929). After all metadata gates succeed, it removes
the incoming instance from the old group while retaining that exact unparsed
setting in the Settings map. A private binding pins its metadata, old group,
accepted original code and rename/transfer record; capture validates that binding
instead of inventing membership or a UID slot. Shared-group records omit the
displaced incoming setting. Changed incoming metadata and foreign UID owners
reject publication, and previous captures remain unchanged. Native first-system
fixtures cover shared-to-independent/shared recreation with last-member pruning,
another active member or a disabled-system reference, and metadata failure
without membership removal. The original ART oracle executes the corresponding
six constructor/prune/final-registration sequences and checks Settings-map and
UID-slot instance identities. The old-group pruning primitive counts actual
active/retained members and disabled references (#928). On reread the original
resolves saved shared references: an absent old group drops the incoming setting,
while a surviving group registers it again. The native settings reader already
drops unresolved shared references. The private signing frame now preserves the
saved shared UID separately from a possibly absent group and carries the accepted
original name for displaced active settings. The native captured binding supplies
that name; unbound settings still require their real UID/group owner. Java rejects
factory scope, a nonpositive shared UID or an original name equal to the incoming
name, and signing restoration requires that the displaced setting has no loaded
code. Snapshot assembly checks the named original's loaded code and real name,
and rejects continued old-group membership. Native first-system fixtures verify
the emitted signing headers for all six successful shared-origin transitions;
original ART validates two group-present/absent frames, exact reserialization,
UNKNOWN signing restoration, rejection after loading code and three malformed
markers. Shared process ownership validates the displacement binding and excludes
the incoming Settings-map entry from actual group members. All six successful
shared-origin fixtures complete process assignments before capture, persistence
and removal; the complete first-system scan, including Java assembly and six
original-service boots from native-written settings, passes (88.02s). The full package
Parcel oracle passes (27.20s); release units pass 466 cases (0.47s), with three
ignored/not run. Native scan persistence now writes the displaced incoming setting
and its keyset references even if its shared group is absent; read-roundtrip
validation accounts for the original pending-package drop after proving the
private displaced binding. The scan keyset writer compares the restored inventory
while preserving every written package's keyset nodes. Standalone keyset commits
retain their existing full-inventory check. Disposable native write/reopen/UID
restore fixtures verify all six shared-origin cases, and the original readLPw
oracle verifies the corresponding absent/active/disabled group cases. A surviving
group gains the saved incoming member on reread; an absent group drops it. Native
setting removal clears the accepted displacement binding, keeps other/disabled
UID owners, returns the original removal result when the old slot is already
absent, and rejects a foreign UID owner without changing state. Original ART
checks deletion and repeated deletion after each of its six recreation cases;
previous native captures retain their incoming signing records. Complete native
replica-input fixtures now capture every active/factory setting's users,
legacy/fixed permission inputs and saved runtime before recreation, resolve
loaded library/runtime owners after scanning, and emit scalar/runtime/user
records for all six shared-origin transitions (#930–#932). Original-setting
retention checks the exact unparsed source and its runtime identity even when
an earlier scan has made unrelated whole-scan assignments stale; final captures
still require the full runtime inventory to match. Actual shared-group pruning
removes its captured legacy owner, and active setting removal forgets its own
legacy/fixed/runtime inputs while preserving factory scopes and previous
captures. Setting removal stages all changes so a missing group input leaves
the earlier owner unchanged. APEX replacement uses the same group cleanup once.
The complete first-system scan now passes the six native accepted captures through
generated Binder Proxy/Stub and original ART's PackageScanLease.captureData
as part of the complete first-system test (88.02s). Pruned/active/disabled old
groups and independent/shared original targets
preserve the incoming unparsed setting outside group membership, the loaded
original's real-name/UID binding, distinct current/retained original instances,
and factory inventory. Captured replicas remain usable after lease close. Each
case rejects an advertised inventory missing the accepted original. The full
original ART Parcel oracle, including shared APEX adoption/replacement, passes
(27.20s). Original Settings.readLPw now reads the actual native-written ABX for
all six cases: missing groups drop incoming settings, surviving groups rejoin
them, and original UID/factory inventories match. Each actual file is also
injected byte-for-byte into the stopped disposable data image, with old resilient
settings copies removed, before a complete original-service boot. All six boots
reach sys.boot_completed, expose framework and GSF paths through cmd package,
and persist both core package entries. Owned guest/keeper PIDs and mounts are
checked after every stop. The mount point now sits under the temporary Data
guard so sibling image/runtime artifacts are removed too (#933). This completes
#929's owner/recovery acceptance. Reopening the native data and replaying each
saved rename now also records the accepted internal package in the transfer
owner (#934), matching InstallPackageHelper's realPkgName commit branch. All six
independent/shared and pruned/active/disabled cases produce exactly that one
transfer; an earlier metadata failure produces neither a transfer nor loaded
original code. Transfer recording occurs only after metadata completion. The
expanded first-system test passes (88.02s), and release units pass 466 cases
(0.47s), with three ignored/not run. This does not compare the complete later boot
scan request stream. Full original request parity and transfer publication remain
#919,
and daemon frontend publication remains #798/#836. A complete-replica Store
constructor now requires captured legacy/fixed permissions, sparse users, scoped
runtime and shared process owners before the first version is visible (#935).
Every later publication enforces the same contract, including loaded seInfo and
library dependencies and scalar/signing/code/user/shared record projections.
Incomplete updates preserve the prior version; partial diagnostic Stores retain
their existing behavior. All six accepted displaced graphs use this complete
constructor before original ART assembles them. This is a publication prerequisite;
the live daemon scan producer and SystemServer replica consumer remain unwired.
System now retains the complete replica Store with the exact original bootstrap
bridge that supplied its policy owners (#936). Publication checks that bridge
and the captured base under one lock; incomplete/stale/foreign candidates leave
the prior state intact. Bridge replacement clears the current Store, and death
clears it only for that exact attachment. Generated IServiceHost.capturePackageScan
exports a separate immutable IPackageScanSnapshot lease to the system UID;
missing publication, wrong tokens and trailing arguments reject. Issued leases
retain their captured version across newer publication and bridge replacement.
The real native Binder test verifies missing/incomplete publication, old/new
versions, caller/token/tail rejection, close, replacement and old/current bridge
death. The publication sequence now belongs to the daemon rather than the
bridge attachment (#938): replacement and current bridge death retain the last
successful version, and the next complete graph uses its successor. Rejected
publication does not advance it. Zero and values above signed-long MAX reject;
publishing at MAX fails without replacing the previous snapshot. The real Binder
fixture verifies replacement, death/reconnection and old lease versions. Release
units pass 466 cases (0.46s), with three ignored/not run; the explicit pinned-image
bootstrap/publication test passes (0.68s). The production host build passes
(15.3s; three rebuilt, 39 fresh). The
full image/original-PMS template build passes (65.1s; nine rebuilt, 33 fresh). This
connects complete native publication to the service-host transport; the running
boot flow does not yet invoke publication, and the default SystemServer bootstrap
does not yet invoke the replica consumer. PackageBootstrapBridge.captureSnapshots
now binds a Java PackageSnapshots.Store to IServiceHost.capturePackageScan and
requires a complete initial refresh before returning it (#939). The Store
publishes only after complete assembly and successful lease close, reuses
same-version replicas, rejects backwards versions and preserves earlier scopes.
Missing endpoints and capture/assembly/close failures keep the prior Data graph.
PackageScanLease also closes an endpoint when its initial version read fails or
returns a nonpositive version, preserving close failures as suppressed errors.
For all six accepted displaced native graphs, the fixture exports authentic
native versions 1 and 2. Original ART's generated Proxy/Stub page sources verify
initial/same/newer refresh, failed newer assembly, close failure/retry, stale and
invalid versions, initial version/close failure, missing endpoints and retained
old-scope identity as part of the first-system test (88.02s). The full original
ART Parcel oracle passes (27.20s), and the image/original-PMS template build
passes (57.6s; six rebuilt, 36 fresh). This remains a
controlled Java page source over actual native records; the live daemon producer,
facade registration and native visibility callbacks remain #798/#836. PackageLocal
now implements the pinned seven-method PackageManagerLocal interface over the
published replica Store (#944), including explicit and Binder-derived filtered
callers and an uncommitted ART scope. Construction rejects an uninitialized
replica or missing SDK-data owner. SDK reconciliation forwards every argument and
its IOException unchanged to the required owner. PackageBootstrapBridge now binds
that owner to generated IServiceHost.reconcilePackageSdkData (#945). The native
System serializes the exact eight-field stable Parcelable with its package
install lock, shared by code/storage cleanup, and calls original installd through
generated transaction codes. Only system UID callers are accepted; malformed
requests and missing owners fail. Installer exceptions retain their original
code/message and Java's original IOException message conversion. The replacement
vold now calls original vold_prepare_subdirs after preparing each user's storage
and propagates helper failure (#948); the missing call had left SDK CE/DE roots
absent. Its remountUid, remountAppStorageDirs and unmountAppStorageDirs calls
now reject unsupported per-process external-storage view changes explicitly
instead of returning success without changing mounts; monitor probes the shared
state and live mount locks for the watchdog (#1387; 2026-10-28). Android-target
compilation passes; no guest boot was run for this change.
On a disposable original-PMS boot, original ART verifies native SDK
creation, CE/DE selection, same-UID pruning, SDK/cache directories, exact request
bytes, invalid-user exception type/message and actual UID 19001 denial. Pinned
installd's invalid-user guard returns its Binder worker's current errno, so
independent direct/native requests can have different numeric codes (#955).
Controlled generated/native Binder tests preserve each returned code (0, 2, 22)
and message exactly. A direct
original IInstalld control runs the same operations and agrees on final UID/GID.
Both paths reject SDK UID migration after partial ownership changes: pinned
installd's chown_app_dir changes the SDK root group to its UID, then its strict
prepare rejects the group instead of AID_NOBODY (#949). This original failure is
preserved, not converted to success. The full original ART Parcel oracle passes
(26.88s), also checking known-empty signing with both null and empty public-key
sets (#954), actual PlatformCompat query policy and absent permission-owner
failure. Its diagnostics include Java stdout (#947). Release units pass 476 cases
(0.45s), with four ignored/not run, including shared install-lock blocking of SDK
execution and owned code cleanup. The image/original-PMS template build passes
(57.1s; eight rebuilt, 34 fresh). Explicit service-host tests pass all six cases
(2.93s), including framework-APK completion and exact SDK failure forwarding. The three signing test APIs preserve
original Build.isDebuggable enforcement and require an explicit signing owner.
The production PackageLocal factory routes add/remove/clear through generated
IServiceHost methods to the native System's service-lifetime Overrides owner
(#946/#950). The pinned early bootstrap bridge supplies Build.isDebuggable;
policy changes reject replacement before changing the current bridge. Same-policy
replacement retains the owner, version and nonempty override table across bridge
death/reconnection. Default Apks collection consumes its bound owner; System's
three boot scan entries reject missing/foreign owners before scan effects.
Native Apks certificate collection accepts this versioned signing override owner.
The owner preserves prior immutable versions, add/replace/remove/clear and
release-build denial; version exhaustion fails before mutation. For native
verified SigningDetails, current signer flags are excluded from key equality,
current signatures/public keys compare as sets, and ordered past certificates
include capabilities. Lookup also retains original ArrayMap's hash behavior:
SigningDetails hashes current signatures in array order even when equals ignores
that order. Overrides apply once after each APK verifies and before base/split
signer comparison; verification failures cannot be overridden, and saved signing
cache reuse bypasses the map as original collectCertificatesLI does. The explicit
app-ID/original-owner fixture verifies 169 original
SigningDetails.equals/ArrayMap lookup pairs, the original release verifier's
unchanged results after add/remove/clear, cache/force/unsafe-collection choices,
and missing APK failure on disposable code. A separately configured native debug
owner verifies real APK add/remove/clear and override-before-split comparison;
the pinned image's Build.isDebuggable is false, so original debug-build
application remains unrun. Native SigningDetails now preserves null, empty and
populated public-key sets plus null entries (#950), with original signed-hash
ArraySet ordering and duplicate elimination. Settings/PackageImpl/SigningDetails
Parcel projections retain those states rather than deriving replacement keys
from certificates. Original constructors verify seven owners (including UNKNOWN,
an empty owner with null keys, and a mixed key/null set), 49 equality/ArrayMap
lookup pairs and exact Parcel bytes. Native PackageImpl cache roundtrips and
actual APK verification followed by each of the seven override replacements
also pass in the expanded app-ID/original-owner fixture. The original
public-key serialization/deserialization fixture passes (10.64s). Null keys
remain invalid at keyset registration instead of being silently removed; the
signature comparison tool reports absent/null keys as mismatches. All aim-services
test targets compile; compilation does not count those tests as executed.
Full signing owners now
use versioned Java encoding that retains current and past capability flags,
UNKNOWN, nullable key sets/elements and nullable past arrays. Native decoding
rejects malformed versions, lengths and trailing bytes; release policy and
foreign-UID failures precede mutation. Original ART loads the production encoder
from aim-services.jar and matches all seven full owners against native decoding,
including original ArraySet hash ordering. The production Java signing factory's
add/remove/clear calls reject actual system UID on release policy and actual app
UID through the native Binder endpoint. The complete app-ID/original-owner
fixture passes (160.78s, debug Rust build). A controlled debug bootstrap plus
native Binder mutations verifies each of seven nullable owners through default
collection of a real original APK, then remove/clear restoration; the explicit
service-host fixture passes five cases (35.14s). Normal units pass 475 cases
(3.31s), with four ignored/not run; the image/original-PMS template build passes
(60.7s; nine rebuilt, 33 fresh). The final production host build passes
(10.7s; three rebuilt, 39 fresh). UNKNOWN override collection retains the native
PackageImpl UNKNOWN representation rather than requiring a known parcel body.
The pinned original image remains a release build: original debug-build override
application remains unrun (#946). Default native package activation and its
conformance gates are still unproved. Original ART verifies all
seven methods over each of the six authentic native graphs: current/old scope
identity, explicit and Binder callers, distinct uncommitted replicas, required
inputs and SDK argument/error identity. The complete first-system fixture,
including those checks, native-written original ABX reads and six seeded
original-service boots, passes (90.92s). It requires both SDK and signing
owners; missing owners and uninitialized replicas fail explicitly. The fixture
injects the original verifier as its controlled signing owner; production uses
the native owner described above. The C query endpoints now capture the native System's query owner instead of
accepting an independent production model state (#951). Query projection binds
package identities and external permission/domain/compatibility inputs to one
scan version. Atomic scan/query publication validates both before replacing
either; staged scan publication invalidates the old query owner until a matching
context is supplied. Controlled native Binder and real framework-APK tests pass,
including failed-publication preservation and older captures. Native query UID
lookup now uses the captured AppIds slots, preserving detached settings and
same-name retained shared members separately from current packages (#952).
