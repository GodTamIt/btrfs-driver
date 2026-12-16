# btrfs-winfsp

`btrfs-winfsp IMAGE MOUNTPOINT [SUBVOLUME_ID]` mounts a Btrfs filesystem
read-only by default on Windows. Omit the ID for the default subvolume or
supply a numeric ID such as `5` for the top-level tree. Repeat `--member PATH`
for each additional member. Use disposable images or read-only virtual disks.
Keep every member unchanged until unmount. Use `--degraded` only for
[read-only inspection](../../docs/BRINGUP.md#opening-a-volume) when redundant
stripes cover every missing member. An absent device may hold newer data.

In read-only mode the path backend accepts regular files, explicit
`\\.\PhysicalDriveN` devices, volumes (`\\.\X:` or `\\?\Volume{GUID}`), and
partition paths of the form `\\?\GLOBALROOT\Device\HarddiskN\PartitionM`.
Each member begins at byte zero of its path. The adapter does not discover
partitions or scan other disks.

Lookup is case-sensitive by default. Directory listings exclude non-UTF-8 names, names
containing Win32 path or stream delimiters, wildcards, or control characters,
reserved DOS device names, and names ending in a dot or space.

`--ignore-case` uses Windows ordinal comparison for each component and
preserves the stored spelling. It neither normalizes Unicode nor picks a
winner when two names compare equal. Both names are omitted from listings
and opening either spelling fails, even for hard links. A lookup may need a
complete directory scan. This mode requires an unrestricted mount without
`--symlink-root`, `--act-as`, `--identity-map` or `--writeback`.
`--write --ignore-case` uses driver buffering only unless you select `--sync`.

On a writable mount, lookup and mutation share the same namespace lock.
Create preserves the requested leaf spelling and cannot add a second name
that compares equal. Rename can change the case of the source name. To
replace an existing destination, use its exact spelling. Ambiguous names
cannot be removed or replaced in this mode. Mount case-sensitively to
resolve collisions.

The adapter reports creation, access, modification, and change times in
100-nanosecond intervals, rounded down to the preceding tick and clamped
to the signed Windows time range. A missing creation time is reported as zero.

Free space estimates include possible [profile-preserving growth](../../docs/TRANSACTIONS.md#chunk-growth).
A positive figure on a read-only mount does not grant write access.
By default anyone with access to the mount can read
its contents. Select at most one [access policy](../../docs/ARCHITECTURE.md#access-policy):

- `--act-as uid=1000,gid=1000,groups=10:20` enforces one credential for all callers.
- `--identity-map PATH` synthesizes protected, read-only Windows DACLs. Write
  one `SID uid=N,gid=N[,groups=N:N]` row per user in a UTF-8 file. Blank lines
  and lines starting with `#` are ignored. For the current Windows account:

```powershell
$sid = [System.Security.Principal.WindowsIdentity]::GetCurrent().User.Value
"$sid uid=1000,gid=1000,groups=10:20" | Set-Content -Encoding ascii identity.map
.\target\debug\btrfs-winfsp.exe raid1-1.img X: --member raid1-2.img --identity-map identity.map
```

Only resolvable, numeric user SIDs are accepted. Groups, duplicates, an empty
map, and maps requiring a descriptor larger than 1,024 bytes fail the mount.
No account receives implicit Unix root privileges. `SetSecurity` is rejected.
Mapped mounts deny backup-intent opens when WinFsp reports backup or restore
privilege. Ordinary directory opens using `FILE_FLAG_BACKUP_SEMANTICS` without
these privileges remain subject to the same DACL as other opens.

Each mount uses one Tokio runtime and configures WinFsp for up to 100 pending
requests. File reads fill WinFsp's buffers directly. The host waits for pending
callbacks to finish before it unmounts.

## Read-only caching

On unrestricted read-only mounts, `--read-cache full` (the default) allows
WinFsp to cache file data and information for the lifetime of the mount.
`--read-cache lookups` keeps only the adapter's bounded caches of exact paths
and packed EA sizes. `--read-cache off` disables both layers. The driver's
verified block cache is independent of these settings. Keep the backing
storage unchanged even with caching off.

`--write`, `--act-as` and `--identity-map` reject `--read-cache` and do not
share adapter lookup results between requests. Credential checks use zero
info timeouts and bypass the Windows file cache. Mapped opens check privileges
on each request and build the DACL from the ancestors of the actual path, including
when multiple names refer to one inode.

Run the [native benchmark](../../docs/WINDOWS_PERFORMANCE.md) to compare the
three modes and measure writable mounts on disposable image copies.

## Writable mounts

`btrfs-winfsp --write IMAGE MOUNTPOINT` **changes the backing storage in place**.
Use a private copy of a disposable image and restrict access to the mount.
Anyone who can reach it can request writes. The adapter does not infer Unix
identities from Windows accounts. `--write` conflicts with `--act-as` and
`--identity-map`. Supply a numeric ID after the mount point to edit a
non-default writable tree. Nested roots remain read-only through their parent.

For a complete array, supply only regular images, one per member. For example:

```powershell
.\target\debug\btrfs-winfsp.exe --write copy-2.img X: 256 --member copy-1.img
```

For a single member, supply an image or an explicit volume path (`\\.\X:`,
`\\?\Volume{GUID}` or `\\?\GLOBALROOT\Device\HarddiskN\PartitionM`, without a
trailing slash). The driver requires an exclusive lock for the entire mount.
It rejects whole Windows disks, busy volumes and unsupported layouts without
falling back to a read-only mount. Keep all other writers off the storage,
including writers on other hosts. See [transaction limits](../../docs/TRANSACTIONS.md#eligibility-and-limits).

Create or open a regular file to overwrite bytes, append, truncate or extend
it. Immutable files appear read-only. For append-only files, request
`FILE_APPEND_DATA` without `FILE_WRITE_DATA`; the driver resolves EOF under
the writer lock. Extensions read as zeros until written.

| Command | Ordinary writes and size changes |
| --- | --- |
| `--write` | [Windows writeback](#windows-writeback) on eligible handles and driver buffering. |
| `--write --writeback` | Explicitly select Windows writeback. Conflicts with `--ignore-case`. |
| `--write --buffered` | [Driver buffering only](#buffered-writes), without the Windows file cache. |
| `--write --sync` | Bypass both buffers and publish before replying. |

Select at most one of `--writeback`, `--buffered` and `--sync`. **Call
`FlushFileBuffers` on the file and check the result** before relying on
buffered data. On Enter or EOF the host drains pending requests and checks
for commit failures before releasing the lock. After an I/O failure, inspect a
copy read-only before retrying: a failed publication may already be visible.

The WinFsp volume label callback accepts up to 32 UTF-16 code units and
rejects invalid Unicode. Changes apply to the filesystem, not the mount
point. An empty label clears the stored name.

On eligible regular files and directories, `SetFileTime` sets creation, last
access and last write times. `SetFileInformationByHandle` with `FileBasicInfo`
also sets change time. The requested times commit together at 100 ns precision.
Zero omits a field. A real edit updates change time unless supplied explicitly.
Writing back the reported values alone leaves the inode unchanged. Btrfs uses
the Unix epoch (1970-01-01 00:00:00 UTC) for a missing creation time, so a
request to set that exact birth time fails. Use `--buffered` or `--sync` for
fresh timestamps and [user EAs](#extended-attributes) across hard links.

Create, overwrite and basic information requests accept `NORMAL`, `ARCHIVE`,
`TEMPORARY` and `NOT_CONTENT_INDEXED` as hints. They do not persist as DOS
attributes. `TEMPORARY` does not enable caching or delete the file on close.
A directory can report its `DIRECTORY` bit back unchanged. Requests to set
`HIDDEN` or `SYSTEM`, change `READONLY` or apply other unsupported attributes
fail as a whole, even with valid times.

New files and directories take the parent directory's Unix UID and GID by
default. Use `--uid` and `--gid` to override either ID independently. Set
`--file-mode` (default `0600`) and `--dir-mode` (default `0700`) with three
octal digits and an optional leading zero. The parent's default ACL can
further restrict these permissions. These options require `--write` and do
not change existing inodes or control Windows access. For example:

```powershell
.\target\debug\btrfs-winfsp.exe --write --uid 1000 --gid 100 --file-mode 0660 --dir-mode 0770 copy.img X:
```

Initial `user.*` EAs and a regular file's allocation request commit with the
name. Invalid EAs and reparse data fail before creation. WinFsp's automatic
security descriptor does not become a Unix ACL. The adapter accepts an empty
inheritance request or a single auto-inherited full-access grant to Everyone
(with or without both file and directory inheritance). It rejects explicit
ACEs, restrictive inherited grants, protected or empty DACLs, owner or group
assignments and audit rules.

`FileAllocationInfo` can reserve a file prefix without extending EOF, release
whole reserved sectors beyond EOF or truncate a file when the requested size
is smaller than EOF. Windows sees the larger of rounded EOF and the inode's
allocation charge. This is not a physical extent map for sparse files.
Reservations use the driver's [transaction limits](../../docs/TRANSACTIONS.md#eligibility-and-limits)
and require non-parity data. An overwrite can replace the reservations
and supply initial EAs in the same publication as truncation. Supplying EAs
requires `FILE_WRITE_EA` and a file without existing `user.*` attributes.
The adapter rejects supersede and changes to Windows security or reparse
points.

Rename files or directories within the mount. A rename can atomically replace
a closed regular file with another file. It cannot replace a directory or a
second name for the source inode. The mount root, reparse points and directories
on the configured `--symlink-root` path cannot be renamed or deleted.

Use `DeleteFile` or `RemoveDirectory` to remove a file name or empty directory.
The delete disposition can be cancelled. WinFsp defers removal until the last
handle to that name is cleaned up; other hard links remain usable. Windows
cannot report an error from cleanup. If removal fails, the adapter logs it and
reports an error on subsequent flushes and unmount. `FILE_FLAG_DELETE_ON_CLOSE`
requires a regular file, a delete grant and a parent that permits deletion.
Use it on creation or when opening an existing file without other registered
handles. The name stays pending until cleanup. Directories, supersede and
overwrite of existing files do not accept this flag. POSIX-style unlink is
not supported.

Directory enumeration retains one listing per open handle. Resuming a scan
returns the original entries and sizes. Restart the scan or open the directory
again for a new listing. Windows can cache directory information under writeback.

### Buffered writes

`--write --buffered` lets ordinary writes and EOF changes share a driver
transaction without Windows file caching. The driver reports staged lengths
to WinFsp, finalizing timestamps on commit. Write-through and unbuffered handles
and synchronous inodes still commit each write. Reads and file information
queries see staged data through any alias without forcing a commit. Other
mutations, flushes and buffered handle cleanup drain pending changes.
**Call `FlushFileBuffers` and check the result** before relying on stored
data. A successful buffered write can be lost on process exit. Cleanup has
no error result; a failed flush disables further I/O and fails unmount.

### Windows writeback

`--write` enables the Windows Cache Manager for eligible regular files in
addition to driver buffering. `--write --writeback` selects this explicitly.
Windows can acknowledge a write before the adapter receives the bytes. It
can send an EOF extension separately from the dirty pages. A crash before
flush can lose data or leave a zero-filled extension.

**Call `FlushFileBuffers` on the file and check the result.** WinFsp flushes
that file's cached pages before the adapter commits staged data and waits for
the device barriers. A driver commit alone cannot flush pages still held by
Windows. Space and I/O errors can arrive after a successful write. Cleanup
cannot report them to the client. A failed paging write or cleanup makes
subsequent flushes and unmount report failure.

Handles to the same name share a Windows cache section. WinFsp 2.1 indexes
sections by name, not inode, so files with multiple hard links bypass the
Windows file cache through every name. When only one name remains, close
and reopen the surviving file objects before using the cache. Append-only
handles, append-only and synchronous inodes, write-through handles and
unbuffered handles also bypass it. Write-through and unbuffered handles and
synchronous inodes bypass driver buffering too. Do not use writable mappings
through multiple hard-link names.

Close all handles and mappings before opening a file with `CREATE_ALWAYS`
or `TRUNCATE_EXISTING`: WinFsp can purge dirty pages before the adapter can
reject an unsupported overwrite. The adapter returns a sharing violation for
such an overwrite while any binding remains open. Between Open and
Overwrite, the provisional handle excludes competing opens through every
name. Windows still decides whether a rename may replace an open target.
A cleaned-up file object can outlive its name. The adapter keeps its inode
and paging authority until `Close`, independent of the replacement's name
and contents. A mapped page can use the section's original file object even if a later writer
requested unbuffered or write-through I/O. The stricter publication policy
then applies to paging writes until the last file object closes.

An explicit modification or change time takes precedence over delayed pages
until the next file flush. Flush after setting times before starting another
batch of cached writes.

WinFsp requires an infinite file information timeout for data caching.
Separate zero timeouts keep directory, EA, security and volume queries from
inheriting it. A hard-link alias can still report old file sizes and
timestamps even after a flush. Use `--buffered` for fresh metadata across names.

Close all regular files and unmap views before pressing Enter or closing
standard input. The host requests a Windows volume flush through the root,
waits for file objects to close while still serving paging requests, then
drains the dispatcher and performs a final driver sync. A client that keeps
a file or mapping open can delay unmount indefinitely. Check the host's exit
status. Killing it bypasses these steps.

## Symbolic links

WinFsp exposes symbolic links as `IO_REPARSE_TAG_SYMLINK` reparse points.
The adapter resolves chains inside the selected volume before reporting a
relative Windows target. `..` stops at the mount root. Links to directories
carry the directory attribute; dangling links appear as file links.

Absolute Unix targets are hidden by default. With `--symlink-root /prefix`,
`/etc/config` refers to `prefix\etc\config` inside the mounted volume. Use `/`
for the volume root. The prefix must name a directory without following links.
Drive, UNC and device paths are not valid targets. Listings omit unsafe or
unrepresentable targets and chains longer than 32 links. The mount rejects
requests to create, replace or delete reparse points. In mapped mode all
mapped users must be able to search the directories traversed when resolving
a link, because WinFsp shares reparse data across callers.

## Extended attributes

`NtQueryEaFile` returns Btrfs `user.*` attributes as Windows EAs, not alternate
data streams. Values retain all bytes, including embedded zeros. Enumerate the
names to distinguish an empty value from a missing attribute. Names keep their
case, but all names in a case-insensitive collision are omitted. Only printable
ASCII names of at most 255 bytes without Windows EA delimiters are exposed.
If the complete list exceeds one WinFsp response, the query returns
`STATUS_EA_TOO_LARGE`. The file remains readable.

With `--write` and `FILE_WRITE_EA`, pass one or more unflagged
`FILE_FULL_EA_INFORMATION` records to `NtSetEaFile`. Align each next record
to a four-byte boundary and set the last offset to zero. A nonempty value
sets or replaces a binary `user.*` attribute. A zero-length value deletes an
existing attribute; this interface cannot store an empty value.

The whole list commits together. Names match without regard to ASCII case.
Replacements preserve the stored spelling. New names use the lowercase
`user.` prefix and retain the supplied suffix. Duplicate or ambiguous names,
other namespaces, malformed records and missing deletions reject the entire
request. If any record sets a value, the resulting list must fit in one
WinFsp response. Delete-only requests can shrink an oversized list in stages.

## Build and run on Windows x64

Install [WinFsp 2.1](https://winfsp.dev/), Rust for `x86_64-pc-windows-msvc`,
Visual Studio's C++ build tools with the Windows SDK, and LLVM with `libclang.dll`
for bindgen. In a Developer PowerShell at the workspace root, adjust these
installation paths if necessary:

```powershell
$env:LIBCLANG_PATH = "$env:ProgramFiles\LLVM\bin"
$env:Path = "${env:ProgramFiles(x86)}\WinFsp\bin;$env:Path"
cargo test -p btrfs-winfsp
cargo build -p btrfs-winfsp
```

The build uses the bundled import library and delay-loads `winfsp-x64.dll`.
Keep the WinFsp `bin` directory on `PATH` when running the executable. On other
operating systems the command exits with a diagnostic rather than mounting.

## Mount test

[Download the shared images](../../docs/VALIDATION.md#1-get-the-fixture-set)
into `target/fixtures/`. With `TEMP` on NTFS, run this from the workspace root:

```powershell
$env:BTRFS_FIXTURES = (Resolve-Path target/fixtures).Path
cargo test --locked -p btrfs-winfsp --test mount -- --ignored --nocapture
cargo test --locked -p btrfs-winfsp --bin btrfs-winfsp mapped_aliases -- --ignored
```

The mount test uses private directory mounts and verifies each image after
unmount. `mapped_aliases` checks the DACL for hard links under searchable
and unsearchable ancestors on a private image copy without mounting it.
Set `BTRFS_COMPAT` to the absolute path of the [compatibility matrix](../../docs/READ_COMPATIBILITY.md)
to also check link traversal, dangling links, EA enumeration, write denial and
mapped access with `FILE_FLAG_BACKUP_SEMANTICS`. Run without backup and restore
privileges enabled. The test does not enable privileges.

To check writes separately, keep the same `BTRFS_FIXTURES` and run:

```powershell
cargo test --locked -p btrfs-winfsp --test write -- --ignored --nocapture
```

The tests mount only private copies of `populated.img`. They check locking,
write and truncate visibility across handles, append, unbuffered I/O, flush,
all four timestamps and multi-record binary EA edits across aliases and on a
directory, rejection of invalid batches and restricted descriptors, creation,
rename, replacement, delete cancellation and final cleanup.

`cached_writes_flush_and_reopen` exercises plain `--write` with a reader
opened before the writer, partial pages, EOF changes, hard-link and direct
I/O fallbacks, append protection, safe save, explicit flush and a read-only
reopen after shutdown. The tests use WinFsp's paging and noncached write
counters to check the default, each explicit mode and the `--ignore-case`
fallback. `write_and_reopen` uses `--buffered` to check live alias metadata.

`copy_and_safe_save` requires `robocopy.exe` on `PATH`. It copies files from
NTFS with `CopyFileW` and `robocopy /COPY:DAT`, then flushes a temporary file
and replaces a closed document with `MoveFileExW`. It checks data, copy
modification times, UID, GID and permissions after a read-only reopen. The
suite verifies the original fixtures again afterwards. It does not test a
real disk or volume.

To exercise array selection, create two new 256 MiB regular files named
`raid1-1.img` and `raid1-2.img` on Linux. Format them together with
`mkfs.btrfs -m raid1 -d raid1 raid1-1.img raid1-2.img`. Transfer both to
`BTRFS_FIXTURES` and run `cargo test --locked -p btrfs-winfsp --test array -- --ignored`.
The test selects a new branch on disposable copies, writes with reversed
member order and checks both replicas after unmount.

## Manual drive-letter mount

In a new scratch directory on Linux (or WSL) with `btrfs-progs`:

```sh
mkdir -p root/docs
printf 'WinFsp smoke\n' > root/docs/hello.txt
truncate -s 256M smoke.img empty.img
mkfs.btrfs -q -L smoke --rootdir root smoke.img
mkfs.btrfs -q empty.img
```

Copy both images to `C:\Temp` on Windows. Pick an **unused** drive letter and
run in the same PowerShell as the build:

```powershell
$before = (Get-FileHash C:\Temp\smoke.img).Hash
.\target\debug\btrfs-winfsp.exe C:\Temp\smoke.img X:
```

In a second PowerShell in the same session:

```powershell
Get-ChildItem X:\ -Recurse                      # docs and docs\hello.txt
Get-Content X:\docs\hello.txt                  # WinFsp smoke
Set-Content X:\new.txt 'must fail'             # expect an error
Add-Content X:\docs\hello.txt 'must fail'     # expect an error
Test-Path X:\new.txt                          # False
Get-Content X:\docs\hello.txt                  # unchanged
```

Press Enter in the first terminal to unmount (EOF also unmounts). Verify
`$before -eq (Get-FileHash C:\Temp\smoke.img).Hash` returns `True`. Repeat
with `empty.img`: `Get-ChildItem X:\` should succeed with no entries.

## Licensing

The Windows executable links the [WinFsp Rust bindings](https://github.com/SnowflakePowered/winfsp-rs)
under GPL-3.0. The [WinFsp license](https://github.com/winfsp/winfsp/blob/master/License.txt)
applies to the runtime and DLL.
