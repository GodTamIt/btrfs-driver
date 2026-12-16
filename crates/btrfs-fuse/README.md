# btrfs-fuse (Linux)

`btrfs-fuse IMAGE MOUNTPOINT [SUBVOLUME_ID]` mounts a Btrfs filesystem
read-only by default and runs in the foreground until unmount. Omit the ID for
the default subvolume or use `5` for the top level. Repeat `--member PATH` for
additional members. Linux accepts regular files, disks and partitions and
requires `/proc/self/fd`.

## Mount an image

Use an empty directory you own. Keep all members unmounted elsewhere and
unchanged until unmount. The kernel can retain read-only file pages across
closes. For [read-only inspection](../../docs/BRINGUP.md#opening-a-volume)
with missing members, use `--degraded` only if the remaining stripes cover
every chunk. Missing devices can contain newer committed data.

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

### Access and permissions

Only the mounting user has access. The mount uses `noexec`, `nosuid` and
`nodev`. By default it ignores Unix permissions. Choose at most one policy:

- `--permissions` asks Linux to check stored modes and POSIX ACLs against
  the caller's credentials, groups and capabilities. This works on read-only
  and writable mounts and requires `FUSE_POSIX_ACL`. It does not admit other users.
- `--act-as` checks a fixed credential on a read-only mount:

```sh
target/debug/btrfs-fuse raid1-1.img mnt --member raid1-2.img --act-as uid=1000,gid=1000,groups=10:20
```

Linux resolves symlinks, so **following a link can leave the mount**. Targets
retain their raw bytes, including dangling links. The adapter exposes `user.*`,
`btrfs.compression` and raw `system.posix_acl_access` and `system.posix_acl_default`
records. It does not enforce security labels.

### Inspect files and free space

Access, modification and change times have nanosecond precision. `statx`
returns creation time if recorded and supported by the kernel's FUSE protocol.
Block counts reflect bytes allocated to the inode. `statfs` estimates
[free data space](../../docs/TRANSACTIONS.md#mounted-writes), including growth
into unused member tails. Read-only mounts report zero `f_bavail` even with
positive `f_bfree`.

`SEEK_DATA` and `SEEK_HOLE` distinguish written sectors from holes and
unwritten reservations on read-only, `--buffered` and `--sync` mounts. At or
past EOF they return `ENXIO`. With kernel writeback they return `EOPNOTSUPP`.

## Writable mounts

A pending tree log blocks writes unless you opt into [verified replay](../../docs/TRANSACTIONS.md#tree-log-replay)
with `--write --replay-log`. To inspect the committed roots without writing,
use `--ignore-log`; recent fsynced changes may be missing.

Use [`--trim` or `--discard`](../../docs/ADMIN.md#device-trim-and-continuous-discard)
only if you can give up recovery of deleted files. Both require `--write`.

**`--write` changes every member in place.** Keep the original separate.
Use only disposable, clean, unmounted images or Linux block devices that meet
the [write requirements](../../docs/TRANSACTIONS.md). Ensure exclusive access
until unmount; Unix image locks are advisory. `--write` rejects `--act-as` and
`--degraded` and never falls back to read-only.

```sh
mkdir mnt
cp --reflink=auto test.img scratch.img
target/debug/btrfs-fuse --write scratch.img mnt
```

Supply a subvolume ID to edit a non-default root. Nested roots are readable
but need a separate writable mount for edits. For an array, copy every member:
`btrfs-fuse --write a.img mnt --member b.img`. An interrupted commit can leave
members at different generations. [RAID5/6 writes](../../docs/TRANSACTIONS.md#parity-writes)
require entire free rows.

Choose one policy for the whole mount, including all hard links:

| Command | Linux page cache | Publication |
| --- | --- | --- |
| `--write` | Request [writeback](#kernel-writeback); report fallback to `--buffered` if unavailable. | Batch ordinary writes. |
| `--write --writeback` | Require writeback or fail the mount. | Batch ordinary writes. |
| `--write --buffered` | Bypass the cache. | Batch writes [in the driver](#buffered-writes). |
| `--write --sync` | Bypass the cache. | Publish each FUSE write before replying. |

**Check `fsync` or `fdatasync` on each file before relying on its data.**
A successful write can still be in memory. A system call can span several
FUSE requests, and a failed publication can already be visible. Unmount and
inspect a copy rather than retrying an append that may have committed.

### Files, links and directories

- Create, overwrite, append, extend or truncate regular files, including with
  `O_TRUNC`. Sparse extension and `fallocate --punch-hole` work with or without
  `NO_HOLES`. Punching reclaims whole sectors without changing length.
  `fallocate` reserves unwritten sectors. `fallocate --zero-range` clears and
  reserves them. Both accept `--keep-size` and require non-parity data groups.
- Use `copy_file_range` to [clone sector-aligned ranges](../../docs/TRANSACTIONS.md#reflinks)
  between distinct files, including into a nonempty destination. A partial last
  sector must end at source EOF and reach or extend destination EOF. `FICLONE`
  and `FIDEDUPERANGE` are unsupported.
- Create directories, symlinks and hard links to non-directories. A hard link
  to a symlink shares the link, not its target. Rename within or across
  directories, replace compatible entries, unlink files and remove empty
  directories. `RENAME_NOREPLACE` and `RENAME_EXCHANGE` work; whiteout does not.
- Open regular files remain readable and writable after unlink or replacement
  until final release. Removing or replacing an open directory returns `EBUSY`.
  Directory streams retain names and types from the first read. Writable
  mounts request immediate attribute expiry.

### Attributes, flags and labels

Change ownership, ordinary permission bits, access and modification times,
binary `user.*` attributes and POSIX access and default ACLs. `chmod` updates
the mask of an extended ACL. Writable mounts require `FUSE_DONT_MASK` so new
files and directories inherit default ACLs without applying the umask twice.
Security labels and set-ID bits cannot be changed.

- Set `btrfs.compression` with `setfattr` to `zlib`, `zstd`, `lzo` or `none`;
  remove it with `setfattr -x`. New files and directories [inherit the policy](../../docs/TRANSACTIONS.md#compression).
- Read flags with `lsattr`. Use `chattr` to set `S`, `D` (directories only),
  `d`, `A` and `c` on files and directories. `FS_IOC_FSSETXATTR` changes only
  flags representable in `fsxattr`, with no nonzero project IDs or extent hints.
  The [setter](../../docs/TRANSACTIONS.md#inode-flags) rejects changes to
  immutable, append-only and no-COW state. Append-only directories allow
  additions but not removal, replacement or exchange.
- Read the label with `btrfs filesystem label mnt`. Set up to 255 UTF-8 bytes
  with `btrfs filesystem label mnt NAME`. With `--permissions`, label changes
  fail because FUSE cannot establish administrative capabilities. Only the
  inode owner can then change flags or compression.

### Buffered writes

Unless you select `--sync`, the driver batches ordinary writes. Set
`--staging-mib N` to a positive integer in MiB (default 8) to limit staged
file data per transaction, including on parity arrays. This does not limit
the kernel cache. A full batch triggers a flush and one retry. A failed
buffered flush disables driver I/O.

`--buffered` and `--sync` use FUSE direct I/O on every handle and exclude
shared writable mappings. Use either for sparse seeks, setting `S` or writing
to synchronous or append-only files. For append-only files, open with `O_APPEND`
and without `O_TRUNC`.

With `--buffered`, reads, seeks and `getattr` see staged bytes and lengths.
Other mutations, sync, close and clean unmount flush the batch. `O_SYNC`,
`O_DSYNC`, `O_DIRECT` and synchronous inodes still publish immediately.

### Kernel writeback

The Linux page cache and shared writable mappings require `FUSE_WRITEBACK_CACHE`
and `FUSE_ATOMIC_O_TRUNC`. Atomic truncation lets the server reject unsupported
opens before discarding data. Creation mode and `--permissions` rules still apply.

Hard links share one cached inode. Linux places appends and coordinates page
writeout and invalidation for truncation, range copies and hole punching. Even
a write-only descriptor can require a read for a partial-page write. Linux can
rewrite existing bytes for an append or delay a write past the system call,
so writeback rejects writable opens of append-only and synchronous files and
setting `S`. Even after sync, sparse seeks can race dirty pages.

Linux requests a file sync for `O_SYNC` and `O_DSYNC`. For shared mappings,
check `msync(MS_SYNC)`; closing a descriptor does not prevent later mapped
writes. The server flushes received data on sync, flush, final release and
clean unmount. Syncing a directory or another file cannot force Linux to send
all dirty pages. Free space and block counts can lag writes.

Errors can surface at sync or close. A failed page write or buffered commit
stops server mutations and fails subsequent syncs and shutdown. Linux can
still serve or modify cached pages. A successful read does not prove persistence.

### Transfer limits

Each mount has one Tokio runtime and up to 16 concurrent transfers of at most
1 MiB each. Up to 4096 reads wait in arrival order without holding file data
or blocking metadata dispatch. Further reads return `EAGAIN`. Interrupting a
queued read returns `EINTR`; admitted transfers finish normally. The server
drains the queue and waits for replies before exiting.

## Mount tests

Install `mkfs.btrfs` and `btrfs` from `btrfs-progs`, `setfacl` and `getfacl`
from `acl`, `setfattr` and `getfattr` from `attr` and Python 3.8 or newer for
shared mappings and injected failures. The write tests require kernel writeback.
Set `BTRFS_FIXTURES` to the absolute [fixture directory](../../docs/VALIDATION.md)
or leave it unset to generate both images locally:

```sh
cargo test -p btrfs-fuse --test mount -- --ignored
```

The tests check metadata during concurrent reads, range changes through hard
links, non-UTF-8 names and targets and Linux error codes. They edit private
copies of `populated.img` in default and driver-only modes, remount read-only
and run `btrfs check --readonly --check-data-csum`.
