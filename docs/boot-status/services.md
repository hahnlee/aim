# Native services and the SystemServer bridge

[Boot status](../boot-status.md)

SystemServer starts the original Android PackageManagerService. It owns
package scans, permission state, shell commands and package publication, and
nothing of ours runs in its place or beside it
([ADR 0013](../adr/0013-native-system-services.md)).

## Native system services (2026-09-29, ADR 0013)

`image/native-services` lists the system services implemented natively
(docs/system-services.md): today `clipboard`, `vibrator_manager`
(with `external_vibrator_service`), `location`, `thermalservice` and
`uimode`. The
derived image's `services.jar` does not start `ClipboardService`,
`VibratorManagerService$Lifecycle`, `LocationManagerService$Lifecycle`,
`ThermalManagerService` or `UiModeManagerService`
(their `SystemServerTiming` trace lines stay), and guest-init registers
the native services with servicemanager when `servicemanager.ready` is
set; `service check clipboard` finds it. The vibrator control service
(`IVibratorControlService/default`) is no longer declared or published.
Policy-permitted no-motor vibrations start and finish OP_VIBRATE. SystemServer provides the policy decisions.
Gboard, which listens to the clipboard, runs without errors, and CTS's 36
clipboard tests pass. An empty list gives the originals back.

Clipboard writes cache enabled profile ids using the original UserManager
nonce supplied by the shared-memory bridge (#432, #460). Host regressions
cover invalidation, reserved nonces, query failure and owner replacement;
guest CTS and latency were not rerun (2026-10-28).

Native Binder reference and reply cleanup survives host-thread TLS teardown
(2026-10-28, #2189). If `Strong` or `Received` drops after the thread's Binder
state, cleanup owns a temporary driver thread through `BINDER_THREAD_EXIT`
rather than reading dead TLS. The regression forces that destruction order
and verifies the remote callback is released; no guest boot was run.

The device's own system service (`dev.aim.server.DeviceServices`,
docs/system-services.md, "The system_server bridge") is on the system
server class path (`/system/framework/aim-services.jar`, compiled by the
`oat` node) and named by the static overlay
`/vendor/overlay/aim-framework-overlay.apk`. SystemServer starts it in
`StartDeviceSpecificServices`, and at
`PHASE_DEVICE_SPECIFIC_SERVICES_READY` it hands guest-init's service
host (`aim.service_host`) the bridge: guest-init logs "system_server's
bridge attached".
