# Power

`power` (PowerManagerService) is the original. A native service was weighed
and not chosen: `PowerManagerInternal` must exist before ActivityManager's
`initPowerManagement`, 37 classes of system_server call it, some under
ActivityManager's lock, and what follows from its decisions (DisplayManager's
power requests, Notifier, battery saver, shutdown) is code in system_server
([ADR 0013](adr/0013-native-system-services.md), "Order").

## The Mac's part

Each mapping has an owner of its own, below or beside the original service.

| Android | The Mac | Owner | Issue |
| --- | --- | --- | --- |
| Partial wake locks (PowerManagerService's `PowerManagerService.WakeLocks` suspend blocker, any process's `ISystemSuspend` wake lock) | an `IOPMAssertion` of type `PreventUserIdleSystemSleep`, held while any blocker is held | the system suspend service: a native `ISystemSuspend` in the service host, in `system_suspend`'s place (on a device, the kernel's autosuspend) | #669 |
| Wakefulness: asleep when the Mac's display sleeps or its session locks, awake when it wakes | NSWorkspace `screensDidSleep`/`screensDidWake`, the session's `com.apple.screenIsLocked`/`Unlocked` (aim-display's `watch_screen`) | the device side: the keyboard's System Sleep and Wake Up keys (`KEY_SLEEP`, `KEY_WAKEUP`, `crates/aim-host-display/src/input/translate.rs`), which the original PhoneWindowManager turns into `goToSleep(GO_TO_SLEEP_REASON_SLEEP_BUTTON)` and `wakeUp(WAKE_REASON_WAKE_KEY)` | #670 |
| Battery saver | Low Power Mode (`NSProcessInfo.isLowPowerModeEnabled` and its notification), read only: Android's own choice holds until the Mac's mode changes, as for the appearance and the languages | the bridge, with `setPowerSaveModeEnabled` as Settings calls it | #672 |
| Thermal status | already native (`thermalservice`); its `SHUTDOWN` temperature calls `IPowerManager.shutdown`, which shuts down the guest, never the Mac | | |
| Battery and power source | the health HAL (IOPowerSources); a Mac without a battery is on mains | `vendor.health-aim` | |

Rules for the assertions: the service host holds at most one of each
type, named for the device; it is released when the last blocker goes
and when the host process exits (powerd drops a dead process's
assertions; to be checked with `pmset -g assertions` after a kill). The
Mac's power settings are never changed. The system-sleep assertion is
right only once Android's display sleeps with the Mac's (#670): while it
is on, PowerManagerService holds its display blocker and Android would
keep the Mac awake.
