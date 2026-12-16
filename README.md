# btrfs-driver

An experimental Btrfs driver for macOS, Windows and Linux. **Mounts default to
read-only.** The driver reads subvolumes and snapshots from single devices
and complete multi-device sets. [Writable mounts](docs/TRANSACTIONS.md#mounted-writes)
can change files on eligible single devices and complete arrays.
The three adapters support file data, names, timestamps and user attributes.
Linux FUSE and the Rust [transaction API](docs/TRANSACTIONS.md) also edit
POSIX ACLs.

**Use only disposable images or virtual disks.** A writable mount changes its
backing device in place. Never use valuable data, untrusted media, or a
filesystem in use elsewhere. Keep every member dedicated to the driver
until unmount. Physical-device support does not imply hardware validation.

**Access is permissive by default.** Anyone who can reach a writable mount
can modify eligible files. On Linux, use `btrfs-fuse --permissions` for
kernel mode and ACL checks, including on writable mounts. Fixed [Unix access
policies](docs/ARCHITECTURE.md#access-policy) remain read-only.

## Rust API

Opening an image, resolving names, reading metadata, and reading file data
are asynchronous. The caller supplies the executor. `Volume::open_image` selects
the default subvolume. Use `OpenOptions::new().subvolume(5).open_image(image)`
for the top-level tree. Pass all members to `OpenOptions::open_paths` or
`OpenOptions::open_devices` in any order. No disk scanning is required.

```rust
use btrfs_driver::{Error, Volume};

async fn read_header(image: &str) -> Result<Vec<u8>, Error> {
    let volume = Volume::open_image(image).await?;
    let id = volume.lookup(volume.root(), b"hello.txt").await?;
    let mut bytes = vec![0; 64];
    let n = volume.read(id, 0, &mut bytes).await?;
    bytes.truncate(n);
    Ok(bytes)
}
```

[Request priority](docs/ARCHITECTURE.md#request-priority) follows asynchronous
operations into device queues and shared metadata reads. Linux uses
[`io_uring`](docs/ARCHITECTURE.md#file-transfers) when available, with a
positional I/O fallback. See [asynchronous I/O](docs/ARCHITECTURE.md#asynchronous-io)
for concurrency, buffer ownership, and cancellation.

Use [btrfs-admin](docs/ADMIN.md) on Linux, Windows or macOS to manage
subvolumes and snapshots, restore a file by reflink, deduplicate files,
discard verified free space or finish a verified interrupted superblock
publication on unmounted image copies. No native mount runtime is required.

## Native mounts

Use `--write` on FUSE or WinFsp and `-W` on FSKit to request writes explicitly.
**Writable mounts buffer ordinary writes by default.** [WinFsp](crates/btrfs-winfsp/README.md#windows-writeback)
uses the Windows Cache Manager for eligible handles. [FUSE](crates/btrfs-fuse/README.md#kernel-writeback)
negotiates kernel writeback when available. Use `--write --buffered` for
driver-only buffering, including Linux sparse seeks and writes to synchronous
or append-only inodes. FSKit `-W` batches data and uses the resource metadata
cache. Use `--write --sync` or FSKit `-W -Y` to publish each write before
replying. **Check file synchronization errors.** A successful
cached write alone does not establish durability.
FUSE accepts one or more exclusive Linux block devices or images. WinFsp accepts
complete sets of regular images or one lockable single-partition Windows volume,
not a whole physical disk for writing. FSKit uses one writable block resource.

| Host    | Adapter                                 | Read verification                                              | Write verification                                                     |
| ------- | --------------------------------------- | -------------------------------------------------------------- | ---------------------------------------------------------------------- |
| macOS   | [FSKit](crates/btrfs-fskit/README.md)   | 🧪 Intel and Apple silicon callbacks and unsigned builds.      | 🧪 Data and metadata via callbacks. Signed mounts unverified. |
| Windows | [WinFsp](crates/btrfs-winfsp/README.md) | ✅ Image mounts, reparse points, EAs, ACLs and a read-only VHD. | ✅ Images, selected RAID1 root and a locked partition on a disposable VHD.                    |
| Linux   | [FUSE](crates/btrfs-fuse/README.md)     | ✅ Images, arrays, snapshots, ACLs and virtual block devices.   | ✅ Image and virtual block mounts; Linux Btrfs remount.                 |

✅ Native check passed · 🧪 Partial verification. Callback and build tests
do not establish that an operating system mounted the filesystem.

## Btrfs feature status

✅ Supported within the stated scope · 🟡 Partial · ⬜ Not implemented

**Writable size limits:** [local generation handoff](docs/ARCHITECTURE.md#offline-transactions)
can avoid reassembly, but writable open still visits all editable trees.
Each tree must fit 64 MiB of packed blocks and 1,048,576 items. All filesystem
trees together must fit 64 MiB of blocks. In-memory indexes use additional RAM.
File data staging defaults to 8 MiB per transaction and is configurable from
1 to 64 MiB. RAID5/6 data mounts cap batches at 8 MiB. Neither is a file size limit.
See [eligibility](docs/TRANSACTIONS.md#eligibility-and-limits), [Linux results](docs/PERFORMANCE.md)
and [Windows results](docs/WINDOWS_PERFORMANCE.md). Read-only opens do not
require the whole filesystem to fit these limits.

### Device profiles and recovery

| Profile                 | Read | Write | Recovery on a complete set                                                                                |
| ----------------------- | ---- | ----- | --------------------------------------------------------------------------------------------------------- |
| SINGLE                  | ✅    | 🟡    | No redundancy. Writes use the member named by the chunk.                                                                     |
| DUP                     | ✅    | 🟡    | Retry another physical copy. Writes require agreement and update both copies.                             |
| RAID0                   | ✅    | 🟡    | Split reads and writes at stripe boundaries. No redundancy.                                                                        |
| RAID1, RAID1C3, RAID1C4 | ✅    | 🟡    | Retry verified mirrors. Writes update all two, three or four copies.                                           |
| RAID10                  | ✅    | 🟡    | Retry a mirror within the striped pair. Writes update both members of each pair.                                                                   |
| RAID5                   | ✅    | 🟡    | Reconstruct one bad stripe with P. Write only complete, previously free rows.                     |
| RAID6                   | ✅    | 🟡    | Recover despite a second bad stripe. Write P/Q only in complete free rows, up to 255 data stripes. |

**All members are required by default and for every write.** For [degraded
read-only inspection](docs/BRINGUP.md#opening-a-volume), use
`OpenOptions::degraded()`, FUSE or WinFsp `--degraded`, or FSKit `-D` on
a single surviving member. Missing devices can contain newer changes.
The writer can append chunks with the existing profile and stripe placement. [Write requirements](docs/TRANSACTIONS.md#eligibility-and-limits)
apply to every profile. [Interrupted publication](docs/TRANSACTIONS.md#interrupted-publication)
can leave the set unusable.
The driver checks each candidate against
the original checksum or metadata constraints. RAID6 double recovery requires
the requested range to fit one stripe unit; failed multi-sector data reads
retry by sector. `Volume::recovered_reads()` counts verified mirror and parity
recoveries. Reconstruction does not repair the device. [Explicit data and parity
repair](docs/TRANSACTIONS.md#scrub-and-repair) is offline only.
There is no degraded write, rebuild, device add/remove/replace or
hotplug. System, metadata and data chunks can use different profiles. See [array fixtures](docs/ARRAY_FIXTURES.md).

### Filesystem operations and formats

| Feature                        | Status | Scope                                                                                                                                       |
| ------------------------------ | :----: | ------------------------------------------------------------------------------------------------------------------------------------------- |
| Superblocks and members        | ✅      | Verify a common generation and both filesystem and metadata UUIDs. No automatic device discovery.                                             |
| B-trees and cache              | ✅      | Exact, predecessor and range lookup. Verify ownership, key bounds, generation and checksums. Coalesce cache misses.                         |
| Checksums                      | ✅      | CRC32C, xxHash64, SHA-256 and BLAKE2b-256 for data, metadata and superblocks. Preserve opaque uncompressed `NODATASUM` files on single-device edits. No unchecked data reads.                                      |
| Files and directories          | ✅      | Raw byte names, lookup, `.` and `..`, enumeration, stable inode handles, partial reads and EOF.                                             |
| Inodes and timestamps          | ✅      | Edit access and modification times on all adapters, birth and change times via Rust, WinFsp and FSKit. Host precision varies.                                    |
| Inline and regular extents     | ✅      | Read inline prefixes and slices of shared extents. Verify the full stored sector before returning a partial read.                           |
| Sparse files and preallocation | ✅      | Seek data and holes, punch holes and edit shared or sliced reservations. Preallocate or zero ranges with optional `KEEP_SIZE` on non-parity data. FSKit supports temporary and persistent noncontiguous reservations at physical EOF. |
| Compression                    | ✅      | Read and write zlib, Zstandard and Btrfs-framed LZO. [Inherit directory compression properties](docs/TRANSACTIONS.md#compression). |
| Hard links and symbolic links  | 🟡     | Shared identity, extended inode references, raw inline targets and confined Windows reparse points. Create links offline, via FUSE or via FSKit.                    |
| Extended attributes            | 🟡     | Read, set and remove binary `user.*` values, including [Windows EAs](crates/btrfs-winfsp/README.md#extended-attributes).            |
| Permissions and ACLs           | 🟡     | Edit and inherit POSIX ACLs. Linux FUSE can enforce caller permissions. Fixed credentials and SID mapping are read-only.                        |
| Subvolumes                     | ✅      | Select by ID on all adapters. [List nested roots, create, move, delete and change defaults or read-only flags](docs/ADMIN.md#subvolumes-and-snapshots) offline on all hosts. Only the selected tree accepts file edits.                          |
| Snapshots                      | ✅      | [List, create, fork and delete](docs/TRANSACTIONS.md#subvolumes-and-snapshots) read-only and writable snapshots via Rust or offline tools. Shared data, private metadata on edit, deleted-source support and nonrecursive nested stubs. No native Finder or Explorer snapshot controls.             |
| Copy-on-write transactions     | 🟡     | Stage, read, abort and commit. Grow and shrink multilevel trees. Support legacy and skinny metadata. Retain unchanged leaves and complete internal branches.                                         |
| Mounted writes                 | 🟡     | Create, rename and remove names on all adapters. Retain displaced inodes through final close on FUSE, FSKit and WinFsp writeback. Kernel writeback by default where supported on Linux and Windows. Configurable staging budget.                            |
| Offline namespace edits        | 🟡     | Create files and directories, move, exchange or replace names, link, unlink and remove empty directories. No cross-root moves.                    |
| Space management               | 🟡     | Handle free-space extents, bitmaps and disabled caches. [Grow data, metadata and mixed groups](docs/TRANSACTIONS.md#chunk-growth) on single devices and arrays.                       |
| Reflinks and deduplication     | 🟡     | [Clone](docs/TRANSACTIONS.md#reflinks) data and reservations via Rust or FUSE `copy_file_range`, including from read-only snapshots. [Offline restore and dedup](docs/ADMIN.md#restore-and-deduplicate-files) on all hosts. No native WinFsp or FSKit clone callback. No `FICLONE` or `FIDEDUPERANGE` ioctls.                                                            |
| Superblock recovery            | 🟡     | Select a valid committed copy. [Explicit recovery](docs/TRANSACTIONS.md#interrupted-publication) checks a one-generation transition across all members. |
| Tree log and replay            | 🟡     | Read-only `--ignore-log` exposes committed roots. Recent fsynced data may be missing. No replay or writable bypass.                                                                          |
| Special files and inode flags  | 🟡     | Inert special inodes and [inode flags](docs/TRANSACTIONS.md#inode-flags). Enforce immutable and append-only protection. No device activation or unchecked reads.                               |
| Security metadata              | ⬜     | No security-label enforcement, capability changes, fs-verity, encryption or security descriptor writes.                                     |
| Quotas                         | 🟡     | [Enable and enforce full or simple quotas](docs/TRANSACTIONS.md#quota-groups). Manage parent groups and limits. No repair of inconsistent counters. |
| Replication                    | 🟡     | [Full and incremental v1/v2 streams](docs/REPLICATION.md), including v2 encoded writes, preallocation and selected inode flags. Bounded receive; no encryption.                                                                                      |
| Maintenance                    | 🟡     | [Metadata and allocation checks, scrub and offline repair](docs/ADMIN.md), labels and [bounded defrag](docs/TRANSACTIONS.md#file-defragmentation). No balance, relocation or resize. |
| Image discard                  | ✅     | [Reclaim verified free data space](docs/ADMIN.md#discard-free-image-space) offline in sparse Linux, Windows and macOS images. Includes mirrors and complete parity rows. No device TRIM or continuous discard. |
| Extent tree v2                 | 🟡     | [Experimental reads, edits and recovery](docs/BRINGUP.md#extent-tree-v2) across global roots. Chunk growth requires a single active selector. Verified with experimental tools, not a native kernel mount. |
| Zoned storage                  | 🟡     | [Read-only emulated zoned images](docs/BRINGUP.md#emulated-zoned-images) with fixed superblocks and 256 MiB zones. No native sequential allocation or zone reset. |
| Additional storage formats     | 🟡     | Mixed data/metadata groups with equal node and sector sizes. No seed/sprout or RAID stripe tree.                         |

[Linux performance measurements](docs/PERFORMANCE.md) compare first and
repeat reads, batched overwrites and per-write `fsync` on disposable disks.

See [read-only filesystem requirements](docs/BRINGUP.md) and
[driver interfaces](docs/ARCHITECTURE.md). [btrfs-diskformat] defines the
on-disk records.

## Test on another platform

Download **`btrfs-fixtures`** from a trusted [Native validation run](https://github.com/GodTamIt/btrfs-driver/actions/workflows/native.yml)
into `target/fixtures/`, or run `just fixtures` on Linux and copy that directory.
Check the empty and populated images without a mount on any platform:

```sh
cargo run --locked -p btrfs-conformance -- check target/fixtures
```

[Native validation](docs/VALIDATION.md) covers prerequisites, native mount commands
and what CI verifies. The same suite checks names, file sizes, byte ranges and EOF
through the Rust reader and each mount. Read-only tests require unchanged
hashes. Writable tests use disposable copies and reopen committed data.
The [compatibility matrix](docs/READ_COMPATIBILITY.md) covers all 16 combinations
of checksum and compression settings. [Array fixtures](docs/ARRAY_FIXTURES.md)
exercise populated RAID sets and snapshots, including a deleted source.
[Differential fuzzing](docs/FUZZING.md) compares seeded read, write and
namespace workloads against Linux Btrfs in a disposable guest. CI runs the
array, snapshot, emulated zoned and writable FUSE block tests plus all seven differential profiles.

## Development

From a worktree on Linux or Apple silicon macOS:

```sh
nix develop path:./nix    # or use direnv with the checked-in .envrc
just check                # formatting, Clippy, tests, doctests and API docs
just doc                  # target/doc/btrfs_driver/index.html
just check-images         # read target/fixtures without mounting
just compat-images        # generate target/compat on Linux
just check-compat         # read target/compat on any host
just test-mount           # opt-in; see native prerequisites above
just fuzz target/fuzz     # opt-in; x86_64 NixOS, new output directory
just test-block-write target/block-write  # opt-in; private Linux guest
just test-send target/send                # Rust and Linux exchange streams on private virtual disks
just test-array-write target/array-write  # opt-in; FUSE writes, Linux remounts and scrubs
just bench-mount target/bench  # opt-in; compare release FUSE with Linux Btrfs in KVM
```

Use `path:./nix` with versions of Nix whose libgit2 lacks SHA-256 support.

Without Nix, use the Rust toolchain in [nix/rust-toolchain.toml](nix/rust-toolchain.toml)
and run `cargo test --workspace` and `cargo clippy --workspace --all-targets -- -D warnings`.
Linux image tests need `mkfs.btrfs`. Windows builds need the tools in the
[WinFsp guide](crates/btrfs-winfsp/README.md). The development shell uses
nightly rustfmt for import grouping only.

To test a local checkout of [btrfs-diskformat] at `../../btrfs-diskformat`:

```sh
cargo test --workspace --config 'patch."https://github.com/GodTamIt/btrfs-diskformat".btrfs-diskformat.path="../../btrfs-diskformat"'
```

Cargo may update `Cargo.lock` for the patch. Keep the pinned Git source in the
committed lockfile.

## Git worktrees

Use Git with SHA-256 support. The parent directory holds the bare clone; each
branch has a sibling worktree named after it. To clone an existing `main`:

```sh
mkdir btrfs-driver && cd btrfs-driver
git clone --bare git@github.com:GodTamIt/btrfs-driver.git .bare
printf 'gitdir: %s/.bare\n' "$PWD" > .git
git config remote.origin.fetch '+refs/heads/*:refs/remotes/origin/*'
git fetch origin
git worktree add main main
git branch --set-upstream-to=origin/main main
```

From `btrfs-driver/`, use `git worktree add -b my-change my-change main` for a
new branch. Run Cargo from `main/` or `my-change/`, not the bare parent.

## License

`btrfs-driver` is licensed under the [BSD 2-Clause license](LICENSE-BSD).

The Windows executable links GPL-3.0 bindings. See
[WinFsp licensing](crates/btrfs-winfsp/README.md#licensing) for redistribution terms.

[btrfs-diskformat]: https://github.com/GodTamIt/btrfs-diskformat
