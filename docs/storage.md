# Storage: case-sensitive disk images

Android's filesystems are case-sensitive; the Mac's system volume is not.
The pinned image holds names that differ only in case, and apps create
such names in `/data`. So the guest's files live in case-sensitive APFS
disk images (`crates/aim-storage`), which the user attaches without admin
rights and which stay hidden from the Finder (`nobrowse`):

| Image | What | Format | Where |
| --- | --- | --- | --- |
| Data image | the guest's writable data of one data directory | sparse (ASIF), read/write | `<data>.asif`, mounted at `<data>` |
| System image | the pinned original and its translation cache | uncompressed (UDRO), read-only | `_build/android16-image.dmg`, mounted at `_build/android16-image` |
| Derived image | the system image plus `image/overlay.toml` and the overlay's translations | a shadow file over the system image | `target/aim/derived.shadow`, mounted read-only at `target/aim/derived` |

## Data image

`guest-init --run --data DATA` (and so `cargo aim boot` and `cargo aim
bench`) keeps everything of `DATA` in `DATA.asif` beside it:

- **Created on demand**: an APFS clone (`clonefile`, a copy on another
  volume) of a data template in `guest-init --userdata DIR` (`cargo aim
  boot` and aimctl pass `target/aim/userdata`, docs/first-boot.md), which
  is instant: the one a build-time first boot made for the booted image
  and the Mac's SKU (`userdata/template` node), else the empty image
  `DIR/empty.asif` (`userdata/empty`). A template keeps its files in
  `template/` beside the guest's `data/`, not in it: `/data` is
  file-encrypted with the new directory's own keys, so guest-init moves
  them in once `init_user0` has made their directories, each taking its
  directory's policy (ADR 0016). Without one, `diskutil image create blank --format ASIF` with no
  filesystem, then `newfs_apfs -e` (case-sensitive APFS, volume
  `aim-data`), about 0.5 s more of a first boot (#563). Clones share the
  template's volume UUID, which the guest does not see. Its size is only
  a ceiling: the size of the Mac volume holding the image
  (`aim_storage::data::ceiling`), which is what `df /data` shows; the
  file holds only what the guest wrote. Nothing is preallocated. An image found smaller than that at attach (made with the
  64 GB ceiling used before, or moved to a larger disk) is detached, grown
  with `diskutil image resize`, which keeps its data, and attached again;
  that costs about a second once.
- **Attached at start, detached at stop**. A guest-init worker runs
  `diskutil image attach --noMount`, finds the image's single APFS volume
  in the IORegistry and checks that the exact image is writable,
  unmounted and has no shadow. When the unprivileged caller owns the
  device node and mount directory, it runs `/sbin/mount_apfs`. The
  kernel must report the expected device and mount point, writable with
  `nodev,nosuid,noowners,nobrowse,noatime`. On command failure it
  rechecks the attachment and mount point before trying Disk Arbitration.
  Other owners use Disk Arbitration directly. Its callback and the
  kernel mount must agree. Recovery can still eject a confirmed attachment
  and retry with the combined diskutil command. All paths request
  `nobrowse` and `noatime`, including after a resize.
  Finder examines every mounted volume when one appears, `nobrowse` or not,
  and again when it is told that a directory in the volume's root changed its
  metadata. That costs Finder and `diskarbitrationd` about a second of CPU each
  time (18 volumes mounted). So init does not write a host mode the
  directory already has (its ctime stays), and an fs-verity proof is published by
  an exclusive rename, not a hard link, which XNU reports as a change of the
  `fs-verity` directory.
  Normal teardown uses `diskutil eject` at boot end, timeout, SIGINT or
  SIGTERM. The volume holds `/data`, `/metadata` and `/cache`.
  Meanwhile the boot lays out its
  runtime directory (`DATA.run`: `/dev`, sockets, the path map, logs),
  which is not on it, initializes the property areas, writes the APEX
  list and loads init's scripts. With an unconditional `mount_all` in
  `on fs`, init starts early services and waits at the first `mount_all`.
  Other images wait during preparation. While `DATA.run/data-pending`
  exists, guests see the underlying image paths and defer discovery of
  fscrypt and fs-verity. The mount publishes both owners, removes the
  marker and lets init continue. The runtime directory earlier
  boots kept in the image (`DATA/run`) is removed at the mount.
- **One user**: guest-init holds an exclusive lock on `DATA.lock` while the
  image is attached. A second guest-init on the same data fails at once.
- **Crash recovery**: an image found attached at start belongs to a
  guest-init that died without detaching; it is detached and attached
  again, and APFS replays its journal. If the attach fails, `fsck_apfs -y`
  repairs the volume and the attach is retried.
- **Owners persist**: a guest's chown, chmod and file creator are an xattr
  on the file itself (`docs/guest-init-contract.md` section 6), so they
  are in the image with the data. They used to be in the runtime
  directory's table, which each boot wiped (#261).
- After a stop, the boot's logs stay in `DATA.run/logs` until the next
  boot.
- **Bounded waits**: every disk image tool call has a time limit (two
  minutes; half an hour for converting an image). A hung storagekitd
  (#425) makes the boot fail with that call named instead of hanging it.
  Formatting a freshly attached blank image retries `newfs_apfs`'s raw-device
  EPERM/EBUSY diagnostic every 200 ms, sharing a 20-second deadline across
  attempts (#2278). Other errors and failures with format progress are returned
  immediately. A persistent denial reports the device, attempt count, elapsed
  time and last error; normal eject is attempted on either outcome, with any
  cleanup failure retained.
- A data directory from before data images (a plain directory with
  content) is refused; move it away or remove it.
  `aim_storage::data::remove` removes a data directory with its image.

### Space: the Mac's free space, less a reserve

The ceiling is the Mac's whole volume, so the real limit is its free
space. APFS in a sparse image reports its host volume's free space as its
own (thin provisioning): `df` of a data image on a volume with 650 MB free
shows 650 MB available. Past that, the image cannot grow, and its writes
do not fail with ENOSPC: they fail with EIO, and the image is detached
under the running guest (measured: a 1 GB host volume, writes into a data
image on it failed with EIO with 21 MB still free, and the volume
vanished).

So the syscall layer keeps the last 1 GiB of every volume behind a
writable path map entry out of the guest's reach
(`crates/aim-linux-abi/src/sys/space.rs`), as a Linux filesystem keeps
reserved blocks:

- statfs and fstatfs report the reserve as used (`f_bfree`, `f_bavail`),
  so Android's low-storage checks (`StorageManager`, installd's free
  space, the device storage monitor, all statfs) see the space the guest
  may really use;
- write, pwrite, writev, pwritev, copy_file_range, sendfile and splice
  into a regular file on such a volume are cut short at the reserve, and
  fail with ENOSPC when nothing is left; fallocate fails with ENOSPC.

A statfs per write would cost a syscall each, so each process holds a
budget of bytes it may write unchecked, a 64th of the room left (at most
16 MiB). The lean syscall path (`trampoline.S`) charges write and pwrite
to it and sends the write to Rust once it runs out, where the volumes
are looked at again. Many processes writing at once still stop short of
the reserve, and writes through shared mappings, which are not counted,
fall into it. `tests/data_image.rs` fills a small volume under the
guest's `/data`: `dd` stops with ENOSPC, `df` shows 0 available, the
volume keeps its reserve, and `fsck_apfs` finds it clean.

### Space: TRIM, and compaction at stop

Measured on macOS 27 (26A428), M2 Pro:

| Image | 1 GiB written, deleted, then stopped |
| --- | --- |
| Sparse bundle, 1 MiB or 8 MiB bands | keeps all of it: APFS's TRIM frees no band, and `hdiutil compact` returned 3 MB |
| ASIF | APFS TRIMs, and ASIF punches the TRIMmed chunks out of its file, but only once about 2 GiB are free: 1.75 GiB freed stay, 2 GiB are returned at unmount |
| ASIF with compaction at stop | none: the file is back at an empty image's size (`tests/data.rs`, `deleted_data_returns_to_the_host_at_stop`) |

APFS TRIMs once about a 32nd of its container has been freed (64 GB:
1.75 GiB freed stay, 2 GiB return; 16 GB: 300 MB stay, 700 MB return; a
494 GB container kept 18 GiB freed through an unmount). Hence ASIF rather
than a sparse bundle, and at stop, when the image's file holds more than
512 MiB beyond what its volume uses (`ATTR_VOL_SPACEUSED`; statfs's used
blocks count the host's use too), the stop (`data::compact`, which `aimctl`
runs once guest-init has exited) allocates a 24th of the
container in the volume without writing it (`F_PREALLOCATE`), unlinks the
file while it is open, closes it and runs `F_FULLFSYNC` on the volume:
APFS then TRIMs all free space, and the file shrinks to what the guest's
files use. The TRIM runs in the background: the extents freed last go at
once, the rest with a scan 1 to 2 s later, and an unmount before that drops
it. So the stop waits until the file has kept its size for 2.5 s, 10 s at
most (measured on macOS 27.0.1, M6, 994 GB container: unmounting at once
kept the deleted 1 GiB in about half of the stops; waiting returned it in
all, #3245; a real guest's file went from 10.0 to 2.7 GiB in a stop of 5.6 s
instead of 0.7 s). Nothing is written, and a stop with less to return skips it; it
needs only free space in the container, which is the Mac's. Without the
full sync the TRIM waits for the next mount; a preallocation released at
close counts as nothing freed; and extending the file over its
preallocation (as compaction did with a 64 GB ceiling) writes zeros into
the image.

## System image

The `image` node of `cargo aim` (docs/build.md) builds it once per pin:

1. The archive of `image/original.lock` is checked against its sha256.
2. A blank case-sensitive ASIF volume (`aim-system`, 32 GB ceiling) is
   attached writable, and `android-image-extract` extracts the archive
   into its `root/`, recording the archive's sha256 in `root.identity`.
   The extraction fails if a name collides with another, which on this
   volume cannot happen: every path of the archive's partitions and APEX
   payloads is there.
3. `linux-translate --image` translates every AArch64 ELF of `root/` into
   `translated/`: the translation cache, as in `~/Library/Caches/aim`
   (entries keyed by the original's sha256 and the translator version),
   with its index keyed by the path relative to `root/` instead of the
   host path, since the mount point and device change on every attach.
4. The volume is converted to an uncompressed read-only image
   (`diskutil image create from --format UDRO`) and published with a
   rename, then attached read-only and hidden at
   `_build/android16-image`. An image in another format (the compressed
   ULFO it used to be) is built again, and the derived images over it are
   replaced.

Volume layout:

```
root/               the guest's root: the original files, byte-identical,
                    with their SELinux labels (dev.aim.xattr.security.selinux)
                    and original owners and modes (dev.aim.android-inode)
root.identity       the archive's sha256
translated/         <sha256>-v<VERSION>/{meta,elf}: translated copies
translated/paths/   <sha256 of the path relative to root/> -> "<ino>:<size>:<mtime> <sha256> <summary>"
                    (the summary names the entry's outcome; crates/aim-linux-abi/src/cache.rs)
```

An existing image is never rewritten: other checkouts may link and use
it. The node checks its identity and attaches it; a Mac restart detaches
it, and the next `cargo aim build` (or `test`, `boot`, `bench`) attaches it
again. `aim_paths::original_image()` is `_build/android16-image/root`
(beside the real image file, so a worktree that links the image finds the
same mount).

**It is a local build artefact.** The image holds the pinned Google
system image's content; it is never committed or distributed, like the
archive it is built from and the extracted tree it replaces.
Distribution of the base image is covered by [gsi-base.md](gsi-base.md).

### Derived image

The `derived-image` node attaches the system image with a shadow file,
`target/aim/derived.shadow`, which takes every write, applies the overlay
to its `root/` (`aim_android_image::assemble::apply`) and writes the
derived identity. Before sealing the shadow it indexes original Android
owner and mode attributes in `android-inodes-v1` beside `root/`. Readers
share the read-only mapping and check device, inode and ctime. A missing
index or a miss falls back to the inode xattr. The `translation-cache` node
then attaches the shadow writable again and runs `linux-translate --image`
for the overlay files or, after a translator version change, every file.
The volume stays attached read-only at
`target/aim/derived`; `aim_paths::derived_image()` is
`target/aim/derived/root`. The shadow holds only the changes (tens of
MB), where the derived image used to be an APFS clone of the whole
extracted tree. A shadow that does not attach or holds another identity
is replaced.

### Lookup order in linux-run

After translation, `linux-translate --image` publishes a sorted snapshot
of the path links as `translated/paths-v1.bin` by atomic rename. On a
read-only volume, processes share its pages through Darwin `MAP_SHARED`.
The header identifies the paths directory. Each lookup checks the file's
inode, size and modification time against the stored link target.
Older images and writable volumes use individual links. On a mapped
snapshot miss, the runtime opens the original first. A complete non-ELF
header rules out translation. A possible AArch64 ELF or an inconclusive
read still checks the individual links and user cache in order.

For a file under its root `R`, linux-run looks in the image's cache
`R/../translated` first, then in the user cache (`--cache`, default
`~/Library/Caches/aim/translated`, indexed by host path), and rewrites at
load time only what neither has: code made at run time, libraries inside
APKs, and files in `/data`. With an empty user cache, the image's
programs run with no load-time rewriting
(`crates/aim-linux-abi/tests/image_cache.rs`).

### Measurements

The pinned archive (`arm64-v8a-playstore-ps16k-36_r07`) on an M2 Pro,
macOS 27, with other builds loading the machine:

| | Size |
| --- | --- |
| The extracted tree `_build/android16-image-full` (case-insensitive, 7 files lost) | 3.8 GB |
| Its translation cache | 520 MB |
| The volume (tree and cache) | 4.6 GB used |
| UDRO (uncompressed), chosen | 4.75 GB |
| ULFO (lzfse), used until 2026-09-29 | 2.12 GB |
| UDZO (zlib) | 2.12 GB |
| ULMO (lzma) | 1.69 GB |

Read cost, all 4,453 files (3,920 MiB) of `root/` read once with one
thread right after attaching (cold: every block decompressed), then again
(warm: the page cache):

| | Cold | Warm | Build (convert) |
| --- | --- | --- | --- |
| ULFO | 7.2 s, 546 MiB/s | 0.51 s | 4 s |
| UDZO | 10.7 s, 368 MiB/s | 0.44 s | 10 s |
| ULMO | 71.8 s, 55 MiB/s | 69.7 s, 56 MiB/s | 83 s |

lzma is 20 % smaller, but its reads are never cached. Space is not the
constraint, so the image is uncompressed: the same read right after
attaching, on 2026-09-29 (load 1-3; the image file itself was in the host's
file cache both times, so this is the decompression alone): ULFO 3.86 s
(1,015 MiB/s), UDRO 0.81 s (4,862 MiB/s); warm 0.41 and 0.43 s. First
boots of fresh data images (docs/perf-baseline.md), seconds since
guest-init's start, the first boot after building the image and a second
one:

| | zygote launched | `boot_progress_start` | `system_run` | `pms_ready` |
| --- | --- | --- | --- | --- |
| ULFO, first | 3.49-3.89 | 4.31 | 7.51 | 13.7 |
| UDRO, first | 3.24 | 3.94 | 6.16 | 12.1 |
| ULFO, second | 2.88 | 3.54 | 6.22 | 11.9 |
| UDRO, second | 2.90 | 3.58 | 5.39 | 10.7 |

The whole `image` node (extraction, translation, conversion) takes about
85 s.

## Security agent

The Mac's security agent (Exosphere) scans a volume's freshly written
files for a while and keeps them open, so a detach may find the volume
busy; detaching retries for 20 s (2 min for the system image's build
volume), then unmounts by force. At a guest's stop the agent still held
a database of the boot's after 21 s, so every stop waited out those 20 s:
guest-init now syncs the data volume first (`sync_volume_np`, a full
sync, waited for) and waits 2 s, and the forced unmount then only closes
the agent's reads.
