# PackageManager boot evidence

[Boot status](../boot-status.md) · [Native services](services.md) · [PackageManager design](../m4-packagemanager.md)

The default image runs the original PackageManager. These records cover
controlled native builds, host tests, Android comparisons and CTS runs.
Each result applies to the image, revision and test scope described there.

## Boot, installation and CTS

- [PackageManager bootstrap and permissions](package-bootstrap.md)
- [Package restoration and installer sessions](package-installs.md)
- [CTS campaigns and compatibility checks](package-cts.md)
- [Installer fixtures, process cleanup and reboot checks](package-fixtures.md)
- [Data templates, authorization and storage](package-templates.md)
- [CTS results, package queries and ABI coverage](package-queries.md)

## Runtime and package scanning

- [File locking, runtime behavior and Binder transport](package-runtime.md)
- [Package settings, APK parsing and metadata](package-parsing.md)
- [Scan registration, APEX and signing state](package-registration.md)
- [Settings readers and scan publication](package-settings.md)
- [Code verification and shared user identity](package-identity.md)

## Users, policy and app visibility

- [Shared IDs, domain verification and user state](package-domains.md)
- [User visibility, parcels and permission state](package-users.md)
- [Settings attachment and package state](package-state.md)
- [SELinux labels, usage and scan policy](package-policy.md)
- [AppsFilter, visibility and installed state](package-visibility.md)
- [Native libraries, ABI selection and signatures](package-libraries.md)
