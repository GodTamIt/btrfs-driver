# Read-only filesystem requirements

This page lists what the shared reader checks before it opens a Btrfs volume
read-only, and how it reads files once it has. Reach for it when an open
fails, or before you inspect a degraded array, an emulated zoned image or an
extent tree v2 filesystem.

The reader opens a complete, stable set of Btrfs members at one generation.
Read-only opens never replay a log or change a member.

> [!WARNING]
> If you read the last committed generation past a pending tree log, **even
> changes acknowledged by `fsync` may be missing.** See
> [Pending tree logs](#pending-tree-logs).

## Opening a volume

Supply each member once, in any order. For read-only inspection, every
interface offers the same two ways to relax the checks below:

| To | Rust | FUSE and WinFsp | FSKit |
| --- | --- | --- | --- |
| Read the last committed generation past a pending log | `OpenOptions::ignore_log()` | `--ignore-log` | `-L` |
| Open with absent members | `OpenOptions::degraded()` | `--degraded` | `-D` |

### Superblocks and member identity

- **Superblocks:** on each member, at least one superblock must match its
  physical location and pass CRC32C, xxHash64, SHA-256, or BLAKE2b-256
  verification. Valid copies of the same generation must agree on committed
  fields.
- **Agreement:** filesystem UUID, generation, roots, capacity, geometry, and
  bootstrap mappings must agree across members. Device IDs and UUIDs must be
  distinct.
- **Completeness:** only an explicit degraded read can omit devices.
- **`METADATA_UUID`:** tree headers and device records must match the
  separate metadata UUID on every member. `Volume::uuid` still returns the
  public filesystem UUID, and writes preserve both identities.

### Pending tree logs

A log pointer on any superblock copy of the generation being opened triggers
the pending-log policy. By default, the open then returns
`Error::PendingLog`. If you request the last committed generation instead,
using one of the options above, check `Volume::has_pending_log()` before you
copy data, because even changes acknowledged by `fsync` may be missing.

For recovery, use Linux on a private copy, or check whether the log
qualifies for [writable replay](TRANSACTIONS.md#tree-log-replay).

### Degraded reads

A degraded open accepts up to 4,096 absent members. Supply all surviving members, and note that a path you supply must open
successfully.

- Every chunk, including SYSTEM and unused groups, must have one survivor per
  mirrored column or enough parity for every missing stripe.
- A missing SINGLE or RAID0 stripe prevents assembly.
- `Volume::missing_devices()` lists the missing IDs.

**Never change two halves of an array separately.** Both can reach the same
generation, and then their superblocks match although their contents differ.
The driver compares the newest root tree blocks of all members at open, and when
a member returns. It refuses to combine halves that disagree. Keep one half and
[rebuild](ADMIN.md#rebuild-a-missing-device) the other from it.

**An absent member may have a newer committed generation or tree log.** Check
that the survivors hold the newest commit before you write to them or rebuild.

### Degraded writes

Writes with a member missing need both options, `--degraded --write`, on FUSE or
WinFsp. In Rust, combine `OpenOptions::degraded()` with any writable open.

> [!WARNING]
> **The missing member can never come back.** From the first commit its contents
> are stale, and the driver refuses it. [Rebuild](ADMIN.md#rebuild-a-missing-device)
> it onto a blank image as soon as you can. Until then new data has less
> redundancy, and one more failure can lose it.

- **RAID5 and RAID6** write only to rows that are entirely free, as with
  `--full-stripe-writes`. The array can report no space earlier than usual.
- **New chunks** need enough attached members for their profile. A two-device
  RAID1 can't grow, but a three-device one can.
- **Not available:** log replay, adding, removing or resizing devices, balance
  and conversion.
- **After an interruption,** use [`repair-mirrors --degraded`](ADMIN.md#recover-an-interrupted-superblock-publication)
  with the survivors only.

FSKit keeps degraded volumes read-only.

### Profiles, sizes and roots

- **Profiles:** system, metadata, and data chunks can use different profiles.
  Supported profiles are SINGLE, DUP, RAID0, RAID1, RAID1C3, RAID1C4, RAID10,
  RAID5, and RAID6.
- **Mixed groups:** mixed data/metadata chunks require `MIXED_GROUPS` and
  equal node and sector sizes. System chunks remain separate.
- **Sizes:** the sector size must be at least 4 KiB. The node size must be
  between the sector size and 64 KiB, inclusive. Both must be powers of two.
- **Root selection:** the selected root must identify a live filesystem tree.
  The default root follows the superblock's default-subvolume flag, and
  explicit ID 5 selects the top-level tree. Tree levels range from 0 through
  7.

## Emulated zoned images

To open a regular file formatted with `mkfs.btrfs -O zoned`:

- **FUSE or WinFsp:** pass `--emulated-zoned` on a read-only mount.
- **FSKit:** use `-Z` with a [read-only file URL](../crates/btrfs-fskit/README.md#inspect-an-emulated-zoned-image), not a block device.
- **`btrfs-admin`:** pass `--emulated-zoned` before `list` or `check`.
- **Rust:** use `OpenOptions::new().emulated_zoned().open_image(path)`, or
  `.open_paths(paths)` instead for a complete set of regular images.

> [!NOTE]
> Don't select this option for captures of native zoned devices. It doesn't
> locate or replay their [sequential superblock logs](https://btrfs.readthedocs.io/en/latest/Zoned-mode.html#super-block).

The option requires 256 MiB zones, SINGLE data, and SINGLE or DUP metadata
and SYSTEM groups. It rejects:

- ordinary filesystems, raw devices and callbacks
- degraded assembly, RAID stripe trees, mixed groups and parity
- extent tree v2
- writable opens

The default reader, editor, scrub, repair and discard paths don't accept
zoned filesystems.

### How superblocks are checked

These images use the conventional superblock offsets. A mirror is eligible to
select a generation only if the backing file reaches the second zone of the
corresponding pair at 0, 512 GiB or 4 TiB. The final zone can be partial.

An extra conventional mirror written by Linux on a small emulated device must
match an eligible copy. Opening reads up to 512 MiB per pair and requires
zero bytes outside verified superblock slots. This check is conservative, so
it can reject images with leftover data.

### Layout and free space

Every physical stripe occupies one aligned zone within its formatted member,
outside the superblock pairs and conventional superblock slots. The SYSTEM
array and the chunk tree must agree on every SYSTEM mapping.

`Volume::estimated_free_bytes` reports unused space in existing data groups.
It doesn't project growth or estimate which bytes can be reused.

## Native zoned devices

On Linux you can mount a host-managed zoned block device read-only. The driver
detects it, so there's no option to pass:

```sh
btrfs-fuse /dev/nvme0n1 mnt
```

From Rust, `OpenOptions::open_paths` works the same way. A custom `ReadDevice`
must implement `zone_bytes` and `zone_written`.

- **Superblocks** are appended to a pair of zones at 0, 512 GiB and 4 TiB. The
  driver reads the last record before each write pointer and picks the newest
  valid one. If a power loss tore the last record, it uses the one before.
- **Zones** must be 4 MiB to 8 GiB, a power of two, and the same size on every
  member. The superblock zones must be sequential.
- **Layout:** SINGLE data, and SINGLE or DUP metadata and SYSTEM groups. Each
  stripe fills one zone. RAID profiles need a RAID stripe tree, which isn't
  supported.
- **Writes** are refused before anything changes, because the writer overwrites
  superblocks and reuses free space in place. That also covers `btrfs-admin`
  commands.

A regular file that holds a copy of a native zoned device can't be opened,
because the copy has no write pointers.

## Extent tree v2

[Btrfs classifies this format as experimental](https://btrfs.readthedocs.io/en/latest/Status.html#experimental-features).
The reader checks these requirements:

- `EXTENT_TREE_V2` requires separate block group and free space trees.
- Every global ID needs an extent, checksum and free space root. Even empty
  roots must fit in the reported allocation.
- The group map must agree with the verified chunks and total usage.

The group selector determines which checksum tree supplies a data digest and
which extent tree can prove a deleted-source metadata reference. No lookup
retries another selector, and a checksum run can span adjacent groups only
when the selector is unchanged. `Volume::global_root_count()` reports the
declared count for this format.

### Test experimental writes

For [experimental writes](TRANSACTIONS.md#extent-tree-v2), test on disposable
images with the pinned btrfs-progs build:

```sh
nix shell path:./nix#experimental-progs -c cargo test --locked -p btrfs-driver --test global_roots -- --ignored
```

Ordinary tools can reject these images. The tests cover two active selectors,
an idle sibling, data balance, growth and interrupted publication. After
recovery, both experimental checker modes also check each RAID1 member
separately.

To exercise the mounted driver on a virtual block device, set up the [array
guest prerequisites](ARRAY_FIXTURES.md) and use a new output directory:

```sh
cargo build --locked -p btrfs-fuse
BTRFS_GUEST_FUSE="$PWD/target/debug/btrfs-fuse" \
  nix shell --inputs-from path:./nix path:./nix#experimental-progs \
  nixpkgs#qemu_kvm nixpkgs#pkgsStatic.busybox -c \
  scripts/array-fixtures.sh target/v2 fuse-v2
```

The guest writes and remounts through FUSE, with an independent checksum
check between mounts. This doesn't test the Linux kernel's Btrfs driver.

## Reading files

**Lookup and links.** Directory lookup compares one component at a time as
raw bytes, and the host adapter determines which names the host can
represent. Symbolic links expose raw targets through `read_link`, but the
shared reader doesn't follow them.

**File data.** Reads return inline data, decoded or uncompressed extent data,
or zeros for holes and unwritten preallocation.

- A read that crosses EOF returns only the available bytes.
- A regular checked read at or beyond EOF returns zero bytes.
- A checksum failure on all available copies fails the read.
- Files without data checksums return the first readable copy as stored.
  `Volume::unverified_reads()` counts these reads.

**Special files.** FIFOs, sockets and device nodes remain visible in listings,
but reading their contents is unsupported. No disk record opens a host device.

## Acceptance tests

The [native validation suite](VALIDATION.md) exercises two 256 MiB images
created by `mkfs.btrfs`:

1. An empty image mounts with no children in its root directory.
2. A populated image exposes the expected names, types, sizes, and contents.
   Reads include unaligned offsets, sector boundaries, and EOF.
3. File creation fails on both mounts. Truncation of an existing file fails
   on the populated mount.
4. Each image has the same SHA-256 digest before mounting and after unmounting.

Other suites go further:

- The [compatibility matrix](READ_COMPATIBILITY.md) checks compressed data,
  alternate checksums, subvolume boundaries, links, extended attributes, and
  POSIX access checks.
- The [array suite](ARRAY_FIXTURES.md) exercises read-only and writable
  snapshots, shared blocks, member order, and redundancy.

See [driver interfaces](ARCHITECTURE.md) for validation at each layer and the
[feature table](FEATURES.md) for unsupported formats.
