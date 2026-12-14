# btrfs-driver

An experimental, read-only Btrfs driver for macOS, Windows and Linux.

The driver reads the default or a selected subvolume of a single-device
Btrfs image. Use disposable images and keep them unchanged until unmount.
Do not use live filesystems, valuable data, or untrusted media.

## Rust API

Opening an image, resolving names, reading metadata, and reading file data
are asynchronous. The caller supplies the executor. `Volume::open_image` selects
the default subvolume. Use `OpenOptions::new().subvolume(5).open_image(image)`
for the top-level tree.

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

See [asynchronous I/O](docs/ARCHITECTURE.md#asynchronous-io) for concurrency,
buffer ownership, and cancellation.

## Native mounts

| Host | Adapter | Verification |
| --- | --- | --- |
| macOS | [FSKit](crates/btrfs-fskit/README.md) | 🧪 Image reads, block-device callbacks and unsigned app build. Signed mounts are unverified. |
| Windows | [WinFsp](crates/btrfs-winfsp/README.md) | ✅ Read-only mounts on Windows Server 2025 with WinFsp 2.1. |
| Linux | [FUSE](crates/btrfs-fuse/README.md) | ✅ Read-only mounts with `fusermount3` 3.15 or later. |

## Btrfs feature status

✅ Supported · 🟡 Partial · ⬜ Not implemented

| Feature | Status | Scope |
| --- | :---: | --- |
| Volume discovery and superblock mirrors | ✅ | The newest valid copy supplies the label, UUID and capacity. |
| Chunk mapping and device profiles | 🟡 | SINGLE and DUP. A failed DUP read or checksum check retries the other copy. |
| B-tree reads and metadata integrity | ✅ | Exact, predecessor, and range searches. Child identity, generation, level, and key bounds are checked against the parent. |
| Verified metadata cache | ✅ | Per-volume Moka cache with a configurable byte target and shared concurrent loads. |
| Directory traversal and lookup | ✅ | Nested directories, byte names, `.` and `..`. Host name restrictions apply. |
| Inode metadata and timestamps | ✅ | Mode, numeric UID/GID, links, size, allocation, and nanosecond access, modification, change, and optional creation times. Host precision varies. |
| Regular file reads | ✅ | Inline data, slices of shared extents, partial reads, sector boundaries, and EOF. |
| Sparse files and preallocation | ✅ | Gaps, explicit holes, and unwritten preallocation read as zeros. |
| Data and metadata checksums | ✅ | CRC32C, xxHash64, SHA-256, and BLAKE2b-256. No unchecked file data. |
| Hard links and symbolic links | ✅ | Shared inode identity and raw inline link targets. WinFsp omits symlinks. |
| Special files | ⬜ | No device nodes, FIFOs, or sockets. |
| Extended attributes, ACLs and security labels | 🟡 | Read-only `user.*` attributes in the reader, FUSE, and FSKit. No ACL or security label enforcement. |
| Subvolumes and snapshots | 🟡 | Default, explicit, and nested subvolume roots. No snapshot support. FSKit mounts the default root. |
| Transparent compression | ✅ | zlib, Zstandard, and Btrfs-framed LZO. |
| Multiple devices, RAID and degraded mounts | ⬜ | No assembly, reconstruction, replacement or device removal. |
| Writes, copy-on-write and transactions | ⬜ | No data or namespace mutations, allocation or commit. |
| Log replay and crash recovery | ⬜ | A pending log prevents the volume from opening. |
| Reflinks, cloning and deduplication | 🟡 | Reads shared ranges. No clone or deduplication operations. |
| Free-space management, discard and zoned storage | ⬜ | No allocator or trim operations. |
| Quotas and qgroups | ⬜ | No accounting or enforcement. |
| Send and receive | ⬜ | No replication streams. |
| Scrub, repair and balance | ⬜ | Reads verify checksums but never rewrite replicas. |
| Defragmentation, resizing and conversion | ⬜ | No maintenance operations. |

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
through the Rust reader and each mount. Mount tests use disposable copies, try
creation and truncation, and compare image hashes after unmount. The separate
[compatibility matrix](docs/READ_COMPATIBILITY.md) covers all 16 combinations
of checksum and compression settings.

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
