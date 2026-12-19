# AppsFilter, visibility and installed state

[Boot status](../boot-status.md) · [PackageManager evidence](packages.md)

Native query snapshots now own AppsFilter's ordinary and update-retained
interaction grants (#724). Full recipient/visible UIDs preserve direction and
user scope; duplicate grants and self-grants follow original return values.
Ordinary queries use both classes, while SDK sandboxes use ordinary grants only.
Package removal clears both directions in both classes for every resolved user,
including shared app IDs. Replacement retains the retained class and preserves
ordinary grants only when requested. Snapshot clones retain their prior grants.
The original AppsFilterImpl grant oracle, with its own original mutable
ApplicationSharedMemory for cache invalidation, passes in the combined fixture
(19.35s). All 338 units pass (3.10s), and added image APIs link (13.1s).
ActivityManager/WindowManager producers and boot removal/query publication are
not connected to this owner yet (#724/#822).
The native keystore cleanup owner captures full per-user UIDs when requests
are posted and preserves FIFO order, repeated posts and a failed head for retry
(#822). It calls the original android.security.maintenance service with generated
clearNamespace transactions and the image's Domain.APP constant. Pinned AIDL
enums now resolve through package/import scope to their primitive int/long
backing, preserving array shape and rejecting unsupported backing types (#829);
the generator recipe was advanced to regenerate the bindings. The Binder
transport fixture independently checks primitive wire fields, captured user
scope, unrelated keys and retry order (two resource-client tests pass). The
original maintenance wrapper acknowledges empty namespaces 19001 and 1019001
with success in the disposable combined fixture (19.35s), after checking no
package owns app ID 19001 and user 10 has no saved state. This does not prove
existing-key deletion; the native queue has no boot deletion executor yet
(#822). All 31 build-generator tests pass, all 338 service units pass (3.10s),
and compile-only image API linkage passes (13.1s).
The native settings store now clears one user's saved preferred activities under
Settings.clearPackagePreferredActivities rules (#822): a named package removes
only always choices, while a null package clears all valid choices. Last choices,
other packages' candidate sets, persistent policy choices, cross-profile filters
and unrelated XML remain intact. Writes use resilient ABX and reject an external
writer; reopening preserves the result and other users remain unchanged. The
native owner also clears all restored preferred resolvers in ascending user
order and returns the original changed-user inventory. The pinned Settings
method carries its removal list between users: after its first removal, later
existing resolvers are reported changed even if no choice was removed there.
Empty or invalid-only documents create no resolver; an emptied in-process
resolver remains known until reopening. The original Settings oracle verifies
named, repeated and null clearing for both one user and USER_ALL, including
this propagation and an absent empty resolver (combined fixture 19.35s).
The persistence failure test proves that earlier user writes remain committed,
a conflicting external writer is preserved, later users remain untouched and
the returned error identifies users requiring publication. All 338 service
units pass (3.10s). This owner is not yet connected to the boot removal
transaction; home updates and broadcasts remain with that integration (#822).
APK and cluster parsing now distinguish an absent resources.arsc from a present
entry failing archive reads (#826). Disposable code-only, bad-CRC and invalid
deflate inputs verify absence acceptance and explicit read-error rejection.
The original PackageParser2 accepts the fixture whose stored resource entry
claims 512 MiB + 1 for an eight-byte payload; native reading rejects it at its
existing entry bound. This classification difference remains tracked in #828.
The combined parser/keyset/update-owner fixture passes (17.89s), and its added
compile-only APIs pass image linkage (13.4s). The resource reader now follows
resource references/configuration to their selected asset table and consumes
binary XML start/end/text events. It retains raw text, uses Java isBlank and
ArraySet order, deduplicates entries and stops after the original's 501st distinct
entry. Compiled APK fixtures compare mixed content, whitespace, hash collisions,
resource aliases and truncation with the actual original
UpdateOwnershipHelper.readUpdateOwnerDenyList on disposable boot data; locale
selection and explicit missing/malformed-input errors are also checked natively.
SystemConfig now retains valid update-ownership package/installer declarations
without a partition gate, with last-valid declaration winning and raw whitespace
preserved. The fixture compares those policies with the actual original
SystemConfig reader (15.04s); its added compile-only API passes image linkage
(14.3s). A completed pending provider read records contributors and clears active
targets' saved update owners unless SystemConfig names an owner; disabled factory
records and unrelated install-source fields stay intact. Failed resource reads
preserve the pending provider and settings, and unqueued completions are rejected.
All 322 service units pass (3.10s). Queued providers now resolve their manifest
property directly through guest-owned base/all split APK files and the framework's
system assets. The original uses PackageImpl.toAppInfoWithoutState: app-state
resourceDirs, overlayPaths and sharedLibraryFiles are null on this path. The
native reader likewise does not import those state-derived inputs. It uses the
boot owner's full ResourcesManager resource configuration; resource-less splits
must still be readable ZIP archives and do not shift the chosen XML asset source.
The compiled split/config/code-only cluster matches the actual original helper
after an explicit original ResourcesManager language update (17.42s). A direct
original generateAppInfoWithoutState call also verifies null app-state assets
and both parsed split resource paths. Missing
APK sources, corrupt code-only splits and null split paths preserve pending
providers and settings. The new compile-only APIs pass image linkage (15.1s).
Store.commit_update_owner_clearings now persists completed opt-out effects on
retained active packages as resilient ABX, removing only the updateOwner
attribute. Assigning a new owner, changing disabled records or other metadata,
removing a package or another writer changing the document is rejected before
writes. Unknown XML, installer fields, UID/users and reserve copies are checked;
all 324 service units pass (3.06s). A disposable original-PMS install requests
com.android.shell as update owner and verifies it in the live package dump;
after native persistence clears it, original PMS reboots, reports no update owner
and retains installer/signing/keysets/shared UID state (18.44s). Executing pending
reads at the original asynchronous commit phase and publishing the changed
records remain #825. Contributor relations are distinct from saved
InstallSource.update_owner, and this is not a complete removal commit.
Store.commit_removed_boot_metadata writes just the completed
domain/keyset stage as resilient ABX, retaining UID/users, unrelated XML and
legacy domains; unit tests reopen the files and check reserve copies and failure
without writes. This is a component writer, not a complete deletion commit. Scan completion now registers verified signing public keys, reuses unchanged
sets and shared canonical RSA/EC/DSA keys, and allocates monotonic IDs. Restored
settings prune unreferenced sets with the original active-package reference
rules, retaining unrelated unused public keys. Defined-keyset ownership supports
alias replacement and upgrade references. Store.commit_key_sets persists this
owner for retained active packages as resilient ABX, preserving disabled settings,
UIDs, restrictions and unrelated XML. Reopen tests verify signer/alias IDs, shared
keys, reserve copies and rejection of unrelated state or counter regression. This
component writer does not commit new package metadata or publish the scan. A
disposable original-PMS reboot (19.29s) reads native-written registrations: the
test retires a singly-owned signing set, registers the same verified public keys
under a new monotonic ID, writes ABX, then verifies original PMS preserves every
package keyset and the complete global key/set/counter table. Package identities,
signatures and shared UIDs remain intact; Settings launches and owned processes/
mounts are cleaned. Declared-key Parcel DTOs now decode the pinned Conscrypt
RSA/EC and Bouncy Castle DSA serialization schemas to canonical SPKI before scan
registration. Exact descriptors/handles, integer fields and end markers are
validated; null names/keys, truncation, foreign schemas and trailing data reject
before owner mutation. The original-runtime public-key oracle (14.82s) verifies
native decoding of original RSA-1024/2048, EC-256/384/521 and DSA-1024 streams
against their SPKI bytes. Native XML keyset parsing now applies named-key reuse/
conflict checks, distinct key/set names, nested-tag rejection, omission of empty
or invalid sets and retained upgrade definitions. Nullable public-key names and
Android Base64.DEFAULT skipping/padding are modeled. Defined aliases/public-key
sets serialize in Java collection order and roundtrip through AndroidPackage.
A compiled disposable APK fixture (0.95s) verifies the real TypedArray path,
reused keys, alias/upgrade output, missing first values, name collisions and
invalid-key omission. A disposable original PackageParser2/KeySetManagerService oracle (17.89s)
compares eleven identical compiled APKs: key reuse, nullable public names,
conflicts, key/set name collisions, invalid keys, first-use errors, empty upgrade
sets, repeated set names, multiple keyset sections, Base64 skipped characters
and multiple public keys. Parse acceptance, alias/key iteration, canonical SPKI,
Java serialization bytes and upgrade output all match. Owned processes and mounts
are cleaned. Added compile-only parser APIs link against the original image
(device-services build, 13.4s). Unsupported EC curves fail explicitly; broader
key-factory and template/app-install API conformance remain #824. The same oracle
compares six global-owner transitions: signing/upgrade alias registration, shared
signing keys, rotation to the alias key with alias release, shared-owner removal,
last-owner removal and fresh allocation after retirement. Original package
proper/defined/upgrade IDs and the entire XML-exported global public-key/set/
counter table match the native owner after every step. A seventh saved-pool
restoration step matches the original reader: it prunes an orphan set and its
exclusive public key, keeps a key shared with a live set and a wholly unused
public key, and preserves last-issued counters. Separate ART-service
profile clearing is omitted during PMS construction, as in AppDataHelper;
installd owns profile/SDK storage cleanup within destroyAppData. The pre-data
phase also detects disappeared non-updated system settings in reverse order,
preventing their data APKs from being admitted as known before full removal
(#822). Loaded component/permission/property publication and library dependency
overlays are not owned by the scan registry. Stub expansion, complete removed-system package
cleanup, certificate/library/copy error classification, publication and failure
persistence remain pending (#707/#702/#810/#816/#798).
Filesystem tests cover directory order, parent/cache cleanup, app
data preservation and partial installer failure/retry; the directory backend
in those tests deletes disposable files, not the original installd daemon.
A native Binder client test now sends generated rmPackageDir requests through
servicemanager to a disposable filesystem endpoint: system UID, real directory
deletion, returned installer exceptions and parent-only retry all pass. The
same generated Binder client test deletes real disposable CE/DE directories for
user 0, propagates user 10 installer failure, retries successfully and preserves
other packages. It verifies saved 64-bit CE inodes/default-zero inodes, flags 7,
and validation before any call for invalid names/users/private volumes. Its
endpoint is a test filesystem service, not original installd. The
original-runtime comparison separately invokes the image's IInstalld Java
interface as system UID against the original daemon, checks the child and
random parent disappear after each call, and verifies an invalid /data/local/tmp
root rejects with unrelated data intact. A system-UID Java call also uses the
original daemon to delete diagnostic CE/DE directories, retries absent data,
rejects USER_ALL (-1) as an unresolved installer user, and preserves unrelated
data (388.29s full runtime). The original image API linkage for IInstalld/Stub,
including destroyAppData, is checked too (13.2s). These are separate native-client and original-
daemon proofs, not an integrated native restoration boot. That integration,
incremental/external-volume storage, durable partial cleanup recovery and
old-path bookkeeping remain #816/#798.
Changed factory shared UID and required extraction reject
pending their owners (#804/#810); full strict-policy boot acceptance remains
#814.
All 319 units pass (3.10s), including keyset rule, nullable-name, Base64 and
Parcel roundtrip tests. The original signed framework/GSF fixture passes
(42.49s), including saved-image iteration, duplicate rejection, integrated source
completion, disposable cleanup, the data loop, ex-system demotion and factory
fallback, the pre-data missing-system input gate, owner failures and preserved
earlier effects and scanned signing-key registration. A separate declared-key
DTO fixture exercises decoder-to-alias/upgrade registration and fatal rejection
of a damaged key stream, without changing the original APKs. The full saved-system/data
comparison passed (388.29s), including exact per-package keyset IDs and the
entire restored public-key/set/counter table against original PMS. Fresh scans
also verify registered public keys against each APK signer. Ex-system demotion
and the pre-data missing-system gate remain covered by the signed fixture. The nine
original-APK scan-input tests passed (6.21s) before this loop change; the Java
image API linkage build passes (13.2s). These are system/data APK phases, not a
complete native boot or template: native APEX preparation, removed-package
reconciliation, stub expansion, graph/permission/commit side effects,
persistence and replica publication remain #707/#702/#798/#810/#812/#813.
Original PMS still runs.
`owner::app_ids::AppIds` restores active package and shared-user UID
ownership without changing persisted IDs, registering disabled originals
again or mutating settings. Its sparse slots preserve the pinned
AppIdSettingMap's array extent, allocation range and deletion cursor.
An explicitly run original-runtime integration test matches imported-hole
allocation, deletion, ownership replacement, fresh restoration and range
exhaustion. The disposable original-PMS boot completed and all 243 active
packages and 16 shared UID groups restored with their saved IDs. Java
API linkage verification and 181 package unit tests pass. The allocator
is not connected to scan reconciliation, persistence or snapshot
publication (#702). `owner::shared_users::Bootstrap` now constructs the
nine pinned platform shared users and valid OEM declarations, preserving
fixed IDs, system/privileged flags and contextual name/range/slot
rejections (#803). SystemConfig reads OEM UID tags from every scanned
partition, replaces repeated names and keeps ArrayMap's signed hash
ordering with stable collision ties. Malformed declarations retain their
image-relative file, raw attributes and rejection reason. An explicitly
run original-runtime
test compares the same disposable XMLs against original SystemConfig,
including replacement, missing/empty/invalid values, signed limits and
Arabic/fullwidth digits. Saved groups retained after the original scan
match the seeded IDs; unused initial groups are pruned by the original.
`Bootstrap::restore` now merges decoded settings with initial groups,
keeps constructor UID flags, aggregates active package public/private flags and
loads saved signatures. Disabled package flags do not contribute to the active
group. `SharedUser::add_package` and `remove_package` port SharedUserSetting's
membership rules: duplicate additions refresh the canonical setting's current
flags without OR-ing again, removals recompute only when the removed member's
current bits overlap the aggregate, and constructor flags survive the last
removal. Signing reconciliation stages membership/flags with the group and commits
them only after signature and library checks succeed. A disposable original-PMS
runtime compares 24 add/update/remove sequences, including duplicate/absent
removals and stale aggregate bits, with every state/result identical (2026-10-03,
49.73s). Constructor/update/library/manifest/time checks, Settings launch and
owned cleanup also pass; Java original API linkage passes (13.6s). All eight
explicit original-APK scan tests pass (5.68s), including accepted new-member flags
and rejected-candidate group rollback. Membership removal is implemented at the
owner; complete removal/replacement pipeline wiring and SELinux/process state
remain separate work under #803/#702. Its post-reconciliation `prune_unused` keeps groups referenced by active or
disabled packages and removes empty groups through the UID owner, retaining
the runtime allocation cursor. An explicitly run disposable original-PMS
boot (2026-10-02, boot completed) restores all 243 active package IDs and,
after pruning, matches all 16 original saved group names, IDs and signing
records. Unit tests cover seed flags, shared membership, disabled-only
members, pruning, snapshot/input immutability and deletion cursor behavior;
all 181 package unit tests pass. Conflicting decoded settings reject the
candidate with context; the original reader's ordered recovery from corrupt
raw records remains pending (#803). `scan::UidScan` now prepares UID
ownership from fully parsed and verified system-directory Code inputs.
Saved names retain their IDs and manifest groups; duplicate image names
reuse the same identity. New packages join an existing manifest group or
create it with Settings' zero initial flags, while new leaving packages
receive independent UIDs. Static-library names use the selected version
suffix. `Bootstrap::get_shared_user` preserves existing groups/flags and
creates a new group only after UID allocation succeeds. Lookup without
creation, exhausted allocation, older snapshots and rejected transitions
remain unchanged. The UID-only preparation still rejects disabled/original
adoption and changed saved groups; original-setting adoption now has a
separate signer-reconciled path below (#804). All 181 package unit tests, eight
explicit original-APK scan tests and eight original-image DEX policy tests
pass. The DEX policy test pins group creation and package registration
branches, including the original insufficient-storage error and cleanup
and empty-group removal guards. UID preparations now track pending members.
After reconciliation, accept_uid retains their ownership; reject_pending
removes only a rejected independently allocated package slot and advances
the original allocation cursor. A rejected shared member loses its candidate
membership while its group slot survives until final pruning. Restored and
accepted identities remain intact; a changed slot owner rejects cleanup.
Final pruning requires all preparations resolved and retains accepted active
or saved disabled members. Six explicit native scan tests include verified
GSF input rejected, pruned and retried under the next UID. All 181 package
unit tests and six original-image DEX policy tests pass.
`UidScan::new_setting` now constructs new PackageSetting candidates only
for pending preparations with matching canonical slot ownership. The pinned
constructor's code/ABI/library/MIME/domain metadata, unassigned keyset (-1),
category (-1), unknown signing details and initial loading state are retained.
User policy distinguishes a null target, USER_ALL and an explicit user;
pre-created and debugging-restricted users are excluded only for USER_ALL.
Ordinary apps get explicit stopped/not-launched states when installation is
allowed and UserManager has initialized; system apps only get explicit stopped
state under that scan policy. A disposable original-PMS boot (2026-10-03,
boot completed) compares 64 constructor combinations with original
Settings.createNewSetting, including independent/shared UIDs, system flags,
stopped policy and null/explicit/all install targets with uninitialized
UserManager. All results match; Settings launches and owned processes/data
are cleaned. The same test compares 16 Settings.updatePackageSetting
combinations: old/new system flags, old required-for-system-user bit and
changed/unchanged paths, with UserManager uninitialized. UID/shared state,
public/private flags, retained/replaced legacy native paths, ABI, version,
installation/uninstall reason and MIME names match. Explicit-user-list
promotion, unchanged stopped state and retained MIME values are covered by
unit tests. Java API linkage verification and all 181 package unit tests pass.
`SigningScan::apply_existing` now copies a saved setting, validates unchanged
canonical UID/shared ownership and native parsed identity, applies the typed
initial-scan setting update, then reconciles signatures and library declarations
before accepting metadata/user-state candidates. Only the system public flag
is changed in this Settings phase; the original required-for-system-user bit
is retained. Non-system packages promoted onto a new system path with no
disabled original become installed for enumerated users with unknown uninstall
reason. System legacy native paths stay unchanged; changed non-system paths
prefer the incoming legacy path. A verified-signer scan test rejects an
unrelated data update without any candidate mutation and accepts the matching
update while retaining UID, user state and existing MIME values. All eight
explicit scan tests and eight original-image DEX policy tests pass; the latter
pin Settings.updatePackageSetting and PackageSetting.updateMimeGroups.
Native `ScanPolicy` now applies the pinned scan's manifest/component restrictions:
system direct-boot propagation, non-system broadcast/core/persistent/storage and
permission-group restrictions, single-user export policy, partition/APEX flags,
and current platform signer comparison. Physical locations supply initial flags;
updated data packages inherit the factory setting after its system scan, not
the incomplete flags restored from disabled XML. Shared-UID privilege adjustment
uses the group owner's flags and honors platform-key, leaving-member and pre-P
vendor exceptions. The selected platform package is optional: initial overlay
directories scan before framework-res. Compressed stub detection reads the real
`-Stub` sibling directory and rejects inaccessible inputs before mutation.
`application_flags` reuses native ApplicationInfo generation with the owner's
updated-system bit; it does not copy saved public/private flags. The GSF accepted
candidate now receives these calculated flags. A disposable original-runtime
oracle compares four GSF policy combinations through original applyPolicy
(2026-10-03, 48.08s), covering booleans, component main state, groups, broadcasts
and original/adopt declarations. Unit tests cover policy boundaries, current
multi-signer equality versus lineage, shared-UID exceptions and compressed
inventory; unreadable-input rollback and Java API linkage (13.9s) pass.
The full saved-record diagnostic compares calculated public/private flags
against all 243 original saved values (146.49s), including APEX packages,
pre-framework overlays and updates inheriting refreshed factory partition flags.
It also preserves the earlier timestamp/signature/group/library and stopped-data
checks; these flag calculations are diagnostic, not native service activation.
`LibraryCompatibility` now ports the original ordered library updaters (#808):
wear/IKE/maps removal, pre-P HTTP, legacy system HIDL, runner/mock/base dependency
ordering and the final SystemConfig/APEX rules. Required/optional presence is
retained without promotion. SystemConfig records insertion order, including
replacement without reinsertion, so stable Java-hash sorting preserves ArrayMap
collision order. Checked UnboundedSdkLevel rejects invalid image policy; this
scan path does not swallow the errors as SystemConfig's XML filter does.
The owner supplies the selected test.base boot-classpath policy and, for
non-system apps when test.base is separate, resolved PlatformCompat change
133396946. Missing decisions reject unchanged. `ScanPolicy::apply` stages both
manifest and library policy atomically before reconciliation; the accepted GSF
candidate now uses that combined path. A disposable original-runtime oracle
compares 48 SDK/system/update/required/optional combinations against original
modifySharedLibraries using actual SystemConfig, reported boot-classpath policy
and original PlatformCompat decisions (48.08s). Lists and order match, test.base
is separate on this image, and the unresolved-decision rollback check passes.
The existing constructor/update/time/manifest checks, Settings launch and owned
cleanup also pass. Unit coverage includes SDK thresholds, optional dependencies,
hash-collision order and invalid input rollback. The generated system-UID-only
IBridge exposes the original PackageBackwardCompatibility build policy.
`ScanPolicy::apply_from_platform_compat` calls the original `platform_compat`
Binder directly with generated pinned `IPlatformCompat.isChangeEnabled` and a
native-generated typed ApplicationInfo. SystemServer registers that owner before
PMS bootstrap; no additional Java compatibility-query relay is needed.
Native `from_bridge`/`apply_from_platform_compat` preserve owner exceptions and
transport errors and stage manifest/library changes atomically. An in-process
Binder test checks false/true, owner rejection and transport failure. The original
runtime processes four complete native-generated AIDL requests through its real
compatibility Binder; native reply decoding agrees with its own PackageImpl-based
SDK-dependent decisions. The derived image builds (45.5s, including post-restart
original attachment), Java API linkage passes (14.6s), and the disposable
original-PMS runtime checks pass (52.19s, 2026-10-03), including 48 library cases,
four manifest cases, constructor/update/time checks, Settings launch and owned
cleanup. All 181 package unit tests pass (11.34s). The runtime uses a guest sender
for the native-generated request bytes; native-host Strong transport is covered
by the in-process Binder test. The test.base build-policy bridge still attaches
at DEVICE_SPECIFIC_SERVICES_READY, after the original PMS initial scan: early
build-policy delivery and native boot-scan wiring remain #808. ABI derivation,
group membership lifecycle wiring and the complete boot scan selector/publication
remain; no native-PMS CTS activation is claimed.
