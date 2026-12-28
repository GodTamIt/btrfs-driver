# Driver interfaces

This page explains the driver's internal layers and the contracts between them:
which address space each interface uses, who owns buffers and devices, and how
reads and writes reach the disk. Read it before you add a layer or change an
interface between them.

## How the layers fit together

The workspace splits the driver into these crates:

| Crate | Role |
| --- | --- |
| `btrfs-driver` | Shared filesystem logic: `Volume`, `Mount`, `Transaction` and the layers below them. |
| `btrfs-block-device` | Image files and block device handles. |
| `btrfs-control` | Private local channel between a mount and `btrfs-admin`. |
| `btrfs-priority` | Host thread priority hints for I/O workers. |
| `btrfs-fuse`, `btrfs-winfsp`, `btrfs-fskit` | [Host adapters](#host-adapters) for Linux FUSE, Windows WinFsp and macOS FSKit. |
| `btrfs-conformance` | Disposable image fixtures and shared read-only filesystem checks. |
| [`btrfs-diskformat`](https://github.com/GodTamIt/btrfs-diskformat) (external) | On-disk record definitions. |

A read moves down through the layers, and each step changes the
[address space](#address-spaces) it works in:

```text
host adapter         btrfs-fuse, btrfs-winfsp, btrfs-fskit
    |                translates requests, never disk records
    v
Volume, or Mount     btrfs-driver; Namespace resolves names to handles
    |                file offsets
    v
Tree + Store, Data   verified tree blocks; checksummed file data
    |                logical byte addresses
    v
Storage, ChunkMap    stripes across Members
    |                physical byte offsets
    v
ReadDevice           btrfs-block-device, or a host resource
```

Writes take a separate path. A writable `Mount` keeps one active
`Transaction`, which plans every physical write before it starts and publishes
through a `WriteDevice`. See [Offline transactions](#offline-transactions) and
[Writable mounts](#writable-mounts).

`Volume` exposes one committed generation rooted at a selected subvolume. It
owns the members, namespace and verified block cache, so keep each member
stable until you drop the volume.

## Address spaces

Each address space has its own read interface:

| Address | Origin | Interface |
| --- | --- | --- |
| Physical byte offset | Start of one device | `ReadDevice::read_exact_at` |
| Logical byte address | Btrfs logical address space | `Storage::read` |
| File offset | Start of a regular file | `Volume::read` |

`SuperblockLocation::candidates` returns the physical offsets where a
superblock copy fits on the device. It doesn't read or validate the contents.

`ReadDevice` supplies the device length and exact positional reads. Concurrent
reads must not interfere with each other, and a short read fails even if a
prefix is available.

## Asynchronous I/O

`Volume::open`, `Volume::open_image` and `Volume::read` return `Send` futures
for `Send` arguments, and you supply the executor. Superblock selection, tree
traversal and extent reads await transfers, while parsing, address translation
and checksum verification run synchronously.

Volume properties and the selected root stay resident. Lookups, listings, inode
reads, link targets and extended attributes can require I/O.

If you cancel a future or it fails:

- Dropping a read future ends access to the caller's buffer, though I/O that
  was already submitted can still complete.
- Discard the buffer contents on error or cancellation.
- Cancelling an open never exposes a partial volume.

### Owned reads

`Volume::read_bytes` and `Mount::read_bytes` return immutable bytes. The bytes
can outlive the generation, and they don't pin a device or borrow a mutable
mapping.

When a read covers a contiguous physical range in one checksum run and a 1 MiB
window, `ReadDevice::read_bytes_at` transfers the file backend's allocation.
The driver checks the length and verifies whole sectors before slicing, and
FUSE borrows the slice for its reply. Contiguous tree blocks take the same path
before parsing and caching.

Other reads work differently:

- **Retries:** ordinary reads on either mount type can return a verified
  mirror's buffer after a retry.
- **Writer loads:** when loading the metadata graph or editing existing data,
  the writer compares all replicas and reads the first pair concurrently.
- **Assembled buffers:** cross-stripe reads, parity recovery and per-sector
  retries assemble a new buffer.
- **Compressed data:** needs a decoded allocation.

### Request priority

To mark work as low priority, wrap its future in
`priority::scope(Priority::Background, operation)` before spawning it. The hint
follows each poll across executor threads without changing their scheduling
class. Independently spawned futures need their own scopes.

`priority::current()` returns the active hint or samples the calling thread. To
carry the hint to a custom `ReadDevice` worker, use `priority::channel`.

Each host adapter picks up the caller's priority in its own way:

| Adapter | Source of the hint |
| --- | --- |
| FUSE | Samples the requesting Linux thread when available. |
| WinFsp | Captures the callback thread's priority before dispatch to Tokio. |
| FSKit | Passes the calling thread's QoS to device workers. |

Callback and originating process priorities can differ.

Inside the driver, queues order requests by live priority:

- Queued metadata loads inherit the highest priority of their active waiters,
  even through snapshot reference checks. Completion and cancellation withdraw
  the hint.
- Both admission to a free slot and dispatch to a worker use live priority,
  FIFO among ties.
- Each stage serves its oldest request after 15 bypasses.
- Running transfers are not preempted.

Workers then pass the hint to the OS:

| OS | Mechanism |
| --- | --- |
| Linux | Best-effort I/O priorities. |
| Windows | Relative thread priorities. |
| macOS | Can boost interactive work to user-initiated QoS. |

The queue honors hints even if the OS refuses them. Hints don't guarantee
deadlines.

### File transfers

`Positional` performs one transfer on a worker-owned buffer, or one durability
barrier. The caller handles alignment, short transfers and transaction order.

- **Linux:** each worker probes `io_uring` at startup, keeps one ring and
  waits for completion before releasing the buffer. Workers can submit
  concurrently. The worker selects ordinary positional I/O if the ring is
  unavailable, if resource pressure hits before submission or if an operation
  is definitively unsupported. **Never retry an ambiguous write or flush
  through another backend.**
- **Windows:** the handle depends on how you open the image or device.
  - A read-only image keeps a shared lock. Where possible, the backend reopens
    the same file for overlapped reads to avoid a shared cursor.
  - Read-only raw devices attempt unbuffered overlapped reads.
  - Requests own their buffers and events through completion.
  - Exclusive images use one overlapped handle for the byte-range lock,
    concurrent reads and ordered publication. `--direct-image` requests
    noncached transfers on that handle using the file's reported alignment.
  - Writable raw volumes use synchronous handles.
- **macOS:** files use native positional operations. FSKit callbacks and
  caller-supplied devices need no file descriptor.

## Opening a volume

Pick the entry point that matches what you have:

| Call | Input |
| --- | --- |
| `Volume::open` | Takes ownership of one `ReadDevice`. |
| `OpenOptions::open_devices` | Accepts a member set. |
| `Volume::open_image`, `OpenOptions::open_paths` | Open paths read-only. |

File metadata supplies regular file lengths. On Linux and Windows,
`btrfs-block-device` queries explicit block devices for capacity and alignment.
It doesn't enumerate devices or scan partitions.

### Path workers and buffers

All paths in one open share four workers and 12 queue slots.

- Workers round raw requests to logical sectors and align their buffers.
- They keep the handle and buffer until the system call returns, even after
  cancellation.
- A short raw transfer fails, and no bytes escape an incomplete read.
- After the last slice drops, the pool can reuse the allocation. It keeps up
  to 16 idle buffers of at most 1 MiB each, 4 MiB in total.

### What each layer validates

Each layer turns one input into a checked result:

| Layer | Input | Result |
| --- | --- | --- |
| Superblock selection | Physical copies on one device | Newest valid generation subject to feature and geometry checks. |
| `Members` | One selected superblock per path | Map by device ID with distinct member UUIDs and matching filesystem identity, generation, geometry and roots. |
| `ChunkMap` | System chunk array, then chunk tree | Disjoint logical ranges and bounded, non-overlapping physical stripes. Device items and bootstrap mappings must match the members. |
| `Tree` | Owner, root address, generation and level | Exact and predecessor lookups or ordered range visits. Borrowed payloads last only through the callback. |
| `Namespace` | Selected root and directory inode | Mount-local handles. Hard links share a handle; equal inode numbers in different trees do not. |
| `Data` | Checksum tree and block store | Verified logical ranges. A predecessor search finds the checksum run covering a sector. |

[`btrfs-diskformat`](https://github.com/GodTamIt/btrfs-diskformat) defines the
records, and the driver checks them in context. A valid tree block checksum
alone can't establish filesystem, owner or generation, so each child must also
match its parent's address, generation, level and first-key constraints.

## Verified block cache

`Store` keys immutable tree blocks by logical address, generation, level and
allocation class within one verified volume. Exact and predecessor lookups pin
packed leaf bytes rather than copying payloads, and eviction leaves live slices
valid.

When a block isn't cached yet:

- The load checks the checksum, header, key order and record boundaries.
- Concurrent requests share the load.
- A failure publishes nothing.
- Cancelling the loader lets another waiter retry.

### Checks on a cache hit

Even on a hit, each caller checks ownership, snapshot ancestry and parent key
bounds, because snapshots can share a parsed block but not its ownership proof.

For a deleted source, the current extent tree must prove the reference. A
separate cache keys successful proofs by physical identity, snapshot, parent
edge and fork generation, and it expires at commit.

### Cache size

`OpenOptions::cache_bytes` sets a target in on-disk node bytes. The default is
32 MiB, and zero bypasses the cache. Each entry holds parsed pointers or the
item table and packed payloads, without a second raw copy.

The target is not a hard limit:

- A walk pins at most one tree path, even if it exceeds the target.
- The target doesn't bound process memory. The chunk map, inode handles,
  decoded objects, listings and active I/O also consume space.

## Directory operations

### Lookups

`Volume::lookup` accepts `.` and `..`. A nested root's parent is its containing
directory, and the selected root is its own parent.

Lookup checks the name hash bucket against the inode or root reference and the
directory index, without case folding or Unicode normalization. Each nested
crossing checks both root references, even when it reuses ancestry resolved in
the same generation.

### Listings

`Volume::entries` returns owned entries in filename byte order, excluding `.`
and `..`. `Volume::inspect_directory` can also report failed children alongside
verified handles. Both require full agreement between the parent's name and
index records.

One tree walk visits inode headers and link records by sorted child ID,
skipping intervening branches by pointer bounds. Before registration, ordinary
and extended references must account for every alias and its exact index.

### Inode cache and identity

The generation-local cache holds one decoded header per 2 KiB of tree cache, up
to 16,384 entries. A complete scan of an inode's attribute keys can also prove
absence. Neither fact bypasses access checks. Handle reads share a lock, and no
guard spans device I/O.

Each window of file mappings records whether the inode is `NODATASUM`. Frames
decoded from such a file never enter the frame cache, because files with
checksums share it by disk address.

Pass `Volume::metadata` an `InodeId` from the same volume. Hard links share an
inode, but its number alone can't identify it across volumes. File extent
windows use the tree ID and inode number, not reusable host handles.

### FUSE handle lifetimes

FUSE entry replies include the on-disk inode creation generation.

- Read-only FUSE counts lookups across aliases and drops non-directory handles
  on the last `FORGET`.
- Closing a directory snapshot releases unreferenced listing entries.
- Directory identities stay live for parent traversal.
- Writable catalogs stay pinned independently of kernel lookup counts.

## Snapshots

Select a snapshot like any other subvolume. Its root item key can include a
nonzero creation transaction. The root must name its own tree, and an inherited
child can name a source tree only through the fork generation.

How the reader verifies a shared child depends on whether its source still
exists:

- **Live source:** for each live source, the UUID tree links to its root item.
  The reader records each fork generation by source ID and rejects repeated
  IDs.
- **Deleted source:** a shared child needs an allocation record with matching
  generation and level, and an inline or keyed reference to the snapshot or
  parent block. Skinny metadata and ordinary tree-block extent items both
  qualify. If the sharing can't be verified, the read fails.

Creating a snapshot copies the verified name graph and rekeys handles for the
new root.

- Only linked inodes contribute file records or allocation references.
- Nested subvolumes become empty directory stubs.
- A copied entry with neither root reference can't reach the original or a
  reused root.

## Access policy

By default, only the host's mount access rules apply, and no mount policy
protects an open device or raw image. Two options add checks:

- **`OpenOptions::act_as`** checks one declared UID, primary GID and
  supplementary groups. UID 0 gains no implicit capabilities. Windows also
  accepts an explicit [SID mapping](../crates/btrfs-winfsp/README.md). On
  writable mounts WinFsp projects permissions into security descriptors and
  FSKit checks one fixed identity under an adapter lock. FSKit rejects caller
  mapping when it can't identify the caller.
- **FUSE `--permissions`** delegates checks to Linux on read-only and writable
  mounts, using the caller's actual groups and capabilities. It requires
  `default_permissions` and POSIX ACL negotiation. `Mount::checked_acl`
  validates the ACL and mode in one generation before kernel use.

### How the explicit evaluator decides

The explicit evaluator prefers the access ACL over mode bits:

- Match owner, named user, matching groups, then other.
- Apply the mask to named users and matching groups.
- Denial never falls through to other.

Malformed ACLs fail. Without an ACL, the evaluator uses the matching mode
class.

| Operation | Required permission |
| --- | --- |
| `Volume::lookup` | Search. |
| `Volume::entries` | Read and search, because it returns usable handles. |
| Data and `user.*` reads | Read. |

### Stored attributes

`Volume::metadata` returns the stored UID, GID and mode, and `Volume::acl`
returns the original access or default ACL xattr. The default ACL controls
inheritance, not access.

Adapters can synthesize host attributes without altering storage. A Windows
DACL never becomes a Unix ACL.

## File reads

`Volume::read` clips requests at EOF. Holes and unwritten reservations need no
data I/O, and the leaf checksum covers inline bytes.

The first nonempty read validates extent order and total allocation, and keeps
the mappings for the request and up to a 1 MiB window.

- Each file can keep one recent window within a shared 2 MiB budget.
- A hit checks access but skips the inode and extent walks.
- A miss starts at the preceding extent and scans through the requested end.

`Volume::seek` streams the map without retaining matching runs. The first seek
validates the full map, and later searches can stop at the first match. Written
zeros count as data; unwritten reservations count as holes.

### Compression

Read every stored sector of a compressed extent, including padding. Both input
and decoded lengths are limited to 128 KiB, and slice offsets apply to decoded
bytes.

Readers can share verified frames with matching logical address, stored
length, codec and decoding bounds, even across different slices. The cache
charges whole frames up to 4 MiB. Frames and extent windows expire at
publication, and zero tree cache capacity disables both.

`Compression` decodes one complete stream into a caller-sized slice. To install
a backend per format, use `OpenOptions::compression`. The built-in `Codec`
backends use `zlib-rs`, `zenzstd` and `lzo`, and
`OpenOptions::open_transaction` uses the same decoders for the base image.

Decoding is strict:

- The driver validates byte counts, locates the first Zstandard frame before
  padding, limits its window to 128 KiB and splits Btrfs LZO records into
  LZO1X segments.
- Backends verify stream checksums and reject truncation.
- A decoding error never selects another codec.

For [compressed writes](TRANSACTIONS.md#compression), `Encoder` reuses zlib or
Zstandard state per file, or frames independent `rust-lzo1x` segments.
Compression must save a whole sector. Inode size and file offsets use decoded
bytes, while space, checksums and allocations cover sector-padded stored bytes.

### Checksums and stripes

An owned read can combine adjacent uncompressed items when one transfer and
checksum run cover contiguous logical addresses. Otherwise, the driver overlaps
up to two extents at a time.

For each stored extent, `Data` reads up to two 128 KiB ranges concurrently,
each covering whole sectors. Adjacent sectors in one checksum item can share a
request, but each must pass its own checksum. BLAKE2b-256 verification batches
up to 32 independent sectors at a time in stack buffers. After checking lengths and
neighboring runs, the driver pins up to 64 checksum items for the current
generation.

`Storage` checks allocation class and chunk bounds and splits striped reads at
stripe boundaries. Each profile then reads in its own way:

| Profile | Read behavior |
| --- | --- |
| RAID0 | Reads up to two stripe units concurrently. |
| RAID1 variants | Rotate the first device, and retry other copies on failure. |
| DUP | Retries other copies on failure. |
| RAID10 | Pairs adjacent mirrors. |
| RAID5 and RAID6 | Rotate data and parity by row. Both can reconstruct one bad stripe from P. For two bad stripes, RAID6 uses P and Q residuals to recover one requested unit, testing each candidate against its checksum. |

When a read fails:

- A failed multi-sector batch retries individual sectors.
- Reconstructed blocks undergo the same validation.
- Retries never change a device. Only a
  [scrub](TRANSACTIONS.md#scrub-and-repair) checks every direct copy and P/Q
  equation covering live metadata or checksummed data.

### Degraded reads

An explicit degraded open reads missing device records through surviving
SYSTEM stripes. This provisional walk can defer stripe identity checks, but
only for inaccessible devices. It verifies distinct IDs, UUIDs, geometry and
total size, discards the temporary store and repeats bootstrap with the
complete device index.

- Every mapping needs sufficient coverage before lookup.
- Missing devices get no lease. `Volume::attach_device` and `attach_path`
  can supply one later. They check the pinned generation, log and missing
  device record before installing it. The corresponding `Mount` methods read
  candidate superblocks without holding the generation lock, then wait for
  pinned readers to drain. Existing handles remain valid.
- Reads retry mirrors or reconstruct checksummed data.
- Writable opens, scrub and repair require all members.

## Offline transactions

A [`Transaction`](TRANSACTIONS.md) edits an image offline. It owns an immutable
base `Volume` and one exclusive lease per member, while regular-file readers
hold shared locks. This section follows a transaction from the checks it runs
on open, through staging, layout and placement, to publication and handoff to
the next generation.

The editor is stricter about superblocks than a reader:

- Superblock selection keeps the verified primary bytes and records agreement.
  A reader can use one valid copy.
- Before loading the bootstrap chunk tree, the editor requires all copies to
  verify and agree on the commit.

[Explicit log replay](TRANSACTIONS.md#tree-log-replay) requires a single member
and a log on the primary alone. It runs a full scrub of committed allocations
before verifying and adopting the logged data.

### Catalog and directory graph

`Catalog` checks every filesystem tree, including those unreachable from the
selected root. Each has its own namespace and inode numbers. Nested roots have
forward and backward root references; stubs have neither. Creating or removing
roots rewrites the UUID index alongside the root tree.

The staged directory graph must match both directory indexes, ordinary and
extended inode references, parent reachability, link counts and sizes. All
name indexes derive from this graph. A move validates both parents, the source
and the destination before changing an edge.

A retained regular file without names keeps its data, a zero-link inode and an
empty orphan item keyed by inode number until final release.

### Shared references

For shared metadata, distinguish physical parents from roots that reach the
block. Each physical parent contributes its outgoing references once, however
many roots use it. The writer verifies those edges before rebuilding shared
paths as private metadata. Snapshots share written data and reservations, and
deletion releases only the deleted tree's references.

For shared data, the writer reconstructs direct backreferences from file
extents, checks each keyed hash and merges keyed and inline references in
descending hash order.

- A reference identifies a tree, inode and file offset minus the slice offset
  in the decoded allocation, modulo 2⁶⁴.
- Splitting a mapping raises the count rather than adding a reference.
- All mappings must agree on stored and decoded lengths and codec.
- Converting a reservation in place can make a file item newer than its
  allocation.

### Staging and checksums

Each edited inode has a sorted set of disjoint replacement ranges.

- A write can split uncompressed mappings at sector boundaries. It expands to
  whole items for compressed streams and private reservations.
- Within a replacement, bytes not covered by a staged run read as zeros.
- Between replacements, reads and sparse seeks use the original mappings, and
  those bytes keep their checksums and allocation references.

Checksum runs share the verified leaf's packed bytes. Layout can compare
or split those slices without copying every digest into the commit plan.
Validation consumes each
allocation's range from a private index sharing the same bytes, under these
rules:

- Written slices need full coverage; compressed slices need the entire encoded
  frame.
- Unwritten sectors have no digests, even alongside written sectors in one
  allocation.
- Overlaps, missing checksums and unclaimed digests fail validation.

Only the last removal retires an allocation and its checksum runs, which
preserves neighboring digests. New sectors hash into one buffer per stored
allocation.

### Tree layout

Filesystem, checksum, quota and allocation trees retain leaves with identical
key and payload sequences. An internal node survives rebalancing if its entire
ordered child sequence survives, recursively up to but excluding the root.
Incoming pointers keep their generations, while changed paths and the root
move.

Skinny metadata also lets unchanged root-index branches survive. The planner
stamps root items that need address fixups with the new generation, and checks
that replacing fixed-width addresses preserves the planned children. Legacy
root indexes are repacked in full.

### Quota accounting

Full qgroups use one membership set per subvolume. The union across owners gets
referenced bytes, and the intersection gets exclusive bytes. The writer checks
these charges against committed quotas before editing. Final filesystem block
counts are known before packing allocation indexes, so limits can reject the
commit before I/O. Global indexes don't charge subvolumes.

Simple quotas charge the allocation's lifetime. The owner prefix doesn't
increase the data reference count: the editor separates it for backreference
validation, checks the owner and restores it before packing. Retained tree
blocks predating the enable generation remain exempt.

### Placement

`Catalog` compares live references with the extent, free-space, block group
and device indexes.

- `Allocation` reserves only previously free ranges.
- Aborting a reservation writes nothing.
- Retired blocks become reusable in a later generation.
- Outside parity groups, or with the default partial data writes, a private
  reservation can take its first write at the
  same file offset. The planner splits runs at reservation boundaries and never
  lends those sectors to another file. Old readers still see zeros.

Allocation indexes describe their own blocks. The planner reserves a candidate
layout from the original free pool, rebuilds the extent, group and free-space
trees, and checks block counts, retained leaf positions and addresses against
the plan. A leaf can describe its own retirement, and one more block can change
how many leaves an index needs, so choices can oscillate. The planner then stops
undoing them: a leaf it has replaced stays replaced, and an index that needs
fewer leaves than before gets some that are only partly full. Failure to
stabilize within the iteration budget aborts before writing.

A failed data or metadata reservation can trigger
[chunk growth](TRANSACTIONS.md#chunk-growth). The new usage counters and chunk
map use the same leases without changing the committed reader. The chunk tree
must fit in SYSTEM space covered by the bootstrap array. Recovery reconstructs
appends from the previous physical indexes and checks the new device and chunk
records.

### Parity rows and balance

`StripeWrites` groups non-overlapping RAID5/6 slices by logical row, and each
new row must fit the original free intervals unless it uses verified gaps.

- Unused sectors get zeros.
- P gets the XOR of the data lanes.
- Q uses recovery's GF(256) coefficients.

Physical rotation follows logical encoding. With [partial data writes](TRANSACTIONS.md#parity-writes)
enabled (the default), the planner also records sector ranges in occupied rows. After the
placement worker returns, the driver verifies the old sectors and parity,
then recomputes affected P/Q positions before submission. Failure during a
live parity update is indeterminate even before superblock publication.

[Data balance](TRANSACTIONS.md#data-balance) removes the selected group from
the reservation pool before placing any copies. It changes logical addresses
but preserves each allocation's reference keys. Recovery repeats placement
against the old free pool and compares names, file extent records and stored
checksums with the new generation, because a clean scrub alone can't show that
a relocation preserved each alias.

[Physical relocation](ADMIN.md#move-or-convert-a-group) keeps the logical
range fixed instead. It reserves fresh stripes outside all old device extents,
re-encodes live data and allocated metadata, and rebuilds the chunk tree.
Moving SYSTEM space also replaces the packed bootstrap array. Recovery derives
all destinations again from the previous map.

A shrink preserves the stripe order and moves only displaced lanes. The
planner reserves disjoint gaps largest stripe first. After planning, the
writer streams each old span into its new location, reads it back, then
writes the new tree blocks and publishes the roots. The old generation stays
readable throughout the move. For a single image, `resize-into` can repack
all stripes independently on the blank target.

[Removing a member](ADMIN.md#remove-a-device) uses the same lane copies, but
fills the emptiest eligible device first. Groups without a spare member are
restriped without the departing one. The final commit changes only the device
records. It publishes to the remaining members and then clears the superblocks
of the removed one. Recovery needs the removed member too: it replays each
step from the old map and requires every chunk and device record to match.

[Rebuilding](ADMIN.md#rebuild-a-missing-device) commits nothing. The driver
solves the row equations for the absent lanes and writes them at their
original offsets. A scrub then reads the set through an overlay of the
prospective superblocks, so an unverifiable image never claims membership.

### Planning

The device pool runs placement, compression and block encoding off the
caller's executor. Planning has no write target. Cancelling before submission
discards the result, even if a worker finishes. `Plan` owns every physical
destination and all encoded bytes before writes start.

### Write buffers

Regular data runs share immutable staged slices across stripe fragments and
mirrors, and only the final run needs sector padding.

- FUSE copies its borrowed request once before deferred dispatch.
- `Mount::write_owned` and its buffered counterparts can move that buffer
  through staging and publication for a full replacement window. A failed call
  leaves it to the mount, which can publish the batch and try again.
- Partial edits merge with verified old bytes. Whole sectors replace the old
  ones without a read.
- A write of whole sectors that touches no other pending range joins the edit
  directly, so its cost doesn't depend on how much of the file is pending.
- Inline encoding, padding growth and raw alignment can require another
  allocation.

Adjacent dirty pages and short appends can fill the final 128 KiB encoder run
without copying earlier runs, even if the host already extended EOF. The writer
can patch owned bytes in place only after proving full coverage of the patch.

### Publication

The planner sorts physical writes by member and offset and rejects overlaps. On
devices that accept coalescing, the worker combines adjacent ranges in one
aligned buffer, up to 1 MiB per transfer. FSKit also limits a transfer to one
cache policy. Superblocks always travel separately.

`CommitTarget` accepts positional writes and barriers, and `PublicationTarget`
routes them by the same device IDs as reads. The planner maps superblock
exclusions on every physical stripe back to logical space.

- One worker holds all leases through publication, even after cancellation.
- Every member flushes before the first superblock write.
- Each superblock copy retains its device item and gets a separate barrier.
  A batching mount leaves the backups' barrier to the next commit or
  `Mount::checkpoint`.

Superblock order depends on the commit:

| Commit | Order |
| --- | --- |
| Ordinary | Publish primaries first. |
| Add a device | Flush every copy on the blank device before publishing any original member. |
| Log replay | Write and flush the new secondary before replacing the only log-bearing primary, then update any remaining backup. |

[Mirror repair](TRANSACTIONS.md#interrupted-publication) can finish an
interrupted replay with a complete new secondary and an intact old primary.

### Generation handoff

For general mutations, the mount rechecks superblocks, the chunk tree, member
identities and old stripe mappings before promoting blocks from the pinned
predecessor. Only blocks reached again survive. A
[cached commit](#cached-commits) shares its predecessor's block cache instead.
Cache keys include the generation that wrote a block, so reused space can't
produce a stale hit.

For new metadata, the plan passes on the exact logical bytes written, up to the
cache target. The next generation checks checksum, identity, structure and
incoming edge before cache admission. This relies on complete writes and
barriers, not device readback.

- Temporary references expire before another edit.
- Failed commits, independent opens, scrub and recovery never use pending
  blocks.

### Cached commits

A cached commit can continue in memory on any selected tree with:

- skinny metadata
- implicit holes
- no quotas
- no retained orphans

Other subvolumes keep their verified trees, blocks and handles. A commit that
creates, removes or rewrites one of them loads everything again. That includes
the first commit after a snapshot, which gives shared metadata blocks one owner
each.

Data, attribute and namespace edits patch the changed inode, xattr, extent and
name records against verified leaves. The catalog keeps the edited name graph
and the set of edges that differ from the packed indexes, not the serialized
records. A patched leaf that ends up less than half full takes in its
neighbors. Subvolume edits, reflinks and log replay serialize every name and
compare all leaves instead. Debug builds check each patch against that
complete encoding.

Only durable publication transfers this state, the final free pool and
unchanged member bindings. The successor verifies paths against new roots. It
reads new nodes and reuses the leaves the editor already holds.

- Name edits add, move or retire the affected handles once the old generation's
  readers have drained. Other structural changes rebuild every registration.
- Changed files lose old extent validation, windows and tree pointers.
- Chunk growth, label, quota and subvolume changes require reassembly.
- On an extent-tree-v2 volume, handoff reloads the block-group routing and
  checks each active root by its exact tree ID and selector before reusing
  paths.

Allocation planning applies only the extents that changed to the committed
block group usage, free ranges and extent leaves. It starts from all extents
instead after chunk growth, with quotas, or if the disk holds the same facts in
another form, such as keyed references. If a patched layout runs out of tree
blocks, it also compares every item, which needs the fewest new ones.

Path checks still scale with metadata size, and so do free-space records with
fragmentation.

The new tree blocks of one commit go into a single gap if one is large enough,
so that each copy is one transfer. Storage often charges as much for a small
transfer as for a large one, and a sync waits for all of them.

## Writable mounts

`Mount` accepts a read-only `Volume`, exclusive paths or host `WriteDevice`
resources. A writable mount keeps one active transaction, and its asynchronous
writer lock orders placement, mutation, publication and generation handoff.

`Mount::check_write` and `Mount::check_append` distinguish ordinary writes from
appends at open. Mutation checks again under the lock, and for appends it
resolves EOF there.

> [!NOTE]
> `OpenOptions::act_as` is read-only. Writable adapters enforce their own
> policies outside the transaction API.

### Reading during writes

A reader pins one generation through its final await. For compound reads, use
`Mount::pin`, call `Volume` methods through the returned `ReadView` and drop it
before calling the mount again. Pinning synchronizes first.

- During ordinary commit flushes, readers can still use the old generation.
- Handoff drains them before the next transaction can reuse blocks.
- No later operation sees the old generation.

Acknowledging a [buffered write](TRANSACTIONS.md#mounted-writes) sets a pending
flag under the writer lock. Reads, seeks and metadata queries on edited files
use a shared transaction guard to see staged ranges and EOF, and only a
successful handoff clears the flag. A publication guard fences the mount on
failure, uncertain completion or cancellation during publication.

On a writable mount, lookups, directory scans and attribute queries can use the
verified catalog of the selected tree. What happens when publication holds the
transaction lock depends on the batch:

- With only file data pending, clean reads use the published volume instead of
  waiting.
- With names or attributes pending, readers wait. The catalog's answer is final
  for every handle in its tree, because the published volume can still resolve
  a removed name.

Nested trees and read-only mounts use the volume reader.

### Batching changes

`OpenOptions::batch_changes` lets `Mount` acknowledge a staged change before it
publishes. Policy lives in three places:

- **`Mount`** decides whether to defer each change, and retries one on a clean
  transaction if the open batch can't accept it.
- **`Transaction::can_defer`** proves that the batch still fits. It
  compares an upper bound on new blocks and data runs with the original free
  pool, because placement never adds to that pool. An edit that removes extents
  adds the index leaves that describe them, before it changes anything.
- **Adapters** own the deadline. Each one runs a `Flusher` thread that calls
  `Mount::checkpoint` under the adapter's own locks, and drops it before the
  final one, because cancelling a publication fences the mount.

### Handle lifetime

Reopen registers live handles, including hard links. To prevent stale handles
from aliasing new inodes, the mount retains the highest allocated inode number
and retired handle hashes. Retention and release are ordered against unlink,
replacement and subvolume removal. File and directory counts have a separate
lock, and only orphan close needs the transaction lock.

Reopen registers an orphan only while the mount holds an open reference. A
fresh mount hides abandoned orphans and retires them on the next mutation.

A directory that an adapter retains can't be removed or replaced. FSKit and
WinFsp retain open ones. FUSE doesn't, because Linux can send a removal before
the release of a handle that is already closed. Directory streams retain names
and types from one generation, not backing blocks. FUSE tracks cookies and
snapshots, not open counts.

### Device lifetime

`WriteDevice` extends `ReadDevice` with synchronous full writes and barriers on
a dedicated worker. The adapter owns resource lifetime, alignment, exclusivity
and host flush requirements. Raw file backends submit whole aligned transfers,
and the publication plan doesn't depend on the device API.

Continuous discard subtracts the old free intervals from the new ones after
publication, and the mount drains old readers first. A device worker retains
exclusive access through the final discard barrier even if the caller stops
waiting, so no subsequent write can overtake it.

## Host adapters

Adapters translate requests and completions, never disk records. Each one
handles its host's specifics:

| Adapter | Host-specific responsibilities |
| --- | --- |
| [FSKit](../crates/btrfs-fskit/README.md) | Retain a block resource or read-only emulated image URL, translate C callbacks and preserve `FSItem` identity. |
| [WinFsp](../crates/btrfs-winfsp/README.md) | Resolve UTF-16 paths, track per-handle directory markers and return Windows attributes and status codes. |
| [FUSE](../crates/btrfs-fuse/README.md) | Map the root to FUSE node 1, preserve filename bytes and translate errors to `errno`. |

FUSE and WinFsp defer requests to one Tokio runtime per mount. The FSKit C
interface instead waits on the calling thread.

- Two workers own queued read buffers and can overlap direct reads.
- The publication worker lends write buffers to Swift.
- Writes and barriers take exclusive resource access.
- The device context lives through the last worker callback.

### Degraded writes

A writable open with members missing reads their device records from the chunk
tree and holds leases on the survivors only. The planner places blocks as usual
and then drops transfers to absent members, because the remaining lanes of each
row or mirror can always rebuild them. Superblocks and barriers go to the
survivors.

Agreement checks compare the attached copies. A lane that no survivor holds is
solved from parity and must match its checksum. Partial parity updates are off,
because they need every old lane of a row. The absent member's record and
counters stay unchanged, so a rebuild can recreate it at the current
generation.

### Control channel

`btrfs-admin --mount` sends its arguments to the process that serves the mount.
Three layers split the work:

- **`btrfs_driver::control`** parses each command once and stages it on a
  `Transaction`. Offline edits commit that transaction themselves.
  `Mount::command` stages and publishes under the writer lock, so a
  `--confirm-id` guard and the change see the same tree. It refuses commands
  with two staged steps, because a mount can't roll back the first one.
- **`btrfs-control`** moves one bounded request and reply per connection. It
  doesn't interpret them. The operating system decides who can connect: a
  directory with mode 0700 on Unix, or the pipe's default access list on
  Windows. The driver checks no credentials for these commands.
- **Host adapters** start the server and add their own locking. WinFsp holds
  its mutation lock for each command. Both adapters stop the server before the
  final flush, which waits for the current command.

Requests run one at a time. The endpoint's name is a hash of the mount point,
so both ends must resolve the same path.

## Interface invariants

Hold to these rules when you add or change an interface:

- **Capabilities:** pass only the ones required. A tree reader needs verified
  blocks, not a writable device or host runtime.
- **Caching:** require the same identity, generation and checksum checks on
  cache hits and device reads, because an address alone can't identify a
  block. Specify pin lifetimes, invalidation and ownership of dirty data.
- **Space:** distinguish reserved, allocated and reusable space, and specify
  what aborting a reservation does.
- **Durability:** separate visibility from durability. Write completion doesn't
  imply persistence, and a failed flush doesn't establish rollback.

See the [feature table](FEATURES.md) for supported operations and
[conformance tests](VALIDATION.md) for Rust API and native mount checks.
