# Scan registration, APEX and signing state

[Boot status](../boot-status.md) · [PackageManager evidence](packages.md)

Native initial-scan registration now assigns the raw active APEX module name,
including null, before publishing the accepted setting (#881). Without active
APEX info it uses the disabled owner even when its module is null, then the
existing owner. APK-in-APEX commits set apkInUpdatedApex from the factory flag;
ordinary APK commits preserve its retained value. Disabled factories refresh
only their module name from raw parsed identity before version/signature
selection; that refresh survives a later rejection or selection of the data
copy. New, retained and original-name-adopted completion update the accepted
setting and returned candidate together. Source-rule regressions cover nullable
owner precedence, unrelated retained bits and refresh before identity selection.
The explicit unchanged-original-APK initial scan gate passes (75.21s), with a
disposable APEX mount matrix for null/non-null modules and factory/update state,
retained-data selection and a later domain error preserving the disabled refresh.
Initial-scan static-library identity now retains the raw package name for APKs
whose scan location carries active APEX info (#883); ordinary static libraries
receive the 64-bit version suffix. The guard uses physical owner context rather
than parsed isApex. UID, signing, disabled-factory, data and boot revalidation use
the same location-aware selector; saved-code verification uses its physical
PARSE_APK_IN_APEX flag. UID regressions keep ordinary/APEX identities distinct
and retain the APEX provider's UID across static-library versions. Original ART
calls the retained PackageManagerService.renameStaticSharedLibraryPackage with
the pinned addForInitLI guard; full PackageImpl fields agree for both contexts.
The native full-scan gate also checks controlled parsed static-library DTOs on
unchanged original verified APKs at ordinary and disposable APEX locations,
including final loaded code and module ownership. This is identity-stage evidence,
not a claim that those fixture APK manifests declare a static library.
Native APEX input preparation now reads the original ApexManager module paths
before APK scanning (#884), preserving last metadata per unique path and stable
factory-first ordering. All 42 original archives parse and verify; their complete
PackageImpl fields and SigningInfo parcels match original PackageParser2 and PMS,
including signer keys and lineage capabilities. Parsing uses the initial system
flags for both factory and updated containers; updated scan flags clear SYSTEM_DIR
after parsing. Null inventory is empty as in the original; missing archives and
unsigned synthetic containers fail explicitly. Native disable_system_package now
performs Settings.disableSystemPackageLPw(replaced=true)'s loaded-factory transition
(#886): it copies the setting before marking active transient updated state,
retains active UID/signing flags, shares the loaded code and existing user states,
and excludes users added after the copy. Disabled settings retain shared UID
membership without contributing active flags. Missing, unloaded, non-system,
already-updated or already-disabled packages return the original false result;
incomplete metadata/user/shared owners reject before mutation. The unchanged
original-image scan gate exercises the actual transition and user alias behavior
(67.72s). SigningScan.new_after_apex retains verified non-shared container settings at
INVALID_UID (-1) without reserving APK slots (#887). Original PMS MATCH_APEX
reports -1 for all 42 containers; mixed APK/APEX restoration preserves APK slots
and their allocation cursor and rejects unknown negative IDs and mismatched
identity/path/version inputs.
Native initial APEX registration now constructs Settings and loads verified code
before APK admission (#888). Policy uses the actual container code partition,
always sets SYSTEM/APEX and does not inherit an updated container's preinstalled
partition mask. Original scan parse flags determine signature/time origin,
including updated /data/apex containers; APK physical-path rules remain separate.
New container code retains INVALID_UID, raw module ownership and full signer details;
retained containers preserve their user owners. The APEX ABI branch leaves payload
libraries to apexd, and APEX keysets never enter the persistent pool. Completed
page/code/application/seInfo metadata enters loaded ownership, and inactive
factories invoke the actual disable transition. Original typed notification
records are retained separately from APK results. First boot invokes its deferred APK image loader only after the caller's
notification succeeds (#892); rejection prevents all APK directory reads as well
as registration. Loader errors retain their original phase/path/message and
abort without returning a scan result.
The full original ART package oracle passes (29.50s): all 42 original archives
parse, verify and complete native registration without APK UID allocation, with
loaded code, signatures and assigned seInfo. Controlled inactive-factory and
updated-container views use unchanged original archive bytes in disposable paths,
preserve disabled code and UID-free active ownership, and verify that a later
domain rejection preserves only the original disabled-module refresh. The initial
scan gate passes (65.53s), including actual container registration, first APK UID
10000, exactly one deferred image read after notification, no image read after
notification rejection, and loader failure before any APK domain admission. Compatibility,
user/domain and notification owners in these native phase fixtures are controlled;
these results do not prove live original callbacks or complete facade publication.
Native Settings now distinguishes application appId from runtime sharedUserAppId
(#893), preserving the separate group relationship through signing, seInfo,
retained updates, disabled copies, removal and scalar/signing captures. Persisted
sharedUserId still supplies both IDs until a runtime owner changes appId. The
original ART oracle verifies native paired-ID records with appId 10123 and group
1000, typed original signing restoration, and preservation of group 1000 when the
original setting changes appId to INVALID_UID. Native owner checks retain active
and disabled group references without reserving an independent package slot and
reject missing/invalid groups. Native initial APEX registration now resolves a
new or retained declared shared UID and allocates only the group ID (#889).
Parsed/final code keeps INVALID_UID (-1); subsequent Settings registration sets
the shared container setting appId to the group ID while retaining sharedUserAppId
(#895). Non-shared container settings remain at -1. Signing and privilege policy use that
owner; active and disabled container restoration validates the declared group and the
committed setting appId. seInfo retention validates the effective UID owner,
preserving labels across this scan-to-registration setting ID transition.
Changing an existing container's declared group now creates a fresh setting,
preserves pendingRestore and withdraws the old loaded scan only within the staged
candidate. Successful completion removes the old group membership and prunes its
UID only when no active/retained member instance or disabled reference remains
(#889/#928); an incoming request left in the Settings map does not keep that
group alive. A non-shared replacement with a disabled factory now copies its saved signer
and captured LegacyPermissionState; only the enumerated users' enabled/disabled
component sets are copied, with fresh constructor defaults for other user fields.
Missing migration/component owners reject before commit. A fresh setting records
its constructor's installPermissionsFixed=false even when other fixed bits remain
unresolved. Old disabled-user aliases detach only for fresh replacements (#897),
so later active user changes preserve the old factory; retained updates keep their
aliases. Original Settings.createNewSetting agrees on signer/legacy/fixed-bit
inheritance, and the original component copy setters agree in a controlled user
loop. This does not construct a live original UserManager in the standalone
oracle. Native initial APEX commit now accepts an explicit SharedUidMigration
policy and converts a retained leaving singleton under BestEffort (#898). New
leaving declarations bypass group allocation, NewInstallOnly retains existing
membership, and multiple active members or a non-leaving disabled factory prevent
conversion. Conversion clears the active/factory shared relationships without
copying group permissions or changing installPermissionsFixed. Active settings and
code keep appId=-1; a previously registered disabled factory keeps its positive
appId. The original shared UID slot continues to reference the converted package,
so a following APK allocation does not reuse it. seInfo retains its assigned
transient labels and rebinds the validated identity dependency. A later retained
rescan keeps the converted relationship, and a rejected domain owner preserves the
full previous scan. Verified converted factory restoration accepts the original
positive disabled appId only alongside its negative non-shared active container
and a leaving declaration. Original Settings.isSingleUser, conversion and
registration agree for no factory, leaving/non-leaving factories and a second
saved member without parsed code. The original conversion also preserves populated
legacy permissions and fixed bits. The system-UID-guarded bootstrap bridge now
exports the actual original SharedUidMigration.applyStrategy(BEST_EFFORT) decision
through generated AIDL (#898), and the native client rejects transport/owner errors,
truncated replies and trailing data. The original ART oracle makes a generated
Binder transaction against the actual derived bridge as UID 1000, compares its
reply with the original policy owner, decodes the original frame natively and
supplies that decision to the required APEX scan input. UID 2000 is denied; no
migration property is changed. The policy and four native conversion cases pass
in 32.57s; 437 service units pass (one ignored/not run), and the constructor
resolution unit passes. The checked image/template build passes in 63.2s, followed
by a 2.2s host rebuild after constructor resolution was tightened (#900).
Compile-only private constructors are accepted only for image classes with no
constructors; executable constructor references resolve on their own class, never
an ancestor. Captured legacy owners now follow actual constructor transitions
(#899/#889): newly allocated shared groups retain their empty constructor state
on a later rejection; fresh or group-changing settings receive empty permissions
and fixed=false unless the original non-shared disabled-factory branch inherits
permissions. Retained settings rebind IDs without replacing their permissions or
fixed bits. Actual group pruning removes its legacy owner, and factory disable
copies the captured active owner and any known fixed bit. An absent import remains
absent. Typed original Settings construction, factory copies and group pruning
agree with the native populated/empty records in one passing ART run (44.22s).
437 units pass (one ignored/not run), the checked image build passes (71.6s), and
the complete initial scan passes (71.18s). Subsequent ART attempts fail with
SIGKILL after the policy Binder reply, including one reaching the file-write
phase (#902).
Another attempt fails earlier with ENOSPC while the host has 1.4 GiB available
(#903). After freeing only this task worktree's incremental caches, an ART run
with syscall tracing passes (33.39s), including fresh groups in a complete captured
inventory. These failures remain recorded; SIGKILL is not claimed fixed.
Full daemon boot orchestration/publication remains #836/#885. Retained renamed
APEX identities now use the saved declared system rename map for source admission
and verified active/factory restoration (#890). Code keeps its manifest identity
while settings, loaded code and permission owners retain the original internal
name and INVALID_UID. Without the matching saved map, negative-UID restoration
rejects. Typed original rename-map and Settings.updatePackageSetting owners agree
with native code names and populated legacy/fixed state (ART 33.93s); 437 units
pass (one ignored/not run), the host image build passes (19.7s), and the complete
initial scan passes (66.93s). A separate typed original ART probe (32.37s) pins
initial original-package adoption: createNewSetting clones the original setting;
APEX registration gives the adopted copy appId=-1 but getSettingLPr(10000) still
returns the distinct prior positive-UID setting. Both retain independent populated
legacy permission state and fixed=true. Native UID slots now represent a distinct
DetachedPackage owner with the prior setting, explicit captured users and optional
permission/fixed/runtime imports (#904). Detachment validates the current non-shared
owner, leaves allocation extent/cursor unchanged, rejects forged detached owners,
and preserves older cloned versions. Exact slot removal or replacement releases
only the current record; snapshot validation rejects missing or foreign owners.
Initial non-shared original APEX adoption copies supplied users and setting,
rebinds copied legacy state to INVALID_UID, retains the prior positive slot and
commits the rename map only after metadata succeeds (#890). A rejected domain
owner leaves the whole scan unchanged. Existing user states follow the original
non-sealed PackageSetting copy: current-version mutations update both prior and
adopted settings, while newly created users have no alias (#906). Actual setting
removal/replacement ends the aliases; prior captured versions remain unchanged.
Legacy permissions and fixed bits remain independent copies. The original ART
oracle compares present/absent user aliases and sealed captures for both detached
UID slots and retained shared members (32.68s), alongside populated positive/negative
UID permission frames. Shared adoption now retains the actual prior unparsed
setting alongside the new parsed setting (#905): cardinality two, no singleton
conversion, shared UID slot, final setting appIds 10000, and group SDK
CUR_DEVELOPMENT (10000) despite new code targeting 36. Removing the new setting
keeps the prior member, its public/private flags, group SDK and UID slot, matching
original Settings removal. Shared-group capture now distinguishes current and retained instances with the
same name (#905), carrying the retained setting, saved signing, legacy/fixed,
explicit users, transient fields and captured runtime in independent framed
records. Java reconstructs a distinct unparsed PackageStateReplica; the shared
replica preserves both object identities instead of resolving both through the
current name cache. Full Java snapshot assembly now validates the current members
against the active package map using the captured current/retained role, while
keeping validated retained instances solely in their shared group. A complete
native shared-APEX-adoption capture is decoded through the generated Binder
Proxy/Stub and PackageScanLease.captureData on original ART: the snapshot contains
one active setting and two distinct same-name shared members (one loaded, one
unparsed), preserves both after lease close, and returns detached member
containers. Removing the current member from the advertised package inventory
still rejects assembly. The complete package Parcel oracle passes (27.20s), and
the checked Java/image/template build passes (56.0s). This verifies that captured
graph; the six displaced-request captureData graphs also pass (below). Native
daemon publication remains #836/#798. The displaced-setting owner and recovery
contract is verified (#929, below); full request parity remains #919. Missing retained runtime/legacy/fixed/leaving inputs reject.
The original ART oracle compares retained flags, UID, sparse users, unparsed code,
shared snapshot cardinality/SDK, detached containers and exact record roundtrip
(34.84s); ordinary shared lease reads still pass. Native Store, library dependency inputs and Java collected-code restoration now
follow the original APEX UID sequence (#836): code remains INVALID_UID; active
settings hold the shared group ID or INVALID_UID; no slot is allocated at -1.
Native acceptance requires the original APEX scan origin; ordinary APK UID
mismatches still reject, as do wrong shared registration IDs. Retained converted
factory settings keep their prior positive registration IDs. The ART oracle
builds a real native shared-adoption snapshot and restores its code/setting UID
pair (-1/10000) through original PackageImpl/PackageSetting; a foreign setting UID
rejects. The complete oracle passes without syscall tracing (31.89s), 440 units
pass (one ignored/not run), checked host/image/template builds pass (68.3s, then
23.8s for the final host refresh), all integration targets compile, and complete initial scan passes (67.58s).
Shared process inputs now distinguish current and retained setting instances by
same-snapshot object identity, alongside path/version/appId/code-presence
fingerprints (#905). The native owner keeps both same-name entries, imports the
actual incremental aggregate, and rebuilds in the original reverse ArraySet order,
skipping the prior unparsed setting. Exact current removal leaves the retained
member and an empty rebuilt aggregate; stale settings and forged member roles
reject without changing prior captures. A real native shared-adoption Store
snapshot accepts the two process inputs. The original ART oracle validates cached
PackageSetting snapshot identity, two distinct same-name members and the
retained-only removal capture (30.58s). Unit tests pass 441 with one ignored/not
run; the image/template build passes (65.7s), all integration targets compile,
and the complete initial scan passes (68.05s). The original shared process
union/overwrite/rebuild/removal and immutable facade snapshot oracle also passes
(11.42s). The native daemon now exposes an initial scan entry point through its
retained early package bridge (#836/#885). BootOwners captures original APEX,
resolved users, migration policy and library compatibility against the same
bridge and immutable SystemConfig; caller image/ABI/installation policy remains
explicit. The scan parses original containers, completes native APEX registration,
notifies the original owner before APK directory loading, and uses that same
bridge for domain IDs and seInfo compatibility. Owner/malformed notification
failures abort without publishing a snapshot. The same daemon bridge also accepts a restored SigningScan, saved user
states and explicit resource/stub/incremental owners for the system phase of a
saved boot. It registers APEX and completes the original notification before
reading APK directories, then invokes the existing factory/version/signature and
metadata reconciliation, returning retained factory/data candidates separately.
The caller's mutated owner remains authoritative after earlier effects; the
phase does not discard it on a later error. Initial and saved phases share their
exact original input/callback construction. The expanded controlled-owner Binder
scan test passes (9.85s): unchanged original framework APK, restored native settings,
retained registration UID and per-user enabled/installed/hidden values, fresh
original domain owner output, unloaded-to-loaded transition, old-owner isolation
and missing-domain/notification/denied-owner rejection. The expanded ignored test
ran explicitly; the other ignored test remains not run. These entry points
are not invoked by the default boot and do not complete full data reconciliation,
metadata owners, facades or service publication. The early bridge now exposes
AndroidTestBaseUpdater's original PlatformCompat change 133396946 through generated
AIDL, rebuilding full ApplicationInfo from native parsed-package cache. Rust skips
the query for a classpath containing test.base and for effective system ownership;
other scans require the original decision. Owner errors and malformed replies
remain errors. The original ART oracle compares bridge and original IPlatformCompat
results for SDK 29/30 pre-registration non-system metadata (UID -1), validates
untrusted-caller rejection and generated reply framing (30.70s). Ordinary units
pass 441 (3.20s); all integration targets compile; the latest host/image/template
build passes (17.4s, three rebuilt, 39 fresh). Data admission now resolves current
factory/system ownership and applies manifest restrictions before querying the
original test-base owner (#908). System updates, factory recovery and test.base
on the boot classpath never query it. Ex-system rescans query after disabled
ownership is removed; required owner errors abort without deleting valid code.
The expanded original-APK native scan fixture passes (67.90s), including SDK
29/30 decisions on policy-adjusted ordinary data metadata, zero queries for
classpath/system/factory cases, and ex-system owner failure after demotion.
BootOwners retains the same original bridge, users and compatibility through
system and data phases. The daemon's restored-boot entry point derives platform
signing from scanned original android code, then loads data/private-volume APKs
and runs admission, ex-system rescans and factory recovery with the same domain,
seInfo and test-base owners. Earlier effects remain on the caller's owner after
failure. The controlled Binder fixture verifies restored system followed by an
empty data inventory (9.85s); it does not prove nonempty full-boot persistence or
publication. Native Store now persists a validated scan capture's complete
active/disabled package metadata, live shared UID inventory, signatures and
registered keysets into the original resilient ABX document (#798). Unowned
global changes, missing domain IDs, unfinished captures and original-writer
nullable MIME failures reject before writing. Unknown extensions survive and
cleared ABI fallback fields do not reappear. Package, install-initiator and
shared-group signatures share one rewritten certificate table (#909). Shared
UIDs retain original ArrayMap signed UTF-16 hash order and collision insertion,
including removal/recreation and restored inventories (#910). Active and disabled
package vectors preserve insertion slots through replacement/removal; native
persistence emits stable signed Java hash order without mutating the captured
owner (#911). Units cover colliding names, negative hashes, replacement,
removal/recreation, restoration and old captures. Original ART compares the
complete two-package/live-group inventory with pinned Settings.writePackageLPr
and ArrayMap values order using one certificate table. Saved-setting signer
lineage flags remain separate from parsed-code signing. The oracle also reads
reindexed real certificates through PackageSignatures.readXml and checks
ArrayMap signed hash/collision behavior (2026-10-05, 24.02s), starting from
an absent native settings file. Store::create claims first-boot absence without
writing a seed document and uses the original related user/access/list readers.
Construction rejects every existing main/backup/reserve artifact, including
malformed files; another claimant's write is rejected. Initial writes retain
cloned descriptors for every file actually opened, pinning their inodes through
failure. Failed main writes retain only their own exact uncommitted output;
changed bytes and replacement files are rejected before retry. Partial-write
and descriptor-acquisition failures leave prior settings/state unchanged, repeat
failures release removed descriptors, and successful retry clears pending ownership.
A late reserve-finalization failure publishes the committed main and the next
write restores the reserve. Original ResilientAtomicFile agrees on partial main
failure, empty retained reserve, descriptor-open failure and successful retry. Domain validation failures leave the directory unwritten, complete
user XML survives, and a successful main commit changes the owner to restoration
mode. Exclusive settings recovery now claims unopened roles by identity/metadata and
reads only the selected stream, follows backup-open fallback without reading
unused unreadable roles, preserves claims through initial-write retry, and
reports selected nonregular streams or inaccessible inventory parents as
UnsupportedOperation (#912).
Backup selection attempts main/reserve cleanup before parsing:
empty directories are removed, while nonempty directory deletion failure is
recorded and the directory is preserved, as original File.delete does. Selected
main/reserve directories expose their open error. Four additional original ART
cases verify directory selection/cleanup and resulting path kinds (full oracle
42.17s, no skips), while native units verify external directory changes reject
before cleanup (500 passed, 0.53s; five excluded). Production build passes
(3 rebuilt, 39 fresh, 2.5s). Other nonregular/permission/open-I/O behavior and
complete Settings frontend/boot orchestration remain #912/#914/#798.
Backup cleanup now treats deletion as best effort for regular files too, reporting
RemoveFailed while continuing the selected backup read; failRead's required
selected-file deletion still fails visibly. A readonly-parent test exposed a
lower-layer gap: guest chmod retains physical host owner access, and unlinkat
had no guest parent DAC/sticky checks (#967). unlinkat now checks recorded guest
directory write/search and path-walk search using fs IDs, supplementary groups
and capabilities, plus sticky file/directory ownership or CAP_FOWNER. Search
checks include directories traversed before symlinks or dot-dot alter the final
path; fd-relative paths start from their actual base without checking ancestors
above it.
The original ART fixture temporarily changes effective UID to 1000 and restores
it; root-only comparisons initially removed the files, and nonroot comparisons
also removed them before the syscall correction. The corrected original recovery
matrix agrees on readonly cleanup failure (full oracle 31.43s, no skips).
501 service units pass (0.50s; five excluded), 124 Linux ABI units pass (0.03s;
two excluded), image/template build passes (6 rebuilt, 36 fresh, 56.3s), and
runtime/translation build passes (3 rebuilt, 39 fresh, 6.7s). Mapped syscall tests
now cover denied symlink prefixes/dot-dot traversal, relative dirfd access below
an inaccessible ancestor, sticky symlink ownership/rmdir/CAP_FOWNER, and ENOENT
versus EACCES. A dirfd test exposed canonical host aliases in inverse mount
lookup (#968); lookup now recognizes canonical roots while preserving deepest,
shortest-name and hidden-mount selection. 127 Linux ABI units pass (0.04s; two
excluded), full original ART oracle passes (52.76s, no skips), and runtime/
translation build passes (3 rebuilt, 39 fresh, 6.8s). Host build passes (2 rebuilt,
11 fresh, 4.0s). Canonical host alias mapping is verified; broader namespace
mutation/mountpoint/error validation remains #967, and recovery/open-I/O gates
remain open. unlink/rmdir now retain the original final-name kind before mount
write/DAC checks: root, dot and dot-dot return their distinct Linux errors; a
trailing slash on unlink uses no-follow target kind and never removes a file or
symlink. Mapped tests verify file/directory/symlink/missing slash paths, root and
dot/dot-dot errors, and unchanged targets on failures. Results follow Linux
v6.12 namei do_unlinkat/do_rmdir control flow. 128 Linux ABI units pass (0.05s;
two excluded), full original ART oracle passes (52.77s, no skips), and runtime/
translation build passes (3 rebuilt, 39 fresh, 17.9s). Active own file/directory
mounts and visible mapped directory roots now reject removal without touching
backing nodes: type/DAC checks precede EBUSY, and writeability is checked on the
parent mount, as namespace removal changes its directory. Tests verify readonly
target mounts under writable parents, readonly parent precedence (EROFS), final
symlink removal, stacked mounts/unmount visibility, and preservation of backing
files/children. 129 Linux ABI units pass (0.06s; two excluded), full original ART
oracle passes (52.33s, no skips), and runtime/translation build passes (3 rebuilt,
39 fresh, 17.4s). Other namespace mutation/error cases remain #967.
No-start-tag documents remain, whereas malformed reads remove
the selected file and retry. Changed or replaced claimed files reject before
cleanup. Optional XML root parsing distinguishes empty/whitespace and complete
rootless ABX from truncated ABX. A real child process exits during its first
partial write; a new recovery owner cleans the partial main, claims the empty
reserve and completes a write that reopens successfully. Ten disposable
regular-file recovery cases agree with actual original ResilientAtomicFile and
Xml parsing in the ART oracle (24.02s). Its first-boot flag uses the pinned
Settings control-flow rule; that file-only matrix does not exercise original
Settings.readSettingsLPw. A separate version-owner oracle now directly calls
original Settings.readSettingsLPw on 28 disposable text/ABX cases (24.02s):
required-field failure retains earlier SDK assignments and existing DB/fingerprint
fields, a newly referenced volume exists before its first failing attribute,
legacy defaulted getters tolerate malformed values, nested attribute-only tags
remain visible, and unknown subtrees are skipped. First-boot results and remaining
main/reserve files agree. The fixtures supply a valid empty reserve after failures;
absent-file forceCurrent and complete package/global recovery are not covered.
Native version events mutate the existing volume owner in place, and the normal
whole-document reader uses the same owner for modern and legacy version records.
The recovery callback preserves frontend mutations before failure. A native incremental
XML event reader now exposes completed starts/attributes and ends before later
errors and lets the owner stop at the outer root end (#914). It follows original
text/ABX EOF behavior and text coalescing; required-root whole-document readers
remain strict. Actual original Xml event traces match 234 cases (text and ABX
at every truncation boundary, attributes/depth, text/CDATA/comments, malformed
input and outer-root stop), in the full original ART oracle (24.02s). A native permission-container owner now applies each completed item start before
skipping its subtree, retains prior definitions after later XML errors and merges
repeated containers by name. The whole-document reader shares that item owner.
Actual original Settings.readSettingsLPw agrees on 159 additional permission
cases (text/ABX, every ABX byte truncation boundary, duplicate/repeated definitions,
unknown/nested subtree skips and reserve retry), including first-boot flags and
remaining files. These cases use the incremental version/permission frontend and
preserve applied permissions across failRead retry. Native legacy permissions now carry immutable manifest/config/dynamic owner types
and configured UID/GIDs. A repeated XML definition updates protection while
retaining a configured owner's package/type/UID/GIDs; only incoming dynamic XML
changes its icon/label. An additional 167 original Settings cases seed configured
permission/tree objects and check exact Java object retention, native UID/GIDs,
owner types, metadata and failed-read/reserve-retry behavior. Actual original ART
passes all 411 signature/permission/keyset-owner cases (85 default, 159 incremental
permission and 167 configured-owner cases). Bootstrap delivery of configured
owners, nullable configured PermissionInfo identities and complete permission
writer integration remain #917; this fixture supplies explicit nonnull identities. An incremental SignatureReader now owns one read attempt's shared certificate
table separately from its signing targets. Completed cert starts append table
entries/flags before subtree skip; XML failures retain table effects and the prior
signing target, while completed reads publish the built result. It returns current
certificate flags for its caller. Invalid DER clears the signing target after
table mutations. Direct original PackageSignatures comparisons match 2,544 cases:
all ABX byte truncation boundaries, malformed text/default counts, certificate
append/clone flags, repeated/nested histories, invalid DER and a following signature
read sharing the same table. This is a within-attempt signature-owner comparison,
not Settings failRead file retry (each new file attempt needs a fresh table).
The normal AST importer now shares the signing builder with SignatureReader;
Native Settings.read_package now registers active package headers before consuming
their body with Package.read_children. One PackageReadAttempt owns certificates,
keyset references, pending shared-UID packages and deferred first-install times;
retry creates a fresh attempt without erasing registered package/UID owners.
Same-name/same-UID reads retain construction fields and accumulated children while
updating metadata; different-ID duplicates and occupied UID slots are explicit
rejection outcomes. Shared-UID packages enter pending before their body with appId zero and a
separate sharedUserAppId, without registering a separate slot. Loading progress remains monotonic; page-size flags
merge on the registered target, so an invalid mode retains preceding header/UID
effects. First-install timestamps publish only after the body completes.
The body connects the shared SignatureReader/keyset table and delegates legacy
permission/domain children to their owners; external errors propagate without
rollback. Library/split changes precede subtree skips, keyset changes leave nested
entries visible, and MIME groups publish only after their container completes.
Actual original Settings.readSettingsLPw agrees on 866 text/ABX package cases,
including post-header truncations, accumulated children, retained path/flags/domain
ID, updated version, monotonic loading, merged/invalid page modes and partial
effects across empty-reserve retry. Native units additionally check UID rejection,
pending-before-failure and deferred first-install timestamps. Native
Settings.read_shared_user reserves its group slot before signatures/legacy
permission events, retains existing same-ID group flags and reports conflicting
name/UID records. PackageReadAttempt.resolve_pending processes the surviving
attempt in order: missing/non-group slots reject, valid groups publish a package
with the group's appId/sharedUserAppId. The binding callback receives the UID owner
and displaced package so it can preserve prior objects and update group/user
state; errors propagate with pending records retained. A native unit retains the
previous non-shared UID object before replacing its package-map entry. Actual
original Settings.readLPw agrees on package/group inventory projections for 238
additional text/ABX cases (registration order, collisions, same-ID flag retention,
truncation and empty-reserve retry). These use no users and exclude group
membership/aggregate flags, legacy permission and user-binding side effects.
Package, body and shared-UID reader callbacks now return a shared typed ReadError.
Exclusive recovery's recover_with_owner sends File failures through failRead
cleanup/retry, while Owner failures emit OwnerFailed and return without deleting
the selected input or retrying. An actual package-reader owner failure test retains
its registered package, UID slot and earlier version mutation for main and backup
selection. Backup openRead cleanup of unused main/reserve still precedes frontend
execution, as in the original. A separate File-error test removes corrupted main
and selects reserve. The string-error recover entry remains for file-only parsers;
native callbacks use the typed entry. Full error-source classification in the
remaining native frontend owners is still required (#914/#912).
