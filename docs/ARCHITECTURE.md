# Driver interfaces

`Volume` exposes one committed generation rooted at a selected subvolume.
It owns the members, namespace and verified block cache. Keep each member
stable until the volume is dropped.

## Address spaces

| Address | Origin | Interface |
| --- | --- | --- |
| Physical byte offset | Start of one device | `ReadDevice::read_exact_at` |
| Logical byte address | Btrfs logical address space | `Storage::read` |
| File offset | Start of a regular file | `Volume::read` |

`SuperblockLocation::candidates` returns physical offsets where a copy fits
on the device. It neither reads nor validates the contents.

`ReadDevice` supplies the device length and exact positional reads. Concurrent
reads must not interfere. A short read fails even if a prefix is available.

## Asynchronous I/O

`Volume::open`, `Volume::open_image` and `Volume::read` return `Send` futures
for `Send` arguments. The caller supplies the executor. Superblock selection,
tree traversal and extent reads await transfers. Parsing, address translation
and checksum verification run synchronously.

Volume properties and the selected root are resident. Lookups, listings,
inode reads, link targets and extended attributes can require I/O. Dropping a
read future ends access to the caller's buffer, though submitted I/O can still
complete. Discard the buffer contents on error or cancellation. Cancelling an
open never exposes a partial volume.

### Owned reads

`Volume::read_bytes` and `Mount::read_bytes` return immutable bytes that can
outlive the generation without pinning a device or borrowing a mutable mapping.
For a contiguous physical range in one checksum run and a 1 MiB window,
`ReadDevice::read_bytes_at` transfers the file backend's allocation. The driver
checks the length and verifies whole sectors before slicing. FUSE borrows the
slice for its reply. Contiguous tree blocks take the same path before parsing
and caching.

Ordinary reads on either mount type can return a verified mirror's buffer
after retry. When loading the metadata graph or editing existing data, the
writer compares all replicas and reads the first pair concurrently. Cross-stripe
reads, parity recovery and per-sector retries assemble a new buffer. Compressed
data needs a decoded allocation.

### Request priority

Wrap a future in `priority::scope(Priority::Background, operation)` before
spawning it. The hint follows each poll across executor threads without
changing their scheduling class. Independently spawned futures need their
own scopes. `priority::current()` returns the active hint or samples the
calling thread. Use `priority::channel` to carry it to a custom `ReadDevice`
worker.

FUSE samples the requesting Linux thread when available. WinFsp captures the
callback thread's priority before dispatch to Tokio. FSKit passes the calling
thread's QoS to device workers. Callback and originating process priorities
can differ.

Queued metadata loads inherit the highest priority of active waiters, even
through snapshot reference checks. Completion and cancellation withdraw the
hint. Both admission to a free slot and dispatch to a worker use live priority,
FIFO among ties. Each stage serves its oldest request after 15 bypasses.
Running transfers are not preempted.

Linux workers use best-effort I/O priorities, Windows uses relative thread
priorities and macOS can boost interactive work to user-initiated QoS. The
queue honors hints even if the OS refuses them. Hints do not guarantee deadlines.

### File transfers

`Positional` performs one transfer on a worker-owned buffer or one durability
barrier. The caller handles alignment, short transfers and transaction order.

- **Linux:** each worker probes `io_uring` at startup, retains one ring and
  waits for completion before releasing the buffer. Workers can submit
  concurrently. An unavailable ring, resource pressure before submission or
  a definitively unsupported operation selects ordinary positional I/O. Never
  retry an ambiguous write or flush through another backend.
- **Windows:** a read-only image retains a shared lock. Where possible, the
  backend reopens the same file for overlapped reads to avoid a shared cursor.
  Read-only raw devices attempt unbuffered overlapped reads. Requests own their
  buffers and events through completion. Exclusive images use one overlapped
  handle for the byte-range lock, concurrent reads and ordered publication.
  `--direct-image` requests noncached transfers on that handle using the
  file's reported alignment. Writable raw volumes use synchronous handles.
- **macOS:** files use native positional operations. FSKit callbacks and
  caller-supplied devices need no file descriptor.

## Opening a volume

`Volume::open` takes ownership of one `ReadDevice`. `OpenOptions::open_devices`
accepts a member set. `Volume::open_image` and `OpenOptions::open_paths` open
paths read-only. File metadata supplies regular file lengths. On Linux and
Windows, `btrfs-block-device` queries explicit block devices for capacity and
alignment. It does not enumerate devices or scan partitions.

All paths in one open share four workers and 12 queue slots. Workers round
raw requests to logical sectors and align their buffers. They keep the handle
and buffer until the system call returns, even after cancellation. A short raw
transfer fails. No bytes escape an incomplete read. After the last slice drops,
the pool can reuse the allocation. It keeps up to 16 idle buffers of at most
1 MiB each, 4 MiB in total.

| Layer | Input | Result |
| --- | --- | --- |
| Superblock selection | Physical copies on one device | Newest valid generation subject to feature and geometry checks. |
| `Members` | One selected superblock per path | Map by device ID with distinct member UUIDs and matching filesystem identity, generation, geometry and roots. |
| `ChunkMap` | System chunk array, then chunk tree | Disjoint logical ranges and bounded, non-overlapping physical stripes. Device items and bootstrap mappings must match the members. |
| `Tree` | Owner, root address, generation and level | Exact and predecessor lookups or ordered range visits. Borrowed payloads last only through the callback. |
| `Namespace` | Selected root and directory inode | Mount-local handles. Hard links share a handle; equal inode numbers in different trees do not. |
| `Data` | Checksum tree and block store | Verified logical ranges. A predecessor search finds the checksum run covering a sector. |

[`btrfs-diskformat`](https://github.com/GodTamIt/btrfs-diskformat) defines
records. The driver checks them in context. A valid tree block checksum alone
cannot establish filesystem, owner or generation. Each child must also match
its parent's address, generation, level and first-key constraints.

## Verified block cache

`Store` keys immutable tree blocks by logical address, generation, level and
allocation class within one verified volume. A load checks the checksum,
header, key order and record boundaries. Concurrent requests share the load.
Failure publishes nothing. Cancelling the loader lets another waiter retry.
Exact and predecessor lookups pin packed leaf bytes rather than copying
payloads. Eviction leaves live slices valid.

Even on a hit, each caller checks ownership, snapshot ancestry and parent key
bounds. Snapshots can share a parsed block but not its ownership proof. For a
deleted source, the current extent tree must prove the reference. A separate
cache keys successful proofs by physical identity, snapshot, parent edge and
fork generation. It expires at commit.

`OpenOptions::cache_bytes` sets a target in on-disk node bytes (default 32 MiB,
zero to bypass). Each entry holds parsed pointers or the item table and packed
payloads, without a second raw copy. A walk pins at most one tree path, even
if it exceeds the target. The target does not bound process memory: the chunk
map, inode handles, decoded objects, listings and active I/O also consume space.

## Directory operations

`Volume::lookup` accepts `.` and `..`. A nested root's parent is its containing
directory. The selected root is its own parent. Lookup checks the name hash
bucket against the inode or root reference and directory index, without case
folding or Unicode normalization. Each nested crossing checks both root
references, even when reusing ancestry resolved in the same generation.

`Volume::entries` returns owned entries in filename byte order, excluding
`.` and `..`. `Volume::inspect_directory` can report failed children alongside
verified handles. Both require full agreement between parent name and index
records. One tree walk visits inode headers and link records by sorted child
ID, skipping intervening branches by pointer bounds. Ordinary and extended
references must account for every alias and its exact index before registration.

The generation-local cache holds one decoded header per 2 KiB of tree cache,
up to 16,384 entries. A complete scan of an inode's attribute keys can also
prove absence. Neither fact bypasses access checks or the `NODATASUM` read
restriction. Handle reads share a lock; no guard spans device I/O.

Pass `Volume::metadata` an `InodeId` from the same volume. Hard links share
an inode, but its number alone cannot identify it across volumes. File extent
windows use the tree ID and inode number, not reusable host handles.

FUSE entry replies include the on-disk inode creation generation. Read-only
FUSE counts lookups across aliases and drops non-directory handles on the last
`FORGET`. Closing a directory snapshot releases unreferenced listing entries.
Directory identities stay live for parent traversal. Writable catalogs remain
pinned independently of kernel lookup counts.

## Snapshots

Select a snapshot like any subvolume. Its root item key can include a nonzero
creation transaction. The root must name its own tree. An inherited child can
name a source tree only through the fork generation.

- For each live source, the UUID tree links to its root item. The reader
  records each fork generation by source ID and rejects repeated IDs.
- For a deleted source, a shared child needs an allocation record with matching
  generation and level and an inline or keyed reference to the snapshot or
  parent block. Skinny metadata and ordinary tree-block extent items both
  qualify. Unverifiable sharing fails the read.

A new snapshot copies the verified name graph and rekeys handles for the new
root. Only linked inodes contribute file records or allocation references.
Nested subvolumes become empty directory stubs. A copied entry with neither
root reference cannot reach the original or a reused root.

## Access policy

`Volume::metadata` returns stored UID, GID and mode. `Volume::acl` returns the
original access or default ACL xattr. The default ACL controls inheritance,
not access. Adapters can synthesize host attributes without altering storage.
A Windows DACL never becomes a Unix ACL.

By default, only host mount access rules apply. No mount policy protects an
open device or raw image.

- `OpenOptions::act_as` checks one declared UID, primary GID and supplementary
  groups. UID 0 gains no implicit capabilities. Windows also accepts an
  explicit [SID mapping](../crates/btrfs-winfsp/README.md). FSKit rejects
  mapping when it cannot identify the caller.
- FUSE `--permissions` delegates checks to Linux on read-only and writable
  mounts, using the caller's actual groups and capabilities. It requires
  `default_permissions` and POSIX ACL negotiation. `Mount::checked_acl`
  validates the ACL and mode in one generation before kernel use.

The explicit evaluator prefers the access ACL over mode bits. Match owner,
named user, matching groups, then other. Apply the mask to named users and
matching groups. Denial never falls through to other. Malformed ACLs fail;
without an ACL, use the matching mode class. `Volume::lookup` requires search,
`Volume::entries` requires read and search because it returns usable handles,
and data and `user.*` reads require read permission.

## File reads

`Volume::read` clips requests at EOF. The first nonempty read validates extent
order and total allocation, retaining mappings for the request and up to a
1 MiB window. Each file can keep one recent window within a shared 2 MiB
budget. A hit checks access but skips inode and extent walks. A miss starts
at the preceding extent and scans through the requested end. The leaf checksum
covers inline bytes. Holes and unwritten reservations need no data I/O.

`Volume::seek` streams the map without retaining matching runs. The first seek
validates the full map. Later searches can stop at the first match. Written
zeros count as data; unwritten reservations count as holes.

### Compression

Read every stored sector of a compressed extent, including padding. Both input
and decoded lengths are limited to 128 KiB. Slice offsets apply to decoded
bytes. Readers can share verified frames with matching logical address, stored
length, codec and decoding bounds, even across different slices. The cache
charges whole frames up to 4 MiB. Frames and extent windows expire at publication;
zero tree cache capacity disables both.

`Compression` decodes one complete stream into a caller-sized slice. Install a
backend per format with `OpenOptions::compression`. Built-in `Codec` backends
use `zlib-rs`, `zenzstd` and `lzo`. `OpenOptions::open_transaction` uses the
same decoders for the base image.

The driver validates byte counts, locates the first Zstandard frame before
padding, limits its window to 128 KiB and splits Btrfs LZO records into LZO1X
segments. Backends verify stream checksums and reject truncation. A decoding
error never selects another codec.

For [compressed writes](TRANSACTIONS.md#compression), `Encoder` reuses zlib or
Zstandard state per file or frames independent `rust-lzo1x` segments. Compression
must save a whole sector. Inode size and file offsets use decoded bytes. Space,
checksums and allocations cover sector-padded stored bytes.

### Checksums and stripes

An owned read can combine adjacent uncompressed items when one transfer and
checksum run cover contiguous logical addresses. Otherwise the driver overlaps
up to two extents at a time. For each stored extent, `Data` reads up to two
128 KiB ranges concurrently, each covering whole sectors. Adjacent sectors in
one checksum item can share a request, but each must pass its own checksum.
After checking lengths and neighboring runs, the driver pins up to 64 checksum
items for the current generation.

`Storage` checks allocation class and chunk bounds and splits striped reads
at stripe boundaries.

- RAID0 reads up to two stripe units concurrently. RAID1 variants rotate the
  first device. DUP and RAID1 variants retry other copies on failure. RAID10
  pairs adjacent mirrors.
- RAID5 and RAID6 rotate data and parity by row. Both can reconstruct one bad
  stripe from P. For two bad stripes RAID6 uses P and Q residuals to recover
  one requested unit, testing each candidate against its checksum.

A failed multi-sector batch retries individual sectors. Reconstructed blocks
undergo the same validation. Retries never change a device. Only a
[scrub](TRANSACTIONS.md#scrub-and-repair) checks every direct copy and P/Q
equation covering live metadata or checksummed data.

### Degraded reads

An explicit degraded open reads missing device records through surviving
SYSTEM stripes. This provisional walk can defer stripe identity checks only
for inaccessible devices. It verifies distinct IDs, UUIDs, geometry and total
size, discards the temporary store and repeats bootstrap with the complete
device index. Every mapping needs sufficient coverage before lookup. Missing
devices get no lease. Reads retry mirrors or reconstruct checksummed data.
Writable opens, scrub and repair require all members.

## Offline transactions

A [`Transaction`](TRANSACTIONS.md) owns an immutable base `Volume` and one
exclusive lease per member. Regular-file readers hold shared locks. Superblock
selection retains verified primary bytes and records agreement. A reader can
use one valid copy. Before loading the bootstrap chunk tree, the editor requires
all copies to verify and agree on the commit. [Explicit log replay](TRANSACTIONS.md#tree-log-replay)
requires a single member and a log on the primary alone. It runs a full scrub
of committed allocations before verifying and adopting the logged data.

### Catalog and references

`Catalog` checks every filesystem tree, including those unreachable from the
selected root. Each has its own namespace and inode numbers. Nested roots
have forward and backward root references; stubs have neither. Creating or
removing roots rewrites the UUID index alongside the root tree.

The staged directory graph must match both directory indexes, ordinary and
extended inode references, parent reachability, link counts and sizes. A move
validates both parents, source and destination before changing an edge. All name
indexes derive from this graph. A retained regular file without names keeps
its data, a zero-link inode and an empty orphan item keyed by inode number
until final release.

For shared metadata, distinguish physical parents from roots that reach the
block. Each physical parent contributes its outgoing references once, however
many roots use it. The writer verifies those edges before rebuilding shared
paths as private metadata. Snapshots share written data and reservations.
Deletion releases only the deleted tree's references.

For shared data, the writer reconstructs direct backreferences from file extents,
checks each keyed hash and merges keyed and inline references in descending
hash order. A reference identifies a tree, inode and file offset minus the
slice offset in the decoded allocation, modulo 2⁶⁴. Splitting a mapping raises
the count rather than adding a reference. All mappings must agree on stored
and decoded lengths and codec. Converting a reservation in place can make a
file item newer than its allocation.

### Staging and checksums

Each edited inode has a sorted set of disjoint replacement ranges. A write
can split uncompressed mappings at sector boundaries. It expands to whole
items for compressed streams and private reservations. Within a replacement,
bytes not covered by a staged run read as zeros. Between replacements, reads
and sparse seeks use the original mappings. Those bytes keep their checksums
and allocation references.

Checksums stay packed by logical address. Validation consumes each allocation's
range from a private index sharing the same bytes. Written slices need full
coverage; compressed slices need the entire encoded frame. Unwritten sectors
have no digests, even alongside written sectors in one allocation. Overlaps,
missing checksums and unclaimed digests fail validation. Only the last removal
retires an allocation and its checksum runs, preserving neighboring digests.
New sectors hash into one buffer per stored allocation.

### Tree layout and accounting

Filesystem, checksum, quota and allocation trees retain leaves with identical
key and payload sequences. An internal node survives rebalancing if its entire
ordered child sequence survives, recursively up to but excluding the root.
Incoming pointers keep their generations. Changed paths and the root move.

Skinny metadata also allows unchanged root-index branches to survive. The
planner stamps root items needing address fixups with the new generation and
checks that replacing fixed-width addresses preserves the planned children.
Legacy root indexes are repacked in full.

Full qgroups use one membership set per subvolume. The union across owners
gets referenced bytes; the intersection gets exclusive bytes. The writer checks
these charges against committed quotas before editing. Final filesystem block
counts are known before packing allocation indexes, so limits can reject the
commit before I/O. Global indexes do not charge subvolumes.

Simple quotas charge the allocation's lifetime. The owner prefix does not
increase the data reference count. The editor separates it for backreference
validation, checks the owner and restores it before packing. Retained tree
blocks predating the enable generation remain exempt.

### Placement

`Catalog` compares live references with extent, free-space, block group and
device indexes. `Allocation` reserves only previously free ranges. Aborting a
reservation writes nothing. Retired blocks become reusable in a later generation.
Outside parity groups a private reservation can take its first write at the
same file offset. The planner splits runs at reservation boundaries and never
lends those sectors to another file. Old readers still see zeros.

Allocation indexes describe their own blocks. The planner reserves a candidate
layout from the original free pool, rebuilds extent, group and free-space trees
and checks block counts, retained leaf positions and addresses against the plan.
A leaf can describe its own retirement. If choices oscillate, the planner
repacks the indexes from scratch. Failure to stabilize within the iteration
budget aborts before writing.

A failed data or metadata reservation can trigger [chunk growth](TRANSACTIONS.md#chunk-growth).
The new usage counters and chunk map use the same leases without changing the
committed reader. The chunk tree must fit in SYSTEM space covered by the
bootstrap array. Recovery reconstructs appends from the previous physical
indexes and checks the new device and chunk records.

`StripeWrites` groups non-overlapping RAID5/6 slices by logical row. Each row
must fit the original free intervals. Unused sectors get zeros, P gets the XOR
of data lanes and Q uses recovery's GF(256) coefficients. Physical rotation
follows logical encoding. No live parity row needs a read-modify-write cycle.

[Data balance](TRANSACTIONS.md#data-balance) removes the selected group
from the reservation pool before placing any copies. It changes logical
addresses but preserves each allocation's reference keys. Recovery repeats
placement against the old free pool and compares names, file extent records
and stored checksums with the new generation. A clean scrub alone cannot
show that a relocation preserved each alias.

### Planning and publication

The device pool runs placement, compression and block encoding off the caller's
executor. Planning has no write target. Cancelling before submission discards
the result even if a worker finishes. `Plan` owns every physical destination
and all encoded bytes before writes start.

Regular data runs share immutable staged slices across stripe fragments and
mirrors. Only the final run needs sector padding. FUSE copies its borrowed
request once before deferred dispatch. `Mount::write_owned` can move that
buffer through staging and publication for a full replacement window. Partial
edits merge with verified old bytes. Inline encoding, padding growth and raw
alignment can require another allocation.

Adjacent dirty pages and short appends can fill the final 128 KiB encoder run
without copying earlier runs, even if the host already extended EOF. The writer
can patch owned bytes in place only after proving full coverage of the patch.

The planner sorts physical writes by member and offset and rejects overlaps.
On devices that accept coalescing, the worker combines adjacent ranges in
one aligned buffer, up to 1 MiB per transfer. FSKit also limits a transfer to
one cache policy. Superblocks always travel separately.

`CommitTarget` accepts positional writes and barriers. `PublicationTarget`
routes them by the same device IDs as reads. The planner maps superblock
exclusions on every physical stripe back to logical space. One worker holds
all leases through publication, even after cancellation. Every member flushes
before the first superblock write. Each copy retains its device item and gets
a separate barrier.

Ordinary commits publish primaries first. Replay writes and flushes the new
secondary before replacing the only log-bearing primary, then updates any
remaining backup. [Mirror repair](TRANSACTIONS.md#interrupted-publication)
can finish an interrupted replay with a complete new secondary and an intact
old primary.

### Generation handoff

For general mutations the mount rechecks superblocks, the chunk tree, member
identities and old stripe mappings before promoting blocks from the pinned
predecessor. Only blocks reached again survive. For new metadata the plan
passes on the exact logical bytes written, up to the cache target. The next
generation checks checksum, identity, structure and incoming edge before cache
admission. This relies on complete writes and barriers, not device readback.
Temporary references expire before another edit. Failed commits, independent
opens, scrub and recovery never use pending blocks.

A cached commit can continue in memory on a single top-level tree with skinny
metadata, implicit holes, no quotas and no retained orphans. Data and attribute
edits patch inode, xattr and extent ranges against verified leaves without
regenerating names. Namespace edits serialize three name indexes, compare
borrowed ranges with the original leaves and repack changed spans. The catalog
keeps the edited graph, not the serialized name records.

Only durable publication transfers this state, the final free pool and unchanged
member bindings. The successor verifies paths against new roots. Structural
changes rebuild handle registrations from the graph; other edits rebind lazily.
Changed files lose old extent validation, windows and tree pointers. Chunk
growth, label, quota and subvolume changes require reassembly. On an
extent-tree-v2 volume, handoff reloads the block-group routing and checks
each active root by its exact tree ID and selector before reusing paths.
Name encoding, allocation planning and path checks still scale with metadata size.

## Writable mounts

`Mount` accepts a read-only `Volume`, exclusive paths or host `WriteDevice`
resources. A writable mount keeps one active transaction. Its asynchronous
writer lock orders placement, mutation, publication and generation handoff.
`Mount::check_write` and `Mount::check_append` distinguish ordinary writes
from appends at open. Mutation checks again under the lock and resolves EOF
there for appends.

A reader pins one generation through its final await. For compound reads,
use `Mount::pin`, call `Volume` methods through the returned `ReadView` and
drop it before calling the mount again. Pinning synchronizes first. During
ordinary commit flushes, readers can still use the old generation. Handoff
drains them before the next transaction can reuse blocks. No later operation
sees the old generation.

Acknowledging a [buffered write](TRANSACTIONS.md#mounted-writes) sets a pending
flag under the writer lock. Reads, seeks and metadata queries on edited files
use a shared transaction guard to see staged ranges and EOF. Only successful
handoff clears the flag. A publication guard fences the mount on failure,
uncertain completion or cancellation during publication.

A data batch cannot change names or user attributes. On a writable mount,
lookups, directory scans and attribute queries can use the verified catalog
of the selected tree. If publication holds the transaction lock, clean reads
use the published volume instead of waiting. Nested trees and read-only
mounts use the volume reader. A fixed credential policy never admits a
writable mount.

### Handle lifetime

Reopen registers live handles, including hard links. The mount retains the
highest allocated inode number and retired handle hashes to prevent stale
handles from aliasing new inodes. Retention and release are ordered against
unlink, replacement and subvolume removal. File and directory counts have a
separate lock. Only orphan close needs the transaction lock.

Reopen registers an orphan only while the mount holds an open reference. A
fresh mount hides abandoned orphans and retires them on the next mutation.
Open directories cannot be removed or replaced. Directory streams retain
names and types from one generation, not backing blocks. FUSE tracks cookies
and snapshots, not open counts.

### Device lifetime

`WriteDevice` extends `ReadDevice` with synchronous full writes and barriers
on a dedicated worker. The adapter owns resource lifetime, alignment,
exclusivity and host flush requirements. Raw file backends submit whole
aligned transfers. The publication plan does not depend on the device API.

Continuous discard subtracts the old free intervals from the new ones after
publication. The mount drains old readers first. A device worker retains
exclusive access through the final discard barrier even if the caller stops
waiting, so no subsequent write can overtake it.

## Host adapters

| Adapter | Host-specific responsibilities |
| --- | --- |
| [FSKit](../crates/btrfs-fskit/README.md) | Retain one `FSBlockDeviceResource`, translate C callbacks and preserve `FSItem` identity. |
| [WinFsp](../crates/btrfs-winfsp/README.md) | Resolve UTF-16 paths, track per-handle directory markers and return Windows attributes and status codes. |
| [FUSE](../crates/btrfs-fuse/README.md) | Map the root to FUSE node 1, preserve filename bytes and translate errors to `errno`. |

Adapters translate requests and completions, never disk records. FUSE and
WinFsp defer requests to one Tokio runtime per mount. The FSKit C interface
waits on the calling thread. Two workers own queued read buffers and can
overlap direct reads. The publication worker lends write buffers to Swift.
Writes and barriers take exclusive resource access. The device context lives
through the last worker callback.

## Interface invariants

- Pass only required capabilities. A tree reader needs verified blocks, not a
  writable device or host runtime.
- Require the same identity, generation and checksum checks on cache hits and
  device reads. An address alone cannot identify a block. Specify pin lifetimes,
  invalidation and ownership of dirty data.
- Distinguish reserved, allocated and reusable space. Specify what aborting a
  reservation does.
- Separate visibility from durability. Write completion does not imply
  persistence. A failed flush does not establish rollback.

See the [feature table](../README.md#btrfs-feature-status) for supported
operations and [conformance tests](VALIDATION.md) for Rust API and native
mount checks.
