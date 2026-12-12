# Native services and the SystemServer bridge

[Boot status](../boot-status.md) · [PackageManager evidence](packages.md)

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
Policy-permitted no-motor vibrations start and finish OP_VIBRATE; policy queries resolve the current app host across host replacement and epochs. Focused host tests pass without a guest boot (#479).
Boots with it reach `sys.boot_completed` as before (four boots of a
reused data image, 20-25 s; fresh data images 50-52 s, then a cold
Settings start in 11.9 and 13.8 s); SystemUI and Gboard, which listen to the
clipboard, run without errors, and CTS's 36 clipboard tests pass. An empty list gives the original clipboard back.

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
bridge attached". Its second boot of a data directory reached
`sys.boot_completed` in 12 s (load 8), and Settings started cold in 231 ms.
