# PackageManager bootstrap and permissions

[Boot status](../boot-status.md) · [PackageManager evidence](packages.md)

SystemServer starts the original Android PackageManagerService. It owns
package scans, permission state, shell commands and package publication.
The native service bridge still provides the package policy hooks described
in [ADR 0013](../adr/0013-native-system-services.md). Historical measurements
of the standalone package boot do not describe this startup path.
