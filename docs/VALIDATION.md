# Native validation

This page shows you how to check the driver against two small smoke images:
first with the Rust reader on any host, then through a native mount on Linux,
Windows or macOS. Start here whenever you need to know that a change works on
a real mount, because a reader or callback test doesn't verify one.

The smoke images are the first of four testing stages:

1. **Smoke images** (this page): read and mount `empty.img` and
   `populated.img`.
2. **[Compatibility matrix](READ_COMPATIBILITY.md):** read the same files on
   16 checksum and compression combinations.
3. **[Arrays and snapshots](ARRAY_FIXTURES.md):** build multiple-device sets
   and snapshots in a disposable Linux guest.
4. **[Differential fuzzing](FUZZING.md):** compare reads and transactions with
   Linux Btrfs.

> [!WARNING]
> **Never supply a real disk, a live filesystem or a directory of personal
> files.**

## 1. Get the fixture set

Every host you test needs the same pair of smoke images. You can download them
from CI or generate them on Linux.

To download them, run this from the workspace root, using a trusted
[Native validation run](https://github.com/GodTamIt/btrfs-driver/actions/workflows/native.yml)
for the revision under test. Substitute the numeric run ID:

```sh
gh run download RUN_ID -n btrfs-fixtures -D target/fixtures
```

To generate the pair instead, run this on Linux with `btrfs-progs` in
`nix develop path:./nix`:

```sh
just fixtures
# Equivalent: cargo run --locked -p btrfs-conformance -- generate target/fixtures
```

Either way, use a new destination and copy the entire directory to each host.

- **Reproducibility:** the seed data, layout and expectations are repeatable,
  but UUIDs and timestamps can vary.
- **Integrity:** `SHA256SUMS` detects changes to this pair, but it doesn't
  authenticate the source.
- **Space:** allow 256 MiB per image plus 256 MiB per active copy.

| Image | Expected contents |
| --- | --- |
| `empty.img` | Label `EMPTY`, root with no entries |
| `populated.img` | Label `FSREAD`, `hello.txt` (inline), `zero` (empty), `empty/`, `docs/hello` (100,005 bytes spanning sectors) |

## 2. Validate the reader without mounting

Run `just check-images`, or the equivalent Cargo command. You don't need a
native runtime or signing credentials:

```sh
cargo run --locked -p btrfs-conformance -- check target/fixtures
```

The checks cover the manifest, labels, capacity, listings, missing names, file
types, lengths and contents. Content checks include concurrent reads at
different offsets, unaligned reads and EOF.

### Verify device scheduling and Linux ring support

On Linux, run `cargo test --locked -p btrfs-driver --test cache`. It checks:

- **Metadata priority:** interactive callers promote pending metadata reads.
- **Commits:** device requests across data and attribute commits.
- **Hard links:** lookup reference reclamation through hard links.

Unit tests cover cancellation, task migration and queue fairness.
`read_pipeline` checks overlapping compressed extents and RAID0 stripes,
rotating RAID1 reads and whole-buffer verification.

The ordinary suite tolerates denied `io_uring` setup. To require the kernel
interface on a host that permits it:

```sh
BTRFS_REQUIRE_IO_URING=1 cargo test --locked -p btrfs-block-device -p btrfs-driver --lib
```

This tests positional reads, short transfers, writes and flushes through both
backends. The variable affects tests only, and a mount alone can't tell you
which backend ran.

### Validate an offline commit

This [transaction test](TRANSACTIONS.md) checks native file locking, writes,
flushes and reopen on a private copy of `populated.img`. It doesn't mount the
image:

```sh
BTRFS_FIXTURES="$PWD/target/fixtures" cargo test --locked -p btrfs-conformance --test transaction -- --ignored
```

## 3. Validate a native mount

Run the OS-specific ignored tests below as an ordinary user.

- **Use absolute paths,** because Cargo starts integration tests in the
  package directory.
- **To include `sha256-zstd.img`,** set `BTRFS_COMPAT` to the
  [matrix directory](READ_COMPATIBILITY.md). Leave it unset to test the smoke
  pair alone.

> [!WARNING]
> **Even read-only tests attempt writes.** Use the harness, never an existing
> mount. If a test retains a directory, confirm that the mount and any device
> attachment are gone before you delete it.

The harness verifies private copies and checks their contents and that
creation and truncation are denied. It then unmounts and rechecks SHA-256.

Writable tests use fresh copies of `populated.img`. All three adapters run
[`btrfs_conformance::write`](../crates/btrfs-conformance/src/write.rs) for
concurrent handles, truncation, zero extension, append, flush, exclusive
creation, replacement and removal. After unmount, a fresh Rust reader checks
names and bytes.

### Linux

You need:

- `fusermount3` 3.15 or newer, `btrfs-progs`, `acl`, `attr` and Python 3.8 or
  newer
- access to `/dev/fuse` for your user
- a kernel that supports writeback

```sh
BTRFS_FIXTURES="$PWD/target/fixtures" just test-mount
```

Without `BTRFS_FIXTURES`, Linux generates a temporary pair.

The [FUSE tests](../crates/btrfs-fuse/README.md#mount-tests) cover non-UTF-8
names, exact `errno` values, concurrent reads, independent directory streams,
ACLs (`setfacl`), links, binary attributes (`getfattr` and `setfattr`),
compression properties and inode flags. They remount edits read-only and run
`btrfs check`.

To tell buffering apart from synchronous publication, the tests sample the
primary superblock between ordinary writes and after `fsync`, then repeat with
`O_SYNC` and `--sync`. Writeback checks cover shared mappings, `msync`, remount
and delayed errors at sync, close, subsequent mutation and server exit. See
[mounted throughput](PERFORMANCE.md) for the three KVM profiles.

#### Virtual block devices

You can also test against virtual disks without exposing host disks. You need
x86_64 NixOS with the [guest prerequisites](ARRAY_FIXTURES.md#generate), FUSE,
`fusermount3` and `attr`:

```sh
scratch=$(mktemp -d /tmp/btrfs-block.XXXX)
nix develop path:./nix -c just test-block-write "$scratch/guest"
nix develop path:./nix -c just test-array-write "$scratch/arrays"
nix develop path:./nix -c just test-members "$scratch/members"
nix develop path:./nix -c just test-send "$scratch/send"
```

- **`test-block-write`:**
  - The exclusive FUSE open must fail while Linux has the disk mounted.
  - After unmount, FUSE writes through both hard-link names, moves a new
    sparse file, adds hard and symbolic links, extends a Linux reservation and
    writes across two unwritten sectors.
  - The guest marks the device read-only, checks data checksums and verifies
    zlib, Zstandard and LZO extent encodings.
  - Linux Btrfs checks bytes, link counts, sparse allocation, ownership, mode,
    ACL mask and default ACL inheritance under a restrictive umask.
  - Other cases cover labels, append-only and immutable inodes, a read-only
    Linux `chattr +C` file, 200 Linux reflinks and snapshot writes sharing
    internal nodes, leaves and partially written reservations.
- **`test-array-write`:** separate guests test complete RAID0, RAID1, RAID10,
  RAID1C3, RAID1C4, RAID5 and RAID6 sets. Linux seeds each set and FUSE writes
  with reordered members. After unmount, the guest makes each device
  read-only, checks generations and data checksums, then compares contents and
  scrubs every member with Linux Btrfs. See
  [writable arrays](ARRAY_FIXTURES.md#check-writable-arrays) for details.
- **`test-members`:** the Rust driver removes or rebuilds members of eleven
  arrays. Linux Btrfs then checks each set, compares a file and its snapshot,
  scrubs every member, writes new data and checks the set again.
- **`test-send`:** exchanges [full and incremental streams](REPLICATION.md)
  between Linux and Rust, checks both destinations and remounts them
  read-only.

### Windows

1. Follow the [WinFsp build instructions](../crates/btrfs-winfsp/README.md#build-and-run-on-windows-x64).
2. Use a local NTFS temporary directory and put `robocopy.exe` on `PATH`.
3. Run these in Developer PowerShell:

```powershell
$env:BTRFS_FIXTURES = (Resolve-Path target/fixtures).Path
cargo test --locked -p btrfs-winfsp --test mount -- --ignored --nocapture
cargo test --locked -p btrfs-winfsp --test write -- --ignored --nocapture
```

The tests use temporary directories. They close the server's stdin to unmount
and check that the reparse point is gone.

They cover `CopyFileW`, `robocopy`, flush-before-replace saves,
case-insensitive edits and collisions, shared cached handles, write-through
and unbuffered mappings. They don't cover Office or Explorer.

With disposable `raid1-1.img` and `raid1-2.img` fixtures from the
[array suite](ARRAY_FIXTURES.md), [`--test array`](../crates/btrfs-winfsp/README.md#mount-test)
writes a selected root and mounts each member separately read-only in
degraded mode.

### macOS

You can check the Rust callbacks without attaching a disk. The second command
needs one regular image from a disposable two-device RAID1 set:

```sh
export BTRFS_FIXTURES="$PWD/target/fixtures"
BTRFS_FSKIT_IMAGE="$BTRFS_FIXTURES/populated.img" \
  cargo test --locked -p btrfs-fskit --lib -- --ignored --skip degraded_single_resource
BTRFS_FSKIT_RAID1=/path/to/raid1-1.img \
  cargo test --locked -p btrfs-fskit --lib degraded_single_resource -- --ignored
```

For native tests, [build, sign and enable the extension](../crates/btrfs-fskit/README.md#build-and-enable),
then verify that the active build matches the revision under test. Run the
read-only mount test first:

```sh
cargo test --locked -p btrfs-fskit --test mount -- --ignored --nocapture
```

The harness attaches private copies read-only with `hdiutil`, checks the
device and mount, unmounts and detaches. See the
[FSKit guide](../crates/btrfs-fskit/README.md#mount-test) for separate
writable tests and for manual steps if host policy blocks mounting.

**Never run Cargo as root.**

## CI coverage

[Native validation](../.github/workflows/native.yml) generates both the smoke
pair and the compatibility matrix with pinned Linux tools. Each native host
checks all 18 images through Rust. See
[native mounts](FEATURES.md#mounts-by-platform) for verification status.

| Platform | Reads all 18 images through Rust | Native mounts in CI | Also verified |
| --- | --- | --- | --- |
| Linux | Yes | Smoke pair and `sha256-zstd.img` | Extent tree v2 through FUSE, replay after power-off, emulated zoning, the guest suite |
| Windows | Yes | Smoke pair and `sha256-zstd.img` | Read-only VHD attachment with raw device reads, WinFsp writes on a partitioned VHD |
| macOS | Yes, on Intel and Apple silicon | None on hosted Macs; signed mounts need a provisioned Mac | Unsigned Xcode builds, Rust callbacks on private images, Swift option merging |

### Linux jobs

- **Extent tree v2:** the [extent tree v2](BRINGUP.md#extent-tree-v2) guest
  writes through FUSE, runs both experimental checker modes and remounts
  read-only.
- **Replay:** the guest powers off without unmounting after `fsync`. The
  [replay tests](../crates/btrfs-driver/tests/replay.rs) check overwrites,
  appends, creation, truncation, user attributes, corrupt data and interrupted
  publication. An unsupported rename must leave the image unchanged. FUSE
  replays a separate copy and appends to a recovered file. Linux checks the
  data checksums and reads the result on a read-only remount.
- **Zoned devices:** a guest emulates zoning on a conventional 4 GiB virtual
  disk, creates a hard link and read-only snapshot and changes the live file
  across a 64 KiB boundary. The host compares both views with the emulation
  reader. Another guest formats a zoned NVMe namespace that QEMU emulates. Linux
  commits until the superblock log wraps, and FUSE reads the raw device before,
  during and after. Other zoned tests need sparse files longer than 4 TiB, and
  none uses physical zoned media.

### Windows jobs

- **Raw device reads:** the job attaches a fixed VHD containing
  `populated.img` read-only without a drive letter. It verifies path, access
  and size before raw device reads, then detaches and compares SHA-256.
- **Writes through a volume:** for a second, partitioned VHD, the job checks
  disk and partition identity and geometry, writes through WinFsp using the
  volume GUID, restores the payload and verifies the reopened filesystem.

### macOS jobs

- **Callbacks:** Intel and Apple silicon jobs build unsigned Xcode targets and
  check Rust callbacks on private images. Cases include data, sparse
  creation, temporary and persistent preallocation, compound and user
  attributes, namespace edits, directory verifiers, delayed metadata writes,
  flush and reopen.
- **Swift tests** check option merging, not kernel forwarding.
- **Mounts:** hosted Macs do **not** mount images.
  [Signed mounts](../.github/workflows/fskit-signed.yml) require a
  [provisioned Mac](../crates/btrfs-fskit/README.md#manual-signed-workflow)
  and manual dispatch on protected `main`.

### Reproduce the guest suite

You can reproduce the guest suite on x86_64 Linux without host mounts or
elevated privileges. It uses a pinned kernel and matching modules for arrays,
writable FUSE block tests, member removal and rebuild, bidirectional
replication, zoned emulation and seven seeded workloads:

```sh
scratch=$(mktemp -d /tmp/btrfs-guests.XXXX)
nix develop path:./nix -c scripts/ci-guest.sh "$scratch/results"
```

On failure, download `btrfs-guest-failure` for sparse images and traces.

### Read a CI result

Check the revision before you rely on a result, because runs supersede each
other:

- A push supersedes the previous `main` run.
- A pull request update supersedes only that request's run.
- Manual runs are independent.

A cancelled run is not a pass.
