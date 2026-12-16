# Driver interfaces

`Volume` represents one committed generation rooted at a selected subvolume.
It owns the member set, the namespace, and the verified block cache. Every
member must provide a stable view until the volume is dropped.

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
tree traversal, and extent reads await device transfers. Parsing,
address translation, and checksum verification run synchronously. Directory
lookup, enumeration, inode reads, link targets, and extended attributes can
all require device I/O. Volume properties and the selected root are resident.

`Volume::read_bytes` and `Mount::read_bytes` return an immutable owned range.
For a contiguous physical range and checksum run within a 1 MiB window,
the file backend transfers its allocation through `ReadDevice::read_bytes_at`.
The driver checks the returned length and verifies full sectors before slicing
out the requested bytes. FUSE lends this buffer to the reply. Ordinary reads on both read-only and writable mounts can return a verified
mirror's buffer after retry. The editor still compares all replicas when
loading the metadata graph or incorporating old file data into a change,
reading the first pair concurrently. Contiguous tree blocks use
the same path before parsing and caching. Cross-stripe reads, parity recovery
and sector-by-sector retries still assemble a new buffer. Compressed data
requires a decoded allocation. Returned bytes outlive the generation and do
not pin the device or borrow a mutable mapping.

Dropping a read future ends access to its output buffer. A submitted device
operation may still complete. The caller must discard the buffer contents on
cancellation or error. A cancelled open does not publish a partial volume.

### Request priority

Use `priority::scope(Priority::Background, operation)` to tag a future before
spawning it. `priority::current()` returns the active hint, or samples the
calling thread when no hint is set. A scope follows each poll across executor
threads. It never changes the executor thread's scheduling class. Independent
spawned futures need their own scope.

FUSE samples the requesting Linux thread when available. WinFsp captures the
callback thread's priority before handing work to Tokio. FSKit supplies the
calling thread's QoS to its device workers. Callback priority need not
match the originating process. A custom `ReadDevice` can use `priority::channel`
to preserve the scheduling hint across a worker handoff.

A queued metadata load inherits the highest priority of its active waiters,
including through snapshot reference checks. Completion and cancellation
withdraw donations. Waiting submitters compete for a free slot by live priority.
Workers select admitted jobs by the same rule. Both stages serve equal priorities
in arrival order and the oldest after 15 bypasses. A running transfer is not
preempted. Linux workers use best-effort I/O priorities, Windows uses relative
thread priorities, and macOS can boost interactive work to user-initiated QoS.
These are hints, not deadlines or real-time guarantees. If the OS refuses a
hint the queue still honors it.

### File transfers

The `Positional` interface performs one transfer on a worker-owned buffer or
one durability barrier. The caller handles alignment, short transfers and
transaction ordering. Linux workers probe `io_uring` once at startup. Each
worker retains one ring and waits for its completion before releasing the
buffer. Different workers can submit concurrently. An unavailable ring,
resource pressure before submission, or a definitively unsupported operation
selects ordinary positional I/O. An ambiguous write or flush failure is not
replayed through a different backend.
Windows retains a shared lock on each read-only image. When possible it
reopens that same file for overlapped reads so workers do not share a
synchronous cursor. Each request holds its buffer and completion event until
completion. Read-only raw devices also attempt overlapped reads without
buffering. Exclusive regular images use the same overlapped handle for the
byte-range lock, concurrent reads and ordered publication. Writable raw
volumes keep synchronous handles. macOS uses native positional file operations. FSKit block callbacks
and caller-provided devices do not require a file descriptor.

## Opening a volume

`Volume::open` takes ownership of a `ReadDevice`. `OpenOptions::open_devices`
accepts a complete set. `Volume::open_image` and `OpenOptions::open_paths`
open members read-only. Regular files supply a length through file metadata.
On Linux and Windows `btrfs-block-device` queries explicit block devices for
capacity and alignment. No device enumeration or partition scan takes place.

All paths in one open share four positional I/O workers and 12 queue slots.
Workers round raw requests to logical sectors and align their own buffers.
Each pool retains up to 16 idle read allocations of at most 1 MiB each,
with a 4 MiB aggregate limit.
They are reusable only after the last slice is dropped. A worker fills the
entire transfer before exposing any bytes; an incomplete read exposes none.
The worker owns the handle and buffer until the system call returns, even if
the caller drops the future. A short raw transfer fails the request.

| Layer | Input | Result |
| --- | --- | --- |
| Superblock selection | Physical copies on the device | The newest valid generation, subject to feature and geometry checks. |
| `Members` | One selected superblock per path | A complete map keyed by device ID, with distinct member UUIDs and matching filesystem identity, generation, geometry, and roots. |
| `ChunkMap` | System chunk array, then the chunk tree | Disjoint logical ranges with bounded, non-overlapping physical stripes. Device items and bootstrap mappings must agree with the selected members. |
| `Tree` | Tree owner, root address, generation, and level | Exact and predecessor lookups or ordered range visits. Each borrowed payload is valid only during the callback. |
| `Namespace` | A selected root and its directory inode | Mount-local handles for discovered objects. Hard links share a handle, but equal inode numbers in different trees do not. |
| `Data` | Checksum tree and block store | Verified logical ranges. A predecessor search locates the checksum run covering a sector. |

[`btrfs-diskformat`](https://github.com/GodTamIt/btrfs-diskformat) defines the
on-disk records. The driver validates each record in context. For example, a
valid tree block checksum does not establish that the block belongs to the
expected filesystem, tree, or generation. Each child must match its parent’s
address, generation, level, and first-key constraints.

## Verified block cache

`Store` keys immutable tree blocks by logical address, generation, level and
allocation class within a verified volume. A load verifies the checksum,
header, key ordering and record boundaries. Every caller checks the owner,
snapshot ancestry and parent-supplied key bounds, even on a cache hit. A
deleted source needs a reference proof from the current extent tree. Successful deleted-source proofs are cached separately by physical identity,
snapshot, parent edge and fork generation. This cache never crosses a commit.
Snapshots can share a parsed block without sharing their ownership proofs.
Concurrent requests for the same key share a load. A failed load publishes
no value. Exact and predecessor lookups pin the leaf's packed bytes
rather than cloning item payloads. Eviction does not invalidate a live slice. Cancelling the loader allows another waiter to retry.

`OpenOptions::cache_bytes` sets a target measured in on-disk node bytes
(default 32 MiB, zero to bypass). Each cached block stores either the parsed
pointers or the item table and packed payloads, not another copy of the raw
block. This is not a process memory limit. A walk
holds references to at most one tree path, even if that path exceeds the
cache target. The chunk map, discovered inode handles, decoded objects, active
directory listings, and in-flight I/O also consume memory.

## Directory operations

`Volume::entries` returns owned entries sorted by filename bytes, excluding
`.` and `..`. `Volume::inspect_directory` can also report individual failed
children and return the other verified handles. Both require the parent name
and index records to agree in full. `Volume::lookup` accepts both names. The parent of a nested root
is its containing directory. The parent of the selected root is itself.
Lookup checks the name hash bucket against the inode or root reference and
directory index. It performs neither case folding nor Unicode normalization.
Repeated crossings of a nested root can reuse its resolved ancestry within
one generation, but every crossing still checks both root references. Listings visit inode headers and link records for the sorted child IDs in
one tree walk. Pointer bounds exclude intervening branches. Ordinary and
extended references must account for every alias and its exact index before
registration. A generation-local cache retains up to one decoded header per
2 KiB of configured tree cache, at most 16,384 entries. A complete scan of
an inode's attribute key range can also prove that it has no attributes.
These facts never bypass access checks or the `NODATASUM` read restriction.
Handle reads share a lock; no guard spans a device operation.

`Volume::metadata` takes an `InodeId` from the same volume. All hard links to
a file refer to the same inode. The inode number alone does not identify a
file across volumes. FUSE returns the on-disk inode creation generation in
entry replies. Read-only FUSE counts lookups across aliases and discards
non-directory handles on the last `FORGET`. Closing a directory snapshot
also releases unreferenced listing entries. Directory identities stay live
for parent traversal. File extent windows use the full tree ID and inode
number rather than a reusable host handle. The complete writable catalog
remains pinned independently of the kernel's lookup counts.

## Snapshots

Select a snapshot like any other subvolume. A root item can carry a nonzero
creation transaction in its key. The snapshot root must name its own tree.
An inherited child can name a source tree only through the generation at
which the snapshot forked. The UUID tree links each live source to its root
item. If a source has been deleted, a shared child needs an allocation
record with the right generation and level, plus an inline or keyed reference
to the snapshot or parent block. The proof accepts both skinny metadata and
ordinary tree-block extent items. Unverifiable sharing fails the read. The
reader accepts at most 256 live ancestors. Independent siblings do not
consume that depth. New snapshots copy the verified name graph directly,
rekey handles for the new tree and convert nested roots to stubs. Only
linked inodes contribute file records or new allocation references.

Snapshotting a directory does not recursively snapshot its nested subvolumes.
A copied subvolume entry without either root reference exposes an empty
directory, not a route into the original or a subsequently reused root.

## Access policy

- **Storage:** `Volume::metadata` returns the original UID, GID and mode.
  `Volume::acl` returns the unmodified access or default ACL xattr. The default
  ACL is an inheritance template, not an access rule.
- **Presentation:** Adapters synthesize host attributes without changing the
  storage records. A Windows DACL never becomes a Unix ACL.
- **Enforcement:** By default, Unix checks are disabled. The host's mount access
  rules are the boundary. `OpenOptions::act_as` checks a declared UID, primary
  GID and supplementary groups. UID 0 receives no implicit capabilities.
  Windows also accepts an explicit [SID mapping](../crates/btrfs-winfsp/README.md).
  FSKit rejects mapped mode when the caller's identity is unavailable.

FUSE `--permissions` delegates access decisions to Linux, not the explicit
credential evaluator. It requires both `default_permissions` and POSIX ACL
negotiation. `Mount::checked_acl` validates the ACL and its corresponding
mode in one generation before passing the record to the kernel. This policy
uses the caller's real supplementary groups and Linux capabilities, and
applies to writable mounts too.

The access ACL takes precedence over mode bits. Match the owner, then a named
user, then matching groups, then other. Apply the mask to named users and
matching groups. A matching denial does not fall through to other. Malformed
access ACLs fail the check. Without an ACL use the matching mode class.
`Volume::lookup` requires directory search permission. `Volume::entries`
returns usable handles and requires both read and search. Reading data or
`user.*` values requires read permission. An open device or raw image is not
protected by a mount policy.

## File reads

`Volume::read` clips the request to the file length. The first nonempty read
validates the file's extent order and allocation total. It keeps mappings
covering the request and up to a 1 MiB window from that scan. Each file can
retain one recent window within a shared 2 MiB budget. A hit checks caller
access but skips the inode and extent walks. A miss locates the preceding
extent and scans through the requested end. Inline bytes are covered by the leaf checksum.
Holes and unwritten preallocation require no file data I/O.
`Volume::seek` streams the extent map without retaining matching runs. The
first seek validates the full map. Later searches can stop at the first match
without visiting unrelated leaves. Written zeros count as data; unwritten
reservations count as holes.

Compressed extents require all stored sectors, including padding. The decoder
bounds the input and decoded lengths to 128 KiB and applies the extent's
slice offset to decoded bytes. Independent file ranges may refer to different
slices of one stored extent. Readers share verified decoded frames when
the logical address, stored length, codec and decoding bounds match. The
volume charges up to 4 MiB of whole frames, not the sizes of the slices.
Neither decoded bytes nor extent windows cross a publication. Setting the
tree cache capacity to zero disables both.

`Compression` decodes one complete stream into a caller-sized slice. Install an
implementation per format with `OpenOptions::compression`. The built-in `Codec`
implementations use `zlib-rs`, `zenzstd` and `lzo`. `OpenOptions::open_transaction`
uses the same decoders for the base image. For [compressed writes](TRANSACTIONS.md#compression),
`Encoder` reuses zlib or Zstandard state per file, or frames independent LZO1X
segments from `rust-lzo1x`. It never writes a stream that cannot save a full
sector. The inode and file offset advance by decoded bytes. Physical space,
checksums and allocation records cover the sector-padded stored bytes.

The driver validates byte counts, locates the first Zstandard frame before
sector padding, limits its window to 128 KiB, and splits Btrfs LZO records into
individual LZO1X segments. Backends verify stream checksums and must reject
truncation. A decoder error never selects a different codec.

An owned read can combine adjacent uncompressed file items if their logical
addresses are contiguous and a single transfer and checksum run cover them.
Otherwise a request overlaps up to two extents. For each stored extent, `Data` reads
up to two 128 KiB ranges concurrently. Each range covers complete sectors.
Adjacent sectors in one checksum item can share a device request. Up to 64
checksum items remain pinned after checking their lengths and neighboring runs. They are valid only in the same
generation. Each sector must still pass its own checksum check.

`Storage` checks allocation class and chunk bounds. A striped read splits at
stripe boundaries. RAID0 requests can transfer two stripe units
at a time. RAID1 variants rotate the first choice across devices. DUP and
RAID1 variants retry the other copies on failure. RAID10
pairs adjacent mirrors. RAID5 and RAID6 rotate data and parity by row and can
reconstruct one damaged stripe from P. For two bad stripes, RAID6 uses the
P and Q residuals to recover a single requested stripe unit, checking each
candidate against its checksum. A failed multi-sector batch falls back to
individual sectors. The same validation applies to every reconstructed block.
No retry changes a device. A [scrub](TRANSACTIONS.md#scrub-and-repair)
checks every direct copy and P/Q equation covering a live metadata or
checksummed data sector. Ordinary reads do not perform a scrub.

An explicit degraded read first obtains the missing device records through
surviving SYSTEM stripes. This provisional walk can defer a stripe identity
check only for a device it cannot access. It validates distinct IDs, UUIDs,
geometry and aggregate size, discards the temporary store and repeats the
normal bootstrap against the complete device index. Every mapping must have
sufficient coverage before namespace lookup. Missing devices never acquire a
lease; reads retry a mirror or reconstruct checksummed data. Writable open,
scrub and repair always require every device.

## Offline transactions

[`Transaction`](TRANSACTIONS.md) owns one exclusive lease per member and an
immutable base `Volume`. Regular-file readers hold shared locks. The editor requires
every superblock copy to verify and agree before loading the bootstrap chunk
tree. Selection retains the verified primary bytes and records whether all
candidates agreed. A read-only mount can use a surviving valid copy. The
editor cannot choose a preferred history when replicas differ.

The transaction owns one replacement interval per edited inode, separate
from verified cached blocks. The interval can split an uncompressed mapping
at either sector boundary. Compressed streams and whole private reservations
expand it to whole file items. Inside each interval,
staged runs override the original data and intervening gaps read as zeros.
Unrelated data, checksums and allocation
references stay in place. Filesystem, checksum, quota and allocation trees
retain verified leaves whose complete key and payload sequences are unchanged. An internal node stays in place if the balanced groups preserve its complete
sequence of children in order, recursively up to but excluding the root.
The incoming pointers keep their original generations. The new root and
changed paths are written elsewhere. On skinny-metadata volumes the root
index also retains unchanged branches. The planner stamps the new generation
on every root item that needs an address fixup, then checks that replacing
the fixed-width addresses leaves exactly the planned child blocks in place.
On legacy volumes the root index is repacked in full.

For shared data, the writer reconstructs each direct backreference from the
file extent records. It verifies each keyed reference's hash separately and
merges the references with the inline list in descending hash order. A
reference identifies a tree, an inode and the file offset minus the slice's
offset within the decoded allocation, modulo 2⁶⁴. Splitting a mapping
increments the count in that record rather than adding another. All mappings
must agree on the stored and decoded lengths and codec. In-place conversion
of a reservation can make a file item newer than the allocation. Only the
last removal retires the allocation and its checksums.

The writer keeps checksums packed by logical address. Validation consumes
each stored allocation's range from a private index sharing the same bytes.
Every written slice needs full coverage; every compressed slice requires
the entire encoded frame. Unwritten sectors have no digests, even if the
same allocation also contains written sectors. An overlap, missing checksum
or unclaimed digest fails validation. Retiring an allocation removes all its
runs, preserving neighboring digests on either side. New sectors are hashed
into one buffer per stored allocation.

Full qgroup accounting uses one membership set per subvolume. For a shared
allocation, the union of those sets receives the referenced bytes and their
intersection receives the exclusive bytes. The writer verifies this against
the committed quota tree before editing. Final filesystem tree block counts
are known before the allocation indexes are packed, so limits can reject a
transaction before any physical write. Global indexes do not charge themselves
to a subvolume.

Simple quotas charge allocation lifetime instead. The owner record does not
increment the data reference count. The editor separates that prefix for
ordinary backreference validation, checks the charged owner and restores
it before packing. Retained tree blocks from before the enable generation
remain exempt.

Allocation indexes describe their own blocks. The planner reserves a candidate
layout from the original free pool, regenerates the extent, group and free-space
trees, and compares both block counts and retained leaf positions and
addresses with the reservations. A leaf can describe its own retirement. If
the choices oscillate, retry with freshly packed allocation indexes. Failure
to stabilize within the iteration budget aborts before writing.

`Catalog` checks every filesystem tree, including those not reachable from
the mount's selected root. Each has its own namespace and inode numbers.
Forward and backward root references identify nested roots. A snapshot stub
has neither. A shared metadata block has two distinct sets of owners:
the physical parents that refer to it and the roots that reach it. Each
physical parent contributes its outgoing references once, independently of
how many roots use it. The writer verifies the physical representation
before rebuilding shared paths as private metadata. New snapshots share
written data and reservations; deletion releases only the deleted tree's
references. The UUID index
is rewritten alongside the root tree when roots are created or removed.

`Catalog` reconstructs live references and compares them with the extent,
free-space, block group and device indexes. `Allocation` reserves only
previously free ranges. Outside parity groups a private preallocated extent
can receive its first write at the same file offset. The planner splits runs at reservation boundaries
and never lends these sectors to a different file. Readers of the old generation
still see zeros. An aborted reservation never reaches disk. Retired blocks
become eligible for general reuse only in a subsequent generation.

A failed data or metadata reservation can trigger [chunk growth](TRANSACTIONS.md#chunk-growth).
The planner attaches new device usage counters and a chunk map to the
same exclusive leases, without
changing the committed reader. It places the new chunk tree only in SYSTEM
space covered by the bootstrap array. Recovery reconstructs the sequence of
up to eight appends from the previous physical indexes and requires agreement with
the new device and chunk records.

`StripeWrites` groups RAID5/6 payload slices by logical row. It checks each
full row against the original free intervals before encoding. No two slices
may overlap. Unused data sectors receive zeros, the P stripe receives their
XOR and the Q stripe uses the same GF(256) coefficients as recovery. The
physical rotation is applied after computing logical lanes. Publication
therefore needs no read-modify-write cycle on live parity.

The device pool runs placement, compression and block encoding off the
caller's executor. Planning has no write target. Cancelling the wait before
submission discards the result even if a worker finishes the computation.
`Plan` owns all physical destinations and complete encoded bytes before any
write starts. Regular data runs share immutable slices of the staged allocation,
including striped fragments and every mirrored copy. Only the final run needs sector padding. FUSE
copies its borrowed request once before deferred dispatch. `Mount::write_owned`
can move that buffer through staging and publication for a full replacement
window. A partial edit merges into verified old bytes; inline encoding, padding
growth or raw-device alignment can require another allocation. Adjacent dirty
pages and short appends can fill the final 128 KiB encoder run without
copying earlier runs, even when the host has already extended EOF. Patches
entirely covered by owned bytes can reuse them in place. The writer proves
coverage of the entire patch before modifying any byte. `CommitTarget`
accepts positional writes and durability barriers. `PublicationTarget` routes
them by the same on-disk device numbers used for reads. The planner maps
superblock exclusions from every physical stripe back into logical space.
One worker retains all leases through publication, even after cancellation.
Every member flushes before the first superblock write. Each copy retains its
own device item and receives a separate barrier. For a general mutation the
mount rechecks the superblocks, chunk tree, member identities and old stripe
mappings before promoting blocks from the pinned predecessor. Only blocks reached again
survive the handoff. For new metadata, a successful plan transfers the exact
logical bytes sent to every device, up to the configured cache target. The
next generation checks their checksum, identity, structure and incoming edge
before admitting them into its cache. This trusts successful complete writes
and barriers, not a device readback. The temporary references expire before
another edit. Failed commits, independent opens, scrub and recovery never
use pending blocks.

A cached commit on a single top-level tree with skinny metadata, implicit
holes, no quotas and no retained orphans can continue in memory. For data
and attribute updates the planner patches inode, xattr and extent key ranges
against verified child leaves without regenerating name buckets. A namespace
edit serializes the three name indexes, compares borrowed record ranges with
original leaves and repacks only changed spans. The in-memory catalog drops
the serialized name records and keeps the edited graph. It transfers this
state, the final free pool and the unchanged member bindings only after durable
publication. The successor verifies tree paths against the new roots and
rebuilds handle registrations from the graph after structural changes. Other
edits rebind handles lazily. No old extent validation, reader window or tree
pointer is valid for a changed file. Chunk growth, extent tree v2, quota and
subvolume changes use full reassembly. Name encoding, allocation planning
and path verification still scale with metadata size.

The offline editor holds one staged directory graph. It checks both directory
indexes, ordinary and extended inode references, parent reachability, link counts and sizes
before admitting mutations. A move validates both parents, the destination and
the source before changing an edge. A namespace commit rebuilds every name index from
the same graph. A retained regular file loses its last name without losing
its data. The filesystem tree carries a zero-link inode and an empty orphan
item keyed by its inode number until final release.

## Writable mounts

`Mount` accepts a read-only `Volume`, exclusive paths, or host `WriteDevice`
resources. The writable path maintains exactly one active transaction
under an asynchronous writer lock. A reader pins one generation until its
final await. Use `Mount::pin` for compound reads. Call `Volume` methods
through the returned `ReadView` and drop it before calling the mount again.
A writer serializes placement, data change, publication and generation handoff.
An ordinary commit lets readers use the old generation during the device
flushes. An acknowledged [buffered write](TRANSACTIONS.md#mounted-writes)
sets a pending flag under the writer lock. Reads, seeks and metadata queries
on edited files take a shared transaction guard and use the staged ranges and
EOF. Untouched files, nested trees, directory entries, open counts and access
checks still use the published generation. Explicit `Mount::pin` synchronizes
before returning a committed view. Only a successful handoff clears the flag;
failed publication fences the mount. The
handoff drains all old readers before the next transaction can reuse blocks.
Each reopened volume registers the live inode handles, including hard links.
The mount retains the highest allocated inode number and retired handle hashes
so a stale handle cannot alias a new inode. The mount orders retention and
release against unlink, replacement and subvolume removal. File and directory
counts have their own lock, independent of the writer. Only an orphan close
needs the transaction lock. FUSE stores directory cookies and snapshots,
not open counts. Reopen registers
an orphan only when the mount still owns an open reference. A fresh mount
hides abandoned orphans and retires them with the next mutation. Open
directories cannot be removed or replaced. Directory streams retain
names and types from one generation, not the backing blocks. `Mount::check_write`
and `Mount::check_append` distinguish an ordinary write from an append at
open. The mutation checks again under the writer lock, where it resolves
the current EOF for an append.

`WriteDevice` extends `ReadDevice` with synchronous full writes and barriers
on a dedicated worker. The adapter owns resource lifetime and any alignment,
exclusivity or host flush requirements. Raw file backends submit whole aligned
transfers. The publication plan is independent of the device API. A publication
guard fences the mount after uncertain completion or cancellation. No new
operation can observe the old generation once the handoff completes.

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
owns queued read buffers. The publication worker lends its own write buffers
directly to Swift. Two read workers can overlap direct transfers. Writes and barriers take
exclusive access to the resource. The device context stays alive through
the last worker callback.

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
