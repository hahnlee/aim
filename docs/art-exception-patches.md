# ART exception: patches for the base-relative heap window

ADR 0012 (decision 4) runs the original Android userspace unmodified, except
ART: macOS arm64 cannot map anything below 4 GiB, while ART stores managed
references as absolute 32-bit addresses. This document records

- the series, `patches/art-android/`, applied to the ART sources of the
  image's tag (`patches/art-android/sources.lock`: `android-16.0.0_r1`, ART
  `ed6c006b`);
- how that ART is built as android-arm64 ELF against the original image
  libraries (the `art` node of `cargo aim`, [build.md](build.md));
- how the boot image is regenerated for it.

The series contains no Darwin, Mach or Apple code. An earlier series for a
Mach-O ART is in the git history.

## How the window works

- `ART_HEAP_REFERENCE_BASE` is a build constant, like `ART_BASE_ADDRESS`. The
  build passes `0x0000010000000000` (1 TiB): 4 GiB-aligned, above 4 GiB, and a
  single-bit logical immediate, so `orr xN, xN, #base` decodes in one
  instruction. Zero keeps upstream behaviour; every `#if` in the series is
  `ART_HEAP_REFERENCE_BASE != 0`.
- A heap reference is the object's offset from the base. Because the base is
  4 GiB-aligned, the offset is simply the low 32 bits of the address, so
  encoding is free (a `W` register write) and decoding is `base | reference`.
  Offset 0 is null.
- Managed code (optimizing, baseline, JNI stubs, nterp) keeps references as
  32-bit values everywhere upstream does: HIR values, vregs, stack maps, spills,
  lock words, poisoning. Only a memory access through a reference, or a call
  that hands `mirror::Object*` to C++, decodes first.
- The runtime (C++) keeps native pointers; `PtrCompression`, `ObjPtr`,
  `LockWord` forwarding, stack/vreg visitors and the quick entrypoints convert
  at the boundary.
- Everything ART maps with `low_4gb` lands in `[base, base + 4 GiB)`. Image
  files keep Android's logical addresses (boot image at `ART_BASE_ADDRESS`
  0x70000000, i.e. host 0x10070000000); the image loader converts between
  logical and window addresses.
- Implicit null checks stay on: codegen decodes with `DecodeNullable` where a
  null check is folded into the access, so null still faults below one page and
  the upstream SIGSEGV handler needs no change.

### Syscall-layer contract (#161)

The series reserves nothing itself. The syscall layer owns the window
(`crates/aim-linux-abi/src/sys/window.rs`):

- **Reservation.** Before the program is loaded, `[0x10000000000,
  0x10100000000)` is reserved: an inaccessible host mapping with the Darwin
  VM tag 243. The loader, translated files, thread stacks, host allocations
  and guest mappings without a hint therefore never land in it (Darwin
  places those bottom-up from 4 GiB, Linux top-down far above the window).
  A fork child and an exec'ed program make it again; a fork child then
  maps the parent's window pages into it (`docs/fork.md`).
- **Unmapped to the guest.** Reserved pages look unmapped: they are absent
  from `/proc/self/maps` and from the VM walk behind `mincore`, `madvise` and
  `mremap`; `msync` and `mprotect` there fail with `ENOMEM` (ART's linear
  low-4 GiB allocator probes pages with `msync`).
- **Placement.** A guest `mmap` whose hint (with or without
  `MAP_FIXED_NOREPLACE`) lies in the window and whose range is all reserved
  gets exactly that address. A hint that cannot be honoured there is dropped
  (the mapping goes elsewhere, as Linux does), except with
  `MAP_FIXED_NOREPLACE`, which fails with `EEXIST`. `MAP_FIXED` replaces
  whatever is there, as always. ART checks that the result lies in the
  window and retries.
- **Release.** `munmap` of window pages, and the pages a shrinking or moving
  `mremap` leaves behind, go back to the reservation; `mremap` may grow a
  window mapping in place over reserved pages.
- **Null page.** A fault on the window's first page is delivered as a
  `SEGV_MAPERR` at its offset in that page (`si_addr` and the frame's
  `fault_address`), as a fault on Linux's zero page is: `base | 0` is a null
  reference that some compiled code decodes as non-null before an implicit
  null check (`NotificationChannel.setVibrationPattern`, an inlined
  `long[].length` of a null array, killed every restarted system_server).
  ART's handler then throws the NullPointerException the code expects.
  The layer names each such access (pc, lr) among its messages.
- Nothing is ever mapped below 4 GiB (Darwin's `__PAGEZERO`), so the first
  64 KiB, and the addresses ART's `Context::kBadGprBase` sentinel page
  guards, always fault. ART's "Could not reserve sentinel fault page at the
  right address" warning is expected: it reserves the page at its window
  address instead.

## The series (`patches/art-android/`)

Applied in `series` order with `patch -p1` to a copy of the fetched ART
subtrees. The files of the patches are disjoint.

| Patch | Lines | Changes | Purpose |
| --- | --- | --- | --- |
| `0001-heap-reference-window.patch` | 121 | +48 -9 | The base constant, conversions, and `MemMap`'s low-4 GiB allocator moved into the window with plain `mmap` |
| `0002-runtime-heap-reference-encoding.patch` | 612 | +183 -59 | Reference encoding in the runtime: `PtrCompression`, lock-word forwarding, heap/card table/bitmaps, vreg and GC-root visitors |
| `0003-image-logical-addresses.patch` | 360 | +104 -39 | Image loader, app-image writer, image writer, OAT code and entry-point addresses: logical <-> window |
| `0004-quick-entrypoint-boundaries.patch` | 591 | +252 -17 | Quick entrypoints (C++ and arm64 assembly) decode arguments from and encode results for managed code |
| `0005-nterp-heap-base.patch` | 353 | +81 -8 | nterp (arm64ng mterp) decodes before dereferences and C++ calls |
| `0006-arm64-codegen-heap-base.patch` | 1,434 | +574 -95 | Optimizing arm64 code generator; the shared `ReferenceCodegenARM64` helper |
| `0007-arm64-intrinsics-heap-base.patch` | 993 | +205 -109 | arm64 intrinsics |
| `0008-arm64-jni-and-baseline-heap-base.patch` | 246 | +94 -12 | JNI compiler and the baseline (fast) compiler |
| `0009-release-contiguous-free-regions.patch` | 32 | +15 -2 | Batch the concurrent copying collector’s free-region discard calls |

### Hunks

**0001 — `libartbase/base/globals.h`** (1 hunk): `ART_HEAP_REFERENCE_BASE`
(default 0), `kArtCompressedReferenceBase`, `kArtCompressedReferenceLimit`, a
4 GiB-alignment `static_assert`, and `ArtCompressedReferenceToHostAddress` /
`ArtHostAddressToCompressedReferenceAddress` (logical low-4 GiB address <->
window address; other addresses pass through).

**0001 — `libartbase/base/mem_map.cc`** (6 hunks):
`GenerateNextMemPos` starts the linear allocator at `base + LOW_MEM_START`
(+ the bionic random offset); `CheckMapRequest` accepts a logical expected
address; `TryMemMapLow4GB` accepts only results inside the window;
`MapInternalArtLow4GBAllocator` scans the window instead of `[0, 4 GiB)` and
wraps to `base + LOW_MEM_START`; `MapInternal` places a logical `low_4gb` hint
in the window and bounds-checks against the window.

**0002 — runtime encoding** (42 hunks):

- `mirror/object_reference.h`: `PtrCompression::Compress/Decompress` store the
  offset and keep 0 as null.
- `ObjPtr` is upstream's: in a release build it holds the native pointer, so
  the runtime's non-heap sentinels (`Thread::GetDeoptimizationException()`,
  0x100) survive it. Encoding it relative to the base turned that sentinel
  into a pointer into the window's null page, so a pending deoptimization
  was taken for a real exception and crashed the interpreter reading its
  class (#536).
- `lock_word.h`, `lock_word-inl.h`: the forwarding address in the 32-bit lock
  word is an offset; the payload is shifted as `uint32_t` before the base is
  added back.
- `gc/heap.cc`: preferred alloc-space begin and the card table's covered range
  move into the window; `ObjectIsInBootImageSpace`, `IsInBootImageOatFile`
  compare logical addresses; `HasAppImageSpaceFor` compares spaces directly.
- `gc/space/space.cc`: the large-object bitmap indexes the window.
- `stack.cc`, `thread.cc` (`ReferenceMapVisitor`), `quick_exception_handler.cc`
  (`DeoptimizeStackVisitor`), `monitor.cc`: references read from vregs and
  registers are 32-bit values and go through `CompressedReference::FromVRegValue`.
- `interpreter/interpreter_common.cc`, `method_handles.cc`: a vreg holds a
  reference as its 32-bit value, so identity checks compare that value.
- `interpreter/unstarted_runtime.cc` (13 hunks): reference arguments of the
  unstarted-runtime intrinsics are decoded with `CompressedReference`.
- `mirror/var_handle.cc`: a ByteBuffer view keeps the 64-bit address (a direct
  buffer backed by a managed array lives above 4 GiB).
- `jit/small_pattern_matcher.cc` (6 hunks): the JIT's trivial getter/setter
  stubs decode their receiver and encode object results.

**0003 — image addresses** (20 hunks):

- `oat/image.h`, `oat/image-inl.h`: `ImageHeader` accessors (image begin, oat
  begin/data/end, image roots) return window addresses.
- `gc/space/image_space.cc`: `RelocationRange` converts logical <-> window;
  relocation diffs become `int64_t` (a logical-to-window diff does not fit
  32 bits), for the primary boot image and for a boot image extension
  alike (the extension's diff was still truncated to 32 bits until P2 loaded
  one); boot image loading uses 64-bit begin addresses.
- `class_linker.cc`: boot-image method test uses the logical address.
- `runtime_image.cc` (app-image writer): boot-image membership, content
  offsets, descriptor hashing and pointer serialization in logical addresses.
- `oat/oat_file-inl.h`, `art_method.h`, `instrumentation.cc`: a code address
  or entry point that is still logical is lifted into the window before use,
  comparison or publication.
- `dex2oat/linker/image_writer.h`: `IsInBootImage` compares the logical address.

**0004 — quick entrypoints** (37 hunks):

- `quick_trampoline_entrypoints.cc`: interpreter bridge, proxy handler, generic
  JNI end and the method-exit hook encode reference results
  (`CompressReferenceResultIfNeeded`); the invoke trampolines
  (direct/interface/super/virtual, IMT conflict) and `artInvokePolymorphic*`
  decode `this` received from managed code; the proxy handler returns 0 when an
  exception is pending instead of encoding a stale result.
- `quick_alloc_entrypoints.cc`: allocation entrypoints accept a 32-bit class
  reference (`DecodeAllocationClassArgument`).
- `quick_entrypoints_arm64.S` (21 hunks): `NORMALIZE_ART_METHOD_IN_X0` (a boot
  image `ArtMethod*` loaded as a 32-bit logical address gets the base) in the
  proxy handler, resolution trampoline, generic JNI trampoline and interpreter
  bridge; `INVOKE_STUB_CALL_AND_RETURN` and `art_quick_osr_stub` rebuild the
  native address of `L` results; `art_quick_aput_obj` (10 hunks) decodes array,
  value and classes and zeroes the lock-word half of a fresh object;
  `COMPUTE_ARRAY_SIZE_UNKNOWN` decodes the component type; the
  `art_quick_read_barrier_mark_reg*` family, `BAKER_RB_*` macros and the mark
  introspection entrypoint (fixed +0x100/+0x300 layout kept; the converting
  path lives after the tables; GC-root entry decodes IP0) convert around
  `artReadBarrierMark`.

**0005 — nterp** (`runtime/interpreter/mterp/arm64ng/*.S`): macros
`DECODE_NON_NULL_HEAP_REF`, `DECODE_NULLABLE_HEAP_REF` and
`NORMALIZE_ART_METHOD` in `main.S`; the card-marking write barrier decodes the
holder; `ExecuteNterpImpl`/`ExecuteNterpWithClinitImpl` normalize `ArtMethod*`;
33 decode sites: array length/data (`array.S`, `aput-object` keeps the 32-bit
reference for `art_quick_aput_obj`), `fill-array-data`, `throw`
(`control_flow.S`), monitor enter/exit (`other.S`), receiver and class for
virtual/interface dispatch with an explicit null check instead of the SIGSEGV
path (`invoke.S`), instanceof/checkcast, instance and static field holders
(`object.S`). `ExecuteNterpWithClinitImpl` decodes the declaring
class it loads, and `new-instance`/`new-array` decode the class after
`art_quick_read_barrier_mark_reg00`, which returns it compressed while
the thread-local cache holds it decoded.

**0006 — optimizing code generator**:

- `compiler/utils/arm64/heap_reference_arm64.h` (new): `ReferenceCodegenARM64`
  with `Encode`, `DecodeNonNull` (`uxtw` + `orr`), `DecodeNullable` (keeps null);
  it never takes a hidden scratch register.
- `code_generator_arm64.cc` (70 hunks), grouped by what they convert:
  field get/set holders and card marking (`HandleFieldGet/Set`,
  `MarkGCCard`, `CheckGCCardIsValid`); array get/set/length and array-store
  type checks (`VisitArrayGet/Set/Length`); Baker read barriers
  (`GenerateFieldLoadWithBakerReadBarrier`,
  `GenerateArrayLoadWithBakerReadBarrier`, `GenerateReferenceLoad*`,
  `CompileBakerReadBarrierThunk`); dispatch (`GenerateVirtualCall`,
  `VisitInvokeInterface`, `VisitClassTableGet`); type checks
  (`VisitInstanceOf`, `VisitCheckCast`, `GenerateBitstringTypeCheckCompare`);
  class init (`GenerateFrameEntry`, `GenerateClassInitializationCheck`,
  `VisitLoadClass`); runtime-call boundaries (`VisitNewInstance`,
  `VisitNewArray`, `VisitLoadString`, `VisitLoadMethodType`,
  `VisitMonitorOperation`, `VisitThrow`, `VisitLoadException`,
  `VisitClearException`, unresolved field access); implicit null checks
  (`GenerateImplicitNullCheck`; receivers, field holders and arrays decoded
  nullable where the access is the null check); boot-image and JIT
  literals (`LoadBootImageAddress`, `LoadMethod`,
  `GenerateStaticOrDirectCall`, `LoadTypeForBootImageIntrinsic`,
  `kJitBootImageAddress` as a 32-bit reference); and the slow paths that call
  the runtime with objects.
- `code_generator_arm64.h`, `jit_patches_arm64.{h,cc}`: JIT root-table literals
  are 64-bit, because the JIT data region is a `low_4gb` mapping and now lives
  above 4 GiB.
- `code_generator_vector_arm64_neon.cc`: vector memory operands decode the base.
- `instruction_simplifier_arm64.cc`: no `HIntermediateAddress` for reference
  array gets (a 32-bit reference is not an address).
- `sharpening.cc`: `IsInBootImage(ArtMethod*)` compares the logical address.

**0007 — intrinsics** (`intrinsics_arm64.cc`, 79 hunks): decode before every
heap access in Unsafe get/put/CAS/getAndUpdate, VarHandle accessors and their
type checks, String compareTo/equals/indexOf/getChars/newStringFrom*,
`System.arraycopy` (char and object), CRC32, `Reference.getReferent/refersTo`,
`valueOf` boxing caches (decode class, encode the new object) and
`MethodHandle.invokeExact`; extra temps where a decoded address must survive a
loop; FP acquire/release variants keep a free scratch register.

**0008 — JNI compiler and baseline compiler**:
`JNIMacroAssembler::DecodeHeapReference` (lock object of synchronized natives)
and `NormalizeMethodPointer` (32-bit logical `ArtMethod*` at frame build), the
arm64 `TestMarkBit` decodes before reading the lock word; the baseline
compiler (`fast_compiler_arm64.cc`) decodes receivers, field holders and
checkcast objects and uses 64-bit root literals.

**0009 — concurrent copying collector**. During eager release,
`RegionSpace::ReleaseFreeRegions` holds the region lock and passes one
range per contiguous run of free regions to `madvise(MADV_DONTNEED)`.
A live region or a gap in the address space ends the run. A full
`RegionSpace::Clear` resets every region's metadata and then zeroes and
protects the contiguous span once under the same lock. The final region
tracks any reduction of the growth limit. The collector
chooses when to release memory and which regions are free as before.
Keep the integer result for the existing failure check. Converting it to
`bool` lost [the error value −1](https://github.com/hahnlee/aim/issues/3285).

## Building (the `art` node)

```
cargo aim build art
```

- **Toolchain:** Android NDK clang (`~/Library/Android/sdk/ndk/28.2.13676358`,
  clang 19, `--target=aarch64-linux-android35`) with the NDK bionic sysroot
  headers. libc++ headers come from the NDK with `_LIBCPP_ABI_NAMESPACE`
  switched from `__ndk1` to `__1` (generated `__config_site`), because the image's
  `libc++.so`, `libbase.so` and `libunwindstack.so` exchange `std::__1` types.
  `-nostdlib++`; the image's `libc++.so` is linked directly.
- **Link inputs (read-only, from the pinned image):** bionic `libc/libm/libdl`
  and `libdl_android` (runtime APEX), `libc++`, `libbase`, `libartpalette`,
  `liblz4`, `liblzma`, `libnativebridge`, `libnativeloader`, `libsigchain`,
  `libunwindstack` (ART APEX), `liblog`, `libz`, `heapprofd_client_api`
  (system), `libstatspull`, `libstatssocket` (statsd APEX). Every library links
  with `-z defs`, so all symbols resolve against the originals.
- **Sources:** AOSP subtrees fetched at `android-16.0.0_r1`
  and checked against the content hashes of `patches/art-android/sources.lock`,
  into `_build/aosp`: the ART subtrees the build reads (runtime, compiler, dex2oat, the libraries,
  openjdkjvm, adbconnection, ...), libcore's `jvm.h`, libnativehelper,
  libbase/liblog/libcutils/libunwindstack headers, libziparchive, vixl, lzma,
  zlib, tinyxml2, dlmalloc, fmtlib, BoringSSL, bionic platform headers, lz4,
  cpu_features, libcap, perfetto heapprofd header, modules-utils, statsd
  headers, protobuf's sources, proto_logging's `stats` tree, and apexd's
  `ApexInfoList.xsd`. The series is applied to a
  staged copy of the ART subtrees (`target/aim/art/src/art`), rewriting only
  the files whose content changes. No Soong and no full AOSP
  checkout: `tools/art-android/bp_query.py` evaluates ART's `Android.bp` for an
  arm64 device (defaults chains, `arch/target/codegen` groups; arm64 codegen
  implies arm as in `art/build/codegen.go`) and `tools/art-android/gen_build.py`
  writes a ninja file with Soong's `art.go` global/device flags (CC with Baker
  read barriers forced, because the syscall layer has no userfaultfd), which
  n2 runs ([build.md](build.md), "n2").
- **Generated sources:** `operator_out` (upstream `generate_operator_out.py`),
  nterp (`gen_mterp.py`), `asm_defines.h` (cpp-define-generator, compiled for
  the target), ART aconfig flags (all `is_fixed_read_only`, declaration
  defaults), `com_android_apex`/`com_android_art` XML parsers (xsdc),
  libcap `cap_names.h` (upstream awk + `_makenames`), and the statsd atom
  writers `statslog_art` and `statslog_odrefresh` (their genrules' own
  commands, run in a genrule sandbox layout). Their generator,
  `stats-log-api-gen`, is built for the host with Xcode's clang from its
  `Android.bp`, linked with `libstats_proto_host`, the atom protos compiled
  by `aprotoc`, itself built from `external/protobuf`'s `Android.bp`
  (protobuf 3.21.12). libart links `libstatslog_art` and the Android variant
  of `libodrstatslog` as upstream does, so it reports `ART_DATUM_REPORTED`,
  `ART_DATUM_DELTA_REPORTED` and `ART_DEVICE_DATUM_REPORTED` through the
  statsd APEX's `libstatssocket` and serves the `ART_DEVICE_STATUS` pull
  through `libstatspull`.
- **Soong's device defaults** that change behaviour are passed too:
  `-ftrivial-auto-var-init=zero` (ART relies on it: `AssignVTableIndexes`
  keeps a `BitVector` in an `alloca` buffer it never clears, so without it
  `java.lang.String` links with a wrong vtable and `InitWithoutImage`
  aborts with "Class mismatch"), `-fno-strict-aliasing`, `-funwind-tables`,
  `-fno-short-enums` and `-fno-omit-frame-pointer`.
- **ThinLTO** follows Soong's `cc/lto.go`: every device library and the
  static libraries linked into it, except where `Android.bp` says
  `lto: { never: true }` (`libperfetto_hprof`), importing functions of up to
  40 instructions in the modules marked `afdo` and 5 in the others.
- **BoringSSL:** `dex2oat64` links `libcrypto_static` built from the fetched
  `external/boringssl/src` (`gen/sources.json`: the bcm and crypto sources and
  their Linux assembly, the flags of `external/boringssl/Android.bp`), as
  upstream does (#163). The platform `libcrypto.so` is not visible in the ART
  linker namespace.
- **Output:** `target/aim/art/` (~0.9 GB with debug info): `lib64/`
  `libartbase.so`, `libdexfile.so`, `libprofile.so`, `libart.so`
  (runtime + JIT compiler, same DT_NEEDED set as the original),
  `libopenjdkjvm.so`, `libadbconnection.so`, `libopenjdkjvmti.so`,
  `libperfetto_hprof.so`, `bin/dex2oat64` and `bin/oatdump`; `stripped/` holds
  the same files without debug info, which `image/overlay.toml` puts into the derived image.
- **Status:** runs on the syscall layer (ADR 0012): the image's
  `dalvikvm64` runs Java with and without a boot image, interpreted and with
  the JIT, and `dex2oat64` regenerates the boot image. A full build takes
  about 3.5 minutes on this machine (NDK clang runs under Rosetta).
- **Deviations:** `-Werror` is off (NDK clang 19 vs the platform's
  newer clang). The `afdo` modules (libart, libartbase) are built without
  their profiles, which the pinned sources do not hold, and without the
  register allocation model Soong passes to the LTO link.

ThinLTO took the stripped libart from 18.1 to 17.3 MB and left the boot
image and oat files byte for byte the same. In a Java benchmark (2026-12-22,
12 to 16 runs a side in alternating boots) an explicit collection of a
small heap took 0.76 instead of 0.83 ms and interpreted code ran 4 to 7 %
faster. A collection with 2 million live objects (41 ms), compiled code
and allocation from it changed by 2 % or less. Boot did not change: over 64
restart pairs Zygote start to boot completion differed by a median of
+1.0 ms (31 faster), with the same CPU time and memory.

The rebuilt set must replace, as a unit, every ART APEX library that links
libart's C++ internals: libart, libartbase, libdexfile, libprofile,
libopenjdkjvm, libopenjdkjvmti, libadbconnection and libperfetto_hprof (the
image ships no debug `d` variants). The `art` node builds libadbconnection
(zygote loads it), libopenjdkjvmti (JVMTI agents, DDMS, JDWP's class
redefinition), from `openjdkjvmti/Android.bp`'s sources with no change, and
libperfetto_hprof (perfetto's Java heap graphs: zygote loads it eagerly and
system_server initializes it), from `perfetto_hprof/Android.bp`'s.
libperfetto_hprof links Perfetto's client SDK, `libperfetto_client_experimental`,
built from `external/perfetto/Android.bp`'s sources and genrules: the
protozero, cppgen and IPC protoc plugins are built for the host with the
`aprotoc` of stats-log-api-gen, and each genrule's own command runs from the
source root. Its other static library, `perfetto_trace_protos` (protobuf-lite
trace protos), contributes no member, as in the original (no
libprotobuf-cpp-lite in its DT_NEEDED), and is not built.
`Debug.dumpHprofData` is libart's own hprof.
Libraries with C APIs (libnativebridge,
libnativeloader, libsigchain, libartpalette, libjavacore, libopenjdk) stay
original.

## Boot image (#165)

The original boot image cannot run on the rebuilt libart: its code and image
data hold absolute 32-bit references, and its compiled code bakes in the
original runtime's Thread and entrypoint offsets. The Darwin dex2oat
(`build-android16-boot-image`) cannot produce it either: its code follows the
Darwin runtime (Apple's JNI stack-argument ABI, the Darwin Thread layout, the
Darwin JIT gates).

Without a boot image, `Runtime::Init` takes `ClassLinker::InitWithoutImage`
and runs the boot class path jars on nterp and the JIT. That is how P2 first
ran Java, and how the boot image is made.

The `boot-image` node of `cargo aim` regenerates it with the rebuilt
`dex2oat64`, which runs on the syscall layer (`linux-run`) with the original
linker64, bionic and ART APEX libraries; the ART exception binaries are
mapped over the image's with `--path-map` file entries, so no derived image is
needed:

```
cargo aim build boot-image
```

- **Primary boot image:** the boot class path recorded in the original
  `boot.oat` (14 jars including the ART module, framework and core-icu4j).
  Use multi-image compilation with `speed`, retaining both boot image
  profiles (`/apex/com.android.art/etc/boot-image.prof`,
  `/system/etc/boot-image.prof`), both `dirty-image-objects` lists,
  `/system/etc/preloaded-classes`, `--base=0x70000000`, lz4 images.
  The build limits dex2oat to `-Xmx768m` so its double-sized region space
  fits alongside the expanded primary image when compiling extensions
  ([#3284](https://github.com/hahnlee/aim/issues/3284)).
- **Mainline extension:** every `boot-<jar>.art` the original ships beyond
  the primary (here `framework-adservices`), with the jars its original oat
  file holds (here all 31 mainline BCP jars, one image), `verify` without a
  profile as the original, compiled against the new primary image, named
  after the base `boot`. An oat file compiled against the boot image names
  its components' checksums (`i;14/...:i;31/...`), so an extension with
  fewer jars than the original's would leave no app or system_server oat
  file valid.
- **Reproducible:** `--force-determinism` and `--avoid-storing-invocation`;
  two runs produce identical files. The whole run (primary and extension,
  load-time rewriting included) takes about 3 s.
- **Output:** `target/aim/boot-image/framework/arm64/boot*.{art,oat}`
  and `framework/boot*.vdex`. `image/overlay.toml` replaces the 45
  corresponding files under `/system/framework`; the original
  `arm64/boot*.vdex` symlinks stay and resolve to the replaced vdex files.
- **Loading:** the runtime finds it at its default location
  (`/system/framework/boot.art` with the profiles, plus
  `/system/framework/boot-framework-adservices.art`), mapped at
  `0x10070000000` (the window plus `ART_BASE_ADDRESS`); the loader always
  relocates from the logical to the window address (`0003`).

## Other oat files

The image's other oat files were compiled for the original boot image and
runtime. ART checks an oat file's read-barrier state first (the originals are
CMC's, `concurrent-copying = false`; this runtime has no userfaultfd, #442)
and then, for a filter with code, its boot image checksums; either mismatch
rejects the file, and artd reports `kOatCannotOpen ... Read barrier state
mismatch`. For a `verify` odex (139 of 168) that costs nothing: its vdex is
accepted and there was no code. The 29 with code (`speed`, `speed-profile`)
are compiled again by the `oat` node, as each original's header records
(compiler filter, class loader context without its checksums, boot class
path, `<jar>.prof`, app image), against the regenerated boot image. services.jar
uses `speed` even though its original records `speed-profile`.
For this `system-server` output, profman turns the original profile into text
and back against the edited jar.

The 28 `verify` apps whose APK has `assets/dexopt/baseline.prof` are compiled
with that profile (`speed-profile`, with an app image). On a device
androidx's ProfileInstaller transcodes the asset when the app first runs and
background dexopt compiles it once the device has idled on power for a while;
the node transcodes it itself (`oat_profile.rs`, version `010` to `015`).
Their class loader context comes from the manifest's `<uses-library>`s and
the image's declarations (`oat_context.rs`), as the package manager's does.
Code in the image also has its translation in the shared cache, which code
background dexopt leaves under `/data` has not. An update of the app from the
store is installed under `/data` and compiled there as the original does.

The node writes `target/aim/oat/overlay.toml`,
which `image/overlay.toml` includes; the image's dexoptanalyzer then answers
"no dexopt needed" for them (the originals: "dex2oat for filter"). The
device's own APKs (the `device-services` node's apps) are compiled too,
`verify` as the image's apps, so that no first boot compiles them; each
app's files are in a manifest of their own, `target/aim/oat/apps/<name>.toml`,
which the manifest that adds the app includes (docs/first-boot.md,
item 1).
