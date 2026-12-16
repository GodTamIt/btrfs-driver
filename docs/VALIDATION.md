# Native validation

The smoke suite checks two images through the Rust API and through a native
mount. The [array suite](ARRAY_FIXTURES.md) checks additional snapshot and
multi-device sets in disposable guests. [Differential fuzzing](FUZZING.md)
uses Linux Btrfs as an independent oracle for reads and transaction effects.
The [compatibility suite](READ_COMPATIBILITY.md) checks 16 additional images
through the Rust API and one of them through a native mount.

## 1. Get the fixture set

From the workspace root, download `btrfs-fixtures` from a trusted
[Native validation run](https://github.com/GodTamIt/btrfs-driver/actions/workflows/native.yml)
for the revision under test. Extract it into `target/fixtures/`. With the GitHub
CLI, substitute the numeric run ID:

```sh
gh run download RUN_ID -n btrfs-fixtures -D target/fixtures
```

Or generate it on Linux with `btrfs-progs` (in `nix develop path:./nix`):

```sh
just fixtures                 # or: cargo run --locked -p btrfs-conformance -- generate target/fixtures
```

The destination must be new. Copy the **entire** directory to the other hosts.
The seed bytes, layout and expectations are repeatable. UUIDs and timestamps
can vary, so each pair has its own `SHA256SUMS`. The hashes detect accidental
changes; they do not authenticate an image from an untrusted source.

| Image | Expected contents |
| --- | --- |
| `empty.img` | Label `EMPTY`, root with no entries |
| `populated.img` | Label `FSREAD`, `hello.txt` (inline), `zero` (empty), `empty/`, `docs/hello` (100,005 bytes spanning sectors) |

Both images are 256 MiB. Allow space for one extra 256 MiB copy while mounting.
Never supply a real disk, a live filesystem or a directory of personal files.

### Verify device scheduling and Linux ring support

Run `cargo test --locked -p btrfs-driver --test cache` on Linux to check that
an interactive caller promotes an existing metadata read. The shared unit
tests cover cancellation, task migration and queue fairness. The
`read_pipeline` suite checks overlapping compressed extents and RAID0
stripes, rotating RAID1 reads and whole-buffer verification. The `cache`
suite records device requests across repeated data and attribute publications
and checks lookup reference reclamation through hard links.

The ordinary suite permits a restricted host to deny `io_uring` setup. Require
the real kernel interface on a Linux host that permits it:

```sh
BTRFS_REQUIRE_IO_URING=1 cargo test --locked -p btrfs-block-device -p btrfs-driver --lib
```

This exercises positional reads, short transfers, writes and flushes through
both backends. The variable affects tests only. A successful mount alone does
not establish which backend ran.

### Validate an offline commit

Run the [transaction check](TRANSACTIONS.md) on a private copy of the
populated fixture. This checks native image locking, writes, flushes and
reopening on each host. It does not perform a writable native mount.

```sh
BTRFS_FIXTURES="$PWD/target/fixtures" cargo test --locked -p btrfs-conformance --test transaction -- --ignored
```

## 2. Validate the reader without mounting

On any host with Rust, run `just check-images` or:

```sh
cargo run --locked -p btrfs-conformance -- check target/fixtures
```

This verifies the manifest, volume labels and capacity, directory listings,
missing names, file types and lengths, full contents, concurrent reads at
different offsets, unaligned reads, and EOF.
It requires neither the native driver runtime nor signing credentials.

## 3. Validate a native mount

The writable tests for all three adapters call `btrfs_conformance::write`
on a private populated fixture. They check concurrent handles, truncation,
zero extension, append, flush, exclusive creation, replacement and removal.
A fresh Rust reader checks the saved bytes and names after unmount.

Mount tests are OS-gated and ignored by normal `cargo test`. Set an **absolute**
fixture path: Cargo starts integration tests in the package directory. The
read-only runner copies and verifies each image, mounts it, checks contents,
tests denial of creation and truncation, unmounts, and compares SHA-256 again.
Separate writable checks use fresh private copies and reopen the changed files.
The checks deliberately try writes. Use the test harness, never an existing mount.
If a mount returns an error, the harness prints the retained test directory.
Confirm that any attachment is detached before deleting that directory.

Set `BTRFS_COMPAT` to the absolute path of the [compatibility matrix](READ_COMPATIBILITY.md)
to include `sha256-zstd.img`. Leave it unset to mount only the smoke images.

### Linux

Install `fusermount3` ≥ 3.15 and ensure the current user can open `/dev/fuse`.
Run as an ordinary user:

```sh
BTRFS_FIXTURES="$PWD/target/fixtures" just test-mount
```

The timing-independent write policy check samples the primary superblock
between two ordinary writes and after `fsync`. It repeats with `O_SYNC` and
`--sync`. Kernel writeback tests also require Python 3.8 or newer for shared
mappings and delayed error injection. The checks cover `msync`, remount,
failed sync and close, rejection of further mutations and a failing server
exit. See [mounted throughput](PERFORMANCE.md) for the three KVM profiles.

Without `BTRFS_FIXTURES` the Linux test generates a temporary pair. Linux-only
tests check non-UTF-8 filenames, exact `errno` values, concurrent file reads,
and independent directory streams. The access tests require `setfacl` from
`acl`. Install `getfattr` and `setfattr` from `attr` for compatibility and
writable mounts. The writable test edits file data, names, links, binary
attributes, compression properties and inode flags. It remounts read-only
and checks the image with `btrfs check`. See the
[FUSE guide](../crates/btrfs-fuse/README.md) for manual mounting.

On an x86_64 NixOS host with the [array guest prerequisites](ARRAY_FIXTURES.md),
exercise the Linux block path without exposing host disks:

```sh
scratch=$(mktemp -d /tmp/btrfs-block.XXXX)
nix develop path:./nix -c just test-block-write "$scratch/guest"
nix develop path:./nix -c just test-array-write "$scratch/arrays"
nix develop path:./nix -c just test-send "$scratch/send"
```

`test-array-write` creates complete RAID0, RAID1, RAID10, RAID1C3, RAID1C4, RAID5 and RAID6
sets in separate guests. Linux seeds the data. FUSE writes with the members in
a different order. After unmount, the guest makes each device read-only,
checks the generations and data checksums, and uses Linux Btrfs to compare
file contents and scrub every member.

For `test-block-write`, Linux populates the virtual disk. The exclusive FUSE open must fail while it
is mounted. After unmount, the guest writes through both names of a hard link,
creates a sparse file, moves it and makes hard and symbolic links. It extends
a Linux reservation and writes across two previously unwritten sectors. It writes
compressible data to files marked for zlib, Zstandard and LZO. After unmount
it sets the device read-only, runs a full checksum check and checks the three
extent encodings. A native Linux Btrfs remount verifies file contents, link
count, sparse allocation, ownership, mode, the ACL mask and default ACL
inheritance under a restrictive umask. The guest also checks label changes,
append-only and immutable inodes, preservation of an opaque Linux `chattr +C`
file, 200 Linux-created reflinks, and writes to
snapshots sharing internal nodes, leaves and partially written reservations.

`test-send` exchanges [full and incremental streams](REPLICATION.md) between
Linux and the Rust driver. The guest checks and remounts both destinations.

### Windows

Follow the [WinFsp build instructions](../crates/btrfs-winfsp/README.md#build-and-run-on-windows-x64).
Use a local NTFS temporary directory and run in Developer PowerShell:

```powershell
$env:BTRFS_FIXTURES = (Resolve-Path target/fixtures).Path
cargo test --locked -p btrfs-winfsp --test mount -- --ignored --nocapture
cargo test --locked -p btrfs-winfsp --test write -- --ignored --nocapture
```

The tests use temporary directory mounts, not drive letters. They close the
server's stdin to unmount and check that the reparse point is gone. The
writable suite checks `CopyFileW`, `robocopy`, a flush-before-replace save,
case-insensitive mutations and collision refusal, shared cached handles,
write-through and unbuffered mappings. It does not automate Office or Explorer.
With two disposable `raid1-1.img` and `raid1-2.img` members in the fixture
directory, `--test array` exercises a selected writable root followed by
read-only degraded mounts of the members separately.

### macOS

First check the Rust side of the block-device callback, with no disk attachment:

```sh
export BTRFS_FIXTURES="$PWD/target/fixtures"
BTRFS_FSKIT_IMAGE="$BTRFS_FIXTURES/populated.img" \
  cargo test --locked -p btrfs-fskit --lib -- --ignored --skip degraded_single_resource
BTRFS_FSKIT_RAID1=/path/to/raid1-1.img \
  cargo test --locked -p btrfs-fskit --lib degraded_single_resource -- --ignored
```

Then [build, sign, install and enable the FSKit extension](../crates/btrfs-fskit/README.md#build-and-enable)
on a Mac with the FSKit entitlement. Verify that the active extension matches
the revision under test. Run:

```sh
cargo test --locked -p btrfs-fskit --test mount -- --ignored --nocapture
```

The test uses `hdiutil` to attach only the disposable copies read-only, verifies
the device and mount, then unmounts and detaches. If host policy blocks mounting,
follow the manual steps in the FSKit guide. Do not run Cargo as root.

## CI coverage

A new push to `main` cancels the previous [workflow](../.github/workflows/native.yml)
for that branch. Updates to a pull request supersede only that pull request's
run. Manual runs are independent. A cancelled run does not establish that
its revision passed validation.

CI generates both sets with the pinned Linux tools. Every native host builds and tests the reader against all 18
images. Linux and Windows also mount the two smoke images and the SHA-256
image with Zstandard compression. Windows also attaches a fixed VHD containing
`populated.img` read-only without a drive letter. The job verifies the attached
device path, read-only flag and size before checking the files through the
raw device backend. It detaches the VHD and compares its SHA-256 digest.
A second private VHD contains a partition. The writable test checks disk and
partition identity and geometry, uses the attached volume GUID, writes through
WinFsp, restores the original payload, then verifies the reopened filesystem.
The Intel and Apple silicon Mac jobs build the unsigned Xcode project and run the Rust callback tests
including data, sparse creation, temporary and persistent preallocation,
compound attributes, user attributes, namespace changes,
directory verifiers, delayed metadata writes, flush and reopen on private
images. The option tests check multi-stage merging independently of the
kernel's mount-option forwarding.
An FSKit mount requires a signed, registered extension. The hosted macOS job
does not mount either image. The separate [signed workflow](../.github/workflows/fskit-signed.yml)
requires a [provisioned Mac](../crates/btrfs-fskit/README.md) and explicit
dispatch on protected `main`. See [native mounts](../README.md#native-mounts)
for verification status.

The Linux job validates [extent tree v2](BRINGUP.md#extent-tree-v2) with
experimental userspace tools. A separate guest formats a conventional 4 GiB
virtual disk for zoned emulation, creates a hard link and a read-only snapshot,
then changes the live file across a 64 KiB boundary. The host reads and
compares both views through the emulation-specific reader. The other zoned
tests require a sparse-file backend supporting lengths above 4 TiB. None
uses a physical zoned device.

The separate Linux guest job runs the complete array suite, writable FUSE
block tests, bidirectional replication and seven seeded workloads with a
pinned kernel and matching modules. It requires neither host mounts nor a
privileged runner. Reproduce it on x86_64 Linux with:

```sh
scratch=$(mktemp -d /tmp/btrfs-guests.XXXX)
nix develop path:./nix -c scripts/ci-guest.sh "$scratch/results"
```

A failing job uploads sparse images and traces as `btrfs-guest-failure`.
