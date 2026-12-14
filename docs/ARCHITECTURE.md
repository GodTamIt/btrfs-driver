# Driver interfaces

`Volume` represents one committed generation of the top-level subvolume.
It owns the device, the namespace, and the checksum index. The device must
provide a stable view of the image until the volume is dropped.

## Address spaces

| Address | Origin | Interface |
| --- | --- | --- |
| Physical byte offset | Start of one device | `ReadDevice::read_exact_at` |
| Logical byte address | Btrfs logical address space | `Storage::read` |
| File offset | Start of a regular file | `Volume::read` |

`SuperblockLocation::candidates` returns physical offsets. It excludes copies
that extend past the end of the device. It performs no I/O and makes no claim
about the contents of a candidate.

`ReadDevice` provides the device length and exact positional reads. Concurrent
reads must not interfere with one another. A short device read is an error,
even when a prefix of the requested buffer is available.

## Asynchronous I/O

`Volume::open`, `Volume::open_image`, and `Volume::read` return `Send` futures
for `Send` arguments. The caller supplies the executor. Superblock selection,
tree traversal, and extent reads await `ReadDevice::read_exact_at`. Parsing,
address translation, and checksum verification run synchronously. Once open,
the volume serves directory and metadata requests from memory.

Dropping a read future ends access to its output buffer. A submitted device
operation may still complete. The caller must discard the buffer contents on
cancellation or error. A cancelled open does not publish a partial volume.

## Opening a volume

`Volume::open` takes ownership of a `ReadDevice`. `Volume::open_image` opens
a file for reading and obtains its length from file metadata. The image adapter
uses positional reads on four workers per image. Up to 12 more requests can
wait in the queue. A worker owns its file handle and read buffer until the
system call returns, even if the caller drops the future.

| Layer | Input | Result |
| --- | --- | --- |
| Superblock selection | Physical copies on the device | The newest valid generation, subject to feature and geometry checks. |
| `ChunkMap` | System chunk array, then the chunk tree | Non-overlapping logical ranges with one or two physical copies. The full map must agree with the system array. |
| `Tree::visit` | Tree owner, root address, generation, and level | Leaf items in strictly increasing key order. Each borrowed payload is valid only during the callback. |
| `Namespace` | Inodes, directory records, and file extents | A directory graph with a single parent for each directory. Regular files can have multiple names. |
| `Data` | Checksum tree | A per-volume index of checksums for non-inline data sectors. |

[`btrfs-diskformat`](https://github.com/GodTamIt/btrfs-diskformat) defines the
on-disk records. The driver validates each record in context. For example, a
valid tree block checksum does not establish that the block belongs to the
expected filesystem, tree, or generation. Each child must match its parent’s
address, generation, level, and first-key constraints.

The reader indexes at most 16 MiB of blocks per tree. Exceeding this limit
returns `Error::Unsupported`. No partial namespace is exposed.

## Directory operations

`Volume::entries` returns a borrowed slice sorted by filename bytes. It omits
`.` and `..`. `Volume::lookup` accepts both names. The parent of the root is
the root itself. Lookup performs neither case folding nor Unicode normalization.

`Volume::metadata` takes an `InodeId` from the same volume. All hard links to
a file refer to the same inode. The inode number alone does not identify a
file across volumes.

## File reads

`Volume::read` clips the requested range to the file length. `Extents` maps
each part of that range to inline bytes, a hole, or a logical address. Inline
bytes are covered by the leaf checksum. Holes require no I/O.

For a stored extent, `Data` reads up to two 128 KiB ranges concurrently.
Each range covers complete sectors. Adjacent sectors in one checksum item
can share a device request. Each sector must pass its own checksum check.

`Storage` checks the allocation class and chunk bounds. For DUP, a failed
read or validation retries the other physical copy. A failed multi-sector
read falls back to individual sectors, which can come from different copies.
Neither copy is modified.

## Host adapters

| Adapter | Host-specific responsibilities |
| --- | --- |
| [FSKit](../crates/btrfs-fskit/README.md) | Retain one `FSBlockDeviceResource`, translate callbacks through the C interface, and preserve `FSItem` identity. |
| [WinFsp](../crates/btrfs-winfsp/README.md) | Resolve UTF-16 paths, maintain per-handle directory markers, and return Windows attributes and status codes. |
| [FUSE](../crates/btrfs-fuse/README.md) | Map the root to FUSE node 1, preserve filename bytes, and translate errors to `errno`. |

The adapters do not parse disk records. Each adapter translates host requests
into volume operations and maps the result to the host’s completion convention.
FUSE and WinFsp run deferred requests on a Tokio runtime per mount. The FSKit
C interface waits for completion on the calling thread. A dedicated worker
serializes Swift block reads and exits before the device context is released.

## Interface invariants

- An operation receives only the capabilities it requires. A tree reader needs
  verified blocks, not a writable device or a host runtime.
- A cache hit must satisfy the same identity, generation, and checksum checks
  as a device read. A physical address alone does not establish identity. Cache
  contracts specify pin lifetimes, invalidation, and ownership of dirty data.
- Allocation contracts distinguish reserved space, allocated space, and space
  eligible for reuse. A transaction must specify the effect of aborting a
  reservation.
- Visibility and durability are separate guarantees. Device write completion
  does not imply persistence. A failed flush does not establish rollback.

The [feature table](../README.md#btrfs-feature-status) lists implemented
operations. The [conformance suite](VALIDATION.md) checks the shared contract
through both the public Rust API and native mounts.
