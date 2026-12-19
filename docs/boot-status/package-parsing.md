# Package settings, APK parsing and metadata

[Boot status](../boot-status.md) · [PackageManager evidence](packages.md)

An original ART Proxy/Stub oracle (2026-10-04, 16.17s) reads the native user
records, checks identity/cache reuse and rejects short chunks and mismatched
versions. Native runtime owners retain package overlay paths, shared-library
paths and component label/icon overrides in the captured user state. Mutations
preserve original empty-map allocation, merge order/deduplication, collision
ordering and null/empty-label/zero-icon distinctions; active runtime changes
update only the disabled setting's existing user aliases. The original
PackageUserStateImpl agrees with 15 mutation states, and ART reads actual native
runtime DTOs with immutable lists. The real Binder capture retains old runtime
state after a newer version changes its overrides. PackageUserStateReplica now
implements every pinned PackageUserStateInternal method and the inherited
framework Set-returning interface, with one cached object per captured user and
explicit image suspension policy. Original ART exercises populated scalar,
component, suspend, archive and runtime getters; the adapter recreates detached
original return objects, seals watched sets/maps and retains saved archive time.
Suspension maps distinguish null from allocated-empty owners (#847), and
cross-user owner keys/last duplicate/quarantine aggregation use the supplied
pinned policy. Native owner updates refresh existing disabled-user aliases.
Native PackageSetting owners now retain nullable old-path sets with ordered,
deduplicated Java File normalization and detached copies; removal preserves
allocated-empty sets. Loading is derived from monotonic progress rather than
an independent XML boolean (#851). Native restoration applies the original
setter/default getters to active settings and retains constructor loading
fields for disabled factories. Original ART agrees on 36 runtime owner states
and 32 active/factory text/ABX restoration cases. Captured scan versions retain
old paths and loading progress after a newer publication changes them. A private setting-record lease now pages actual captured ABI, flags, timestamps,
loading, domain/app metadata, restrict-update hash and nullable old paths through
generated AIDL methods 11/12. Java validates name/version/active-factory identity
and trailing bytes before caching an immutable PackageSettingData record; hash
getters are detached and old-path lists preserve explicit null entries. The real
native Binder test retains a multi-page setting after newer publication and
checks range/null/trailing/closed requests. ART exercises native captures through
original Proxy/Stub framing, failure/retry, short pages, version/scope/trailing
rejection, cache identity and original loading/old-path getter restoration.
Install-source records now retain original package identities, installer UID,
attribution, package source, orphan/uninstalled flags and optional initiating
signing lineage in that same capture. Java recreates the original InstallSource
through its package factory with detached signing objects; ART checks populated
signed and empty-orphaned inputs, mutable signature isolation and original empty
normalization/precondition behavior. Native Settings normalizes only unspecified
empty sources and rejects signatures without an initiator (#853), while capture
publication rejects invalid/non-normalized sources without replacing the prior
version. Native text/ABX owner tests retain explicit nondefault source values.
Captured settings also retain native SDK library names/major versions/optional
bits, static library names/versions and MIME groups. Java getters return detached
arrays and an immutable map of immutable original-order sets. Actual original
PackageSetting getters agree for empty and populated native captures, including
64-bit versions; mutation of returned arrays or original rebuilt objects cannot
change a capture. The native Binder test retains earlier library/MIME state
across newer publication; duplicate group graphs fail before publication.
Settings MIME restoration now merges repeated groups, deduplicates types and
keeps signed UTF-16 Java hash/collision order (#855). A pinned reader-loop port
using actual original PackageSetting.addMimeTypes agrees on 12 text/ABX cases,
including known-tag nesting, ignored unknown subtrees, missing names/values,
empty strings and negative/colliding hashes. The complete package ART oracle
passes (28.44s); all integration targets compile and device-services builds
against original APIs (15.6s). Native PackageSetting runtime MIME ownership and
capture now preserve nullable group names and type members, distinct from empty
strings, with signed Java hash/collision ordering and duplicate suppression
(#856). Original ART agrees with actual native populated captures, original
PackageSetting copy isolation and immutable Java map/set values. Known XML
restoration continues to ignore missing names/values; original text/ABX MIME
writer loops throw on null names or members. The native Binder fixture keeps
prior null owners after a newer publication removes them, and setting updates
retain null members of preserved declared groups. The original-state feed now writes MIME maps/sets in their original iteration
order through the production PackageMimeGroups serializer, preserving nullable
names and members without TreeMap/TreeSet sorting (#857). ART serializes actual
original PackageSetting maps through this helper and matches native Parcel
bytes exactly. Full native package-record reads keep null distinct from empty;
absent collection owners and duplicate names reject before publishing records.
Component registration now rejects a referenced missing group or null type,
matching the pinned applyMimeGroups loop and original IntentFilter exceptions;
malformed nonnull types remain ignored and unused nullable groups remain valid.
Failed builds do not replace the cached resolver, and query endpoints report a
null-pointer exception for this owner failure. This is component validation;
full native mutation/notification/bootstrap ordering and C acceptance remain
unproved. Resolved library graphs, transient/legacy-permission inputs and full
facade assembly/import/live producers remain #836/#834/#837; #856 remains open
for complete facade integration.
Native keyset owners now deduplicate upgrade IDs in insertion order and retain
nullable aliases separately from empty names, replacing duplicate aliases in
signed Java hash order (#852). Native registration uses those same owner
transitions. Captured setting pages carry proper/upgrade/defined keysets;
Java reconstructs detached original PackageKeySetData objects, with null upgrade
arrays for default/cleared owners. Original ART agrees on 12 text/ABX keyset
reader cases and actual native captured getters; returned arrays/maps can change
without affecting the capture. Original text/ABX serializers fail on null alias
writes; native commits reject them before changing files or published state.
Keyset import retains a runtime reference owner (#854): each proper/defined
XML occurrence increments before replacement, including nested known keyset
entries. Upgrade IDs and disabled factories hold no refs. Registration acquires
new alias refs before releasing every prior alias role; signing replacement and
package removal decrement actual counts. Overwritten XML roles can leave sets
and keys alive after removal, matching the original manager. Counts are not
serialized: native commits preserve the live owner, while restart derives counts
from saved roles and prunes newly orphaned sets/keys without rewinding IDs.
The original parser/keyset/update-owner ART fixture passes (15.08s), including
11 exact owner states and original KeySetHandle reference counts, shared roles,
replacement, removal, orphan pruning and restart. Disposable resilient ABX store
tests verify residual refs survive removal and unrelated commits until restart.
All integration targets compile; device-services links against original APIs
(14.2s). This is component ownership evidence; full PackageState adapters and
live producer/import wiring remain #836. Native PMS activation and all native
CTS/app/template/APEX/rollback acceptance gates remain incomplete.
Live overlay/component producers, original-state import and full PackageState
metadata/callback wiring remain #836. Native suspension records now distinguish
explicit null parameter values from missing keys/maps (#848); runtime put/remove
retains allocation and freezes absolute UserPackage keys independently of XML
read policy. Native and Java quarantine evaluation follow signed UserPackage
hash order, preserving original null-parameter failure and true-value short
circuit behavior. ART verifies null map entries under both read policies and
original removal behavior. A port of the original null-parameter writer loop
emits the named empty XML tag; native reread creates the original-defined default
parameter object. Full native suspension persistence/notifications remain #706;
The native archive XML reader now traverses descendant activities, expands relative
component classes and drops missing attributes or invalid names as the original
reader does (#849). It preserves ordered duplicate activities, saved timestamps
and optional monochrome paths; malformed timestamp attributes default to zero,
while a negative timestamp in a constructed archive fails original validation.
A Settings reader-loop port running with original ComponentName, Path and
ArchiveState APIs agrees on 32 text/ABX cases. Runtime primary archive icons now retain null values through the original
Java feed, native state, snapshot Parcel and original Path getters (#850). ART
compares a two-activity runtime archive with original PackageUserStateImpl;
immutable replica lists retain it after an original object's activity list is
mutated. An original Settings writer-loop port omits the null primary icon
attribute, and native XML reread drops that activity while retaining the other
activity, its icon and saved time. The real Binder capture keeps the old null
icon after a newer published state replaces it with a path. Native archive
persistence integration remains #706. Native PMS activation and its acceptance gates remain
unestablished. Component ownership
now distinguishes original default null sets from Settings-initialized empty
sets (#845), including missing-file initialization and third-party new settings.
The original ART oracle confirms that the ArraySet setter overloads initialize
empty owners even for null inputs; native tests verify nullable transport and
empty-set persistence/reread. Component XML owners traverse descendant items,
ignore missing names, deduplicate and retain signed Java UTF-16 hash order
with stable collision insertion order (#846). A Settings reader-loop port using
the original ART XML parser and ArraySet agrees for 14 text/ABX inputs, including
nested/unknown nodes, empty names, negative hashes, supplementary characters
and collisions (2026-10-04, shared suspension oracle 11.16s). Enabled-state
publication takes the written component fields from the parsed owner, preserving
other captured fields and matching reread order. Native suspension operations and native PMS
activation are not established. The C branch also has Binder query
receivers for `package` and
`package_native`, tested for caller visibility, interface tokens and
shared snapshot publication (192 package unit tests pass). These are not
registered in guest-init; their write path still returns an explicit
unsupported-operation exception.
The native scan's SystemConfig library reader also matches all 19
built-in library names and paths from `pm list libraries -v` and
`dumpsys package libraries` on a disposable original-PMS boot
(2026-10-02, `sys.boot_completed=1`). The scan-owned declaration registry matches all 23 original library
names/paths after signer reconciliation of all 243 active APK packages
and their three verified disabled originals (`scan_runtime`, 2026-10-02).
The same saved-record diagnostic compares actual code timestamps and native
policy-generated public/private flags with all 243 original saved values,
including GMS splits (2026-10-03, 146.49s). Flag inputs include the reported
active APEX inventory, the pre-framework overlay stage, refreshed factory flags
for data updates and the shared-UID privilege exception. All 16 saved shared UID
groups and package metadata retain their state;
verified public keys are rebuilt in the candidate. The diagnostic captures
the original library dump, stops original PMS, then scans only its disposable
reattached data image: persisted data is unchanged, and owned processes and
mounts are cleaned. It uses persisted record order, not the complete boot
image/data version selector. With isolated split dependencies and asset
scopes implemented and runtime density supplied, the diagnostic parses
all 243 installed APK packages, including GMS's 11 splits (#720). The
native parser's output also
matches all 288 original-PMS scan cache entries byte for byte on a
disposable boot (2026-10-02, `sys.boot_completed=1`); these include the
system GMS/Play Store packages, not the installed GMS cluster. A compiled
split APK integration test passes for manifest merging, split ordering,
dependency serialization, missing/cyclic dependencies and malformed
clusters; a unit test checks ancestor/config asset scopes without sibling
assets. The shadow parser oracle reads installed and updated APKs through
the guest path map and excludes scan-owned ABI/library paths and signing
details from both sides. It runs independently of install-state modelling,
including multi-user installs (#760; focused host regression, no guest boot).
Installed GMS's full parser parcel has not been compared against the original.
This remains an incomplete native scan check.
Manifest/application, component and child-tag failures retain Android 16's
status and check message through native installation (#1419). Archive/resource
loading, unreadable manifests, cluster identity/base selection and illegal split
dependencies retain their pinned statuses; absent resource tables remain valid.
Directories with no APKs report -100, `No packages found in split`; clusters
with APKs but no base report -101, `Missing base APK in <directory>`.
Base/split exceptions retain APK paths; lite overlay skips retain -125. Key-cache
conversion errors have a distinct internal type. Host checks, 2026-10-31; no guest boot.
Shared-library dependency resolution now has ordered direct selection,
static/SDK version and signer checks,
and file-path assembly from resolved provider snapshots. Tests cover
missing/optional/native dependencies, SDK policy, signer rotation,
multiple signers and deduplication. The candidate graph builder now
resolves acyclic APK provider graphs, fills nested dependency records and
package file paths, and marks static libraries installed for the direct
consumer's installed users. Tests check multihop ordering, input
immutability and user effects. Cyclic provider updates fail explicitly
(#799). The same resolver now accepts explicit native scan code, saved signing
and user owners, without constructing a partial query PackageState. Native
SigningScan computes dependency candidates from finalized active code, then
commits nested library metadata and static-provider installed-user changes
together. Missing policy/signing/provider/user inputs reject before mutation.
Captured assignments retain code/signing/user-inventory/installed-state and
registry inputs; changed inputs reject queries and publication until recomputed.
Original captures remain usable after a new graph publication. Unit tests compare
native and query-input multihop results, code retention and static-user effects;
all 392 units pass (3.22s; one ignored/not run), and all integration targets compile.
The actual first-system image fixture passes (42.31s), exercising candidate/commit, policy failure
atomicity, stale-user rejection and old/new publication under controlled native
enforcement policy. Finalized active dependency owners now have generated snapshot
length/chunk methods and detached original SharedLibraryInfo/file-list assembly.
Unknown packages remain distinct from unresolved owners; version/name/UID checks,
strict ranges and closed-lease checks guard transport and restoration. Native Binder
checks retained captures after publication. A controlled declaration/path fixture
exceeding 64 KiB exercises original generated Java Binder paging and concrete
PackageSetting restoration under original ART. The native SharedLibrary query
model and original ApplicationInfo writer retain nullable optional-dependent,
certificate, raw code-path, dependent and nested-library owners, including
allocated-empty lists and null elements. The shadow feed exports original
SharedLibraryWrapper.getInfo() parcels rather than inferring hidden fields from
interface getters. Native import/re-encoding preserves exact source bytes,
including a path-backed owner's explicit code array and SDK certificate
placeholders without a declaring package. Strict count/class/value-length checks,
truncation and trailing-byte rejection protect import. Native declaration producers
write present elements; graph expansion retains nullable nested records. File
resolution requires the actual provider/code owner instead of guessing paths from
nullable metadata. All 395 units pass (3.15s; one ignored/not run), all integration
targets compile, and the actual first-system scan passes (42.57s) with the existing
controlled enforcement policy.
Java PackageLibraryState now restores original optional/certificate owners as well
as declaration owners. It keeps byte-identical original CREATOR objects where
possible, restores fresh nested dependency owners through their original list,
and reconstructs original full/SDK certificate constructor owners when the Parcel
constructor normalizes null optional lists. Raw code paths and null/empty dependent
lists are read from the captured parcel, not inferred from convenience getters.
Every returned original object must reproduce its complete captured bytes;
non-reproducible input rejects. The complete original package ART oracle passes
(18.49s): seven original owner forms, nested nullable constructor owners inside
populated optional/certificate records, exact bytes, original concrete setting
restoration, mutation isolation and malformed-owner rejection. It also verifies
that changing category on the same detached original PackageImpl changes its
cache bytes and restoring the category restores the complete original bytes.
The feed now serializes parsed code inside the unfiltered snapshot and uses
content hashes for all records: retaining an AndroidPackage object's identity
cannot suppress a changed code record. Original Java linkage passes (5.06s);
device-services builds in the full boot build, including the original-PMS
userdata template. The final disposable 90-second original-PMS shadow with
publication history and separate current/historical caches exits successfully
without read/publication/configuration errors or owned processes/data mounts.
Final generation 76 retains 285 active packages and five disabled factories.
Its 21,714 calls include 20,447 matches, 428 classified races, 17 differences
and 822 not modelled; write checks include 49 matches, two differences and two
not modelled. Eleven GMS getPackageInfo category mismatches (-1/7) remain (#865),
so publication history does not establish category parity. Enabled-state and
eligibility/write differences remain #866, provider eligibility #867 and
install-parse lifecycle comparison #868. Temporary owner/publication diagnostics
show the original feed publishing a new APK with override -1 before subsequently
publishing override 7; a queued worker can skip that intermediate publication.
The retained image's PackageInfoUtils dex confirms the native computation's
base-category/fallback/saved-override order. All diagnostic instrumentation was
removed; the diagnostic boots exited without owned processes or data mounts.
An implementation using a shared current/historical parse cache produced hundreds
of live differences and was replaced: historical comparison must not evict the
current cache or rebuild the same previous joined state on every call.
FallbackCategoryProvider's newly constructed AssetManager includes system asset
overlays. Native selection retains GoogleConfigOverlay's 387-entry CSV; removing
those overlays caused widespread live category differences and was reverted.
The original ART oracle now directly loads FallbackCategoryProvider and compares
all 387 native values plus two undefined values, rather than inferring selection
from addAssetPath alone. Its original BufferedReader/String/Integer/ArrayMap
owners verify duplicates, trailing commas, CR/LF/CRLF, Unicode digits and partial
malformed input; original SystemProperties verifies true, false and default
variants. Native import uses those semantics: duplicate replacement, stopping at
the first numeric error while retaining preceding values, and explicit failure
for blank lines or missing resources. Ignoring categories bypasses those resource
errors. An explicitly run image integration passes (1.63s), checking the selected
bytes against the actual overlay APK. All 398 units pass (5.40s; one ignored/not
run), and all integration targets compile. These resolve #869 without a per-app
category rule. No library-field differences were
observed in this boot workload; targeted original owner fixtures prove nullable
optional/certificate reproduction. This is original-PMS feed validation, not
native PMS conformance. Native-to-SystemServer lease bootstrap and complete
facade import remain #836. Live policy delivery, overlay effects and
factory graph handling remain #707/#808/#836.
The feed retains complete publications independently of the shadow worker:
a ten-second history plus the newest older publication selects only states
published strictly before the call. This preserves an intermediate new-APK state
when a queued comparison worker observed only the old APK and then the later
category override. Historical joins use already-observed user unlock context;
missing user context rejects, and current UserManager is never queried for past
state. Current and historical parsed-package/join caches remain separate, so a
comparison cannot evict the current cache or repeatedly rebuild the same prior
state. Deterministic tests verify intermediate version/category selection,
strict timestamps, failed-digest exclusion and bounded retention, plus complete
previous-response equality when the worker missed the intermediate version.
All 400 units pass (5.34s; one ignored/not run), all integration targets compile
(14.51s), and the full boot build passes (15.5s; three rebuilt nodes).

The original PlatformCompat install-time native-library policy
is now queried through the system-server bridge (package name and target
SDK, without PMS lookup). On a disposable original-PMS boot (2026-10-02,
boot completed), a temporary Rust diagnostic received false for SDK 30
and true for 31/36; Settings started successfully (warm, 90 ms). The
diagnostic was removed and the boot/data cleaned. The original image's
`SharedLibrariesImpl` dex passes `required=true` for SDK dependencies;
`Policy::pinned` therefore disables SDK independence. An explicitly run
image integration test verifies that call argument and its straight-line
assignment, rejecting changed policy code (#800). `Policy::from_bridge`
combines it with the original PlatformCompat response. SDK dependency CTS
is still pending. Bootstrap facade wiring, native boot dependency-stage
integration and native PackageManager
activation remain pending (#707);
no native PackageManager CTS result is claimed.
The scan now retains each fully completed native AndroidPackage in immutable
active/disabled-factory inventories, separate from saved settings and user state
(#798). Active objects enter only after ABI, code, flags and keyset completion;
factory refresh enters only after its metadata succeeds. Scan withdrawal drops
active code while retaining saved UID/settings and disabled code; saved-setting
removal rejects still-loaded objects. Disabled copies share the accepted active
object, and stale/reenabled disabled settings retire that factory object. Old
scan snapshots retain their objects through later changes. All 344 units pass
(3.49s), and the original-image first-system-scan integration passes (42.94s),
including exact completed-object contents, failed re-scan preservation and
active/factory separation and rejection of a detached mutated completion object.
The disposable original-PMS saved scan also passes (388.74s): all 243 active APK
objects and three disabled factories equal their completed native scan records;
active UID and collected signing fields and factory collected signing are checked,
with distinct active/factory code paths and owned process/mount cleanup verified.
This inventory is not yet a published query replica:
permission/overlay/platform inputs and facade transport still require their
owners (#798). Native AndroidPackage now writes the pinned PackageImpl cache
format, preserving enriched metadata, pooled strings, nullable collections,
component/process map keys, properties, keysets and SigningDetails (#723).
A disposable original-PMS oracle passes (19.23s): all 285 cache entries from
the current template, 285 enriched variants and two actual native first-system
scan objects are read and written by original PackageImpl, with every decoded
field compared. Only unordered map iteration
is normalized; list/array order and values remain exact. Original getters also
verify the supplied UID, ABI, native root and page flags. Variants carry an
actual original saved signer and serialized public keys. Null certificate sets
normalize to empty, with duplicate removal and Java hash ordering (#832).
Unsupported pooled IntentFilter PersistableBundle values and unmodeled manifest
query context reject explicitly; the parser/read models still need unification
(#723). Verified certificate collection now populates parsed SigningDetails before
identity/signing reconciliation; the collected package lineage stays distinct
from the reconciled saved setting's lineage. Active scan completion sets the
assigned appId as PackageImpl.uid after all metadata/keyset gates, before
retaining the immutable object. Disabled factory metadata refresh keeps the original UNKNOWN signing
without active UID finalization; saved/strict-recollected setting signing remains
a separate owner. Original Java getters verify actual first-scan
UIDs 1000/10000, v3 signers/public keys and GSF's two-certificate history.
Failed rescans retain prior objects/state; malformed serialized keys reject
without mutating the raw input. Facade callback delivery and publication remain
incomplete (#833). The new oracle checks image
linkage before boot, and its owned processes and mount are cleaned on completion.
The package bootstrap bridge now has a separate generated AIDL and a synchronous
IServiceHost attachment (#834); existing late-service methods retain their
original transaction codes and oneway behavior. It retains the typed Binder
endpoint without mapping nonce memory or starting late-service listeners. Only
the matching endpoint is removed on death, so an old server cannot erase its
replacement. Attachment reads and retains the pinned original boot-classpath
policy before publishing the endpoint. Native clients reuse that build policy
and query native-library policy and complete active-user permission GIDs, retaining owner/transport
errors and GID ordering/duplicates. Java's early endpoint and normal IBridge
share the same original PlatformCompat, PackageBackwardCompatibility and
PermissionManagerServiceInternal implementations, with system-UID checks and
explicit unavailable-owner errors. The early attachment entry point is
implemented and attached synchronously from the C branch's PMS-main redirect.
The one startBootstrapServices call now enters PackageBootstrapBridge before
original PMS scanning, after original PlatformCompat registration. The wrapper
returns original PMS until complete C gates pass; attach failure aborts bootstrap.
The early wrapper now hands the actual original DomainVerificationService to
that retained endpoint (#878). Generated generateNewDomainId returns its UUID
as two big-endian words; the native bootstrap rejects null, non-16-byte and
trailing replies and propagates owner/transport errors. No local replacement
ID is substituted. Real Binder tests cover exact values, malformed replies,
owner rejection and endpoint replacement. Original ART constructs the original
domain service and exercises the production exporter against actual random UUID
version/variant and missing-owner behavior. The generated bootstrap also now
exports Settings.getAllUsers' actual UserManagerService inventory, with partial
users excluded, dying/pre-created users retained, and each user's original ADB
installation restriction (#879). An uninitialized owner is distinct from an
initialized empty list; strict decoding rejects malformed flags/counts, duplicate,
negative or unordered IDs, null payloads and tails. Native setting admission tests
consume these decoded policy inputs and verify null/USER_ALL/explicit-target rules.
Feed kind 12 captures this same original user owner for live parity and retains
it under each immutable feed generation. Generated getApexBootInventory and feed
kind 13 now export the same original ApexManager all-package and active-mount
inventories (#882), through a typed same-package helper. Factory and updated
versions may share a module name; raw nullable names, original ordering, code and
preinstalled paths, 64-bit versions and factory/active/changed flags remain
separate. Null all-packages differs from an empty list. Strict native decoding
rejects missing paths, invalid counts/booleans, null payloads and tails; Binder
owner errors propagate. Native scan partition inputs use preinstalled partition
path boundaries as InitAppsHelper does, preserve active-owner order and raw
module names, and omit unrecognized origins. No mount-name inference is used.
Real Binder tests cover decoded origin, malformed payload/envelope, owner errors
and immutable old inputs; feed tests verify generation detachment. Original ART
uses the original ActiveApexInfo constructor and actual ApexManager inventory,
and confirms factory/update duplicates, null names, versions and detached bytes.
