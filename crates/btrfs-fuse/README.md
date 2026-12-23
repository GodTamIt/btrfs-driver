# btrfs-fuse (Linux)

`btrfs-fuse` mounts a Btrfs filesystem on Linux through FUSE. Use this page to
mount an image or block device, pick a write policy and run the mount tests.

> [!WARNING]
> **`--write` changes every member in place.** Work on a copy, keep the
> original separate, and check `fsync` or `fdatasync` before you rely on any
> data you write.

## Usage

`btrfs-fuse IMAGE MOUNTPOINT [SUBVOLUME_ID]` mounts the filesystem read-only
by default and runs in the foreground until you unmount it.

- Omit the subvolume ID for the default subvolume, or use `5` for the top level.
- Repeat `--member PATH` for each additional member.
- Members can be regular files, disks or partitions. Linux must provide
  `/proc/self/fd`.

| Option | Effect |
| --- | --- |
| `--member PATH` | Add another member. Repeat it for each one. |
| `--degraded` | Open with missing members. See [Mount an image](#mount-an-image). With `--write`, [the missing members can never return](../../docs/BRINGUP.md#degraded-writes). |
| `--ignore-log` | Read the committed roots and ignore a pending tree log. Recent fsynced changes may be missing. |
| `--emulated-zoned` | Read-only mount of an [emulated zoned image](../../docs/BRINGUP.md#emulated-zoned-images). |
| `--permissions` | Have Linux check stored modes and POSIX ACLs. See [Access and permissions](#access-and-permissions). |
| `--act-as uid=…,gid=…,groups=…` | Check access against a fixed credential on a read-only mount. |
| `--write` | Mount writable, using [kernel writeback](#kernel-writeback) if available. |
| `--replay-log` | With `--write`, opt into [verified replay](../../docs/TRANSACTIONS.md#tree-log-replay) of a pending tree log. |
| `--writeback` | With `--write`, require kernel writeback or fail the mount. |
| `--buffered` | With `--write`, bypass the page cache and [batch writes in the driver](#buffered-writes). |
| `--sync` | With `--write`, bypass the page cache and publish each change before replying. |
| `--staging-mib N` | Limit staged file data per transaction to `N` MiB (default 8). |
| `--trim`, `--discard` | With `--write`, see [device TRIM and continuous discard](../../docs/ADMIN.md#device-trim-and-continuous-discard). You give up recovery of deleted files. |

`--permissions` and `--act-as` are alternatives: choose at most one.
`--write` rejects `--act-as`, and `--degraded` rejects `--replay-log`.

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

Mount on an empty directory you own. Keep every member unmounted elsewhere
and unchanged until you unmount, because the kernel can keep read-only file
pages across closes.

For [read-only inspection](../../docs/BRINGUP.md#opening-a-volume) with
missing members, use `--degraded`, but only if the remaining stripes cover
every chunk. Keep in mind that missing devices can contain newer committed
data.

### Access and permissions

Only the mounting user has access, and the mount uses `noexec`, `nosuid` and
`nodev`. By default it ignores Unix permissions. To check them, choose at most
one policy:

- **`--permissions`:** Linux checks stored modes and POSIX ACLs against the
  caller's credentials, groups and capabilities. This works on read-only and
  writable mounts and requires `FUSE_POSIX_ACL`. It doesn't admit other users.
- **`--act-as`:** checks a fixed credential on a read-only mount:

```sh
target/debug/btrfs-fuse raid1-1.img mnt --member raid1-2.img --act-as uid=1000,gid=1000,groups=10:20
```

Linux resolves symlinks itself, so **following a link can leave the mount**.
Link targets keep their raw bytes, including those of dangling links.

The adapter exposes `user.*`, `btrfs.compression` and raw
`system.posix_acl_access` and `system.posix_acl_default` records. It doesn't
enforce security labels.

### Inspect files and free space

- **Times:** access, modification and change times have nanosecond
  precision. `statx` returns the creation time if it's recorded and the
  kernel's FUSE protocol supports it.
- **Block counts** reflect the bytes allocated to the inode.
- **Free space:** `statfs` estimates [free data space](../../docs/TRANSACTIONS.md#mounted-writes),
  including growth into unused member tails. Read-only mounts report zero
  `f_bavail`, even with positive `f_bfree`.
- **Sparse seeks:** on read-only, `--buffered` and `--sync` mounts,
  `SEEK_DATA` and `SEEK_HOLE` distinguish written sectors from holes and
  unwritten reservations. At or past EOF they return `ENXIO`. With kernel
  writeback they return `EOPNOTSUPP`.

## Writable mounts

Use only disposable, clean, unmounted images, or Linux block devices that meet
the [write requirements](../../docs/TRANSACTIONS.md). Keep exclusive access
until you unmount, because Unix image locks are only advisory.

```sh
mkdir mnt
cp --reflink=auto test.img scratch.img
target/debug/btrfs-fuse --write scratch.img mnt
```

`--write` never falls back to read-only, and it rejects `--act-as`. To write
with members missing, read about [degraded writes](../../docs/BRINGUP.md#degraded-writes)
first, then add `--degraded`.

- **Other subvolumes:** supply a subvolume ID to edit a non-default root.
  Nested roots are readable, but you need a separate writable mount to edit
  them.
- **Snapshots:** create and delete subvolumes on the live mount with
  [`btrfs-admin --mount mnt`](../../docs/ADMIN.md#manage-a-mounted-filesystem).
  A subvolume removed this way can stay visible for a second.
- **Arrays:** copy every member, then pass each one, as in
  `btrfs-fuse --write a.img mnt --member b.img`. An interrupted commit can
  leave members at different generations. [RAID5/6 writes](../../docs/TRANSACTIONS.md#parity-writes)
  can update occupied data rows by default. A crash or failed write can
  leave live parity stale. Use `--full-stripe-writes` to require free rows.
- **Pending tree log:** a pending log blocks writes unless you opt into
  [verified replay](../../docs/TRANSACTIONS.md#tree-log-replay) with
  `--write --replay-log`. To inspect the committed roots without writing, use
  `--ignore-log`, but recent fsynced changes may be missing.
- **TRIM and discard:** use [`--trim` or `--discard`](../../docs/ADMIN.md#device-trim-and-continuous-discard)
  only if you can give up recovery of deleted files. Both require `--write`.

### Choose a write policy

One policy applies to the whole mount, including all hard links:

| Command | Linux page cache | Publication |
| --- | --- | --- |
| `--write` | Request [writeback](#kernel-writeback); report fallback to `--buffered` if unavailable. | Batch ordinary changes. |
| `--write --writeback` | Require writeback or fail the mount. | Batch ordinary changes. |
| `--write --buffered` | Bypass the cache. | Batch changes [in the driver](#buffered-writes). |
| `--write --sync` | Bypass the cache. | Publish each write, name and attribute change before replying. |

**Check `fsync` or `fdatasync` on each file before relying on its data or
name.** A successful write, rename or removal can still be sitting in memory.
The server publishes pending changes every five seconds, so a crash can lose
the changes since then. Linux doesn't forward `sync` without a path to a FUSE
server. Use `sync PATH`, which calls `fsync`. A single system call can
span several FUSE requests, and a failed publication can already be visible.
So if an append may have committed, unmount and inspect a copy rather than
retrying it.

### Files, links and directories

- **Regular files:** create, overwrite, append, extend or truncate them,
  including with `O_TRUNC`.
- **Holes and reservations:** sparse extension and `fallocate --punch-hole`
  work with or without `NO_HOLES`. Punching reclaims whole sectors without
  changing the length. `fallocate` reserves unwritten sectors, and
  `fallocate --zero-range` clears and reserves them. Both accept
  `--keep-size`, including on parity data groups.
- **Range clones:** use `copy_file_range` to [clone sector-aligned ranges](../../docs/TRANSACTIONS.md#reflinks)
  between distinct files, including into a nonempty destination. A partial
  last sector must end at the source EOF and reach or extend the destination
  EOF. `FICLONE` and `FIDEDUPERANGE` are unsupported.
- **Directories and links:** create directories, symlinks and hard links to
  non-directories. A hard link to a symlink shares the link, not its target.
- **Rename and remove:** rename within or across directories, replace
  compatible entries, unlink files and remove empty directories.
  `RENAME_NOREPLACE` and `RENAME_EXCHANGE` work, but whiteout doesn't.
- **Open handles:** open regular files stay readable and writable after
  unlink or replacement until their final release. An open directory can be
  removed or replaced once it is empty. Directory streams keep the names and
  types from their first read, and a stream that starts after the removal
  fails with `ENOENT`.

Writable mounts let Linux reuse names and attributes for a second with kernel
writeback, and not at all without it.

### Attributes, flags and labels

You can change ownership, ordinary permission bits, access and modification
times, binary `user.*` attributes and POSIX access and default ACLs. `chmod`
updates the mask of an extended ACL. Security labels and set-ID bits can't be
changed.

Writable mounts require `FUSE_DONT_MASK`, so new files and directories inherit
default ACLs without the umask being applied twice.

- **Compression:** set `btrfs.compression` with `setfattr` to `zlib`, `zstd`,
  `lzo` or `none`, and remove it with `setfattr -x`. New files and
  directories [inherit the policy](../../docs/TRANSACTIONS.md#compression).
- **Inode flags:** read them with `lsattr`. Use `chattr` to set `S`, `D`
  (directories only), `d`, `A` and `c` on files and directories.
  `FS_IOC_FSSETXATTR` changes only flags representable in `fsxattr`, with no
  nonzero project IDs or extent hints. The [setter](../../docs/TRANSACTIONS.md#inode-flags)
  rejects changes to immutable, append-only and no-COW state. Append-only
  directories allow additions but not removal, replacement or exchange.
- **Label:** read it with `btrfs filesystem label mnt`, and set up to 255
  UTF-8 bytes with `btrfs filesystem label mnt NAME`.

With `--permissions`, label changes fail because FUSE can't establish
administrative capabilities, and only the inode owner can change flags or
compression.

### Buffered writes

Unless you select `--sync`, the driver batches ordinary writes. To limit the
file data staged per transaction, set `--staging-mib N` to a positive integer
in MiB (default 8). The limit applies on parity arrays too, but it doesn't
limit the kernel cache.

- A full batch triggers a flush and one retry.
- A failed buffered flush disables driver I/O.

`--buffered` and `--sync` use FUSE direct I/O on every handle and exclude
shared writable mappings. Use one of them for sparse seeks, for setting `S`,
or for writing to synchronous or append-only files. For append-only files,
open with `O_APPEND` and without `O_TRUNC`.

With `--buffered`, reads, seeks and `getattr` see staged bytes and lengths.
New names, renames, removals and attributes [join the same batch](../../docs/TRANSACTIONS.md#publication-and-buffering).
`O_SYNC`, `O_DSYNC`, `O_DIRECT` and synchronous inodes still publish
immediately, and closing a file doesn't publish anything.

### Kernel writeback

The Linux page cache and shared writable mappings require
`FUSE_WRITEBACK_CACHE` and `FUSE_ATOMIC_O_TRUNC`. Atomic truncation lets the
server reject unsupported opens before any data is discarded. Creation mode
and `--permissions` rules still apply.

Hard links share one cached inode. Linux places appends and coordinates page
writeout and invalidation for truncation, range copies and hole punching.
Because Linux owns the cache, a few things behave differently:

- Even a write-only descriptor can require a read for a partial-page write.
- Linux can rewrite existing bytes for an append, or delay a write past the
  system call. So writeback rejects writable opens of append-only and
  synchronous files, and rejects setting `S`.
- Even after sync, sparse seeks can race dirty pages.

**Syncing.** Linux requests a file sync for `O_SYNC` and `O_DSYNC`. For shared
mappings, check `msync(MS_SYNC)`, because closing a descriptor doesn't prevent
later mapped writes. The server publishes the data it has received on sync,
every five seconds and on a clean unmount.

But syncing a directory or another file can't force Linux to send all dirty
pages. Free space and block counts can also lag behind writes.

**Errors.** Errors can surface at sync or close. A failed page write or
buffered commit stops server mutations and fails every later sync and the
shutdown. Linux can still serve or modify cached pages, so a successful read
doesn't prove the data persisted.

### Transfer limits

Each mount runs on a single Tokio runtime and moves at most 16 transfers at
once, each up to 1 MiB.

- Further reads wait their turn in arrival order, up to 4,096 of them. A
  waiting read holds no file data and doesn't hold up metadata requests.
- Once that queue is full, new reads fail with `EAGAIN`.
- Interrupting a queued read returns `EINTR`. A transfer that has already
  started always finishes.

On exit, the server drains the queue and waits for every reply.

## Mount tests

The mount tests need these tools:

- `mkfs.btrfs` and `btrfs` from `btrfs-progs`
- `setfacl` and `getfacl` from `acl`
- `setfattr` and `getfattr` from `attr`
- Python 3.8 or newer, for shared mappings and injected failures

The write tests also require kernel writeback. Set `BTRFS_FIXTURES` to the
absolute [fixture directory](../../docs/VALIDATION.md), or leave it unset to
generate both images locally:

```sh
cargo test -p btrfs-fuse --test mount -- --ignored
```

The tests check metadata during concurrent reads, range changes through hard
links, non-UTF-8 names and targets, and Linux error codes. They also edit
private copies of `populated.img` in default and driver-only modes, remount
read-only and run `btrfs check --readonly --check-data-csum`.
