# Differential filesystem fuzzing on Linux

Run one seed per private [array guest](ARRAY_FIXTURES.md). All profiles are
opt-in. `fuzz-write`, `fuzz-mixed`, `fuzz-explicit` and `fuzz-namespace` run transactions against an independent
Linux filesystem. `fuzz` populates an image with Linux Btrfs and compares both
readers. `fuzz-zstd` and `fuzz-zlib` add forced compression to that workload.

## Run and replay

Use an ordinary account on x86_64 NixOS with the array prerequisites and
`getfattr` and `setfattr` from `attr` in `/run/current-system/sw/bin`. Supply
only a trusted, dynamically linked conformance binary. The host never mounts
an image. QEMU receives one new 256 MiB sparse file, no shared directories
and no network. Never pass an existing disk or filesystem to the guest.

From the workspace root:

```sh
scratch=$(mktemp -d /tmp/btrfs-fuzz.XXXX)
nix develop path:./nix -c just fuzz "$scratch/transactions" fuzz-write 1 1024
nix develop path:./nix -c just fuzz "$scratch/mixed" fuzz-mixed 5 512
nix develop path:./nix -c just fuzz "$scratch/explicit" fuzz-explicit 6 512
nix develop path:./nix -c just fuzz "$scratch/namespace" fuzz-namespace 1 256
nix develop path:./nix -c just fuzz "$scratch/reads" fuzz 1 256
nix develop path:./nix -c just fuzz "$scratch/inline" fuzz-zstd 0 64
nix develop path:./nix -c just fuzz "$scratch/zlib" fuzz-zlib 2 1024
```

With `qemu-system-x86_64` and static `busybox` already on `PATH`, run the
script directly. Use a new destination and exactly one profile each time:

```sh
nix develop path:./nix -c cargo build --locked -p btrfs-conformance
export BTRFS_GUEST_READER="$PWD/target/debug/btrfs-conformance"
for seed in 0 1 2 3; do
    BTRFS_FUZZ_SEED=$seed BTRFS_FUZZ_STEPS=64 \
        scripts/array-fixtures.sh "$scratch/zstd-$seed" fuzz-zstd || break
done
```

`BTRFS_FUZZ_SEED` is a decimal `u64` (default `1`). `BTRFS_FUZZ_STEPS` is the
number of random choices (`1`–`1024`, default `256`). The read profiles and
`fuzz-namespace` start with a fixed setup trace before those choices.
A choice can include two operations, such as setting and removing an attribute.
The guest logs each operation before executing it. Each write records its
own payload seed. The workload includes nested directories, regular files,
symlinks, hard links, renames, unlinking, ownership and mode changes, binary
and empty user attributes, truncation, sparse writes, overwrites and `fsync`.

Success requires `VERIFIED` in the guest log. On failure, retain the profile's
`.img` and `.log` files. A reader mismatch reports the path and, for a failed
read, the offset and request length in bytes. Repeat the profile, seed and
step count with the same revision and kernel. Reduce the step count to run a
prefix of the operation trace. UUIDs, times, writeback and physical layout
can vary, so the image itself is not byte-reproducible. `SHA256SUMS` covers
only the successful run in that directory.

## Transaction oracle

The guest formats two independent filesystems. The Rust writer edits a regular
file in the initramfs. Linux mounts a separate virtual disk read-write. All four
profiles group edits into batches of up to 12 operations.

- `fuzz-write` starts with two clones of one file using `FICLONE` on Linux
  and `Transaction::clone_file` on the driver. The source includes a zeroed
  reservation and a `KEEP_SIZE` reservation beyond EOF. Compare the clones'
  allocated bytes before editing. One clone remains untouched.
  The trace creates and edits files across 16 names and includes
  overwrites, sparse extension, truncation, preallocation with and without
  `KEEP_SIZE`, `ZERO_RANGE`, hole punching, zero-length writes and aborts. Offsets
  and lengths sample inline, sector and stripe boundaries.
- `fuzz-mixed` uses the `fuzz-write` workload on two independently formatted
  mixed DUP filesystems with 4 KiB nodes and sectors.
- `fuzz-explicit` runs the write workload with `NO_HOLES` disabled so
  each sparse gap must have its own extent item on disk.
- `fuzz-namespace` keeps at most 32 live names below the root. It creates
  nested directories, edits regular files through different names, adds hard
  links within and across directories, and creates short relative symlinks.
  It moves and replaces entries, unlinks names, removes empty directories,
  and sets and removes binary and empty `user.*` attributes on files and
  directories. The setup includes a committed tree, an aborted directory
  replacement and a committed file replacement. Random batches can also abort.

For a commit, replay the edits through Linux system calls. For an abort, leave
the Linux filesystem alone. After **every** batch, reopen the driver's image
and compare directory membership, file bytes, lengths, modes, owners and link
counts against Linux. `fuzz-namespace` also checks directory parents, hard-link
identity in both directions, raw symlink targets and `user.*` names and values.
One recursive `getfattr` walk per batch collects attributes without following
symlinks. The generator's model only selects valid edits; it does not supply
expected results. Independent allocations and timestamps need not match.

After unmounting the oracle, the guest copies the driver's image onto its
private disk. The same independent checksum check and read-only Linux remount
as in the read profiles now validate the driver-produced bytes, including
metadata. Retain the profile's `.img` and `.log` files on failure. A reduced
step count can shorten the final transaction. To reproduce a publication
failure, retain the complete failing batch.

## Read-only oracle

The guest syncs and unmounts the writable Linux filesystem, sets the virtual
block device read-only, verifies a zero log root and runs
`btrfs check --readonly --check-data-csum`. It then mounts Linux Btrfs
read-only with `noatime`. The Rust driver opens the same stable virtual device
read-only. No native driver callback or host mount is involved.

The comparison uses Linux directory listings and system calls, not the
operation trace. It checks all names in byte order, directory lookups and
parents, symlink targets, hard-link identity in both directions, file types,
sizes, modes, ownership, link counts, timestamps, block-rounded allocation and
`user.*` names and values. For each regular path it compares six seeded random
reads, zero-length and EOF probes, and every byte in 128 KiB chunks. A failed
check returns a nonzero status; the guest unmounts before reporting success.

To check another disposable single-subvolume fixture **inside a guest**, use:

```sh
btrfs-conformance compare-mount /dev/vda /mnt 1
```

The arguments are `IMAGE_OR_DEVICE MOUNTPOINT SEED`. The first argument may
also be a regular file such as `/tmp/work.img`. Finish and close all writers
before mounting. Supply the same committed contents to both readers and keep
them stable throughout the comparison. The command checks for a read-only
Linux Btrfs mount and read-only superblock in `/proc/self/mountinfo`; it does
not mount, unmount, replay a log or establish that an image is the backing
file of a mount. It requires `getfattr` on `PATH`, permission to read the
whole tree, and the default subvolume without nested mounts or subvolumes.
