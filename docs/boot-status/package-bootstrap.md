# PackageManager bootstrap and permissions

[Boot status](../boot-status.md) · [PackageManager evidence](packages.md)

PackageManager remains original in the default image. Controlled slice C images
redirect native construction, UserManager/ART adapters and lifecycle calls;
`package` and `package_native` identify the native guest-init owner. All 298
planned methods are implemented; this is not conformance acceptance. On the
app host image (2026-10-26) the native package boot ran its scans,
construction and publication, the system process attached once after it, and
the guest reached BOOT_COMPLETED. Faster startup exposed aim-system querying
packages before that publication (#2392): init starts it independently of the
native package boot. The public package Binder fronts now wait
for the same package-boot result as host consumers before dispatch, covering
the ApplicationInfo query that precedes attachSystemProcess. Host regressions
with delayed publication check one successful attach and no query exception;
failed construction releases waiting calls with its error. No guest boot was
run (2026-10-29). Ordinary package reads retain the last
committed capture across bootstrap bridge death/replacement only while its
canonical package metadata is unchanged (usage-only advances are allowed);
scoped owners remain fenced until republication (#2276; host regressions,
2026-10-28, no guest boot).
Native package parsing uses the boot owner's fingerprint directory under
`/data/system/package_cache` (#2400), with PackageCacher's filename/flags/path
keys and native image/parser/configuration/APK-stamp receipts. Unchanged code
reuses parsed parcels before normal reconciliation; certificate collection keeps
Android 16's saved path/time/database-version and upgrade gates. Host checks
compare all 246 pinned-original packages' cached/cold parcels and signing,
changed APK copies, image/configuration invalidation and torn cache writes.
Five release host pairs measure raw APK directory parsing plus signing at median
1313.8 ms cold and 21.0 ms warm (2026-10-29; cache cold, OS file cache retained).
Publication, construction, metadata completion and installd are outside that
measurement; no guest boot or end-to-end boot speedup was measured.
Every package read and write of the app
host goes through the native session: there is no `Packages::load` join or
host package model, and process starts, domains, permissions and the
services' package discoveries read the session's capture. The published
`package` front answers the shell's `pm`. While user 0 is locked only the direct-boot-aware launchers resolve, as on
Android; `aimctl` reports the guest ready once UserManager says user 0 is
unlocking or unlocked.
A shell install session
(`pm install-create`, `-write`, `-commit`) of an ordinary APK installs it
(Success), a same-signer update keeps its uid and data (Success), another
signer's update is rejected (INSTALL_FAILED_UPDATE_INCOMPATIBLE), the app
launches, and `pm uninstall` removes its code and data; each survives a
reboot. Live static-library versions check the nearest strictly older
registered setting's signer and upgrade keys while retaining their own internal
identity and UID; invalid static declarations reject before allocation (#806).
Focused host admission and pinned-image policy checks cover these gates;
guest boot and CTS were not rerun for this change (2026-10-28).
App-host `notifyDexLoad` now reaches the image's original DexUseManagerLocal
in aim-system through a typed system-UID-only bridge (#1425). Its single canonical
PackageManagerLocal is now registered before dex-use,
using native epoch-bound captures, the shared version page and the existing
SDK/signing delegates (#2063 slice 2, disposable boot acceptance, 2026-11-02). New snapshots refresh
on publication without notifyDexLoad; retained snapshots keep their old data.
The backend waits for initial scan/query publication, independently of runtime
construction and storage readiness. Source death or epoch retirement closes the
local Store and requests aim-system restart; managers are never replaced in place.
Native visibility retains captured version, caller UID/user and aliases; the
Injector preserves authenticated isolated-loader and secondary-dex identities.
SystemProcessHost now installs ArtModuleServiceManager through the original
ArtModuleServiceInitializer before constructing that owner, as SystemServer does
separately from ActivityThread.initializeMainlineModules. Omitting this made the
original Injector throw before bridge/application-thread attachment (#1425).
The JVM lifecycle harness covers both DeviceLock feature states and rejects a
missing initializer. An isolated ART test executes the image's original owner,
ART JNI path validation on a persisted secondary path, primary load recording,
atomic protobuf save and a separate-process reload over existing state; empty
protobuf state is also covered. Native package/identity routing tests pass.
These checks use disposable paths and an accelerated debounce clock; they do not
establish aim-system boot reliability. After merging current main, the startup
JVM test passes when compiled directly against local dependencies, preserving
main's service order and checking settings/pre-boot publication as well as ART
registration. Current JVM startup, dex-use and canonical package-local fixtures
pass, including
refresh, scope close and source/epoch invalidation. Native focused tests pass;
the complete library runs retain sandbox shared-memory and Binder-readiness
failures. Disposable aim-system acceptance verifies image linkage and install/update/remove
publication without dex-use notification, immutable old snapshots and one stable
canonical manager/process. Forced process restart and source/epoch retirement
remain unverified in a guest (2026-11-02).
The app-host allowlist now permits original artd on `ctl.interface_start`
requests (#2063, slice 1). Its original rc remains disabled and oneshot with
the artd UID/group and DAC_OVERRIDE/DAC_READ_SEARCH/FOWNER/CHOWN capabilities;
class startup does not eagerly launch it. Synthetic host init tests cover
filtering, launch identity, duplicate requests, idle exit and death/restart.
Disposable acceptance verifies no eager daemon, one original artd on the first
real request, Binder registration, UID/GID 1082 and original capabilities, protected
profile access, idle exit and reconnection. No dex2oat/profman child start is
observed during deletion (2026-11-02).
Original ArtManagerLocal is now constructed/registered in aim-system after its
application-thread attachment, reusing OriginalArtOwner's PMS-free construction
(#2063 slice 3, disposable boot acceptance, 2026-11-02). It shares the canonical package and dex-use
owners. A typed system-only deletion bridge acknowledges readiness against the
same package-source capability and live process generation; duplicate/stale
attachments and root/foreign UIDs are rejected, death revokes readiness, and a
new process can attach. Attachment makes no Java callback under native install
locks. Native publication never waits for ART. Completion callbacks, boot/APEX
observers, compilation and scheduling remain inactive in this startup path;
profile-clearing and package-internal artifact-deletion callers use this attachment.
Host JVM/native fixtures cover
these boundaries with original ART/Android constructor dependencies doubled.
Disposable acceptance verifies original service-art.jar/JNI linkage, exactly one
registry entry for each canonical manager, no observed cold-boot compiler start
and manager survival across live package updates. Six actual ArtManagerLocal
constructor samples have a median of 1.113 ms (range 1.044–1.184 ms), excluding
surrounding class loading and package capture. One fixed warm boot lacks an exact
services-started timestamp despite a live process and completed package publication;
forced process replacement and broader ART lifecycle remain unverified under #2063.
The native maintenance endpoint routes each cache/code-cache storage clear to
installd, followed by original ART profile clearing, under the canonical install
lock (#2063 slice 4, #2156 ART portion, 2026-11-02). DE/CE/external flags
and refreshed CE inodes are forwarded even when CE is locked; a disappearing
package retains the parsed code identity with inode zero. Package-internal profile
clears reach the same generation/epoch-checked owner. Unavailable ART fails before
storage effects; later ART failures propagate without reporting completed clearing.
Original logged installd failures and profile IllegalArgumentException races remain
logged continuations. Storage-space,
preload/parser-cache pruning, installd free-cache, caller logging and result delivery
have native routes; external storage session cache reclamation still explicitly
requires StorageSessionController under #2156 and is unsupported. Host tests cover
per-pass ordering, caller-user instant policy, missing/disappearing packages,
locked-CE forwarding, lock ownership, original exceptions and unavailable ART.
Full-access disposable acceptance clears base/split/known-secondary profiles and
DE/CE caches through the maintenance path, with an independent original-ART
profile control and sibling/root/APK preservation. External cache clearing exposed
an empty original installd mount inventory: its initial connection precedes the
app host's late FUSE mount. An original invalidateMounts control discovers the
trusted passthrough mount and lets the same maintenance call remove the external
marker. The native storage owner now requests that refresh only after the agent
publishes the mount, using the existing installd owner. A rebuilt disposable
boot verifies automatic discovery and external deletion, with every guarded
root/sibling/APK intact. #2156's separate session-cache owner and CTS remain open
(2026-11-02).
Package-internal deleteOat now calls original deleteDexoptArtifacts through that
generation/epoch-checked capability (#2063 slice 5, 2026-11-02). It
forwards the original caller UID and its user for filtered snapshots, preserving
int64 freed bytes and ART's -1/0 mappings. Host Binder/JVM fixtures cover scope,
artifact-category result accounting, large results, errors/death and idempotence
with ART doubled. Disposable original-owner acceptance removes 17 seeded writable
ODEX/VDEX/ART/runtime/SDM/SDC artifacts, including known secondary paths. The
returned 8,619 bytes equal their logical sizes (allocated APFS blocks are recorded
separately); a repeated call returns zero. Immutable system-image files, APKs,
roots and unrelated package artifacts survive, and the fixture launches afterward.
Full ART CTS and compilation/job lifecycle remain unrun.
The app host now runs native package lifecycle stages 1–9 at
PackageManagerService.systemReady's points before application forks (#2063
slice 7): storage listeners, installer staging cleanup, ART readiness and app
reconciliation before default grants; overlay observers, module metadata,
staged sessions and maintenance after them. Stages 4 and 9 wait for
aim-system's live original ArtManagerLocal attachment: an owner whose process
died (record or Binder death, either first) is retired and init's replacement
awaited, without bound (#2063); package queries never wait for it. Before
system ready, broadcast cold starts are held as AMS's processes on hold and
provider launches outside the system process fail fast as
getContentProviderImpl's do, so aim-system's own startup calls cannot wait on
the readiness that waits for it (a held broadcast start once deadlocked stage
4). Activity process starts are held too and return at once: a persistent
app's are released at system ready, the others at finishBooting in order,
queued before sys.boot_completed (#2697); a boot that stops fails them.
Released starts run on the process-start handler (mProcStartHandler), in
order, so neither system ready nor sys.boot_completed waits for a slow
zygote start (#3015). Stage 9 calls DexUseManagerLocal.systemReady
(with ArtManagerLocal's) by Binder on a live owner, a replacement when the
owner died first, and passes only on its reply, so it precedes the completion
broadcasts; a process attaching later runs its own. Boot dexopt (stage 10)
still reports ART unavailable. Fresh-data cold boots to sys.boot_completed,
four interleaved pairs on current main under host load 19–44: candidate median
13.52 s versus main 11.83 s, a regression. Its cause is #1508: RoleController's
removeAllowlistedRestrictedPermission kills aim-system 3–4 s after it
starts in both. On main its main thread was still stalled behind a broadcast
start that waited for readiness, so readiness finished first; with starts held
it reaches RoleController sooner, and readiness (stage 4 onward) waits for
the restarted process.
Installs are not dexopted: without ART Service (#2063) the
completion reports the missing owner as the original's `observeException`
does. Without `access.abx`, the permission manager migrates legacy definitions
and trees from `packages.xml` and runtime user grants, flags and package versions
from Settings, persists migrated state, and leaves a user with no legacy runtime
file empty and unwritten. Archiving (#1757), internal-event broadcasts (#2167) and the
remaining bootstrap owners (#2330) are open. Package-shell Intent syntax now
uses the original Android 16 parser through a system-UID-only bridge in aim-system
(#2331), including selectors, URI/component and array/list extras. Focused host
checks and Java image linkage cover the bridge; no guest boot was run.

On a fingerprint change, native permission boot evaluates restricted exemptions,
split-permission inheritance and internal protection flags, preserving user and
role decisions before publishing package queries (#2282). Native KnownPackages
selections precede this pass; module grants use the pinned `0x400000` flag.
Stored access versions below 17 run the pinned location, media, sensor and health
upgrades after reconciliation, even without a fingerprint change. A change of
shared-UID declaration remains explicitly unsupported; unchanged pinned APKs do
not enter that migration. No Java boot policy bridge is used. Host checks cover
persisted update state, the pinned image's parsed package inventory and the
retained offline Java rule cases. The reported upgrade now passes the restricted
and role step and previously stopped at implicit inheritance; no guest boot was
rerun here, so upgrade boot completion remains unverified.
