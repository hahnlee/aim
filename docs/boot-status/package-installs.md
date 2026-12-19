# Package restoration and installer sessions

[Boot status](../boot-status.md) · [PackageManager evidence](packages.md)

The current native CTS runtime restores active PackageSettings whose code was
retired by `DELETE_KEEP_DATA` across reboot. Package usage is read for the full
active setting inventory, matching the original PackageUsage owner, and a
non-system setting whose persisted restrictions cover every boot user as
uninstalled reconstructs its identity-bearing code-less runtime state and the
same saved user scope in the scan owner, without reintroducing parsed code,
seInfo or library declarations. This lets domain and query construction retain
the setting while excluding it from executable-code inventories. System settings,
incomplete user scopes and settings with an installed user still fail closed
when their code owner is missing. The focused runtime suite passes 8/0
(2026-10-14). A rebuilt PackageVisibility run completed native boot construction
and then exposed #1373 when PlatformCompat queried the code-retired
`android.appsecurity.cts.tinyapp`: the native query owner threw instead of
returning Android's minimum setting-backed package/application information.
The owner now supplies that information without recreating parsed code; its
focused query suite passes 47/0. The rebuilt targeted selector
`PackageVisibilityTest#testUninstalledPackageVisibility_full` passes 1/1 through
the reboot path on `ad77108c` (2026-10-14). Uninstall now selects factory
restoration from the updated-system identity, whose public flags intentionally
do not include `FLAG_SYSTEM`. Restoration replaces that slot's public and
private flags with the retained factory setting's flags before publication.
Its query snapshot therefore remains a system package after a user is disabled,
and later uninstall cleanup retains the factory setting. Direct permission and
mutation captures also retain the native metadata generation separately from
their logical publication version; this keeps post-reboot visibility capture on
the same immutable policy epoch.
Four focused restoration/cleanup tests pass without skips. All eight
`PrivilegedUpdateTests` methods now have official native CTS PASS results; the
final disable, uninstall-after-disable and reboot-preservation selectors ran on
fresh disposable data with the rebuilt runtime (2026-10-15). Unfiltered Native
FULL66 remains unrun.

Native FULL66 now runs the unresolved tail first: modules 4–66 must all pass
before a fresh DATA image runs modules 1–3, and acceptance requires the exact
66-module union. The first tail attempt ended during module 4 before any CTS
assertion when SystemServer's watchdog fired after a 71-second package snapshot
Binder wait (#1376). The service host now publishes the last committed immutable
query capture through a short bridge-scoped lock, so `GET_SNAPSHOT` does not wait
behind the long package bootstrap mutation lock and a retained bridge cannot read
a replacement epoch. Package scan lease record construction also runs outside
the lease lifecycle lock; close prevents an in-flight cache miss from republishing
its record while allowing an already admitted call to finish. The focused scan
snapshot suite passes 27/0, and a fresh diagnostic boot held one SystemServer PID
healthy for 153 seconds with repeated package probes. A rebuilt tail CTS run is
still required; these diagnostics are not conformance acceptance.

The current f89fddbf matched original/native images are build-qualified: both
use the same vendor artifacts and the primary workflow restores the default
image configuration with zero stale nodes. Native identity 9fdad5ca has two
published standalone first-boot templates (`target/m4-nt1` and `target/m4-nt2`),
70 files each; boot completion is 218.3s and 217.3s, respectively. Independent
observations find no remaining owned direct processes, namespaces, DATA mounts
or DATA attachments. Both templates use the same image/SKU/runtime inputs.
Their strict structure comparison initially differs in four XML files. Actual
read-only raw DATA observations bind all104 positive CE/DE inode references
(52 per template) to their physical package directories, with normal detach and
unchanged input hashes; the owner-qualified restrictions match. Role primary
and reserve hashes remain different and fail the comparison (#1306). Their
live original-owner hash binding remains required. The collector handles
bare diskutil identifiers and hdiutil device paths strictly (#1324):20 pure
tests pass without skips, and both actual DATA collection lifetimes pass.
The first original template attempt fails the300-second permission-capture
budget after boot completion (#1263). The second publishes70 files with an
explicit600-second budget: settings203.7s, boot294.8s, permissions298.4s.
Owned processes, namespaces, mounts and attachments are gone. The standalone
factory records the selected CLI budget; default and graph remain300s.
Two parser tests pass without skips. Original/native structure still differs
in Role hashes, global XML section ordering and preferred record ordering.
Six permission declaration winners differ only within the documented pair of
system owners; both real APKs and the pinned permission policy confirm it.
The native nt1 consumer reaches boot completion and rebinds package DATA inodes.
Actual native init authentication and explicit-image guest-shell entry pass.
Its Role diagnostic once refused two different original-owner hash results;
a later fresh native consumer returns two equal original digests matching the
stored primary/reserve hash (#1328, below). After stop, recorded actors and mounts are gone. Apps, rollback,
BootStats, full66CTS and complete consumer parity remain unverified.
The current CTS host owner integration passes the official16_r1 launcher,
selected Java21 JVM and foreground adb with the new strict init helper: exit0
in4.194s,13 recorded births terminal, no remaining actors/listeners or uncertain
queries, and unchanged hashes. Comparison and resume revalidate each retained
owner receipt before XML completion credit (#1321). The wrapper carries the
actual frozen image and authenticates init by kernel birth (#1325);19 comparator
and4 shell tests pass. This host probe executes zero Android CTS modules.
The current native ParsingHost replay first identified an adb EIO as a PTY
owner `carrier-event` protocol failure before any reboot or external device
interaction (#1356). A written opaque carrier now retires only that carrier,
and duplicate no-senders notifications are idempotent. The next replay exposed
that a native Binder recipient treated the same opaque carrier as the PTY data
file: PackageManager shell output was written into the proof pipe and legacy
`shell:`/`exec-out` returned empty output (#1357). Binder-host now imports a
class6 carrier back into its authenticated PTY owner endpoint; native reads and
writes use the owner RPC, clones retain the endpoint and plain-FD extraction is
rejected. The focused real-owner/Binder fileport regression verifies exact
master output, clone lifetime and final retirement. All69 binder-host tests
pass serially (two child fixtures intentionally ignored), and the release
guest-init/linux-ABI build passes. On the rebuilt disposable runtime,
shell-v2, legacy `shell -x` and `exec-out` each return the exact `pm path
android` result; ten repeated legacy probes pass. The official16_r1
`CtsPackageManagerParsingHostTestCases` module completes with11 passes, zero
failures, `done=true` and XML SHA256
22813f446834ab2a35bdff68ae3d19a1f533d7c2c64adc77df5ef6236d19792b.
Module cleanup is11s instead of the prior14-minute PM responsiveness recovery.
Its owner receipt reports complete cleanup, no remaining owned processes and no
uncertainties. The fork owner now publishes the parent result only after the
spawned child restores its copied task state and acknowledges readiness, closing
the pre-resume exec-success/PTY-close race behind #1358; the focused readiness
regression and a real guest fork/wait regression pass. A rebuilt disposable
native boot reaches `running`; the CTS16_r1 AppSecurity preparer creates and
removes users10 and11 without the former domain-publication CAS failure, and
`ApplicationVisibilityTest#testApplicationListCrossUserNoGrant` passes1/0.
The complete `CtsPackageManagerHostTestCases` module and the remaining
Native/Original FULL66 modules are not yet complete.
The current-pair original reboot exposed stale namespace admission while native
Binder/POSIX/PTY/verity owners were retiring (#1318). Init now withdraws the
captured registration before stopping services, preserves replacement records,
and surfaces retirement errors. Three owner regressions pass and the release
runtime builds. With that runtime, `c89o2` and `c89o3` both reach post-reboot
boot-completed1 through successful authenticated direct shells without the old
transport errors. Complete real-ADB reboot acceptance still fails: `c89o2`
checked only adb-connect exit0, although stdout reported Connection refused;
`c89o3` corrects that validation (#1330) and observes no renewed device state
within the unchanged300s budget. Actual post-reboot properties show adbd stopped
and USB configuration/state `none`; the cause remains under investigation.
Both runs stop normally with strict owned births, namespaces, mounts and image
attachments gone. The older orphan workers remain separately tracked under
controller ancestry #796. The current Original FULL66 attempt at9941e844 is
terminal and incomplete: Parsing11/0, Preferred1/1 and Setting2/0 have complete
official XML; PackageManagerHost33/1 has incomplete XML after original adbd
fork children repeatedly fail POSIX admission (#1337). All34 captured failures
have intact Reader state; the actual owner errno was lost on guest stderr under
stdio-null. A same-namespace external-admission getprop control succeeds, so
endpoint failure is not established. Normal owned stop exits0 in15.19s and a
fresh independent seal confirms all captured births/namespaces, owned mounts,
attachments and listeners absent, with exclusive DATA lock. The original
orchestrator's successful-empty legacy IORegistry parse failure is preserved
separately (#1335). Source now records admission stage/errno on the hidden
diagnostics FD and distinguishes owner failure from blob damage; the new
actual native-controller regression passes (one test, no skips), covering
missing init, absent endpoint, authenticated broker denial and successful owner
registration while guest stderr is null. The627d4323 release build passes in
59.74s; linux-run is now4ebb702f, while guest-init and the remaining recorded
runtime/tool hashes are unchanged. Fresh diagnostic Original FULL66 at8a2e6c05 reproduces the actual failure:
original adbd fork admission receives authenticated broker-reply EBADF9 during
PackageVisibility, after48 host test end events. Parsing11/0 and Setting2/0 have
complete official XML; Preferred has one failure and incomplete XML. The fourth
module was stopped with owned supervisor TERM and has no official XML;48 end
events are not final test PASS credit. Normal Android stop exits0 in14.17s,
and the final seal proves all captured births, namespaces, DATA mounts and both
IORegistry attachments absent, both named listeners quiet and exclusive DATA
lock. Cleanup errors and input changes are empty. Parent-file-close failure is
not established: fork admission does not inherit POSIX lock descriptions.
Source now records native broker fork/holder-spawn/rebind substages and, only
on actual spawn failure, nonmutating stdio FD flags; original errors and successful
paths are retained. Two focused native regressions pass without skips: actual
invalid owned spawn-file-action EBADF preserves errno/stage and survives closed
stderr; actual broker child admission succeeds after the producer proof is closed,
and parent POSIX locks are not inherited. The678d5f3c release build of linux-run,
guest-init and both native holder binaries passes in56.47s. The new kernel is
c3ad24a3 and init isdeff6975; display and binderd hashes remain unchanged. These
diagnostics identify the transient parent-side `Stdio::null()` file action
in native `aim-lock-holder` creation as the EBADF race (#1337). The holder now
inherits fd0 across `posix_spawn` and opens/duplicates `/dev/null` itself after
exec, where guest close/dup activity cannot invalidate the host spawn action.
The focused holder and broker regressions pass, and release host/guest runtime
builds complete. A fresh native official PackageVisibility selector using that
runtime completes1PASS/0FAIL, `done=true`, with XML SHA256
a1d1544e30c11820c7bdcfbed7caa032fb5adf9388caad80a75da6d4bc116835.
Both test-driven reboots return to `boot_completed=1` and a working SDK shell;
the run contains no `holder-command-spawn`, broker-reply EBADF or POSIX admission
failure marker. Its owner receipt reports complete cleanup, no remaining owned
processes and no uncertainties. This proves the exact #1337 regression and does
not replace the required unfiltered FULL66 acceptance. Native FULL66, apps,
fresh-template parity and rollback remain unrun on this cohort.

Native installer source now retains app-data commit exceptions per reservation
and publication generation, returns them after ordinary completion, and preserves
typed fields through committed publication failures (#1338). Four real durable
Store generations exercise actual Reserved/NativePrepared/native completion:
commit-only service-specific error, primary parcelable completion error,
independent success and typed publication-plan failure. The focused test,
existing publication-gate test and post-install classification test each pass
without skips. This fixture has an empty post-install plan batch: it does not
qualify original ART, broadcasts, old-code cleanup or signed APK installation.
The d9993a24 release runtime build passes in47.28s; guest-init is now69b1441e,
while linux-run remains c3ad24a3 and the other four runtime hashes are unchanged.
The prior678d5f3c runtime is preserved as verified copy-on-write binaries.
A fresh controlled Native factory on this runtime publishes70 files, with
immutable constructor epoch12/controller330000000. Settings capture is107.1s,
boot completion222.9s and permissions228.2s; the producer exits0 in279.18s.
The final seal has no captured live births, owned mounts or either IORegistry
attachment; an independent check also finds all622 persisted namespace births
gone. Input pins are unchanged. Published template SHA begins02db18a0.
This qualifies one factory boot/publication only. A fresh Native consumer on
that template obtains two equal original Role helper digests, both matching
stored primary/reserve packagesHash. Its UID1000/capabilities0 caller exits0,
and nine owner files stay identical across that call (#1328). A wider external
trace interval sees later package-restrictions changes, so whole-consumer parity
is not accepted by this narrow binding. ART/BootStats, paired full66 and rollback
remain unverified.

Actual Native app execution on source b4085c05/runtime d9993a24 installs untouched
Calculator v29 successfully and passes three cold launches with real button
input and rendered6×7=42. Original Settings AppInfo and Calculator storage
subpage also pass separately captured UI checks. Opening permissions instead
crashes original PermissionController: native getInstallSourceInfo throws
UnsupportedOperationException for an update owner visible to another app
(#1343). Permission UI and whole-app acceptance fail; Chrome, WebView, signed
installer sessions and rollback are not reached. Source b75ebb3c fixes the
query using the authenticated original DevicePolicy managed-user leaf: only
organization-managed users hide another app's update owner, with system and
owner exemptions. Three focused generated-parcel/policy/visibility regressions
pass without skips, and the release runtime builds in58.72s. Its guest-init SHA
begins9cfaceec. Actual original PermissionController now renders the Calculator
permissions list without the prior exception (#1343 closed); manual Root review
deadlines still leave those whole-app bodies failed. The terminal independent seal
finds all1217 recorded/persisted births gone, no mount or either IORegistry DATA
attachment, and the exclusive DATA lock available. The original60-second runner
cleanup error remains preserved; normal-stop follow-up and seal are separate
cleanup evidence.

The rebuilt-runtime Native factory at source171a420f/runtime b75ebb3c publishes
70 files in288.18s: settings104.5s, boot220.2s and permissions226.2s. Template SHA
begins99db18aa. Pins remain unchanged and an independent namespace seal finds
all622 persisted births gone. On verified disposable Native DATA clones, original
Settings storage/default-app rows pass; original Chrome factory and Trichrome
library declaring version/APK SHA pass, normal first-run and two cold local DOM43/
SVG checks pass with actual isolated renderer births. Original WebView provider
133.0.6943.137/code694313732 passes real DOM/SVG, RELRO1/1 and isolated renderer.
The static library observer uses the original explicit visibility flag (#1344
closed); ordinary pm path correctly hides it from a nondependent shell.

Signed official CTS v1 installation and exact installed SHA pass, but v2 commits
canonical version2/UID/codePath and then fails completion (#1345). Error-only
runtime5578a7e9/init7b4a5141 identifies effects tx24/handle7/transact. Actual Binder
trace confirms both versions reach the same original SystemServer endpoint.
Original logcat proves ArrayIndexOutOfBoundsException in the original new-user
monitor called by our bridge with empty first-user arrays, rather than an AIDL
version mismatch. The source guard follows original BroadcastHelper, and the
new owner-cohort/Pending completion regression passes without skips. Matched
image rebuild at source4727c5e3 qualifies the matched Original/Native pair with
common vendor jar SHA815a6603 and identities2d4419a3/28da7d59. Fresh Native1
publishes70 files in291.23s (settings105.2s, boot223.2s, permissions230.1s),
template SHA1bcccd11; all618 persisted namespace births end. Actual signed v1,
same-signer v2 update and uninstall pass, including installed APK hashes and
post-uninstall path absence. Real session create/write then fails before
publication with a normalized Settings ownership conflict (#1346); its exact
residual is now identified below. The second fresh Native factory with runtime15c1 publishes in280.50s, template
SHAf029075f (settings106.4s/boot224.1s/permissions230.0s). Matched Original with
its explicit600s budget publishes in357.11s, template SHA401d6de3
(settings206.0s/boot297.2s/permissions300.7s). Both keep input pins unchanged;
independent namespace checks find all570/706 births gone. Those factory receipts
are separate from live Role/inodes/ART/BootStats, full donor capture,
rollback and full66, which remain unqualified; GMS300 passes later (below).

Runtime6918 reproduces #1329 during the signed v2 update. The Binder trace binds
native PackageManager transaction87 to an original `isStateProtected` leaf
queued behind the original SystemServer pool while its parent still holds the
native install gate. The original AMS thread holding the AMS monitor is
simultaneously blocked in native `notifyComponentUsed`, whose handler needs that
same gate. Its original ANR stack and Binder sender thread match; Watchdog kills
SystemServer after72s and the update returns permission-owner transport -32.
Native OS stack sampling produced no sample, so the Binder ownership chain and
source gate lifetime are the available owner evidence. Common mutation prepare
now performs original policy RPC outside the install gate, then acquires the
gate for publication and validates the retained active/factory package code,
version, parsed code, signing, key-set and shared-UID identity. Three rebase
tests, the actual concurrent original-leaf/native-notification regression and
the existing compressed-install classifier regression pass without skips. The
six-binary release build completes in63s; only guest-init changes, to SHA256
`869cb9e90c4b1ff4128ba83ee2b8224d206cf2bdb8759631fc173dcf84d83741`.
The typed compressed/system-install route retains its prior rebase contract
until its exact lower-owner publication receipt is implemented (#1348). A fresh
runtime49c5760b replay passes actual signed v1 installation, same-signer v2
replacement with exact installed APK hashes, uninstall and missing-path checks.
Runtime9e33f2f4 later reproduces a narrower form during v2 publication: an AMS
thread calls native `notifyComponentUsed` for an already non-stopped package and
waits on the install publication gate while that publisher reads original query
compatibility through AMS. Canonical v2 metadata reaches generation632 before
Watchdog retires SystemServer. The no-change component-use owner now returns
from its retained immutable package state without entering the publication gate;
the held-gate and original policy-reentry regressions pass without skips. A fresh
runtimed57a060b replay passes signed v1/v2 replacement, uninstall and the session
route without the Watchdog cycle, then passes three Calculator launches, the six
Settings/PermissionController surfaces, Chrome first-run and two local DOM/SVG
loads, and original WebView with its isolated renderer. Its GMS observation stops
only because the evidence harness queries a short-lived host `ps` child after it
has already exited; the fixed wrapper retains that owned child for birth capture.
A second replay again passes signed v1/v2/uninstall, but its session commit catches
a later unrelated `com.google.android.gm` domain identity/host/URI publication.
Installation rebasing now accepts the complete latest canonical domain row only
for an unrelated package when the candidate still has the base or latest row and
all selected users are valid; its final whole-owner comparison continues to
protect package code/settings/signing/UID ownership. Target/shared-UID changes,
competing candidates, unknown users and active-domain inventory/order changes
remain conflicts. Five focused domain regressions pass without skips. A rebuilt
runtime8b60aca8 replay passes the signed v1/v2/uninstall and session commit/
abandon gates with exact installed hashes, three Calculator launches, AppInfo,
its storage and permission subpages. It then finds a storage-reset kernel gap:
the original MediaProvider is killed after an ExternalStorageService ANR, and
the native `vold.reset()` path leaves recursive installer/android-writable FUSE
bind descendants attached. `onUserStarted(0)` fails with EINVAL, so restarted
MediaProvider has no external-primary volume and original Settings crashes its
storage dashboard (#1351). Linux `MNT_DETACH` now removes the selected mount and
its newer descendants without resolving through a disconnected FUSE parent;
ordinary unmount reports EBUSY while those child mounts remain. The actual
recursive FUSE/data/obb clone regression and the existing mount/recursive-bind
regressions pass without skips. The failed body stopped normally, reaped all
owned children and reported no cleanup error. Matching live replay, donor
capture, rollback and full66 remain not run.

A second15c1 diagnostic body passes the actual signed v1/update/uninstall and
real create/write/commit/abandon transactions, with installed versions and APK
hashes. A write to the abandoned session is rejected with SecurityException,
shell exit255. The observer expected exit1 and an ID-bearing message; its whole
receipt remains failed. AMS watchdog and Settings conflict are not reproduced
in this body, not fixed by it. Its independent normal-stop seal checks826 births
gone, mount/both attachments absent, exclusive lock and resident receipt ok.
The runner's retained controller child was a zombie until reaped; waiting for
the stop client before polling that child caused a separate observer deadline.
The next collector polls/reaps the held child during normal-stop wait.

`dumpsys package installs` returned an unsupported message with exit0 (#1347),
so that session-state dump coverage was not run. The native dump now selects
actual retained installer registry/history and staged owners, preserving DUMP/
app-op checks and typed errors. Three owner/argument regression tests pass with
no skips. On runtime49c5760b, a live dump reports active session611500795 with
its actual user, installer, progress, lifecycle, params and stage path, plus two
retained historical committed sessions and all three allocated native IDs. The
session write succeeds; its later commit fails for the separately identified
#1346 owner conflict. Original inputs and guest code are unchanged.

That runtime49c5760b session commit establishes #1346's exact residual: while
the retained installation targets only
`android.incrementalinstall.incrementaltestapp` (appId10214), the original
domain owner publishes a changed active entry for unrelated
`com.google.android.gm` between package versions902 and910. The count and key
order remain unchanged. Existing unrelated user-state rebasing does not yet
merge that package-scoped domain publication, so that run returns
`INSTALL_FAILED_INTERNAL_ERROR`. Installation rebasing now carries forward an
unrelated active-domain status and known-user selection only when the package,
domain ID, signature binding, auto-verify flag, host inventory and URI filter
groups are unchanged. Target and shared-UID sibling changes, competing
candidate state, duplicate/unknown users and domain inventory/order or manifest
identity changes remain conflicts. Two focused domain regressions and the prior
normalized-owner and permission-handoff regressions pass without skips. An
actual runtimecd116 replay passes create/write/live dump/commit, exact installed
version/path/APK hash, abandon, the destroyed-session write rejection and the
retained installed package hash. The following Calculator installation reaches
final native publication but returns only `Native install generation changed:
Stale`, so its competing owner is not yet identified and the app/UI route does
not start. Final publication now preserves the strict rejection while returning
the already computed owner-conflict field instead of collapsing it to `Stale`;
the focused publication diagnostic regression passes without skips. A rebuilt
runtime replay is required to identify and fix that owner. The failed body stops
with cleanup errors empty and no DATA mount or attachment; donor capture,
rollback and full66 remain not run (GMS300 passes in the later replay below).

Runtime21c93296 repeats the complete signed v1/v2/uninstall and native session
route, including exact installed hashes and the destroyed-session write denial.
Its Calculator install identifies the final conflict as an active-domain
inventory/order change rather than another value-only publication. This is the
original domain owner adding the installing target's entry while the admitted
candidate carries that same entry. Install publication now accepts only an
append-only active-domain addition whose package is the target or a protected
shared-UID sibling and whose complete candidate entry exactly equals the current
owner; removals, reorder, duplicates, missing/different candidates, unknown or
duplicate users and unrelated additions remain rejected. Three focused domain
regressions and the existing final-publication regression pass in release mode.
Runtime b3888125 then repeats the signed install/session route and installs
Calculator successfully. Three cold launches each accept real `6×7=` input and
render 42. Calculator AppInfo/storage/permissions, global storage/default-apps
and the original PermissionController list all render their actual rows. Chrome
first run reaches its original ChromeTabbedActivity, then concurrent component
state publications for `com.android.chrome` collide at the whole-set rebase
boundary and kill the original process (#1350). Retained enabled-state rebasing
now validates and applies only the scalar or component names changed by the
plan, preserves concurrent changes to other components and still rejects two
writers of the same component. Four focused rebase regressions pass in release
mode. Runtime 1aa1fd39 exposed continuous unrelated metadata publication during the
bounded original visibility capture (#1110). Each original reply is bound to one
immutable Computer metadata generation. The callback may capture a newer
generation than the Rust pre-call snapshot; the installer accepts it only when
that metadata generation still matches the post-callback canonical snapshot,
after revalidating lineage, target/shared-UID ownership and user inventory.
Ten focused regressions cover coherent callback advancement, continuous
publication, stale/future replies, mixed generations and owner changes. Runtime
aedaf873 includes that correction and recursive `MNT_DETACH` cleanup (#1351).
It passes signed v1 installation, same-signer v2 replacement, uninstall, native
session create/write/dump/commit/abandon and destroyed-session rejection with
exact APK hashes. Three Calculator launches render 6×7=42. Calculator
AppInfo/storage/permissions, global storage/default-apps and the original
PermissionController list render their actual rows; the storage dashboard has a
mounted `VolumeInfo{emulated;0}`. Original Chrome completes first-run and two
local DOM43/SVG loads with live renderer interaction. Original WebView
133.0.6943.137 renders its DOM/SVG with an isolated renderer and RELRO1/1. A
fresh-logcat GMS300 observation and the three donor package path/dump/hash
bindings pass. The following strict donor capture stops at the standard
`pm list users`: native PackageManager omitted the pinned forwarding to the
original UserManager shell owner (#1353), so donor capture, rollback and full66
remain unaccepted. The native route now forwards only `list users`, preserving
the authenticated caller and its three descriptors and returning the actual
UserManager result. Five focused Rust tests and the Java/AIDL device-services
build pass. The matched runtime, derived image and userdata template rebuild
with zero failures. A fresh disposable native boot reaches
`sys.boot_completed=1`; `pm list users` and direct `cmd user list` both return
zero with byte-identical stdout/stderr from the retained original UserManager,
and the unaffected `pm list packages` path also returns zero. The following
full app replay passes the signed install/update/uninstall and session routes,
three Calculator launches and six Settings/PermissionController surfaces,
Chrome first-run and two local DOM/SVG loads, original WebView DOM/SVG with its
isolated renderer, and the complete 300-second GMS idle observation. Its strict
reader capture then exposes a retained-query allow-list omission for
`getPermissionGroupInfo`: the original PermissionManager handler already
exists, but `pm list permissions -g -f` receives a null group and aborts
(#1354). Runtime `6ad17c3d` admits that existing typed transaction; two focused
Rust tests and an actual native smoke pass, with 7,548 output lines and no
exception. A new Native donor capture waits for three consecutive equal owner
snapshots and passes all package, user, permission and 43 persisted Role-holder
queries while every owner file remains byte/stat identical. Normal stop leaves
no owned process, mount or DATA attachment. Original PMS also boots an unchanged
APFS clone of that Native-written donor, reaches the same stable capture and
cleans up normally. Raw comparison is not accepted: permission, Role and user
list views match, while native `dumpsys package dexopt` is still explicitly
unsupported and the unfiltered package dump is incomplete (#1061); package
paths differ only in order, user dump contains elapsed time/object identities,
and Original first boot rewrites package owner files. One real persistent
difference was 24 shared-UID `packages.list` labels left at
`targetSdkVersion=10000` instead of Original's completed-boot minimum 36
(#1355). Runtime `2f7eb520` now runs the existing owner-level boot seInfo
finalization after the complete system/data/stub scan and before runtime
capture, persistence and publication. Its matched Native/Original image build
passes, and an actual disposable boot of a CoW clone of the qualified donor
reaches `sys.boot_completed=1`: all 24 affected rows contain
`targetSdkVersion=36`, none contains 10000, and normal stop leaves no owned
process, mount or DATA attachment. The updated full raw comparison, rollback
comparison from that detached Native donor into Original no longer reports
`packages.list`: its eight remaining raw differences are the four already
known reader views (`package-full`, `package-dexopt`, package-path ordering and
the generated user dump) plus `packages.xml` and `package-restrictions.xml`
with their reserve copies. Rollback CTS, paired full66 and owner-qualified
normalization of those remaining generated owner values are still required.

The app observer's inverted Success predicate is corrected with real normal
installation plus three failure controls (#1341); AppInfo/storage/permissions
have separate captures. ADB exec-out screencap returns a truncated PNG and the
original compression error on its combined raw stream (#1342). Saving with
original screencap to a guest file and pulling it instead passes exact guest/host
SHA, PNG CRC, complete inflate and pixel-length checks. Actual UIAutomation on
the diagnostic HOME takes15.96s, exceeding the old generic15s observer budget;
the file capture uses an explicit60s command budget. These observations qualify
the collector only, not the raw-stream owner or app conformance.
`aimctl start/run --binder-trace FILE` now forwards the selected diagnostic
path into guest-init and retains it in controller state. Three parser/state/
forwarding regressions and the release controller build pass. The260.65s
native trace diagnostic (`c89n5`) completes with395 observed owned births gone,
unchanged inputs and no retained mounts. Its180/220/250s samples do not reproduce
the earlier72s PM stall (#1329); it does not execute Role or CTS. With fresh
primary helper builds, `c89n6` stops normally in323.87s but reaches no Role call:
owner files never remain unchanged for30s within its180s quiescence budget.
Package-restrictions content changes116 times and Roles content22 times in the
observed samples (#1328); these are actual content changes, not just timestamps.
Default boot options are unchanged. Original `c89o4` already reads ADB setting1;
writing1 and reading it back succeeds, but persistent USB configuration stays
none. In `c89o5`, normal Settings0→1 correctly stops and restarts adbd, but still
leaves persistent USB configuration none. Actual USB dump has no device manager,
as expected on AIM's USB-host-only device. These failed setup bodies do not
prove a runtime transport defect (#1330). The existing vendor named-port path
sets persistent debugging after properties load; `aimctl start/run --adb-port
PORT` now forwards that exact androidboot input and stores it in resident state.
Two port parser/state tests, one forwarding regression and the release controller
build pass. Original named-port `c89o6` completes real shell-v2/exec-out, shell
UID2000, service checks, stayon and official adb reboot in343.61s. Actual offline,
SystemServer4912→6368, renewed device/shell and retained port5637/persistent adb
are verified. Normal stop and strict owned birth/namespace/mount/IORegistry
attachment absence pass (#1330 closed); native reboot/full66 remain unrun.
The diagnostic owner recorder now accepts the original SettingsState ordered
settings/namespaceHashes ABX roots with six real immutable blobs and malformed
controls (#1331 closed). An observed zero-byte sample is preserved without
snapshot credit and resets stability (#1332); six offline tests pass. The next
native `c89n9` observation stops in272.60s before Role because a restrictions
file moves during the earlier read helper. Normal cleanup and pins pass; the
read-race sampling gap is being corrected without weakening the Role comparison.
The native permission writer now places definitions before package/tail records
(#1326), and callback replay retains real committed admission order (#1327).
Six focused Rust regressions pass; two fresh current-factory captures and
complete current-runtime parity/CTS acceptance remain unverified.
