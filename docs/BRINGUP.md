# Read-only filesystem requirements

The reader opens a complete, stable set of Btrfs members at one generation.
Read-only opens never replay a log or change a member. A pending tree log
returns `Error::PendingLog` unless you request the last committed generation:
`OpenOptions::ignore_log()`, FUSE or WinFsp `--ignore-log`, or FSKit `-L`.
Check `Volume::has_pending_log()` before copying data. **Even changes
acknowledged by `fsync` may be missing.** For recovery, use Linux on a private
copy or check whether the log qualifies for [writable replay](TRANSACTIONS.md#tree-log-replay).

## Opening a volume

- On each member, at least one superblock must match its physical location and pass
  CRC32C, xxHash64, SHA-256, or BLAKE2b-256 verification. Valid copies of the
  same generation must agree on committed fields. A log pointer on any
  copy of that generation triggers the pending-log policy.
- Supply each member once, in any order. Filesystem UUID, generation, roots,
  capacity, geometry, and bootstrap mappings must agree. Device IDs and UUIDs
  must be distinct. Only an explicit degraded read can omit devices.
- `OpenOptions::degraded()`, FUSE and WinFsp `--degraded`, and FSKit `-D`
  accept up to 4,096 absent members for read-only inspection. Supply all
  surviving members; a path you supply must open successfully. Every chunk,
  including SYSTEM and unused groups, must have one survivor per mirrored
  column or enough parity for every missing stripe. A missing SINGLE or
  RAID0 stripe prevents assembly. `Volume::missing_devices()` lists the
  missing IDs. **An absent member may have a newer committed generation or
  tree log.** This mode cannot authorize a repair, write or rebuild.
- With `METADATA_UUID`, tree headers and device records must match the
  separate metadata UUID on every member. `Volume::uuid` still returns the
  public filesystem UUID. Writes preserve both identities.
- System, metadata, and data chunks can use different profiles. Supported
  profiles are SINGLE, DUP, RAID0, RAID1, RAID1C3, RAID1C4, RAID10, RAID5,
  and RAID6. Mixed data/metadata chunks require `MIXED_GROUPS` and equal
  node and sector sizes. System chunks remain separate.
- The sector size must be at least 4 KiB. The node size must be between the
  sector size and 64 KiB, inclusive. Both must be powers of two.
- The selected root must identify a live filesystem tree. The default root
  follows the superblock's default-subvolume flag. Explicit ID 5 selects the
  top-level tree. Tree levels range from 0 through 7.

## Emulated zoned images

Use `--emulated-zoned` on a read-only FUSE or WinFsp mount, or before
`list` or `check` in `btrfs-admin`. In Rust, use
`OpenOptions::new().emulated_zoned().open_image(path)` for a regular file
formatted with `mkfs.btrfs -O zoned`. Use `.open_paths(paths)` instead for a
complete set of regular images. The option requires 256 MiB zones, SINGLE data
and SINGLE or DUP metadata and SYSTEM groups. It rejects ordinary filesystems,
raw devices, callbacks, degraded assembly, RAID stripe trees, mixed groups,
parity, extent tree v2 and writable opens. The default reader, editor, scrub,
repair and discard paths do not accept zoned filesystems.

These images use the conventional superblock offsets. A mirror is eligible
to select a generation only if the backing file reaches the second zone of
the corresponding pair at 0, 512 GiB or 4 TiB. The final zone can be partial.
An extra conventional mirror written by Linux on a small emulated device
must match an eligible copy. Opening reads up to 512 MiB
per pair and requires zero bytes outside verified superblock slots. This
conservative check can reject images with leftover data. It does not locate
or replay the [sequential superblock logs](https://btrfs.readthedocs.io/en/latest/Zoned-mode.html#super-block)
of native zoned devices. Do not select this option for captures of those devices.

Every physical stripe occupies one aligned zone within its formatted member,
outside the superblock pairs and conventional superblock slots. The SYSTEM
array and the chunk tree must agree on every SYSTEM mapping.
`Volume::estimated_free_bytes` reports unused space in existing data groups
without projecting growth or estimating which bytes can be reused.

## Extent tree v2

[Btrfs classifies this format as experimental](https://btrfs.readthedocs.io/en/latest/Status.html#experimental-features).
`EXTENT_TREE_V2` requires separate block group and free space trees. Every
global ID needs an extent, checksum and free space root. Even empty roots
must fit in the reported allocation. The group map must agree
with the verified chunks and total usage. The group selector determines
which checksum tree supplies a data digest and which extent tree can prove a
deleted-source metadata reference. No lookup retries another selector. A
checksum run can span adjacent groups only when the selector is unchanged.
`Volume::global_root_count()` reports the declared count for this format.

For [experimental writes](TRANSACTIONS.md#extent-tree-v2), test on
disposable images with the pinned btrfs-progs build:

```sh
nix shell path:./nix#experimental-progs -c cargo test --locked -p btrfs-driver --test global_roots -- --ignored
```

Ordinary tools can reject these images. The tests cover two active selectors,
an idle sibling, data balance, growth and interrupted publication. Both
experimental checker modes also check each RAID1 member separately after
recovery.

To exercise the mounted driver on a virtual block device, use the [array
guest prerequisites](ARRAY_FIXTURES.md) and a new output directory:

```sh
cargo build --locked -p btrfs-fuse
BTRFS_GUEST_FUSE="$PWD/target/debug/btrfs-fuse" \
  nix shell --inputs-from path:./nix path:./nix#experimental-progs \
  nixpkgs#qemu_kvm nixpkgs#pkgsStatic.busybox -c \
  scripts/array-fixtures.sh target/v2 fuse-v2
```

The guest writes and remounts through FUSE, with an independent checksum
check between mounts. This does not test the Linux kernel's Btrfs driver.

## Reading files

Directory lookup compares one component at a time as raw bytes. The host
adapter determines which names the host can represent. Symbolic links expose
raw targets through `read_link`. The shared reader does not follow links.

Reads return inline data, decoded or uncompressed extent data, or zeros for
holes and unwritten preallocation. A read that crosses EOF returns only the
available bytes. FIFOs, sockets, device nodes and files without data checksums
remain visible in listings. Reading their contents is unsupported; no disk
record opens a host device. A regular checked read at or beyond EOF
returns zero bytes. A checksum failure on all available copies fails the read.

## Acceptance tests

The [native validation suite](VALIDATION.md) exercises two 256 MiB images
created by `mkfs.btrfs`:

1. An empty image mounts with no children in its root directory.
2. A populated image exposes the expected names, types, sizes, and contents.
   Reads include unaligned offsets, sector boundaries, and EOF.
3. File creation fails on both mounts. Truncation of an existing file fails
   on the populated mount.
4. Each image has the same SHA-256 digest before mounting and after unmounting.

The [compatibility matrix](READ_COMPATIBILITY.md) checks compressed data,
alternate checksums, subvolume boundaries, links, extended attributes, and
POSIX access checks. The [array suite](ARRAY_FIXTURES.md) exercises read-only
and writable snapshots, shared blocks, member order, and redundancy.
See [driver interfaces](ARCHITECTURE.md) for validation at each layer and the
[feature table](../README.md#btrfs-feature-status) for unsupported formats.
