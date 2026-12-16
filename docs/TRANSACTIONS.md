# Writes and transactions

**Use disposable media only. Writes change the supplied storage in place.**
Keep an independent original. Never use live filesystems, personal data or
untrusted images. Dedicate the storage to one driver until close. Supply every
member from the same copy, with disjoint backing storage.

Linux checks for overlapping partitions, images and loop-device views but
cannot detect every alias. Unix file locks are advisory. No local lock excludes
writers on other hosts.

## Mounted writes

Native mounts default to read-only. Writable mounts support overwrite, append,
zero extension, truncation and sync on regular files, plus creation, rename
and removal of files and directories. Host constraints differ:

- [FUSE](../crates/btrfs-fuse/README.md): `--write` accepts images and explicit
  Linux block devices. Repeat `--member` for each additional member. The driver
  checks write protection and requests an exclusive kernel claim, which cannot
  stop arbitrary raw writers. FUSE supports hard and symbolic links, rename
  with or without replacement, exchange, unlink, empty directory removal, Unix
  metadata, POSIX ACLs and `user.*` edits. Attribute and rename conditions are
  checked under the writer lock. Open regular files survive unlink or replacement.
  Open directories cannot be removed or replaced.
- [WinFsp](../crates/btrfs-winfsp/README.md): `--write` accepts a complete set
  of exclusive images or one lockable local volume covering one partition.
  Select a writable subvolume by ID or use the default. Whole disks, spanned
  volumes and forced dismounts are unsupported. Set access, last-write,
  creation and change times together. Writable EAs map to `user.*`. Pending
  deletion can be cancelled until final cleanup removes the name. Explicit
  security descriptors and reparse point changes are unsupported.
- [FSKit](../crates/btrfs-fskit/README.md#writable-mounts): `-W` requires one
  writable `FSBlockDeviceResource`. Ensure exclusive use yourself. FSKit offers
  no independent lock query or hardware-cache control. The extension supports
  compound ownership, mode, size and time changes, binary `user.*` edits,
  [selected macOS attributes](../crates/btrfs-fskit/README.md#macos-attribute-names)
  and hard and symbolic links. Retained modes keep an unlinked file alive
  until final close. Open directories cannot be removed.

By default, host mount access controls who can write. FUSE `--permissions`
asks Linux to enforce stored modes and POSIX ACLs. Writable opens reject fixed
Unix credentials and SID mappings. The privileged Rust editor does not check
the caller's credentials.

### Publication and buffering

`Mount::open_path` and `Mount::open_paths` hold one lease per member across
generations. Pass host resources implementing [`WriteDevice`](../crates/btrfs-driver/src/device/exclusive.rs)
to `Mount::open_device` or `Mount::open_devices`. Transfer granularity must be
a power of two no larger than 4 KiB.

Native mounts buffer ordinary writes by default. **Check file sync before
relying on buffered data.** A single application write can span several
requests. A sequence of writes is not atomic.

| Policy | Linux and Windows | FSKit | Rust |
| --- | --- | --- | --- |
| Publish before replying | `--write --sync` | `-W -Y` | `Mount::write`, `Mount::write_owned` |
| Buffer in the driver | `--write --buffered` | `-W` or `-W -B` | `Mount::write_buffered`, `Mount::write_buffered_owned`, `Mount::set_len_buffered` |
| Also allow host file writeback | `--write` on eligible mounts and handles | Not requested | Host-specific |

Immediate writes return after publication, flush and verification of the new
generation. Synchronous inodes always publish immediately. Eligible data,
attribute and namespace commits [continue in memory](ARCHITECTURE.md#offline-transactions).
Other commits reassemble the volume.

Appends and constrained writes resolve EOF under the writer lock. Like reads,
seeks and metadata queries, they see staged bytes and length through all hard
links. A resize can precede page writeback. Unwritten portions remain holes.
Extending after truncation never restores discarded bytes.

Data timestamps become final at commit. A resize, Unix attribute change, ACL
or user xattr edit can commit with pending data. Kernel timestamps settle
before explicit metadata edits. `Mount::sync`, `Mount::pin` and namespace
changes publish pending writes first. If another write exceeds the staging
budget, the mount publishes the batch and retries once.

With [FUSE writeback](../crates/btrfs-fuse/README.md#kernel-writeback) or
[WinFsp writeback](../crates/btrfs-winfsp/README.md#windows-writeback), only a
host file sync can request dirty pages still held above the driver before the
device barriers. Linux negotiates writeback and atomic truncation together,
falling back to driver buffering if either is unavailable. It stages inode
times with dirty pages even if the timestamp arrives first. Windows bypasses
host caching for case-insensitive mounts and ineligible handles. FSKit `-W`
can defer cached metadata writes until the resource barrier. `-W -Y` uses
synchronous metadata writes. Neither exposes writable physical mappings.

Check `sync` before dropping a mount. A failed flush, even from allocation
failure, reports an error and blocks further I/O. Uncertain publication,
cancellation during commit or failed reopen also fences the mount. Unmount
and inspect a copy before proceeding.

### Open handles

Pair `Mount::retain_file` with `release_file` to keep a regular file accessible
after its last name disappears. Retention is ordered against last-link removal
and rejects stale handles. `create_open_file_masked` takes the first reference
at creation.

An unlinked file reports zero links. Final release retires its inode and data
references. If the process exits first, the next writable open hides the orphan
and the next mutation in that tree reclaims it. Snapshots omit orphans without
disturbing open handles in the source.

Pair `Mount::retain_directory` with `release_directory` to prevent removal or
replacement while open. The directory can still move. Deleting a subvolume
with an open file or directory returns `WriteError::Busy`.

### Free space

`Mount::available_data_bytes` counts logical free space in existing data chunks,
excluding superblock stripes and duplicate copies. Read-only and fenced mounts
return zero. Pending writes deduct sector-rounded replacement runs until commit.
Compression and reservation reuse can reduce the actual charge.

Adapters use `Mount::estimated_free_bytes` to include potential growth into
unused member tails. `Volume::estimated_free_bytes` reads committed block group
usage without importing the full allocation graph. It checks each group against
the chunk map and the total against the superblock.

Both estimates project the current profile and stripe order, accounting for
DUP, replication, parity and superblock exclusions. The limiting member bounds
growth. Fragmentation, quotas, mixed-group metadata, partial parity rows and
transaction limits can reduce usable capacity. Estimates neither reserve space
nor grant write access.

## Offline image edits

Use `Transaction::open_image` on one unmounted regular file or
`Transaction::open_images` with every member image exactly once, in any order.
Both reject device paths. The editor acts with the image-owning process's
authority. `Volume` and `ReadDevice` alone never permit writes.

On one device, an uncompressed `NODATASUM` file need not prevent unrelated
edits. The driver accounts for its mappings and checks that the allocation
has neither checksums nor checksummed owners. It cannot read the contents,
edit the inode or clone the data.

Writable array assembly, [log replay](#tree-log-replay) and interrupted
publication recovery require a verifiable checksum policy for every external
data allocation. Array opens
check all live checksummed sectors, mirrored copies and parity positions
covering checksummed data or metadata. Mounted writers do this once per lease
set, not after each commit.

### Select a tree

Edit one writable filesystem tree per transaction. To override the default,
use `OpenOptions::new().subvolume(id).open_transaction(path)` or
`open_transaction_images(paths)`. Use `open_writable_paths` for a mount.
Nested roots remain readable but require separate opens for writes.

Numeric IDs can be reused after deletion and reopen. To select the same local
tree by UUID, use `OpenOptions::new().subvolume_uuid(volume.subvolume_uuid())`.
A missing UUID never selects the default.

### Set the label

`tx.set_label(label)` stages up to 255 UTF-8 bytes without NULs. An empty
string clears the label. `tx.label()` sees the edit; `tx.base().label()` keeps
the original. Commit updates every superblock copy without renaming a subvolume
or mount point.

`Mount::set_label` publishes immediately. `Mount::current_label` reads the
published label. `Mount::label` retains the name at open for host interfaces
that borrow its bytes.

## Subvolumes and snapshots

`Volume::subvolumes` and `Mount::subvolumes` list the selected root and live
descendants in raw path order. The walk follows the root index rather than
enumerating each tree. It traces containing directories back to the parent
root and verifies each name by forward lookup. The containing tree ID differs
from the snapshot source UUID, which survives source deletion. The [offline
commands](ADMIN.md#subvolumes-and-snapshots) use the same identities.

Use `Transaction` or `Mount` to manage nested roots and change the default.
These are Rust APIs, not FUSE ioctls. A mount publishes each operation
separately. Changing the default affects future opens only. If the default
is read-only, select the top level (ID 5) explicitly:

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

- `create_subvolume(parent, name, uid, gid, mode)` creates an empty tree.
- `exchange` swaps two entries without dropping either, even a file and a
  nonempty directory. Neither directory can become its own ancestor.
- `rename` updates both root references without renumbering the tree. It
  cannot replace another root or move a snapshot stub.
- `delete_subvolume` removes the named tree and **all its files**. It rejects
  the default root and trees containing live subvolumes.
- `set_subvolume_read_only` changes another tree's flag, never that of the
  selected tree or top level.

Commit pending data edits to linked files before taking a snapshot.
`Mount::snapshot` publishes the driver's pending batch first. A snapshot uses
the staged namespace, excluding removed and open-unlinked inodes. Nested roots
become empty stubs. The reader follows the chain of source UUIDs and rejects
cycles.

Snapshots copy metadata, including inline data, and add direct references to
written extents and unwritten reservations. Overwrites preserve other roots'
bytes and holes. Each new tree's name and file records consume memory until
commit even when all data is shared.

For Linux snapshots sharing internal nodes or leaves, the first mutation
repacks affected trees into private metadata. Even small edits can require
extra space. The driver verifies incoming edges against physical parents,
including references left by deleted sources. Root and parent-address
references can be inline or keyed. A shared parent contributes one edge per
child, but quotas count all reaching trees. Unchanged read-only siblings keep
their contents, UUIDs and change times.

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

`tx.lookup(parent, name)` and `tx.entries(parent)` use the staged directory.
`tx.read` sees edits through all hard links. `tx.base()` sees the original
generation. Handles survive rename but not removal of the last name in an
offline transaction.

To discard all edits, call `tx.abort()` or drop the uncommitted transaction.
A failed staging operation leaves earlier successful edits intact. For an
all-or-nothing batch, propagate each error before `commit`. Reopen after
commit and obtain new handles.

### Creation and overwrite

- `Transaction::create_with_attributes` and `Mount::create_with_attributes`
  create a file, directory or symlink with Unix ownership, permissions and
  timestamps. A nonzero initial length means sparse zeros, not preallocation.
  The parent's default ACL can restrict permissions.
- `Transaction::create_with` and `Mount::create_with` take `CreateOptions` to
  commit `user.*` attributes and a file reservation with the first name. The
  file starts at length zero. Directories cannot reserve data. Validation of
  combined attribute buckets, including inherited ACLs and compression, precedes
  namespace changes.
- `Transaction::overwrite_file` and `Mount::overwrite_file` atomically truncate
  to zero, replace all reservations including those past EOF and apply `user.*`
  edits. The inode and links survive. The replacement reservation starts at
  zero without extending EOF.

### Sparse ranges and reservations

Short payloads can stay inline. Larger writes use checksummed runs up to
128 KiB. Unrelated extents keep their addresses. Writes beyond EOF leave a
zero-filled gap with whole intervening sectors unallocated. Truncation drops
excess reservations and discarded bytes, even after re-extension.

Without `NO_HOLES`, zero-address extent items describe gaps without using
data space. The driver checks coverage before editing and fills missing
intervals when packing changed trees.

| Operation | Rust | FUSE `fallocate` flags |
| --- | --- | --- |
| Clear bytes without changing EOF | `tx.punch_hole(id, offset, len)` | `PUNCH_HOLE \| KEEP_SIZE` |
| Reserve unwritten sectors | `tx.preallocate(id, offset, len, keep_size)` | None or `KEEP_SIZE` |
| Clear and reserve | `tx.zero_range` with the same arguments | `ZERO_RANGE` with or without `KEEP_SIZE` |

Punching drops fully cleared sectors and rewrites retained edge bytes. Past
EOF it releases fully covered `KEEP_SIZE` reservations without extending the
file. Zeroing verifies discarded sectors and preserves partial-sector neighbors.

Unwritten ranges read as zeros and have no data checksums. A reservation can
extend past EOF without changing length and contain written and unwritten
slices. The driver checks coverage per slice, keeps the allocation until its
last reference disappears and uses copy-on-write for shared or sliced
reservations.

Outside parity groups, a first write can reuse private reserved sectors.
Metadata, staging and copy-on-write space for existing written bytes are still
required. New reservations fail if any data group uses parity: a first write
in place could change parity protecting a live neighbor.

`Mount::preallocate_tail` reserves whole sectors after the last allocated
sector without extending EOF. It rejects trailing sparse gaps. For temporary
reservations, retain ownership until `Mount::release_tail` rechecks EOF under
the writer lock and frees only unused whole sectors beyond it.

## Inode flags

Read `Metadata::flags` for user-visible Btrfs flags. On a transaction or
writable mount, `set_file_flags` changes `SYNC`, `DIR_SYNC` (directories only),
`NO_DUMP`, `NO_ATIME` and `COMPRESS`. `Mount::update_file_flags` applies a mask
under the writer lock to preserve flags the host cannot represent. No-COW
state is visible but cannot be changed.

Synchronous inodes bypass driver buffering. Explicit transactions still need
`commit` for durability. Mounts do not update access times on reads. Enabling
`COMPRESS` selects zlib; disabling it removes the explicit codec. Other flag
edits preserve compression properties and preallocation hints.

Only privileged offline `Transaction::set_protection` can replace `IMMUTABLE`
and `APPEND`. Pass `FileFlags::empty()` to clear both. Immutable takes
precedence. Use `Transaction::append` or `WritePosition::Append` for append-only
files. Explicit offsets fail even at EOF. Append-only directories allow new
names but not removal, replacement or exchange. A protected subvolume root
cannot be renamed or deleted through its parent.

## Compression

The policy at commit applies to staged runs on regular files. Changing policy
alone never rewrites stored data. Choose a hint or an explicit property on a
file or directory:

- `tx.set_compression(id, true)` requests compression; `false` requests
  uncompressed data. This setter rejects an existing `btrfs.compression`
  property. With a bare `COMPRESS` hint the writer prefers Zstandard, then
  LZO, then zlib.
- `tx.set_compression_codec(id, Some(codec))` sets `zlib`, `zstd` or `lzo`.
  Zstandard and LZO require their filesystem features. Pass `None` to remove
  the property.
- `tx.set_compression_property(id, Some(CompressionProperty::Disabled))` stores
  `none`. Read `compression_property` on the transaction, mount or volume to
  distinguish an explicit property from a bare hint.

New files and directories inherit explicit codecs. A disabled property passes
on only the no-compression hint. Inheritance does not affect existing children
or cross a new subvolume boundary. The driver prepares inherited properties
and ACLs together before inserting the child.

New inline items and runs that cannot save a whole sector stay uncompressed.
Editing a compressed slice verifies the full stored stream and rewrites only
the intersected file extent, not other slices of the allocation.

## Reflinks

Use distinct regular files with checksummed COW data and no pending data
edits. The destination must be writable in the selected tree. The source can
belong to a nested root, including a read-only snapshot.

### Clone a file

`tx.clone_file(source, destination)` requires an empty destination without
reservations. It copies inline records and shares stored extents, including
compressed data and unwritten reservations up to sector-rounded EOF.
Reservations entirely beyond EOF stay private. Cloning does not copy ownership,
permissions, timestamps or attributes. Later writes to either file are private.

To restore from a sibling tree offline, use
`tx.clone_file_from(tree_id, b"docs/file", destination)`. Start at that root.
The path cannot follow symlinks, cross subvolumes or contain dot components.

Slices of one mapping share a reference count. References exceeding inline
space use extent-tree items keyed by a hash of root, inode and mapping offset.
Hash collisions are unsupported. Partial writes, punches and truncation keep
unaffected uncompressed sectors in place. Other references and checksums
survive removal of one slice. The whole allocation stays charged until its
last slice disappears.

### Clone or deduplicate a range

`tx.clone_range(src, src_offset, dst, dst_offset, len)` replaces a destination
range. Align both offsets and length to sectors. A partial last sector must end
at source EOF and reach or extend destination EOF. Leaving a gap beyond the
old destination EOF requires that EOF to be sector aligned.

Source holes clear destination bytes. Shared reservations read as zeros.
Partial inline copies are unsupported. `Mount::copy_file_range` and FUSE
`copy_file_range` clip requests at source EOF. FUSE does not implement `FICLONE`.

`tx.deduplicate_range(src, src_offset, dst, dst_offset, len)` verifies and
compares decoded bytes before sharing any allocations. A mismatch returns
`false` without changing references. Use clone alignment rules, but end a
partial final sector at both EOFs. Inline records and unwritten reservations
are ineligible. Extent boundaries, stored lengths and codecs can differ.
Common holes need no I/O. `Mount::deduplicate_range` holds the writer lock
through comparison and publication. FUSE does not implement `FIDEDUPERANGE`.

## Quota groups

`Volume::quotas` and `Mount::quotas` return stored counters, limits and direct
parents, or `None` for a missing tree. Fixed-credential readers cannot inspect
filesystem-wide quotas. Check `consistent` before relying on a report. Writable
opens recompute accounting from the verified extent graph, including shared
nodes and leaves. Active rescans, inconsistent counters and unsupported limit
flags prevent writable open.

Choose one accounting mode on `Transaction` or `Mount`:

- **Full:** `set_quotas_enabled(true)` includes existing allocations. Each
  referencing group counts an allocation once, regardless of reflinks or
  hierarchy paths. It is exclusive if every referencing subvolume belongs to
  the group. Charges include filesystem metadata, reservations and stored
  compressed bytes, not extra replicas. Creating or deleting a subvolume adds
  or removes its level-zero group. Set limits in the creation transaction if
  needed. New subvolumes do not inherit higher-level memberships.
- **Simple:** `enable_simple_quotas()` sets the incompatibility bit and requires
  Linux 6.7 or newer. Allocations before the enable generation are exempt.
  Later data stays charged to its original owner until the last reference
  disappears, even if only a snapshot uses it. The driver checks owner records
  against counters and preserves them across clones. Deleting a subvolume
  leaves its group as a space holder. Remove it once all charges are released.

Disable quotas before switching modes. **`set_quotas_enabled(false)` removes
the entire quota tree**, including all groups, owner records and limits.

Use `create_qgroup` and `remove_qgroup` for higher-level groups. Removal
requires an empty group without parents. `set_qgroup_parent(child, parent, assigned)`
changes membership. Parents must have a higher level. Each commit accounts
for the resulting hierarchy.

`Transaction::set_quota_limits` and `Mount::set_quota_limits` take a `QgroupId`
and optional referenced and exclusive byte limits. `None` clears a limit.
Lowering a limit below usage never removes data. A commit that increases usage
above the limit fails before writing with `WriteError::QuotaExceeded` (`EDQUOT`
on FUSE).

## File defragmentation

`Transaction::defragment_range(id, start..end)` stages one run of adjacent
written extents smaller than 128 KiB when repacking reduces the item count.
Only complete items in the range qualify. Holes, inline prefixes and
preallocation stay in place. Each batch must fit the [staging budget](#memory-and-space).

Defragmentation verifies the bytes, preserves EOF and modification time and
applies the file's compression policy. Rewriting shared ranges can increase
space usage because other references survive. `Mount::defragment_range`
publishes each batch separately. Resume at the returned end. Concurrent
writers can change the range between batches.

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

- `create_dir` and `create_file` take numeric UID, GID and the low nine
  permission bits.
- `hard_link` adds a name to a non-directory inode, including a symlink itself
  rather than its target. `symlink` stores a raw, nonempty Unix target of up
  to 2,048 bytes without NULs. `read_link` returns it without following it.
- `rename` can replace another non-directory or an empty directory of the
  same kind. Moving a directory into itself or a descendant fails.
- `unlink` never follows a link. `remove_dir` requires an empty directory.

`set_xattr` and `remove_xattr` change only `user.*` attributes on files and
directories. Use `edit_xattrs` for an atomic list of distinct names and binary
values. In `XattrEdit::value`, `None` requires removal and `Some(&[])` stores
an empty value. A missing deletion rejects the list. `get_xattr` distinguishes
empty from absent.

Colliding hashes share a packed item. Each item, including every name in a
collision or hard-link bucket, must fit one leaf. Attributes consume metadata
space, not the file staging budget.

## Unix metadata

`tx.set_attributes(id, attrs)` applies the supplied `SetAttributes` fields
together. If resizing fails, mode, ACL, UID, GID and timestamps stay unchanged.
Explicit modification time overrides a simultaneous resize. A later write
updates it again. `SetAttributes::created` and `SetAttributes::changed` restore
birth and change times even during resize. All-zero birth time denotes absence
and cannot be set. File type cannot change.

`tx.set_access_acl(id, Some(bytes))` installs a Linux POSIX access ACL. Pass
`None` to remove it. Mode reflects owner, mask (owning group without a mask)
and other. `chmod` changes those classes but preserves named entries. The
writer does not enforce ACLs itself. FUSE `--permissions` delegates enforcement
to Linux.

`tx.set_default_acl(dir, Some(bytes))` sets the inheritance template. New files
and directories inherit it filtered by requested mode. Directories also inherit
the unfiltered template for their children. Symlinks, hard links and renames
do not inherit ACLs. Removing the template with `None` leaves existing children
unchanged. FUSE applies umask only without a template.

## Extent tree v2

The [extent tree v2](BRINGUP.md#extent-tree-v2) editor checks placement of
extent, checksum and free-space items before combining indexes. It preserves
unused sibling roots and reserves blocks independently per active sibling.
Packed checksum runs split at selector boundaries. New groups inherit the
selector and stripe order of the last group in their class. Recovery repeats
that choice against the previous generation.

Device extent records point into the chunk tree. Backup slots leave legacy
extent and checksum pointers empty. Mounted publication rebuilds routing before
the next edit.

## Tree log replay

A pending log blocks writable open by default. On a disposable copy, use
`--write --replay-log` with FUSE or WinFsp, `-W -R` with FSKit or
`OpenOptions::new().replay_log()` in Rust. To replay without mounting:

```sh
btrfs-admin --write replay -- copy.img
```

Replay commits before the mount or transaction returns. **Aborting the returned
transaction does not undo replay.** The flag has no effect on a clean image.
Do not combine it with read-only log inspection.

Replay requires one member, `NO_HOLES`, no quotas and a log for the selected
subvolume only. The primary must name the log. All other superblocks must
agree on the underlying commit without a log.

Replay handles ordinary overwrites, appends, file creation and truncation
when the log supplies every surviving byte. It can add `user.*` attributes
to files with no existing attributes. Each file needs one
ordinary inode reference. A new file's inode number and directory index must
match the next available pair. Renames, partial truncations, special flags,
compressed or shared logged allocations and unknown records fail replay.
Use Linux on a separate copy for other logs.

Replay first runs a full scrub of the committed allocations. Unchecked data
or a failed scrub prevents replay. The allocator protects log trees and logged
extents until publication. Every logged external sector needs a matching log
checksum, including final-sector padding. Replay adopts verified data, rebuilds
allocation and checksum records and clears the log pointer in the new copies.
Validation failure leaves the image untouched.

To protect the only log pointer, replay writes and flushes the new secondary
before replacing the primary, then updates any remaining backup. After an I/O
error, inspect a separate copy before retrying. If the new secondary is complete
and the old primary intact, [mirror repair](#interrupted-publication) can finish
publication.

## Eligibility and limits

### Devices and layout

- Supply each member at its exact formatted size, with at least two valid
  superblocks. All copies must agree on the commit. Pending logs require
  [explicit replay](#tree-log-replay).
- Use clean trees with no relocation in progress. [Received roots](REPLICATION.md)
  must be read-only with unique received UUIDs. Legacy and skinny metadata
  extents are supported, including legacy records retained after an upgrade.
- System, metadata and data profiles can differ. Supported profiles are SINGLE,
  DUP, RAID0, RAID1, RAID1C3, RAID1C4, RAID10, RAID5 and RAID6. Mixed data and
  metadata groups require equal node and sector sizes. Both classes draw from
  one reservation pool and consume reported free data space.
- The block group index can be separate or part of the extent tree. Use a
  valid free space tree or disable the space cache. V1 cache records and
  invalid v2 trees fail writable open. Without a cache, verified extent and
  block group indexes determine gaps. With a tree, each group can use extents
  or bitmaps. The driver reconstructs intervals from live allocations, checks
  every bitmap bit and publishes the smaller representation per group.

### Memory and space

The file staging budget defaults to **8 MiB per transaction**. In Rust, pass a
byte count of at least 1 MiB to `OpenOptions::staging_bytes`. On native mounts,
use a positive whole number of MiB: `--staging-mib N` on FUSE or WinFsp, or
`-T=N` with FSKit `-W`. The driver allocates memory as needed. Large batches
can exhaust RAM or leave too little space for publication. Parity, padding and
metadata need additional space.

The budget covers staged bytes, including the unchanged edges of touched
sectors and any compressed frames that need rewriting. Two distant page
updates do not stage the data between them. Whole-sector holes cost no data
space. Truncation need not stage bytes past the new EOF. Each new data run needs
contiguous space. New metadata must fit before old space becomes reusable.

The writer holds records for all trees, including shared snapshots, plus
planning copies. It walks every level and balances pointers above changed and
retained leaves. Unchanged child groups keep their node, address and generation.
Splits and merges can affect siblings beyond the edited path. Trees must fit
in eight on-disk levels. Allocation and free-space indexes must account for
their own blocks. An inconsistent layout fails before writing.

A level-one extent tree can report one node less than the verified walk after
a same-generation leaf split. Only the current extent root with a leaf from
that generation qualifies. Block references, group charges and superblock
totals must match the walk. The next commit records the exact replacement size.

### Inodes and names

Regular files, directories, inline symlinks and inert special inodes without
data extents are supported. `Transaction::mknod` and `Mount::mknod` take Unix
type and permission bits. Pass `None` for pipes and sockets or
`Some(DeviceNumber { major, minor })` for character and block devices. This
creates metadata only. The driver never opens a device, socket or FIFO from
the image. **Use `nodev` on subsequent Linux mounts.**

The writer checks directory sizes, parentage, link counts, hash buckets,
directory indexes and ordinary and extended inode references. With `extref`,
new hard links use a parent-seeded hash bucket when the ordinary reference
item fills. Noncanonical index layouts are unsupported. Protected inodes,
set-ID files and invalid default ACLs can prevent edits or writable open.
Only explicit ACL or mode edits change access ACLs.

## Chunk growth

If a data or metadata reservation cannot fit, the writer can append chunks
in the same transaction. The requested class needs a uniform profile. Mixed
groups can grow for either class. Growth does not resize the filesystem,
reuse gaps between chunks or change the system chunk array.

The highest-addressed group of the class supplies stripe order, width and
redundancy. Each stripe uses whole MiB after the member's last allocated
extent. The target is at most 32 MiB of logical space, or 1 MiB per data
column on wider arrays. The smallest participating tail limits growth.

Data grows first. For metadata the planner retries placement with each new
group added to the same pool. The new chunk tree must fit existing system
groups. The planner verifies the expanded map and device extent index before
placing data. If any write or reservation cannot fit, planning fails before
transfer. Readers keep the old map until publication. `Mount::available_data_bytes`
counts only committed groups. Projected capacity does not guarantee growth.

During recovery, a member can lack a copy from one generation. The driver checks
each surviving allocation counter against that generation's chunk tree and
reproduces appends in order from the previous maps. Final chunk and device
records must match exactly.

## Data balance

Use [`btrfs-admin --write balance`](ADMIN.md#balance-data-groups) or
`Transaction::balance_images` to remove one underused data group from an
unmounted image set. The driver reserves space outside that group, verifies
the original stored bytes and redirects every file extent, including snapshot
references. A shared allocation moves once. No stripe of the retiring group
is reused in the same publication. Metadata and system groups must have room
for the replacement indexes.

A zero usage threshold selects only empty groups. For live data, the staging
budget applies to stored bytes, including sector padding. Unwritten reservations
move without consuming this budget on non-parity profiles. To choose a budget
in Rust, call `OpenOptions::balance_images` after `staging_bytes`. An
interrupted balance requires the original stripes to remain readable for
[recovery](#interrupted-publication).

## Parity writes

RAID5 and RAID6 writes require all members and at most 255 data stripes per
row. Only rows entirely free before the transaction and clear of reserved
superblock stripes qualify. The planner collects new data and tree blocks,
zeros unused sectors and computes P or P/Q before writing. It never changes
live parity in place, even for a first write to an unwritten reservation.

Partially occupied rows trap free space, so a commit can run out of space
before all logical sectors are allocated. Failed publication does not repair
or rebuild parity.

## Publication and failures

The editor checks both directions of the chunk/device map and compares live
extents with allocation and free-space indexes. It plans the entire commit
before writing. New data and tree blocks use free space except for first writes
to private unwritten sectors of the same file. Striped writes update each
fragment and all replicas.

**Every member flushes before any superblock is published.** Ordinary commits
write and flush all primaries before secondary copies. [Tree log replay](#tree-log-replay)
publishes the secondary first. Each copy gets its own barrier. Durability
depends on the host filesystem and storage honoring flushes. Success returns
the published generation. An empty commit returns the original generation
without writing.

| Outcome | What the caller can rely on |
| --- | --- |
| Abort or planning failure | No bytes have changed. |
| `WriteError::Io` | Free or unwritten sectors can contain new bytes. Old roots still refer to committed data. |
| `WriteError::Indeterminate` or cancelled commit | The new generation may be visible. A submitted worker can still hold the lock. Do not retry blindly. |

After an uncertain result, wait for the exclusive lock to drop and inspect a
copy read-only. A reader can select a valid mirror. The writer rejects divergent
commits. Publication is not atomic across members: interruption can leave
valid but different generations that prevent ordinary assembly. **Never repair
one array member in isolation.**

## Scrub and repair

`Volume::scrub_image` opens one stable member read-only. Use `Volume::scrub_paths`
for a complete set in any order. Both require an editable layout with matching
superblock and metadata copies. Metadata errors stop the scan.

**Check `ScrubReport::is_clean()` even on success.** The report counts physical
data read and checksum errors, including failures hidden by mirror retries.
Checksums cover stored bytes, not decompression or application validity. Shared
extents count once. Unwritten sectors have no checksums.

RAID5 and RAID6 scans count P and Q separately where sectors cover written
data or live metadata. A parity mismatch cannot identify the bad member. The
report distinguishes checksum-verified reconstructions from unrecoverable data.

```rust
async fn inspect(path: &str) -> Result<bool, btrfs_driver::Error> {
    let report = btrfs_driver::Volume::scrub_image(path).await?;
    Ok(report.is_clean())
}
```

For repair, work on **separate disposable copies of every image**.
`Transaction::repair_data(path)` and `Transaction::repair_data_images(paths)`
take exclusive leases and rescan. Repairs use a verified mirror or parity
reconstruction that passes the data checksum. P/Q can be regenerated only if
no data lane needs reconstruction.

The driver scrubs a read-only preview of all corrections. An unreadable sector,
conflicting valid copies, no verified data, an exhausted repair budget or any
remaining error prevents all writes. The default budget is 8 MiB. Use
`Transaction::repair_data_images_with_budget` to set a different maximum
in physical bytes. Success flushes every device, scrubs again
and returns the number of physical sectors replaced without changing generation.
Repair is not atomic. Interruption can leave partial changes. Never retry on
the assumption that nothing changed. Reads and writable opens never repair data.

## Interrupted publication

Ordinary writable opens never repair metadata. If a commit stopped **between
complete superblock writes**, work on a separate disposable copy:

```rust
async fn recover() -> Result<u64, btrfs_driver::MountError> {
    btrfs_driver::Mount::repair_mirrors("scratch.img").await
}
```

For an array, pass separate disposable copies of **every** member to
`Mount::repair_paths` in any order. The newest copies must form an uninterrupted
prefix of the publication order. Stale copies must be valid and agree on the
immediately preceding commit.

- **Ordinary commit:** order copies by superblock offset, then ascending device
  ID. The first new copy must be the lowest device ID's primary. Other members
  can still have stale primaries.
- **Single-member log replay:** a complete new secondary and an intact old
  primary still pointing to the log allow `Mount::repair_mirrors` to finish
  publication. Repair uses the verified replay result, not a second replay.
  A torn primary does not qualify.

The driver checks both sets of roots and allocation indexes, reproduces the
superblock transition including any canonical zero-padded UTF-8 label change
and verifies all current data checksums and replica agreement. It flushes
every member before updating stale copies, preserves each device's identity
and flushes each copy separately. Current copies and generation stay unchanged.
Matching sets need no repair. Torn copies, damaged data, unrelated histories
and an invalid primary cannot be repaired this way.

## Verification

On Linux with `btrfs-progs`, run `cargo test -p btrfs-driver --test transaction`.
The tests compare independent `btrfs check --readonly --check-data-csum` and
`btrfs restore` results and cover aborts, multi-leaf trees, lock exclusion and
repeated commits. With `mkfs.btrfs --compress` and space for a 1 GiB image and
257 MiB source, add `-- --include-ignored` for compressed input and large
checksum trees. Library tests inject failed writes and flushes, including torn
superblocks. They do not establish hardware power-loss safety.

- [Native image check](VALIDATION.md#validate-an-offline-commit): verify the
  host file backend.
- [Linux transaction oracle](FUZZING.md#transaction-oracle): replay file and
  namespace operations on independently formatted filesystems, compare every
  batch and mount the driver image with Linux Btrfs.
- [Virtual block test](VALIDATION.md#linux): check FUSE writes to a claimed
  block device.
