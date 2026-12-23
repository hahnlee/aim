# PackageManager

[Boot status](../boot-status.md) · [Native services](services.md)

SystemServer starts the original Android PackageManagerService. It owns
package scans, permission state, shell commands and package publication, and
nothing of ours runs in its place or beside it
([ADR 0013](../adr/0013-native-system-services.md)).
