# btrfs-driver

A Rust library and experimental Btrfs driver for macOS, Windows and Linux.
Use it to read files and snapshots, mount an image or an array, or edit an
unmounted copy with [btrfs-admin](docs/ADMIN.md).

**Mounts default to read-only. Use disposable, trusted copies only.** A
writable mount changes its backing storage in place. Keep every member
dedicated to the driver until unmount. Never point the driver at valuable
data or a filesystem in use elsewhere.

**Access is permissive by default.** Anyone who can reach a writable mount
can modify eligible files. On Linux, use `btrfs-fuse --permissions` to have the
kernel check modes and POSIX ACLs. Fixed [Unix credentials](docs/ARCHITECTURE.md#access-policy)
are available only on read-only mounts.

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

## Native mounts

| Adapter | Writable storage | What the native tests cover |
| --- | --- | --- |
| [macOS FSKit](crates/btrfs-fskit/README.md) | One writable block resource | Intel and Apple silicon callbacks and unsigned builds. **Signed mounts remain unverified.** |
| [Windows WinFsp](crates/btrfs-winfsp/README.md) | Regular images or one locked partition volume, not a whole disk | Image mounts, reparse points, EAs, ACLs, a selected RAID1 root and a disposable VHD partition. |
| [Linux FUSE](crates/btrfs-fuse/README.md) | Images or exclusive block devices | Image and virtual block mounts, arrays, snapshots, ACLs and remounts with Linux Btrfs. |

Request writes with `--write` on FUSE and WinFsp, or `-W` on FSKit.
[Windows writeback](crates/btrfs-winfsp/README.md#windows-writeback) uses the
Cache Manager for eligible handles. [FUSE](crates/btrfs-fuse/README.md#kernel-writeback)
negotiates kernel writeback when available. Use `--buffered` instead for
driver-only batching, including Linux sparse seeks and append-only files.
FSKit batches data in the driver and uses the resource metadata cache.

**Check synchronization errors.** A successful buffered write can still fail
at publication. To publish before replying to each write, use `--write --sync`
or FSKit `-W -Y`. See [mounted writes](docs/TRANSACTIONS.md#mounted-writes)
for open handles, timestamps and error handling.

## Btrfs feature status

Writable open builds an in-memory index of all editable trees, including
snapshots. Large filesystems need enough RAM for the index and a commit plan.
The [file data budget](docs/TRANSACTIONS.md#eligibility-and-limits) defaults
to 8 MiB per transaction. It controls batching, not file size.

### Device profiles and recovery

All profiles below support reads and [conditional writes](docs/TRANSACTIONS.md#eligibility-and-limits).
System, metadata and data chunks can use different profiles.

| Profile | Read recovery | Write requirements |
| --- | --- | --- |
| SINGLE | None | Write to the member named by the chunk. |
| DUP | Retry the other copy. | Both copies must agree. Update both. |
| RAID0 | None | Split at stripe boundaries. |
| RAID1, RAID1C3, RAID1C4 | Retry a verified mirror. | Update all two, three or four copies. |
| RAID10 | Retry the other member of the pair. | Update both copies within each striped pair. |
| RAID5 | Reconstruct one bad stripe with P. | Write complete, previously free rows only. |
| RAID6 | Recover with up to two bad stripes. | Write P/Q in complete free rows with up to 255 data stripes. |

**Every write requires all members.** For [degraded read-only inspection](docs/BRINGUP.md#opening-a-volume),
use `OpenOptions::degraded()`, FUSE or WinFsp `--degraded`, or FSKit `-D` on
one surviving resource. Missing devices can hold newer changes. There is no
degraded write, rebuild, device add/remove/replace or hotplug.

The reader verifies reconstructed bytes against their original checksums.
RAID6 double recovery works within a single stripe unit; a failed multi-sector
data read retries by sector. `Volume::recovered_reads()` counts recoveries.
Reads never repair the device. See [offline repair](docs/TRANSACTIONS.md#scrub-and-repair)
and [interrupted publication](docs/TRANSACTIONS.md#interrupted-publication).

### Filesystem operations and formats

| Feature | Support and restrictions |
| --- | --- |
| Superblocks and members | Check a common generation, filesystem UUID and metadata UUID. Supply paths explicitly. |
| B-trees | Exact, predecessor and range lookup. Verify checksums, ownership, key bounds and generations. Concurrent misses share a load. |
| Checksums | CRC32C, xxHash64, SHA-256 and BLAKE2b-256. Single-device edits preserve uncompressed `NODATASUM` files but the reader never returns unchecked data. |
| Files and directories | Raw names, stable inode handles, enumeration, inline prefixes, shared extent slices and partial reads. |
| Timestamps | All adapters edit access and modification times. Rust, WinFsp and FSKit also edit birth and change times. |
| [Sparse files](docs/TRANSACTIONS.md#sparse-ranges-and-reservations) | Seek data and holes, punch holes and edit reservations. Preallocate and zero ranges on non-parity data. |
| [Compression](docs/TRANSACTIONS.md#compression) | Read and write zlib, Zstandard and Btrfs-framed LZO. Inherit directory properties. |
| Links | Hard links, extended references, inline symlinks and confined Windows reparse points. Create links offline, via FUSE or via FSKit. |
| Extended attributes | Read, set and remove binary `user.*` values, including [Windows EAs](crates/btrfs-winfsp/README.md#extended-attributes). |
| Permissions | Edit and inherit POSIX ACLs. FUSE can enforce them. SID mapping is read-only. No security-label enforcement, capability edits, fs-verity or encryption. |
| [Subvolumes and snapshots](docs/ADMIN.md#subvolumes-and-snapshots) | Select by ID. Create, fork, move, delete and set defaults offline. Nested subvolumes become stubs in snapshots. No cross-root moves. |
| [Transactions](docs/TRANSACTIONS.md) | Stage, read, abort and commit. Grow and shrink multilevel trees. Retain unchanged branches. Support legacy and skinny metadata. |
| [Space management](docs/TRANSACTIONS.md#chunk-growth) | Free-space extents, bitmaps and disabled caches. Grow data, metadata and mixed groups. Mixed groups require equal node and sector sizes. |
| [Reflinks](docs/TRANSACTIONS.md#reflinks) | Clone data and reservations via Rust or FUSE `copy_file_range`. Offline restore and deduplication. No native WinFsp or FSKit clone operation. |
| [Tree log](docs/TRANSACTIONS.md#tree-log-replay) | Opt-in replay of simple writes, creation, full replacements and user attributes on one device. Read-only inspection can omit fsynced changes. |
| [Inode flags](docs/TRANSACTIONS.md#inode-flags) | Enforce immutable and append-only protection. Special inodes never activate host devices. |
| [Quotas](docs/TRANSACTIONS.md#quota-groups) | Full and simple quotas, parent groups and limits. No repair of inconsistent counters. |
| [Replication](docs/REPLICATION.md) | Full and incremental v1/v2 streams, including encoded writes, preallocation and selected flags. |
| [Maintenance](docs/ADMIN.md) | Check, scrub, repair, label, [balance data groups](docs/ADMIN.md#balance-data-groups) and [defragment files](docs/TRANSACTIONS.md#file-defragmentation). No metadata balance, profile conversion or resize. |
| [Discard and TRIM](docs/ADMIN.md#device-trim-and-continuous-discard) | Offline image discard on all hosts. Device TRIM and continuous discard on FUSE and WinFsp. |
| [Extent tree v2](docs/BRINGUP.md#extent-tree-v2) | Reads, edits, growth, balance and recovery across global roots. Verified through FUSE and experimental tools, not the Linux Btrfs driver. |
| [Zoned storage](docs/BRINGUP.md#emulated-zoned-images) | Read-only emulated images with 256 MiB zones. No sequential allocation, zone reset, seed/sprout or RAID stripe tree. |

[Mount benchmarks](docs/PERFORMANCE.md) cover copies, small files, document saves
and explicit syncs. See [Windows results](docs/WINDOWS_PERFORMANCE.md) for
per-commit timings and [Linux results](docs/PERFORMANCE.md#results) for a
paired kernel comparison.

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
