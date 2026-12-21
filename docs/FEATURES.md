# Feature status

Supported Btrfs features by interface, RAID profile and on-disk format. Linked
rows point to the page with the full rules. Update this page in the same commit
that changes support.

| | Meaning |
| :---: | --- |
| ✅ | Supported |
| 🟡 | Partly supported. The cell or the linked page names the limits. |
| 🧪 | Experimental, or not yet verified on real hardware |
| ❌ | Not supported |
| ➖ | Doesn't apply |

## Not supported

- Removing or rebuilding a device while it's mounted (use `btrfs-admin`)
- Encryption and security labels
- Writes to native zoned devices, the RAID stripe tree, and seed devices
- Creating snapshots or subvolumes on a macOS mount (use `btrfs-admin` offline)

## Mounts by platform

The Rust API column is the library itself; the others are the native mount
adapters. The FSKit column describes what the extension implements. Signed
native mounts on macOS have not been verified, so treat that column as
experimental.

| Capability | Rust API | FUSE (Linux) | WinFsp (Windows) | FSKit (macOS) |
| --- | :---: | :---: | :---: | :---: |
| **Opening** | | | | |
| Read-only access | ✅ | ✅ | ✅ | ✅ |
| Writable access ([rules](TRANSACTIONS.md#eligibility-and-limits)) | ✅ | ✅ | ✅ | ✅ |
| Image files | ✅ | ✅ | ✅ | 🟡 attached as a device |
| Block devices | ✅ | ✅ | 🟡 writes to one locked partition | ✅ one resource |
| Multi-device arrays | ✅ | ✅ | ✅ | ❌ one resource |
| Choose a subvolume | ✅ | ✅ | ✅ | ✅ |
| [Degraded](BRINGUP.md#opening-a-volume) read-only inspection | ✅ | ✅ | ✅ | 🟡 one survivor |
| [Degraded writes](BRINGUP.md#degraded-writes) | ✅ | ✅ `--degraded --write` | ✅ `--degraded --write` | ❌ |
| Skip a pending tree log | ✅ | ✅ | ✅ | ✅ |
| [Replay](TRANSACTIONS.md#tree-log-replay) a pending tree log | 🟡 | 🟡 | 🟡 | 🟡 |
| [Emulated zoned](BRINGUP.md#emulated-zoned-images) images | 🟡 read-only | 🟡 read-only | 🟡 read-only | 🟡 read-only file URL |
| **Files and directories** | | | | |
| Create, write, truncate, rename, delete | ✅ | ✅ | ✅ | ✅ |
| Create hard links | ✅ | ✅ | ❌ | ✅ |
| Symbolic links | ✅ | ✅ | 🟡 create relative reparse points | ✅ |
| Create FIFOs, sockets, device nodes | ✅ inert | ✅ inert | 🟡 WSL reparse points | 🟡 create FIFOs and sockets, inspect device nodes |
| [Sparse files](TRANSACTIONS.md#sparse-ranges-and-reservations) and preallocation | ✅ | ✅ | 🟡 reserve only | 🟡 `F_PREALLOCATE` |
| [Reflinks](TRANSACTIONS.md#reflinks) | ✅ | 🟡 `copy_file_range` | ❌ | ❌ |
| Read and write [compressed](TRANSACTIONS.md#compression) data | ✅ | ✅ | ✅ | ✅ |
| Set the compression property | ✅ | ✅ | ❌ | ✅ |
| Timestamps | ✅ | 🟡 access and modify | ✅ | ✅ |
| `user.*` extended attributes | ✅ | ✅ | ✅ [as EAs](../crates/btrfs-winfsp/README.md#extended-attributes) | ✅ [+ macOS names](../crates/btrfs-fskit/README.md#macos-attribute-names) |
| [Inode flags](TRANSACTIONS.md#inode-flags) | ✅ | ✅ `chattr` | 🟡 DOS attributes in `user.DOSATTRIB` | 🟡 BSD protection and no-dump flags |
| Ownership and mode | ✅ | ✅ | 🟡 new files only | ✅ |
| POSIX ACL edits | ✅ | ✅ | ❌ | 🟡 via mode changes |
| Permission checks ([policy](ARCHITECTURE.md#access-policy)) | 🟡 read-only | ✅ `--permissions` | 🟡 projected DACLs | 🟡 fixed identity |
| Filesystem label | ✅ | ✅ | ✅ | ✅ |
| [TRIM and discard](ADMIN.md#device-trim-and-continuous-discard) | ✅ | ✅ | ✅ | ❌ |
| Case-insensitive names | ➖ | ➖ | ✅ `--ignore-case` | ➖ |
| [Create, snapshot and delete subvolumes](ADMIN.md#manage-a-mounted-filesystem) | ✅ | ✅ `btrfs-admin --mount` | ✅ `btrfs-admin --mount` | ❌ sandboxed |
| **Verified natively** | [suite](VALIDATION.md) | ✅ | ✅ | 🧪 |

Native mount tests cover:

- **[FUSE](../crates/btrfs-fuse/README.md):** mounts of images and virtual
  block devices, arrays, snapshots and ACLs. Linux Btrfs then remounts and checks
  the result.
- **[WinFsp](../crates/btrfs-winfsp/README.md):** image mounts, reparse
  points, EAs, ACLs, a selected RAID1 root, and writes to a disposable VHD
  partition.
- **[FSKit](../crates/btrfs-fskit/README.md):** callbacks and unsigned builds
  on Intel and Apple silicon. A signed mount hasn't run yet.

## Device profiles and recovery

Every profile can be read and written, as long as the
[write rules](TRANSACTIONS.md#eligibility-and-limits) are met. System, metadata
and data chunks can each use a different profile.

| Profile | Read | Write | Recovering from a bad read |
| --- | :---: | :---: | --- |
| SINGLE | ✅ | ✅ | None. The data has only one copy. |
| DUP | ✅ | ✅ | Retry the other copy. Writes update both. |
| RAID0 | ✅ | ✅ | None. Writes split at stripe boundaries. |
| RAID1, RAID1C3, RAID1C4 | ✅ | ✅ | Retry a verified mirror. Writes update all 2, 3 or 4 copies. |
| RAID10 | ✅ | ✅ | Retry the other member of the pair. |
| RAID5 | ✅ | 🟡 | Rebuild one bad stripe from P. Partial data writes are on by default. |
| RAID6 | ✅ | 🟡 | Rebuild up to two bad stripes. [Partial data writes](TRANSACTIONS.md#parity-writes) are on by default. Up to 255 data stripes. |

Rebuilt bytes are checked against their original checksums before they're
returned, and `Volume::recovered_reads()` counts each recovery. RAID6
double recovery works within a single stripe unit, and a failed read that spans
several sectors retries one sector at a time. Reads never write a fix back to
disk. For that, use [offline repair](TRANSACTIONS.md#scrub-and-repair).

> [!IMPORTANT]
> Writes need all members unless you [opt in](BRINGUP.md#degraded-writes) to
> degraded writes. After those, a missing device can't return and must be
> rebuilt. Missing devices can also hold newer changes.

| Device operation | Status |
| --- | :---: |
| Degraded read-only inspection | ✅ |
| [Degraded writes](BRINGUP.md#degraded-writes) | ✅ Opt-in on Rust, FUSE and WinFsp. Missing members must be rebuilt afterwards. |
| [Rebuild a missing device](ADMIN.md#rebuild-a-missing-device) | ✅ Offline, onto a blank image |
| [Add a device](ADMIN.md#add-a-device) | ✅ Blank image or exclusive adapter resource |
| [Remove a device](ADMIN.md#remove-a-device) | 🟡 Offline. Full-width groups need room for longer stripes. |
| [Replace a working device](ADMIN.md#resize-a-device) | ✅ Offline, with `resize-into` |
| [Resize a device](ADMIN.md#resize-a-device) | 🟡 Move displaced stripes during shrink or migrate an intact member to a smaller image. In-place resize preserves the number of superblock copies. |
| Hotplug | 🟡 `add_device` or `add_image` on a writable `Mount`; `attach_device` or `attach_path` on a degraded read-only `Volume` or `Mount` |

## Filesystem features

### Reading and integrity

| Feature | Status | Notes |
| --- | :---: | --- |
| Superblocks and members | ✅ | Checks a common generation, filesystem UUID and metadata UUID, and refuses halves of an array that were [changed separately](BRINGUP.md#degraded-reads). You supply member paths, and nothing scans disks. |
| B-trees | ✅ | Exact, predecessor and range lookup. Checks checksums, ownership, key bounds and generations. Concurrent misses share one load. |
| Checksums | ✅ | CRC32C, xxHash64, SHA-256 and BLAKE2b-256. |
| [Files without checksums](TRANSACTIONS.md#data-checksums) (`NODATASUM`) | 🟡 | Read as stored and counted by `Volume::unverified_reads()`. Single-device edits preserve uncompressed ones, but can't change, clone or send them. |
| Files and directories | ✅ | Raw names, stable inode handles, enumeration, inline prefixes, shared extent slices and partial reads. |
| [Compression](TRANSACTIONS.md#compression) | ✅ | Reads and writes zlib, Zstandard and Btrfs-framed LZO. New files inherit a directory's property. |
| Asynchronous I/O | ✅ | Request [priority](ARCHITECTURE.md#request-priority) is carried down to the device queues. Linux uses [`io_uring`](ARCHITECTURE.md#file-transfers) when it's available. |

### Writing

| Feature | Status | Notes |
| --- | :---: | --- |
| [Transactions](TRANSACTIONS.md) | ✅ | Stage, read, abort and commit. Multilevel trees grow and shrink, and unchanged branches stay put. Legacy and skinny metadata both work. |
| [Mounted writes](TRANSACTIONS.md#mounted-writes) | ✅ | Buffered by default, with `--sync` to publish each write before replying. Check `fsync` results, because errors can surface late. |
| Links | ✅ | Hard links, extended references and inline symlinks. Windows reparse points stay confined to the volume. |
| [Sparse files](TRANSACTIONS.md#sparse-ranges-and-reservations) | 🟡 | Seek data and holes, punch holes, preallocate and zero ranges, including on parity data. |
| [Reflinks](TRANSACTIONS.md#reflinks) | 🟡 | Clone through Rust or FUSE `copy_file_range`, and restore or deduplicate offline. WinFsp and FSKit have no clone operation. |
| Extended attributes | ✅ | Read, set and remove binary `user.*` values. |
| Permissions | 🟡 | Edit and inherit POSIX ACLs, which FUSE can enforce. WinFsp maps SIDs on both mount types. |
| [Inode flags](TRANSACTIONS.md#inode-flags) | ✅ | Enforces immutable and append-only. Special inodes never activate host devices. |
| [Tree log replay](TRANSACTIONS.md#tree-log-replay) | 🟡 | Opt-in. Replays simple writes, creations, full replacements and user attributes on one device. Read-only opens can skip the log, but they may miss fsynced changes. |
| [Quotas](TRANSACTIONS.md#quota-groups) | 🟡 | Full and simple quotas, parent groups and limits. Inconsistent counters block writable opens until an offline [rescan](ADMIN.md#rescan-quotas). |
| [Chunk growth](TRANSACTIONS.md#chunk-growth) | 🟡 | Grows data, metadata and mixed groups into aligned gaps between chunks and at member tails. |
| Large filesystems | 🟡 | Writable opens share packed checksum leaves. Common layouts reuse the extent map during planning. RAM must still fit the editable trees and commit plan. The [staging budget](TRANSACTIONS.md#memory-and-space) defaults to 8 MiB per transaction. It limits batching, not file size. |

### Subvolumes, snapshots and replication

| Feature | Status | Notes |
| --- | :---: | --- |
| Select a subvolume | ✅ | By ID, on every surface. |
| [Create, snapshot, move, delete, set default](ADMIN.md#subvolumes-and-snapshots) | ✅ | Through `btrfs-admin` offline or [on a mount](ADMIN.md#manage-a-mounted-filesystem), or through Rust. Nested subvolumes become stubs in snapshots, and nothing moves across roots. |
| [Send and receive](REPLICATION.md) | ✅ | Full and incremental v1/v2 streams, including encoded writes, preallocation and selected flags. Rust API. |

### Maintenance

Most of these are [`btrfs-admin`](ADMIN.md) commands that run on unmounted
images.

| Feature | Status | Notes |
| --- | :---: | --- |
| Check and scrub | ✅ | Read-only diagnostics, including allocation checks. |
| [Data and parity repair](TRANSACTIONS.md#scrub-and-repair) | ✅ | Replaces bad sectors and P/Q from an agreeing copy or a verified reconstruction. It isn't atomic, so work on a spare copy. |
| [Interrupted publication](TRANSACTIONS.md#interrupted-publication) | ✅ | Mirror repair can finish a superblock update that was cut short. |
| [Balance data groups](ADMIN.md#balance-data-groups) | 🟡 | Frees one data group at a time without changing its profile. |
| [Balance metadata and system groups](ADMIN.md#move-or-convert-a-group) | 🟡 | Relocate one group to fresh physical stripes, preserving its logical range. |
| [Convert profiles](ADMIN.md#move-or-convert-a-group) | 🟡 | One group per transaction. Requires spare unmapped space and a compatible stripe width. |
| [Defragment files](TRANSACTIONS.md#file-defragmentation) | 🟡 | Rust API only. |
| Restore and deduplicate | ✅ | Offline. |
| [Label](ADMIN.md#read-or-change-the-label) | ✅ | Through the Rust API, FUSE, WinFsp, FSKit or `btrfs-admin`. |
| [Discard and TRIM](ADMIN.md#device-trim-and-continuous-discard) | ✅ | Offline image discard on every host. Device TRIM and continuous discard on FUSE and WinFsp. |

### On-disk formats

| Format | Status | Notes |
| --- | :---: | --- |
| Sector and node sizes | ✅ | Sectors of at least 4 KiB, nodes up to 64 KiB, both powers of two. |
| Legacy and skinny metadata | ✅ | |
| Mixed data and metadata groups | 🟡 | Require equal node and sector sizes. |
| `METADATA_UUID` | ✅ | Writes preserve both identities. |
| Free space tree | ✅ | Extents or bitmaps per group. The v1 space cache must be disabled before a writable open. |
| [Extent tree v2](BRINGUP.md#extent-tree-v2) | 🧪 | Reads, edits, growth, balance and recovery across global roots. Verified through FUSE and experimental tools, not the Linux Btrfs driver. |
| [Zoned storage](BRINGUP.md#emulated-zoned-images) | 🟡 | Emulated images with 256 MiB zones, read-only. |
| [Native zoned devices](BRINGUP.md#native-zoned-devices) | 🟡 | Read-only on Linux, for unstriped profiles. No sequential allocation or zone reset. |
| RAID stripe tree | ❌ | |
| Seed and sprout devices | ❌ | |
| Encryption | ❌ | |
| [fs-verity](TRANSACTIONS.md#fs-verity) | 🟡 | Verified reads, measurement and unsigned enablement through Rust. No signature validation. |
| Security labels and capabilities | ❌ | They're neither enforced nor editable. |

## How support is verified

A ✅ here means a test covers it. The kind of test matters, though.

- **Cross-checks** read images that Linux tools created, through the Rust
  library, on any host. The [compatibility matrix](READ_COMPATIBILITY.md) and
  [array fixtures](ARRAY_FIXTURES.md) work this way.
- **Native mount tests** go through the real FUSE, WinFsp or FSKit stack. See
  [native validation](VALIDATION.md).
- **Linux round trips** write through the driver, then let Linux Btrfs remount
  and `btrfs check` the result in a disposable guest.
  [Differential fuzzing](FUZZING.md) compares whole workloads the same way.

[Performance](PERFORMANCE.md) has the benchmark numbers, with
[Windows](WINDOWS_PERFORMANCE.md) timings on a separate page.
