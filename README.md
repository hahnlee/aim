# AIM — Android on macOS

AIM runs Android 16 arm64 apps as ordinary macOS processes on Apple Silicon,
without a VM or hypervisor. A Linux syscall layer runs in each process.
Android services and drivers reach macOS through Binder and host calls.

## Build and boot

Set up the [toolchain](docs/build.md#requirements) and
[pinned Android image](docs/gsi-base.md), then run from the checkout root:

```sh
cargo aim build
cargo aim boot          # one device window
```

Use `cargo aim boot --windows` for individual app windows. For a
[headless boot](docs/boot-status.md#how-to-reproduce), use disposable data.
`cargo aim status` explains stale build inputs. `cargo aim test` runs unit tests.

[Boot flow](docs/boot-flow.md) · [Boot status](docs/boot-status.md) · [Architecture](ARCHITECTURE.md) ·
[Guides](docs/README.md) · [Contributing](CONTRIBUTING.md) ·
[Agent instructions](AGENTS.md) · [Licensing](LICENSING.md)
