# Host-side CTS (Tradefed, #701)

CTS modules come in two kinds. A device-side module is an instrumentation
APK; it runs here with `pm install` and `am instrument` in the guest's shell
(system-services.md, "Conformance"). A host-side module (`JarHostTest`,
`HostTest`) is a jar that runs on the Mac inside Tradefed, the release's
harness, and drives the device over adb: installs with flags, `adb shell`
commands, pushes and pulls, reboots. The PackageManager cohort (`tools/cts-pm-modules.json`) has 23
host-side modules; all their configs in Android 16 r1 use `HostTest` or
`JarHostTest`.

They run against the guest as against a device: the release's own Tradefed
talks to the image's own adbd. Nothing on either side is replaced or faked.

## What the device provides

| Tradefed needs | The device | Where |
| --- | --- | --- |
| an adb transport | the image's adbd (`com.android.adbd`), started by init as on a device with USB debugging on; with no USB gadget it listens on TCP, on the Mac's loopback only (guest sockets are host sockets, network.md) | `init.aim.rc`, "The debug port" |
| a known port | `--androidboot aim.adb.port=PORT` (bootconfig `ro.boot.aim.adb.port`), else the emulator's 5555; a named port also turns USB debugging on (`persist.sys.usb.config` `adb`, as Developer options would), so init.usb.rc starts adbd on every boot and AdbService reports debugging enabled | the same |
| authorization | adbd checks the keys in `/data/misc/adb/adb_keys` ("Always allow from this computer"); `tools/cts-tradefed.sh` adds the Mac's adb key there with the guest's root shell, since the lightweight shell has no dialog to ask with | `tools/cts-tradefed.sh` |
| `adb shell`, `getprop`, `pm`, `cmd`, `dumpsys`, push and pull, installs | adbd's own services, as the shell user, in the boot's pid namespace with its binder; every service without the shell protocol (ddmlib's shell, `exec-out`, `reboot`, the abb process) runs on a pseudo-terminal (linux-run's, over the Mac's ptys, #745), and a streamed install copies through `splice` (#788) | the image |
| `adb reboot` | adbd sets `sys.powerctl` to `reboot,adb`; guest-init stops the services, detaches the data image and boots again in the same process (same pid and binder name), as the kernel restarts the machine; `shutdown,...` ends the boot | `guest-init.rs` |

A reboot keeps the boot's keeper: `cargo aim boot` and `aimctl` wait on
guest-init's pid, which a reboot keeps. The adb connection drops during the
reboot, and Tradefed reconnects (`adb connect`) once adbd listens again.

## Running a module

Inputs: `python3 tools/cts-module.py --tradefed` fetches the entries of
`upstream/cts-tradefed.lock` (the harness's jars and scripts, and the pinned
host-side modules) from the release into `_build/cts-tradefed`, at their
paths in the archive, where Tradefed looks for them. The JDK and aapt2 are
the repository's (`_build/java`, build.md, "Java") except that host test
jars require JDK 21, supplied by Android Studio's JBR or Homebrew
`openjdk@21`; `adb` is the Mac's Android SDK Platform-Tools, on `PATH`.

```sh
cargo aim build
cargo aim boot --data DATA -- --androidboot aim.adb.port=5611
# With the resident controller:
aimctl --data DATA start --adb-port 5611 --locale en-US
# once sys.boot_completed is 1:
tools/cts-tradefed.sh DATA 5611 -m CtsPackageSettingHostTestCases
```

CTS UI tests find text in English. `--locale en-US` (`aimctl start` and
`run`, `guest-init`) gives the guest that language instead of the Mac's
([mac-settings.md](mac-settings.md), "The language list"). A guest whose
guest-init was given `--runtime DIR` needs the same `--runtime DIR` before
`DATA` here, in `tools/guest-shell.sh` and in `tools/cts-pm.py run`.

`tools/cts-tradefed.sh DATA PORT [option]...` starts an adb server of its
own on PORT + 1 (never the Mac's default one), authorizes the Mac's key,
connects to `127.0.0.1:PORT`, and runs `cts-tradefed run commandAndExit cts
-s 127.0.0.1:PORT --skip-device-info --skip-preconditions` with the
remaining options (`-m MODULE`, `-t CLASS#test`, ...): the classic console
(`USE_ATS=false`), with Tradefed's usage statistics off
(`DISABLE_CLEARCUT=1`). Results and logs are in
`_build/cts-tradefed/android-cts/results` and `logs`. The device-info and
precondition steps are skipped because their APKs are not fetched; neither
changes what a module tests.

The lock now includes all 23 host modules of the PackageManager cohort: their
complete official module directories, including test APKs, signing sidecars
and the staged-install tools, plus every explicit config file dependency.
There are 375 module files, one shared BackupPreparer helper and eight harness entries (384 pins), occupying
about 646 MiB for the module inputs. These inputs have verified hashes;
fetching them does not establish a module pass. The separate device-side
inputs remain in `upstream/cts.lock`.

To pin another module, list its entries with `tools/cts-module.py --list
testcases/MODULE/`, add each with the sha256 of its inflated content to
`upstream/cts-tradefed.lock`, and fetch.

## Results (2026-12-24)

The 23 host-side modules, each on a fresh data directory on the M6:

| Module | Pass | Fail | Skipped |
| --- | --- | --- | --- |
| CtsApexTestCases | 2 | 0 | 0 |
| CtsAppMetadataHostTestCases | 2 | 0 | 0 |
| CtsAppSecurityHostTestCases | 162 | 1 | 32 |
| CtsClassloaderSplitsHostTestCases | 9 | 0 | 0 |
| CtsCompilationTestCases | 28 | 1 | 0 |
| CtsDexMetadataHostTestCases | 10 | 0 | 0 |
| CtsDomainVerificationHostTestCases | 3 | 0 | 0 |
| CtsIncrementalInstallHostTestCases | 0 | 2 | 12 |
| CtsInstallHostTestCases | 42 | 34 | 44 |
| CtsInstalledLoadingProgressHostTests | 1 | 0 | 5 |
| CtsInstantAppsHostTestCases | 59 | 1 | 0 |
| CtsOverlayHostTestCases | 18 | 0 | 0 |
| CtsPackageManagerHostTestCases | 132 | 0 | 2 |
| CtsPackageManagerIncrementalStatsHostTestCases | 3 | 0 | 0 |
| CtsPackageManagerMultiUserHostTestCases | 3 | 0 | 0 |
| CtsPackageManagerParsingHostTestCases | 11 | 0 | 0 |
| CtsPackageManagerPreferredActivityHostTestCases | 2 | 0 | 0 |
| CtsPackageManagerStatsHostTestCases | 13 | 0 | 0 |
| CtsPackageSettingHostTestCases | 2 | 0 | 0 |
| CtsRollbackManagerHostTestCases | 3 | 6 | 5 |
| CtsShortcutHostTestCases | 9 | 0 | 3 |
| CtsStagedInstallHostTestCases | 38 | 35 | 12 |
| CtsUsesLibraryHostTestCases | 3 | 0 | 0 |
| Total | 555 | 80 | 115 |

The failures:

- 74 need APEX updates, which the pre-flattened image does not have
  (#1159): in Install, StagedInstall and RollbackManager.
- 2 need incremental-fs (#3476), which also skips most of the rest.
- StagedInstall `testAppStagingDirCannotBeReadByNonPrivApps` needs enforced
  SELinux (#1136).
- AppSecurity `testAppFailAccessPrivateData_full` finds another app's data
  directory (#1143).
- Compilation `PreRebootDexoptTest` builds a chroot of bind mounts (#3473).
- InstantApps `testRecordAudioPermission` records audio, and the Mac had no
  input device.

AppSecurity's `ListeningPortsTest` ran on its own (2026-12-24) and is not in
the table: 6 of 7 pass. `testNoListeningLoopbackTcpPorts` finds the port the
harness itself needs, adbd's on the Mac's loopback; the test excepts
adbd's port 5555 only on other addresses.
`aimctl` refuses a data directory whose socket path is too long, so give a
run a short name.

Three device-side modules, each on a fresh headless guest with
`--locale en-US`:

| Module | Pass | Fail | Skipped |
| --- | --- | --- | --- |
| CtsDomainVerificationDeviceStandaloneTestCases | 76 | 0 | 0 |
| CtsPackageUninstallTestCases | 14 | 0 | 0 |
| CtsSuspendAppsTestCases | 31 | 0 | 2 |

A guest takes one Tradefed run: a second one on the same guest found no
available device.

## Input status (2026-10-08)

All 386 host/harness pins and all 1,065 device-input pins are present and
hash verified. The device/permission cohort has 43 modules (42
instrumentation modules and one native GTest), with 934 archive paths. The
Secure FRP test APK already embeds its install helper (#1087).
Runs retain Tradefed results and logs as acceptance evidence.

The separate template-parity gate in [first-boot.md](first-boot.md), #620,
uses the official `CtsBootStatsTestCases` host module. Its config and JAR
are pinned and hash verified in `upstream/cts-tradefed.lock`; the config
requires only that JAR and the existing `JarHostTest` harness, with no
APK or file-push inputs. It is not added to the PM 66-module manifest.
Run it separately on first-boot templates with
`tools/cts-tradefed.sh DATA PORT -m CtsBootStatsTestCases`, retaining the
official XML results. Input preparation is complete; this separate parity
check has not been executed. `BootStatsHostTest.testBootStats` clears
the events log, reboots the device through Tradefed and reads the boot
atoms with `cmd stats print-stats`; run it on the disposable gate device
after preserving the first-boot measurements.

## Original device transport checks (2026-10-02)

Measured in device-mode boots with a disposable data directory (ops
checks m4tf-1 to m4tf-5): adb connects and is authorized; `adb shell`,
`exec-out`, pty shells, push and pull work; `adb reboot` boots again with
the same guest-init pid and adbd back in 6 s. After a
reboot a module waited on `/sdcard`, which the emulated volume does not
provide without MediaProvider's FUSE (#221).

Official campaign comparison verifies each retained XML's campaign-local path and
recorded SHA before parsing. Test outcomes remain visible even when wrapper or
invocation validation failed; XML completeness, wrapper issues and assumption
failures are reported separately and still prevent acceptance. Six fixture regressions cover
this separation, tampering and foreign modules.
