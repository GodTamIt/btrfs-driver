# Read-only filesystem requirements

The reader opens a complete, stable set of Btrfs members at one generation.
Opening a volume does not replay a log, perform repairs, or modify any member.
A pending tree log normally returns `Error::PendingLog`. For read-only
inspection use `OpenOptions::ignore_log()` or `--ignore-log` on FUSE and
WinFsp. This exposes only the last committed roots, like `ro,nologreplay`.
Even recent changes acknowledged by `fsync` can be missing. The adapters
warn on stderr when `Volume::has_pending_log()` is true. Replay the log on
Linux before relying on the contents as current. Writable mounts, offline
edits and repair never bypass a pending log.
[Writable mounts and offline edits](TRANSACTIONS.md) have additional requirements.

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

## Extent tree v2

The experimental `EXTENT_TREE_V2` reader accepts 1 to 4,096 global roots
per index, with separate block group and free space trees. Each global ID
must have an extent, checksum and free space root. The group map must agree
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

The ordinary tools can reject these images. The tests include a synthetic
split of two active global indexes, accepted by both experimental checker
modes before editing. This is not a kernel mount test.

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
