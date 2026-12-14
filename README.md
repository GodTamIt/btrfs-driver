# btrfs-driver

The goal is a feature-complete, read/write Btrfs driver for macOS, Windows and
Linux. The three platforms share one Rust filesystem implementation.

**Experimental, read-only.** Start with a small, freshly formatted, single-device
image containing only regular files and directories. Keep the image unchanged
until unmount. Do not use live filesystems, valuable data or untrusted media.

## Native mounts

| Host | Adapter | Verification |
| --- | --- | --- |
| macOS | [FSKit extension](crates/btrfs-fskit/README.md) | 🧪 Rust static library built for Apple silicon; C bridge exercised on Linux. Swift build, signing and native mount pending. |
| Windows | [WinFsp](crates/btrfs-winfsp/README.md) | 🧪 Rust adapter and tests cross-checked for x64 MSVC. Native build and mount pending. |
| Linux | [FUSE](crates/btrfs-fuse/README.md) | ✅ Mounted empty and populated images; verified contents, write denial and unchanged image hashes after unmount. |

macOS and Windows are the priority targets. Linux gives us a convenient test
host. The [FSKit] extension uses `FSUnaryFileSystem` for one block resource.
We want `FSFileSystem` when available for multi-device integration.

## Btrfs feature status

✅ Verified in the first read-only milestone · 🟡 Partial · ⬜ Not implemented

| Feature | Status | Scope |
| --- | :---: | --- |
| Volume discovery and superblock mirrors | ✅ | Select an intact CRC32C copy; report label, UUID and capacity. |
| Chunk mapping and device profiles | 🟡 | Single device, SINGLE and DUP. Retry failed or invalid DUP reads. |
| B-trees and metadata integrity | 🟡 | Chunk, root, top-level filesystem and checksum trees. Limit: 16 MiB of tree blocks per tree. |
| Directory traversal and lookup | ✅ | Nested directories, byte names, `.` and `..`. Host name restrictions apply. |
| Inodes, ownership and timestamps | 🟡 | Mode, UID/GID, link count, size and modification time. No cross-platform permission mapping. |
| Regular file reads | ✅ | Inline and uncompressed extents, partial reads, sector boundaries and EOF. |
| Sparse files and preallocation | 🟡 | Gaps and explicit holes read as zero. No preallocated extents. |
| Data and metadata checksums | 🟡 | CRC32C only. No xxHash, SHA-256, BLAKE2 or unchecked file data. |
| Hard links, symlinks and special files | 🟡 | Shared regular-file inodes only. |
| Extended attributes, ACLs and security labels | ⬜ | Not exposed or enforced. |
| Subvolumes and snapshots | 🟡 | Top-level tree only. No switching, creation or traversal across roots. |
| Transparent compression | ⬜ | No zlib, LZO or Zstandard decoding. |
| Multiple devices, RAID and degraded mounts | ⬜ | No assembly, reconstruction, replacement or device removal. |
| Writes, copy-on-write and transactions | ⬜ | No data or namespace mutations, allocation or commit. |
| Log replay and crash recovery | ⬜ | Reject a pending log rather than replay it. |
| Reflinks, cloning and deduplication | ⬜ | No range sharing operations. |
| Free-space management, discard and zoned storage | ⬜ | No allocator or trim operations. |
| Quotas and qgroups | ⬜ | No accounting or enforcement. |
| Send and receive | ⬜ | No replication streams. |
| Scrub, repair and balance | ⬜ | Reads verify checksums but never rewrite replicas. |
| Defragmentation, resizing and conversion | ⬜ | No maintenance operations. |

See [bring-up tasks and acceptance criteria](docs/BRINGUP.md) and the
[shared interfaces](docs/ARCHITECTURE.md). [btrfs-diskformat] owns on-disk
layouts; this workspace pins a revision with the directory and extent records.

## Make a test image

Run in a new scratch directory on Linux with `btrfs-progs` installed:

```sh
mkdir -p seed/docs seed/empty
printf 'Hello, Btrfs!\n' > seed/hello.txt
head -c 19037 /dev/urandom > seed/docs/data.bin
truncate -s 256M empty.img populated.img
mkfs.btrfs -q empty.img
mkfs.btrfs -q -L bringup --rootdir seed populated.img
sha256sum *.img > before.sha256
```

Use the adapter instructions above to mount each image in turn. Compare the
files with `seed/` and run `sha256sum -c before.sha256` after unmounting.

## Development

From a worktree on Linux or Apple silicon macOS:

```sh
nix develop path:./nix    # or use direnv with the checked-in .envrc
just check                # formatting, Clippy, tests, doctests and API docs
just doc                  # target/doc/btrfs_driver/index.html
just test-mount           # Linux only, opt-in; requires /dev/fuse and fusermount3
```

The explicit `path:` avoids asking Nix's libgit2 to open a SHA-256 repository.
The flake lives in `nix/` so Nix doesn't copy build artifacts into the store.

Without Nix, use the Rust toolchain in [nix/rust-toolchain.toml](nix/rust-toolchain.toml)
and run `cargo test --workspace` and `cargo clippy --workspace --all-targets -- -D warnings`.
Linux image tests need `mkfs.btrfs`. Windows builds need the tools in the
[WinFsp guide](crates/btrfs-winfsp/README.md). The development shell uses
nightly rustfmt for import grouping only.

To test changes to a local checkout of [btrfs-diskformat] without committing a
machine-specific dependency, run this from the worktree:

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

This project's source is licensed under the [BSD 2-Clause license](LICENSE-BSD),
like [btrfs-diskformat]. Dependencies retain their own licenses. In particular,
the Windows executable links GPL-3.0 bindings; see [WinFsp licensing](crates/btrfs-winfsp/README.md#licensing)
before redistributing it.

[FSKit]: https://developer.apple.com/documentation/fskit
[btrfs-diskformat]: https://github.com/GodTamIt/btrfs-diskformat
