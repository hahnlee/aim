# ADR 0010: Device identity

Status: accepted (#10)

## Context

Apps and SDKs identify the device through `android.os.Build`, which reads
`ro.product.*`, `ro.build.*`, `ro.hardware` and `ro.soc.*`. Analytics,
anti-tamper and crash reporting read these values.

The values must identify this runtime honestly. It is not a phone, and it
must not claim to be one: impersonating a real Android device would make
SDKs apply that device's quirks and would misreport where the app runs.

## Decision

- **Build identity is the image's.** `ro.build.id`, the security patch, the
  date, type and tags are the original's.
- **The device's own properties.** `/vendor/build.prop`
  (`image/overlay.toml`) drops what claims the emulator's hardware:
  `ro.kernel.qemu`, the ranchu power, gralloc and UWB device names and
  `ro.soc.*`; the board is `aim`. It also leaves out `dalvik.vm.heap*`, the
  emulator's for a 2 GB phone: guest-init sets them for the Mac's memory
  (`crates/aim-guest-init/src/heap.rs`,
  [measurements](../boot-status/performance.md#app-heap-limits)).
- **Host facts, not guesses.** guest-init sets `ro.soc.manufacturer`
  (`Apple`) and `ro.soc.model` (`machdep.cpu.brand_string`, for example
  `Apple M2 Pro`) from the Mac (`crates/aim-guest-init/src/soc.rs`). A value
  the host cannot read is left unset rather than invented.
- **Product identity is the Mac running the runtime**: `ro.product.*` name
  Apple and the Mac's `hw.model`. The partitions still carry the emulator
  build's product identity (#2024).
- **A derived build has its own build number.** Its incremental is
  `aim.<derived sha256>` (#575), from the image's `.identity` checked against
  `.overlay-receipt`. Native init supplies it before publishing the read-only
  build properties and composes the build and legacy fingerprints from it.
  Partition fingerprints retain their upstream values; the global build
  fingerprint makes `PackagePartitions.FINGERPRINT` change with the overlay,
  including its boot image and compiled code. Rebuilding identical content
  keeps the same build number. An extraction without a receipt retains its
  original build number, and inconsistent derived metadata fails boot
  preparation.

## Consequences

Code that gates on a specific phone model or brand treats this as an unknown
device, which is correct. Play Integrity and similar attestations fail; this
runtime has no attested key (#34).
