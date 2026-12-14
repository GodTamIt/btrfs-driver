# btrfs-fuse (Linux)

`btrfs-fuse IMAGE MOUNTPOINT [SUBVOLUME_ID]` mounts a Btrfs filesystem
read-only. Omit the ID for the default subvolume or give a numeric ID such as
`5` for the top-level tree. Supply each additional member with `--member PATH`.
Linux accepts regular files and block devices, including partitions, and
requires `/proc/self/fd`. The command runs in the foreground until unmount.
Use an empty mountpoint owned by the mounting user. Keep all members unchanged.

The mount uses `noexec`, `nosuid`, and `nodev`. Only the mounting user has
access. The default policy does not check Unix permissions. Use `--act-as`
to enforce the stored mode and access ACL against an explicit credential:

```sh
target/debug/btrfs-fuse raid1-1.img mnt --member raid1-2.img --act-as uid=1000,gid=1000,groups=10:20
```

Symbolic link targets retain their original bytes, including dangling links.
Linux resolves links, so following a link can leave the mount. The adapter
serves `user.*` attributes and raw `system.posix_acl_access` and
`system.posix_acl_default` records. It does not enforce security labels.

Access, modification, and change times retain nanosecond precision. Creation
time is available through `statx` when the inode records it and the kernel
supports FUSE `statx`. Block counts reflect the inode's allocated bytes.
Available space is zero.

Each mount runs file reads on its own Tokio runtime. Up to 16 reads of at
most 1 MiB each can run concurrently. The server waits for outstanding
replies before exiting.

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

## Mount tests

The tests require `mkfs.btrfs` from `btrfs-progs` and `setfacl` from `acl`. They exercise both
[shared images](../../docs/VALIDATION.md), concurrent reads at different
offsets, non-UTF-8 names and link targets, and Linux error codes. If
`BTRFS_FIXTURES` is unset, the tests generate the images locally:

```sh
cargo test -p btrfs-fuse --test mount -- --ignored
```
