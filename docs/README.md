# AIM guides

| Task | Start here |
| --- | --- |
| Build from source | [Toolchain and build graph](build.md) · [Original image](gsi-base.md) · [Local signing](build.md#local-signing-for-macos-permissions) |
| Run Android | [Boot and check Settings](boot-status.md) · [aimctl](aimctl.md) · [App windows](windows.md) |
| Diagnose a boot | [Logs and tracing](boot-status/running.md) · [First boot](first-boot.md) · [Repeat boot measurements](perf-baseline.md) · [Results by subsystem](boot-status.md#detailed-results) |
| Change the runtime | [Architecture](../ARCHITECTURE.md) · [Init](guest-init-contract.md) · [Fork](fork.md) · [Binder](binder-driver.md) · [ART](art-exception-patches.md) · [bionic](build.md#arm64-bionic) |
| Work on services | [Migration and conformance](system-services.md) · [CTS](cts.md) |
| Connect macOS devices | [Host calls](host-call.md) · [Vendor HALs](vendor-hals.md) · [Privacy](host-privacy.md) · [Mac settings](mac-settings.md) |
| Trace a frame | [GLES](gles-driver.md) · [Buffers](graphics-buffers.md) · [Composer](composer.md) · [Input](input.md) · [Renderer study](../tools/gpu-study/README.md) |

The design decisions cover [original Android userspace](adr/0012-original-android-userspace.md),
[native services](adr/0013-native-system-services.md),
[in-process framework APIs](adr/0014-in-process-framework-surfaces.md),
[device identity](adr/0010-device-identity.md) and
[file-based encryption](adr/0016-file-based-encryption.md).
