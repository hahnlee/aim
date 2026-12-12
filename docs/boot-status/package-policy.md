# SELinux labels, usage and scan policy

[Boot status](../boot-status.md) · [PackageManager evidence](packages.md)

The native seInfo policy owner now reads the original platform and optional
system_ext/product/vendor/odm MAC permission files, validates signer stanzas and
matches current or rotated collected certificates with package-specific rules
before global rules. Label composition preserves privilege/target SDK/partition
suffixes and partition precedence. Compatibility decisions and a nonempty
shared UID's boot-fixed target SDK are explicit caller inputs, not inferred
from missing metadata. Ordering now follows the full pinned Java TimSort
comparison sequence, including run-stack collapse, low/high merges and adaptive
galloping. Duplicate detection occurs on compared pairs, matching the original
rather than rejecting every repeated selector pair. The prior 32-rule limit is
removed; large policy sets preserve specificity and acceptance. All 353 regular
units pass (3.13s), with the input-dependent TimSort oracle separately executed:
it passes (12.59s), comparing exact sorted indices and every comparator pair for
128 original-libcore inputs of 0–4096 elements, using binary policy keys and
17-way keys. Shared fixture cleanup confirms owned process/mount release. The
native TimSort port retains GPLv2 with the Classpath exception and its upstream
notices/provenance; independent native code remains under its existing terms.
The pinned image's seven rules load successfully, including its repeated
platform/vendor global selector; no partial policy is published on errors. The 572-parcel original-runtime oracle
passes (19.59s), comparing policy load success and assignments for actual
native-collected framework/GSF objects with original SELinuxMMAC. Oracle classes
link against the original image (2.94s); device-services remains fresh. The
original utility's static-only compile declaration is fixture-local, and every
actual fixture reference is checked against the image before boot. This policy
has a native boot-assignment phase but has not populated Java PackageState
replicas. Native shared
UID ownership now retains the original seInfo target SDK lifetime: initial
CUR_DEVELOPMENT, first parsed-member admission, boot minimum over actual active
code, and no recomputation on runtime additions/removals. An explicit boot
finalization rejects pending scan metadata before mutation; saved-only settings
and disabled code cannot substitute for active parsed packages. Captures retain
their own SDK values. All 355 regular units pass (3.12s); an original
SharedUserSetting oracle verifies admission, boot, removal, empty-group reuse
and reboot behavior (25.52s with the snapshot/usage oracles). The actual first
system scan verifies every group's active-code minimum (42.66s), and
device-services builds with the original API declarations (14.6s). Full boot
orchestration must call finalization after data selection as well as system
scanning. The synchronous package bootstrap bridge now exposes non-shared
seInfo target-SDK decisions as appended AIDL method 4. It reconstructs original
parsed code from the native cache, generates original ApplicationInfo without
state, and asks original PlatformCompat for latest/R changes in original order;
shared UID callers retain their own boot-fixed SDK. The native client reports
cache encoding, transport and original-owner failures separately. Its driver
test verifies cache framing, the returned SDK and owner-denial propagation
(0.03s); all 355 regular units pass (3.12s), all oracle references link (2.86s),
and device-services passes production image API checking (13.8s). This new
method has not been called by actual SystemServer bootstrap, nor compared with
live original compatibility decisions. Native `assign_seinfo_at_boot` now
finalizes shared SDKs on a detached candidate and composes every loaded active
package's label from its collected signing, original setting privilege and
partition flags, and either the shared SDK or an explicit compatibility-owner
result. All queries complete before changing SDKs or labels. Absent assignments
return an explicit unfinished-phase error; only the caller's explicit unread
policy uses the original default label. Assignments retain their input graph;
changed code, UID membership or setting flags reject reads/publication until
the owning phase resolves them. Old captures retain their labels after a new
version is published. All 356 units pass (3.10s), checking failure atomicity,
shared compatibility precedence, partition precedence, missing assignments,
stale-input rejection and capture isolation. The original SharedUserSetting
oracle also verifies boot label agreement and the lower-SDK adjustment
(15.64s with snapshot/usage oracles). These are boot assignments only:
live compatibility invocation and complete boot orchestration remain
#838/#836/#798. Captures without this phase
remain incomplete C state. The private snapshot AIDL now appends method 7 for
the captured version/name and nullable base/override fields. Its private payload
format is migrated on the C branch together with the Java decoder.
Missing assignments return an explicit exception, unknown active code returns
null, and null names/trailing arguments are rejected. The native Binder unit
checks old-label retention after newer publication and envelope framing. Java
PackageSeInfoState is immutable; the lease validates version/name/trailing data
before caching, and closed leases reject reads. PackageObjects restores a
shared boot label through original setOverrideSeInfo (retaining the base) and
an ordinary label through original setSeInfo, after name/version validation.
Its complete restoreSeInfo requires an assigned base and restores both fields,
including an explicit null override to clear old state; a missing base or
wrong name/version fails before changing either original field.
All 356 units pass (3.72s), and the 572-parcel original-runtime oracle passes
(20.14s), including exact native/Java bytes, generated Proxy/Stub framing,
owner-error retry, invalid envelope/version/name rejection, lease identity,
original base/override/effective getters and rejected restoration isolation.
That oracle uses explicit target SDK 36 for its compatibility input; it does
not prove live PlatformCompat decisions. All oracle references link (3.17s),
and device-services builds with checked original setters/getters (14.7s).
These remain separate native-driver and controlled original-Java endpoint
tests. Native seInfo state now separates nullable base and override fields.
The per-scan assignment API copies a retained transient state's override while
recomputing its base, or explicitly starts fresh transient state for a new
setting/initial disk restore. It does not run the shared boot SDK minimum or
relabel other members. UID ownership changes cannot masquerade as a retained
state. Group privilege/SDK changes alone do not invalidate an old package's
owned labels; code, package flags and membership still require the owning scan
phase. Compatibility failure retains previous state. Boot finalization preserves
an already assigned base and sets shared overrides. A boot-only override's
missing base remains explicit. Transport retains both transient fields;
effective selection uses a nonempty override before the base, as the original
does. The original replica oracle verifies restoring complete fields, clearing
a stale override, rejecting an incomplete base without mutation, and preserving
both fields on rejected name/version restoration. The fixture scans establish
base assignments before boot overrides, using explicit compatibility target
SDK 36; this still does not prove live compatibility decisions. Final oracle
linkage passes (3.29s).
All 356 units pass (3.14s), including runtime lower-SDK update, retained override,
fresh replacement, subsequent boot minimum, owner-error atomicity and captured
value isolation. Original PackageSetting copy/base/override/effective getter
behavior passes in the shared-UID runtime oracle (14.83s with snapshot/usage
oracles). The accepted scan completion now requires explicit seInfo policy and
compatibility owners and assigns the base before publishing loaded code. System,
saved and data-image inputs propagate these owners. Retained UID/shared ownership
preserves the transient override; fresh/disk-restored settings start without it.
A previously loaded object missing its assignment rejects completion instead of
being treated as fresh state. Only the target must have finished metadata during
an individual scan; capture and boot finalization still reject any pending scans.
The actual original-image first-system scan passes (43.91s), including a
nonshared retained re-scan whose compatibility query fails exactly once and
leaves all owner state unchanged, plus complete base assignments for loaded code.
The original runtime round-trip passes (15.67s), comparing all 288 discovered
cache entries and enriched variants plus two native scan objects (578 parcels).
Boot-generated cache counts no longer impose a stale 285-entry assumption;
framework/GSF coverage and exact returned count/decoded-field checks remain (#839).
The parcel fixture now obtains base labels from the real scan completion, using
its explicit compatibility target SDK 36, before shared boot overrides. Native
Bridge implements the scan compatibility interface and rejects trailing SDK
reply data. The protocol test checks this owner adapter and malformed responses.
All 356 regular native units pass (3.14s). The disposable original-PMS saved
scan passes (374.26s): all 243 active APKs and three disabled factories retain
their accepted code; every active scan owns an assigned base without premature
boot overrides, and the captured version preserves those fields. Saved system,
data update and first-system selection paths complete; owned processes/mounts
are cleaned. All integration targets compile.
These fixtures use controlled compatibility inputs and do not prove live
PlatformCompat decisions. Actual native boot orchestration, bootstrap export and
complete Java PackageState replica construction remain unwired
(#838/#836/#798).
The write/scan signature adapter now reads the parser's declared base and
split APK paths rather than discovering files by a `base.apk` name. An
original signed GSF APK verifies through nonstandard base/split guest
paths, retaining v3 and its two-certificate lineage; null and unreadable
split paths fail explicitly (#801). `scan::Inputs` now reads persisted
active and disabled-system APK locations with native parsing and full
signature verification, retaining SPKI keys. The signature adapter now
also serializes those keys for query parcels: RSA, EC and DSA streams
match the original runtime byte for byte and deserialize successfully
there (#738). The explicit runtime integration test checks six generated
keys, ArraySet hash ordering and duplicate keys, then compares the entire
native GSF SigningInfo parcel against an actual original-PMS
`getPackageInfo(GET_SIGNING_CERTIFICATES)` reply, including its rotation
lineage. Java API linkage verification also passes. Parse flags follow
the physical partition, rather
than an updated system package's saved system flag. On a disposable
original-PMS boot (2026-10-02, boot completed), all 243 active APK packages
and five disabled system packages parsed and verified. Every active
package's verified certificate, scheme version and lineage matched the
original persisted settings; disabled originals do not persist their
signatures. Settings launched successfully (warm, 90 ms). An explicitly
run original-image integration
test checks active/disabled GSF records, nonstandard APK paths, v3 lineage,
SPKI retention, input immutability and code disappearing between parsing
and verification. All 181 package
unit tests run with their inputs present and pass. These are scan inputs,
not reconciled package snapshots; APEX verification belongs to apexd,
and complete image/data version selection and publication remain
unimplemented (#702). This does not activate the native scan.
`scan::Image` supplies the first-boot image inputs without settings:
overlay directories in reverse partition order, the framework, then each
partition's priv-app/app directories and active APEX directories in the
owner's reported order. Records retain the partition, privilege and
factory/changed APEX origin; duplicate package names are preserved for
reconciliation. An APK inside an APEX retains its origin partition and
PARSE_APK_IN_APEX without being classified as the APEX package itself (#880).
Only explicit APEX-package scan policy sets that classification. A regression
checks both setting and clearing it; the original ART PackageImpl/applyPolicy
oracle confirms the same distinction (28.56s). The 432 native unit tests pass
(3.82s; one integration test ignored and not run by that command). Unsupported parser behavior and signature failures abort
the candidate; invalid directory candidates retain their rejection reason,
and a missing framework package fails. On a disposable original-PMS boot
(2026-10-02, boot completed), all 243 image APK candidates parsed and
verified. Their distinct manifest names matched all 243 system packages
from `pm list packages -s -f --match-libraries`, and every non-updated
system APK path matched; five updated packages run from data. Five
directories without APKs were reported as rejected. Settings launched
successfully (warm, 126 ms). Explicit image-input integration tests check
ordering, duplicate names, verified original APKs, stage filtering,
rejection retention and absent/empty framework failure.
`SystemImageScan::first_boot` now consumes that physical image order through
native scan ownership: shared-UID privilege and manifest/library policy,
constructor library/MIME/domain inputs, UID/signing reconciliation, bundled ABI,
page policy, actual code time and final application flags. Native APEX registration
now supplies its Settings and loaded code from verified original containers (#888);
its notification owner must succeed before invoking the deferred APK directory
loader (#892). Containers retain
INVALID_UID and reserve no APK slots. The
original platform is available to policy only after its scan completes. Required
framework booleans resolve through the image's static overlays and reject missing
or non-boolean resources. SystemConfig now reads initial-package-state exemptions
with the original partition-independent and Boolean.parseBoolean semantics;
initial stopped state requires an enabled/exported launcher-category activity
and excludes the platform, APEX containers and static overlays (#813). The APEX
exclusion now applies even when a container declares a launcher activity;
the focused host predicate test passes (2026-10-28; no guest boot rerun).
APKs within APEXes retain ordinary APK stopped-state policy. User/clock/domain inputs
remain supplied by their owners, not guessed from a package feed.
A disposable original-PMS comparison (2026-10-03) matches the boot-classpath
policy, image stopped-state boolean and complete initial exception set. With no
saved APK settings, the native phase completes all 243 image system APKs in
physical order and preserves the five no-APK directory rejections. Final public/
private flags, version, target SDK, file time, update hash and current signing
certificates match all 240 original packages at unchanged code paths. The saved
scan still matches 243 active/3 disabled packages, 16 groups and 23 libraries;
the whole comparison passes (376.52s), with unchanged disposable disk state and
owned process/mount cleanup. A separate original-APK fixture passes (22.28s),
including reserved APEX UID preservation, invalid seed rejection, domain-owner
failure, missing framework/image policy and unavailable pre-platform privilege
policy. `SigningScan::scan_existing` also stages retained-UID reconciliation
through all metadata gates before committing the scan owner. The fixture
checks whole-owner rollback on an actual code-time read failure, then successful
domain-setting replacement with unchanged UID, users, libraries and shared
membership. Files copied before rejection still require install-owner cleanup;
this transaction does not select image/data versions or persist settings.
`scan_disabled_system` refreshes a retained factory setting through native
ABI/page/time/application metadata without active signer reconciliation, library
registration or shared-UID admission. It uses the original factory scan's -1
clock and saved updated-system state, and preserves saved signatures. In a
fixture with original signed framework/GSF code and synthetic updated-data
settings, read failure preserves the whole owner, and successful cold refresh
changes the disabled setting and its own users. `scan_updated_system` follows that refresh with
the original changed-path and strictly-newer-version/shared-UID source decision.
SystemConfig reads require-strict-signature without a partition gate and ignores
only empty package names. Configured factory signatures refresh from verified
code only when data is selected; the fixture checks higher/equal/lower data
versions, unchanged paths, stale factory certificates and their effect on the
later native data authorization gate. A restore outcome requires cleanup,
enabling the factory setting and active scanning; it does not change the active
package. This is not yet an original disabled-scan oracle or complete boot
selection integration. The disposable comparison also matches the complete
strict-signature configuration against original SystemConfig and selects the
original data source for WebView, Chrome and versioned Trichrome, preserving all
active settings, identities and libraries. It passes raw Image code to identity
selection, rather than already renamed saved Record input. The scan owner now
initializes restored disabled user states independently, as the original XML
reader does. Cold factory scans use their own empty state and -1 clock, producing
first-install/update time -1 without changing active restrictions. A live copy
requires a matching completed factory and retains aliases to its existing users;
successful active scans update those aliases, while later user insertions or
removed/recreated states are not shared. The original PackageSetting constructor
and shallow-copy APIs confirm default time 0 and shared changes (123 to 456);
the native original-APK fixture checks retained live times, alias updates, cold
isolation, stale copy rejection and rollback. The native settings owner now ports enableSystemPackageLPw: same-UID active
settings retain code path, domain ID, signers, user restrictions and unselected
fields, while factory ABI/version/library/MIME/install metadata is copied. A
fresh setting reserves the exact UID with constructor defaults and a new
domain ID. Duplicate active IDs or occupied slots retain the first owner and
still remove the disabled setting, matching addPackageLPw failure semantics.
Public flags are preserved at this phase; the later active scan computes the
updated-system flag. Complete disable transitions, user mutation integration
and native reboot/template proof remain #815/#702/#798.
New-system scan entry points now remove a stale disabled factory setting when
its active data setting is absent, before UID/signature/metadata preparation.
Its users are removed too, while the shared UID survives until normal pruning.
Like the original initial scan, that recovery remains committed if the new scan
fails. The original-APK fixture verifies failed-scan cleanup followed by a
successful fresh scan at the retained shared UID, with the updated-system bit
clear. Active settings and eligible original-name adoption prevent stale
removal; new-package allocation rejects an eligible adoption until the caller
uses its existing-setting path (#804). Data locations reject without mutation.
The resource owner now serializes ordinary /data/app cleanup: directories use
generated IInstalld.rmPackageDir calls, including a random ~~ parent and its
matching parser cache entries; monolithic files are removed from the checked
writable data root. It rejects traversal, symlinks, escaped cache roots and
unimplemented incremental storage before deletion. Directory failures retain
pending cleanup for retry after the child disappears. Factory restoration
checks both selected factory and active settings before deletion, and enables
the factory setting only after cleanup succeeds. The original signed
framework/GSF fixture actually deletes a disposable monolithic update and
completes the active factory rescan, preserving UID/users and clearing the
updated-system bit. Stale selection and incremental errors preserve code and
settings. `complete_updated_system_boot` now consumes that selection and raw
image code, checks active/factory snapshots and identity/path/version/signers,
then either retains data without an active image candidate or runs cleanup,
domain-ID allocation, setting enable, fresh non-update manifest/library policy
and complete active metadata scanning. ABI inputs reference the newly enabled
setting rather than the stale data candidate. The fixture also checks that
retaining data allocates no domain ID, incremental rejection allocates none,
mismatched raw code rejects before deletion, and post-cleanup scan failure
retains deletion/enabled settings without committing candidate metadata. The system-image loop is now shared by first boot and restored settings.
scan_saved_system_image retains a mutable caller-owned scan, handles existing
system packages and eligible original-name adoption, routes updated factories
through source completion, and returns retained factory records plus their raw verified code for data
scanning/fallback. Missing-data factory settings are removed before
policy/metadata preparation. Initial scans reject already admitted package
identities (#820): a rejected system duplicate keeps the earlier package and
leaves image code untouched. The compressed-sibling fixture now verifies that
its first accepted stub/ABI state survives the later duplicate's rejection,
rather than claiming the original admits both. The disabled-factory request
retains the original null-oldPkg semantics. The original-APK fixture also checks
repeated boot with preserved settings/users, data version retention, actual
factory restoration, missing-data recovery and non-system promotion rejection.
The whole original saved-image comparison completes 240 active system APKs
and retains the three original data updates, preserving UID/path/version/users
and the retained active records. Its resource owner is idle for those retained
data selections; the separate fixture proves actual recovery deletion. This
validates the saved system phase, not complete native boot. Native DataImage now
collects /data/app and explicitly supplied mounted private-volume app roots,
filters installation stages, descends single-child containers with the native
parser and verifies signatures. Data origins carry no system parse/policy flags;
accepted code locations use the parsed inner path. DataCode also retains the
outer scan path for accepted candidates; rejected inputs retain that path too
(#818). Invalid volume names, duplicate volumes and
unmapped/unreadable directories reject explicitly. Missing directories are
empty inventories. Parser descent propagates directory-entry errors and rejects
lossy guest path conversion (#817). All nine original-APK scan-input tests pass
(6.21s), including unchanged signed GSF code in data and private-volume fixtures,
container descent, stage filtering, parse rejection without deletion, missing
roots and directory failures. The 301 units pass (3.04s); the final APEX-origin
validation passes both focused image tests. A non-UTF8 filesystem fixture could
not be created because host APFS rejects that name; no such runtime test is
claimed. scan_known_data now admits an existing data APK through canonical physical
location and known-setting/path checks, with InitAppsHelper's explicit
expectingBetter exception. It inherits system/partition privileges from the
current refreshed factory record, rejects mismatched factory metadata and
combines manifest/library policy, signer/UID reconciliation and complete scan
metadata. ABI saved-setting/system/update inputs are rebound to current
ownership. Unknown candidates, unexpected paths, wrong signers and stale
factory records leave candidate settings unchanged. The unchanged signed APK
fixture passes (41.45s), including the expectingBetter path exception and
ordinary data scans without system/update flags; all 301 units pass (3.04s).
The full disposable original-PMS comparison (374.43s) now completes the saved
system phase's 240 APKs and all three selected data updates (WebView, Chrome and
TrichromeLibrary) through physical DataImage inventory and scan_data_image.
UID, code path, long version, public/private flags, actual code file time and
user states match the original for the three data candidates; no copies,
rejections or factory recovery are needed in this unchanged-image case. The
same run verifies 243 first-system APKs, 16 shared UID groups and 23 libraries.
The owned data/image are cleaned after the run. This does not register native
PMS or exercise native cleanup against the original installd. scan_data_candidate now removes actual code at
the preserved scan path after known-path, manifest validation, authorization or
ABI-selection rejection. Other failures stop without deletion. Stale factory,
missing user ownership, policy inputs and domain-ID failures are fatal (#819).
The APK adapter retains typed input failures separately from verifier rejection;
a missing base/split read mapping therefore aborts inventory rather than
returning a deletable rejection. The signed-APK fixture verifies actual
monolithic disposable cleanup, incremental cleanup failure/retry, preservation
on user/domain/factory failures and successful candidate completion. Parse and
signature rejections have a separate cleanup boundary; the Binder filesystem
endpoint test verifies fatal parent failure, retained pending cleanup and
parent-only retry. scan_data_image now iterates data admission/cleanup and recovers retained
factories missing from the admitted package set. It derives expectingBetter
names from retained factories, merging explicit owner entries (#821). Fallback
validates raw factory identity/path/version/signers and the current disabled
setting, enables it, and reuses fresh non-update manifest/library and complete
active metadata scanning. It makes no extra data-code deletion. Earlier accepted
packages and resource effects survive a later failure. The signed-APK fixture
proves accepted updates, changed-path admission with UID/users preserved,
missing inventory recovery, wrong-identity deletion followed by recovery,
duplicate data deletion preserving the first accepted package, and preservation
of earlier admission on a later policy-owner failure. Surviving data updates
whose system factory disappeared now follow cleanupDisabledPackageSettings:
initial admission inherits the restored disabled setting, then that setting is
removed and the loaded scan/declarations are withdrawn before a fresh ordinary
data rescan. UID, code path and user state are retained; system/update and
partition flags are recomputed, with the original shared-UID privilege exception
still applied. A failed rescan preserves disabled-setting removal and withdrawal.
The signed fixture verifies demotion and this failure order. An absent update
removes the disabled entry and now reaches actual per-user installd.destroyAppData
requests for CE/DE/external storage, using saved CE inodes (default zero for a
user without a state). The boot owner must supply the complete resolved user
inventory and saved inode state before deletion starts. Installer failure stops
the scan and preserves earlier user deletions. After successful storage deletion
the scan clears active/restored domain state (retaining legacy migration state),
then retires the package's signing/alias keyset references. Shared sets and public
keys remain until their last owner disappears; upgrade aliases add no separate
references and last-issued IDs never rewind (#823). KeySetData now restores
KEYSET_UNASSIGNED=-1, including the original unversioned-settings reset. A keyset
owner failure leaves the earlier domain removal in place. Boot removal clears
implicit visibility and persisted preferred choices, posts keystore cleanup,
removes setting/UID membership, reconciles modern permissions through the app host
owner, then converts eligible shared UIDs and removes renamed-package mappings,
with pre-ready home updates skipped and posted preferred-change broadcasts
delivered by the app host's boot-completion owner (#798/#822).
Between keyset retirement and visibility cleanup, the scan removes
the deleted provider from native update-ownership denylist relations, preserving
other providers for overlapping targets. Repeated additions accumulate, matching
UpdateOwnershipHelper; empty additions do not withdraw old contributions. Accepted
metadata queues eligible system/update providers by the pinned property and
INSTALL_PACKAGES/INSTALL_PACKAGE_UPDATES declaration. The queue retains commit
order and repeated provider posts, capturing each post's parsed package rather
than looking it up after later scans. complete_next_apk_read consumes only the
captured head; out-of-order reads are rejected before resource access, and
failed reads keep that head and all later posts intact. A completed empty read
retires one post without withdrawing prior contributions. The compiled resource
oracle now posts all reads through the actual original HandlerThread before
releasing its queue, verifying FIFO output and worker shutdown (16.19s); native
fixtures retain both repeated provider posts and their accumulating contents.
The added compile-only HandlerThread API passes image linkage (13.6s).
Pending provider reads make
denylisted/provider queries fail explicitly until the resource owner supplies
validated contents. The original UpdateOwnershipHelper oracle
compares seven add/overlap/accumulate/empty/remove/repeated-remove/last-remove
transitions with the native owner: denied-target and provider/null queries match.
The scan's native setting owner now implements removePackageAndAppIdLPw's
setting/UID stage (#822): it rejects removal while code is still loaded or UID
ownership disagrees, then removes the active setting and installer status.
Independent UIDs are released; shared members are removed with their flag
recomputation, and the shared group/UID survives any active or disabled factory
member. Unrelated UID owners and disabled settings remain intact. Installer names
are restored from installer/initiator/originator roles, excluding update-owner-only
references. Removing a registered installer clears remaining active packages'
installer/originator/update-owner references and attribution, retaining the
initiator name/signatures with its uninstalled flag and marking installer
orphans. Original Settings compares independent/shared/disabled-reserved UID
removal, repeated missing removal and installer source effects (19.35s). All 338
units pass (3.10s), and image API linkage passes (13.1s). The native store now
persists that completed setting removal and its installer-source effects, rejecting
unrelated metadata changes before writing. A last shared-UID group is removed
only without an active or disabled factory member; unknown XML stays intact.
Certificate references are materialized before deleting their defining owner,
including retained packages, past signers and install-initiator signatures.
The writer accepts both restored and retained live installer-registry history
without permitting reassignment. User restriction entries have a separate
resilient removal commit after global settings commit; other users, future XML,
permissions and preferred choices remain with their respective owners.
Unit tests cover reopening, reserve copies, shared UID reservation, external
writer rejection and unrelated-state rejection. Original PackageSignatures
reads native-written current/past/initiator certificates in the combined fixture
(19.35s). All 338 service units pass (3.10s). This verifies saved-setting deletion
and original signature parsing, not a full native uninstall or original-PMS
reboot after deletion; full package-list/permission integration and graph
publication remain #798/#822. Store.commit_package_list now writes the final
loaded non-APEX inventory supplied by the graph owner, with all active-user
GIDs supplied by the permission owner. It validates setting UID/version and
unique whitespace-free row fields, preserving GID order and duplicates.
PACKAGE_INFO_GID comes from the original image's Process constant. The journal
writer refuses an external writer, recovers a temporary-only old list before
replacement, fsyncs the new file with guest uid/gid and 0640 metadata, atomically
renames it and reports/cleans failures. Partial and first-write failures preserve
the old or empty-placeholder main file and support retry. Original JournaledFile
reads, rolls back and commits native-formatted rows in the combined fixture;
this is journal/format evidence, not native libpackagelistparser coverage or
proof of complete permission-GID generation. The compiled SystemServer bridge
now exposes the original PermissionManagerServiceInternal/LegacyPermissionDataProvider
getGidsForUid call for system-UID clients, rejecting negative UIDs and an absent
owner. The native GID client validates supplied active-user IDs, queries
full UIDs in supplied order and preserves every returned GID, including repeats.
Null/negative replies and owner/transport failures are explicit errors. The store
can resolve all rows through this client before a package-list write; any failed
query leaves the old file/state intact and never returns a partial inventory.
The three Binder resource-client tests independently encode UID/int-array wire
fields and cover invalid inputs, user order, duplicates, empty legitimate replies,
owner failure and final file persistence. New image API linkage passes (13.0s).
This is native transport and compile/link evidence: an actual DeviceServices
GID transaction in a booted image and early facade bridge exposure are not yet
verified (#798/#808/#822). The scan/store also remove only a
renamed-package real-name key, preserving mappings whose values name the same
old package, after permission uninstall/shared-UID conversion. Named, absent,
null and repeated map removals match original Settings; disk reopening preserves
the native change and unrelated XML. All 338 units pass (3.10s), the combined
original fixture passes (19.35s), and new image APIs link (14.0s). All eight Java-oracle DEX
build paths now check references against the original boot classpath and the
client's explicit services.jar before starting a guest (#830). A separate
all-oracle compilation/linkage test passes (2.83s), and a JDK API regression
accepts original readAllBytes but rejects unavailable readString(Path) without
launching the runtime (1.96s). All six original-runtime fixture paths pass through
preflight: combined manifest/keyset/removal/keystore (19.31s), UID allocation
(148.77s), new settings (83.96s), public keys/signing (15.12s), resource XML
(16.94s), and saved package scan (379.44s). Their owned process/mount cleanup
checks pass. The failed oracle previously exposed original crash
reporting's Binder EBADF, still unresolved (#831).
Native ComputerEngine-style visibility handles a sandbox's client before
code, installed/archived and instant-app checks (#940), as the pinned original
does. The target UID must match the sandbox's client UID in the requested user;
a missing target is filtered. The original feed also captures PMS's selected
SDK sandbox package through its pinned IPackageManager API (#941), with a
singleton nullable record. Query snapshots distinguish an uncaptured owner from
an original null selection; sandbox same-app checks compare the selected name
without requiring a parsed package or per-user inventory. Missing owners return
an explicit unsupported error. Ordinary same-app checks retain parsed package
and app-ID ownership. Malformed or foreign-key records reject publication;
replacement/removal does not change older snapshots. Non-client sandbox targets
now follow the original uninstall/archived and selected-package same-app checks,
then AppsFilter's force-queryable and ordinary implicit grants (#942). Retained
grants alone do not expose targets to sandboxes; full UID direction and user
scope remain enforced. Missing selected owners and instant-app visibility still
return explicit unsupported errors.
Release units pass 470 cases (0.46s). A real original-PMS Binder client runs under
the corresponding sandbox UID, checks its actual Process.myUid, retrieves the
original GSF client ApplicationInfo and PackageInfo with the saved client UID,
and sees null for a missing package. It exports the production SDK-owner capture
and checks it against original PMS's selection; native decoding and same-app
checks use that actual name. The same original sandbox client retrieves the
selected SDK package's ApplicationInfo/PackageInfo and android ApplicationInfo;
the native visibility predicate admits those targets using the captured name and
saved selected app ID. The full original ART Parcel test passes (38.46s). The
image and original-PMS template build passes (63.5s; nine rebuilt, 33 fresh);
subsequent native visibility changes rebuild all three host owners successfully
(15.2s; 39 other nodes fresh).
This owner feed is not the native boot scan producer. Native filtered replica
callbacks and the native package activation gates remain #836/#798/#724.
