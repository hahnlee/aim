# ADR 0010: Device identity

Status: accepted (#10)

## Context

Apps and SDKs identify the device through `android.os.Build`, which reads
`ro.product.*`, `ro.build.*`, `ro.hardware` and `ro.soc.*`. Only
`ro.build.version.*` and the CPU ABI list were published, so `Build.MODEL`,
`Build.MANUFACTURER`, `Build.FINGERPRINT` and friends read `"unknown"`.
Analytics, anti-tamper and crash reporting (Unity's crash header, Adjust, the
Nexon SDK) read these values.

The values must identify this runtime honestly. It is not a phone, and it
must not claim to be one: impersonating a real Android device would make
SDKs apply that device's quirks and would misreport where the app runs.

## Decision

- **One pinned property file.** `runtime/framework/android-build.properties`
  is the runtime's `build.prop`. The host loads it into every process's
  property snapshot and the system image carries it as `/system/build.prop`,
  so reading the file and reading the property agree.
- **Build identity is the framework's.** The Java framework and services are
  the pinned PS16K image's, so `ro.build.id` (`BP22.250325.006`),
  `ro.build.version.incremental`, `ro.build.version.security_patch`,
  `ro.build.date(.utc)`, `ro.build.type` (`user`) and `ro.build.tags`
  (`dev-keys`) are that image's values.
- **Product identity is the Mac running the runtime.** Manufacturer and brand
  are `Apple`; device, name and product are `aim_darwin_arm64`; board and
  hardware are `aim`. `ro.build.fingerprint` follows Build's composition:
  `Apple/aim_darwin_arm64/aim_darwin_arm64:16/BP22.250325.006/13344233:user/dev-keys`.
- **Host facts, not guesses.** `ro.product.model` is the Mac's `hw.model`
  (for example `Mac14,10`) and `ro.soc.model` its `machdep.cpu.brand_string`
  (`Apple M2 Pro`); `ro.soc.manufacturer` is `Apple`. They enter the snapshot
  beside the page size and time zone. A value the host cannot read is left
  unset rather than invented.

## Consequences

`Build.*` reads a coherent, truthful identity. Code that gates on a specific
phone model or brand treats this as an unknown device, which is correct.
Play Integrity and similar attestations still fail; this runtime has no
attested key (#34).

## In the original image (ADR 0012)

The original userspace reads the image's own build.props. The device's
`/vendor/build.prop` (`image/overlay.toml`) drops what claims the
emulator's hardware: `ro.kernel.qemu`, the ranchu power, gralloc and UWB
device names and `ro.soc.*`, which aim-guest-init sets from the Mac
(`crates/aim-guest-init/src/soc.rs`); the board is `aim`. It also leaves
out `dalvik.vm.heap*`, the emulator's for a 2 GB phone: aim-guest-init
sets them for the Mac's memory (`crates/aim-guest-init/src/heap.rs`,
[measurements](../boot-status/performance.md#app-heap-limits)). The product
identity of every partition is still the emulator build's (#2024).

A derived build's incremental is `aim.<derived sha256>` (#575), from the
image's `.identity` checked against `.overlay-receipt`. Native init supplies
it before publishing the read-only build properties and composes the build
and legacy fingerprints from it, even if the original supplied explicit
fingerprints. Partition fingerprints retain their upstream values; the global
build fingerprint makes `PackagePartitions.FINGERPRINT` change with the overlay,
including its boot image and compiled code. Rebuilding identical content keeps
the same build number. An extraction without a receipt retains its original
build number, and inconsistent derived metadata fails boot preparation.
