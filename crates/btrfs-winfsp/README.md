# btrfs-winfsp

`btrfs-winfsp IMAGE MOUNTPOINT [SUBVOLUME_ID]` mounts Btrfs read-only by
default on Windows. Choose an unused drive letter or empty NTFS directory.
Omit the ID for the default subvolume or use a numeric ID (`5` for the top
level). Repeat `--member PATH` for additional members.

Use disposable images or read-only virtual disks. Keep every member unchanged
until unmount. Use `--degraded` only for [read-only inspection](../../docs/BRINGUP.md#opening-a-volume)
when surviving stripes cover every missing member. An absent member can hold
newer data.

## Build and run on Windows x64

Install [WinFsp 2.1](https://winfsp.dev/), Rust for `x86_64-pc-windows-msvc`,
Visual Studio's C++ build tools with the Windows SDK and LLVM with `libclang.dll`
for bindgen. From the workspace root in Developer PowerShell, adjust the paths
to your installation:

```powershell
$env:LIBCLANG_PATH = "$env:ProgramFiles\LLVM\bin"
$env:Path = "${env:ProgramFiles(x86)}\WinFsp\bin;$env:Path"
cargo test -p btrfs-winfsp
cargo build -p btrfs-winfsp
```

The executable uses the bundled import library and delay-loads `winfsp-x64.dll`.
Keep WinFsp's `bin` on `PATH`. Other operating systems exit with a diagnostic.

For a [smoke image](../../docs/VALIDATION.md#1-get-the-fixture-set) and unused `X:`:

```powershell
.\target\debug\btrfs-winfsp.exe target\fixtures\populated.img X:
```

Press Enter or close stdin to unmount. Each mount uses one Tokio runtime
and up to 100 pending WinFsp requests. Reads fill WinFsp buffers directly.
The host waits for callbacks to finish before unmounting.

Read-only mounts accept regular files, `\\.\PhysicalDriveN`, volumes
(`\\.\X:` or `\\?\Volume{GUID}`) and partitions
(`\\?\GLOBALROOT\Device\HarddiskN\PartitionM`). Each member starts at byte
zero of its path. The adapter neither discovers partitions nor scans disks.

## Names and lookup

Lookup is case-sensitive by default. Listings omit non-UTF-8 names, names
with Win32 path or stream delimiters, wildcards or control characters,
reserved DOS device names and names ending in a dot or space.

`--ignore-case` compares each component by Windows ordinal rules without
Unicode normalization. It preserves spelling and can require a full directory
scan. If two names compare equal, neither appears in listings or opens, even
for hard links. Mount case-sensitively to remove or replace ambiguous names.
This mode conflicts with `--symlink-root`, `--act-as`, `--identity-map` and
`--writeback`.

Writable lookups and mutations share the namespace lock. In case-insensitive
mode, creation preserves the requested leaf spelling but cannot add an equal
name. Rename can change the source's case. To replace an existing destination,
use its exact spelling.

Each open directory retains its listing, including sizes, across resumed
scans. Restart the scan or reopen the directory to refresh it. Windows can
cache directory information under writeback.

## Read permissions

Anyone with mount access can read the contents by default. Choose at most
one [access policy](../../docs/ARCHITECTURE.md#access-policy):

- `--act-as uid=1000,gid=1000,groups=10:20` checks one credential for all callers.
- `--identity-map PATH` builds protected, read-only Windows DACLs. Put one
  `SID uid=N,gid=N[,groups=N:N]` row per user in a UTF-8 file. Blank lines
  and lines starting with `#` are ignored.

For the current Windows account:

```powershell
$sid = [System.Security.Principal.WindowsIdentity]::GetCurrent().User.Value
"$sid uid=1000,gid=1000,groups=10:20" | Set-Content -Encoding ascii identity.map
.\target\debug\btrfs-winfsp.exe raid1-1.img X: --member raid1-2.img --identity-map identity.map
```

Use resolvable numeric user SIDs. Groups, duplicates, empty maps and
descriptors over 1,024 bytes fail the mount. No account gets implicit Unix
root privileges. `SetSecurity` fails.

Mapped opens check privileges per request and build the DACL from the actual
path's ancestors, even for hard links. Backup-intent opens fail if WinFsp
reports backup or restore privilege. Without those privileges, directory opens
using `FILE_FLAG_BACKUP_SEMANTICS` still obey the DACL.

## Read-only caching

On unrestricted read-only mounts, choose a cache policy:

| Option | Cached across requests |
| --- | --- |
| `--read-cache full` (default) | Exact paths and packed EA sizes, plus WinFsp file data and information for the mount lifetime. |
| `--read-cache lookups` | Only bounded adapter caches of exact paths and packed EA sizes. |
| `--read-cache off` | Neither layer. The driver's verified block cache is independent. |

Keep backing storage unchanged even with caching off. `--write`, `--act-as`
and `--identity-map` reject `--read-cache` and disable shared lookup results.
Credential checks use zero information timeouts and bypass the Windows file
cache. To compare the modes and writable mounts, run the [native benchmark](../../docs/WINDOWS_PERFORMANCE.md)
on disposable copies.

## Writable mounts

A pending tree log blocks writes unless you opt into [verified replay](../../docs/TRANSACTIONS.md#tree-log-replay)
with `--write --replay-log`. To inspect the committed roots without writing,
use `--ignore-log`; recent fsynced changes may be missing.

Use [`--trim` or `--discard`](../../docs/ADMIN.md#device-trim-and-continuous-discard)
only if you can give up recovery of deleted files. Both require `--write`.

Use `--direct-image` with `--write` to bypass Windows data caching on the
backing images. This is independent of the cache policy for files on the
mount. The driver checks sector and buffer alignment on the locked handle
and still flushes at each publication barrier. The option rejects raw volumes
and does not fall back to cached I/O. Use [paired trials](../../docs/WINDOWS_PERFORMANCE.md)
to measure the tradeoff on your storage.

`btrfs-winfsp --write IMAGE MOUNTPOINT` **changes backing storage in place**.
Use private disposable copies.
Anyone who can reach the mount can request writes. Restrict access: Windows
accounts do not imply Unix identities. `--write` rejects `--act-as` and
`--identity-map`. Supply an ID to edit a non-default writable tree. Nested
roots remain read-only through their parent.

For an array, supply one regular image per member:

```powershell
.\target\debug\btrfs-winfsp.exe --write copy-2.img X: 256 --member copy-1.img
```

For one member, use an image or explicit volume or partition path as above,
without a trailing slash. The driver requires an exclusive lock for the whole
mount. It rejects whole Windows disks, busy volumes and unsupported layouts
without falling back to read-only. Exclude all other writers, including on
other hosts. See [transaction limits](../../docs/TRANSACTIONS.md#eligibility-and-limits).

| Command | Ordinary writes and size changes |
| --- | --- |
| `--write` | [Windows writeback](#windows-writeback) on eligible handles plus driver buffering. |
| `--write --ignore-case` | Driver buffering only unless you add `--sync`. |
| `--write --writeback` | Explicit Windows writeback. Conflicts with `--ignore-case`. |
| `--write --buffered` | [Driver buffering only](#buffered-writes), without the Windows file cache. |
| `--write --sync` | Bypass both buffers and publish before replying. |

Choose at most one of `--writeback`, `--buffered` and `--sync`. Set
`--staging-mib N` to a positive integer in MiB (default 8) to limit staged
file data per transaction, including on parity arrays.

**Call `FlushFileBuffers` on the file and check the result.** A successful
write can still be in memory. Close files and mappings before pressing Enter
or closing stdin. The host drains pending requests and checks for commit
failures before releasing the lock. Check its exit status. After an I/O error,
inspect a copy read-only before retrying: the failed commit may already be visible.

### Create and resize files

Create or open a regular file to overwrite, append, truncate or extend it.
Extensions read as zeros until written. Immutable files appear read-only.
For append-only files, request `FILE_APPEND_DATA` without `FILE_WRITE_DATA`;
the driver resolves EOF under the writer lock.

New files and directories inherit the parent UID and GID. Override either
independently with `--uid` and `--gid`. Use three octal digits with an optional
leading zero for `--file-mode` (default `0600`) and `--dir-mode` (default `0700`).
The parent's default ACL can further restrict permissions. These options require
`--write` and affect neither existing inodes nor Windows access:

```powershell
.\target\debug\btrfs-winfsp.exe --write --uid 1000 --gid 100 --file-mode 0660 --dir-mode 0770 copy.img X:
```

Initial `user.*` EAs and regular file allocation commit with the name. Invalid
EAs and reparse data fail before creation. WinFsp's automatic descriptor does
not become a Unix ACL. Supply an empty inheritance request or one auto-inherited
full-access grant to Everyone, with both file and directory inheritance or
neither. Explicit ACEs, restrictive inherited grants, protected or empty DACLs,
owner or group assignments and audit rules fail.

`FileAllocationInfo` can reserve a prefix without extending EOF, release whole
reserved sectors beyond EOF or truncate below EOF. Windows reports the larger
of rounded EOF and the inode's allocation charge, not a sparse extent map.
Reservations require non-parity data. An overwrite can replace reservations
and set initial EAs atomically with truncation. EAs require `FILE_WRITE_EA`
and no existing `user.*` attributes. Supersede, security changes and reparse
point edits are unsupported.

### Times, attributes and labels

Creation, access, modification and change times round down to 100 ns ticks
and clamp to the signed Windows range. Missing creation time reads as zero.

- Use `SetFileTime` for creation, access and last write times on eligible
  regular files and directories. `SetFileInformationByHandle` with `FileBasicInfo`
  also sets change time. All requested times commit together. Zero skips a
  field. A real edit updates change time unless supplied; writing back the
  reported values alone changes nothing. Btrfs reserves the Unix epoch
  (1970-01-01 00:00:00 UTC) for missing birth time, so setting it fails.
- Create, overwrite and basic information requests accept `NORMAL`, `ARCHIVE`,
  `TEMPORARY` and `NOT_CONTENT_INDEXED` as hints, not persistent DOS attributes.
  `TEMPORARY` neither enables caching nor deletes on close. Directories can
  return `DIRECTORY` unchanged. Setting `HIDDEN` or `SYSTEM`, changing `READONLY`
  or requesting other unsupported attributes rejects the whole edit, including times.
- The volume label callback accepts up to 32 valid UTF-16 code units. It changes
  the filesystem label, not the mount point. An empty label clears the name.
  Free space includes possible [profile-preserving growth](../../docs/TRANSACTIONS.md#chunk-growth).
  Positive free space on a read-only mount does not grant write access.

### Rename and delete

Rename within the mount. A file can atomically replace a closed regular file,
not a directory or another name for the source inode. The root, reparse points
and directories on the `--symlink-root` path cannot be renamed or deleted.

`DeleteFile` and `RemoveDirectory` mark a name or empty directory for deletion.
You can cancel the disposition. WinFsp waits for cleanup of the last handle
to that name. Other hard links remain usable. Cleanup cannot return errors;
the adapter logs failures and reports them on subsequent flushes and unmount.

Use `FILE_FLAG_DELETE_ON_CLOSE` when creating a regular file or opening one
without other registered handles. It requires a delete grant and a parent
that permits deletion. The name stays pending until cleanup. Directories,
supersede and overwrite of existing files reject this flag. POSIX unlink is
unsupported.

### Buffered writes

`--buffered` batches writes and EOF changes without Windows file caching.
Reads and file queries through any alias see staged data and lengths. Timestamps
become final at commit. Other mutations, flushes and buffered handle cleanup
drain pending changes. Process exit can lose unflushed data. A failed cleanup
flush disables further I/O and fails unmount.

Write-through and unbuffered handles and synchronous inodes bypass both
buffers and commit each write, even under Windows writeback.

### Windows writeback

Windows can acknowledge a write before the adapter receives it and send an
EOF extension separately from dirty pages. A crash can lose data or leave a
zero-filled extension. `FlushFileBuffers` flushes that file's cached pages
before the driver commits and waits for device barriers. A driver commit alone
cannot flush Windows pages. Space and I/O errors can arrive after a successful
write. Failed paging writes or cleanup fail subsequent flushes and unmount.

- **Hard links:** WinFsp 2.1 shares cache sections by name, not inode. All
  names of a multiply linked file bypass the Windows file cache. After removing
  links, close and reopen the surviving file objects to use the cache. Append-only
  handles and inodes also bypass it. Do not use writable mappings through
  multiple hard-link names.
- **Overwrites:** close all handles and mappings before `CREATE_ALWAYS` or
  `TRUNCATE_EXISTING`. WinFsp can purge dirty pages before the adapter rejects
  the overwrite with a sharing violation for an open binding. Between Open
  and Overwrite, the provisional handle excludes opens through every name.
  Windows decides whether rename can replace an open target.
- **Mappings:** a cleaned-up file object retains its inode and paging rights
  until `Close`, even after replacement. A mapped page can use the section's
  original object after a later writer requests unbuffered or write-through
  I/O. The stricter policy applies to paging writes until the last object closes.
- **Metadata:** explicit modification and change times override delayed pages
  until the next file flush. Flush before another batch of cached writes.
  WinFsp data caching requires an infinite file information timeout. Directory,
  EA, security and volume queries use separate zero timeouts. Aliases can
  still report stale sizes and times after flush. Use `--buffered` or `--sync`
  for fresh metadata and [user EAs](#extended-attributes) across names.
- **Shutdown:** the host requests a volume flush through the root and serves
  paging requests until file objects close. It then drains the dispatcher and
  syncs the driver. Open files or mappings can delay unmount indefinitely.
  Killing the host skips these steps.

## Symbolic links

WinFsp exposes `IO_REPARSE_TAG_SYMLINK` reparse points. The adapter resolves
chains inside the volume and reports a relative Windows target. `..` stops at
the mount root. Directory links carry the directory attribute; dangling links
appear as file links.

Absolute Unix targets are hidden by default. With `--symlink-root /prefix`,
`/etc/config` points to `prefix\etc\config` inside the volume. Use `/` for the
volume root. The prefix must name a directory without following links. Drive,
UNC and device paths are invalid. Listings omit unsafe or unrepresentable
targets and chains longer than 32 links. Creating, replacing or deleting
reparse points fails. In mapped mode every mapped user must be able to search
each traversed directory because WinFsp shares reparse data across callers.

## Extended attributes

`NtQueryEaFile` exposes Btrfs `user.*` attributes as Windows EAs, not alternate
data streams. Values retain embedded zeros. Enumerate names to distinguish
empty values from missing attributes. Names retain case. Only printable ASCII
names up to 255 bytes without Windows EA delimiters appear. Case-insensitive
collisions hide all matching names. If the list exceeds one WinFsp response,
the query returns `STATUS_EA_TOO_LARGE` but the file remains readable.

With `--write` and `FILE_WRITE_EA`, pass one or more unflagged
`FILE_FULL_EA_INFORMATION` records to `NtSetEaFile`. Align each next record
to four bytes and set the last offset to zero. A nonempty value sets or
replaces a binary attribute. Zero length deletes an existing attribute;
this interface cannot store an empty value.

Names match without regard to ASCII case. Replacements keep the stored spelling.
New names use lowercase `user.` and the supplied suffix. Duplicate or ambiguous
names, other namespaces, malformed records or deletion of a missing name reject
the entire batch. If any record sets a value, the resulting list must fit in
one response. Delete-only batches can shrink an oversized list in stages.

## Mount test

[Download the shared images](../../docs/VALIDATION.md#1-get-the-fixture-set)
into `target/fixtures/`. Use `TEMP` on NTFS and run from the workspace root
without backup or restore privileges enabled. The tests do not enable them.

```powershell
$env:BTRFS_FIXTURES = (Resolve-Path target/fixtures).Path
cargo test --locked -p btrfs-winfsp --test mount -- --ignored --nocapture
cargo test --locked -p btrfs-winfsp --bin btrfs-winfsp mapped_aliases -- --ignored
```

The mount test uses private directories and verifies images after unmount.
Set `BTRFS_COMPAT` to the absolute [matrix path](../../docs/READ_COMPATIBILITY.md)
to check link traversal, dangling links, EA enumeration, write denial and
mapped `FILE_FLAG_BACKUP_SEMANTICS` access. `mapped_aliases` checks DACLs for
hard links under searchable and unsearchable ancestors without mounting.

For writes, keep `BTRFS_FIXTURES` set and put `robocopy.exe` on `PATH`:

```powershell
cargo test --locked -p btrfs-winfsp --test write -- --ignored --nocapture
```

Tests edit private `populated.img` copies and recheck the originals, not real
disks or volumes. They cover locking, write and truncate visibility, append,
unbuffered I/O, flush, four timestamps, binary EA batches across aliases and
on directories, invalid batches, restricted descriptors, creation, rename,
replacement, delete cancellation and final cleanup.

- `cached_writes_flush_and_reopen` checks an earlier reader, partial pages,
  EOF, hard-link and direct I/O fallbacks, append protection, safe save, flush
  and read-only reopen. Paging and noncached write counters distinguish the
  default, explicit modes and `--ignore-case` fallback. `write_and_reopen`
  checks live alias metadata with `--buffered`.
- `copy_and_safe_save` copies from NTFS with `CopyFileW` and `robocopy /COPY:DAT`,
  flushes a temporary file and replaces a closed document with `MoveFileExW`.
  A read-only reopen checks bytes, modification times, UID, GID and permissions.

To check array selection, create two new 256 MiB regular files on Linux and
run `mkfs.btrfs -m raid1 -d raid1 raid1-1.img raid1-2.img`. Transfer both to
`BTRFS_FIXTURES` and run `cargo test --locked -p btrfs-winfsp --test array -- --ignored`.
The test selects a new branch on private copies, writes with reversed member
order and verifies both replicas after unmount.

## Manual drive-letter mount

In a new scratch directory on Linux or WSL with `btrfs-progs`:

```sh
mkdir -p root/docs
printf 'WinFsp smoke\n' > root/docs/hello.txt
truncate -s 256M smoke.img empty.img
mkfs.btrfs -q -L smoke --rootdir root smoke.img
mkfs.btrfs -q empty.img
```

Copy both images to `C:\Temp`. Pick an **unused** drive letter and run in
the build PowerShell:

```powershell
$before = (Get-FileHash C:\Temp\smoke.img).Hash
.\target\debug\btrfs-winfsp.exe C:\Temp\smoke.img X:
```

In another PowerShell in the same session:

```powershell
Get-ChildItem X:\ -Recurse                      # docs and docs\hello.txt
Get-Content X:\docs\hello.txt                  # WinFsp smoke
Set-Content X:\new.txt 'must fail'             # expect an error
Add-Content X:\docs\hello.txt 'must fail'     # expect an error
Test-Path X:\new.txt                          # False
Get-Content X:\docs\hello.txt                  # unchanged
```

Press Enter in the first terminal. Verify that
`$before -eq (Get-FileHash C:\Temp\smoke.img).Hash` returns `True`. Repeat
with `empty.img`: `Get-ChildItem X:\` should succeed with no entries.

## Licensing

The Windows executable links the [WinFsp Rust bindings](https://github.com/SnowflakePowered/winfsp-rs)
under GPL-3.0. The [WinFsp license](https://github.com/winfsp/winfsp/blob/master/License.txt)
applies to the runtime and DLL.
