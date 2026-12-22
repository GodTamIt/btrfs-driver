# btrfs-driver

A Rust library and experimental Btrfs driver for macOS, Windows and Linux. It
reads files and snapshots, mounts images and multi-device arrays through each
platform's userspace filesystem interface, and edits unmounted images offline.

> [!WARNING]
> Use disposable, trusted copies only. Mounts are read-only by default. A
> writable mount changes its backing storage in place, so keep every member
> dedicated to the driver until unmount, and never point it at valuable data
> or a filesystem in use elsewhere.
>
> Access is permissive by default: anyone who can reach a writable mount can
> modify eligible files. On Linux, `btrfs-fuse --permissions` has the kernel
> check modes and POSIX ACLs. WinFsp can project Unix permissions into DACLs.
> FSKit can enforce [one fixed identity](docs/ARCHITECTURE.md#access-policy).

## Status

| Area | Status |
| --- | --- |
| Reads: all profiles, checksums and compression codecs | ✅ |
| Writes: files, directories, links, attributes, ACLs | ✅ on every profile. [Partial RAID5/6 data writes](docs/TRANSACTIONS.md#parity-writes) are on by default. A crash can leave stale parity. |
| Linux mounts (FUSE) | ✅ read and write |
| Windows mounts (WinFsp) | ✅ read and write · 🟡 [reparse creation, DOS attributes, POSIX deletion and supersede](crates/btrfs-winfsp/README.md) |
| macOS mounts (FSKit) | 🧪 [BSD flags, special files, labels and properties](crates/btrfs-fskit/README.md); signed native mounts not yet verified |
| [Subvolumes and snapshots](docs/ADMIN.md#manage-a-mounted-filesystem) | ✅ select, read, create, move and delete, offline or on Linux and Windows mounts |
| Check, scrub, repair, data balance | ✅ offline, with `btrfs-admin` |
| Send and receive | ✅ full and incremental, v1 and v2 |
| Extent tree v2 | 🧪 |
| [Hotplug](docs/ADMIN.md#add-a-device) | 🟡 add blank members to a writable mount or reattach missing members on degraded reads |
| [Resize](docs/ADMIN.md#resize-a-device) and chunk growth | 🟡 relocate stripes on shrink, migrate to smaller images and reuse gaps |
| [Device removal](docs/ADMIN.md#remove-a-device) and [rebuilding missing devices](docs/ADMIN.md#rebuild-a-missing-device) | ✅ offline |
| [Degraded writes](docs/BRINGUP.md#degraded-writes) | ✅ opt-in; a missing device must then be rebuilt |
| [Metadata and system balance, profile conversion](docs/ADMIN.md#move-or-convert-a-group) | 🟡 one group at a time |
| [fs-verity](docs/TRANSACTIONS.md#fs-verity) | 🟡 verify, measure and enable unsigned files |
| [Native zoned devices](docs/BRINGUP.md#native-zoned-devices) | 🟡 read-only on Linux |
| Encryption | ❌ |

[docs/FEATURES.md](docs/FEATURES.md) breaks this down per platform, RAID
profile and on-disk format.

## Usage

Build from a worktree with the [dev shell](docs/GETTING_STARTED.md). Each
platform guide covers prerequisites, options and write modes in full.

### Linux

```sh
cargo build -p btrfs-fuse
mkdir mnt
target/debug/btrfs-fuse test.img mnt                 # read-only, default subvolume
target/debug/btrfs-fuse a.img mnt 5 --member b.img   # top-level tree of a two-device array
fusermount3 -u mnt
```

For a writable mount, add `--write` and use a copy:

```sh
cp --reflink=auto test.img scratch.img
target/debug/btrfs-fuse --write scratch.img mnt
```

See the [FUSE guide](crates/btrfs-fuse/README.md).

### Windows

Install WinFsp 2.1 and the [build tools](crates/btrfs-winfsp/README.md#build-and-run-on-windows-x64),
then from Developer PowerShell:

```powershell
cargo build -p btrfs-winfsp
.\target\debug\btrfs-winfsp.exe target\fixtures\populated.img X:
```

Press Enter to unmount. Add `--write` for a writable mount and `--member PATH`
for each additional member. See the [WinFsp guide](crates/btrfs-winfsp/README.md).

### macOS

The FSKit extension needs macOS 26.4, Xcode and an Apple development team.
After [building and enabling it](crates/btrfs-fskit/README.md#build-and-enable),
attach an image without mounting it and mount the device:

```sh
disk=$(hdiutil attach -readonly -nomount -imagekey diskimage-class=CRawDiskImage \
  -plist "$PWD/populated.img" | plutil -extract system-entities.0.dev-entry raw -)
mp=$(mktemp -d "$HOME/btrfs-mount.XXXXXX")
mount -t btrfs -o rdonly,nosuid,nodev,noexec "$disk" "$mp"
```

Check that `$disk` is the image you just attached before mounting. The extension
uses one device, so it doesn't assemble arrays. See the [FSKit guide](crates/btrfs-fskit/README.md).

### Writes and synchronization

Writable mounts batch changes in the driver by default, including new names,
renames and removals. A change that returns successfully can still fail when
the batch is published, so check `fsync` (`FlushFileBuffers` on Windows) before
relying on it. A crash can lose the last few seconds of changes. To publish
before replying to each change, use `--write --sync`, or `-W,-Y` on FSKit.
[Mounted writes](docs/TRANSACTIONS.md#mounted-writes) covers open handles,
timestamps and error handling.

Writable opens index every editable tree in memory, so large filesystems need
enough RAM for the index and a commit plan. File data staged per transaction
defaults to 8 MiB; this limits batching, not file size.

### Administration

`btrfs-admin` checks and edits unmounted images without any mount runtime:

```sh
cargo build --locked -p btrfs-driver --bin btrfs-admin
target/debug/btrfs-admin check -- copy.img
target/debug/btrfs-admin scrub -- copy.img
target/debug/btrfs-admin --write snapshot 5 before -- copy.img
```

It also lists, creates, moves and deletes subvolumes, repairs data and parity,
adds, removes and rebuilds array members, balances data groups, discards free
space, and restores or deduplicates files. To manage subvolumes without
unmounting, use `btrfs-admin --mount MOUNTPOINT` on Linux or Windows.
See [image administration](docs/ADMIN.md).

### Rust API

Opening, lookup, metadata and file reads are asynchronous, and you supply the
executor:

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

- `Volume::open_image` selects the default subvolume. Use
  `OpenOptions::new().subvolume(5).open_image(image)` for the top-level tree.
- For an array, pass every member to `OpenOptions::open_paths` or
  `OpenOptions::open_devices` in any order. Nothing scans disks.
- [Request priority](docs/ARCHITECTURE.md#request-priority) follows each
  operation into the device queues. Linux uses [`io_uring`](docs/ARCHITECTURE.md#file-transfers)
  when available, with a positional I/O fallback. See
  [asynchronous I/O](docs/ARCHITECTURE.md#asynchronous-io) for concurrency,
  buffer ownership and cancellation.

Writable access goes through `Mount` and `Transaction`; see
[writes and transactions](docs/TRANSACTIONS.md). Send and receive streams are
covered in [replication](docs/REPLICATION.md).

## Layout

| Path | Contents |
| --- | --- |
| `crates/btrfs-driver` | Shared filesystem logic: reader, transactions, replication and the `btrfs-admin` binary |
| `crates/btrfs-block-device` | Image file and block device handles |
| `crates/btrfs-control` | Private local channel between a mount and `btrfs-admin` |
| `crates/btrfs-priority` | Host thread priority hints for I/O workers |
| `crates/btrfs-fuse` | Linux FUSE adapter |
| `crates/btrfs-winfsp` | Windows WinFsp adapter |
| `crates/btrfs-fskit` | macOS FSKit extension |
| `crates/btrfs-conformance` | Disposable image fixtures and shared filesystem checks |
| `nix/` | Dev shell, pinned toolchain and experimental `btrfs-progs` |
| `scripts/` | Linux guest suites for arrays, fuzzing and benchmarks |

On-disk records are defined in [btrfs-diskformat]. [Driver interfaces](docs/ARCHITECTURE.md)
describes how the layers fit together.

## Development

```sh
nix develop path:./nix    # or use direnv with the checked-in .envrc
just check                # formatting, Clippy, tests, doctests and API docs
just                      # list every recipe
```

[Getting started](docs/GETTING_STARTED.md) covers fixtures, native mount
tests, the opt-in Linux guest suites and building without Nix.

## Documentation

Using the driver:

- [Feature status](docs/FEATURES.md)
- [Writes and transactions](docs/TRANSACTIONS.md)
- [Image administration](docs/ADMIN.md)
- [Send and receive](docs/REPLICATION.md)
- Platform guides: [Linux FUSE](crates/btrfs-fuse/README.md),
  [Windows WinFsp](crates/btrfs-winfsp/README.md),
  [macOS FSKit](crates/btrfs-fskit/README.md)

Internals:

- [Driver interfaces](docs/ARCHITECTURE.md)
- [Read-only filesystem requirements](docs/BRINGUP.md)

Testing and performance:

- [Native validation](docs/VALIDATION.md)
- [Read compatibility matrix](docs/READ_COMPATIBILITY.md)
- [Array fixtures](docs/ARRAY_FIXTURES.md)
- [Differential fuzzing](docs/FUZZING.md)
- [Mount performance](docs/PERFORMANCE.md) and [Windows results](docs/WINDOWS_PERFORMANCE.md)

Contributing:

- [Getting started](docs/GETTING_STARTED.md)
- [Git worktrees](docs/GIT_WORKTREES.md)
- [`AGENTS.md`](AGENTS.md)

## License

[BSD 2-Clause](LICENSE-BSD). The Windows executable links GPL-3.0 bindings; see
[WinFsp licensing](crates/btrfs-winfsp/README.md#licensing) for redistribution
terms.

[btrfs-diskformat]: https://github.com/GodTamIt/btrfs-diskformat
