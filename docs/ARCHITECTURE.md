# Interfaces in the shared driver

A filesystem operation should have the same meaning on a memory-backed image,
a set of Windows devices and an FSKit resource. Only the adapter should know
which one it has.

## Read path

- `ReadDevice` supplies exact physical reads against a stable image. The `std`
  feature adds an image-file implementation. The FSKit bridge instead calls back
  into a retained `FSBlockDeviceResource`. The core uses `alloc` in either case.
- `Volume::open` selects a superblock, bootstraps `Storage` from its system array
  and replaces that map with the verified chunk tree. `Storage` checks each
  requested range against its allocation class and retries the other DUP copy
  on I/O or validation failure.
- `Tree::visit` checks parent expectations and walks keys in order. The reader
  indexes a bounded namespace and checksum runs at open. The index belongs to
  the volume, not to a host or a global cache. A larger tree returns
  `Error::Unsupported` rather than a partial listing.
- `Volume` exposes `metadata`, `lookup`, `entries` and `read`. `Extents` maps
  file offsets to inline bytes, holes or logical ranges. `Data` verifies entire
  sectors on demand before copying requested bytes. The only platform-specific
  code is in the adapters; no host calls the tree walker directly.

The contracts below also cover features that aren't implemented yet. See the
[feature table](../README.md#btrfs-feature-status) for the current limits.

## Choosing a boundary

Start with what the caller needs. A caller that can describe work as data need
not own the service that performs it. For example, `SuperblockLocation::candidates`
takes a device length and yields physical locations. It needs neither a file
handle nor an I/O trait, and a caller can read the copies serially or in parallel.
A candidate is deliberately not proof of a valid superblock.

Use distinct value types for facts that must not be confused, such as a logical
address, a physical offset on a particular member, and an offset in a file. Use
a narrow trait when the caller needs behavior supplied by another layer. Put the
contract on the caller's side of the boundary. Pass only the capabilities the
operation needs: a tree reader should not need a writable device, a transaction
manager or a host runtime.

An interface need not be a crate, a trait object or a type parameter on the
entire filesystem. Keep concrete implementations private. Introduce the Rust
signature with its first caller and a test that makes its guarantees observable.

## Where decisions belong

These are examples of independently changing contracts. Apply the same test to
new features rather than routing everything through a single platform trait.

| Boundary | Caller-visible contract | Details kept behind it |
| --- | --- | --- |
| Host requests | Filesystem operations on typed handles, names and credentials; portable outcomes and cancellation rules | FSKit callbacks, Windows handles, native status codes, request lifetimes |
| Namespace and access | Lookup relative to a directory and subvolume, identity across rename, permission checks and open-handle lifetime | Directory index layout, host name encoding and identity translation at the adapter |
| Volume assembly | A consistent set of members and roots, supported access mode and missing-device policy | Discovery order, superblock copies and generation selection |
| Tree access | Ordered lookup and iteration in a specific root and read view | Node layout, traversal, splitting and copy-on-write paths |
| File data | Byte ranges, holes, short reads and the view visible to a reader | Inline and shared extents, compression and checksum algorithms |
| Address mapping | Logical ranges translated to member-specific physical ranges and redundancy choices | Chunk layout, stripe boundaries, mirror selection and reconstruction |
| Device I/O | Exact ranges, partial failure, alignment requirements and durability guarantees | Host handles, buffer allocation, submission queues and flush primitives |
| Caching | Identity and version of cached data, pin lifetime, invalidation and dirty ownership | Eviction, memory pressure, host page cache integration and read-ahead |
| Allocation and accounting | Space reservations, ownership, release on abort and when space may be reused | Free-space indexes, extent references and quota bookkeeping |
| Transactions and recovery | Isolation, publication, durable completion and the outcome of an interrupted commit | Write ordering, barriers, log replay and recovery from stale copies |

`btrfs-diskformat` describes the bytes at the bottom of these operations. A
well-formed record is not necessarily trustworthy. The driver checks context,
including bounds, checksums, expected identities, generations and feature flags,
before using it. Do not pass packed records up to a host callback.

## Follow an operation across layers

**Reading a file.** The adapter translates the request once. The shared reader
resolves a file range in a stable view. A hole needs no device read. For a stored
extent the reader needs verified data, not a particular cache or RAID profile.
A cache hit must satisfy the same identity and validation rules as a miss.
A failed checksum must not populate the cache as good data. The shared storage
layer decides whether another copy can satisfy the read. The adapter maps the
final outcome to the host's completion convention.

**Committing a write.** Accepting bytes into memory, making a change visible and
making it durable are different promises. The transaction layer owns those
promises across all affected members. A cache cannot discard the only dirty copy
on eviction, and a device completing a write need not have persisted it. A
backend that cannot provide a required durability guarantee must not silently
substitute success. A failed flush can leave the on-disk outcome uncertain;
report that uncertainty rather than claiming rollback.

## Testing a contract

Document buffer ownership, concurrency, cancellation, ordering and failure
side effects wherever they affect the caller. Keep a shared conformance suite
beside each replaceable interface. Run it against a deterministic implementation
and each real backend. Useful distinctions include:

- A truncated mirror is never requested. An unreadable but in-range mirror is
  an I/O failure, not evidence that the filesystem is absent.
- A cached block from a previous generation cannot satisfy a newer read just
  because the physical address was reused.
- A fault after a write but before a successful flush must not yield a durable
  acknowledgement. Reopen the image to check what recovery actually exposes.

Use Linux tools as an independent check on disposable images. Keep host-specific
mount and callback tests separate from portable filesystem tests.
