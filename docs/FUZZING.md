# Differential filesystem fuzzing on Linux

Differential fuzzing runs seeded random workloads and checks that the Rust
driver and Linux Btrfs agree on the result. Use it to find disagreements that
fixed fixtures miss, and to replay a failing trace once you have one.

Fuzzing is the last of four testing stages, after the
[smoke images](VALIDATION.md), the [compatibility matrix](READ_COMPATIBILITY.md)
and the [array suite](ARRAY_FIXTURES.md), whose guest it reuses.

> [!WARNING]
> **Never supply an existing disk or filesystem.** Each seed gets a new sparse
> disk in a private guest.

Run `just fuzz NEW_DIRECTORY PROFILE SEED STEPS`. Choose a
[transaction profile](#transaction-oracle) to check commits and aborts, or a
[read profile](#read-only-oracle) to compare both readers on a Linux-created
image:

| Profile | Oracle | Workload |
| --- | --- | --- |
| `fuzz-write` | Transaction | File creation, overwrites, preallocation and clones across 16 names |
| `fuzz-mixed` | Transaction | `fuzz-write` on mixed DUP filesystems with 4 KiB nodes and sectors |
| `fuzz-explicit` | Transaction | `fuzz-write` with `NO_HOLES` disabled |
| `fuzz-namespace` | Transaction | Directories, links, renames and `user.*` attributes |
| `fuzz` | Read-only | A populated Linux filesystem |
| `fuzz-zstd` | Read-only | `fuzz` with Zstandard compression forced |
| `fuzz-zlib` | Read-only | `fuzz` with zlib compression forced |

## Run a profile

Run as an ordinary user on x86_64 NixOS with the
[array guest prerequisites](ARRAY_FIXTURES.md#generate), plus `getfattr` and
`setfattr` from `attr` in `/run/current-system/sw/bin`. From the workspace
root:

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

Each seed gets a private QEMU guest, one new 256 MiB sparse disk, no shared
directories and no network. The host mounts nothing.

Look for `VERIFIED PROFILE` in the log. `SHA256SUMS` covers only this
successful run.

### Run the script directly

Put `qemu-system-x86_64` and static `busybox` on `PATH`. Use only a trusted,
dynamically linked conformance binary, and supply one profile and a new
directory per run:

```sh
nix develop path:./nix -c cargo build --locked -p btrfs-conformance
export BTRFS_GUEST_READER="$PWD/target/debug/btrfs-conformance"
for seed in 0 1 2 3; do
    BTRFS_FUZZ_SEED=$seed BTRFS_FUZZ_STEPS=64 \
        scripts/array-fixtures.sh "$scratch/zstd-$seed" fuzz-zstd || break
done
```

### Seeds and steps

- **`BTRFS_FUZZ_SEED`** is a decimal `u64` (default `1`).
- **`BTRFS_FUZZ_STEPS`** counts random choices (`1`–`1024`, default `256`),
  not operations. One choice can set and remove an attribute.

The read profiles and `fuzz-namespace` also run a fixed setup trace. The guest
logs each operation before executing it, including the payload seed for each
write.

## Replay a failure

1. Keep `PROFILE.img` and `PROFILE.log`. A reader mismatch identifies the
   path, and a failed read also gives the byte offset and request length.
2. Repeat the profile, seed and step count with the same revision and kernel.
   UUIDs, timestamps, writeback and layout can vary even for the same trace.
3. Reduce the step count to replay a prefix. But keep the whole failing batch
   when you investigate publication, because shortening it changes the
   transaction.

## Transaction oracle

The Rust writer edits a regular image in the guest's initramfs, while Linux
mounts a separately formatted virtual disk read-write. The generator chooses
valid edits in batches of up to 12 operations, and Linux supplies the
expected results.

### Transaction profiles

- **`fuzz-write`** starts with two clones of a file containing a zeroed
  reservation and a `KEEP_SIZE` reservation beyond EOF. The test compares
  allocated bytes after Linux `FICLONE` and Rust `Transaction::clone_file` and
  leaves one clone untouched. Across 16 names it tests creation, overwrites,
  sparse extension, truncation, preallocation with and without `KEEP_SIZE`,
  `ZERO_RANGE`, hole punching, zero-length writes and aborts near inline,
  sector and stripe boundaries.
- **`fuzz-mixed`** runs the same workload on mixed DUP filesystems with 4 KiB
  nodes and sectors.
- **`fuzz-explicit`** disables `NO_HOLES`, so each sparse gap needs an extent
  item.
- **`fuzz-namespace`** keeps at most 32 live names below the root. Setup
  commits a tree, aborts a directory replacement and commits a file
  replacement. Random batches can also abort. They:
  - create nested directories and short relative symlinks
  - link and edit files under different names within and across directories
  - move and replace entries, unlink names and remove empty directories
  - set or remove binary and empty `user.*` attributes on files and
    directories

### What the oracle compares

Linux replays committed batches only. After **each commit or abort**, the
guest reopens the driver image and compares names, file bytes, lengths, modes,
owners and link counts. Independent allocations and timestamps need not match.

`fuzz-namespace` also compares directory parents, hard-link identity in both
directions, raw symlink targets and `user.*` names and values. One recursive
`getfattr` walk per batch skips symlinks.

After unmounting Linux Btrfs, the guest copies the driver image onto the
virtual disk and runs the same checksum and read-only checks as the read
profiles. This also checks the driver's on-disk metadata.

## Read-only oracle

`fuzz` populates a Linux filesystem with nested directories, files, symlinks
and hard links. It exercises rename, unlink, ownership and mode changes,
binary and empty user attributes, truncation, sparse writes, overwrites and
`fsync`. `fuzz-zstd` and `fuzz-zlib` force the corresponding compression
codec.

The guest then syncs and unmounts, marks the disk read-only, checks for a zero
log root and runs `btrfs check --readonly --check-data-csum`. Linux remounts
it read-only with `noatime`, and Rust reads the same device without a native
adapter.

### What the comparison checks

The comparison uses Linux listings and system calls, not the trace. It checks:

- names in byte order, lookups, parents, symlink targets and hard-link
  identity in both directions
- types, sizes, modes, ownership, link counts, timestamps and block-rounded
  allocation
- `user.*` names and values
- for each regular path, six seeded random reads, zero-length and EOF probes
  and every byte in 128 KiB chunks

A mismatch returns a nonzero status. The guest unmounts before reporting
success.

### Compare another fixture

To compare another disposable single-subvolume fixture **inside a guest**:

```sh
btrfs-conformance compare-mount /dev/vda /mnt 1
```

Pass `IMAGE_OR_DEVICE MOUNTPOINT SEED`. A regular file such as
`/tmp/work.img` is also valid. Before you run it:

- Close all writers before mounting, and keep both views of the same
  committed data stable.
- Use the default subvolume with no nested mounts or subvolumes.
- Put `getfattr` on `PATH` and make sure you have permission to read the whole
  tree.

The command checks `/proc/self/mountinfo` for a read-only Linux Btrfs mount
and a read-only superblock. It cannot verify that the image backs the mount,
and it does not mount, unmount or replay a log.
