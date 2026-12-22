# Settings readers and scan publication

[Boot status](../boot-status.md) · [PackageManager evidence](packages.md)

Native Settings.read_events now supplies the top-level readSettingsLPw dispatcher.
It applies version, permission and rename records in event order, leaves
attribute-only/deprecated subtrees visible, skips unknown subtrees and stops at
the outer root end without consuming trailing input. Package/shared/global
records use explicit owner callbacks; an unhandled recognized owner returns a
typed Owner error, preserving earlier mutations rather than skipping valid data
or entering file cleanup. The actual package-reader owner-failure recovery test
now runs through this dispatcher. Package/shared-UID and version/permission ART
projections now use the production dispatcher, with 34 original version cases
including nested preferred-packages, renamed-package and read-external-storage
records. Unit checks cover rename replacement, unknown subtree skip, trailing
malformed input, no start tag and missing-owner classification. The pull reader now optionally captures every consumed token, including
helper/skipped subtrees, typed attributes, comments and processing instructions,
without a second parse or reading past root end. EOF closes the consumed event
snapshot as the original reader permits; XML failures prevent document export.
Settings.read_document runs the dispatcher and returns the full captured document
only after a successful attempt. Version/permission recovery projections now use
this actual document rather than a synthetic root marker. A native owned
read/commit/reopen test retains unknown attributes/extensions, comments and an
in-element processing instruction in packages.xml. Text AST reads previously
lost in-element processing instructions (#969); they now retain the token,
matching pull/ABX capture. Mixed text/comment/CDATA/entity and typed ABX capture
comparisons pass. Remaining global/keyset/domain/verifier/migration owners,
group/user/permission binding and complete boot/retry/write orchestration remain
#914/#912/#798; full native Store frontend and default boot are still unproved.
Incremental Settings.read_key_sets now updates pool records/counters as each start
completes, retains partial mutations on later read errors, exposes nested records
under unknown tags, replaces duplicate keyset slots and deduplicates key IDs in
ArraySet order. Unversioned containers clear active package roles only after
successful subtree consumption and retain an existing pool. Public-key decoding
and runtime reference finalization are explicit owner callbacks; finalization runs
only after successful container completion. The missing-current-mapping case
follows the original uncaught NPE path through typed FatalInput, preserving the
selected file and preceding counter effects rather than entering failRead.
Native restore now tolerates absent saved package-role references as the original
warn/continue path does (#970), while mutation validation remains separate.
Actual original Settings agrees on 158 additional keyset pool/counter/package-role
and handle-reference projections, including post-package ABX truncation, nesting,
duplicates, malformed counters, unversioned/repeated containers and fatal input.
These projections use empty public-key mappings with the actual native restore;
full public-key factory/live reference/mutation/retirement integration remains
#914/#916/#824/#823. A native fatal-input recovery test preserves the selected
file; a missing-role restore regression creates no fake handles.
Keyset retirement now validates pool structure separately from saved package
roles: decrementing an absent role handle does nothing, then proper/alias/upgrade
roles are cleared, matching original removeAppKeySetDataLPw. No handles are
synthesized and counters do not rewind. Native units cover absent roles mixed
with live/shared sets, an absent-only owner and unknown package rejection.
The boot error-retention test now injects a genuine pool/counter invariant error
rather than treating an absent saved role as failure; earlier domain removal
still survives, and restoring the pool permits later retirement. Each of the 158
original keyset read-order fixtures now also invokes actual original retirement
and compares the resulting pool, counters, package roles and handle references.
These are empty-public-key mappings; full live public-key count/retirement and
boot/uninstall integration remain #823/#824/#914/#798.
System.recover_package_settings now places exclusive recovery under the retained
early package bootstrap owner used by scan. It validates bridge identity before
file selection, before/after each frontend attempt and before returning the
unpublished Store. A replaced/dead/stale owner aborts; typed frontend errors retain
partial state. The Binder bootstrap fixture exercises actual captured-document
recovery, native owner failure, bridge replacement during the read (selected file
preserved, no Store returned), and stale-owner rejection before backup selection
(main/backup unchanged). Complete record owners are supplied by the caller;
guest-init/SystemServer orchestration, full frontend and original-name activation
remain #914/#912/#798. This entry does not run or replace original PMS.
The verifier tag now has a native VerifierDeviceIdentity.parse owner in both
incremental dispatch and AST import. It validates the 64-bit Base32 value,
normalizes arbitrary separators/case and ambiguous 0/1 letters to the canonical
form, and publishes only after successful decoding. Invalid characters/start
bit overflow/length errors enter file recovery; a null attribute is FatalInput
as the original uncaught NPE, retaining earlier identity. Actual original Settings
agrees on 392 ABX read/retry cases with synthetic fixture values, including all
ASCII characters in first/middle/last positions, aliases, Unicode, null and
length/overflow failures. The previous raw-string AST import is superseded.
Compile-only VerifierDeviceIdentity/Settings API declarations were checked against
the pinned image; an initial implicit no-arg constructor mismatch was corrected
to the original long constructor. No identities are generated/spoofed and no
original guest code is modified. Domain SettingsXml cursor/error/merge semantics
and full remaining owner/bootstrap integration remain #914/#957/#798.
Native legacy domain reads now follow DomainVerificationLegacySettings's shared
SettingsXml cursor/depth stack. Unknown tags expose nested user-states/user-state
starts; each user value changes before later reads, duplicate IDs replace, and
malformed/default attributes use the original defaults. Section parser exceptions
end that move without popping the original stack, retain prior state and return
explicit depth/message diagnostics. Accepted section errors resume document
capture, while unaccepted errors still prevent export; the dispatcher logs the
section diagnostics. AST legacy import delegates to this same event owner rather
than its previous direct-child-only traversal. Actual original legacy owner
read/write agrees on 133 text/ABX cases: nested unknown tags, duplicates,
null/empty package names, defaults, malformed text, trailing input and ABX
truncation. The projection excludes empty/null SparseIntArray distinctions and
legacy attached/info lifecycle; full modern domain cursor/merge and native
bootstrap integration remain #957/#914/#798.
Modern DomainVerificationPersistence.readFromXml now has a native event parser
using the same shared section cursor, including expected-name filtering that
exposes matching nested records. It builds detached active/restored ReadResult
maps, domain/user state and URI-relative groups, replaces duplicate package/user
keys, skips empty package identities and retains section error diagnostics.
UUID parsing is an explicit owner callback; invalid UUID aborts before result
publication. AST import delegates to the same parser and stages its destination
updates, superseding the previous direct-child/in-place mutation path. A regression
keeps the existing destination unchanged if a later package UUID fails. Actual
original persistence read/write agrees on 333 text/ABX projections, including
unknown nesting, duplicate maps, null/default domain/user data, URI groups,
partial input, invalid UUID and ABX byte truncation. Map iteration order is
normalized in the projection; live attached/pending/restored merge, full order,
process UUID policy delivery and runtime publication/default activation remain
#957/#914/#798. The dispatcher still requires the modern domain owner callback;
it does not silently publish detached persistence as live state.
Native domain Owner.read_settings now applies completed read results in original
ArrayMap package order. Same-ID attached state is retained without querying the
code owner; changed IDs consult current valid auto-verify domains and promote
only absent/no-response domains whose incoming status is success/restored to
STATE_RESTORED. Fresher statuses, attached UUID/signature/URI groups remain owned
by the live object. User hosts are unioned in ArraySet order, new users attach in
SparseArray order, and incoming link handling replaces the previous value.
Unattached active entries update pending state; restored entries update their
separate map after active processing. Collector-owner errors propagate and retain
earlier processed effects. Actual original DomainVerificationService.readSettings
agrees on 32 two-stage live read cases across same/changed IDs, domain responses,
code absence/presence and link-handling values, with pending/restored records.
The projection normalizes map order; full identity/alias, all state combinations,
shared publication, original-name registration and bootstrap execution remain
#957/#914/#798. Initial fixture failures were an unavailable Files.readString
API (replaced with image-supported readAllBytes) and an incorrect 64-case loop
bound (corrected to the generated 32 cases), then the same oracle was rerun.
Capture.prepare_domain_settings_read now merges a completed domain read against
that exact scan's loaded code and captured collector policy, then prepares a new
runtime-only version. It carries section diagnostics and clones the prior owner;
preparation does not publish or write disk. Existing System runtime publication
compares bridge/base/version before swapping scan/query owners. The explicit
domain attachment and compatibility inventory is the intersection of active
PackageSettings and loaded parsed code. A non-system setting whose captured
users are all uninstalled may therefore retain its persisted domain UUID,
verification results and user selections after DELETE_KEEP_DATA without an
attached/queryable code owner; boot and unrelated installs skip its policy and
query projection, and reinstallation consumes the retained state. Missing code
for a system package, an installed user or a missing user owner remains fatal.
The retained-owner framework-res scan test now publishes a changed-ID read result:
user query state changes in the new capture, the old capture remains unchanged,
live UUID is retained, settings bytes/persistence owner/nonce invalidations stay
unchanged, and a stale prepared read is rejected. A later actual domain commit
still uses the current generation. Parser-to-bootstrap orchestration, full
identity/order/state-matrix coverage, all owners and original-name activation
remain #957/#914/#798; this API does not activate original-name native services.
Native boot Settings recovery now takes explicit current VersionInfo values.
openRead absence force-updates internal and primary-physical versions, including
recursive failRead retry after earlier partial version mutations. Other successful
reads/no-start-tag retain existing version owners and add only missing core
volumes before related user state restoration. The outer finally path also
initializes missing versions after uncaught input/native owner errors. Generic
file-only recovery keeps its separate semantics. System.recover_package_settings
uses current build-version values from the retained original bridge and this
boot lifecycle while retaining its bootstrap identity guards. Units cover absence/no-start/success,
Store/settings coherence and selected-file preservation after fatal verifier input.
Actual original Settings.readLPw agrees on eight lifecycle cases: absent/empty/
valid data, saved internal/external versions, failed-read retry with absent or
empty reserve, and fatal input. Fingerprints are normalized to equality with the
original forceCurrent values; the oracle checks the pinned SDK/database versions.
Complete user/permission/group/global state and SystemServer orchestration
remain #914/#912/#798; native PMS construction/default activation is unproven.
Current build values now come from retained original bootstrap AIDL ownership.
PackageBootVersion.capture calls the image's Settings.VersionInfo.forceCurrent
and emits SDK/database/build/partition values in a Parcel frame. The bridge's
getCurrentPackageVersion is system-UID-only; native Bridge decodes the generated
transaction reply and rejects null/truncated/trailing/misaligned frames.
System.recover_package_settings requests these values before file selection,
revalidates the same bridge after the call and uses them in boot recovery;
caller-supplied fixture/current values are no longer its input. Actual original
system-UID policy oracle verifies all four payload values against forceCurrent,
and the untrusted-UID policy path verifies denial. Native frame tests retain null
strings and reject every truncation/trailing value. Initial fixture failures were
package-private generated transaction constants, missing bridge classpath and
UID-0 security rejection; the raw transaction helper now lives in the AIDL package
and runs through the existing system-UID policy oracle, without weakening the gate.
System.initialize_package_shared_users now connects constructor shared UID
inputs to fresh native Settings, AppIds and permission-owner hooks under the
retained early bridge. Settings.initialize_shared_bootstrap consumes the existing
platform/OEM Bootstrap owner in its original map order, registers each UID and
constructs its shared setting/legacy state before XML reads. It rejects reuse of
non-fresh package/shared/UID tables, returns OEM rejection records through System
and preserves earlier constructor effects if an owner later fails. Native metadata
retains seed flags on repeated shared-user reads. This initializes the read
frontend; full group/member/runtime lifecycle and default PMS construction remain
#803/#914/#798. Eight text/ABX seeded-read cases compare actual original
addSharedUserLPw/readSettingsLPw flags/private flags, seeded UID identity and
LegacyPermissionState byte frames. They cover untouched seeds, retained system
flags despite XML system=false, package permissions before an XML group exists,
conflicting saved IDs and a permitted vendor UID. Fresh-table reuse is rejected;
System units validate retained-bridge initialization and its repeated-call error.
The full original ART oracle passes without skips (69.53s); 535 units pass
(5 excluded, 0.52s), and runtime build passes (3 rebuilt/39 fresh, 15.5s).
Exclusive recovery now also exposes ReadStage::Complete through
Plan.recover_boot_frontend/System.recover_package_settings_frontend, after core
version initialization and before related user/runtime files or Store publication.
Initial absent/no-start continuation does not call completion; corrupt-read retry
retains the outer continuation semantics. Completion must return no document;
owner failure reports CompletionFailed and preserves selected persistence bytes
and prior native mutations. The retained bridge is checked before/after file and
completion stages. Caller pending/group bindings remain explicit and incomplete;
this orders their required lifecycle without claiming complete membership/user
side effects (#914/#798). A disposable native test fails binding while the user
file is invalid, preserves pending/input, then completes attachment before reading
its corrected restriction and publishes the attached package state. System units
verify stage order, current versions and completion owner failure preservation. Full original ART comparison passes without skips (69.53s),
including earlier recovery/version contracts; 536 units pass (5 excluded, 0.59s).
Initial false continuation now builds constructor package-user defaults without
reading restriction/runtime-permission files, including Store document loading
(#977). Access/list state stays with its separate owners. Recursive failRead keeps
its outer true continuation and restores package-user files; related errors remain
visible. Users whose restriction documents were skipped cannot be mutated by
enabled/removal/preferred writes until actual owner readiness. Store now exposes
claim_unread_restrictions and commit_initial_restrictions: the claim opens regular
main/backup/reserve files without XML parsing (O_NOFOLLOW), pins descriptors and
bytes, and verifies directory/file identity and contents before the initialized
write. The completed document must have exactly the current package inventory;
external changes reject before mutation. The original atomic-write owner handles
backup/main/reserve, and failed main writes retain recognized output claims for
retry. Main commit with reserve failure publishes state and clears unread guards.
Native fault checks cover malformed input, old backup preservation, successful
retry, same-inode outside writes and committed reserve failure. Real native scan/
user readiness, whole first-boot owner handoff and original reboot/app checks
remain #978; ordinary writes remain guarded before this explicit initialization. Native initial-write interoperability now has two controlled
initialized user documents over the previously unread malformed main/reserve
files. Main/reserve bytes match, native Store reopen agrees with its published
state, and the original Settings.readPackageRestrictionsLPr getter probe checks
installed/stopped/not-launched/hidden/enabled, CE/DE inodes, first-install time,
enabledCaller and enabled/disabled components. Actual scan/user generation and
full native boot/reboot/app readiness are still separate #978 gates. RuntimePermissions.serialize now provides the permission module's text XML
format with explicit version/fingerprint, package/shared owner order, empty owners,
hex flags and one-time grants written as false without clearing their flags.
Attribute escaping preserves tabs/newlines/CR; invalid XML characters reject.
Negative flags retain the original unsigned-hex writer behavior and signed-reader
failure. The direct original persistence oracle uses disposable user 42 files,
reads native XML, invokes the actual original writer and compares the resulting
state through original getters and native parsing. This codec does not yet supply
live version/fingerprint or synchronized permission-owner state; that whole owner
is tracked in #981. Store now explicitly claims runtime main/.bak/.new/reserve
inode identities and bytes. commit_runtime_permissions requires current state and
complete guest creation metadata, restores a legacy backup, writes/syncs .new,
renames to main and then writes/syncs the reserve. Main-write failure removes the
owned temporary file and retains the recovered old main; a reserve failure
publishes the committed disk projection and reports committed=true. Retained
claims recognize native outputs for retry and refuse external byte/inode changes.
The original runtime oracle now consumes this native atomic writer's main output
and checks identical reserve bytes before original reading.
Bridge.runtime_permissions now builds package/shared rows from the native capture
roles, querying each current UID permission state through the retained original
permission service. It does not read saved migration grants. Non-shared empty
package states are included only when install permissions are fixed; every shared
owner is included. System.commit_runtime_permissions_from_scan checks the exact
committed scan, validates the bootstrap before capture and immediately before/after
atomic persistence, and uses runtime_metadata::State for version/fingerprint plus explicit inode
metadata. That native sparse owner restores captured read metadata, retains null
fingerprint presence, implements original version-0/upgrade-true constructor
defaults, version mutations, controller upgrade comparisons, user removal and
mandatory pending write requests. Updating a fingerprint before controller setup
fails without changing state. System configures the extended fingerprint from the
retained original PackagePartitions identity and supplied controller version;
callers no longer pass arbitrary version/fingerprint values to the disk commit. Saved boot restoration now
creates runtime metadata and legacy migration roles together from the Store's
captured read state. User inventory must match exactly; missing captured metadata,
foreign setting identities and false-read/skipped user restoration reject. The
candidate scan is published only after the retained bootstrap identity recheck.
First-boot constructor metadata remains separate from saved restoration; no file
is reopened to fabricate a skipped read result. The restore unit verifies
saved version/fingerprint, missing-file rewrite requests, changed package identity
rejection and skipped first-boot immutability; System bridge tests cover restored
metadata transfer and missing-user inventory refusal. 551 service units pass
(6 excluded, 0.56s), host build passes (3 rebuilt/10 fresh, 19.8s). Original ART
metadata/atomic comparison previously passed (61.42s); no new original rerun was
made for this restore coordinator. Metadata write requests
now remain queued until a complete successful write acknowledges the user.
System.flush_runtime_permission_requests provides a synchronous persistence
boundary in user order, returns already completed users with a later failure,
and retains both failed and unattempted users. A main commit with reserve failure
also remains queued for repair/retry. The destructive take-all request API is
removed. Controlled scan integration persists user 0, fails user 10 on missing
creation metadata/producer responses, retries user 10 and reopens disk state;
a separate queue test covers committed reserve failures with a later user still
pending. Timed asynchronous scheduling and whole-boot invocation remain #981. Latest checks:
550 service units pass (6 excluded, 0.55s), retained-bootstrap/framework-res
scan passes (1.16s), host build passes (3 rebuilt/10 fresh, 16.5s). Original ART
metadata/atomic comparisons passed on the preceding metadata revision (61.42s);
they were not rerun for this request-drain coordinator. The
original Settings metadata fixture checks constructor defaults, missing-controller
failure, version -1/7, current partition fingerprint extension and controller
upgrade transitions. Its setters schedule asynchronous writes, so its empty graph
supplies the required legacy producer and actual original persistence factory;
UID lookups on that empty graph reject. Initial null producer/persistence
dependencies caused signal 11 failures after metadata comparisons (#984); the
corrected full original run passes without skips (61.42s), including the async
writer. 549 service units pass (6 excluded, 0.57s), retained-bootstrap/framework-res
scan passes (1.25s), API/image/template build passes (6 rebuilt/36 fresh, 70.9s).
Malformed/null producer records abort before file creation; persisted one-time
grants are false while the live producer projection remains true. Per-UID queries
are not yet one coherent permission-service generation. Production metadata and
metadata owner lifecycle/scheduler binding, controller-version authority,
producer-wide synchronization, directory creation
context, fs-verity policy and whole boot invocation still require #981 integration.
The retained-bootstrap/framework-res scan passes with controlled live permission
replies (1.15s), including malformed/null response refusal, role-aware projection,
one-time disk grants and native reopen. 548 service units pass (6 excluded, 0.55s),
including fixed-empty versus unfixed-empty package rows and unknown-user rejection;
host build passes (3 rebuilt/10 fresh, 17.8s). The original ART codec/atomic/metadata oracle
passes without skips (61.42s); coherent producer-wide capture remains unverified.
The runtime reader now applies ArrayMap duplicate replacement: package/shared
rows keep the last value, sort by signed Java hash and retain collision insertion
slots (#982). A direct original fixture checks repeated BB/Aa collision keys,
a later z key, replacement permission contents and an empty final shared row;
original reserialization and native parsing agree.
Runtime package/shared keys and permission names now retain Option<String>,
so null and empty-string identities stay distinct, including their hash-zero
collision slots. Migration receives nullable permission names without coercion;
known package/shared restoration matches only Some(name). Null owner or
permission attributes return a serialization error rather than inventing an XML
name. The direct original fixture checks nullable identities, repeated null keys
and main-file preservation after original null-attribute writer failures (#983).
Both null-owner and null-permission writes leave the original main bytes intact.
Host build passes (3 rebuilt/10 fresh, 24.5s), including runtime atomic
rollback/retry, external byte mutation refusal and committed reserve failure.
Native IPackageManager now handles generated getRuntimePermissionsVersion and
setRuntimePermissionsVersion transactions against an explicitly installed runtime
metadata owner. A bootstrap may install that owner only once. Access is tied to
the exact current query capture; absent metadata or stale captures reject. The
endpoint rejects trailing data and negative arguments before checking original
ADJUST_RUNTIME_PERMISSIONS_POLICY/UPGRADE_RUNTIME_PERMISSIONS permissions,
including root/system app-ID and isolated-UID Context rules. Setters enqueue real
runtime writes; no missing-owner version is invented. The installed-owner flush
now consumes that same metadata Arc, so Binder-enqueued changes reach atomic
persistence. Foreign bootstrap checks also run on empty queues; completed effects
are retained if bootstrap identity changes after flushing. Binder operations clone
the owner under bootstrap lock, release it before waiting on metadata, then
recheck current capture/owner under consistent metadata-to-bootstrap order. This
removes the earlier bootstrap-to-metadata inversion (#985). A bounded concurrency
probe holds metadata while a reader waits and confirms query capture remains
available; both worker threads join. Controlled Binder setter-to-flush checks
persist version 13 and acknowledge the installed queue while foreign flushes leave
requests intact. Runtime metadata mutations now assign
monotonic per-user deadlines with the pinned 700–1299ms integer jitter. Repeated
changes preserve the first mutation and cap postponement at two seconds; user
removal and successful acknowledgement cancel deadlines. The installed-owner
process_due_runtime_permission_requests boundary processes only elapsed requests,
retaining failed requests. Clock-injected policy tests cover debounce/cap/removal;
controlled Binder tests show no early write, failed due-time producer retention
and successful due-time persistence. The owned runtime timer now subscribes to metadata mutation wakeups, waits for
monotonic deadlines and invokes the installed-owner persistence boundary. Its
caller-held guard stops and joins the thread on drop; failed writes remain queued,
are logged and exposed as structured errors, and await mutation or explicit retry
instead of spinning. Joined guards detach so the owner can start a new timer.
System.start_runtime_permission_worker supplies current query capture, retained
bridge, explicit Store and creation metadata. Controlled Binder mutation to version
14 now persists automatically without a manual deadline pump; worker unit coverage
includes failure/retry and restart after join. The retained bootstrap now owns a
cancellation handle: replacement/death stops its timer without joining under the
bootstrap lock. Explicit stop rejects foreign bootstrap owners; the caller-held
guard joins outside that lock. Idle cancellation and Binder-driven persistence
followed by owner stop are verified. Production bootstrap must still retain and
join the guard; coherent producer snapshot and creation/controller policy remain
#981, and native default/CTS/app gates remain #798. 555 service units pass (6 excluded,
0.77s), retained-bootstrap/framework-res/Binder automatic-worker scan passes (2.24s),
host build passes (3 rebuilt/10 fresh, 23.1s). No new original differential or
CTS/app gate was performed for the timing policy.
 Controlled Binder tests
cover default/updated versions, request creation, install refusal, stale captures,
invalid input and permission denial. These endpoints remain test aliases pending
the native default/CTS/app gates (#798); metadata scheduling and coherent grant
capture still require #981. 552 service units pass
(6 excluded, 0.55s), retained-bootstrap/framework-res/Binder scan passes (1.29s),
host build passes (3 rebuilt/10 fresh, 16.4s). Source permission/argument rules were
checked at the pinned version; no new original Binder differential run or CTS/app
gate was performed for these two endpoints.
System.commit_package_list_from_scan now generates rows from the immutable native
scan/query capture, in signed Java-hash setting order. Unloaded settings and APEX
are omitted; system-user data paths come from setting volume/storage and captured
installed/dataExists policy, with the original space-path omission. Parsed code
supplies UID/version/debug/profile flags, setting owners supply seInfo and installer.
The exact committed scan projection is checked before querying GIDs from the
retained bootstrap permission owner for the caller's resolved active users.
Bootstrap identity is checked again before and after commit; list read-back retains
GID order/duplicates. The legacy IBridge GID reply also rejects trailing Parcel
words (#980). This list entry point is not yet production first-boot orchestration;
full kernel mapping/runtime permission writes and native PMS switch remain #798. The retained
bootstrap/framework-res scan passes (1.19s), including generated platform rows,
foreign-owner rejection, malformed GID refusal before writing and persisted
multi-user GID duplicates. 542 service units pass (6 excluded, 0.54s), including
legacy GID reply tail rejection and unloaded-setting omission; host build passes
(3 rebuilt/10 fresh, 23.6s). Broader original packages.list comparisons and
native boot/CTS/app acceptance are not established by these checks.
Store.commit_initial_scan_restrictions now generates scalar/component
package rows from the exact SigningScan.scanned_user_states and current package
inventory, rejecting missing user owners or mismatched global settings. The
settings check compares the actual scan writer projection against committed
state, so legitimate old-path/legacy-time normalization and APEX omission do not
reject a committed scan. Uncommitted metadata still rejects before user writes.
Resolver/domain sections must be supplied by their separate owners. Main commit publishes
the original scan user objects rather than parsed disk normalization, preserving
null component sets and runtime-only state. Suspension/archive serialization
emits resolved owner rows under explicit cross-user policy, nullable params,
quarantine, dialog and typed PersistableBundle extras. Suspension children precede
component lists, matching the pinned writer; nullable params retain the owner row
without a fabricated params body. Archive state emits
installer/time/activity/component and guest absolute icon paths.
PersistableBundle.save covers primitive/null/string/array/nested bundle XML;
null string-array items reject like the original serializer. Relative icon paths
still require guest absolute-path ownership. Full policy/nullable/complex state
conformance remains #979; production scan/user readiness remains #978. The
pinned original Settings DEX contains no suspending-user read or write: its
31-unit readSuspensionParamsLPr forwards the current user to UserPackage.of,
and writePackageRestrictions writes only suspending-package. An explicit image
inspection checks the reader instructions/argument registers and both writer
overloads. The native pinned policy is therefore false, rather than a fallback
for missing Flags classes or aconfig entries. System.commit_initial_package_restrictions
uses that policy with retained bootstrap checks; replacement after a successful
commit reports committed=true. Production first-boot invocation remains #978. The
explicit pinned DEX inspection passes (0.01s); 540 service units pass (6 excluded,
0.55s), host build passes (3 rebuilt/10 fresh, 17.3s). These checks do not run
production native first boot or the CTS/app gates.
The original read fixture supplies captured SigningScan user states and uses
this generation API rather than supplying a completed pkg XML document. Three
controlled cases verify scalar/component state and actual original suspension/
quarantine, dialog title, nested bundle/array/launcher extras, archive installer/
time/title/component/icon getters. The reader uses the actual domain service,
existing controlled connection bound to the actual setting name and real
framework Context. Existing BaseBundle.get checks exact extras types and values.
The fixture commits scan-generated packages.xml before user restrictions, and
keeps that native file for original reading instead of replacing it with a sample.
Native initial-write/reopen and original getters agree. The original ART oracle
passes without skips (64.19s); 541 units pass (6 excluded, 1.86s), including bundle
save/restore types, null-string-array write rejection, absent user-owner rejection,
live component-state preservation, main-write rollback/retry, external byte
mutation and committed reserve failure, committed scan normalization and rejection
of uncommitted metadata. Host build passes (3 rebuilt/10 fresh, 16.0s).
The first ART attempt hit ENOSPC (#903); removing this worktree's regenerable
release incremental cache allowed the complete latest fixture to pass. The
retained-bootstrap/framework-res scan previously passed (1.17s) and was not
rerun for this writer check. This verifies the writer/read boundary; complete native
first-boot scan generation and app/reboot acceptance remain unverified.
Actual original absent/no-start probes with malformed user files return false,
preserve both files and run finally VersionInfo initialization. Native units cover
that skip, write refusal and the contrasting failed-read retry continuation.
System.recover_owned_package_settings now connects recovery to the native
Settings record dispatcher. Package/shared UID registration and keyset records
share one AppIds owner and one PackageReadAttempt. Every file read resets
attempt tables; File retry and absent input clear transient tables while keeping
registered settings and UID effects. Owner/fatal errors retain current attempt
inputs and preserve the selected file. Required package legacy permission/domain
and shared permission children reject missing handlers. Boot modern domain
containers now decode through the native persistence reader
and merge into pending/restored maps before scan attachment. The UUID mode comes
from the retained original bootstrap bridge before file selection. Prior legacy
and modern maps survive retries; an invalid UUID prevents publication of its
whole detached container. Keyset read finalization now runs directly in the native keyset owner using
per-attempt role counts, including pending and replaced aliases. It reports
missing saved keyset references, applies known counts, rejects missing public-key
mappings as uncaught input after earlier count changes, and prunes orphaned sets.
The external finalization callback and its RefCell adapter are removed from the
owned frontend. Public-key factory decoding, full runtime public-key reference
counts/repeated-read handle lifetime and other global records remain incomplete
(#824/#916/#914). Pending
binding and related user restoration are not yet a complete boot lifecycle.
The boot frontend agrees with the actual-original modern domain persistence
(333), shared UID (238) and keyset (162) projections; the full original ART
oracle passes without skips (69.53s). Retained-bridge units exercise corrupt-file retry with registered UID
effects retained, missing child/global owners, fatal public-key input, absent files
and stale bridges.
Full original-name native PMS construction, remaining frontend/group/user/
permission/global owners and SystemServer orchestration remain #914/#912/#798.
17 XML tests passed on the preceding revision. The current full original ART
oracle passes without skips (73.32s), preserving eight boot version cases and
earlier domain/verifier/package/shared/keyset/permission checks. Preceding original
API/image/template build passed (9 rebuilt/33 fresh, 85.7s), including the new
compile-only original Settings install-permission declaration. Final host build
is fresh (0 rebuilt/13 fresh, 0.2s); 538 service units pass (5 excluded, 0.54s).
The retained-owner framework-res scan passes (1.27s), including owned recovery,
domain and fatal keyset mapping checks. Compile-only persistence/state-map API declarations
were checked against the pinned image after making the unused constructor private,
as supported by the existing image-link verifier for shrunk static-only classes.
Source: pinned DomainVerificationPersistence.java, DomainVerificationSettings.java,
DomainVerificationLegacySettings.java and SettingsXml.java.
 An original
PackageSetting.getPathString compile-only API declaration was added after the
oracle's compilation failed on the missing declaration; the image API verifier
checks it against the pinned original. Only worktree incremental cache was removed
to recover test space (#903). This is a registered-package owner comparison:
domain-ID policy delivery, shared UID membership/aggregate flags and retained
object/user/legacy binding callbacks, global/keyset owners and legacy
permission/domain callbacks, complete incremental frontend and default boot
integration remain #914/#798. Original PMS still runs. Native Signatures now stores current capability flags (an empty vector represents
all zero); the feed retains them instead of discarding them, and the AST reader
inherits flags from its certificate table. Verified APK/shared-owner constructors
use the original zero current flags. SignatureReader retains generated Java
public-key serialization in its target; all 2,544 original comparisons now check
stored flags and public-key serialization class/byte hashes as well. A feed
regression checks nonzero flags, and two additional original Settings text/ABX
cases check a following package's current signer inheriting an earlier table
entry's past flags. Native public-key serialization errors reject explicitly;
they do not masquerade as an invalid certificate/SigningDetails.UNKNOWN. Native sign::SigningDetails validates and retains saved current flags; lineage
merges retain the descendant signer flags, and shared/APK owners preserve them.
The native snapshot stream now carries DER and current flags together for package,
shared UID, retained and install-initiator signing records. The vendor Java bridge
constructs original Signature objects with these flags. Actual original ART
roundtrip and getter-isolation checks pass with package flags 7, shared flags 13
and initiator flags 11. Original lineage comparisons pass 507 merge combinations
and 2,197 shared UID combinations with nonzero current flags (27.82s).
Original XML writers do not explicitly persist current flags: write preflight
compares their persisted projection, while a separate original PackageSignatures
reader compares actual restored flags and serialized public-key class/byte hashes
for all 243 packages and 16 shared UIDs.
Signature digests use the sha2 crate's ARM64 hardware backend (#2422): on a
warm second boot the 42 APEX verifications take about 0.21 s instead of 0.34 s.
`aim-storage` selects that backend for the runtime, init and logd. A log write,
which hashes its record, took 2.02 vs 2.54 µs of CPU in alternating guest runs.
