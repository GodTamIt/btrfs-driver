# btrfs-fuse (Linux)

`btrfs-fuse IMAGE MOUNTPOINT [SUBVOLUME_ID]` mounts a Btrfs filesystem
read-only by default. Omit the ID for the default subvolume or give a numeric
ID such as `5` for the top-level tree. Supply each additional member with
`--member PATH`. Linux accepts regular files and block devices, including
partitions, and requires `/proc/self/fd`. The command runs in the foreground
until unmount.
Use `--degraded` only for [read-only inspection](../../docs/BRINGUP.md#opening-a-volume)
with sufficient surviving stripes in every chunk. Missing devices may contain
newer committed data. This option conflicts with `--write`.

Use an empty mountpoint owned by the mounting user. Keep all members off
other mounts and do not modify them externally. Read-only mounts retain the
kernel page cache across closes. Writable mounts request
[kernel writeback](#kernel-writeback) by default.

The mount uses `noexec`, `nosuid`, and `nodev`. Only the mounting user has
access. The default policy does not check Unix permissions. Use `--permissions`
to have Linux check the calling process's credentials, including its groups
and capabilities, against stored modes and POSIX ACLs. This works on both
read-only and writable mounts. The mount fails if the kernel cannot negotiate
`FUSE_POSIX_ACL`. It does not grant other users access to the mount.

Alternatively, use `--act-as` on a read-only mount to check an explicit
credential instead of the caller's. Do not combine it with `--permissions`:

```sh
target/debug/btrfs-fuse raid1-1.img mnt --member raid1-2.img --act-as uid=1000,gid=1000,groups=10:20
```

Symbolic link targets retain their original bytes, including dangling links.
Linux resolves links, so following a link can leave the mount. The adapter
serves `user.*` attributes, `btrfs.compression` and raw `system.posix_acl_access` and
`system.posix_acl_default` records. It does not enforce security labels.

Access, modification, and change times retain nanosecond precision. Creation
time is available through `statx` when the inode records it and the kernel
supports FUSE `statx`. Block counts reflect the inode's allocated bytes.
On read-only mounts and with `--write --buffered` or `--write --sync`,
`SEEK_DATA` and `SEEK_HOLE` distinguish written sectors from holes and
unwritten reservations. A seek at or beyond EOF returns `ENXIO`. With
kernel writeback, both operations return `EOPNOTSUPP`.
`statfs` estimates [free data space](../../docs/TRANSACTIONS.md#mounted-writes)
including growth into unused member tails. On read-only mounts `f_bavail` is
zero even when `f_bfree` is positive.

Each mount runs file transfers on its own Tokio runtime. Up to 16 reads and
writes in total, each at most 1 MiB, can be in flight. If all slots are busy,
up to 4096 reads wait in arrival order without holding file data or blocking
metadata dispatch. Further reads return `EAGAIN`. An interrupted queued read
returns `EINTR`. Admitted transfers finish normally. The server drains the
queue and waits for outstanding replies before exiting.

## Mount an image

From the workspace root, as an ordinary user with access to `/dev/fuse` and
`fusermount3` 3.15 or newer (for automatic unmount on exit):

```sh
nix develop path:./nix
cargo build -p btrfs-fuse
mkdir mnt
target/debug/btrfs-fuse test.img mnt
```

In another terminal, from the same directory:

```sh
ls -la mnt
fusermount3 -u mnt
rmdir mnt
```

## Writable mounts

`--write` **changes every supplied member in place**. Use only disposable,
clean, unmounted images or Linux block devices that meet the driver's
[write requirements](../../docs/TRANSACTIONS.md). Keep a separate original.
The driver requires exclusive access for the entire mount. Unix image locks
are advisory. Pass all other members with `--member`. Do not combine
`--write` with `--act-as`. Supply a subvolume ID to edit that root instead
of the default. Nested roots are readable but require a separate writable
mount to edit. A failed writable open does not fall back to a read-only mount.

```sh
mkdir mnt
cp --reflink=auto test.img scratch.img
target/debug/btrfs-fuse --write scratch.img mnt
```

Choose at most one write policy with `--write`:

| Command | Linux page cache | Publication |
| --- | --- | --- |
| `--write` | Use writeback if available, otherwise report the fallback to `--buffered`. | Batch ordinary writes. |
| `--write --writeback` | Require writeback or fail the mount. | Batch ordinary writes. |
| `--write --buffered` | Bypass the cache. | Batch ordinary writes in the driver only. |
| `--write --sync` | Bypass the cache. | Publish each FUSE write before replying. |

**Check `fsync` or `fdatasync` on each file before relying on its data.**
A successful buffered write can still be in memory. Use `--buffered` or
`--sync` for sparse seeks or writes to append-only or synchronous files.
The policy is fixed at mount time, not selected per file or hard link.

Read the current label with `btrfs filesystem label mnt`. On a writable
mount under the default policy, `btrfs filesystem label mnt NAME` sets a
UTF-8 label of up to 255 bytes. `--permissions` rejects label changes
because the FUSE request does not establish administrative capabilities.

For a complete array, use a separate disposable copy of every
member, for example `btrfs-fuse --write a.img mnt --member b.img`. An
interrupted publication can leave the array spanning two generations.
[RAID5/6 writes](../../docs/TRANSACTIONS.md#parity-writes) require entire free rows.

The mounting user can overwrite, append to, extend and truncate existing
regular files, including with `O_TRUNC`. With or without `NO_HOLES`, extend
sparsely and use `fallocate --punch-hole` to reclaim whole sectors without
changing file length. Use `fallocate` to reserve unwritten sectors or
`fallocate --zero-range` to clear and reserve them. Both accept `--keep-size`
and require non-parity data groups.
Set, replace and remove binary `user.*` attributes on
eligible files and directories. Set `btrfs.compression` with `setfattr` to
`zlib`, `zstd`, `lzo` or `none`, or remove the property with `setfattr -x`.
New files and directories [inherit the compression policy](../../docs/TRANSACTIONS.md#compression).
Use `lsattr` to read inode flags and `chattr` to change `S`, `D`, `d`, `A`
and `c` on regular files and directories. `D` is directory-only. Use
`--buffered` or `--sync` to set `S`.
`FS_IOC_FSSETXATTR` changes only flags representable in `fsxattr`; nonzero
project IDs and extent hints are unsupported. The
[flag setter](../../docs/TRANSACTIONS.md#inode-flags) rejects changes to
immutable, append-only and no-COW state. To write an append-only file, use
`--buffered` or `--sync` and open it with `O_APPEND` and without `O_TRUNC`.
Append-only directories accept additions but not removals, replacements or
exchanges. With `--permissions`, only the inode owner can change flags or
the compression property.
Change ownership, ordinary permission bits,
access time and modification time. Set and remove Linux POSIX access and
default ACLs. `chmod` updates the mask on an extended ACL. Writable mounts
require `FUSE_DONT_MASK` so new files and directories inherit a default ACL
instead of applying the process umask twice. Security labels and set-ID bits
cannot be changed.

Create files, directories, Unix symbolic links and hard links to
non-directories. A hard link to a symlink shares the link, not its target. `copy_file_range` can [clone sector-aligned ranges](../../docs/TRANSACTIONS.md#reflinks)
between distinct files, including into a nonempty destination. A partial
final sector must end at source EOF and reach or extend destination EOF.
`FICLONE` and `FIDEDUPERANGE` are unsupported.
Rename within or between directories, replace compatible entries,
unlink files and remove empty directories. The driver accepts `RENAME_NOREPLACE`
and `RENAME_EXCHANGE`, but not whiteout. After unlink or rename replacement, an open
regular file remains readable and writable until final release. Removing
or replacing an open directory returns `EBUSY`. A directory
stream retains the names and types from its first read.

Writable mounts request immediate attribute expiry. One system call can
span several FUSE requests. A failed publication can already be visible;
unmount and inspect a copy rather than retrying a possibly committed append.

### Buffered writes

The driver batches ordinary writes unless you use `--sync`. An exhausted
staging budget triggers a flush and one retry. `--staging-mib` limits the
driver's batch, not the kernel page cache. A failed buffered flush disables
further driver I/O.

Both `--buffered` and `--sync` use FUSE direct I/O for every handle, without
shared writable mappings. With `--buffered`, reads, seeks and `getattr` see
staged bytes and lengths without a flush. Other mutations, sync, close and
clean unmount flush the batch. `O_SYNC`, `O_DSYNC`, `O_DIRECT` and synchronous
inodes retain immediate publication.

### Kernel writeback

`--write` enables Linux page-cache reads, writes and shared writable mappings
when the kernel accepts both `FUSE_WRITEBACK_CACHE` and `FUSE_ATOMIC_O_TRUNC`.
Atomic truncation lets the server reject an unsupported open before discarding
file contents. If either capability is unavailable, `--write` uses driver-only
buffering and `--write --writeback` fails. Neither policy relaxes creation mode
or `--permissions` requirements.

All hard links share the same cached inode. Linux places appends and coordinates page
writeout and invalidation for truncation, range copies and hole punching.
A partial-page write can require a read even on a write-only descriptor.

A successful write can exist only in the kernel. Linux requests a file sync
for `O_SYNC` and `O_DSYNC` writes. For a shared mapping use `msync(MS_SYNC)`
and check its result. Closing a descriptor does
not prevent later changes through a live mapping. The server flushes data
received from Linux on sync, flush, final file release and clean unmount.
Neither a directory sync nor flushing another file forces Linux to send all
dirty pages. Free space and allocated block counts can lag dirty writes.

An error can surface after the original write, including on sync or close.
A failed page write or buffered publication stops further mutations in the
server and fails subsequent synchronization and final shutdown. Linux may
still serve cached bytes or accept changes to cached pages. Do not use a
successful read to infer persistence. Unmount and inspect a copy of the image.

Writeback rejects writable opens of append-only and synchronous files and
rejects setting the synchronous flag. Linux can rewrite part of an existing
page for an append or defer a write past the return of the system call.
Sparse seeks are unsupported even after a sync: Linux can request a sparse
map before sending the dirty pages it covers. Use `--buffered` or `--sync`
for these operations.

## Mount tests

The tests require `mkfs.btrfs` and `btrfs` from `btrfs-progs`, `setfacl`
and `getfacl` from `acl`, `setfattr` and `getfattr` from `attr`, and Python
3.8 or newer for shared mappings and injected writeback failures. They
exercise both [shared images](../../docs/VALIDATION.md), metadata queries
under concurrent reads, range changes through hard links, non-UTF-8 names
and link targets, and Linux error codes. The write tests require kernel
writeback support. They edit private copies of `populated.img` in default
and driver-only modes, remount them read-only and run
`btrfs check --readonly --check-data-csum`.
If `BTRFS_FIXTURES` is unset, the tests generate the images locally:

```sh
cargo test -p btrfs-fuse --test mount -- --ignored
```
