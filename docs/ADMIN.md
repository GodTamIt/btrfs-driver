# Offline image administration

`btrfs-admin` edits Btrfs image files without a native mount. It needs no
WinFsp, FSKit or FUSE runtime. Build it from the workspace root:

```sh
cargo build --locked -p btrfs-driver --bin btrfs-admin
```

**Use disposable copies of trusted, unmounted images only.** Keep the originals
separate. Never pass disks, partitions, symbolic links or live images. Use a
private directory and keep paths and backing files stable until the command
exits. File locks are advisory on Unix and cannot exclude another host.

Put `--` before the image paths. Supply every member exactly once, in any
order, from the same copy of the filesystem. Nothing scans for devices or
dismounts a volume. Even `list` requires exclusive read/write access and an
[editable layout](TRANSACTIONS.md#eligibility-and-limits), but it discards
the transaction without writing. The editor does not enforce Unix credentials.

## Examples

Start with a fresh copy of the [populated fixture](VALIDATION.md#1-get-the-fixture-set).
Run the following from the workspace root on Linux or macOS:

```sh
scratch=$(mktemp -d "${TMPDIR:-/tmp}/btrfs-admin.XXXXXX")
image="$scratch/work.img"
cp target/fixtures/populated.img "$image"
admin=target/debug/btrfs-admin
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
& $admin --write snapshot 5 before -- $image
& $admin --write create work -- $image
& $admin list -- $image
```

## Subvolumes and snapshots

Use `btrfs-admin COMMAND -- IMAGE [IMAGE ...]`. Each invocation performs one
operation. Names refer to direct children of the top level (tree ID `5`),
even when the default is a read-only snapshot. Supply a single UTF-8 name of
at most 255 bytes, not `.` or `..`, a path, or a name starting with `-`.
Neither `/` nor `\` is accepted in a name.

| Command | Effect |
| --- | --- |
| `list` | Print each direct subvolume's decimal ID, kind and quoted name, separated by tabs. Non-UTF-8 names appear as escaped byte strings. |
| `--write create NAME` | Create an empty subvolume with UID and GID 0 and mode 0755 subject to the parent's default ACL. |
| `--write snapshot [--writable] SOURCE_ID NAME` | Snapshot a tree by ID. The new snapshot is read-only unless requested otherwise. Nested subvolumes become empty stubs. |
| `--write set-default ID` | Select a tree for subsequent default opens. Use `5` to restore the top level. |
| `--write set-read-only ID` or `--write set-writable ID` | Change the tree's read-only flag. The top level cannot be changed. |
| `--write delete NAME --confirm-id ID` | Delete the named tree **and all its files** only if the ID matches under the exclusive lock. The default and trees containing live subvolumes cannot be deleted. |

Creation and snapshot commands print the new tree ID. Each successful write
command reports the resulting generation. Check `list` again before deletion:
IDs can be reused. A snapshot shares storage with its source and is not an
independent backup. See [subvolumes and snapshots](TRANSACTIONS.md#subvolumes-and-snapshots).

## Interrupted superblock publication

Only `--write repair-mirrors` calls `Transaction::repair_images`. No failed open or
other command triggers recovery. If a commit stopped **between complete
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
