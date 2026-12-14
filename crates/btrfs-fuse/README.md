# btrfs-fuse (Linux)

`btrfs-fuse IMAGE MOUNTPOINT` serves an empty or `mkfs.btrfs --rootdir`-populated
single-device image in the foreground. Use an empty mount directory you own
and keep the image unchanged until unmount. The mount is read-only, `noexec`,
`nosuid` and `nodev`. Only the mounting user has access, subject to the image's
UIDs, GIDs and mode bits. Other platforms exit with an unsupported-host error.

The adapter reports modification time for all three Unix file timestamps,
uses the inode's allocated bytes for block counts and reports no space available for writes.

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

The opt-in smoke test also needs `mkfs.btrfs` from `btrfs-progs` (in the Nix
shell). It creates a temporary image and mountpoint, runs the binary, checks
listing, reads and write denial, then unmounts and removes the fixture:

```sh
cargo test -p btrfs-fuse --test mount -- --ignored
```
