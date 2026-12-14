# btrfs-fuse (Linux)

`btrfs-fuse IMAGE MOUNTPOINT [SUBVOLUME_ID]` mounts a single-device Btrfs
image read-only. Omit the ID to mount the default subvolume or supply a
numeric ID such as `5` for the top-level subvolume. The command runs in the
foreground until unmount. `MOUNTPOINT` must be an empty directory owned by
the mounting user. Keep `IMAGE` unchanged while mounted.

The mount uses `noexec`, `nosuid`, and `nodev`. Only the mounting user has
access, subject to the image's UIDs, GIDs, and mode bits.

Symbolic link targets retain their original bytes, including dangling links.
Linux resolves links, so following a link can leave the mount. Only `user.*`
extended attributes are listed and readable. The adapter does not enforce
ACLs or security labels from the image.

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

The tests require `mkfs.btrfs` from `btrfs-progs`. They exercise both
[shared images](../../docs/VALIDATION.md), concurrent reads at different
offsets, non-UTF-8 names and link targets, and Linux error codes. If
`BTRFS_FIXTURES` is unset, the tests generate the images locally:

```sh
cargo test -p btrfs-fuse --test mount -- --ignored
```
