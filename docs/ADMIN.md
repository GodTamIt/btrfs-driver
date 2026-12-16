# Offline image administration

`btrfs-admin` checks and edits Btrfs images without a native mount. It needs no
WinFsp, FSKit or FUSE runtime. Build it from the workspace root:

```sh
cargo build --locked -p btrfs-driver --bin btrfs-admin
```

**Use disposable copies of trusted, unmounted images only.** Keep the originals
separate. Never pass disks, partitions, symbolic links or live images. Use a
private directory and keep paths and backing files stable until the command
exits. File locks are advisory on Unix and cannot exclude another host.

Put `--` before the image paths. Supply every member exactly once, in any
order, from the same copy of the filesystem. Nothing scans for devices, checks
for mounts or dismounts a volume. `list`, `check` and `scrub` open the files read-only.
Every command that can change bytes requires `--write` and exclusive access.
The editor does not enforce Unix credentials.

## Examples

Start with a fresh copy of the [populated fixture](VALIDATION.md#1-get-the-fixture-set).
Run the following from the workspace root on Linux or macOS:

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

## Read-only diagnostics

`check` walks the namespace from the top level (tree ID `5`), including
reachable subvolumes and snapshots. It checks directory indexes and references,
reads inode metadata, lists user attributes, checks extent maps of nonempty
files and reads symlink targets without following them. It keeps a handle for
each inode visited and counts hard-linked inodes once. The command fails if
the walk encounters unsupported records, cannot read metadata or needs a
mirror or parity retry to recover a tree block.

**This is not a full filesystem check.** The reader can select a surviving
superblock and leave other replicas untried. The walk does not check unreachable
trees, reconcile allocation or free-space indexes, or verify external file data.
A successful `check` does not imply a clean `scrub`.

When both parent indexes agree but a child fails verification, the walk can
continue through verified siblings. It reports the failure count, up to
16 raw names and their errors, and exits unsuccessfully. A damaged parent
index stops the walk. Rust callers can inspect `Volume::inspect_directory`
for separate entries and errors. Ordinary `Volume::entries` remains strict;
a damaged listing must not be mistaken for a complete backup.

`check --allocation` uses `Volume::check_metadata_paths` for the editor's
complete metadata walk. It checks agreement across metadata replicas and
superblocks, accounts for every filesystem tree, cross-checks device and
extent references, checksums, quota counters and free-space records and
reports committed free bytes in existing groups. It does not read external
data or check parity. A layout outside the editor's supported subset can fail
this check without being corrupt.

`scrub` uses `Volume::scrub_paths`. It requires the editor's
[layout and size limits](TRANSACTIONS.md#eligibility-and-limits), checks the
metadata and allocation graph and requires superblock and tree copies to agree.
A metadata error stops the scan without a complete report. Otherwise, scrub
reports the generation, logical data sectors and physical copies examined, read
and checksum errors, uncorrectable sectors and verified parity reconstructions.
It checks stored bytes including compression padding, not decoded contents.
Shared data counts once. Inline data is covered by metadata checks; holes and
unwritten sectors have no data checksums. `unchecked NODATASUM allocations`
counts distinct external allocations omitted from content verification,
including reservations in those files. A clean report does not establish the
contents of those allocations.

RAID5/6 parity counts cover positions protecting live metadata or checksummed
data. Each P or Q equation counts separately. A mismatch does not identify a
bad member. The first data error is a logical byte address; the first parity
error identifies a position in the row's first logical data lane. Neither is a
physical offset. A clean report goes to standard output. **Any reported damage,
even if recoverable, sends the report to standard error and exits nonzero.**

## Replay a pending log

Use `btrfs-admin --write replay -- copy.img` for a [supported single-device
log](TRANSACTIONS.md#tree-log-replay). Add `--root ID` before `--write` if
the log belongs to another subvolume. A clean image needs no changes. If
the log is unsupported, use Linux on a separate copy. Do not clear the
pointer by hand: the log can hold the only copy of fsynced changes.

## Data and parity repair

Make another private copy of **every** image. Inspect the scrub report before
requesting repair. For example, for a two-member mirror:

```sh
target/debug/btrfs-admin scrub -- copy-a.img copy-b.img
target/debug/btrfs-admin --write repair-data -- copy-a.img copy-b.img
target/debug/btrfs-admin scrub -- copy-a.img copy-b.img
```

`--write repair-data` rescans all members under exclusive locks. A replacement needs
an agreeing good data copy or a checksum-verified reconstruction. The same
command can rebuild P/Q only when no data requires parity reconstruction.
Unreadable sectors, conflicting copies, uncorrectable data or a failed scrub
of the proposed result prevent all writes. The repair plan must fit 8 MiB
across all members by default. Use `--write repair-data --budget-mib 32`
to allow 32 MiB of replacement sectors.

The command reports physical sectors replaced (zero on a clean set). After
writing, the driver flushes all members and scrubs again. It does not change
the generation, metadata blocks or superblocks. [Repair](TRANSACTIONS.md#scrub-and-repair)
is **not atomic**: interruption or a failed write, flush or final verification
can leave some or all replacements in place. Preserve the set and inspect a
separate copy before deciding whether to retry.

## Subvolumes and snapshots

Use `btrfs-admin [--root ID] COMMAND -- IMAGE [IMAGE ...]`. Each invocation
performs one operation. Paths start at the selected tree, which defaults to
the top level (ID `5`) regardless of the filesystem default. Select a writable
root for edits. Separate UTF-8 components with `/`. A component must be 1–255
bytes, not `.` or `..`, and cannot start with `-` or contain `\`. Parent
directories must already exist in the same tree. Select a nested tree by
ID rather than traversing its entry. Changes require an
[editable layout](TRANSACTIONS.md#eligibility-and-limits). `list` uses
verified read-only root handles without building the editing catalog.
Empty snapshot stubs do not identify live subvolumes.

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

Creation and snapshot commands print the new tree ID. Each successful subvolume
change reports the resulting generation. Check `list` again before deletion:
IDs can be reused. A snapshot shares storage with its source and is not an
independent backup. See [subvolumes and snapshots](TRANSACTIONS.md#subvolumes-and-snapshots).

## Balance data groups

Use `--write balance PCT` to free one data block group without changing the
profile. The argument is an inclusive percentage from 0 to 100:

```sh
target/debug/btrfs-admin --write balance 0 -- copy.img
target/debug/btrfs-admin --write balance 10 -- copy-a.img copy-b.img
```

Zero selects only empty groups. The driver picks the least occupied eligible
group and reports its logical capacity in bytes, or zero if none qualifies.
Repeat for another group. The last data group stays in place. Balance releases
device extents, not host disk space. The chunk allocator can reuse space at
member tails but does not fill gaps between chunks.

Live data must fit elsewhere in existing groups. The driver verifies and moves
each stored allocation once, including compressed bytes and slices shared by
snapshots. On non-parity groups it preserves reservations without reading
or writing their unwritten sectors. It updates the references, checksums and
physical maps in one commit.
A failure to place all data and metadata leaves the original maps intact.
After an interrupted publication, mirror repair must reproduce the relocation
from the original data and free space.

The default budget is 8 MiB of stored data. For example, `--write balance 10
--budget-mib 128` allows up to 128 MiB for a group at most 10% full. In Rust,
set `OpenOptions::staging_bytes` before calling `balance_images`. Mixed groups,
different data profiles, quotas, unchecksummed data, parity reservations
and retiring a selector's last group are unsupported. Balance does not move
metadata or system groups, convert profiles or resize members.

## Discard free image space

Use `btrfs-admin --write discard -- copy.img` to reclaim host storage after
large deletions. Supply all member images for an array. The command obtains
exclusive leases and validates the complete committed allocation graph,
including every snapshot and reservation. It uses the top level even when
the default subvolume is read-only. It never changes a Btrfs superblock or
publishes a new generation.

Only free sectors in existing data and mixed groups are eligible. The plan
excludes superblock stripes, includes all mirrors and limits RAID5/6 discard
to whole free rows. The reported byte count includes replicas, parity and
ranges that may already be sparse. It is not a measurement of host space
released. The backing filesystem must support hole punching (Linux or
macOS) or sparse file zeroing (Windows). Windows can mark the file sparse
even if a subsequent operation fails.

**Discard can destroy deleted data and older recovery points.** Do not use
it on a forensic copy. An interrupted operation or host error can leave a
partially discarded image set. Discard is not secure erase.

## Device TRIM and continuous discard

On a writable FUSE or WinFsp mount, use `--trim` for a single pass before
mounting, `--discard` for newly freed space after each commit, or both.
Neither is on by default. Images use the same sparse-file operations as
`btrfs-admin`. Linux block devices use `BLKDISCARD`. Windows sends TRIM to
the locked partition volume, never to the whole disk. Device support varies.
The one-time pass fails the mount if the host rejects a request.

Continuous discard waits for publication and for readers of the previous
generation. It skips space that was already free, including unused space
in new chunks. A snapshot or reflink keeps its data until the last reference
is gone. Discard adds latency to commits. A failure stops further automatic
requests and produces a warning at unmount; it does not undo a commit.

In Rust, use `mount.trim().await` for a single pass. Select
`OpenOptions::discard()` before opening a writable mount and check
`mount.discard_error()` for the first automatic discard failure. A custom
`WriteDevice` must opt in. FSKit does not offer this option.

## Restore and deduplicate files

Use `--write clone SOURCE_ID SOURCE_PATH NEW_PATH` to restore one file from
another tree without copying external data. The source can be a read-only
snapshot. The destination is a new file in the selected tree with UID and
GID 0 and requested mode 0600, subject to the destination directory's
default ACL. This copies contents, not attributes. The name and shared
extent references publish together. An existing name is never replaced.

Use `--write dedup SOURCE_PATH DEST_PATH` for two existing nonempty files
in the selected tree. Both sizes and all decoded bytes must match. The
operation preserves both names, inode identities and modification times.
See [reflink limits](TRANSACTIONS.md#reflinks) for inline data and reservations.

For example, to restore from snapshot `257` into an existing directory in
tree `256`, use these commands on the unmounted private image:

```sh
btrfs-admin --root 256 --write clone 257 docs/song.wav docs/restored.wav -- copy.img
btrfs-admin --root 256 --write dedup docs/restored.wav docs/other.wav -- copy.img
```

Use `/` between components, including in PowerShell. Neither path follows
symlinks or crosses a nested root. Each component follows the name rules
above. The commands run on Windows, macOS and Linux without requiring a
native clone callback in the mount adapter.

## Interrupted superblock publication

Only `--write repair-mirrors` calls `Transaction::repair_images`. No failed open or
other command triggers superblock recovery. If a commit stopped **between complete
superblock writes**, make another disposable copy of every member first.
For a single image or a complete two-member array, respectively:

```sh
target/debug/btrfs-admin --write repair-mirrors -- copy.img
target/debug/btrfs-admin --write repair-mirrors -- copy-b.img copy-a.img
```

The driver accepts only a [verified publication sequence](TRANSACTIONS.md#interrupted-publication).
It checks both generations and current data before updating stale copies. It
never elects a majority, rolls back, repairs torn copies or reconstructs data.
An already synchronized set needs no writes. The reported generation does not
advance. This is not a general filesystem check or scrub.

Errors go to standard error and return a nonzero exit status. After interruption
or an uncertain write, do not assume rollback or retry automatically. Preserve
the images and inspect a separate copy.
