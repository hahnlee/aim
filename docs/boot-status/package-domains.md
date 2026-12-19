# Shared IDs, domain verification and user state

[Boot status](../boot-status.md) · [PackageManager evidence](packages.md)

Declared shared IDs survive pruning of their live group. Original ART matches
core package getters and per-user defaults/overlays/signing on all six actual
native displaced graphs; the complete first-system fixture passes (91.38s).
Release units pass (476; four ignored), including missing UID slots and retained
member installation filtering; explicit service-host tests pass (six, 3.02s).
Completion validates complete active/factory/retained package and user identities
before resolving permission definitions, per-user grants, GIDs and
FILTER_APPLICATION_QUERY from the retained bootstrap bridge (#953, #956).
Owner callbacks run outside the publication lock; missing owners,
malformed/trailing replies and changed attachment reject without replacing
either capture. Uninstalled users receive no grants and do not invoke the grant
owner. The original permission API resolves a current package by name, so the
production bridge validates its appId and retains the exact PackageManagerLocal
state across the grant callback; a changed state or UID rejects publication.
Controlled Binder tests verify arguments, nullable/duplicate replies and atomic
failure preservation. Original ART invokes the production Java bridge at system
UID over six real native snapshot graphs, checks sorted permission replies,
rejects mismatched and changed owners and nullable replies, and rejects actual
app UID. Its permission service is a controlled fixture: live AccessChecking
and SystemServer permission/GID integration, exact retained old-UID grant
ownership, full original UID-query/visibility parity and production domain/global
context publication remain unproved. Native domain collection now implements
modern and legacy filter selection, linked-app policy, wildcard validity, Java
ArraySet order and the 1 MiB UTF-16 estimate (#957). Active query publication
checks each supplied user selection against the current native APK's complete
web-host set, rejects duplicate hosts and invalid public selection states, and
requires current code when selection is present. Factory and retained packages
still require domain-owner publication. Release units pass 482 cases (four
ignored/not run), including modern/legacy policy and byte-limit boundaries;
explicit service-host tests pass six cases (2.94s), including real framework-APK
selection publication and failure preservation. The original-ART parcel fixture
now compares 84 collector results over seven native parsed-package inputs:
modern/legacy and linked-app policies, wildcard/Unicode/invalid hosts, empty
filters, the real 1 MiB bound and duplicate authority accounting, including
exact ArraySet order. Native SystemConfig now reads `<app-link>` declarations
with ALLOW_APP_CONFIGS: system/system_ext/product are accepted, vendor/ODM
(including SKUs) only at initial API 27 or earlier, and OEM/APEX are rejected.
Missing package attributes are skipped; empty/space strings are retained and
duplicates eliminated in signed Java ArraySet order. Original SystemConfig
executes the same XML inputs with pinned partition flags for initial API
27/28/36 and matches the native lists exactly. This supplies the native linked-app
configuration owner. Native attached domain state now owns pending-first
attachment, restore signature matching, legacy approvals, pre-verification,
immutable linked-app approval and update state migration (#957). The owner
returns verifier requests separately from broadcast delivery and explicitly
reports the original missing-owner recovery path. Its logical persistence
projection keeps pending/restored and legacy user state distinct. The
query-context resolver now replaces current-package verification, user
selection and URI-group inputs from this native owner, requiring the exact
Settings domain UUID and the complete current compatibility-policy inventory.
Factory/retained query domains remain separate. The original-ART fixture compares
all eight public domain-info maps and sixteen user selections directly with
DomainVerificationService, including verified-over-selected precedence, selected
failed domains, disabled link handling and absent-user defaults. The native boot
scan publisher fixture now derives domains through this resolver instead of
supplying host states, rejects UUID mismatch/missing owner/missing policies, and
preserves previous scan/query captures on later publication failures (one explicit
ignored test executed, 0.71s). This fixture now constructs the attached owner
through the bootstrap builder from the actual native scan: current code,
Settings UUIDs and verified signer arrays. Missing/UNKNOWN signing, mismatched
code/signing owners and incomplete policies reject before attachment; candidate
failures leave the scan unchanged. The builder retains pending/restored state
and returns verifier requests separately from delivery. Its policy inventory now comes from the retained
bootstrap bridge's original PlatformCompat owner. The bridge supplies the same
mock ApplicationInfo name/target-SDK fields as DomainVerificationUtils and reads
RESTRICT_DOMAINS (175408749), preserving original configuration decisions. The
original-ART fixture at system UID compares this producer with original
isChangeEnabledInternalNoLogging at SDK 28/30/31/36; null/empty names, negative
SDK and an actual foreign UID are rejected. Native tests reject empty/trailing
replies and invalid identities. Runtime override changes/invalidation have not
been exercised. Native Settings now imports old per-package
`<domain-verification>` global statuses separately from legacy per-user state,
using the Settings package name rather than the child's packageName. Original
Settings.readSettingsLPw followed by DomainVerificationService.addPackage
matches eight native imports: foreign/missing child names, last duplicate wins,
missing/malformed/negative status and verifier-defined status. The boot builder
uses these actual Settings inputs, not an assumed empty legacy map. Daemon
publisher now retains the immutable boot owner, configuration, policies and
verifier request plans in the same query capture as its scan. A composite daemon
entry completes native runtime, creates domains and resolves query owners before
one atomic publication. Capture validation recomputes domain projections and
rejects input changes after binding. The native publisher fixture confirms
unchanged scan/query/domain capture pointers after a rejected publication,
bootstrap replacement clearing the current domain owner and retained old-domain
capture isolation. first_system_scan and package_parcel compile; compilation is
not execution. Automatic startup through this composite entry and native domain
Binder registration remain unwired. The attached owner now implements
clearPackage, clearPackageForUser and clearUser: current, pending and restored
state are removed at the original scope, the UUID index follows package removal,
and separate legacy migration state is retained. The original service executes
sixteen cleanup-state comparisons across the four attachment scenarios, with
pending/restored-only packages and users 10/11. It schedules one settings write
for every clear request, including missing entries, while queries schedule none.
The fixture also executes fresh legacy-user approval migration (status ALWAYS),
inherited/immutable paths that skip it, and legacy state surviving user removal.
Logical package maps are compared independently of the persistence writer's
ArraySet value order. The owner now ports internal link-handling changes for
one package, all attached packages and USER_ALL using the supplied actual user
inventory. It preserves selected hosts, creates absent user rows and leaves
pending/restored state unchanged. Twelve original-service state comparisons
cover these changes across the attachment scenarios; missing package mutation
rejects without a state change or write request. Each scenario records eleven
successful link/cleanup persistence requests and none from queries. This is the
state owner only: caller authorization, durable writes and nonce invalidation
must be connected before serving this mutation through native Binder. The
verifier update owner now matches public-state validation (SUCCESS or verifier
errors), invalid UUID/domain result codes and original requested-set filtering.
It preserves immutable approvals/denials/system approvals, updates modifiable
states and removes newly verified hosts from attached user selections, except
users where the verifying package has link handling disabled. Eight original
SUCCESS/error state comparisons include an attached competing app; invalid UUID,
unknown/empty domains and invalid state do not mutate the owner or request writes.
Each scenario now schedules thirteen successful verifier/link/cleanup writes. Native URI-group ownership now implements partial Bundle-key
updates, exact requested-key lookup and null/empty-list deletion. Validity uses
the server's separate ASCII/max-length/label rules, not the collector's Unicode
Patterns matcher; valid undeclared domains remain permitted as in the original.
The original service compares eight update states and four group lookup replies,
covering wildcard/numeric/hyphen labels, undeclared hosts, Unicode/underscore and
long-label rejection. Empty updates return before package lookup, nonempty
missing owners fail, and the original setter schedules no settings write.
Private intent wildcard fallback and native Binder permission/transport wiring
remain separate unproved paths. Domain persistence defaults now match original
SettingsXml: missing/malformed legacy user IDs/statuses and URI-group/filter
numbers use -1, domain states explicitly use NO_RESPONSE (0), and boolean
fields use false. URI-group action comes from the current group cursor, not
its parent domain. Five original-service read/write cases compare omitted,
malformed, -1/0/1 attributes with differing parent/group actions (#960 fixed).
The writer's omission of a -1 domain state and the subsequent NO_RESPONSE
read default are included in the comparison. The native domain writer now writes
active/restored verification, user selection, backup signatures, legacy user
state and URI groups through Store.commit_domains and the existing resilient
packages.xml backup/reserve protocol. It preserves unrelated settings and
future XML on surviving records, including unknown container data after the
last owned child is removed. Invalid/duplicate identities and external writer
conflicts reject before commit. Native tests verify ABX main/reserve equality,
restart state, precommit rollback and committed-state publication after reserve
failure. Five native-written ABX cases are read and rewritten by the original
DomainVerificationService and match the resulting logical state. The daemon now prepares a validated domain replacement before disk IO and
commits it under the scan/query generation lock. Exact bootstrap/capture base,
package identity/signers and persisted domain base must match. A precommit
failure preserves current captures; main-committed reserve errors publish the
replacement before returning the error. Native publisher tests exercise a real
Store-backed link change, query state and facade lease generation advancing,
rejected stale candidates leaving the file intact, and outside-writer conflict
leaving the current capture intact (0.76s). Old captures remain isolated. The
reserve-error daemon branch has not been exercised directly; Store-level main
and reserve failures are tested. After a successful or main-committed domain write, the daemon now releases its
publication lock and calls the retained bridge's original
PackageManager.invalidatePackageInfoCache. Precommit/stale failures do not call
it. A malformed/failing invalidation reply reports committed=true while retaining
new disk/query state; an explicit retry invokes only invalidation. Native tests
count successful invalidation calls and exercise that failure/retry path (0.74s).
Original ART's PropertyInvalidatedCache probe retains an entry before the bridge
call and recomputes it afterward, with actual foreign-UID denial. This uses the
original mutable shared-memory owner in the disposable client process; a live
system_server shared nonce mapping was not exercised end-to-end. Notification
delivery, automatic startup and Binder mutation serving remain unproved. Native domain authorization now ports the original
Enforcer's internal/query/verifier/user-query/user-select/owner-query and legacy
checks, with explicit permission, verifier identity, user-existence and visibility
owners. Missing owners are not treated as grants or ordinary permission denials.
The captured adapter uses the same query graph's user map/AppsFilter (including
uninstalled/archived filtering) and explicit current permission and UID-specific verifier callbacks.
Original ART compares 7,680 controlled-owner cases over root/system/shell/app
UIDs, verifier status, permission combinations, user existence, cross-user access,
hidden packages and nullable query/selection targets. Allow/false/SecurityException
outcomes match, including the legacy selector's silent cross-user denial.
These are controlled owners; production verifier selection remains unproved.
A native IDomainVerificationManager endpoint now serves
queryValidVerificationPackageNames, getDomainVerificationInfo and
getDomainVerificationUserState using generated
pinned AIDL codes/reply writers. Each request captures one published native
domain/query generation. The package-list method applies approved-verifier
authorization and returns attached auto-verification packages in original
name-map order; Info applies approved-querent authorization. It rejects wrong tokens/trailing data,
unknown codes and unimplemented methods. The native publisher fixture registers
it under a test alias and covers actual Binder replies, same-process permission-owner
denial and bootstrap replacement clearing current captures (0.84s). Original ART
compares eight add/migrate package lists, including exclusion of pending/restored
records. This endpoint is not registered by guest-init under the original name;
remaining six methods and migration gates are tracked in #957. Domain approval
now has a separate retained-bridge producer for SETTINGS_API_V2 (178111421),
using the original PlatformCompat config for package name/target SDK. It is not
inferred from SDK or the collector's distinct RESTRICT_DOMAINS (175408749)
decision. Both generated transactions enforce system UID and reject missing/empty
names or negative SDK. Original ART compares each change with original
isChangeEnabledInternalNoLogging at SDK 28/30/31/36, with invalid-input and actual
foreign-UID denial. Native bridge tests prove the decisions can differ and reject
empty/trailing replies (publisher 0.85s). The native attached owner now computes positive approval levels from explicit
package-user state: absent/not installed/disabled/suspended exclude approval;
legacy ASK/ALWAYS/NEVER apply before V2 link handling; instant-app exact auto
hosts outrank verified states; verified exact/wildcard hosts outrank user
selection. Disabled link handling excludes instant/verified/selected paths.
Wildcard matching retains the original suffix comparison. Original ART's public
approval API matches 1,600 native cases across eight add/migrate states, both
V2 modes, missing users, enabled overrides, install/suspend/instant state and
ten hosts. The same-package test helper accesses original user state directly,
without reflection or changing APKs. The native query endpoint now also serves
getOwnersForDomain (2026-10-06) from the captured attached state and explicit scan user state.
Its V2 decisions come from the original compatibility bridge; capture identity
is rechecked after those calls. Positive approvals group in ascending level,
then use the shared pinned libcore TimSort with the original truncated int32
installation-time subtraction and stable case-insensitive UTF-16 name order.
The name mapping derives from pinned ICU data, with its license retained;
original ART matches all 65,536 UTF-16 unit mappings and 960 Unicode-name sort
cases (0–128 entries), including four comparator-contract rejections. Those
failures become IllegalArgumentException, as original sorting does. Original
service results match 1,600 native Owners reply byte sequences across the
add/migrate and approval cases, plus eight mixed-package/group/user/V2 queries
covering levels 1–5, case ties, hash collisions and missing settings/users.
The reply uses original DomainOwner's 0x2 overrideable flag and String16 name.
Null domains fail before authorization; empty results are non-null typed lists.
Original ART reads actual native Binder nonempty/empty Owners replies and the
null-domain exception, alongside the existing 4,000-host FD-backed Info/UserState
checks (12.50s). The publisher also checks permission denial and trailing input
rejection. The full original oracle passed (30.84s, no skips), with 488 units
passed (0.48s; five excluded by default). The original PMS remains enabled;
Method 6 now serves public link-handling changes when supplied the shared native
PackageManager Store (2026-10-06). User-selector authorization and exact attached
name lookup precede the write; null/missing names return the original name-not-found
status. It uses the same prevalidated update, inventory/generation/disk checks,
atomic persistence, capture publication and original cache invalidation as the
native daemon write path. The pending query-only factory has no writer and rejects
writes explicitly; binding the shared writer during full native PMS startup remains
open (#798). Real Binder tests cover disable/repeated-disable/enable, persisted
flags and generation/cache changes, denied callers, absent users/packages, trailing
input and outside-writer conflict with no write/publication. A malformed postcommit
cache reply returns committed=true while retaining new disk/capture state; an explicit
cache-only retry precedes further mutations. Original ART invokes disable/enable
over actual Binder and reads each published value through its original UserState
creator (13.51s). A stale publication base triggers fresh capture and authorization
before retrying; four concurrent Binder changes each publish their own generation
and invalidate the cache. Authorization-time capture changes now also retry from
fresh capture and permissions, provided the bootstrap bridge is unchanged (#963,
2026-10-06). A real Binder permission fixture publishes a competing change during
its first answer: a fresh grant commits the request, while fresh denial preserves
only the competing change. Both make exactly two permission calls and retain
matching Store/capture state. An unchanged-capture error or changed bridge still
fails explicitly. The deterministic old-code reproduction returned IllegalState
instead of retrying (0.99s); the fixed publisher passes (0.98s). Units pass (488, 0.49s; five excluded by default), as does
the publisher (0.89s). Method 9 now returns URI relative filter groups from the captured attached owner
(2026-10-06), without adding permissions or package visibility filtering. Missing/null
packages return a non-null empty Bundle; a null domain list throws only for an
attached package, with the original NullPointerException message. Requested keys
retain original ArrayMap hash/collision order and duplicate replacement. The Bundle
writer includes length-prefixed List/Parcelable values and sized stable AIDL group
and filter records. Original ART matches 36 request outcomes across four attached
states, including 32 exact success replies and four null-list errors. Six-filter
groups cover path/query/fragment, mixed patterns, Unicode and hash collisions.
Native UriRelativeFilterGroup insertion now preserves the original signed-hash
ArraySet order (#962); the hand-built parcel unit uses the original canonical order.
The first expanded oracle exposed ART's four-byte supplementary ABX strings.
Native ABX now reads both those and legacy six-byte surrogate pairs, and writes the
pinned ArtFastDataOutput form. Original ABX contains f0 9f 98 80 for the emoji;
the full original oracle passes with those group states and exact Bundle replies
(40.76s, no skips). XML tests pass (15),
as do 488 service units (0.50s; five excluded by default) and the native publisher
(0.89s), including unrestricted foreign-UID reads and trailing-input rejection.
Original ART reads the actual native Bundle and all six filter values through its
own creators (14.80s). Incoming DomainSet decoding is now available for the remaining verifier/user
mutation frontends (2026-10-06): direct sets, inline blobs and immutable/mutable
ashmem FD blobs. It preserves null/empty host distinction, deduplication and
ArraySet hash/collision order; impossible counts, invalid blob frames and short
FD backing fail explicitly. An original ART sender executes generated method 5
against a test-only decoder endpoint, verifying empty/single-host sets, a forced
small inline blob, a 4,000-host FD blob and a nullable duplicate/collision frame
(13.85s). The endpoint explicitly accepts FDs; the first fixture attempt rejected
the large transfer at the Binder node, before decoding. This establishes incoming
codec/transport behavior, not verifier-state method implementation. Native units
pass (490, 0.50s; five excluded by default). The UUID mode needed by the verifier/user mutation frontend is now an explicit
original bridge policy (generated bootstrap method 20, 2026-10-06). It asks the
original process's VMRuntime SDK and Compatibility change 263076149, the same
selection UUID.fromString makes; native code does not infer it from an APK SDK or
reuse the domain-settings V2 policy. Only system UID may ask. Native tests reject
empty/trailing replies, and the original runtime policy oracle confirms the same
boolean and real foreign-UID denial. The full original oracle passes (30.56s,
no skips), and 490 units pass (0.68s; five excluded by default). This establishes
mode ownership. Native UUID parsing now implements current/Java8 normalization,
field truncation/overflow, plus and trailing-dash rules, UTF-16 hexadecimal digits
and the original numeric error messages (2026-10-06). An original-runtime fixture
selects each mode through Compatibility's public behavior delegate, calls original
UUID.fromString and restores that delegate on exit; no reflection or patched JDK
classes are used. All 1,648 cases agree in values and errors, and all 65,536 UTF-16
Character.digit results agree. The full oracle passes (29.83s, no skips); 491 units
pass (0.51s; five excluded by default). The port retains OpenJDK notices/Classpath
exception, with pinned ICU digit data under its own license. Method 5 integration
now serves generated method 5 (2026-10-06). The endpoint accepts incoming FDs,
uses the original UUID mode with native parsing, resolves DomainSet, validates the
public state code before verifier authorization, then checks UUID/package/domain
ownership. Invalid ID and unknown host statuses do not persist or publish; absent
code returns name-not-found. Empty sets and invalid state codes retain original
IllegalArgumentException messages. A valid request applies the existing original-
compared native state transitions and cross-package user-selection revocation,
then commits through the shared Store/CAS/cache-invalidation path. Authorization
and commit capture races recapture/retry; uncommitted and committed failures stay
explicit. Native Binder tests exercise malformed UUID/state, empty/null set,
unknown ID/host, null host, denied verifier and trailing input, preserving file,
capture and invalidation count. Original ART sends 4,000 hosts by ashmem FD to the
actual DomainQueries endpoint and reads every newly published SUCCESS value with
its original Info creator (14.62s). Units pass (491, 0.51s; five excluded by default),
as does the publisher (1.00s). Runtime shared-writer binding remains part of full
native bootstrap. The native user-selection state model now mirrors the public service's two-pass
revocation (2026-10-06): existing exact selections bypass owner conflict checks;
otherwise verified/instant approval blocks enabling. Lower-priority approvals
revoke only the latest-install packages at the highest approval level, retaining
all latest-time ties. All requested domains must pass before any revocation; disable
removes hosts without priority checks. A new attached user is allocated before a
blocked approval, matching the original in-memory side effect. Original public
API comparisons agree in 120 status/state transitions across five target packages,
two users, single/multiple hosts, enable/disable, higher-owner link handling and
legacy/V2 modes (full oracle 30.67s, no skips; 491 units 0.56s, five excluded by
default). The comparison canonicalizes logical legacy maps independently of output
iteration order. This is state-model evidence; method 7 requires a nonpersistent
capture path for failed-approval allocation, before its Binder frontend can be
connected. A separate RuntimeDomainUpdate now provides that no-write publication
path (2026-10-06): the attached domain owner/query projections change while scan
settings retain the last disk domain base. The disk commit API takes a different
update type. Publication validates bridge, captured base and next generation;
stale updates return without publishing. It performs no file write or original
cache callback. Native tests retain the old capture, verify disk/Store/settings
base and invalidation count unchanged, reject a stale candidate, then commit a
normal update including the runtime URI-group change. The subsequent disk base
check and file reread pass; only that persisted update invalidates the cache.
Publisher passes (0.98s), 491 units pass (0.50s; five excluded by default), and
actual original ART Binder queries/mutations still pass (15.46s). Runtime publication
is implemented. Generated method 7 now serves public user selection (2026-10-06):
UUID/DomainSet parsing precedes selector authorization; ID lookup and captured app
visibility precede current code/host validation. The visibility step adds no duplicate
permission request. The existing original-compared model applies highest-level/latest-
install revocation. Success commits via shared Store; blocked approval publishes only
new user allocation, and an unchanged blocked state publishes nothing. Original-policy
callbacks and publication races recapture/retry. Native Binder tests cover bad UUID,
null/empty set, unknown/null hosts, missing user, denied caller, invalid ID and trailing
input, leaving file/capture/cache count unchanged. The actual endpoint's verified-host
conflict returns ERROR_UNABLE_TO_APPROVE while allocating an empty attached user in
memory: old capture, Store state and scan disk base remain unchanged. Original ART
then selects two hosts, reads selected values, and sends a 4,000-host FD set to disable;
original UserState confirms each new state (15.53s). Units pass (491, 0.50s; five
excluded by default), as does publisher (0.96s). Sized AIDL URI group/filter DTO codecs now retain nullable strings, nullable
filter elements and a nullable filter list, with default fields for short records
and skipping future fields (2026-10-06). Original creators confirm 68 read/write
roundtrips across null/empty/ordinary/Unicode filters, numeric fields, empty/null
lists and null elements, with exact reserialization. The full original oracle
passes (29.78s, no skips), as do 493 units (0.55s; five excluded by default). This
is lossless wire DTO evidence, not completed method 8. Original group conversion
preserves null filter strings, whereas the current domain/intent filter model
requires String (#964); model preservation remains open. A checked nullable DTO matcher now retains bool,
null-pattern and invalid-pattern outcomes instead of suppressing errors (2026-10-06).
Original matchData agrees in 672 cases over null/empty/ordinary/malformed patterns,
path/query/fragment and unknown URI parts, all pattern kinds and six URI forms.
A trailing opening set in an advanced glob throws StringIndexOutOfBoundsException
in the original, which the native parser previously categorized as an unterminated
set. Native checked construction now retains the UTF-16 length/index bounds error
(#965); the original oracle records that category distinctly. Full original oracle
passes (30.85s, no skips); 493 units pass (0.53s; five excluded by default). This
is matcher/DTO evidence: the domain/intent model now stores nullable filter strings (2026-10-06).
Cache and intent-filter XML reads preserve missing versus empty, ArraySet hashing
uses zero for null, and cache/Bundle writers preserve null strings. Domain updates
normalize without substitution. Domain persistence has different XML semantics:
SettingsXml omits a null filter attribute and DomainVerificationPersistence skips
that filter on read. Native domain writing/reading follows that behavior while
retaining null in the live runtime owner. Matching returns typed errors through
intent resolver, component queries, preferred candidates, visibility construction
and domain filtering; NPE/IAE replies preserve the original exception, and bounds
failures preserve the original Binder transport status.
The original 672-case matcher corpus now also goes through real model groups; full
oracle passes (33.42s, no skips), 496 units pass (0.52s; five excluded by default),
publisher passes (0.98s) and actual ART Binder passes (25.61s). New regression cases
retain null/empty Bundle/XML metadata and reject a nullable matcher resolver query.
Generated method 8 now decodes a retained lazy Bundle after URI-agent permission
checks (2026-10-07), returns early for an empty bundle even with no package, and
looks up the exact attached name before applying keys in ArrayMap order. Invalid
domain keys are ignored; null/wrong-typed/empty lists remove that key. Sized group
and filter DTOs convert without nullable-string substitution. Changes use runtime-
only publication, with no Store write or cache callback; an error after earlier
keys retains those runtime changes. Native Binder tests confirm null group metadata,
removal, denied callers, framing rejection, empty/missing-name behavior and unchanged
file/Store/disk base/invalidation count. Original Bundle inputs cover twelve empty,
wrong-type, null/empty list, nullable DTO, CharSequence and null Parcelable-name forms. Full original oracle passes
(30.21s, no skips), units pass (496, 0.67s; five excluded by default), publisher passes
(0.96s), and actual original ART invokes the setter then reads action/numeric/null
filter fields with its own creators (15.45s). A stub putString declaration initially
failed pinned-image linkage; it now belongs to BaseBundle, as original does.
All nine domain transaction paths are present, but broad Bundle type handling,
exact conversion/domain-error replies (#964/#966), service CTS and native startup
writer binding remain unproven. Owned lazy Bundles now retain relative Binder object
offsets alongside bytes (2026-10-07), allowing unrelated IBinder values to decode
as typed-getter mismatches. A prefixed Bundle unit verifies offset rebasing, a later
key and call trailer. Original service oracle removes the URI key for Binder input
without scheduling a write; actual ART sends the Binder plus a nullable URI group
and confirms removal and the later group's survival (17.15s). Full original oracle
passes (31.24s, no skips), 497 units pass (0.50s; five excluded by default), and
production/final host builds pass. URI Bundle CharSequence values now use the
existing TextUtils span reader, including arrays and null text. Four original
Parcel inputs (ForegroundColorSpan, an array, null text and a non-plain kind)
produce the original typed-getter mismatch; the original service removes the
URI key without a persistence write. Full original oracle passes (29.85s, no
skips), 497 units pass (0.52s; five excluded), and actual original ART sends a
styled Bundle to the native setter while retaining another URI group (15.60s).
The image/template build passes (9 rebuilt, 33 fresh, 54.7s). URI-group DTO
conversion now returns the original NPE messages for a null group, filter list
and filter element. A three-case original constructor oracle compares exact
messages; actual ART receives the matching Binder NPEs and rereads the unchanged
URI group after all three failures (15.53s). Full original oracle passes (30.90s,
no skips), 497 units pass (0.57s; five excluded), and the production build passes
(3 rebuilt, 39 fresh, 1.3s). A null Parcelable class name in a URI list now
retains the null element, matching original creator behavior, and continues
reading a following normal group. The original oracle verifies both list forms
and the service's NPE with no group removal or settings write. The added input
reproduced a native typed-getter mismatch before the fix; full original oracle
now passes (32.12s, no skips), 497 units pass (0.57s; five excluded), and actual
ART sends the null-named Parcelable and receives the original NPE while retaining
the group (15.29s). Production build passes (3 rebuilt, 39 fresh, 1.3s).
A three-domain Bundle inserted in reverse order now verifies partial updates on
a null-group failure: the earlier signed-Java-hash key changes, the failing key
retains its prior group, and the later key is untouched. Original service
oracle confirms no persistence request; native publication advances one version,
retains the previous capture and leaves file/Store/disk-base/cache unchanged
(1.15s). Full original oracle passes (41.19s, no skips), actual ART sends the
partial update and reads the same outcome (15.78s), and production build passes
(42 fresh, 0.3s). These are conformance checks of the existing runtime-only
publication. Matcher errors now retain the null pattern kind and expose the original Java
exception class/message; null literal reports Object.equals, while the other
null pattern paths report String.length. The original matching corpus expands
to 1,680 cases, including six malformed advanced patterns, and compares exact
classes/messages alongside results. Visibility construction retains the typed
matcher failure rather than replacing every error with a generic NPE; its
NPE/IAE replies use the original category/message, and failed construction
retains the prior resolver. Bounds errors cannot be serialized by original Parcel. Original Java Binder
lets them escape to JNI, which returns UNKNOWN_TRANSACTION; native visibility
construction now returns that transport status too.
Ordinary intent query paths now retain typed matcher failures through component
search, preferred activities, domain filtering and safer-intent enforcement.
The shared shadow/native Binder query frontend serializes the original NPE/IAE
instead of reporting these errors as NotModelled. Non-serializable bounds
failures now return UNKNOWN_TRANSACTION from native PackageQueries. Shadow
answers now retain Answer::Status through intent queries and visibility
construction, allowing the existing comparator to compare TF_STATUS_CODE
replies instead of counting these paths as not modelled. A query test covers activity,
service, receiver and provider queries, intent/service resolution, and a foreign
app's explicit activity query through safer-intent checks, for null literal,
prefix and advanced patterns and a malformed advanced pattern. Full original
oracle passes (31.96s, no skips), 499 units pass (0.64s; five excluded), and
production build passes (3 rebuilt, 39 fresh, 1.5s). A real original ART Binder
callback throws a StringIndexOutOfBoundsException and returns UNKNOWN_TRANSACTION
(-74) to native; a following IAE callback succeeds, proving the connection
survives. Actual ART then calls native PackageQueries against controlled parsed
metadata: bounds produces transact=false with an empty reply, while malformed
advanced pattern returns the original IAE/message (16.55s). Resolver tests also
cover transport status across all six query/resolve methods and explicit
safer-intent matching, and visibility-construction bounds failures. Full original
oracle passes (32.23s, no skips), 499 units pass (0.67s; five excluded), and
production build passes (3 rebuilt, 39 fresh, 1.5s). Shadow bounds tests now
assert status answers from all six query/resolve methods, explicit safer-intent
matching and visibility construction; the comparator's status-reply comparison
also passes. Current units pass (499, 0.53s; five excluded) and host build passes
(3 rebuilt, 10 fresh, 15.0s). The original ART integration was not rerun for this
shadow-only change; its preceding 16.55s result remains the native transport
proof. Original XML persistence is now verified for null, empty and ordinary
filter strings across four owner cases: writing succeeds and retains three live
filters; restoring/re-writing omits the null filter while preserving empty and
ordinary strings. The added oracle reproduced the previous native reader's extra
null filter (three instead of two). Native XML writer no longer rejects null;
scan settings keep the read-back XML projection while the live owner retains
nullable filters, preventing the next disk write from failing its base comparison.
Native publication verifies both projections, old capture immutability, sequential
writes, concurrent writes and committed-error publication. Full original oracle
passes (30.90s, no skips), publisher passes (1.12s), 499 units pass (0.55s; five
excluded), actual ART Binder regression passes (15.97s), and production build
passes (3 rebuilt, 39 fresh, 23.4s). Nullable metadata/matching compatibility
tracked by #964 is verified; full domain/PMS activation remains gated below.
URI setter key errors now match original isValidDomain: a null key returns the
exact String.length NPE; an empty key produces the original StringIndexOutOfBounds
transport outcome, UNKNOWN_TRANSACTION, instead of a synthetic IAE. Original
service and actual ART sender tests use reverse-inserted Bundles to confirm that
a preceding negative-hash domain changes before the failure, while a later domain
is unchanged. Native publication also verifies one epoch per partial change and
unchanged disk/Store/base/cache (1.13s). Full original oracle initially failed in
APEX notification with SIGKILL (#902), then SDK data setup with ENOSPC (#903,
host available 1.9GiB). Removing only this task worktree's debug/release incremental
caches increased available space to 5.7GiB; the next full oracle passed (29.24s,
no skips). This is not a fix for either intermittent environment issue. Actual
ART Binder passes (15.85s), 499 units pass (0.51s; five excluded), and production
build passes (3 rebuilt, 39 fresh, 1.6s). Other #966 generic type/error cases and
full native PMS/facade/CTS/app gates remain open. URI list Parcelable class
validation uses immutable bootclasspath DEX type relations captured with the
native scan/query context; no class initialization or guest reflection is added.
Missing classes and non-Parcelable classes return the original BadParcelable
category/message, while existing unrelated Parcelables produce the typed-getter
mismatch. Twenty original lazy-Bundle cases cover the same ten class names as both list
elements and top-level Parcelable values: missing classes, String, filter DTO,
Bundle, normal group DTO, slash names, primitive/object arrays, absent array
components and invalid array descriptors. The top-level path now checks class
availability/Parcelable implementation before rejecting the ArrayList type,
instead of treating every Parcelable value as a mismatch. Original service and
actual ART native Binder tests verify ten class cases, including unchanged state
on error and removal on mismatch (17.40s); original service schedules no settings
write. Full original oracle passes (30.89s, no skips), 499 units pass (0.49s; five
excluded), and production build passes (3 rebuilt, 39 fresh, 1.1s).
Unconfigured class metadata/unsupported creators fail explicitly. Serializable
values now preserve null-name behavior and malformed ObjectInputStream header
errors in both top-level and list-element forms. Twelve original cases show
that this Bundle path reads the stream before resolving/checking classes: even
an unknown name with a malformed stream yields the original IOException-based
BadParcelable message. An initial class-before-stream implementation failed that
oracle and was replaced. Six original service/actual ART cases verify exact
error messages, unchanged groups on I/O/NPE failure, and group removal for a
null top-level Serializable; original service schedules no write (18.12s).
Full original oracle passes (29.15s, no skips), 499 units pass (0.53s; five
excluded), and production build passes (3 rebuilt, 39 fresh, 1.2s). Valid serialization now reads short/long modified-UTF strings and the pinned
libcore ArrayList descriptor, size field, compatibility capacity block, null/string
items and known references. Eight original ObjectOutputStream cases verify string,
empty ArrayList, null-item ArrayList and string-item ArrayList in both top-level
and list-element forms. Original typed getter retains a serialized ArrayList's
string item; service conversion then throws ClassCastException, whose native
transport outcome is UNKNOWN_TRANSACTION. Null-item lists retain the original
constructor NPE; wrong list-element object types remain typed-getter mismatches.
Original service and actual ART verify all eight outcomes, error-state preservation
and successful group removal (22.95s); no original settings write is scheduled.
Full original oracle passes (30.88s, no skips), 499 units pass (0.50s; five excluded),
and production build passes (3 rebuilt, 39 fresh, 1.3s). Other object schemas,
noncanonical serialization forms, creators and malformed Bundle behavior remain
#966 and fail explicitly where unsupported. Class metadata now comes from the request's retained domain capture rather than
an endpoint constructor argument. Context.with_boot_classpath loads the native
scan image's boot class relations, and query/domain publications retain the same
immutable metadata; a publication test asserts identity across an update. The
ART fixture's separate capture path also supplies its image metadata. 499 units
pass (0.55s; five excluded), publisher passes (1.11s), actual ART Binder passes
(24.31s), and production build passes (3 rebuilt, 39 fresh, 21.5s). The initial
ART run failed with SIGKILL (#902); no cause or environment fix is claimed.
Production first-boot orchestration/service registration and full domain/PMS
conformance remain #957/#798; original services stay active.
