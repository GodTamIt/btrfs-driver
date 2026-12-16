# btrfs-driver

_Btrfs on macOS, Windows and Linux, written from scratch in Rust_ 🦀

btrfs-driver is a Rust library and an experimental native driver for Btrfs.
Use it to read files and snapshots, to mount an image or a whole RAID array, or
to edit an unmounted copy with [`btrfs-admin`](docs/ADMIN.md).

> [!WARNING]
> **It's experimental, so use disposable, trusted copies only.** Mounts are
> read-only by default. A writable mount changes its backing storage in place.
> Keep every member dedicated to the driver until you unmount, and never point
> it at data you care about or at a filesystem that's in use somewhere else.

> [!CAUTION]
> **Access is permissive by default.** Anyone who can reach a writable mount can
> modify the files that writes are allowed on. On Linux, `btrfs-fuse --permissions`
> lets the kernel check modes and POSIX ACLs. Fixed
> [Unix credentials](docs/ARCHITECTURE.md#access-policy) are available on
> read-only mounts only.

## ✨ Highlights

### 📖 Reads the Btrfs you already have

- **Every RAID profile:** SINGLE, DUP, RAID0, RAID1, RAID1C3, RAID1C4, RAID10,
  RAID5 and RAID6, mixed freely across system, metadata and data.
- **Every checksum and codec:** CRC32C, xxHash64, SHA-256 and BLAKE2b-256, plus
  zlib, Zstandard and LZO.
- **Verified reads.** Nothing comes back unchecked. A bad copy falls back to a
  good mirror, or is rebuilt from parity and checked again.
- **Snapshots and subvolumes**, selected by ID. **Degraded arrays** open
  read-only for inspection.

### 💽 Mounts natively on all three desktops

| Platform | Adapter | Writes to |
| --- | --- | --- |
| 🐧 Linux | [FUSE](crates/btrfs-fuse/README.md) | Images or exclusive block devices |
| 🪟 Windows | [WinFsp](crates/btrfs-winfsp/README.md) | Images, or one locked partition volume |
| 🍎 macOS | [FSKit](crates/btrfs-fskit/README.md) 🧪 | One writable block resource (signed mounts aren't verified yet) |

Request writes with `--write` on FUSE and WinFsp, or with `-W` on FSKit. Writes
are batched by default. **Check your `fsync` results**, because a write that
returned successfully can still fail when it's published. See
[mounted writes](docs/TRANSACTIONS.md#mounted-writes) for the details.

### ✍️ Writes with real copy-on-write transactions

Create, overwrite, link, rename and delete files, with compression, sparse
files, reflinks, extended attributes, ACLs and quotas. Every change is staged
and then published in a single commit. Large filesystems need enough RAM for an
in-memory index of every editable tree.

### 🛠️ Comes with offline tools

[`btrfs-admin`](docs/ADMIN.md) checks, scrubs and repairs unmounted images.
It also snapshots, balances data, discards free space, restores and
deduplicates. [Send and receive](docs/REPLICATION.md) exchange full and
incremental v1/v2 streams with Linux.

## 📊 Feature status

| Area | Status |
| --- | --- |
| Reading every profile, checksum and codec | ✅ |
| Writing files and directories on every profile | ✅ RAID5/6 writes need whole free rows |
| Native mounts | ✅ Linux · ✅ Windows · 🧪 macOS |
| Snapshots and subvolumes | ✅ read anywhere · 🟡 create and delete offline only |
| Check, scrub, repair, balance data | ✅ offline |
| Send and receive | ✅ full and incremental, v1 and v2 |
| Extent tree v2 | 🧪 |
| Add, remove or replace devices · resize · degraded writes | ❌ |
| Metadata balance · profile conversion | ❌ |
| Encryption · fs-verity · native zoned devices | ❌ |

**[See the full feature tracker →](docs/FEATURES.md)** It breaks support down
per platform, per profile and per on-disk format.

## 🦀 Use it from Rust

Opening an image, resolving names, reading metadata and reading file data are
all asynchronous, and you bring the executor:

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

- `Volume::open_image` picks the default subvolume. To get the top-level tree,
  use `OpenOptions::new().subvolume(5).open_image(image)`.
- For an array, pass every member to `OpenOptions::open_paths` or
  `OpenOptions::open_devices` in any order. No disk scanning is needed.
- [Request priority](docs/ARCHITECTURE.md#request-priority) follows each
  operation down into the device queues. Linux uses
  [`io_uring`](docs/ARCHITECTURE.md#file-transfers) when it's available and
  falls back to positional I/O. [Asynchronous I/O](docs/ARCHITECTURE.md#asynchronous-io)
  covers concurrency, buffer ownership and cancellation.

## 🧱 Layout

One Cargo workspace. The on-disk structures live in a separate crate,
[btrfs-diskformat].

- **🧠 `crates/btrfs-driver`** holds the shared filesystem logic: the reader,
  transactions, send and receive, and the `btrfs-admin` binary.
- **💾 `crates/btrfs-block-device`** holds image file and block device handles.
- **⏱️ `crates/btrfs-priority`** holds host thread priority hints for I/O
  workers.
- **🐧 `crates/btrfs-fuse`**, **🪟 `crates/btrfs-winfsp`** and
  **🍎 `crates/btrfs-fskit`** are the native mount adapters. Each keeps its own
  platform types, FFI and errors.
- **🧪 `crates/btrfs-conformance`** holds disposable image fixtures and the
  checks that every reader and mount must pass.
- **❄️ `nix/`** holds the development shell, the pinned toolchain and the
  experimental `btrfs-progs`. **`scripts/`** holds the Linux guest suites.

[Driver interfaces](docs/ARCHITECTURE.md) explains how these layers fit together.

## 🚀 Getting started

```sh
nix develop path:./nix    # or let direnv load the checked-in .envrc
just check                # formatting, Clippy, tests, doctests and API docs
just                      # every other recipe
```

[Getting started](docs/GETTING_STARTED.md) covers the rest: test fixtures,
running the mount tests on each platform, and building without Nix.

## 📚 Documentation

**Using it**

- [Feature status](docs/FEATURES.md): what's supported, per platform, profile
  and format.
- [Writes and transactions](docs/TRANSACTIONS.md): writable mounts, offline
  edits and the eligibility rules.
- [Offline administration](docs/ADMIN.md): `btrfs-admin` for checking,
  repairing, snapshotting and balancing.
- [Send and receive](docs/REPLICATION.md): replication streams.
- Platform guides for [Linux FUSE](crates/btrfs-fuse/README.md),
  [Windows WinFsp](crates/btrfs-winfsp/README.md) and
  [macOS FSKit](crates/btrfs-fskit/README.md).

**How it works**

- [Driver interfaces](docs/ARCHITECTURE.md): layers, I/O and invariants.
- [Read-only requirements](docs/BRINGUP.md): what a volume needs before it
  opens.

**Testing and performance**

- [Native validation](docs/VALIDATION.md): fixtures, mount tests and CI
  coverage.
- [Read compatibility matrix](docs/READ_COMPATIBILITY.md),
  [array fixtures](docs/ARRAY_FIXTURES.md) and
  [differential fuzzing](docs/FUZZING.md).
- [Mount performance](docs/PERFORMANCE.md) and the
  [Windows results](docs/WINDOWS_PERFORMANCE.md).

**Contributing**

- [Getting started](docs/GETTING_STARTED.md): the dev shell, `just` recipes
  and the tests.
- [Git worktrees](docs/GIT_WORKTREES.md): the bare-clone layout this repo uses.
- [`AGENTS.md`](AGENTS.md): code and documentation conventions.

## 📜 License

[BSD 2-Clause](LICENSE-BSD).

The Windows executable links GPL-3.0 bindings. See
[WinFsp licensing](crates/btrfs-winfsp/README.md#licensing) for the
redistribution terms.

[btrfs-diskformat]: https://github.com/GodTamIt/btrfs-diskformat
