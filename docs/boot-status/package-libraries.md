# Native libraries, ABI selection and signatures

[Boot status](../boot-status.md) · [PackageManager evidence](packages.md)

`NativeLibraryPaths` derives paths after ABI selection from the code/base path,
actual code-directory status, preferred image ABI and installation library root
(#810). It ports monolithic/cluster, system/updated-system, partition/APEX,
primary/secondary ISA and legacy app-lib rules; non-bundled monolithic paths do
not consult the ABI. An unrecognized bundled root requires a canonical guest
source from the filesystem owner; absent/invalid inputs reject before package
mutation. `apply` writes the validated paths to the native parsed package.
A disposable original-PMS runtime compares 72 path/system/update/selected-ABI
combinations with original PackageAbiHelperImpl, then checks the actual GSF paths
and propagates the calculated root into its accepted setting candidate. Existing
24 shared-UID sequences, 48 library cases, manifest/constructor/update/time checks,
Settings launch and owned cleanup pass too (2026-10-03, 74.03s). Java original API
linkage passes (13.7s), all 183 package unit tests pass (11.55s), and focused path
coverage checks partition roots, unknown-root/invalid-ABI rejection and secondary
paths. `BundledAbis` now selects primary/secondary ABIs from the selected image's
unpacked library inventory and ordered 32/64-bit ABI lists, preserving the
preferred ISA and reporting both-ABI/non-multiarch packages without discarding
either ABI. Missing/unreadable inventory inputs reject before mutation. The
same runtime compares four image apps with real arm64 libraries and an original
app removed by the overlay against original PackageAbiHelperImpl, then derives
GSF ABIs and paths before accepting its setting metadata. Native inventory reads
the actual derived image used by that boot, not the original image whose removed
libraries differ. Unit coverage also checks monolithic/cluster, 32/64/both/neither,
preference, multiarch and error branches. Extraction/alignment,
shared-UID lifecycle integration and complete boot-scan wiring remain #810/#702;
native PMS is not activated.

`SharedUserAbi` ports original primary-ABI selection and application separately:
the scanned package takes precedence, updates skip their retained setting,
otherwise the first ABI-bearing member in owner-supplied ArraySet order selects
the ABI. ISA conflicts retain package/required-owner diagnostics rather than
discarding an ABI. Application updates only ABI-less settings and the scanned
package, preserves secondary ABIs and existing parsed members, and returns changed
code paths for subsequent dex/installation work. A disposable original-PMS boot
compares selection, settings, scanned ABI, retained parsed ABIs and changed paths
with original PackageAbiHelperImpl and ScanPackageUtils in 60 cases, including
updates, ISA aliases/conflicts, absent/loaded parsed members and no required ABI
(2026-10-03, 72.67s). All prior runtime checks, Settings launch and owned cleanup
pass; 185 package unit tests pass (2.99s), focused ABI tests pass, and Java image
API linkage passes (13.2s). These helpers do not establish the full boot owner's
membership order, run dex/installation side effects or activate native PMS;
boot and install lifecycle integration remains #810/#702.

`ZipNativeLibraries` reads base and split APK inventories through the native
filesystem owner and ports original NativeLibraryHelper.findSupportedAbi:
the best supported-list index across APKs wins, with distinct no-native-code and
no-matching-ABI results. Native candidates follow ApkParsing's path length, safe
filename and no-subdirectory rules, including non-.so files; the JNI's pinned
RenderScript filename rule is preserved. Malformed ZIPs, NUL entry names and
unreadable/unmapped code reject explicitly. A disposable original runtime
compares 17 newly generated ZIP archive groups (four ABI lists, split unions,
safe/unsafe/nested/long names, RenderScript and NUL rejection), then compares
actual unchanged APK inventories of four image apps with original
NativeLibraryHelper. All prior runtime cases, Settings launch and owned cleanup
pass (2026-10-03, 78.16s); 187 package unit tests pass (3.04s) and Java image API
linkage passes (16.0s). This owns inventory matching; extraction/alignment and
boot/install side effects remain #810/#702. Original PMS still runs.

`AbiPolicy` reads ordered supported ABIs, the image's multiarch-match aconfig
flag and reported native-bridge ISA properties; absent image policy rejects.
`PackageAbis` ports multiarch 32/64 selection and preference, SDK-35 native-only
matching, override semantics, RenderScript's 32-bit requirement and native
shared-library rejection. Rejections preserve original install codes/messages.
`Apks::native_library_scan` stages this selection, uses bundled inventory only
for a non-updated system package with no primary ABI, and calculates final
native paths without mutating an erroneous input. It reports required extraction;
`apply_metadata` commits metadata after the side-effect owner has completed
required work. A disposable original runtime matches ABI decisions and full
error codes/messages in 240 combinations of ZIP inputs, multiarch, preference,
SDK, overrides and shared libraries. The combined factory derivation agrees with
original helper calls on four unchanged image apps; GSF's ZIP decision and
combined metadata feed the accepted setting. Disappearing APKs reject unchanged.
All prior runtime checks, Settings launch and owned cleanup pass (2026-10-03,
80.20s); 190 package units pass (3.45s), including native-bridge filtering,
and Java image API linkage passes (16.3s). Extraction/alignment,
full boot selection/publication and install side effects remain
#810/#702; native PMS is not activated.

`AbiScanContext` now selects ABI lifecycle inputs: normal rescans reuse retained
ABIs, first boot/upgrades, prior stubs and missing settings rederive; installs
retain compilation ABIs and moves reuse settings. APEX libraries stay with
apexd. The validated platform package uses the VM owner's primary ABI after path
calculation, retaining secondary ABI and path ordering. Setting enrichment writes
primary/secondary ABI, normalized override (`-` clears it) and legacy root.
`SigningScan::finish_native_library_metadata` validates accepted identity/UID/
signer/setting state, stages the lifecycle result and commits parsed/setting ABI
metadata together. Required extraction rejects until its owner has completed it;
typed selection/input errors and multiarch diagnostics reach the caller. The
disposable original runtime compares 96 lifecycle combinations with original
helper/setter routes (2026-10-03, 80.44s), including system/update origins, clear
override, saved/stub/missing/move/compiled/APEX and platform-ABI ordering. Native
reuse/APEX cases use an unreadable inventory mapper, proving they do not reopen
APKs. Accepted GSF metadata receives the requested arm64 ABI and override through
the signing owner; unreadable code and stale candidates preserve owner state.
All earlier runtime checks, Settings launch and owned cleanup pass; 192 package
units pass (3.00s), and Java image API linkage passes (13.5s). The runtime uses
original ABI/path/setter APIs, not the complete original ScanPackageUtils entry
point. Full boot/install selection, extraction/alignment, membership effects and
snapshot publication remain #810/#702; native PMS is not activated.

`NativeLibraryInstallPolicy` now inspects selected-ABI ZIP entries using the
guest page size and original NativeLibraryHelper admission rules (2026-10-03).
Direct APK mapping requires stored, page-aligned entries; 16 KiB compatibility
can extract 4 KiB-aligned entries unless disabled by the device or manifest.
Debuggable `wrap.sh` always requires extraction. Local-header corruption,
encrypted entries, inconsistent stored lengths and NUL names reject.
`Apks::native_library_install_plan` checks all base/split APKs before returning
their extraction decisions. `NativeLibraryInstallPolicy::copy_to` now extracts
selected entries into the caller's checked native directory: size/CRC/mtime
matches reuse the existing regular file; changed files are decoded and CRC
checked into an exclusive temporary file, synced, assigned ZIP modification
time, 0755 mode and guest ownership, then renamed. Failures preserve the old
file and remove temporary output; installation error codes remain typed.
DOS time conversion requires the guest clock owner, avoiding host timezone
assumptions. APKs remain read-only. Package units pass (203, 3.17s), including
corrupt-payload rollback, metadata and reuse. The disposable original runtime
matches admission errors, extraction content/mtime and repeated-copy reuse in
48 combinations at 16 KiB guest pages (2026-10-03, 84.27s); all earlier checks,
Settings launch and owned cleanup pass. Java image API linkage passes (14.2s).
`Apks::native_library_alignment` selects the original supported 64-bit ABI over
the base/split union, applies the root's ISA rule, and combines pinned ZIP/ELF
page-compatibility flags. It inspects APK offsets when extraction is disabled
and extracted files otherwise; compressed direct entries, unreadable/truncated
headers and offset overflow return errors. Non-64-bit ELF classes and non-LOAD
segments follow the original diagnostic's rules; this is not loader validation.
The same runtime matches 60 alignment cases, including split aggregation and
error precedence, missing files, malformed program headers and ISA paths.
`PageSizeCompatPolicy` reads the required image aconfig input, applies the
16 KiB gate, gives positive manifest flags precedence and excludes
system/APEX/platform or 32-bit-only scans from alignment inspection. Diagnostic
errors preserve saved flags and reach the caller. `Package::set_page_size_compat`
matches the original OR and settings-override toggle semantics with checked
0..127 values; settings XML reads use the same check. The original setter
matches 910 seed/mode cases, including invalid values and full error messages.
`SigningScan::finish_page_size_metadata` stages this policy after accepted
identity/UID/signer validation and commits setting flags; invalid values and
stale candidates reject. The runtime exercises accepted GSF metadata with the
actual image policy; unit tests cover exclusions, failure preservation and
invalid persisted settings. This does not exercise the complete original
ScanPackageUtils entry point.
`Apks::copy_native_libraries_for_supported_abi` and
`copy_native_libraries_with_override` now orchestrate ordinary-storage package
copies over a held base/split union. They select supported-list preference,
create the native root/ISA directory and copy APKs in input order. Multiarch
copies 32-bit before 64-bit and reports ignored overrides; single-ABI copies
apply clear/explicit overrides and RenderScript policy. Missing/mismatched ABIs
retain the original helper's distinct return codes and wrapper handling.
Writable roots, guest ownership, ZIP clock conversion and existing-directory
restorecon come from their owners, independently of APK read mapping. Directory
failures propagate; unresolved final symlinks require filesystem-owner resolution.
The same runtime matches 64 layout/multiarch/override cases with original helper
return codes and complete directory/file trees, bytes, modes and timestamps,
including split overwrite order. Unit tests cover directory creation metadata,
existing-mode preservation and restorecon failure.
`SigningScan::finish_native_library_install` now completes required ordinary-storage
copies before committing accepted ABI/path settings. It checks the retained
identity/UID/signer candidate and binds the writable guest root to the derived
path before writes; copy flags come from parsed metadata. Extraction ABIs retain
32-before-64 ordering before the platform ABI override. Typed failures preserve
the accepted setting and report both the manager error and the native copy cause.
The disposable runtime verifies stale candidates, missing completion, root mismatch,
corrupt compressed payload cleanup and successful copy followed by metadata commit
using generated ZIP seam inputs; this is not a complete signed APK install or the
original full scan entry point. The expanded runtime passes in 81.47s, including
earlier original helper comparisons, Settings launch and owned cleanup; all 286
aim-services unit tests pass. A failed copy can retain created directories or earlier
successful files, as the copy helper does; whole-install rollback remains with the
install owner. Incremental copies, production filesystem/clock owner delivery and
boot/install publication remain #810/#798/#702; native PMS is not activated.

`SigningScan::finish_scan_metadata` now stages accepted ABI/copy, page-size and
code-time/version metadata through one completion path. It validates the current
candidate and required image page policy, returns copy reports and both ABI and
alignment diagnostics, and accepts the staged settings only after all stages
succeed. Factory/saved reuse needs no writable destination; required extraction
still rejects without one. Page alignment now binds handle flags to the parsed
package and its root to the accepted setting's legacy native path (#811).
The runtime verifies compressed extracted ELF alignment despite contradictory
caller flags and a divergent parsed root, direct-mapping and missing-file
diagnostics, copy-then-code-time failure preservation, and successful copied and
saved-ABI completion. All 288 aim-services units pass (3.25s); the expanded original
runtime passes (83.02s), with prior component comparisons, Settings launch and
owned cleanup. Generated ZIP completion tests isolate these seams; they do not
prove a complete signed APK install or the original full ScanPackageUtils entry
point. Files copied before a later error remain with the install cleanup owner.
`finish_application_metadata` now completes factory-test and final public/private
ApplicationInfo flags. Factory mode comes from the boot owner and requires the
exact requested FACTORY_TEST permission; an old factory flag is cleared otherwise.
Flags are recomputed from the adjusted parsed package and updated-system state,
replacing retained bitfields. The accepted owner rejects stale candidates and
refreshes a retained shared UID member's removal inputs without re-ORing cached
group flags. The completion path includes this stage after code metadata.
Original PackageImpl/PackageInfoUtils/SettingBase APIs match 16 factory/permission/
old-flag/updated-system cases. All 289 aim-services units pass (3.71s); the expanded
runtime passes (84.77s), including earlier checks, Settings launch and owned cleanup.
The Java image API linkage build passes (13.8s). This checks the final flag helpers,
not the whole original scan entry point. System, live-install, retained-setting
and original-name candidates now reconcile signing without first shared-UID
membership admission (#812). Final application metadata admits new members with
their completed flags inside the staged scan owner; later key-set, registration
or seInfo failures cannot commit membership or UID allocation to the caller's
base. Retained members still refresh removal inputs without re-ORing cached
flags. The original-APK scan fixture covers empty and populated live-install
groups, final factory flags, removal and late key-set failure, alongside the
existing system allocation/failure cases. These are host scan checks; no guest
boot or CTS was rerun (2026-10-28). DONT_KILL code retention remains #807;
complete installation and native conformance acceptance remain #702/#798.

`Store::commit_native_library_metadata` now persists completed scan ABI/path
metadata for retained active and disabled-system packages through the existing
ABX backup/reserve owner. Active packages also persist page-size compatibility;
the pinned disabled-system writer does not write that field. Optional values
are removed when cleared, including the old `requiredCpuAbi` fallback. The writer
rejects package additions/removals, UID/signer/code-path and unrelated changes,
invalid page flags, duplicate owners and concurrent document changes before
writing. Unit tests verify typed values, cleared attributes, retained unknown
nodes and no mutation on rejection; all 288 aim-services units pass (3.10s).
An explicit stopped-volume write and original-PMS reboot passes (17.85s): an
actual arm64 package retains its ABI/library paths and native-written page-size
settings; its install-only ABI override is cleared by the original ordinary-boot
scan, as ScanPackageUtils specifies. All original package UID/code/signers,
shared users and key sets survive, and Settings launches. This is persisted
metadata compatibility, not native boot ownership or complete install publication
(#798/#810/#702).

`SigningScan::finish_metadata` now completes timestamp/version/volume metadata
for a current accepted setting candidate (2026-10-03). It checks the retained
setting, identity, UID, signer and leaving status before mutation; stale or
unreconciled candidates reject unchanged. The scan clock and verified-code
owner supply timestamps. `Apks::scan_file_time` now reads the monolithic
code path's Unix modification time or the maximum base/split APK time for a
cluster, in milliseconds; it does not use the cluster directory's timestamp.
`finish_code_metadata` requires matching parsed/accepted code paths, reads that
input and finishes metadata with ScanClock policy. Unreadable/missing code
returns an explicit error without changing the candidate; full reconciliation
still owns code removal. A disposable original-PMS boot (2026-10-03, 48.08s)
loads the native GSF parser entry through original PackageCacher and invokes
original getLastModifiedTime: its actual file time matches native output and
becomes the accepted first-install/last-update/last-modified metadata. The test
also checks unreadable-input rollback, Settings Status: ok and owned cleanup.
A filesystem unit test checks monolithic/pre-epoch fractional times, cluster
maxima, ignored directory timestamps and missing/null inputs. Java API linkage
passes (13.9s), and all 181 package unit tests pass. These original timestamp
comparisons cover available code, not removed-code lifecycle behavior.
Earliest first-install time excludes zero and follows
the original Long.MAX_VALUE sentinel. A zero current clock uses file time for
new installs, or updates last-update time only for changed system-directory
code; a nonzero clock honors the original explicit update-time policy.
USER_ALL modifies only existing explicit user states. Parsed long version,
volume UUID (including clearing it), debuggable/base revision and system
install-source orphan state are applied without changing UID or libraries.
Two unit tests cover clock/system/update branches, signed timestamp and
version boundaries, empty/all-user targets and unrelated user-state retention.
The verified-signer scan test rejects stale metadata without mutation and
finishes an accepted data update; all eight explicit scan tests pass (5.73s).
Eight original-image DEX policy tests pass (0.08s), now pinning inspected
ScanPackageUtils.scanPackageOnly and PackageStateUtils earliest-time code.
This is candidate metadata evidence, not an executed original scan/OTA or
native activation. Complete scan-policy/ABI integration, code/version selection, scan-clock
and boot-pipeline wiring, persistence, side effects and query publication remain
#804/#707/#798. Live DONT_KILL installs need retained
old-code-path lifecycle ownership (#807); no live-install support is claimed.
`SigningScan::apply_new_system` now connects new-system UID preparation,
setting construction, INSTALL shared-UID authorization, ordered lineage merge
and signer commit. Successful candidates return their signed settings, parsed
identity and initial user states. Failure leaves package/user state unchanged;
rejected independent slots are released with the original allocation cursor,
and a rejected new shared group remains allocated until final pruning. Eight
explicit original-APK scan integration tests pass (2026-10-02): real GSF and
framework code initialize their original declared groups, and labeled synthetic
policy/signer candidates check unrelated-member rejection, prior-record
preservation, first OTA replacement, API <=29 rejection versus newer fatal
mismatch, group pruning and retry IDs. Physical data paths reject before
allocation. New static libraries also pass the pinned declaration constraints:
target SDK, instant status, original names, dynamic libraries, shared UID,
components, permission declarations, attributions, protected broadcasts and
overlay target. `Registry::latest_static_setting` selects the greatest
nonnegative declaration version strictly below the incoming version and looks
up that declaration's package setting, without falling back to an older
setting when the selected one is absent. `SigningScan` now owns the declaration registry, initialized from SystemConfig
and extended only by accepted records. Its initial-scan `apply` uses prior
accepted declarations for this signer selection, retains the target's
UID/settings and selects the request's disabled original. `apply_with_disabled`
requires a matching verified disabled record for an updated-system dynamic
provider and admits only library names declared by that original. Existing
built-in/dynamic entries retain their declarations. Signatures, group markers
and the registry commit together after all fallible declaration work succeeds;
a failed new declaration publishes neither settings nor library state and
retains the original UID cleanup cursor.
A labeled synthetic static-library policy test uses verified original GSF and
framework signer material: data-origin mismatch rejects without mutation,
system-origin mismatch follows the explicit OTA diagnostic, rotation accepts
the real lineage's installed-data capability, revocation rejects, and unrelated
versions/disabled originals remain unchanged. The same explicit scan suite
now also builds the owned registry from accepted versions in order, checks
registration failure/retry UID cleanup, missing/mismatched disabled-record
rejection, updated-system declaration filtering and built-in preservation.
All eight explicit original-APK scan tests pass (2026-10-02), alongside six
original-image DEX policy tests and 181 package unit tests. These are scan
candidates; complete scan enrichment, owner inputs and registry dependency
resolution, removed-package reconciliation, full pipeline
failure/side-effect cleanup, persistence and query publication remain under
#702, #707, #803, #806 and #798.
`SigningScan::apply_original_system` now adopts an eligible unscanned
original system package (2026-10-03, #804): declarations are considered in
reverse order; non-system, already scanned and incompatible shared-UID
originals are skipped, and an existing authorized rename uses the saved
identity path instead. The constructor clones the original setting and
explicit supplied user states, preserves UID, MIME groups, install source
and key sets, and updates code/ABI/version/flags/domain metadata with unknown
initial package signatures as pinned Settings.createNewSetting does.
Signer/group and library reconciliation precede committing the copied
setting and renamed map. Missing user-state inputs and declaration failures
leave the entire candidate unchanged; a normally scanned shared member
establishes the original -104 rejection for an unrelated adoption signer.
The eight explicit scan tests pass with verified original GSF/framework
signers and labeled synthetic adoption declarations/metadata; seven
original-image DEX policy tests pin selection and construction, and 164
package unit tests pass. APKs are unchanged. This does not demonstrate a
real original-package OTA or activate native PMS: complete image/data scan
selection, ownership replacement, disabled-setting construction, transfer
side effects, user-state publication and persistence remain #804/#707/#798.
Saved signing reconciliation and UID conversion persistence are verified below.
`scan::Identity` selects manifest/internal/real names with the pinned
static-library version suffix and declared system-package rename rules
(#804). Persisted scan inputs reject a saved name different from the
selected identity; full APK signature validity alone does not authorize
that identity or its UID. An explicit disposable original-PMS boot
(2026-10-02, boot completed) supplies the actual display density and scans
all 243 active APKs plus disabled originals through native parsing and
full signature verification. Every active selected internal name and UID
matches the original saved state, including static library names distinct
from their manifest names. Original-image tests cover the mismatched-name
failure without mutating settings. After signature verification,
`Identity::apply` now changes the parsed package's internal name and the
owning package of all seven top-level component kinds as original
PackageImpl.setPackageName does. An explicit original-runtime fixture
populates the original ComponentName cache before renaming and compares
all resulting package/component identities, unchanged manifest/class names
and main-component process names with native records. Java linkage and
all explicit scan/runtime tests pass; all 181 package unit tests
pass. Every active parsed package now carries its selected internal name.
`sign::History` now compares verified and persisted certificate histories
with the pinned SigningDetails capability, ancestor and exact multi-signer
rules. Its existing-package gate accepts installed-data capability,
reverse rollback capability or an owner-authorized ancestor rollback.
An explicit original-runtime matrix compares 486 combinations of unknown,
single/multiple signers, ordering, granted/revoked lineage capabilities and
rollback direction; every result matches original SigningDetails.
On the disposable original-PMS boot (2026-10-02, boot completed), all 243
fully verified active APKs pass the normal existing-package signing gate
against their saved certificates. All 181 package unit tests and Java
linkage verification pass. The shared UID join gate distinguishes new
installs, updates and system scans, including lineage capability revocation
and every existing member. An explicit original-runtime matrix of 2,187
candidate/group/member/join-type combinations matches
PackageManagerServiceUtils; every active shared-UID APK on the same boot
passes the update join gate against its saved group. `has_common_ancestor`
rejects overlapping histories that diverge before a shared signer; all 144
pairs of 12 histories match original SigningDetails, including shortened
histories, equal signers with different ancestors and unknown/multiple
signers. `scan::Inputs::load` now applies the normal saved-package gate,
known disabled-system signature gate and saved shared-UID membership/
divergence gates after APK integrity verification. All 243 active APKs on
the disposable original-PMS boot pass this connected path. Explicit
original-image tests reject a fully signed GSF APK against unrelated saved
package and disabled-system certificates without mutating settings. These
are normal signature gates. `SigningDetails::merge_lineage_with` now
merges partial histories with self/other/restricted capability rules and
preserves the original unchanged-instance signal. The shared UID owner
merges an authorized candidate with other parsed members using restricted
capabilities only when the first merge changed the group. An explicit
original-runtime matrix with real DER certificates matches 507 two-history
merges and 2,197 group/candidate/member merges, including capabilities,
scheme versions, key counts and the changed signal. All 16 restored groups
retain their saved signing records when the verified active members are
merged. Invalid saved certificates reject the merge without changing the
group. The shared UID owner now carries the original per-scan
`signaturesChanged` state. Normal reconciliation initializes it to false;
commit initializes unknown group signatures without overwriting existing
signers. A physical-system signature failure can establish a new group
signer only before the first check, or after passing the SYSTEM join rule;
/data code is rejected. Inconsistent later system members produce a
reconcile rejection at first API <=29 and a fatal system error above 29.
An explicit original-image test pins the inspected ReconcilePackageUtils
and Settings commit DEX branches, including that API boundary and null
signer initialization. Three explicit native scan tests pass; real GSF
and platform certificates exercise initialization, first/later OTA cases,
/data rejection, snapshots and error atomicity. Scan records retain their
physical origin independently of saved FLAG_SYSTEM. `scan::SigningScan`
now wires normal authorization, shared lineage merging, OTA state and
initial signer commit for already-saved APK identities in caller-supplied
order. Before signature reconciliation it applies the pinned manifest shared
UID selector: an existing member retains its declared group while leaving,
and an already independent package ignores a leaving declaration. A changed
or removed group requires replacement UID allocation and is rejected by this
saved-identity phase (#804), including system-directory records. Its
candidate settings retain UID ownership and metadata; each
record finishes all fallible work before updating package/group signatures,
and later rejection or fatal mismatch leaves prior candidate commits
intact. `Inputs::load_verified_code` provides integrity-verified records
for this phase without granting saved signer/UID authorization; `load`
retains the normal-gate diagnostic. Six explicit native scan tests pass,
including sequential initial/OTA cases and rejection of /data replacement,
tampered origin and UID changes, changed/missing manifest groups, and
retained versus already-left shared UID declarations. The signer-mismatch
sequence uses an explicit synthetic signer candidate with an unchanged
manifest. On a disposable original-PMS boot, all
243 active saved APKs pass SigningScan in supplied persisted-record order;
all package metadata and 16 saved group signatures/UIDs remain unchanged,
with verified serialized keys supplied for package records. This is a
candidate signing phase, not the complete image/data scan order or query
snapshot publication. Candidate shared UID migration now implements the
pinned single-user conversion: an accepted active member must be leaving,
and at most one disabled version may remain, itself parsed and leaving.
With the image's BEST_EFFORT policy selected explicitly, both versions
become independent under the same app ID, the group is removed, and the
UID-slot owner becomes the package without moving the allocation cursor.
NEW_INSTALL_ONLY remains the default and leaves existing groups intact.
Six explicit scan tests cover unparsed/non-leaving members, absent or
non-leaving disabled code, multiple members, policy selection, unchanged
metadata, snapshots and preserved allocation. An original-image DEX test
pins the three inspected eligibility/conversion methods. `Store::commit_shared_uid_migrations` now persists owner-authorized
single-member conversions together with signing state. It switches active
and disabled records from sharedUserId to the same numeric userId, removes
the group, and rebuilds certificate definitions/references after removal.
Unrelated XML nodes and package metadata survive; partial conversions,
remapped IDs, empty/multiple-member group deletion and cleared retained
signers reject before writing. All 181 package unit tests pass. A real
signed APK fixture is installed and updated by original PMS, native-parsed
and integrity-verified, reconciled and migrated under BEST_EFFORT, then
written while that disposable original PMS is stopped. On reboot original
PMS retains the migrated UID (10213 in the recorded run), all 244 package
UID/signature records and the other 16 groups; Settings launches. Main and
reserve bytes match and owned data/process cleanup completes. The signed fixture now requests READ_CONTACTS and READ_CALENDAR. Original
permissionmgr grants contacts with USER_SET and denies calendar with
USER_SET/USER_FIXED; original AppOps sets RUN_IN_BACKGROUND to ignore.
The test waits for those exact flags/mode in AccessPersistence before
stopping its owner. Native package persistence leaves access.abx bytes and
its decoded state unchanged. Original reboot preserves the complete fixture
app ID permission flags and AppOps modes, and original permissionmgr and
AppOps queries confirm the grant, fixed denial and ignore mode. These
Android 16 states remain attached to the same numeric app ID during the
conversion. Live permission-owner notifications/package feed, publication,
complete native boot and CTS remain under #803, #798 and #702. `Store::commit_signatures` now writes the candidate
package/group certificates and capabilities to the retained packages.xml
document as ABX with the existing backup/reserve and system inode protocol.
Its document-wide certificate table defines each encoding once and
references subsequent occurrences by index, including lineage entries.
Unrelated package attributes/children and other root nodes survive;
serialized public keys remain in the scan snapshot because packages.xml
persists certificates. The writer rejects unrelated metadata changes,
cleared retained signing identities, duplicate/unmodelled owners and
external document changes. All 181 package unit tests pass. The disposable
original-PMS runtime test wrote all 243 active package and 16 group signing
records into its separate native-owned fixture and re-read them with
complete persisted settings parity; main/reserve bytes match. Original
PMS still owns its live mounted data in that test. The same native file
is now parsed by original PackageSignatures.readXml: all 259 signature
owners match in certificate bytes, scheme versions, lineage capabilities
and derived key counts. An explicit two-boot test on a second disposable
data image stops original PMS, mounts only its owned stopped volume,
writes native signature persistence, detaches and restarts original PMS.
Both boots complete; all 243 package and 16 group signing/UID records
survive, no signature XML read error is logged, and Settings launches
with `Status: ok`. This verifies original-reader and reboot compatibility
for signature persistence. Full package-state persistence/publication
remains pending (#798). New/removed package reconciliation, full boot
wiring and an actual OTA boot remain pending (#702, #803, #805). Legacy
certificate compatibility/
recovery, upgrade keysets, owner-authorized rollback, full UID
reconciliation and native snapshot publication remain unimplemented
(#804). This does not activate native PMS.
The pinned Settings DEX compiles out `disallowSdkLibsToBeApps`: SDK
libraries require a positive app/shared-user ID, and native restoration
rejects missing identities (#802). An explicit original-image test checks
the complete inspected reader/registration control flow; a settings test
covers SDK/non-SDK negative IDs, zero IDs and positive/shared ownership.
