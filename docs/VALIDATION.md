# Native validation

Start with the two smoke images. Check the reader on any Rust host, then
run the mount tests on the target OS. A reader or callback test does not
verify a native mount.

Use the [compatibility matrix](READ_COMPATIBILITY.md) for 16 checksum and
compression combinations, the [array suite](ARRAY_FIXTURES.md) for snapshots
and multiple devices, and [differential fuzzing](FUZZING.md) to compare reads
and transactions with Linux Btrfs.

## 1. Get the fixture set

From the workspace root, download `btrfs-fixtures` from a trusted
[Native validation run](https://github.com/GodTamIt/btrfs-driver/actions/workflows/native.yml)
for the revision under test. Substitute the numeric run ID:

```sh
gh run download RUN_ID -n btrfs-fixtures -D target/fixtures
```

Or generate the pair on Linux with `btrfs-progs` in `nix develop path:./nix`:

```sh
just fixtures
# Equivalent: cargo run --locked -p btrfs-conformance -- generate target/fixtures
```

Use a new destination. Copy the entire directory to each host. The seed data,
layout and expectations are repeatable, but UUIDs and timestamps can vary.
`SHA256SUMS` detects changes to this pair; it does not authenticate the source.

| Image | Expected contents |
| --- | --- |
| `empty.img` | Label `EMPTY`, root with no entries |
| `populated.img` | Label `FSREAD`, `hello.txt` (inline), `zero` (empty), `empty/`, `docs/hello` (100,005 bytes spanning sectors) |

Allow 256 MiB per image plus 256 MiB per active copy. **Never supply a real
disk, a live filesystem or a directory of personal files.**

## 2. Validate the reader without mounting

Run `just check-images` or:

```sh
cargo run --locked -p btrfs-conformance -- check target/fixtures
```

The checks cover the manifest, labels, capacity, listings, missing names,
file types, lengths, contents, concurrent reads at different offsets,
unaligned reads and EOF. No native runtime or signing credentials are needed.

### Verify device scheduling and Linux ring support

On Linux, run `cargo test --locked -p btrfs-driver --test cache` to check
promotion of pending metadata reads by interactive callers, device requests
across data and attribute commits and lookup reference reclamation through
hard links. Unit tests cover cancellation, task migration and queue fairness.
`read_pipeline` checks overlapping compressed extents and RAID0 stripes,
rotating RAID1 reads and whole-buffer verification.

The ordinary suite tolerates denied `io_uring` setup. To require the kernel
interface on a host that permits it:

```sh
BTRFS_REQUIRE_IO_URING=1 cargo test --locked -p btrfs-block-device -p btrfs-driver --lib
```

This tests positional reads, short transfers, writes and flushes through both
backends. The variable affects tests only. A mount alone cannot tell you
which backend ran.

### Validate an offline commit

Check native file locking, writes, flushes and reopen on a private copy of
`populated.img`. This [transaction test](TRANSACTIONS.md) does not mount it:

```sh
BTRFS_FIXTURES="$PWD/target/fixtures" cargo test --locked -p btrfs-conformance --test transaction -- --ignored
```

## 3. Validate a native mount

Run the OS-specific ignored tests as an ordinary user. Use absolute paths:
Cargo starts integration tests in the package directory. Set `BTRFS_COMPAT`
to the [matrix directory](READ_COMPATIBILITY.md) to include `sha256-zstd.img`.
Leave it unset for the smoke pair alone.

**Even read-only tests attempt writes.** Use the harness, never an existing
mount. It verifies private copies, checks contents and denial of creation
and truncation, unmounts and rechecks SHA-256. If a test retains a directory,
confirm the mount and any device attachment are gone before deleting it.

Writable tests use fresh copies of `populated.img`. All three adapters run
[`btrfs_conformance::write`](../crates/btrfs-conformance/src/write.rs) for concurrent handles,
truncation, zero extension, append, flush, exclusive creation, replacement and
removal. A fresh Rust reader checks names and bytes after unmount.

### Linux

Install `fusermount3` 3.15 or newer, `btrfs-progs`, `acl`, `attr` and Python
3.8 or newer. The user needs access to `/dev/fuse` and the kernel must support
writeback. Without `BTRFS_FIXTURES`, Linux generates a temporary pair.

```sh
BTRFS_FIXTURES="$PWD/target/fixtures" just test-mount
```

The [FUSE tests](../crates/btrfs-fuse/README.md#mount-tests) cover non-UTF-8
names, exact `errno` values, concurrent reads, independent directory streams,
ACLs (`setfacl`), links, binary attributes (`getfattr` and `setfattr`),
compression properties and inode flags. They
remount edits read-only and run `btrfs check`.

To distinguish buffering from synchronous publication, the tests sample the
primary superblock between ordinary writes and after `fsync`, then repeat with
`O_SYNC` and `--sync`. Writeback checks cover shared mappings, `msync`, remount
and delayed errors at sync, close, subsequent mutation and server exit.
See [mounted throughput](PERFORMANCE.md) for the three KVM profiles.

#### Virtual block devices

On x86_64 NixOS with the [guest prerequisites](ARRAY_FIXTURES.md#generate),
FUSE, `fusermount3` and `attr`, test without exposing host disks:

```sh
scratch=$(mktemp -d /tmp/btrfs-block.XXXX)
nix develop path:./nix -c just test-block-write "$scratch/guest"
nix develop path:./nix -c just test-array-write "$scratch/arrays"
nix develop path:./nix -c just test-send "$scratch/send"
```

- `test-block-write` requires the exclusive FUSE open to fail while Linux
  has the disk mounted. After unmount, FUSE writes through both hard-link
  names, moves a new sparse file, adds hard and symbolic links, extends a
  Linux reservation and writes across two unwritten sectors. The guest marks
  the device read-only, checks data checksums and verifies zlib, Zstandard
  and LZO extent encodings. Linux Btrfs checks bytes, link counts, sparse
  allocation, ownership, mode, ACL mask and default ACL inheritance under a
  restrictive umask. Other cases cover labels, append-only and immutable
  inodes, an opaque Linux `chattr +C` file, 200 Linux reflinks and snapshot
  writes sharing internal nodes, leaves and partially written reservations.
- `test-array-write` uses separate guests for complete RAID0, RAID1, RAID10,
  RAID1C3, RAID1C4, RAID5 and RAID6 sets. Linux seeds each set. FUSE writes
  with reordered members. After unmount, the guest makes each device read-only,
  checks generations and data checksums, then compares contents and scrubs
  every member with Linux Btrfs.
- `test-send` exchanges [full and incremental streams](REPLICATION.md) between
  Linux and Rust, checks both destinations and remounts them read-only.

### Windows

Follow the [WinFsp build instructions](../crates/btrfs-winfsp/README.md#build-and-run-on-windows-x64).
Use a local NTFS temporary directory, put `robocopy.exe` on `PATH` and run
in Developer PowerShell:

```powershell
$env:BTRFS_FIXTURES = (Resolve-Path target/fixtures).Path
cargo test --locked -p btrfs-winfsp --test mount -- --ignored --nocapture
cargo test --locked -p btrfs-winfsp --test write -- --ignored --nocapture
```

The tests use temporary directories, close the server's stdin to unmount and
check that the reparse point is gone. They cover `CopyFileW`, `robocopy`,
flush-before-replace saves, case-insensitive edits and collisions, shared
cached handles, write-through and unbuffered mappings, not Office or Explorer.
With disposable `raid1-1.img` and `raid1-2.img` fixtures, [`--test array`](../crates/btrfs-winfsp/README.md#mount-test)
writes a selected root and mounts each member separately read-only in degraded mode.

### macOS

Check the Rust callbacks without attaching a disk. The second command needs
one regular image from a disposable two-device RAID1 set:

```sh
export BTRFS_FIXTURES="$PWD/target/fixtures"
BTRFS_FSKIT_IMAGE="$BTRFS_FIXTURES/populated.img" \
  cargo test --locked -p btrfs-fskit --lib -- --ignored --skip degraded_single_resource
BTRFS_FSKIT_RAID1=/path/to/raid1-1.img \
  cargo test --locked -p btrfs-fskit --lib degraded_single_resource -- --ignored
```

For native tests, [build, sign and enable the extension](../crates/btrfs-fskit/README.md#build-and-enable).
Verify that the active build matches the revision under test. Run the read-only
mount test first:

```sh
cargo test --locked -p btrfs-fskit --test mount -- --ignored --nocapture
```

The harness attaches private copies read-only with `hdiutil`, checks the
device and mount, unmounts and detaches. See the [FSKit guide](../crates/btrfs-fskit/README.md#mount-test)
for separate writable tests and manual steps if host policy blocks mounting.
Never run Cargo as root.

## CI coverage

[Native validation](../.github/workflows/native.yml) generates both sets with
pinned Linux tools. Each native host checks all 18 images through Rust. Linux
and Windows also mount the smoke pair and `sha256-zstd.img`. See [native
mounts](../README.md#native-mounts) for verification status.

- **Windows:** the job attaches a fixed VHD containing `populated.img` read-only
  without a drive letter. It verifies path, access and size before raw device
  reads, then detaches and compares SHA-256. For a second, partitioned VHD it
  checks disk and partition identity and geometry, writes through WinFsp using
  the volume GUID, restores the payload and verifies the reopened filesystem.
- **macOS:** Intel and Apple silicon jobs build unsigned Xcode targets and
  check Rust callbacks on private images. Cases include data, sparse creation,
  temporary and persistent preallocation, compound and user attributes,
  namespace edits, directory verifiers, delayed metadata writes, flush and
  reopen. Swift tests check option merging, not kernel forwarding. Hosted
  Macs do **not** mount images. [Signed mounts](../.github/workflows/fskit-signed.yml)
  require a [provisioned Mac](../crates/btrfs-fskit/README.md#manual-signed-workflow)
  and manual dispatch on protected `main`.
- **Linux:** the [extent tree v2](BRINGUP.md#extent-tree-v2) guest writes
  through FUSE, runs both experimental checker modes and remounts read-only.
  The guest powers off without unmounting after `fsync`. The [replay tests](../crates/btrfs-driver/tests/replay.rs)
  check overwrites, appends, creation, truncation, user attributes, corrupt
  data and interrupted publication. An unsupported rename must leave the
  image unchanged. FUSE replays a separate copy and appends to a recovered
  file. Linux checks the data checksums and reads the result on a read-only
  remount.
  A guest emulates zoning on a conventional 4 GiB virtual disk, creates a hard
  link and read-only snapshot and changes the live file across a 64 KiB
  boundary. The host compares both views with the emulation reader. Other
  zoned tests need sparse files longer than 4 TiB. None uses physical zoned media.

Reproduce the guest suite on x86_64 Linux without host mounts or elevated
privileges. It uses a pinned kernel and matching modules for arrays, writable
FUSE block tests, bidirectional replication, zoned emulation and seven seeded
workloads:

```sh
scratch=$(mktemp -d /tmp/btrfs-guests.XXXX)
nix develop path:./nix -c scripts/ci-guest.sh "$scratch/results"
```

On failure, download `btrfs-guest-failure` for sparse images and traces.
Check the revision before relying on a result: a push supersedes the previous
`main` run, a pull request update supersedes only that request's run and
manual runs are independent. A cancelled run is not a pass.
