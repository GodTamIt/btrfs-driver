# Writes and transactions

**Use disposable media only.** Writes change the supplied storage in place.
Keep an independent original. Do not use live filesystems, personal data or
untrusted images. Dedicate the storage to one driver until close. Every member
must have disjoint backing storage. Linux checks for overlapping partitions,
images and loop-device views; this does not detect aliases behind all storage
mappings. File locks are advisory on Unix, and no local lock can exclude other
hosts. Never mix members from independent copies of the same filesystem.

## Mounted writes

Native mounts are read-only unless explicitly opened for writing. A writable
mount supports existing regular files: overwrite, append, zero extension,
truncation and synchronization. The native adapters can also create, rename
and remove files and directories, with different host constraints.

- [FUSE](../crates/btrfs-fuse/README.md): `--write` accepts images and explicit
  Linux block devices. Repeat `--member` for all other members. It supports file and directory creation,
  hard links, symbolic links, rename with or without replacement, exchange, unlink,
  empty directory removal, Unix metadata, POSIX ACLs and `user.*` attribute
  changes. Open regular files survive unlink and rename replacement. The
  mount rejects removal or replacement of an open directory.
  Attribute and rename conditions are checked under the writer lock.
  The driver requests an exclusive kernel
  claim and checks write protection. This does not stop arbitrary raw writers.
- [WinFsp](../crates/btrfs-winfsp/README.md): `--write` accepts a complete
  set of exclusive images or one lockable local volume covering one partition.
  Select a writable subvolume by ID or use the default. Whole-disk writes, spanned
  volumes and forced dismounts are not supported. Access, last-write,
  creation and change times can be updated together. Writable EAs map to `user.*` names. A
  pending deletion can be cancelled; final cleanup removes the name.
  Explicit security descriptors and reparse point changes are unsupported.
- [FSKit](../crates/btrfs-fskit/README.md#writable-mounts): `-W` requires one
  writable `FSBlockDeviceResource`. The caller must ensure exclusive use.
  The extension uses synchronous metadata writes and flushes. It has no
  hardware-cache control or independent exclusive-lock query. FSKit supports
  compound ownership, mode, size and time changes, binary `user.*` edits,
  [selected macOS attributes](../crates/btrfs-fskit/README.md#macos-attribute-names)
  and hard and symbolic links. Retained modes keep an unlinked regular file
  alive until the final close. An open directory cannot be removed.

By default the driver uses host mount access as the security boundary.
On Linux, `--permissions` requests kernel checks against the stored mode and
POSIX ACLs. Writable opens do not accept fixed Unix credentials or SID
mappings. The privileged Rust editor does not enforce the caller's credentials.

`Mount::open_path` and `Mount::open_paths` own one lease per member across all generations. A host resource
implements [`WriteDevice`](../crates/btrfs-driver/src/device/exclusive.rs)
and enters through `Mount::open_device` or `Mount::open_devices`. Device transfer granularity must be a
power of two no greater than 4 KiB. Native writable mounts buffer ordinary
file writes by default. `--write --sync` on Linux and Windows, `-W -Y` on
FSKit, and the explicit Rust `Mount::write` and `Mount::write_owned` methods
return after publication, flush and verification of the new generation. Eligible data, attribute and namespace commits
[continue in memory](ARCHITECTURE.md#offline-transactions); other commits
reassemble the volume. Append and constrained
writes evaluate EOF under the same lock as the mutation. Application writes
can span several requests. A series of writes is not atomic.
An uncertain publication, cancellation during commit or failed reopen
fences the mount. Unmount and inspect a copy before proceeding.

Use `Mount::write_buffered`, `Mount::write_buffered_owned` and
`Mount::set_len_buffered` for the same deferred publication policy in Rust.
`--buffered` selects driver-only buffering instead of the default host
writeback on Linux and Windows. FSKit `-B` explicitly selects the default
buffered policy on macOS. Appends, constrained
writes, reads, seeks and metadata queries see the staged data and size,
including through hard links. Data timestamps are finalized on commit.
A staged resize can precede page writeback. Unwritten portions remain holes;
truncation followed by extension never revives discarded bytes. A resize,
Unix attribute change, ACL or user xattr update can commit together with
pending data. Kernel-owned timestamps settle before explicit metadata edits.
`Mount::sync`, explicit `Mount::pin` and namespace changes publish earlier
buffered writes first. If the next write exceeds the staging budget, the mount publishes
the batch and retries the request once. Synchronous inodes always commit
immediately. A successful buffered write is **not durable** until a successful
flush. Check `sync` before dropping the mount. On a failed flush the mount
reports the error and fences further I/O, including on allocation failure.

With [FUSE writeback](../crates/btrfs-fuse/README.md#kernel-writeback) or
[WinFsp writeback](../crates/btrfs-winfsp/README.md#windows-writeback),
the host can also retain dirty pages above the driver. Linux negotiates
writeback and atomic truncation together, falling back to driver buffering
if either is unavailable. Windows bypasses host caching for case-folded
mounts and ineligible handles. Only a host file sync
can request those pages before the device barriers. The Linux adapter stages
kernel-supplied inode times with dirty pages, including when the timestamp
arrives first. FSKit `-W` can delay cached metadata writes until the
resource barrier; it never hands out writable physical mappings.

Pair each `Mount::retain_file` with `release_file` to keep a regular file
accessible after its last name disappears. The mount orders retention against
last-link removal and rejects a stale handle. Use `create_open_file_masked`
to take the first reference as part of creation. An unlinked file reports
zero links. Final release
retires its inode and data references. If the process exits first, the
next writable open does not issue a handle for the orphan. The next mutation
in that tree reclaims it. A snapshot omits the orphan without interrupting
open handles in the source.

Pair `Mount::retain_directory` with `release_directory` to block removal and
replacement while a directory is open. Moving the directory remains possible.
Deleting a subvolume with an open file or directory returns `WriteError::Busy`.

`Mount::available_data_bytes` reports logical free space in existing data
chunks after subtracting all reserved superblock stripes. Mirrored data counts
once. Buffered writes deduct the sector-rounded replacement runs until
publication settles the actual charge. This can underestimate space when
compression or reservation reuse saves allocations. The estimate is
zero on read-only and fenced mounts.

The adapters use `Mount::estimated_free_bytes` to include possible growth
on unused member tails. `Volume::estimated_free_bytes` obtains committed
usage from block groups, checking each against the chunk map and the sum
against the superblock. It does not import the full allocation graph. Both
estimates project the current profile and stripe order, accounting for DUP,
replication, parity and superblock exclusions. The limiting member bounds
growth. Fragmentation, quotas, mixed-group metadata, partial parity rows
and transaction limits can reduce usable capacity. Neither statistic grants
permission to write or reserves space.

## Offline image edits

Use `Transaction::open_image` on an unmounted, regular file or
`Transaction::open_images` with every member image once, in any order.
On a single device, an uncompressed `NODATASUM` file need not prevent
edits elsewhere. The driver accounts for its mappings and verifies that the
entire allocation has no checksums and no checksummed owners. It does not
read its contents, edit the inode or clone its data into another file.
Writable array assembly and interrupted-publication recovery still require
all external data allocations to have a verifiable checksum policy.

Array opens verify all live checksummed sectors, mirrored copies and parity
positions covering checksummed data or metadata. A
mounted writer does this once per lease set, not after each commit.
Both APIs reject device paths. The editor operates with the authority of the process
that owns the image. `Volume` and `ReadDevice` alone never permit writes.

The editor changes one selected filesystem tree per transaction. Use
`OpenOptions::new().subvolume(id).open_transaction(path)` or
`open_transaction_images(paths)` for an explicit selection. The default is
honored otherwise. Numeric IDs can be reused after deletion and reopen.
Use `OpenOptions::new().subvolume_uuid(volume.subvolume_uuid())` to select
the same local tree by UUID. An absent UUID never falls back to the default.
Use `open_writable_paths` for the same selection on a
mount. Nested roots remain readable through the selected tree but must be
opened separately for writes. A read-only root cannot be selected for edits.

`tx.set_label(label)` stages a filesystem label with the other edits. Use
at most 255 UTF-8 bytes without NULs, or an empty string to clear the label.
`tx.label()` sees the staged value; `tx.base().label()` retains the old one.
The commit updates all superblock copies. `Mount::set_label` publishes the
change immediately. `Mount::current_label` reads the published label;
`Mount::label` keeps the name observed at open for host interfaces that
borrow its bytes. A label change does not rename a subvolume or mount point.

## Subvolumes and snapshots

`Volume::subvolumes` and `Mount::subvolumes` list the selected root and its
live descendants in raw path order. The walk follows the root index rather
than enumerating every file in each snapshot. For a nested entry, it traces
its containing directories back to the parent root and verifies each name
by forward lookup. The result distinguishes the containing tree ID from the
snapshot source UUID. An absent source tree does not erase that UUID. The
[offline commands](ADMIN.md#subvolumes-and-snapshots) use the same identities.

`Transaction` and `Mount` can create, move and delete nested roots and
change the default root. `Mount` publishes each operation separately. A
change to the default affects future opens, not the current mount. Select
the top level (ID 5) explicitly to edit a filesystem with a read-only default.

```rust
use btrfs_driver::{OpenOptions, WriteError};

async fn branch(image: &std::path::Path) -> Result<u64, WriteError> {
    let mut tx = OpenOptions::new().subvolume(5).open_transaction(image).await?;
    let root = tx.base().root();
    let source = tx.subvolume_id(root, b"source")?;
    let stable = tx.snapshot(source, root, b"stable", true)?;
    let work = tx.snapshot(stable, root, b"work", false)?;
    tx.set_default_subvolume(work)?;
    tx.commit().await?;
    Ok(work)
}
```

Use `create_subvolume(parent, name, uid, gid, mode)` for an empty tree.
`exchange` swaps two existing entries without dropping either object. It can
swap a file with a nonempty directory, but neither directory can become its
own ancestor. `rename` updates both root references without renumbering the tree. It
cannot replace another root or move a snapshot stub. `delete_subvolume`
removes the named tree and **all its files**. It rejects the default root
and trees containing live subvolumes. `set_subvolume_read_only` changes
another tree's flag, never that of the selected tree or the top level.

Snapshots copy metadata, including inline data, and add direct references
to written extents and unwritten reservations. A later overwrite leaves
the original bytes and holes available to other roots. Nested roots become
empty stubs. A snapshot uses the staged namespace, excluding removed and
open-unlinked inodes. Commit pending data writes to linked files first.
`Mount::snapshot` publishes the driver's pending batch before taking the
snapshot. The staged name and file records for each new tree consume memory
until commit, even when all file data is shared.
The 256-ancestor limit applies to the live source chain, not the number of
sibling snapshots.

When Linux snapshots share internal nodes or leaves, the first mutation
repacks the affected trees into private metadata blocks. Before writing,
the driver checks the incoming edges of each block against its physical
parents. A shared parent contributes only one edge to a child, even when
several trees reach the parent. Quota accounting still considers all those
trees. The driver also verifies references left by a deleted source.
This may require extra metadata space even for a small edit. An
unchanged read-only sibling retains its contents, UUID and change time.
Both root and parent-address references may be inline or keyed.

These management operations are Rust APIs,
not Linux Btrfs ioctls on the FUSE mount.

## Edit a file

Create an isolated fixture on Linux:

```sh
scratch=$(mktemp -d /tmp/btrfs-edit.XXXX)
truncate -s 256M "$scratch/scratch.img"
mkfs.btrfs -m dup -d single "$scratch/scratch.img"
```

Pass the image path to this function:

```rust
use std::path::Path;
use btrfs_driver::{Transaction, WriteError};

async fn edit(path: &Path) -> Result<u64, WriteError> {
    let mut tx = Transaction::open_image(path).await?;
    let root = tx.base().root();
    let id = tx.create_file(root, b"example", 1000, 100, 0o640).await?;
    tx.write(id, 0, b"abc").await?;
    tx.set_len(id, 2).await?;
    tx.write(id, 4, b"d").await?;
    let mut bytes = [0; 5];
    assert_eq!(tx.read(id, 0, &mut bytes).await?, 5);
    assert_eq!(&bytes, b"ab\0\0d");
    tx.commit().await
}
```

`Transaction::create_with_attributes` and `Mount::create_with_attributes`
install a file, directory or symlink with initial Unix ownership, permissions
and timestamps in one operation. A nonzero initial file length represents
sparse zeros, not a request for preallocation. The parent default ACL can
restrict the requested permissions.

Use `tx.lookup(parent, name)` and `tx.entries(parent)` for the staged directory.
`tx.base()` observes the original generation. `tx.read` sees staged data,
including changes made through another hard link. An inode handle survives a
rename; removing its last name invalidates the handle in that transaction.
A write beyond EOF leaves a gap that reads as zeros. Truncation discards the
removed bytes even if the file is extended again. The writer stores short
payloads inline and larger ones as checksummed runs of up to 128 KiB.
Unrelated extents keep their addresses.

Sparse extension leaves whole intervening sectors
unallocated. Use `tx.punch_hole(id, offset, len)` or FUSE `fallocate` with
`PUNCH_HOLE | KEEP_SIZE` to clear bytes without changing EOF. The writer
omits fully cleared sectors and rewrites retained data at the edges. A punch
past EOF releases fully covered `KEEP_SIZE` reservations without extending
the file. Without `NO_HOLES`, a zero-address extent item
represents each gap without consuming data space. The driver checks coverage
before editing and fills missing intervals when packing the changed trees.

Use `Transaction::create_with` or `Mount::create_with` with `CreateOptions`
to install initial `user.*` attributes and a file reservation atomically with
the first name. A directory cannot request a reservation. The new file's
length stays zero. These operations validate the combined attribute buckets,
including ACL and compression inheritance, before modifying the namespace.

`Transaction::overwrite_file` and `Mount::overwrite_file` truncate to zero,
replace all reservations including those past EOF and apply a batch of
`user.*` changes atomically. They keep the same inode and hard links. The
replacement reservation starts at offset zero and does not extend EOF.

`Mount::preallocate_tail` appends a sector-rounded reservation after the
last allocated file sector without extending visible EOF. It rejects files
ending in a sparse gap. For a temporary reservation, `Mount::release_tail`
rechecks the current EOF under the writer lock and releases only unused
whole sectors beyond it. The caller must own that reservation until release.

Use `tx.preallocate(id, offset, len, keep_size)` to reserve unwritten
sectors. To clear existing data as well, use `tx.zero_range` with the same
arguments. The latter verifies discarded sectors and keeps partial-sector
neighbors. FUSE accepts `fallocate` with no flags or `ZERO_RANGE`, either
with or without `KEEP_SIZE`. A reservation can extend past EOF without changing the visible
length. Unwritten ranges read as zeros and have no data checksums. A
partially written reservation can contain both written and unwritten slices.
The driver checks coverage for each slice, retains the allocation until its
last reference disappears and uses copy-on-write for shared or sliced
reservations. Outside parity groups, a first write can use the file's private reserved
sectors without allocating more data space. Metadata, staging and copy-on-write space for existing written
bytes are still required. A shrinking truncate releases excess reservations. New reservations are
unsupported when any data group uses parity: an in-place first write could
change parity protecting a live neighbor.

Call `tx.abort()` or drop the uncommitted transaction to discard all edits.
A failed staging operation does not discard earlier successful operations.
To require a whole batch to succeed, propagate each staging error before
calling `commit`. Reopen the image after commit and obtain new handles.

## Inode flags

`Metadata::flags` reports user-visible Btrfs flags. Use `set_file_flags` on
a transaction or writable mount to change `SYNC`, `DIR_SYNC`, `NO_DUMP`,
`NO_ATIME` and `COMPRESS`. `DIR_SYNC` requires a directory.
`Mount::update_file_flags` applies a mask under the writer lock so an
adapter can preserve flags its host interface cannot represent. Synchronous
inodes bypass driver buffering. Mounts do not update access times on reads.
An explicit transaction still becomes durable only at `commit`.

Turning `COMPRESS` on selects zlib. Turning it off removes the explicit
codec. Unrelated flag changes preserve an existing compression property
and all preallocation hints. No-COW state is reported but cannot be changed.

Use the privileged offline `Transaction::set_protection` to replace only
`IMMUTABLE` and `APPEND`, or clear both with `FileFlags::empty()`. Mounted
flag setters cannot change them. Immutable takes precedence over append-only.
Append-only files require `Transaction::append` or `WritePosition::Append`;
an explicit offset is rejected even at EOF. Append-only directories accept
new names but not removal, replacement or exchange. A protected subvolume
root cannot be renamed or deleted through its parent.

## Compression

Use `tx.set_compression(id, true)` to mark a file or directory for compression or
`false` to request uncompressed data. The hint at commit applies to staged
runs. Changing it alone does not rewrite existing data. Files with explicit
`btrfs.compression` properties retain those properties; the hint setter
rejects them.

Mounted and offline edits honor `COMPRESS` on regular files. An explicit
`zlib`, `zstd` or `lzo` property selects the encoder. Without a property,
the writer prefers Zstandard, then LZO, then zlib. Zstandard and LZO require
the corresponding filesystem feature to be enabled already. Use
`tx.set_compression_codec(id, Some(codec))` to install a property on a
regular file or directory, or `None` to remove it. Use
`tx.set_compression_property(id, Some(CompressionProperty::Disabled))` to
store `none`. Query the explicit property with `compression_property` on
the transaction, mount or volume. A bare inode hint has no property.

New files and directories inherit an explicit codec. A disabled property
passes down only the no-compression hint. Neither setting affects existing
children or crosses a new subvolume boundary. The driver prepares inherited
properties and ACLs together before inserting the child.

Runs that cannot save a full sector stay uncompressed. New inline items are uncompressed.
Edits to compressed slices verify the full stored stream and rewrite the
intersected file extent, not the other slices of the same allocation.

## Reflinks

Use `tx.clone_file(source, destination)` to clone file data into an empty
regular file with no reservations. Neither endpoint may have pending data
edits. The operation copies inline records and shares stored extents, including
compressed data and unwritten reservations up to the sector-rounded EOF.
Reservations entirely beyond EOF stay private to the source. Cloning does
not copy the owner, permissions, timestamps or
attributes. A subsequent write through either inode is private. Removing
one reference leaves the others and their checksums in place.

The destination must be writable in the selected tree. A source handle
can belong to a nested root, including a read-only snapshot. An offline
transaction can also use `tx.clone_file_from(tree_id, b"docs/file", destination)`
to restore a file from a sibling tree. The path starts at that root and
cannot follow links, cross subvolumes or contain dot components. Both files
must use checksummed COW data. Data extents may be sliced and referenced from multiple trees. Multiple
slices of one mapping contribute to a shared reference count. References
that exceed the inline budget use separate extent-tree items. Their keys
must match the hash of the root, inode and mapping offset. Collisions are
unsupported. Partial writes, punches and truncation preserve
unaffected sectors of uncompressed mappings without copying them. The whole
allocation stays charged to the filesystem until the last slice is removed.

Use `tx.clone_range(src, src_offset, dst, dst_offset, len)` to replace a
range in another file. Both offsets must be sector aligned. The length must
cover whole sectors unless it ends at source EOF and reaches or extends
destination EOF. A gap beyond destination EOF requires a sector-aligned
old size. Holes in the source clear the corresponding destination range.
Reserved sectors are shared and read as zeros. Partial inline copies are
unsupported. `Mount::copy_file_range` and FUSE `copy_file_range` clip the
request to source EOF. FUSE does not implement the `FICLONE` ioctl.

`tx.deduplicate_range(src, src_offset, dst, dst_offset, len)` verifies and
compares the decoded bytes of two corresponding ranges in distinct files.
It shares the source allocations only after the entire comparison succeeds.
A byte mismatch returns `false` without changing any references. Use aligned
ranges as for cloning, except that a partial final sector must end at both
EOFs. Deduplication excludes unwritten reservations and inline records.
Extent boundaries, stored lengths and codecs may differ. Common sparse
gaps require no I/O. `Mount::deduplicate_range` holds the writer lock through
comparison and publication. FUSE does not implement `FIDEDUPERANGE`.

## Quota groups

`Volume::quotas` and `Mount::quotas` report the stored counters, limits and
direct parents in both full and simple mode. A fixed-credential reader cannot
inspect the filesystem-wide quota tree. A missing tree returns `None`.
Check `consistent` before relying on a report. A writable open also recomputes
the full accounting from the verified extent graph, including shared nodes and leaves,
and requires exact agreement. Active rescans, inconsistent counters and
unsupported limit flags prevent a writable open.

Use `set_quotas_enabled(true)` on `Transaction` or `Mount` to enable full
accounting, including existing allocations. Use `enable_simple_quotas()`
instead for allocation-owner accounting starting in the new generation.
This sets the simple quota incompatibility bit and requires Linux 6.7 or
later. `set_quotas_enabled(false)` **removes the entire quota tree**,
including all groups, owner records and limits, in either mode.
`create_qgroup` and `remove_qgroup` manage higher-level groups. Use
`set_qgroup_parent(child, parent, assigned)` to change membership. The
parent must have a higher level, and removal requires an empty group with
no parents. Each commit accounts for the whole resulting hierarchy.

`Transaction::set_quota_limits` and `Mount::set_quota_limits` take a
`QgroupId` and two optional byte limits: referenced and exclusive. `None`
clears the corresponding limit. Lowering a limit below existing usage does
not remove data. A commit that increases usage above the limit fails with
`WriteError::QuotaExceeded` before writing. FUSE reports `EDQUOT`.

For simple quotas, allocations before the enable generation are
exempt. Later data remains charged to its original owner until the last
reference disappears, even if a snapshot is now its only user. The driver
checks each owner record against the quota counters and preserves it across
clones. Deleting a subvolume leaves its group as a space holder. Once all
charges have been released, use `remove_qgroup` to remove the stale group.
Disable quotas before enabling a different accounting mode.

For full quotas, each allocation counts once per referencing group, even with multiple
reflinks or paths through the hierarchy. It is exclusive to a group if all
referencing subvolumes belong to that group. Charges include filesystem
metadata, unwritten reservations and stored compressed data, not extra
physical replicas. Creating or deleting a subvolume adds or removes its
level-zero group in full mode. Limits can be set in the same transaction as creation.
New subvolumes do not inherit higher-level memberships. A writable tree can
belong to at most 256 distinct groups including itself and all ancestors.

## File defragmentation

`Transaction::defragment_range(id, start..end)` stages one run of adjacent
written extents smaller than 128 KiB when repacking can reduce the item
count. Only complete items within the requested range participate. Holes,
inline prefixes and preallocated ranges are left in place. A batch covers
at most 8 MiB. It verifies the original bytes, preserves EOF and modification
time, and applies the file's compression policy. Rewriting a shared range
can increase physical space usage because the other references survive.

`Mount::defragment_range` publishes each batch separately. Resume at the
returned end. Concurrent writers may change a range between batches.

```rust
use btrfs_driver::{InodeId, Mount, WriteError};

async fn compact(mount: &Mount, file: InodeId) -> Result<(), WriteError> {
    let mut start = 0;
    while let Some(done) = mount.defragment_range(file, start..u64::MAX).await? {
        start = done.end;
    }
    Ok(())
}
```

## Stage namespace changes

Create directories with `create_dir` and regular files with `create_file`.
Pass numeric UID, GID and the low nine permission bits. Use `hard_link` for
additional names of non-directory inodes, including the symlink itself
rather than its target. `symlink` stores a raw, nonempty Unix target
of up to 2,048 bytes without a NUL. `read_link` returns the target without
following it. `rename` can replace another non-directory or an empty directory
of the same kind. Moving a directory into itself or a descendant fails.
`unlink` never follows a link; `remove_dir` requires an empty directory.

`set_xattr` and `remove_xattr` change only `user.*` attributes of files and
directories. Use `edit_xattrs` for an atomic list of distinct names and binary
values. `XattrEdit::value` uses `None` for a required removal and `Some(&[])`
for an empty value. A missing deletion rejects the whole list. `get_xattr` distinguishes empty values from absent names.
Colliding hashes share a packed item. Each item, including all the names in
a collision or hard-link bucket, must fit one leaf. Attributes consume
metadata space, not the file data staging budget.

## Unix metadata

Use `tx.set_attributes(id, attrs)` to stage the fields supplied in
`SetAttributes` as one change. A failed length change leaves the mode,
ACL, UID, GID and timestamps unchanged. An explicit modification time takes
precedence over a simultaneous length change. A subsequent write updates it
again. `SetAttributes::created` and `SetAttributes::changed` restore the
birth and change times, including in the same call as a resize. An all-zero
birth time denotes an absent value and cannot be set. File type cannot be
changed.

Use `tx.set_access_acl(id, Some(bytes))` to install a Linux POSIX access ACL
or `None` to remove it. The mode reflects the owner, mask (or owning group
when there is no mask) and other entries. `chmod` changes these classes but
preserves named entries. Writable mounts do **not** enforce these rules.

Use `tx.set_default_acl(dir, Some(bytes))` to set a directory's inheritance
template. New files and directories inherit the template filtered by the
requested mode. New directories also inherit the unfiltered template for
their own children. Symlinks, hard links and renames do not inherit ACLs.
Removing the template with `None` leaves existing children unchanged. FUSE
applies the caller's umask only when there is no template.

## Extent tree v2

The [extent tree v2](BRINGUP.md#extent-tree-v2) editor verifies the
placement of each extent, checksum and free-space item before combining
the indexes. It preserves unused sibling roots and reserves blocks for
each active sibling independently. The planner splits packed checksum runs
at selector boundaries. A new group inherits its selector and stripe order
from the last group of the same class. Recovery repeats that choice against
the previous generation. Device extent records point into the chunk tree. Backup slots leave the legacy extent and checksum
pointers empty. Mounted publication rebuilds routing before the next edit.

## Tree log replay

A pending log blocks writable open by default. On a disposable copy, use
`--write --replay-log` with FUSE or WinFsp, `-W -R` with FSKit, or
`OpenOptions::new().replay_log()` in Rust. To replay without mounting:

```sh
btrfs-admin --write replay -- copy.img
```

Replay commits before the caller gets a mount or transaction. Aborting the
returned transaction does **not** undo replay. If the image is clean, the
flag has no effect. Do not combine it with read-only log inspection.

The driver accepts a single member with `NO_HOLES`, no quotas, and a log for
the selected subvolume only. The primary must name the log and the other
superblocks must agree on the underlying commit. Supported operations are
overwrites, appends and simple file creation. Names must have one ordinary
inode reference. For a new file the recorded inode number and directory
index must match the next available pair. The driver rejects directory
changes beyond those new names, truncation, attributes, special flags,
compressed or shared logged allocations and unknown log records. Use Linux
on a separate copy for other logs.

The allocator protects the log trees and every logged extent until publication.
Every external sector needs a matching log checksum, including final-sector
padding. Replay adopts the verified data, rebuilds allocation and checksum
records, and clears the log pointer in the new superblocks. A validation
failure leaves the image untouched. After an I/O error, follow the
[interrupted publication procedure](#interrupted-publication).

## Eligibility and limits

- Supply a device or image exactly the size of the formatted member, with at
  least two matching valid superblocks. A pending log requires explicit replay.
- Use clean filesystem trees without writable received roots or relocation
  in progress. [Received roots](REPLICATION.md)
  must be read-only with unique received UUIDs. Both legacy and skinny metadata
  extents are supported, including retained legacy records after an upgrade.
  Use a valid free space tree or a filesystem with the space cache disabled.
  With no cache, the verified extent and block group indexes determine the
  gaps. The writer rejects v1 cache records and invalid v2 trees rather than
  ignoring them. Each group in a free space tree may use extents or bitmaps. The driver reconstructs the free intervals from live allocations
  and checks all bitmap bits before admitting edits. It publishes the smaller
  representation for each group. Use SINGLE,
  DUP, RAID0, RAID1, RAID1C3, RAID1C4, RAID10, RAID5 or RAID6 chunks. System,
  metadata and data profiles can differ.
  The block group index can be separate or part of the extent tree.
  Mixed data/metadata groups require equal node and sector sizes. One
  reservation pool supplies file data and tree blocks, so both consume
  reported free data space.
- The editor walks all levels of each tree and builds balanced pointer
  levels above changed and retained leaves. Unchanged groups of children
  keep their internal node, address and generation. A split or merge can
  change sibling groups beyond the edited path. Each tree must fit within
  the eight levels allowed on disk. The writer holds the records of all trees
  in memory, including shared snapshot records, plus copies for planning.
  The allocation and free-space indexes must account for their own blocks.
  If the planner cannot find a consistent layout, it fails before writing.
- A level-one extent tree can report one node less than the verified walk
  after a same-generation leaf split. The editor accepts this discrepancy
  only for the current extent root with a current-generation leaf. All
  block references, block group charges and superblock totals must agree
  with the walk. The next commit records the exact replacement tree size.
- Stage up to 8 MiB of replacement data per transaction by default. Set
  `OpenOptions::staging_bytes` in Rust, `--staging-mib N` on FUSE or WinFsp,
  or `-T=N` with FSKit `-W` to choose a budget of at least 1 MiB. The
  driver allocates memory as needed. Large batches can exhaust RAM or
  leave too little free space for publication. Parity, padding and metadata
  need additional space. The file budget covers
  data in the interval between the first and last edit to each file, including
  retained bytes of touched sectors, but excludes implicit whole-sector holes.
  A truncation need not stage data past the new EOF. Each new data run needs
  contiguous free space, and new metadata must fit before old space is freed.
- The writer accepts regular files, directories, inline symlinks and inert
  special inodes with no data extents. `Transaction::mknod` and `Mount::mknod`
  take Unix file type and permission bits. Use `None` for pipes and sockets,
  or `Some(DeviceNumber { major, minor })` for character and block devices.
  This creates on-disk metadata only. Use `nodev` on subsequent Linux mounts.
  The driver never opens a device, socket or FIFO from the image.
- The writer checks directory sizes and parentage, link counts, hash buckets,
  directory indexes and ordinary and extended inode references. On filesystems
  with `extref`, new hard links use a parent-seeded hash bucket when the
  ordinary reference item fills. Noncanonical index layouts are unsupported.
- Protected inodes, set-ID files and invalid default ACLs prevent the corresponding
  edits or writable open. Access ACLs change only on explicit ACL or mode edits.

## Chunk growth

When a data or metadata reservation cannot fit in an existing group, the
writer can append chunks in the same transaction. This requires a
uniform profile for the requested allocation class. Mixed groups can grow
for either class. The new chunk uses the stripe order, width and redundancy
of the highest-addressed group of that class. Each stripe
uses a whole number of MiB after the last allocated extent on its member.
The target is at most 32 MiB of logical space, or 1 MiB per data column for
wider arrays. The smallest participating tail limits growth. This does not resize
the filesystem, reuse gaps between chunks or change the system chunk array.
The new chunk tree must fit in the existing system groups. Data growth
precedes metadata growth. The planner retries metadata placement from the
same reservation pool plus each additional group.

The planner verifies the expanded map and the device extent index before
placing data. Each reader keeps the old map until publication. A failure to
fit all writes, including reservations, aborts planning before any transfer.
During recovery a member may lack a copy from one of the generations.
The driver checks every surviving allocation counter against its generation's
chunk tree and reproduces each append in order from the previous maps.
The final chunk and device records must match exactly.
Only a committed group enters the allocation pool reported by
`Mount::available_data_bytes`. Projected space is not a promise that growth
will succeed.

## Parity writes

RAID5 and RAID6 writes require all members and at most 255 data stripes per
row. The allocator uses only rows that were entirely free before the transaction
and contain no reserved superblock stripes. The planner collects the new data
and tree blocks in each row, supplies zeros for unused sectors and computes P
or P/Q before writing. It never updates the parity of a live row in place,
including for a first write to an unwritten reservation.

Free space trapped in partially occupied rows is unavailable. A commit can
therefore run out of space before all logical sectors are allocated. Failed
publication is not an automatic parity repair or rebuild.

## Publication and failures

The editor validates both directions of the chunk/device map and compares the
referenced extents with allocation and free-space indexes. It builds the entire
commit plan before writing. New data and tree blocks go to free space except
for first writes to private unwritten sectors of the same file. A write spanning
stripes updates each fragment and all of its replicas. **Every member flushes
before any superblock is published.** Each member's primary is written and
flushed before the secondary copies. Each copy has its own durability barrier. A
successful result returns the published generation. An empty commit returns
the original generation without writing.

| Outcome | What the caller can rely on |
| --- | --- |
| Abort or planning failure | No bytes have changed. |
| `WriteError::Io` | Free or unwritten sectors can contain new bytes. The old roots still refer to the committed data. |
| `WriteError::Indeterminate` or a cancelled commit | The new generation may be visible. A submitted worker can still hold the lock. Do not retry blindly. |

After an uncertain result, wait for the exclusive lock to be released, then
inspect a copy read-only. The reader can recover a generation from a valid
mirror. The writer refuses divergent mirrors. Publication is not atomic across
members: interruption can leave valid but different generations on different
members, preventing ordinary assembly. Never attempt to repair one member
of an array in isolation. A returned flush depends on the
host filesystem and storage honoring the durability request.

## Scrub and repair

`Volume::scrub_image` opens one stable member read-only. For a complete set,
use `Volume::scrub_paths` with all paths in any order. Both require the same
layout as the editor, including agreement of all superblock and metadata
copies. Metadata errors stop the scan. The returned `ScrubReport` counts
physical data read and checksum errors, including errors masked by a good
mirror during ordinary reads. Check `is_clean()` even when the call succeeds.
Checksums cover stored bytes, not decompression or application-level validity.
A shared extent counts once; unwritten sectors have no checksums to verify.
RAID5 and RAID6 scans count P and Q separately at sector positions covering
written data or live metadata. A parity mismatch does not identify the bad
member. The report distinguishes checksum-verified reconstructions from
unrecoverable data.

```rust
async fn inspect(path: &str) -> Result<bool, btrfs_driver::Error> {
    let report = btrfs_driver::Volume::scrub_image(path).await?;
    Ok(report.is_clean())
}
```

For repairs, work on **separate disposable copies of every image**.
`Transaction::repair_data(path)` and `Transaction::repair_data_images(paths)`
take exclusive leases and rescan the complete set. Data can come from a
verified mirror or a checksum-verified parity reconstruction. P/Q can be
regenerated only when no data lane requires reconstruction. The driver
scrubs a read-only preview with all proposed corrections before writing.
An unreadable sector, conflicting valid copies, no good data, over 8 MiB
of repairs or any remaining error prevents all writes. Successful repair
flushes every device and scrubs again without changing the generation. The return value counts
replaced physical sectors. Repair is not atomic. Interruption may leave a
partially repaired image. Never retry on the assumption that nothing changed.
Neither ordinary reads nor writable opens perform repairs.

## Interrupted publication

Ordinary writable opens never repair metadata. If a previous commit stopped
**between complete superblock writes**, work on a separate disposable copy:

```rust
async fn recover() -> Result<u64, btrfs_driver::MountError> {
    btrfs_driver::Mount::repair_mirrors("scratch.img").await
}
```

For an array, call `Mount::repair_paths` with separate disposable copies of
**every** member in any order. Publication proceeds by superblock offset,
then by ascending device ID. The newest copies must form an uninterrupted
prefix of this order, beginning with the primary on the lowest-numbered
device. All stale copies, including any stale primaries on other members,
must be valid and agree at exactly the preceding generation. The driver checks both sets of roots and
allocation indexes, reproduces the expected superblock transition including
any canonical zero-padded UTF-8 label change, and
verifies every current data checksum, including replica agreement. It flushes every member before updating stale copies, preserving each
device's own identity and flushing each copy separately. It does not change
any current copy or increment the generation. A matching set needs
no repair. Torn mirrors, damaged data, unrelated histories and an invalid
primary are not repaired.

## Verification

Run `cargo test -p btrfs-driver --test transaction` on Linux with `btrfs-progs`.
The tests check independent `btrfs check --readonly --check-data-csum` and
`btrfs restore` results, aborts, multi-leaf trees, lock exclusion and repeated
commits. With `mkfs.btrfs --compress` available and space for a 1 GiB image
and a 257 MiB source, add `-- --include-ignored` to cover compressed input
and large checksum trees. The library tests inject failed writes and flushes, including torn
superblocks. These simulations do not establish hardware power-loss safety.

Use [the native image check](VALIDATION.md#validate-an-offline-commit) for the
host file backend. Use [the Linux transaction oracle](FUZZING.md#transaction-oracle)
to replay file and namespace operations on two independently formatted
filesystems, check every batch and mount the resulting driver image with
Linux Btrfs. The [virtual block test](VALIDATION.md#linux) checks writes to a
claimed block device through FUSE.
