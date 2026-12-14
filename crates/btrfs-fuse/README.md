# btrfs-fuse (Linux)

`btrfs-fuse IMAGE MOUNTPOINT` mounts a single-device Btrfs image read-only.
The command runs in the foreground until unmount. `MOUNTPOINT` must be an
empty directory owned by the mounting user. Keep `IMAGE` unchanged while
mounted.

The mount uses `noexec`, `nosuid`, and `nodev`. Only the mounting user has
access, subject to the image's UIDs, GIDs, and mode bits.

The adapter reports the modification time for all three Unix file timestamps.
Block counts reflect the inode's allocated bytes. Available space is zero.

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
offsets, non-UTF-8 names, and Linux error codes. If `BTRFS_FIXTURES` is unset,
the tests generate the images locally:

```sh
cargo test -p btrfs-fuse --test mount -- --ignored
```
