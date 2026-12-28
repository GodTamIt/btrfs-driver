# btrfs-winfsp

`btrfs-winfsp` mounts a Btrfs filesystem on Windows through
[WinFsp](https://winfsp.dev/). Mounts are read-only by default, and `--write`
edits the backing storage in place. This page walks you through building the
adapter and mounting a volume, then describes how Windows names, permissions,
caching, links and extended attributes map onto Btrfs, and how to run the
native tests.

> [!WARNING]
> Use disposable images or read-only virtual disks, and keep every member
> unchanged until unmount. A writable mount changes the backing storage in
> place, so give it private disposable copies.

## Build and run on Windows x64

You need:

- [WinFsp 2.1](https://winfsp.dev/)
- Rust for `x86_64-pc-windows-msvc`
- Visual Studio's C++ build tools with the Windows SDK
- LLVM with `libclang.dll` for bindgen

From the workspace root in Developer PowerShell, run the following, adjusting
the paths to your installation:

```powershell
$env:LIBCLANG_PATH = "$env:ProgramFiles\LLVM\bin"
$env:Path = "${env:ProgramFiles(x86)}\WinFsp\bin;$env:Path"
cargo test -p btrfs-winfsp
cargo build -p btrfs-winfsp
```

The executable uses the bundled import library and delay-loads
`winfsp-x64.dll`, so keep WinFsp's `bin` directory on `PATH`. On other
operating systems, it exits with a diagnostic.

## Mount a volume read-only

The command line is `btrfs-winfsp IMAGE MOUNTPOINT [SUBVOLUME_ID]`. To try it
with a [smoke image](../../docs/VALIDATION.md#1-get-the-fixture-set) on an
unused `X:`:

```powershell
.\target\debug\btrfs-winfsp.exe target\fixtures\populated.img X:
```

Press Enter or close stdin to unmount.

- **Mount point:** choose an unused drive letter or an empty NTFS directory.
  Prefer a drive letter if you work with many small files: Windows takes
  [about twice as long](../../docs/WINDOWS_PERFORMANCE.md) to create them in a
  mounted directory.
- **Subvolume:** omit the ID for the default subvolume, or give a numeric ID
  (`5` for the top level).
- **Members:** repeat `--member PATH` for each additional member.

### Backing storage

Read-only mounts accept:

- regular files
- `\\.\PhysicalDriveN`
- volumes (`\\.\X:` or `\\?\Volume{GUID}`)
- partitions (`\\?\GLOBALROOT\Device\HarddiskN\PartitionM`)

Each member starts at byte zero of its path. The adapter neither discovers
partitions nor scans disks.

### Missing members

Use `--degraded` only when surviving stripes cover every missing member. Be
careful, because an absent member can hold newer data. A read-only mount is the
safe way to [inspect the survivors](../../docs/BRINGUP.md#opening-a-volume).
Adding `--write` makes the missing members permanently stale. Read about
[degraded writes](../../docs/BRINGUP.md#degraded-writes) first.

### How the host serves requests

Each mount uses one Tokio runtime and allows up to 100 pending WinFsp
requests. Reads fill WinFsp buffers directly. Before unmounting, the host
waits for callbacks to finish.

## Writable mounts

`btrfs-winfsp --write IMAGE MOUNTPOINT` **changes backing storage in place**,
so use private disposable copies.

> [!WARNING]
> By default anyone who can reach a writable mount can modify eligible files
> and create Unix device nodes. Restrict access or use a [permission policy](#permissions).
> The adapter never opens a device node, but a later Linux mount can use it.

For an array, supply one regular image per member:

```powershell
.\target\debug\btrfs-winfsp.exe --write copy-2.img X: 256 --member copy-1.img
```

For a single member, use an image or an explicit volume or partition path as
in [Backing storage](#backing-storage), without a trailing slash. Supply a
subvolume ID to edit a non-default writable tree. Nested roots remain
read-only through their parent.

To create or delete subvolumes and snapshots on the live mount, use
[`btrfs-admin --mount X:`](../../docs/ADMIN.md#manage-a-mounted-filesystem).

### RAID5 and RAID6 writes

> [!WARNING]
> File writes can update partially occupied RAID5/6 rows by default. A crash
> or I/O failure can leave parity stale for **previously committed data**
> (the RAID write hole). A later member failure can then cause data loss.
> Keep every member and scrub after an interruption.

Use `--write --full-stripe-writes` to require completely free rows instead.
This avoids updating live parity but can require more free space. `--sync`
alone doesn't prevent the write hole.

### Locking and eligibility

The driver requires an exclusive lock for the whole mount. It rejects whole
Windows disks, busy volumes and unsupported layouts, and it doesn't fall back
to read-only. Exclude all other writers, including those on other hosts. See
[transaction limits](../../docs/TRANSACTIONS.md#eligibility-and-limits) for
what the driver can edit.

### Pending tree logs

A pending tree log blocks writes unless you opt into
[verified replay](../../docs/TRANSACTIONS.md#tree-log-replay) with
`--write --replay-log`. If you only want to inspect the committed roots
without writing, use `--ignore-log` instead, but recent fsynced changes may be
missing.

### Choose a write mode

The write mode decides where ordinary writes and size changes wait before they
reach the disk:

| Command | Ordinary writes and size changes |
| --- | --- |
| `--write` | [Windows writeback](#windows-writeback) on eligible handles plus driver buffering. |
| `--write` with `--ignore-case`, `--act-as` or `--identity-map` | Driver buffering only unless you add `--sync`. |
| `--write --writeback` | Explicit Windows writeback. Conflicts with `--ignore-case` and permission policies. |
| `--write --buffered` | [Driver buffering only](#buffered-writes), without the Windows file cache. |
| `--write --sync` | Bypass both buffers and publish each change, including names, before replying. |

Choose at most one of `--writeback`, `--buffered` and `--sync`.

To limit staged file data per transaction, including on parity arrays, set
`--staging-mib N` to a positive integer in MiB. The default is 8.

### Flush and unmount safely

**Call `FlushFileBuffers` on the file and check the result.** A successful
write, rename or deletion can still be in memory. As on NTFS, closing a handle
doesn't flush it. The adapter publishes pending changes every five seconds, so
a crash can lose the changes since then.

- Close files and mappings before pressing Enter or closing stdin.
- The host drains pending requests and checks for commit failures before
  releasing the lock, so check its exit status.
- After an I/O error, inspect a copy read-only before retrying, because the
  failed commit may already be visible.

### Backing image I/O and discard

Use `--direct-image` with `--write` to bypass Windows data caching on the
backing images. This is independent of the cache policy for files on the
mount.

- The driver checks sector and buffer alignment on the locked handle and
  still flushes at each publication barrier.
- The option rejects raw volumes and doesn't fall back to cached I/O.

Use [paired trials](../../docs/WINDOWS_PERFORMANCE.md) to measure the tradeoff
on your storage.

Use [`--trim` or `--discard`](../../docs/ADMIN.md#device-trim-and-continuous-discard)
only if you can give up recovery of deleted files. Both require `--write`.

### Create and resize files

Create or open a regular file to overwrite, append, truncate or extend it.
Extensions read as zeros until written, and immutable files appear read-only.
For append-only files, request `FILE_APPEND_DATA` without `FILE_WRITE_DATA`;
the driver resolves EOF under the writer lock.

On unrestricted mounts, new files and directories inherit the parent's UID
and GID. A permission policy instead uses the declared user and primary group.
These options require `--write` and affect only new inodes:

- **`--uid` and `--gid`:** override the owner and group independently on unrestricted mounts.
- **`--file-mode` (default `0600`) and `--dir-mode` (default `0700`):** use
  three octal digits with an optional leading zero. The parent's default ACL
  can further restrict permissions.

```powershell
.\target\debug\btrfs-winfsp.exe --write --uid 1000 --gid 100 --file-mode 0660 --dir-mode 0770 copy.img X:
```

Initial `user.*` EAs and regular file allocation commit with the name. Invalid
EAs and reparse data fail before creation.

WinFsp's automatic descriptor doesn't become a Unix ACL. Supply an empty
inheritance request or one auto-inherited full-access grant to Everyone, with
both file and directory inheritance or neither. These descriptors fail:

- explicit ACEs
- restrictive inherited grants
- protected or empty DACLs
- owner or group assignments
- audit rules

`FileAllocationInfo` can reserve a prefix without extending EOF, release whole
reserved sectors beyond EOF or truncate below EOF. Windows reports the larger
of rounded EOF and the inode's allocation charge, not a sparse extent map.
With `--full-stripe-writes`, the first write to a RAID5/6 reservation
requires space for a fresh row.

An overwrite can replace reservations and set initial EAs atomically with
truncation. EAs require `FILE_WRITE_EA` and no existing `user.*` attributes
other than `user.DOSATTRIB`. `FILE_SUPERSEDE` instead replaces a name with a
new file, leaving other hard links on the previous inode. Request `DELETE`
and close other handles and mappings first. The new inode takes its owner,
mode, allocation, DOS attributes and EAs from the creation policy and request.
Explicit security changes remain unsupported.

Windows file IDs are mount-local. WinFsp 2.1 captures the ID on Open or
Create and can't replace it later. A supersede gets a fresh ID before
Overwrite, even when another name still refers to the old inode. Reparse
conversion keeps the exclusive placeholder's ID. Subsequent opens and
listings use the same IDs until unmount; don't persist them across mounts.

### Times, attributes and labels

Creation, access, modification and change times round down to 100 ns ticks
and clamp to the signed Windows range. A missing creation time reads as zero.

On eligible regular files and directories, use `SetFileTime` to set creation,
access and last write times. `SetFileInformationByHandle` with `FileBasicInfo`
also sets change time.

- All requested times commit together, and zero skips a field.
- A real edit updates change time unless you supply it. Writing back the
  reported values alone changes nothing.
- Btrfs reserves the Unix epoch (1970-01-01 00:00:00 UTC) for missing birth
  time, so setting it fails.

`HIDDEN`, `SYSTEM` and `READONLY` persist in the ASCII hexadecimal mask in
`user.DOSATTRIB`. An overwrite merges flags; basic information replaces them
and commits them together with the requested times. `NORMAL` clears all three.
Passing zero in Windows `FileBasicInfo` leaves the flags unchanged. Other
stored bits survive. Unrecognized formats, including binary Samba records,
aren't decoded or rewritten.
The EA interface reserves this name, including alternate case spellings.

`READONLY` on a file prevents new data writers, deletion and replacement.
It doesn't revoke earlier grants, change Unix modes or prevent clearing the
flag through `FILE_WRITE_ATTRIBUTES`. Immutable inodes stay protected.
`NORMAL`, `ARCHIVE`, `TEMPORARY` and `NOT_CONTENT_INDEXED` don't persist.
Unsupported attributes reject the entire request.

The volume label callback accepts up to 32 valid UTF-16 code units. It
changes the filesystem label, not the mount point, and an empty label clears
the name. Free space includes possible
[profile-preserving growth](../../docs/TRANSACTIONS.md#chunk-growth). Positive
free space on a read-only mount doesn't grant write access.

### Rename and delete

Rename works within the mount. A file can atomically replace a regular file,
but not a directory or another name for the source inode. The root,
reparse points and directories on the `--symlink-root` path can't be renamed
or deleted.

`DeleteFile` and `RemoveDirectory` mark a name or empty directory for
deletion, and you can cancel the disposition. Ordinary Windows deletion waits
for cleanup of the last handle to that name. POSIX disposition and rename
flags let a regular file lose its name while still open. A POSIX delete
belongs to the file object that requested it; cancelling on another handle
doesn't disarm it. Existing handles keep the previous inode until `Close`,
even after the name is reused.

A POSIX delete also removes an empty directory that is still open. Queries
through its other handles then fail, even after the name is reused.

With Windows writeback you can unlink or replace a file with open readers.
If a handle on the victim name has had `FILE_WRITE_DATA` since the last
file object closed, either operation can report access denied or a sharing
violation while the file is open. You can delete or replace a closed file as
soon as its last cleanup flush completes, even if Windows defers Close. Only a
POSIX delete of a file with other hard links still waits for Close. Even a
direct writer can leave a dirty mapping on a reader's file object. WinFsp 2.1
can purge deleted pages without flushing them, and a displaced mapping can
delay shutdown indefinitely. Close the handles and mappings first, or use
`--buffered` or `--sync` for open writers.

Windows still enforces sharing rules. Cleanup can't return errors, so the
adapter logs failures and reports them on subsequent flushes and unmount.

You can also use `FILE_FLAG_DELETE_ON_CLOSE` when creating a regular file or
opening one without other registered handles. It requires a delete grant and
a parent that permits deletion, and the name stays pending until cleanup.

Directories, supersede and overwrite of existing files reject this flag.

### Buffered writes

`--buffered` [batches data, names and attributes](../../docs/TRANSACTIONS.md#publication-and-buffering)
without Windows file caching. Reads and file queries through any alias see
staged data, lengths and timestamps.

- Process exit can lose unflushed changes.
- A failed periodic flush disables further I/O and fails unmount.

Write-through and unbuffered handles and synchronous inodes bypass both
buffers and commit each write, even under Windows writeback.

### Windows writeback

Windows can acknowledge a write before the adapter receives it, and it can
send an EOF extension separately from dirty pages.

> [!WARNING]
> A crash can lose data or leave a zero-filled extension. Space and I/O errors
> can arrive after a successful write, and failed paging writes or cleanup
> fail subsequent flushes and unmount.

`FlushFileBuffers` flushes that file's cached pages before the driver commits
and waits for device barriers. A driver commit alone can't flush Windows
pages.

- **Hard links:** WinFsp 2.1 shares cache sections by name, not inode, so all
  names of a multiply linked file bypass the Windows file cache. After
  removing links, close and reopen the surviving file objects to use the
  cache. Append-only handles and inodes also bypass it. Don't use writable
  mappings through multiple hard-link names.
- **Overwrites:** close all handles and mappings before `CREATE_ALWAYS` or
  `TRUNCATE_EXISTING`. WinFsp can purge dirty pages before the adapter rejects
  the overwrite with a sharing violation for an open binding. Between Open
  and Overwrite, the provisional handle excludes opens through every name.
  Windows decides whether rename can replace an open target.
- **Mappings:** a cleaned-up file object keeps its inode and paging rights
  until `Close`, even after replacement. A mapped page can use the section's
  original object after a later writer requests unbuffered or write-through
  I/O. The stricter policy applies to paging writes until the last object
  closes. After rename replacement, the driver publishes paging writes on
  the displaced file immediately because a volume flush can't find it by name.
- **Metadata:** explicit modification and change times override delayed pages
  until the next file flush, so flush before another batch of cached writes.
  WinFsp data caching requires an infinite file information timeout.
  Directory, EA, security and volume queries use separate zero timeouts.
  Aliases can still report stale sizes and times after flush, so use
  `--buffered` or `--sync` for fresh metadata and
  [user EAs](#extended-attributes) across names.
- **Shutdown:** the host requests a volume flush through the root and serves
  paging requests until file objects close. It then drains the dispatcher and
  syncs the driver. Open files or mappings can delay unmount indefinitely, and
  killing the host skips these steps.

## Command-line options

The first table lists general options, each linked to the section that
describes it in full. `--ignore-log`, `--emulated-zoned` and `--read-cache`
work only on read-only mounts, so `--write` rejects them.

| Option | Effect |
| --- | --- |
| `--member PATH` | Add another member of the same filesystem. Repeat for each member. |
| `--degraded` | Open a redundant array with [missing members](#missing-members). With `--write`, they can never return. |
| `--ignore-log` | Read the committed roots despite a [pending tree log](#pending-tree-logs). Recent fsynced changes may be missing. |
| `--emulated-zoned` | Inspect regular images with 256 MiB [emulated zones](../../docs/BRINGUP.md#emulated-zoned-images), read-only. |
| `--ignore-case` | Match names by Windows ordinal rules. See [case-insensitive lookup](#case-insensitive-lookup). |
| `--read-cache full\|lookups\|off` | Cache policy for unrestricted read-only mounts. See [read-only caching](#read-only-caching). |
| `--act-as uid=N,gid=N[,groups=N:N]` | Check one credential for all callers. See [permissions](#permissions). |
| `--identity-map PATH` | Map Windows user SIDs to Unix credentials. See [identity maps](#identity-maps). |
| `--symlink-root /prefix` | Resolve absolute Unix link targets under this directory. See [absolute targets](#absolute-targets). |

These options require `--write`:

| Option | Effect |
| --- | --- |
| `--replay-log` | Replay a pending tree log with [verified replay](#pending-tree-logs). |
| `--writeback`, `--buffered`, `--sync` | Choose a [write mode](#choose-a-write-mode). Pick at most one. |
| `--staging-mib N` | Limit staged file data per transaction (default 8). |
| `--full-stripe-writes` | Require free [RAID5/6 rows](#raid5-and-raid6-writes) instead of updating live parity. |
| `--direct-image` | Bypass Windows data caching on the [backing images](#backing-image-io-and-discard). |
| `--trim`, `--discard` | Trim free data space once before mounting, or discard newly freed data after each commit. |
| `--uid`, `--gid` | Set the owner and group of [new files and directories](#create-and-resize-files). |
| `--file-mode`, `--dir-mode` | Set the mode of new files (default `0600`) and directories (default `0700`). |

## Names and lookup

Lookup is case-sensitive by default. Listings omit names that:

- aren't valid UTF-8
- contain Win32 path or stream delimiters, wildcards or control characters
- are reserved DOS device names
- end in a dot or space

On writable mounts, lookups and mutations share the namespace lock.

### Case-insensitive lookup

`--ignore-case` compares each component by Windows ordinal rules, without
Unicode normalization. It preserves spelling but can require a full directory
scan. This mode conflicts with `--symlink-root`, `--act-as`, `--identity-map`
and `--writeback`.

If two names compare equal, neither appears in listings or opens, even for
hard links. To remove or replace ambiguous names, mount case-sensitively.

On a writable mount in this mode:

- Creation preserves the requested leaf spelling but can't add an equal name.
- Rename can change the source's case.
- To replace an existing destination, use its exact spelling.

### Directory listings

Each open directory keeps its listing, including sizes, across resumed
scans. To refresh it, restart the scan or reopen the directory. Under
writeback, Windows can also cache directory information.

## Permissions

By default, anyone with mount access can read the contents. To check access
instead, choose at most one
[access policy](../../docs/ARCHITECTURE.md#access-policy):

- **`--act-as uid=1000,gid=1000,groups=10:20`** checks one credential for all
  callers.
- **`--identity-map PATH`** builds protected Windows DACLs from a map of
  Windows users to Unix credentials.

On writable mounts both policies project mode bits and access ACLs into
Windows grants. File writes require write permission. Creating a name needs
write and search on the parent. Removing a name also respects the sticky bit.
Rename checks the destination parent and any victim. These policies disable
Windows writeback, label changes, device-node creation and owner overrides.
Mapped creates use the request token's user SID. If WinFsp doesn't supply a
usable token for a mapped write open, create or rename, the request fails.

### Identity maps

Put one `SID uid=N,gid=N[,groups=N:N]` row per user in a UTF-8 file. Blank
lines and lines starting with `#` are ignored. For the current Windows
account:

```powershell
$sid = [System.Security.Principal.WindowsIdentity]::GetCurrent().User.Value
"$sid uid=1000,gid=1000,groups=10:20" | Set-Content -Encoding ascii identity.map
.\target\debug\btrfs-winfsp.exe raid1-1.img X: --member raid1-2.img --identity-map identity.map
```

Use resolvable numeric user SIDs. Groups, duplicates, empty maps and
descriptors over 1,024 bytes fail the mount. No account gets implicit Unix
root privileges, and `SetSecurity` fails.

Mapped opens check privileges per request and build the DACL from the actual
path's ancestors, even for hard links.

- Backup-intent opens fail if WinFsp reports backup or restore privilege.
- Without those privileges, directory opens using
  `FILE_FLAG_BACKUP_SEMANTICS` still obey the DACL.

## Read-only caching

On unrestricted read-only mounts, choose a cache policy:

| Option | Cached across requests |
| --- | --- |
| `--read-cache full` (default) | Exact paths and packed EA sizes, plus WinFsp file data and information for the mount lifetime. |
| `--read-cache lookups` | Only bounded adapter caches of exact paths and packed EA sizes. |
| `--read-cache off` | Neither layer. The driver's verified block cache is independent. |

Keep backing storage unchanged even with caching off.

`--write`, `--act-as` and `--identity-map` reject `--read-cache` and disable
shared lookup results. Credential checks use zero information timeouts and
bypass the Windows file cache.

To compare the modes and writable mounts, run the
[native benchmark](../../docs/WINDOWS_PERFORMANCE.md) on disposable copies.

## Symbolic links

WinFsp exposes symbolic links as `IO_REPARSE_TAG_SYMLINK` reparse points. The
adapter resolves chains inside the volume and reports a relative Windows
target, and `..` stops at the mount root. Directory links carry the directory
attribute, while dangling links appear as file links.

Listings omit unsafe or unrepresentable targets and chains longer than 32
links. To create a link on a writable mount, use a **relative** Windows
target, for example `cmd /c mklink X:\alias hello.txt`.
Windows may require Developer Mode or the symbolic link privilege.

`FSCTL_SET_REPARSE_POINT` converts an empty, singly linked placeholder on
its creating handle with `FILE_WRITE_ATTRIBUTES`. Convert the placeholder
before a second open, data write or size change. `FILE_FLAG_OPEN_REPARSE_POINT`
alone doesn't disable caching. The handle must be exclusive, with no pending
delete, reservation or unrelated user attributes. The target must match
the placeholder type and resolve without climbing above the mount root. Absolute Windows paths, junctions, retargeting and
`FSCTL_DELETE_REPARSE_POINT` are unsupported.

### Absolute targets

Absolute Unix targets are hidden by default. With `--symlink-root /prefix`,
`/etc/config` points to `prefix\etc\config` inside the volume. Use `/` for
the volume root.

- The prefix must name a directory without following links.
- Drive, UNC and device paths are invalid.
- In mapped mode, every mapped user must be able to search each traversed
  directory, because WinFsp shares reparse data across callers.

### WSL special nodes

On an empty regular placeholder, set a zero-payload `LX_FIFO`, `AF_UNIX`,
`LX_CHR` or `LX_BLK` reparse tag to create an inert FIFO, socket, character
or block inode. WinFsp can also supply the tag directly at creation. For a
nonzero device number, first supply the `$LXDEV` EA as two little-endian
32-bit words (major, minor). Its staging attribute `user.$LXDEV` is consumed
at conversion. Without it the device number is `0:0`. On reads, device inodes
expose the number through `$LXDEV`. The adapter doesn't serve any data stream
for special files or emulate a running Unix socket or FIFO.

## Extended attributes

`NtQueryEaFile` exposes Btrfs `user.*` attributes as Windows EAs, not
alternate data streams.

- **Values** keep embedded zeros. To distinguish empty values from missing
  attributes, enumerate the names.
- **Names** keep their case. Only printable ASCII names up to 255 bytes
  without Windows EA delimiters appear, and case-insensitive collisions hide
  all matching names.
- **Large lists:** if the list exceeds one WinFsp response, the query returns
  `STATUS_EA_TOO_LARGE`, but the file remains readable.

### Set and remove EAs

With `--write` and `FILE_WRITE_EA`, pass one or more unflagged
`FILE_FULL_EA_INFORMATION` records to `NtSetEaFile`. Align each next record
to four bytes and set the last offset to zero.

- A nonempty value sets or replaces a binary attribute.
- Zero length deletes an existing attribute, so this interface can't store an
  empty value.

Names match without regard to ASCII case. Replacements keep the stored
spelling, and new names use lowercase `user.` with the supplied suffix.

Any of these rejects the entire batch: duplicate or ambiguous names, other
namespaces, malformed records or deletion of a missing name. If any record
sets a value, the resulting list must fit in one response. Delete-only
batches can shrink an oversized list in stages.

## Mount test

These opt-in tests mount the shared images through WinFsp.
[Download the shared images](../../docs/VALIDATION.md#1-get-the-fixture-set)
into `target/fixtures/`. Keep `TEMP` on NTFS, and run from the workspace root
without backup or restore privileges enabled. The tests don't enable them.

```powershell
$env:BTRFS_FIXTURES = (Resolve-Path target/fixtures).Path
cargo test --locked -p btrfs-winfsp --test mount -- --ignored --nocapture
cargo test --locked -p btrfs-winfsp --bin btrfs-winfsp mapped_aliases -- --ignored
```

The mount test uses private directories and verifies images after unmount.
Set `BTRFS_COMPAT` to the absolute [matrix path](../../docs/READ_COMPATIBILITY.md)
to also check link traversal, dangling links, EA enumeration, write denial and
mapped `FILE_FLAG_BACKUP_SEMANTICS` access. `mapped_aliases` checks DACLs for
hard links under searchable and unsearchable ancestors without mounting.

### Write tests

Keep `BTRFS_FIXTURES` set and put `robocopy.exe` on `PATH`:

```powershell
cargo test --locked -p btrfs-winfsp --test write -- --ignored --nocapture
```

The tests edit private `populated.img` copies and recheck the originals, never
real disks or volumes. They cover locking, write and truncate visibility,
append, unbuffered I/O, flush, four timestamps, binary EA batches across
aliases and on directories, invalid batches, restricted descriptors,
creation, supersede, rename, POSIX handle lifetime, DOS attributes, writable
permissions, delete cancellation and final cleanup. `reparse_points_create_unix_inodes`
also needs permission to create Windows symbolic links.

- `cached_writes_flush_and_reopen` checks an earlier reader, partial pages,
  EOF, hard-link and direct I/O fallbacks, append protection, safe save, flush
  and read-only reopen. Paging and noncached write counters distinguish the
  default, explicit modes and `--ignore-case` fallback.
- `writeback_posix_names_and_mappings` unlinks and replaces read-open
  files, then verifies both operations reject dirty mappings. A surviving
  hard link verifies the final page after unmount.
- `write_and_reopen` checks live alias metadata with `--buffered`.
- `copy_and_safe_save` copies from NTFS with `CopyFileW` and
  `robocopy /COPY:DAT`, flushes a temporary file and replaces a closed
  document with `MoveFileExW`. A read-only reopen checks bytes, modification
  times, UID, GID and permissions.

### Array test

To check array selection, create two new 256 MiB regular files on Linux and
run `mkfs.btrfs -m raid1 -d raid1 raid1-1.img raid1-2.img`. Transfer both to
`BTRFS_FIXTURES` and run
`cargo test --locked -p btrfs-winfsp --test array -- --ignored`.

The test selects a new branch on private copies, writes with reversed member
order and verifies both replicas after unmount.

### Manual drive-letter mount

To check a drive-letter mount by hand, start in a new scratch directory on
Linux or WSL with `btrfs-progs`:

```sh
mkdir -p root/docs
printf 'WinFsp smoke\n' > root/docs/hello.txt
truncate -s 256M smoke.img empty.img
mkfs.btrfs -q -L smoke --rootdir root smoke.img
mkfs.btrfs -q empty.img
```

Copy both images to `C:\Temp`. Pick an **unused** drive letter and run in the
build PowerShell:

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

Press Enter in the first terminal, then verify that
`$before -eq (Get-FileHash C:\Temp\smoke.img).Hash` returns `True`. Repeat
with `empty.img`, where `Get-ChildItem X:\` should succeed with no entries.

## Licensing

The Windows executable links the
[WinFsp Rust bindings](https://github.com/SnowflakePowered/winfsp-rs) under
GPL-3.0. The [WinFsp license](https://github.com/winfsp/winfsp/blob/master/License.txt)
applies to the runtime and DLL.
