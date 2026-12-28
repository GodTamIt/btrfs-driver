# Writes and transactions

This page is the reference for everything that changes a filesystem: writable
native mounts, offline edits through the Rust `Transaction` API, the features
those edits support, and what you can rely on when a commit fails. Read it
before you enable writes on a mount or open an image for editing.

> [!WARNING]
> **Use disposable media only. Writes change the supplied storage in place.**
> Keep an independent original, and never use live filesystems, personal data
> or untrusted images. Dedicate the storage to one driver until close, and
> supply every member from the same copy, with disjoint backing storage.
>
> Linux checks for overlapping partitions, images and loop-device views, but
> it can't detect every alias. Unix file locks are advisory, and no local lock
> excludes writers on other hosts.

## On this page

- **Use a writable mount:** [Mounted writes](#mounted-writes) covers the host
  adapters, buffering and durability, open handles and free space.
- **Edit offline with the Rust API:** [Offline image edits](#offline-image-edits),
  [Edit a file](#edit-a-file), [Stage namespace changes](#stage-namespace-changes),
  [Unix metadata](#unix-metadata) and [Inode flags](#inode-flags).
- **Work with specific features:** [Subvolumes and snapshots](#subvolumes-and-snapshots),
  [Compression](#compression), [Reflinks](#reflinks), [Quota groups](#quota-groups),
  [File defragmentation](#file-defragmentation) and [Data balance](#data-balance).
- **Check the limits:** [Eligibility and limits](#eligibility-and-limits),
  [Chunk growth](#chunk-growth), [Parity writes](#parity-writes) and
  [Extent tree v2](#extent-tree-v2).
- **Handle failures and recovery:** [Publication and failures](#publication-and-failures),
  [Tree log replay](#tree-log-replay), [Scrub and repair](#scrub-and-repair) and
  [Interrupted publication](#interrupted-publication).
- **Test the writer:** [Verification](#verification).

Most editing operations exist on both `Transaction` and `Mount`. A transaction
stages edits until you call `commit`, while a mount publishes them for you, as
described under [Publication and buffering](#publication-and-buffering).

## Mounted writes

Native mounts are read-only by default. Once you enable writes, regular files
support overwrite, append, zero extension, truncation and sync, and you can
create, rename and remove files and directories. Each host adds its own
constraints.

### Choose a host adapter

| | [FUSE](../crates/btrfs-fuse/README.md) | [WinFsp](../crates/btrfs-winfsp/README.md) | [FSKit](../crates/btrfs-fskit/README.md#writable-mounts) |
| --- | --- | --- | --- |
| Enable writes | `--write` | `--write` | `-W` |
| Storage | Images and explicit Linux block devices. Repeat `--member` for each additional member. | A complete set of exclusive images, or one lockable local volume covering one partition | One writable `FSBlockDeviceResource` |
| Exclusive use | The driver checks write protection and requests an exclusive kernel claim, which can't stop arbitrary raw writers. | Requires exclusive images or a lockable volume | Ensure it yourself. FSKit offers no independent lock query or hardware-cache control. |

What each adapter supports beyond the basics:

- **FUSE:** hard and symbolic links, rename with or without replacement,
  exchange, unlink, empty directory removal, Unix metadata, POSIX ACLs and
  `user.*` edits. Attribute and rename conditions are checked under the writer
  lock. Open regular files survive unlink or replacement. Open directories can
  be removed or replaced, and their handles then report a missing directory.
- **WinFsp:** select a writable subvolume by ID or use the default. Set
  access, last-write, creation and change times together. Writable EAs map to
  `user.*`. You can cancel a pending deletion until final cleanup removes the
  name. A POSIX delete removes an open file or empty directory at once. Whole
  disks, spanned volumes, forced dismounts, explicit security
  descriptors and arbitrary reparse edits are unsupported. The adapter can
  create relative symbolic links and WSL special files on eligible placeholders.
- **FSKit:** compound ownership, mode, size and time changes, binary `user.*`
  edits, [selected macOS attributes](../crates/btrfs-fskit/README.md#macos-attribute-names)
  and hard and symbolic links. Retained modes keep an unlinked file alive until
  final close. Open directories can't be removed.

### Control who can write

By default, host mount access controls who can write. If you want Linux to
enforce stored modes and POSIX ACLs, pass FUSE `--permissions`.

WinFsp can enforce [fixed credentials or a SID map](../crates/btrfs-winfsp/README.md#permissions)
through Windows security descriptors. FSKit can enforce [one fixed identity](../crates/btrfs-fskit/README.md#control-access).
The privileged Rust editor doesn't check the caller's credentials.

### Open a writable mount from Rust

`Mount::open_path` and `Mount::open_paths` hold one lease per member across
generations. To supply your own host resources, pass types implementing
[`WriteDevice`](../crates/btrfs-driver/src/device/exclusive.rs) to
`Mount::open_device` or `Mount::open_devices`. Their transfer granularity must
be a power of two no larger than 4 KiB.

### Publication and buffering

Native mounts batch ordinary changes by default, as disk filesystems do. That
covers file data, new names, renames, removals and attributes, so **check file
sync before relying on any of them.** A single application write can span
several requests, and a sequence of writes isn't atomic.

| Policy | Linux and Windows | FSKit | Rust |
| --- | --- | --- | --- |
| Publish before replying | `--write --sync` | `-W -Y` | The default for `Mount` |
| Batch in the driver | `--write --buffered` | `-W` or `-W -B` | `OpenOptions::batch_changes`, with `Mount::write_buffered` and `Mount::set_len_buffered` for data |
| Also allow host file writeback | `--write` on eligible mounts and handles | Not requested | Host-specific |

A batch publishes as one generation. After a crash the filesystem holds all of
it or none of it. A batch becomes durable at the first of these:

- a file or volume sync
- five seconds after the previous periodic sync, on native mounts
- a change that doesn't fit, or that always publishes before it returns
- on FSKit, a tenth of a second after the final close of a file that was open
  for writing
- unmount

Closing a file doesn't otherwise make it durable.

These changes always publish before they return, together with any batch
before them: `Mount::write` and `Mount::set_len`, reflinks, labels, quotas,
subvolume changes, moves of a nested subvolume and changes to synchronous
inodes. Eligible commits [continue in memory](ARCHITECTURE.md#offline-transactions),
while others reassemble the volume.

A change that was acknowledged can't be refused later. The mount therefore
batches one only while the data and metadata of the whole batch are certain to
fit. When space runs low, each change publishes before it returns, and
one that doesn't fit reports the error without affecting earlier ones. Volumes
with quota accounting never batch names or attributes.

Removing or shortening a file counts the metadata that describes its extents.
If that could be too much for the space left, the change publishes on its own,
so a heavily fragmented file can take one commit to remove. The first change to
a filesystem whose snapshots share metadata also publishes on its own.

Batched edits are visible before they publish:

- Appends and constrained writes resolve EOF under the writer lock. Like reads,
  seeks and metadata queries, they see staged bytes and length through all hard
  links.
- A resize can precede page writeback. Unwritten portions remain holes, and
  extending after truncation never restores discarded bytes.
- Lookups, listings and attribute queries see batched names, and a removed name
  stops resolving at once.
- Each change sets a file's timestamps when it is staged. Publishing the batch
  later doesn't move them.

Some operations end a batch early:

- `Mount::pin` publishes the batch first.
- If another change would exceed the staging budget, the mount publishes the
  batch and retries once.

### Host writeback

With [FUSE writeback](../crates/btrfs-fuse/README.md#kernel-writeback) or
[WinFsp writeback](../crates/btrfs-winfsp/README.md#windows-writeback), some
dirty pages are still held above the driver, and only a host file sync can
request them before the device barriers.

- **Linux** negotiates writeback and atomic truncation together, and falls back
  to driver buffering if either is unavailable. It supplies inode times
  separately from dirty pages, which leave them unchanged.
- **Windows** bypasses host caching for case-insensitive mounts and ineligible
  handles.
- **FSKit** `-W` can defer cached metadata writes until the resource barrier,
  while `-W -Y` uses synchronous metadata writes. Neither exposes writable
  physical mappings.

### When a flush fails

Check `sync` before dropping a mount. A failed flush, even one caused by
allocation failure, reports an error and blocks further I/O. Uncertain
publication, cancellation during commit or a failed reopen also fences the
mount. In each case, unmount and inspect a copy before proceeding.

### Open handles

To keep a regular file accessible after its last name disappears, pair
`Mount::retain_file` with `release_file`. Retention is ordered against
last-link removal and rejects stale handles. `create_open_file_masked` takes
the first reference at creation.

An unlinked file reports zero links, and its final release retires its inode
and data references. If the process exits first, the next writable open hides
the orphan, and the next mutation in that tree reclaims it. Snapshots omit
orphans without disturbing open handles in the source.

To prevent a directory's removal or replacement while it's open, pair
`Mount::retain_directory` with `release_directory`. The directory can still
move. Deleting a subvolume with an open file or directory returns
`WriteError::Busy`.

### Free space

There are two estimates of free space:

- **`Mount::available_data_bytes`** counts logical free space in existing data
  chunks, excluding superblock stripes and duplicate copies. Read-only and
  fenced mounts return zero. Pending writes deduct sector-rounded replacement
  runs until commit, though compression and reservation reuse can reduce the
  actual charge.
- **`Mount::estimated_free_bytes`**, which adapters use, also includes
  potential growth into unmapped physical intervals. `Volume::estimated_free_bytes`
  reads committed block group usage without importing the full allocation
  graph. It checks each group against the chunk map and the total against the
  superblock.

Both estimates project the current profile and stripe width, accounting for
DUP, replication, parity and superblock exclusions, and the limiting member
bounds growth. Fragmentation, quotas, mixed-group metadata, partial parity rows
and transaction limits can reduce usable capacity. Estimates neither reserve
space nor grant write access.

## Offline image edits

To edit an unmounted image, open a `Transaction`, stage your edits and commit
them. [Edit a file](#edit-a-file) walks through a complete example.

- `Transaction::open_image` opens one unmounted regular file.
- `Transaction::open_images` takes every member image exactly once, in any
  order.

Both reject device paths. The editor acts with the authority of the process
that owns the image. `Volume` and `ReadDevice` alone never permit writes.

### Select a tree

Each transaction edits one writable filesystem tree. To override the default,
use `OpenOptions::new().subvolume(id).open_transaction(path)` or
`open_transaction_images(paths)`. For a mount, use `open_writable_paths`.
Nested roots remain readable, but writing to them requires a separate open.

Numeric IDs can be reused after deletion and reopen. To select the same local
tree by UUID, use `OpenOptions::new().subvolume_uuid(volume.subvolume_uuid())`.
A missing UUID never selects the default.

### Set the label

`tx.set_label(label)` stages up to 255 UTF-8 bytes without NULs, and an empty
string clears the label. `tx.label()` sees the edit, while `tx.base().label()`
keeps the original. Commit updates every superblock copy without renaming a
subvolume or mount point.

On a mount, `Mount::set_label` publishes immediately and
`Mount::current_label` reads the published label. `Mount::label` retains the
name at open for host interfaces that borrow its bytes.

## Edit a file

The easiest way to try the editor is on a scratch image. Create an isolated
fixture on Linux:

```sh
scratch=$(mktemp -d /tmp/btrfs-edit.XXXX)
truncate -s 256M "$scratch/scratch.img"
mkfs.btrfs -m dup -d single "$scratch/scratch.img"
```

Then pass the image path to this function:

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

While the transaction is open, you see both the staged and the original state:

- `tx.lookup(parent, name)` and `tx.entries(parent)` use the staged directory.
- `tx.read` sees edits through all hard links.
- `tx.base()` sees the original generation.
- In an offline transaction, handles survive rename but not removal of the
  last name.

To discard all edits, call `tx.abort()` or drop the uncommitted transaction.
An overwrite replaces whole sectors without reading what they held, even if
their copies are damaged. A sector that it covers only in part must still pass
verification, because the rest of it gets a new checksum.

A failed staging operation leaves earlier successful edits intact, so if you
want an all-or-nothing batch, propagate each error before `commit`. After
commit, reopen and obtain new handles.

### Creation and overwrite

- **`Transaction::create_with_attributes` and `Mount::create_with_attributes`**
  create a file, directory or symlink with Unix ownership, permissions and
  timestamps. A nonzero initial length means sparse zeros, not preallocation.
  The parent's default ACL can restrict permissions.
- **`Transaction::create_with` and `Mount::create_with`** take `CreateOptions`
  to commit `user.*` attributes and a file reservation with the first name.
  The file starts at length zero, and directories can't reserve data.
  Validation of combined attribute buckets, including inherited ACLs and
  compression, happens before any namespace change.
- **`Transaction::overwrite_file` and `Mount::overwrite_file`** atomically
  truncate to zero, replace all reservations including those past EOF and
  apply `user.*` edits. The inode and links survive. The replacement
  reservation starts at zero without extending EOF.

### Sparse ranges and reservations

Use these operations to clear or reserve ranges of a file:

| Operation | Rust | FUSE `fallocate` flags |
| --- | --- | --- |
| Clear bytes without changing EOF | `tx.punch_hole(id, offset, len)` | `PUNCH_HOLE \| KEEP_SIZE` |
| Reserve unwritten sectors | `tx.preallocate(id, offset, len, keep_size)` | None or `KEEP_SIZE` |
| Clear and reserve | `tx.zero_range` with the same arguments | `ZERO_RANGE` with or without `KEEP_SIZE` |

- **Punching** drops fully cleared sectors and rewrites retained edge bytes.
  Past EOF it releases fully covered `KEEP_SIZE` reservations without extending
  the file.
- **Zeroing** verifies discarded sectors and preserves partial-sector
  neighbors.

On a mount, `Mount::preallocate_tail` reserves whole sectors after the last
allocated sector without extending EOF. It rejects trailing sparse gaps. For
temporary reservations, retain ownership until `Mount::release_tail`, which
rechecks EOF under the writer lock and frees only unused whole sectors beyond
it.

Under the hood, short payloads can stay inline, while larger writes use
checksummed runs of up to 128 KiB. Unrelated extents keep their addresses.
Writes beyond EOF leave a zero-filled gap with whole intervening sectors
unallocated. Truncation drops excess reservations and discarded bytes, even
after re-extension.

Without `NO_HOLES`, zero-address extent items describe gaps without using
data space. The driver checks coverage before editing and fills missing
intervals when packing changed trees.

Unwritten ranges read as zeros and have no data checksums. A reservation can
extend past EOF without changing length and can contain both written and
unwritten slices. The driver checks coverage per slice, keeps the allocation
until its last reference disappears and uses copy-on-write for shared or
sliced reservations.

A first write can reuse private reserved sectors, but metadata, staging and
copy-on-write space for existing written bytes are still required. On RAID5/6,
preallocation and zeroing work with either write policy. With whole-row
writes, a first write needs a fresh row. See [parity writes](#parity-writes).

## Stage namespace changes

- `create_dir` and `create_file` take numeric UID, GID and the low nine
  permission bits.
- `hard_link` adds a name to a non-directory inode, including a symlink itself
  rather than its target.
- `symlink` stores a raw, nonempty Unix target of up to 2,048 bytes without
  NULs. `read_link` returns it without following it.
- `rename` can replace another non-directory or an empty directory of the
  same kind. Moving a directory into itself or a descendant fails.
- `unlink` never follows a link. `remove_dir` requires an empty directory.

### Extended attributes

`set_xattr` and `remove_xattr` change only `user.*` attributes on files and
directories. To apply an atomic list of distinct names and binary values, use
`edit_xattrs`:

- In `XattrEdit::value`, `None` requires removal and `Some(&[])` stores an
  empty value.
- A deletion of a missing name rejects the whole list.

`get_xattr` distinguishes an empty value from an absent one.

Colliding hashes share a packed item. Each item, including every name in a
collision or hard-link bucket, must fit one leaf. Attributes consume metadata
space, not the file staging budget.

## Unix metadata

`tx.set_attributes(id, attrs)` applies the supplied `SetAttributes` fields
together. If resizing fails, mode, ACL, UID, GID and timestamps stay unchanged.

- An explicit modification time overrides a simultaneous resize, and a later
  write updates it again.
- `SetAttributes::created` and `SetAttributes::changed` restore birth and
  change times, even during a resize. An all-zero birth time denotes absence
  and can't be set.
- File type can't change.

### Access ACLs

`tx.set_access_acl(id, Some(bytes))` installs a Linux POSIX access ACL, and
`None` removes it. The mode reflects owner, mask (or the owning group if there
is no mask) and other. `chmod` changes those classes but preserves named
entries.

The writer doesn't enforce ACLs itself. FUSE `--permissions` delegates
enforcement to Linux.

### Default ACLs

`tx.set_default_acl(dir, Some(bytes))` sets a directory's inheritance
template.

- New files and directories inherit it, filtered by the requested mode.
  Directories also inherit the unfiltered template for their children.
- Symlinks, hard links and renames don't inherit ACLs.
- Removing the template with `None` leaves existing children unchanged.
- FUSE applies umask only when there is no template.

## Inode flags

Read `Metadata::flags` for user-visible Btrfs flags. On a transaction or
writable mount, `set_file_flags` changes these:

- `SYNC`
- `DIR_SYNC` (directories only)
- `NO_DUMP`
- `NO_ATIME`
- `COMPRESS`

`Mount::update_file_flags` applies a mask under the writer lock, so it
preserves flags the host can't represent. No-COW state is visible but can't be
changed.

Synchronous inodes bypass driver buffering, but explicit transactions still
need `commit` for durability. Mounts don't update access times on reads.
Enabling `COMPRESS` selects zlib, and disabling it removes the explicit codec.
Other flag edits preserve compression properties and preallocation hints.

### Immutable and append-only files

`Transaction::set_protection` replaces `IMMUTABLE` and `APPEND`. Pass
`FileFlags::empty()` to clear both. Immutable takes precedence. A trusted host
can also call `Mount::set_protection_flags` to replace both bits together with
`NO_DUMP`. These are privileged operations, separate from `set_file_flags`.

- For append-only files, use `Transaction::append` or
  `WritePosition::Append`. Explicit offsets fail, even at EOF.
- Append-only directories allow new names but not removal, replacement or
  exchange.
- A protected subvolume root can't be renamed or deleted through its parent.

## fs-verity

Commit the file's data before calling `Transaction::enable_verity`. Choose
`VerityAlgorithm::Sha256` or `Sha512`, a block size (usually 4096 bytes) and
up to 32 salt bytes. The unsigned descriptor, Merkle tree, inode flag and
volume feature bit publish together. The tree must fit the staging budget.
Protected files can't be edited, even through an alias.

`Volume::measure_verity` and `Mount::measure_verity` return the descriptor
digest, or `None` for an ordinary file. Compare the digest with a trusted value:
verification alone doesn't authenticate who supplied the descriptor. Reads
verify decoded blocks against the Merkle root, including holes and a padded
last block. Embedded signatures aren't authenticated. Enablement is a Rust
transaction operation, not a mounted ioctl.

## Subvolumes and snapshots

Use `Transaction` or `Mount` to manage nested roots and change the default
subvolume. From the command line, use [`btrfs-admin`](ADMIN.md#subvolumes-and-snapshots)
offline or [on a mount](ADMIN.md#manage-a-mounted-filesystem). There are no FUSE
ioctls for this. A mount publishes each operation separately, and changing the default affects future opens only. If
the default is read-only, select the top level (ID 5) explicitly:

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
  can't replace another root or move a snapshot stub.
- `delete_subvolume` removes the named tree and **all its files**. It rejects
  the default root and trees containing live subvolumes.
- `set_subvolume_read_only` changes another tree's flag, never that of the
  selected tree or top level.

### List subvolumes

`Volume::subvolumes` and `Mount::subvolumes` list the selected root and live
descendants in raw path order. The walk follows the root index rather than
enumerating each tree. It traces containing directories back to the parent
root and verifies each name by forward lookup.

The containing tree ID differs from the snapshot source UUID, which survives
source deletion. The [offline commands](ADMIN.md#subvolumes-and-snapshots) use
the same identities.

### How snapshots work

Commit pending data edits to linked files before taking a snapshot.
`Mount::snapshot` publishes the driver's pending batch first. A snapshot uses
the staged namespace, excluding removed and open-unlinked inodes, and nested
roots become empty stubs. The reader follows the chain of source UUIDs and
rejects cycles.

Snapshots copy metadata, including inline data, and add direct references to
written extents and unwritten reservations. Overwrites preserve other roots'
bytes and holes. Each new tree's name and file records consume memory until
commit, even when all data is shared.

Linux snapshots can share internal nodes or leaves. For those, the first
mutation repacks affected trees into private metadata, so even small edits can
require extra space.

- The driver verifies incoming edges against physical parents, including
  references left by deleted sources.
- Root and parent-address references can be inline or keyed.
- A shared parent contributes one edge per child, but quotas count all
  reaching trees.
- Unchanged read-only siblings keep their contents, UUIDs and change times.

## Compression

The policy in effect at commit applies to staged runs on regular files.
Changing the policy alone never rewrites stored data. Choose a hint or an
explicit property on a file or directory:

- **`tx.set_compression(id, true)`** requests compression, and `false`
  requests uncompressed data. This setter rejects an existing
  `btrfs.compression` property. With a bare `COMPRESS` hint, the writer prefers
  Zstandard, then LZO, then zlib.
- **`tx.set_compression_codec(id, Some(codec))`** sets `zlib`, `zstd` or
  `lzo`. Zstandard and LZO require their filesystem features. Pass `None` to
  remove the property.
- **`tx.set_compression_property(id, Some(CompressionProperty::Disabled))`**
  stores `none`. To distinguish an explicit property from a bare hint, read
  `compression_property` on the transaction, mount or volume.

New files and directories inherit explicit codecs, but a disabled property
passes on only the no-compression hint. Inheritance doesn't affect existing
children or cross a new subvolume boundary. The driver prepares inherited
properties and ACLs together before inserting the child.

New inline items and runs that can't save a whole sector stay uncompressed.
Editing a compressed slice verifies the full stored stream and rewrites only
the intersected file extent, not other slices of the allocation.

## Reflinks

Reflinks share stored data between files. Use distinct regular files with
checksummed COW data and no pending data edits. The destination must be
writable in the selected tree, but the source can belong to a nested root,
including a read-only snapshot.

### Clone a file

`tx.clone_file(source, destination)` requires an empty destination without
reservations. It copies inline records and shares stored extents, including
compressed data and unwritten reservations up to sector-rounded EOF.

- Reservations entirely beyond EOF stay private.
- Cloning doesn't copy ownership, permissions, timestamps or attributes.
- Later writes to either file are private.

To restore from a sibling tree offline, use
`tx.clone_file_from(tree_id, b"docs/file", destination)`. The path starts at
that root and can't follow symlinks, cross subvolumes or contain dot
components.

### Clone or deduplicate a range

`tx.clone_range(src, src_offset, dst, dst_offset, len)` replaces a destination
range.

- Align both offsets and the length to sectors.
- A partial last sector must end at source EOF and reach or extend destination
  EOF.
- Leaving a gap beyond the old destination EOF requires that EOF to be sector
  aligned.

Source holes clear destination bytes, and shared reservations read as zeros.
Partial inline copies are unsupported. `Mount::copy_file_range` and FUSE
`copy_file_range` clip requests at source EOF. FUSE doesn't implement
`FICLONE`.

`tx.deduplicate_range(src, src_offset, dst, dst_offset, len)` verifies and
compares decoded bytes before sharing any allocations. A mismatch returns
`false` without changing references.

- Use the clone alignment rules, but end a partial final sector at both EOFs.
- Inline records and unwritten reservations are ineligible.
- Extent boundaries, stored lengths and codecs can differ.
- Common holes need no I/O.

`Mount::deduplicate_range` holds the writer lock through comparison and
publication. FUSE doesn't implement `FIDEDUPERANGE`.

### How shared extents are counted

Slices of one mapping share a reference count. References that exceed inline
space use extent-tree items keyed by a hash of root, inode and mapping offset.
Hash collisions are unsupported.

Partial writes, punches and truncation keep unaffected uncompressed sectors in
place. Other references and checksums survive removal of one slice, and the
whole allocation stays charged until its last slice disappears.

## Quota groups

`Volume::quotas` and `Mount::quotas` return stored counters, limits and direct
parents, or `None` for a missing tree. **Check `consistent` before relying on
a report.** Fixed-credential readers can't inspect filesystem-wide quotas.

Writable opens recompute accounting from the verified extent graph, including
shared nodes and leaves. Active rescans, inconsistent counters and unsupported
limit flags prevent writable open. To rebuild the counters offline, use
`Transaction::rescan_quotas` or [`quota-rescan`](ADMIN.md#rescan-quotas).

### Choose an accounting mode

Choose one mode on `Transaction` or `Mount`:

| | Full | Simple |
| --- | --- | --- |
| Enable with | `set_quotas_enabled(true)` | `enable_simple_quotas()` |
| Existing allocations | Included | Exempt if made before the enable generation |
| Who is charged | Each referencing group counts an allocation once, regardless of reflinks or hierarchy paths. | Later data stays charged to its original owner until the last reference disappears, even if only a snapshot uses it. |
| Deleting a subvolume | Removes its level-zero group | Leaves its group as a space holder. Remove it once all charges are released. |

With full quotas, an allocation is exclusive if every referencing subvolume
belongs to the group. Charges include filesystem metadata, reservations and
stored compressed bytes, but not extra replicas. Creating a subvolume adds its
level-zero group, so set limits in the creation transaction if you need them.
New subvolumes don't inherit higher-level memberships.

Simple quotas set the incompatibility bit and require Linux 6.7 or newer. The
driver checks owner records against counters and preserves them across clones.

Disable quotas before switching modes.

> [!WARNING]
> **`set_quotas_enabled(false)` removes the entire quota tree**, including all
> groups, owner records and limits.

### Build a hierarchy and set limits

Use `create_qgroup` and `remove_qgroup` for higher-level groups. Removal
requires an empty group without parents. `set_qgroup_parent(child, parent, assigned)`
changes membership, and parents must have a higher level. Each commit accounts
for the resulting hierarchy.

`Transaction::set_quota_limits` and `Mount::set_quota_limits` take a `QgroupId`
and optional referenced and exclusive byte limits, where `None` clears a limit.
Lowering a limit below usage never removes data. A commit that would increase
usage above the limit fails before writing with `WriteError::QuotaExceeded`
(`EDQUOT` on FUSE).

## File defragmentation

On a mount, `Mount::defragment_range` publishes each batch separately, so
loop and resume at the returned end:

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

Concurrent writers can change the range between batches.

`Transaction::defragment_range(id, start..end)` stages one run of adjacent
written extents smaller than 128 KiB when repacking reduces the item count.
Only complete items in the range qualify. Holes, inline prefixes and
preallocation stay in place. Each batch must fit the
[staging budget](#memory-and-space).

Defragmentation verifies the bytes, preserves EOF and modification time and
applies the file's compression policy. Rewriting shared ranges can increase
space usage, because other references survive.

## Data balance

To remove one underused data group from an unmounted image set, use
[`btrfs-admin --write balance`](ADMIN.md#balance-data-groups) or
`Transaction::balance_images`. To choose a budget in Rust, call
`OpenOptions::balance_images` after `staging_bytes`.

- A zero usage threshold selects only empty groups.
- For live data, the staging budget applies to stored bytes, including sector
  padding.
- Unwritten reservations move without consuming this budget.

The driver reserves space outside that group, verifies the original stored
bytes and redirects every file extent, including snapshot references. A shared
allocation moves once. No stripe of the retiring group is reused in the same
publication. Metadata and system groups must have room for the replacement
indexes.

To [relocate or convert](ADMIN.md#move-or-convert-a-group) a data, metadata,
system or mixed group without removing its logical range, use
`OpenOptions::balance_group_images`. An interrupted balance requires the
original stripes to remain readable for [recovery](#interrupted-publication).

## Eligibility and limits

The writer accepts only layouts it can verify and edit safely. If an image
fails writable open, check the requirements below.

### Devices and layout

- **Members:** supply each member with at least its formatted capacity, the
  same superblock locations as the formatted size, and at least
  two valid superblocks. Members can be missing only with an explicit
  [degraded open](BRINGUP.md#degraded-writes). All copies must agree on the commit. Pending logs
  require [explicit replay](#tree-log-replay).
- **Trees:** use clean trees with no relocation in progress. [Received roots](REPLICATION.md)
  must be read-only with unique received UUIDs. Legacy and skinny metadata
  extents are supported, including legacy records retained after an upgrade.
- **Profiles:** system, metadata and data profiles can differ. Supported
  profiles are SINGLE, DUP, RAID0, RAID1, RAID1C3, RAID1C4, RAID10, RAID5 and
  RAID6. Mixed data and metadata groups require equal node and sector sizes.
  Both classes draw from one reservation pool and consume reported free data
  space.
- **Space tracking:** the block group index can be separate or part of the
  extent tree. Use a valid free space tree or disable the space cache. V1 cache
  records and invalid v2 trees fail writable open.
  - Without a cache, verified extent and block group indexes determine gaps.
  - With a tree, each group can use extents or bitmaps. The driver
    reconstructs intervals from live allocations, checks every bitmap bit and
    publishes the smaller representation per group.

### Data checksums

Writable array assembly, [log replay](#tree-log-replay) and interrupted
publication recovery require a verifiable checksum policy for every external
data allocation. Array opens check all live checksummed sectors, mirrored
copies and parity positions covering checksummed data or metadata. Mounted
writers do this once per lease set, not after each commit.

On one device, an uncompressed `NODATASUM` file need not prevent unrelated
edits. The driver accounts for its mappings and checks that the allocation has
neither checksums nor checksummed owners. You can read the file, but not edit
the inode, clone its data or send it, because that would give unverified bytes
a new checksum.

A mounted read returns the first readable copy and can't detect damage.
`Volume::unverified_reads()` counts these reads. `Transaction::read` requires
all mirrors to agree instead.

### Memory and space

The file staging budget defaults to **8 MiB per transaction**. To change it:

| Interface | Setting |
| --- | --- |
| Rust | Pass a byte count of at least 1 MiB to `OpenOptions::staging_bytes`. |
| FUSE or WinFsp | `--staging-mib N`, a positive whole number of MiB |
| FSKit | `-T=N` with `-W`, a positive whole number of MiB |

The driver allocates memory as needed. Large batches can exhaust RAM or leave
too little space for publication, and parity, padding and metadata need
additional space.

The budget covers staged bytes, including the unchanged edges of touched
sectors and any compressed frames that need rewriting.

- Two distant page updates don't stage the data between them.
- Whole-sector holes cost no data space.
- Truncation need not stage bytes past the new EOF.
- Each new data run needs contiguous space.
- New metadata must fit before old space becomes reusable.

The writer keeps records for all trees, including shared snapshots, in RAM.
The checksum index shares packed bytes with retained leaves. For one active
skinny extent index with inline references, layout adds temporary records to
the existing map rather than cloning every file reference. Sharded indexes,
legacy metadata or references that spill into separate items require a copy.

The writer walks every level and balances pointers above changed and
retained leaves. Unchanged child groups keep their node, address and
generation, but splits and merges can affect siblings beyond the edited path.

- Trees must fit in eight on-disk levels.
- Allocation and free-space indexes must account for their own blocks.
- An inconsistent layout fails before writing.

A level-one extent tree can report one node less than the verified walk after
a same-generation leaf split. Only the current extent root with a leaf from
that generation qualifies, and block references, group charges and superblock
totals must match the walk. The next commit records the exact replacement size.

### Inodes and names

The writer supports regular files, directories, inline symlinks and inert
special inodes without data extents. To create a special inode, call
`Transaction::mknod` or `Mount::mknod` with Unix type and permission bits:

- Pass `None` for pipes and sockets.
- Pass `Some(DeviceNumber { major, minor })` for character and block devices.

This creates metadata only. The driver never opens a device, socket or FIFO
from the image. **Use `nodev` on subsequent Linux mounts.**

The writer checks directory sizes, parentage, link counts, hash buckets,
directory indexes and ordinary and extended inode references. With `extref`,
new hard links use a parent-seeded hash bucket when the ordinary reference
item fills. Noncanonical index layouts are unsupported.

Protected inodes, set-ID files and invalid default ACLs can prevent edits or
writable open. Only explicit ACL or mode edits change access ACLs.

## Chunk growth

If a data or metadata reservation can't fit, the writer can append chunks in
the same transaction. The requested class needs a uniform profile, though
mixed groups can grow for either class. Growth doesn't resize the filesystem
or change the system chunk array. [Resize](ADMIN.md#resize-a-device) changes
the formatted capacity separately.

- The highest-addressed group of the class supplies stripe order, width and
  redundancy. With spare members, the allocator prefers devices with
  room for a full group, then those with more free space. DUP keeps both
  copies together. Other profiles use distinct members.
- Each member uses the first aligned gap between physical extents or at the
  end of the device that fits the chosen span. DUP needs two adjacent spans.
- The target is a tenth of the filesystem, between 32 MiB and 1 GiB for data or
  256 MiB for metadata. Very wide arrays get at least 1 MiB per data column.
- The smallest of the participating members' largest gaps limits one group.

Data grows first. For metadata, the planner retries placement with each new
group added to the same pool. The new chunk tree must fit existing system
groups. The planner verifies the expanded map and device extent index before
placing data, and if any write or reservation can't fit, planning fails before
transfer.

A mount that [batches changes](#write-policies) grows earlier. A publication
adds a chunk if:

- a change no longer fits the open batch. The chunk is of the class that ran
  short.
- it leaves less free space for data than it used.

Readers keep the old map until publication. `Mount::available_data_bytes`
counts only committed groups, so projected capacity doesn't guarantee growth.

During recovery, a member can lack a copy from one generation. The driver
checks each surviving allocation counter against that generation's chunk tree
and reproduces appends in order from the previous maps. Final chunk and device
records must match exactly.

## Parity writes

RAID5 and RAID6 writes require all members and at most 255 data stripes per
row. The planner prefers entirely free rows clear of reserved superblock
stripes, zeros unused sectors and computes P or P/Q before writing.

By default, first writes can reuse private reservations and new allocations
can fill gaps in partially occupied data-only rows. The planner verifies
live data and the old P/Q equations at each affected sector position, merges
changes, and updates parity without rewriting unchanged live sectors.
Metadata, mixed groups, discard and ordinary evacuation still use whole rows.
To require wholly free rows for file data too, use
`OpenOptions::full_stripe_writes` or `--full-stripe-writes` on FUSE or WinFsp.

> [!WARNING]
> With partial writes enabled, a crash or I/O failure can leave stale parity
> protecting previously committed data, even if no superblock changed. Keep
> all members and scrub after any interruption before relying on redundancy.
> A subsequent member failure can cause data loss.

## Extent tree v2

The [extent tree v2](BRINGUP.md#extent-tree-v2) editor checks placement of
extent, checksum and free-space items before combining indexes. It preserves
unused sibling roots and reserves blocks independently per active sibling.

- Packed checksum runs split at selector boundaries.
- New groups inherit the selector and stripe order of the last group in their
  class. Recovery repeats that choice against the previous generation.
- Device extent records point into the chunk tree.
- Backup slots leave legacy extent and checksum pointers empty.
- Mounted publication rebuilds routing before the next edit.

## Publication and failures

**Every member flushes before any superblock is published.** Success returns
the published generation, and an empty commit returns the original generation
without writing. If a commit fails, this is what you can rely on:

| Outcome | What the caller can rely on |
| --- | --- |
| Abort or planning failure | No bytes have changed. |
| `WriteError::Io` | Free or unwritten sectors can contain new bytes. Old roots still refer to committed data. |
| `WriteError::Indeterminate` or cancelled commit | The new generation may be visible. A submitted worker can still hold the lock. Do not retry blindly. |

After an uncertain result, wait for the exclusive lock to drop and inspect a
copy read-only. A reader can select a valid mirror, but the writer rejects
divergent commits.

> [!WARNING]
> Publication is not atomic across members: an interruption can leave valid
> but different generations that prevent ordinary assembly. **Never repair one
> array member in isolation.** See [Interrupted publication](#interrupted-publication).

### How a commit is published

The editor checks both directions of the chunk/device map and compares live
extents with allocation and free-space indexes. It plans the entire commit
before writing. New data and tree blocks use free space, except for first
writes to private unwritten sectors of the same file. Striped writes update
each fragment and all replicas.

Ordinary commits write and flush all primaries before secondary copies, while
[tree log replay](#tree-log-replay) publishes the secondary first. Each copy
gets its own barrier, except on a mount that batches changes. There, a commit
that keeps the chunk map and members returns once every primary is durable:

- The next commit's first barrier covers the backups before a primary changes,
  so a torn write can never damage both.
- `Mount::checkpoint` waits for them. Native adapters call it every five seconds
  and at unmount.

Durability depends on the host filesystem and storage honoring flushes.

## Tree log replay

A pending log blocks writable open by default. To replay it, work on a
disposable copy:

| Interface | Option |
| --- | --- |
| FUSE or WinFsp | `--write --replay-log` |
| FSKit | `-W -R` |
| Rust | `OpenOptions::new().replay_log()` |

To replay without mounting:

```sh
btrfs-admin --write replay -- copy.img
```

Replay commits before the mount or transaction returns. **Aborting the returned
transaction doesn't undo replay.** The flag has no effect on a clean image.
Don't combine it with read-only log inspection.

### What replay supports

Replay requires one member, `NO_HOLES`, no quotas and a log for the selected
subvolume only. The primary must name the log, and all other superblocks must
agree on the underlying commit without a log.

Replay handles these when the log supplies every surviving byte:

- Ordinary overwrites, appends, file creation and truncation.
- Adding `user.*` attributes to files with no existing attributes.

Each file needs one ordinary inode reference. A new file's inode number and
directory index must match the next available pair. Renames, partial
truncations, special flags, compressed or shared logged allocations and
unknown records fail replay. For other logs, use Linux on a separate copy.

### How replay works

Replay first runs a full scrub of the committed allocations, and unchecked data
or a failed scrub prevents replay. The allocator protects log trees and logged
extents until publication. Every logged external sector needs a matching log
checksum, including final-sector padding. Replay adopts verified data, rebuilds
allocation and checksum records and clears the log pointer in the new copies.
If validation fails, the image stays untouched.

To protect the only log pointer, replay writes and flushes the new secondary
before replacing the primary, then updates any remaining backup. After an I/O
error, inspect a separate copy before retrying. If the new secondary is
complete and the old primary intact, [mirror repair](#interrupted-publication)
can finish publication.

## Scrub and repair

Scrub checks stored data against its checksums without writing. Repair then
fixes what it can from a verified mirror or parity.

### Scrub

`Volume::scrub_image` opens one stable member read-only. For a complete set in
any order, use `Volume::scrub_paths`. Both require an editable layout with
matching superblock and metadata copies, and metadata errors stop the scan.

```rust
async fn inspect(path: &str) -> Result<bool, btrfs_driver::Error> {
    let report = btrfs_driver::Volume::scrub_image(path).await?;
    Ok(report.is_clean())
}
```

**Check `ScrubReport::is_clean()` even on success.** The report counts
physical data read and checksum errors, including failures hidden by mirror
retries.

- Checksums cover stored bytes, not decompression or application validity.
- Shared extents count once.
- Unwritten sectors have no checksums.

RAID5 and RAID6 scans count P and Q separately where sectors cover written data
or live metadata. A parity mismatch can't identify the bad member. The report
distinguishes checksum-verified reconstructions from unrecoverable data.

### Repair data

For repair, work on **separate disposable copies of every image**.
`Transaction::repair_data(path)` and `Transaction::repair_data_images(paths)`
take exclusive leases and rescan. Repairs use a verified mirror or parity
reconstruction that passes the data checksum. P/Q can be regenerated only if
no data lane needs reconstruction.

The driver scrubs a read-only preview of all corrections. Any of these prevents
all writes:

- An unreadable sector.
- Conflicting valid copies.
- No verified data.
- An exhausted repair budget. The default is 8 MiB. To set a different maximum
  in physical bytes, use `Transaction::repair_data_images_with_budget`.
- Any remaining error.

Success flushes every device, scrubs again and returns the number of physical
sectors replaced without changing the generation.

> [!WARNING]
> Repair is not atomic, and an interruption can leave partial changes. Never
> retry on the assumption that nothing changed.

Reads and writable opens never repair data.

## Interrupted publication

A mount that [batches changes](#publication-and-buffering) doesn't wait for the
backup superblocks before a sync returns, so a power loss can leave them one
commit behind. Mount again with batching enabled, which is the default for the
native adapters. It accepts such a backup if the primary still names that
commit's roots. Opening writes nothing. The next commit first rewrites the
backup and waits for it.

Other writable opens never repair metadata. If a commit stopped **between
complete superblock writes**, work on a separate disposable copy:

```rust
async fn recover() -> Result<u64, btrfs_driver::MountError> {
    btrfs_driver::Mount::repair_mirrors("scratch.img").await
}
```

For an array, pass separate disposable copies of **every** member to
`Mount::repair_paths` in any order. The newest copies must form an
uninterrupted prefix of the publication order, and stale copies must be valid
and agree on the immediately preceding commit.

- **Ordinary commit:** order copies by superblock offset, then ascending device
  ID. The first new copy must be the lowest device ID's primary. Other members
  can still have stale primaries.
- **Device addition:** all copies on the new member precede the ordinary
  sequence on existing members. If the new member has incomplete copies,
  check the original set separately: none of its superblocks should have
  changed. Never join a partially initialized device to a writable set.
- **Device removal:** supply the removed member along with the others. Its
  superblocks never receive the new generation, and repair clears them after it
  updates the remaining members.
- **Single-member log replay:** a complete new secondary and an intact old
  primary still pointing to the log allow `Mount::repair_mirrors` to finish
  publication. Repair uses the verified replay result, not a second replay.
  A torn primary doesn't qualify.

Matching sets need no repair. Torn copies, damaged data, unrelated histories
and an invalid primary can't be repaired this way.

### How mirror repair works

The driver checks both sets of roots and allocation indexes. It reproduces the
superblock transition, including any canonical zero-padded UTF-8 label change,
and verifies all current data checksums and replica agreement. If only backups
lag and the old blocks have been reused, the roots recorded in the primary take
the place of the old generation. The driver then flushes
every member before updating stale copies, preserves each device's identity
and flushes each copy separately. Current copies and the generation stay
unchanged.

## Verification

On Linux with `btrfs-progs`, run `cargo test -p btrfs-driver --test transaction`.
The tests compare independent `btrfs check --readonly --check-data-csum` and
`btrfs restore` results and cover aborts, multi-leaf trees, lock exclusion and
repeated commits.

With `mkfs.btrfs --compress` and space for a 1 GiB image and 257 MiB source,
add `-- --include-ignored` for compressed input and large checksum trees.
Library tests inject failed writes and flushes, including torn superblocks,
but they don't establish hardware power-loss safety.

Further checks:

- [Native image check](VALIDATION.md#validate-an-offline-commit): verify the
  host file backend.
- [Linux transaction oracle](FUZZING.md#transaction-oracle): replay file and
  namespace operations on independently formatted filesystems, compare every
  batch and mount the driver image with Linux Btrfs.
- [Virtual block test](VALIDATION.md#linux): check FUSE writes to a claimed
  block device.
