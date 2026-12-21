# Image administration

`btrfs-admin` checks and edits Btrfs images without a native mount. Reach for it
to inspect, repair or reorganize a filesystem image offline, or to [manage
subvolumes while it's mounted](#manage-a-mounted-filesystem). This page covers
each of its commands, plus the TRIM and discard options of the writable mounts.

> [!WARNING]
> Use disposable copies of trusted, unmounted images only, and keep the
> originals separate. Never pass disks, partitions, symbolic links or live
> images.

## Build the tool

`btrfs-admin` needs no WinFsp, FSKit or FUSE runtime. Build it from the
workspace root:

```sh
cargo build --locked -p btrfs-driver --bin btrfs-admin
```

## Command overview

Every invocation has the form
`btrfs-admin [--root ID] COMMAND -- IMAGE [IMAGE ...]` and performs one
operation.

| Command | Needs `--write` | Purpose |
| --- | --- | --- |
| [`check`](#check-the-namespace) | No | Walk the namespace and verify its metadata. |
| [`check --allocation`](#check-allocation-metadata) | No | Walk all of the editor's metadata, including allocation and free space. |
| [`scrub`](#scrub-stored-data) | No | Verify stored data and parity against checksums. |
| [`list`](#subvolumes-and-snapshots) | No | List subvolumes, optionally with `--recursive`. |
| [`label`](#read-or-change-the-label) | No | Print the filesystem label. |
| [`replay`](#replay-a-pending-log) | Yes | Replay a supported single-device tree log. |
| [`repair-data`](#repair-data-and-parity) | Yes | Replace damaged data sectors and rebuild parity. |
| [`label NAME`](#read-or-change-the-label) | Yes | Set or clear the label. |
| [`quota-rescan`](#rescan-quotas) | Yes | Recompute quota counters. |
| [`create`](#subvolumes-and-snapshots) | Yes | Create an empty subvolume. |
| [`snapshot`](#subvolumes-and-snapshots) | Yes | Snapshot a tree by ID. |
| [`move`](#subvolumes-and-snapshots) | Yes | Move a subvolume or snapshot within its containing tree. |
| [`set-default`](#subvolumes-and-snapshots) | Yes | Select the tree for default opens. |
| [`set-read-only`, `set-writable`](#subvolumes-and-snapshots) | Yes | Change a tree's read-only flag. |
| [`delete`](#subvolumes-and-snapshots) | Yes | Delete a subvolume and all its files. |
| [`add-device`](#add-a-device) | Yes | Add an all-zero image to a complete set. |
| [`remove-device`](#remove-a-device) | Yes | Move all stripes off a member and drop it from the set. |
| [`rebuild`](#rebuild-a-missing-device) | Yes | Recreate missing members from the surviving images. |
| [`resize`, `resize-into`](#resize-a-device) | Yes | Change formatted capacity or migrate an intact member to a blank image. |
| [`balance`](#balance-data-groups) | Yes | Free one data block group or [move a group to fresh stripes](#move-or-convert-a-group). |
| [`convert`](#move-or-convert-a-group) | Yes | Change the profile of one group. |
| [`discard`](#discard-free-image-space) | Yes | Return free image space to the host. |
| [`clone`](#restore-and-deduplicate-files) | Yes | Restore a file from another tree without copying data. |
| [`dedup`](#restore-and-deduplicate-files) | Yes | Share the data of two identical files. |
| [`repair-mirrors`](#recover-an-interrupted-superblock-publication) | Yes | Finish an interrupted superblock publication. |

## Rules for every command

`btrfs-admin` trusts you to hand it the right files, because nothing scans for
devices, checks for mounts or dismounts a volume. So:

- **Paths:** put `--` before the image paths. Use a private directory and keep
  paths and backing files stable until the command exits.
- **Members:** supply every member exactly once, in any order, from the same
  copy of the filesystem. Only [`rebuild`](#rebuild-a-missing-device) accepts
  an incomplete set.
- **Access:** `list`, `check` and `scrub` open the files read-only. Every
  command that can change bytes requires `--write` and exclusive access.
- **Locking:** file locks are advisory on Unix and cannot exclude another host.
- **Credentials:** the editor does not enforce Unix credentials.

## Try it on a fixture

Start with a fresh copy of the [populated fixture](VALIDATION.md#1-get-the-fixture-set).
On Linux or macOS, run the following from the workspace root:

```sh
scratch=$(mktemp -d "${TMPDIR:-/tmp}/btrfs-admin.XXXXXX")
image="$scratch/work.img"
cp target/fixtures/populated.img "$image"
admin=target/debug/btrfs-admin
"$admin" check -- "$image"
"$admin" check --allocation -- "$image"
"$admin" scrub -- "$image"
"$admin" --write snapshot 5 before -- "$image"
"$admin" --write create work -- "$image"
"$admin" list -- "$image"
```

On Windows, use PowerShell and ordinary file paths, not device namespaces:

```powershell
$dir = New-Item -ItemType Directory -Path (Join-Path $env:TEMP ([guid]::NewGuid().ToString()))
$image = Join-Path $dir.FullName 'work.img'
Copy-Item .\target\fixtures\populated.img $image
$admin = '.\target\debug\btrfs-admin.exe'
& $admin check -- $image
& $admin check --allocation -- $image
& $admin scrub -- $image
& $admin --write snapshot 5 before -- $image
& $admin --write create work -- $image
& $admin list -- $image
```

## Check an image without changing it

Three read-only commands look at an image from different angles. `check` walks
the files you can reach, `check --allocation` walks the editor's complete
metadata, and `scrub` reads the stored data itself. None of them implies the
others: a successful `check` does not imply a clean `scrub`.

### Check the namespace

`check` walks the namespace from the top level (tree ID `5`), including
reachable subvolumes and snapshots. Along the way, it:

- checks directory indexes and references,
- reads inode metadata and lists user attributes,
- checks the extent maps of nonempty files,
- reads symlink targets without following them.

It keeps a handle for each inode visited and counts hard-linked inodes once.
The command fails if the walk encounters unsupported records, cannot read
metadata or needs a mirror or parity retry to recover a tree block.

**This is not a full filesystem check.** The reader can select a surviving
superblock and leave other replicas untried. The walk does not check
unreachable trees, reconcile allocation or free-space indexes, or verify
external file data.

If both parent indexes agree but a child fails verification, the walk can
continue through verified siblings. It then reports the failure count and up
to 16 raw names with their errors, and exits unsuccessfully. A damaged parent
index stops the walk.

From Rust, you can call `Volume::inspect_directory` to get separate entries and
errors. Ordinary `Volume::entries` stays strict, because a damaged listing must
not be mistaken for a complete backup.

### Check allocation metadata

`check --allocation` uses `Volume::check_metadata_paths` for the editor's
complete metadata walk. It:

- checks agreement across metadata replicas and superblocks,
- accounts for every filesystem tree,
- cross-checks device and extent references, checksums, quota counters and
  free-space records,
- reports committed free bytes in existing groups.

It does not read external data or check parity. A layout outside the editor's
supported subset can fail this check without being corrupt.

### Scrub stored data

`scrub` uses `Volume::scrub_paths`, and the image must fall within the
editor's [layout and size limits](TRANSACTIONS.md#eligibility-and-limits). It
checks the metadata and allocation graph and requires superblock and tree
copies to agree. A metadata error stops the scan without a complete report.

Otherwise, scrub reports:

- the generation,
- the logical data sectors and physical copies examined,
- read and checksum errors,
- uncorrectable sectors,
- verified parity reconstructions.

A clean report goes to standard output. **Any reported damage, even if
recoverable, sends the report to standard error and exits nonzero.**

Keep these details in mind when you read the report:

- **Stored bytes:** scrub checks stored bytes, including compression padding,
  not decoded contents. Shared data counts once.
- **Data without checksums:** inline data is covered by metadata checks, and
  holes and unwritten sectors have no data checksums.
- **`NODATASUM` files:** `unchecked NODATASUM allocations` counts distinct
  external allocations omitted from content verification, including
  reservations in those files. A clean report does not establish the contents
  of those allocations.
- **RAID5/6 parity:** the counts cover positions protecting live metadata or
  checksummed data, and each P or Q equation counts separately. A mismatch
  does not identify a bad member.
- **Error positions:** the first data error is a logical byte address. The
  first parity error identifies a position in the row's first logical data
  lane. Neither is a physical offset.

## Replay a pending log

To apply a [supported single-device log](TRANSACTIONS.md#tree-log-replay), run:

```sh
btrfs-admin --write replay -- copy.img
```

If the log belongs to another subvolume, add `--root ID` before `--write`. A
clean image needs no changes.

If the log is unsupported, use Linux on a separate copy. Don't clear the
pointer by hand, because the log can hold the only copy of fsynced changes.

## Repair data and parity

First make another private copy of **every** image, and inspect the scrub
report before you request repair. For example, for a two-member mirror:

```sh
target/debug/btrfs-admin scrub -- copy-a.img copy-b.img
target/debug/btrfs-admin --write repair-data -- copy-a.img copy-b.img
target/debug/btrfs-admin scrub -- copy-a.img copy-b.img
```

`--write repair-data` rescans all members under exclusive locks and reports the
physical sectors it replaced (zero on a clean set). After writing, the driver
flushes all members and scrubs again. It does not change the generation,
metadata blocks or superblocks.

By default, the repair plan must fit 8 MiB across all members. To allow 32 MiB
of replacement sectors, use `--write repair-data --budget-mib 32`.

> [!WARNING]
> [Repair](TRANSACTIONS.md#scrub-and-repair) is **not atomic**. An
> interruption or a failed write, flush or final verification can leave some
> or all replacements in place. Preserve the set and inspect a separate copy
> before you decide whether to retry.

### When repair can proceed

- A replacement needs an agreeing good data copy or a checksum-verified
  reconstruction.
- The same command can rebuild P/Q only when no data requires parity
  reconstruction.
- Unreadable sectors, conflicting copies, uncorrectable data or a failed scrub
  of the proposed result prevent all writes.

## Subvolumes and snapshots

Use `btrfs-admin [--root ID] COMMAND -- IMAGE [IMAGE ...]` with one of the
commands below. For example, `--write snapshot 5 before` snapshots the top
level, and `list` shows the result.

| Command | Effect |
| --- | --- |
| `list` | Print each direct subvolume's decimal ID, kind and quoted name, separated by tabs. Non-UTF-8 names appear as escaped byte strings. |
| `list --recursive` | Print the selection and all reachable descendants, including roots inside ordinary directories. Show containing tree, `ro` or `rw`, generation, local, source and received UUIDs and the quoted relative path. The selection has an empty path. |
| `--write create NAME` | Create an empty subvolume with UID and GID 0 and mode 0755 subject to the parent's default ACL. |
| `--write snapshot [--writable] SOURCE_ID NAME` | Snapshot a tree by ID. The new snapshot is read-only unless requested otherwise. Nested subvolumes become empty stubs. |
| `--write move NAME NEW_NAME --confirm-id ID` | Move a subvolume or snapshot within its containing tree only if its ID matches and the destination does not exist. |
| `--write set-default ID` | Select a tree for subsequent default opens. Use `5` to restore the top level. |
| `--write set-read-only ID` or `--write set-writable ID` | Change the tree's read-only flag. The top level cannot be changed. |
| `--write delete NAME --confirm-id ID` | Delete the named tree **and all its files** only if the ID matches under the exclusive lock. The default and trees containing live subvolumes cannot be deleted. |

Creation and snapshot commands print the new tree ID, and each successful
subvolume change reports the resulting generation. Run `list` again before
deletion, because IDs can be reused.

A snapshot shares storage with its source, so it is not an independent backup.
See [subvolumes and snapshots](TRANSACTIONS.md#subvolumes-and-snapshots) for
how they work.

### Paths and names

Paths start at the selected tree. That defaults to the top level (ID `5`)
regardless of the filesystem default, so select a writable root for edits.

- Separate UTF-8 components with `/`.
- A component must be 1–255 bytes, not `.` or `..`, and cannot start with `-`
  or contain `\`.
- Parent directories must already exist in the same tree.
- Select a nested tree by ID rather than traversing its entry.

### Limits

- Changes require an [editable layout](TRANSACTIONS.md#eligibility-and-limits).
- `list` uses verified read-only root handles without building the editing
  catalog.
- Empty snapshot stubs do not identify live subvolumes.

## Read or change the label

`label` prints the label in quotes. To set one, pass up to 255 bytes of UTF-8.
An empty name clears it:

```sh
target/debug/btrfs-admin label -- copy.img
target/debug/btrfs-admin --write label backup -- copy.img
```

## Rescan quotas

A writable open checks every [quota](TRANSACTIONS.md#quota-groups) counter and
fails with `quota counters need a rescan` if they are marked inconsistent,
still being scanned or wrong. To recompute them:

```sh
target/debug/btrfs-admin --write quota-rescan -- copy.img
```

- Groups, limits and parent relationships stay in place.
- A subvolume without a group gets one. With full quotas, groups of deleted
  subvolumes are removed.
- Usage can turn out to be above a limit. The rescan still succeeds, but later
  writes that add usage to that group fail.
- Exact counters need no commit. If quotas are disabled, the command fails.

## Manage a mounted filesystem

Replace the images with `--mount MOUNTPOINT` to run a subvolume command on a
filesystem that `btrfs-fuse` or `btrfs-winfsp` has mounted. For example, to
snapshot the top level without unmounting:

```sh
target/debug/btrfs-admin --mount mnt --write snapshot 5 before
target/debug/btrfs-admin --mount mnt list --recursive
```

| Works on a mount | Use instead |
| --- | --- |
| `list`, `label` | |
| `create`, `snapshot`, `delete` | |
| `set-default`, `set-read-only`, `set-writable` | |
| `move` | An ordinary rename, such as `mv`, on the mounted directory |
| Everything else | The offline form, after you unmount |

- **Paths** start at the root of the mount, which can be a subvolume.
- **Pending data:** a snapshot includes every write that the driver has
  received. If a program still has a file open, call `fsync` on it first,
  because the operating system can hold back its newest writes.
- **Open files:** you can't delete a subvolume while a file in it is open.
- **Ownership:** on Linux a new subvolume belongs to the user who mounted the
  filesystem. On Windows it follows `--uid` and `--gid`, or the root directory.
- **Read-only mounts** accept only `list` and `label`.

Only the user who started the mount and administrators can send commands. On
Linux the driver listens on a socket in `$XDG_RUNTIME_DIR`, or in `/run` for
root, so run `btrfs-admin` as the same user. On Windows it uses a named pipe.
If the driver can't create its endpoint, it prints a warning and mounts without
one.

macOS isn't supported, because the FSKit extension runs in a sandbox.

## Add a device

Supply a separate, entirely zero-filled image with room for two superblock
copies. The driver checks the full image before writing. For example:

```sh
target/debug/btrfs-admin --write add-device blank.img -- copy.img
target/debug/btrfs-admin check --allocation -- copy.img blank.img
```

Keep the new image with the old set. It gets a new ID and UUID. Growth
can use its space, but existing groups keep their stripes. Use
[conversion](#move-or-convert-a-group) to change redundancy.

In Rust, call `Mount::add_image` on a writable image mount or
`Mount::add_device` on a writable set of adapter-supplied devices. No
remount is needed. To reconnect a missing member on a degraded read-only
mount, use `attach_path` or `attach_device` instead. Those methods never
format a device.

## Remove a device

Supply every image, including the one to remove, and use its on-disk device
ID. For example, to drop device 2 from a set of three:

```sh
target/debug/btrfs-admin --write remove-device 2 -- copy-a.img copy-b.img copy-c.img
target/debug/btrfs-admin scrub -- copy-a.img copy-c.img
```

The driver works in separate commits, and the set is complete after each one:

1. Groups that use every member, such as RAID0 or RAID5 across the whole
   array, move to a layout one device narrower. Their live bytes must fit the
   budget (default 8 MiB, or `--budget-mib N`).
2. All other stripes on the device move to unused space on the other members.
3. The device's record is dropped, and its superblocks are cleared.

If a step fails, the earlier ones stay in effect. Keep all the images together
and run the command again. If publication of the last step is interrupted, run
[`repair-mirrors`](#recover-an-interrupted-superblock-publication) on every
image, including the removed one.

- **Minimum members:** a profile that needs every member fails before any
  change. For example, [convert](#move-or-convert-a-group) RAID1 groups on two
  devices to `single` or `dup` first.
- **Space:** a narrower group has longer stripes, and each one needs a single
  gap. If the command runs out of space, [balance](#balance-data-groups) first.
- **Privacy:** only the superblocks on the removed image are cleared. Its old
  file contents stay readable to anyone who inspects the image.

## Rebuild a missing device

If a member is lost, recreate it from the survivors on an all-zero image with
at least the lost member's formatted size. Give one `DEVID NEW_IMAGE` pair for
each missing member. If the IDs are wrong, the error lists the missing ones.

```sh
target/debug/btrfs-admin --write rebuild 2 new.img -- copy-a.img copy-c.img
target/debug/btrfs-admin scrub -- copy-a.img new.img copy-c.img
```

> [!WARNING]
> Make sure that the survivors hold the newest commit. A lost member can have
> newer changes, and a rebuild can't detect that. Afterwards, never combine the
> new image with the original: they share an ID and UUID.

The driver recomputes every stripe from a mirror or parity, then scrubs the
complete set. It writes superblocks to the new images only if every
checksummed sector can be verified, and it never writes to the survivors.

- **Too many losses:** SINGLE and RAID0 groups can't lose a member. Others can
  lose as many as their [profile](FEATURES.md#device-profiles-and-recovery)
  tolerates.
- **Damaged survivors:** if redundancy can still correct a bad sector, the
  rebuild finishes and reports it with a nonzero exit. Run
  [`repair-data`](#repair-data-and-parity) on the new set. A sector that can't
  be recovered fails the rebuild. Use a [degraded
  mount](BRINGUP.md#degraded-reads) to copy the readable files instead.
- **`NODATASUM` files:** their contents are copied without verification. The
  report counts them.

To replace a member that still works, use [`resize-into`](#resize-a-device)
with an image of the same size or smaller. For a larger replacement, start at
the same size, then extend the new image and use `resize`.

In Rust, call `OpenOptions::remove_device_images` and
`Transaction::rebuild_images`.

## Resize a device

Use the on-disk device ID and the new size in bytes. Supply all images. For
example, after extending the first member to 1 GiB:

```sh
target/debug/btrfs-admin --write resize 1 1073741824 -- copy-a.img copy-b.img
```

`Transaction::resize_images` changes the Btrfs capacity, not the backing file.
Extend the file first to grow. To shrink, reduce the formatted size first and
truncate the file only after success. The new size must fit the file, be
sector-aligned and preserve the number of superblock copies. The driver moves
stripes beyond the new end into unused gaps, including on spare members
when the profile allows it. No old stripe is reused in the same commit.

To move an intact member to a smaller image, supply an existing all-zero
file of the desired size. For example, to migrate device 2:

```sh
target/debug/btrfs-admin --write resize-into 2 smaller.img -- copy-a.img copy-b.img
target/debug/btrfs-admin scrub -- copy-a.img smaller.img
```

`Transaction::resize_into_images` reads the complete target to check it,
copies allocated stripes and verifies the new set. The copy can include
deleted bytes inside a stripe. Keep it as private as the original.

- **Single image:** the driver repacks the stripes on the new image without
  changing the source. The new image must hold at least two superblocks.
- **Array:** the driver first commits an in-place resize on the original set,
  then copies the resized member. If copying fails, the original set can
  already have the new size. Keep it together and check it before retrying.
- **After migration:** use the destination **instead of** the original member.
  They share an ID and UUID. Never expose both to a device scan.

Both operations need space for whole stripes, not just live file bytes.
If a shrink runs out of space, try [balance](#balance-data-groups) first.
Resize and physical relocation reject pending orphan cleanup. If a previous
mount left open files unlinked, commit an ordinary edit to reap them first.

## Balance data groups

Use `--write balance PCT` to free one data block group without changing the
profile. The argument is an inclusive percentage from 0 to 100:

```sh
target/debug/btrfs-admin --write balance 0 -- copy.img
target/debug/btrfs-admin --write balance 10 -- copy-a.img copy-b.img
```

Zero selects only empty groups. The driver picks the least occupied eligible
group and reports its logical capacity in bytes, or zero if none qualifies.
Each run frees at most one group, so repeat it for another. The last data
group stays in place.

Balance releases device extents, not host disk space. The chunk allocator can
reuse space at member tails but does not fill gaps between chunks.

### Budget

The default budget is 8 MiB of stored data. For example,
`--write balance 10 --budget-mib 128` allows up to 128 MiB for a group at most
10% full. In Rust,
set `OpenOptions::staging_bytes` before calling `balance_images`.

### How balance moves data

Live data must fit elsewhere in existing groups. The driver verifies and moves
each stored allocation once, including compressed bytes and slices shared by
snapshots. Unwritten reservations move without reading their old contents.

The driver updates the references, checksums and physical maps in one commit.
If it fails to place all data and metadata, the original maps stay intact.
After an interrupted publication, mirror repair must reproduce the relocation
from the original data and free space.

### Unsupported cases

Balance does not support:

- mixed groups,
- different data profiles,
- quotas,
- unchecksummed data,
- retiring a selector's last group.

## Move or convert a group

Use a class instead of a percentage to move one group to unallocated physical
space. This releases its old stripes but keeps the logical range intact. For
example, to move metadata, relocate the system bootstrap, or mirror data:

```sh
target/debug/btrfs-admin --write balance metadata -- copy.img
target/debug/btrfs-admin --write balance system -- copy.img
target/debug/btrfs-admin --write convert data raid1 --budget-mib 64 -- a.img b.img
```

Choose `data`, `metadata`, `system` or `mixed`. The target can be `single`,
`dup`, `raid0`, `raid1`, `raid1c3`, `raid1c4`, `raid10`, `raid5` or `raid6`.
A less redundant target reduces protection immediately. Check all classes:
mirroring data alone doesn't protect the trees that locate it.

Each call to `OpenOptions::balance_group_images` moves one group. Use the
reported end as `--from BYTE` before `--budget-mib` to continue. `convert`
skips groups already using the target profile. Until conversion finishes,
nonuniform profiles can prevent automatic chunk growth.

The group must divide into complete rows. New stripes must fit without
crossing a superblock stripe or reusing any outgoing space. The staging
budget covers written data and allocated metadata in the selected group
(default 8 MiB). System groups get a rebuilt chunk tree and bootstrap array.
Use `scrub` and `check --allocation` after conversion.

## Discard free image space

To reclaim host storage after large deletions, run:

```sh
btrfs-admin --write discard -- copy.img
```

For an array, supply all member images. The command obtains exclusive leases
and validates the complete committed allocation graph, including every
snapshot and reservation. It uses the top level even when the default
subvolume is read-only, and it never changes a Btrfs superblock or publishes
a new generation.

> [!WARNING]
> Discard can destroy deleted data and older recovery points, so don't use it
> on a forensic copy. An interrupted operation or host error can leave a
> partially discarded image set. Discard is not secure erase.

### What gets discarded

- Only free sectors in existing data and mixed groups are eligible.
- The plan excludes superblock stripes, includes all mirrors and limits
  RAID5/6 discard to whole free rows.
- The reported byte count includes replicas, parity and ranges that may
  already be sparse, so it is not a measurement of host space released.

The backing filesystem must support hole punching (Linux or macOS) or sparse
file zeroing (Windows). Windows can mark the file sparse even if a subsequent
operation fails.

## Device TRIM and continuous discard

Writable FUSE and WinFsp mounts can pass free space on to the storage beneath
them. Neither option is on by default:

| Option | Effect |
| --- | --- |
| `--trim` | Run a single pass before mounting. |
| `--discard` | Discard newly freed space after each commit. |

You can use both. How the request reaches storage depends on the backing:

- **Images:** the same sparse-file operations as `btrfs-admin`.
- **Linux block devices:** `BLKDISCARD`.
- **Windows:** TRIM to the locked partition volume, never to the whole disk.

Device support varies. The one-time pass fails the mount if the host rejects a
request.

### How continuous discard behaves

Continuous discard waits for publication and for readers of the previous
generation. It skips space that was already free, including unused space in
new chunks. A snapshot or reflink keeps its data until the last reference is
gone.

Discard adds latency to commits. A failure stops further automatic requests
and produces a warning at unmount, but it does not undo a commit.

### Use it from Rust

- Use `mount.trim().await` for a single pass.
- Select `OpenOptions::discard()` before opening a writable mount, and check
  `mount.discard_error()` for the first automatic discard failure.
- A custom `WriteDevice` must opt in.

FSKit does not offer this option.

## Restore and deduplicate files

To restore one file from another tree without copying external data, use
`--write clone SOURCE_ID SOURCE_PATH NEW_PATH`. To make two identical files
share their data, use `--write dedup SOURCE_PATH DEST_PATH`.

For example, to restore from snapshot `257` into an existing directory in
tree `256`, run these commands on the unmounted private image:

```sh
btrfs-admin --root 256 --write clone 257 docs/song.wav docs/restored.wav -- copy.img
btrfs-admin --root 256 --write dedup docs/restored.wav docs/other.wav -- copy.img
```

Use `/` between components, including in PowerShell. Neither path follows
symlinks or crosses a nested root, and each component follows the
[name rules](#paths-and-names) for subvolumes. The commands run on Windows,
macOS and Linux without requiring a native clone callback in the mount
adapter.

### Clone

- The source can be a read-only snapshot.
- The destination is a new file in the selected tree with UID and GID 0 and
  requested mode 0600, subject to the destination directory's default ACL.
- This copies contents, not attributes.
- The name and shared extent references publish together. An existing name is
  never replaced.

### Dedup

- Both files must be existing, nonempty files in the selected tree.
- Both sizes and all decoded bytes must match.
- The operation preserves both names, inode identities and modification times.

See [reflink limits](TRANSACTIONS.md#reflinks) for inline data and
reservations.

## Recover an interrupted superblock publication

Use this only if a commit stopped **between complete superblock writes**.
Only `--write repair-mirrors` calls `Transaction::repair_images`; no failed
open or other command triggers superblock recovery.

First make another disposable copy of every member. Then, for a single image
or a complete two-member array, respectively:

```sh
target/debug/btrfs-admin --write repair-mirrors -- copy.img
target/debug/btrfs-admin --write repair-mirrors -- copy-b.img copy-a.img
```

If a member was missing during that commit, pass only the members that were
attached and add `--degraded`. Never include the missing one, because it lacks
the new blocks:

```sh
target/debug/btrfs-admin --write repair-mirrors --degraded -- copy-a.img
```

The driver accepts only a [verified publication
sequence](TRANSACTIONS.md#interrupted-publication). It checks both generations
and current data before updating stale copies. An already synchronized set
needs no writes, and the reported generation does not advance.

The command never elects a majority, rolls back, repairs torn copies or
reconstructs data. It is not a general filesystem check or scrub.

Errors go to standard error and return a nonzero exit status. After an
interruption or an uncertain write, don't assume rollback or retry
automatically. Preserve the images and inspect a separate copy.
