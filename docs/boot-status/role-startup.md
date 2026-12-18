# Android 16 role startup and native waits

[Boot status](../boot-status.md) · [Earlier role diagnostics](timeline.md) · [Service ownership](../adr/0013-native-system-services.md)

The original Android services own role policy. The diagrams separate code
relationships from measurements. Dashed arrows denote conditional or inferred
relationships. A wake identifies the signalling thread, not the Java stack
that caused it.

## 1. Boot and service owners

```mermaid
flowchart TD
    I["guest-init · init actions"] --> Z["Zygote · ART and bionic"]
    Z -->|fork| S["system_server"]
    S --> P["PackageManagerService"]
    P --> W["package-parsing workers"]
    S --> U["User 0 startup"]
    U --> R["Role service"]
    R --> H["computePackageStateHash"]
    H --> L["PackageManagerInternal"]
    H --> D["DevicePolicyManagerInternal"]
    H --> G["Global settings and role flags"]
    L --> P
    R -. "when a grant is needed" .-> C["Permission module · role controller"]
    S --> N["ConnectivityService"]
    N --> M["PermissionMonitor.startMonitoring"]
    M --> B["BPF map operations"]
    S -->|sys.boot_completed| I
```

Edges show dependencies, not a serialized schedule. Package parsing and
ConnectivityService can wake the main thread independently of role work.
[Package diagnostics](../../java/device-services/src/dev/aim/server/PackageDiagnosticInputs.java)
can query the original helper. The diagnostic is not a replacement role service.

## 2. Role decision and persistence

```mermaid
flowchart TD
    A["Installed packages for user 0"] --> B["Paths and application enabled state"]
    A --> C["Enabled and disabled components"]
    D["Device and profile owners"] --> H["Package state digest"]
    B --> H
    C --> H
    E["Demo mode and wallet flag"] --> H
    H --> Q{"Compare with stored user digest"}
    F["Persisted role state"] --> Q
    Q -. "unchanged" .-> K["Reuse existing grants"]
    Q -. "grant required" .-> R["Request default roles"]
    R -. "success" .-> T["Update role state"]
    T --> F
    P["Package restrictions"] --> A
    X["Resident stop"] -->|request user 0 flush| P
```

The [helper fixture](../../crates/aim-services/tests/fixtures/package_bootstrap_java/com/android/server/policy/role/RoleServicePlatformHelperImpl.java)
documents the inputs. Earlier [hash comparisons](https://github.com/hahnlee/aim/issues/3224)
found differing enabled state for one component. Package restrictions and
role state can be persisted at different times. The traces below captured
neither digest values nor grant results, so they cannot establish a mismatch
or a redundant grant.

## 3. Who wakes the main thread

```mermaid
sequenceDiagram
    participant M as system_server main
    participant R as RoleControllerS
    participant F as ForegroundThread
    participant K as AIM / Darwin
    M->>K: Private futex wait
    Note over F,K: Foreground thread already in epoll_pwait
    R->>R: Handle role work
    R->>K: Write 8 bytes to looper FD
    K-->>F: kevent returns one event
    F->>K: Read 8 bytes from same FD
    F->>K: FUTEX_WAKE_PRIVATE on main wait address
    K-->>M: Wait returns
```

Four instrumented boots matched the wake to a TID, then matched the
foreground read to the last 8-byte write on that FD in the same process.
Two threads shared the truncated name. The main wait lasted 13.40–14.61 ms.
Write entry to read entry took 74–220 µs, including scheduling and tracing.
This is consistent with [earlier measurements](https://github.com/hahnlee/aim/issues/3221).
In four further boots the role thread used 13.43–15.86 ms of cumulative CPU
by the write. Its timed syscall intervals overlapping the main wait totaled
1.39–1.85 ms, including three private expedited barriers totaling 0.61–0.85 ms.
CPU and elapsed intervals overlap and must not be added.

## 4. Native dispatch and synchronization

```mermaid
flowchart TD
    A["ART / bionic"] --> D["linux_abi_dispatch"]
    D --> F["futex · private wait"]
    F --> T["table_wait / claim_waiter"]
    T --> P["Parker · os_sync wait and wake"]
    D --> E["epoll_pwait"]
    E --> K["kevent · host event buffer"]
    D --> V["read / write on eventfd"]
    V --> W["Shared counter and readiness pipe"]
    W --> K
    D --> B["membarrier"]
    B --> C["Caller fence and peer walk"]
    C --> Q{"Private memory barrier and peer in published wait?"}
    Q -->|yes| X["Atomic rendezvous with wait exit"]
    Q -->|no or SYNC_CORE| Y["Mach thread_info"]
    Y -->|running or unknown| Z["Interrupt via register read"]
    Y -->|not running| J["Scheduler synchronization"]
```

The [syscall dispatcher](../../crates/aim-linux-abi/src/sys/mod.rs) routes
[futex](../../crates/aim-linux-abi/src/sys/futex.rs), [eventfd](../../crates/aim-linux-abi/src/sys/event.rs),
[epoll](../../crates/aim-linux-abi/src/sys/epoll.rs) and
[membarrier](../../crates/aim-linux-abi/src/sys/mem.rs).
The [thread table](../../crates/aim-linux-abi/src/sys/thread.rs) pins peers
during inspection. The barrier never consumes a [park token](../../crates/aim-linux-abi/src/sys/park.rs).
The trace identified the private expedited command, not its exact guest caller.
