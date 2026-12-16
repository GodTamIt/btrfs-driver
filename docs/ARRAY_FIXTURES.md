# Disposable Btrfs arrays and snapshots

Use the [generator](../scripts/array-fixtures.sh) to create multiple-device
arrays, snapshots and quota fixtures without mounting anything on the host.
Reach for it when you need to test RAID profiles, snapshots, quotas or
degraded mounts, which the single-device images can't cover.

This suite is the third of four testing stages. It follows the
[smoke images](VALIDATION.md) and the
[compatibility matrix](READ_COMPATIBILITY.md), and its guest also runs
[differential fuzzing](FUZZING.md).

Each filesystem gets one [QEMU guest](../scripts/array-guest.sh) with a
private initramfs, new sparse disks, no network and no shared directories.
The generator builds these filesystems in a guest because `mkfs.btrfs
--rootdir` in btrfs-progs 7.3 accepts only one device, and a read-only
subvolume created at format time is not a snapshot.

## Generate

Run as an ordinary user on x86_64 NixOS. From the workspace root, choose a
new destination in a private directory:

```sh
scratch=$(mktemp -d /tmp/btrfs-arrays.XXXX)
nix shell --inputs-from path:./nix nixpkgs#qemu_kvm nixpkgs#pkgsStatic.busybox -c \
    scripts/array-fixtures.sh "$scratch/images" snapshot raid1
(cd "$scratch/images" && sha256sum -c SHA256SUMS)
```

Omit the profiles to generate all three snapshot variants, both quota modes
and all seven RAID sets.

### What the guest needs

Allow 768 MiB of guest RAM. QEMU uses KVM if available and software emulation
otherwise. The generator packages:

- `/run/current-system/kernel` and the matching `kernel-modules` with Btrfs,
  POSIX ACLs, virtio PCI and virtio block. Simple quotas require Linux 6.7 or
  newer.
- `btrfs-progs`, `acl`, `kmod`, `cpio` and the usual NixOS shell tools from
  `/run/current-system/sw/bin`, plus their libraries.

### Check the raw device backend too

To check the raw Linux device backend as well, supply the dynamically linked
conformance binary. The guest runs it on the unmounted virtual block devices:

```sh
nix develop path:./nix -c cargo build --locked -p btrfs-conformance
BTRFS_GUEST_READER="$PWD/target/debug/btrfs-conformance" \
    nix shell --inputs-from path:./nix nixpkgs#qemu_kvm nixpkgs#pkgsStatic.busybox -c \
    scripts/array-fixtures.sh "$scratch/all"
```

### Space, reproducibility and failures

- **Space:** each image is 256 MiB. The full set uses about 140 MiB on a
  sparse filesystem or 6.75 GiB for a dense copy.
- **Keep each set together.** UUIDs, timestamps, generations and layouts can
  vary.
- **Integrity:** `SHA256SUMS` detects changes to this set, but it doesn't
  authenticate the source.
- **On failure,** inspect `PROFILE.log` and retry in a new directory.

## What each profile contains

Each label matches the profile. All images use 4 KiB sectors, CRC32C and
16 KiB nodes, except `legacy.img`, which has 4 KiB nodes.

| Profiles | Images per set | Example |
| --- | ---: | --- |
| `snapshot`, `deleted`, `legacy` | 1 | `snapshot.img` |
| `quota`, `squota` | 1 | `quota.img` |
| `raid0`, `raid1` | 2 | `raid1-1.img`, `raid1-2.img` |
| `raid1c3`, `raid5` | 3 | `raid5-1.img` through `raid5-3.img` |
| `raid10`, `raid1c4`, `raid6` | 4 | `raid6-1.img` through `raid6-4.img` |

### Arrays

The suffix is the device ID. System, metadata and data chunks use the named
profile with 65,536-byte stripes.

> [!WARNING]
> **Use RAID5 and RAID6 only for disposable tests.** `mkfs.btrfs` warns about
> known problems with these profiles.

Root 5 contains `hello.txt` (`hello\n`) and `payload.bin`. To reproduce the
payload (SHA-256 `f879b2e770d4e56cb2bdb4ebcc16a7d95ad955923b7845bfc6ce1f8eb525dab8`):

```rust
let bytes = (0..65_536)
    .map(|n| format!("{n:015}\n"))
    .collect::<String>()
    .into_bytes();
assert_eq!(bytes.len(), 1_048_576);
```

### Quotas

Compare the reader's results with `btrfs qgroup show --raw -pcre` in each log.
Both fixtures share a 256 KiB file between `source` and `branch` and set
referenced and exclusive limits on `limited`.

- **`quota`:** both branches belong to `1/7`, which counts the shared file once
  after a rescan.
- **`squota`:** charges only the creator.

### Snapshots

`snapshot.img` uses single data and DUP metadata. Both snapshots capture the
version before the source edit. Paths are relative to root 5.

| Path | Root ID | Expected contents |
| --- | ---: | --- |
| `source` | 256 | `version.txt` contains `new\n` |
| `source/nested` | 257 | `child.txt` contains `child\n` |
| `ro` | 258 | Read-only; `version.txt` contains `old\n` |
| `rw` | 259 | Writable; `version.txt` contains `old\n`; only this tree has `branch.txt` (`branch\n`) |

Roots 256, 258 and 259 share:

- the array payload
- `files/0` through `files/511`, where file `N` contains `file N\n`
- `acl.txt` (`acl\n`, mode `0644`, UID and GID 0). Its 44-byte
  `system.posix_acl_access` grants owner and user 12345 `rw-`, and group, mask
  and other `r--`. The mask limits user 12345 to reads.

Both snapshots have internal nodes and leaves owned by 256. Their `nested`
entries are empty directory stubs (Linux inode 2). The copied items name
root 257, but only 256 has a `ROOT_REF` to it.

Two more profiles start from this layout:

- **`deleted.img`** removes 257 and 256 and waits for deletion. Roots 258 and
  259 retain their IDs and leaves owned by 256.
- **`legacy.img`** repeats the deletion without skinny metadata. Shared blocks
  use ordinary extent items with tree-block information. Another 150 read-only
  snapshots exhaust inline reference space. The guest checks separate
  tree-block references to `copy150` (root 409), and the reader checks its
  data.

`btrfs restore` 7.3 follows the copied items without a root reference. It
extracts `nested/child.txt` from `snapshot.img` and reports a missing
subvolume in `deleted.img`. The guest checks the stubs while mounted and
excludes them from snapshot extraction.

## Verify without a host mount

Look for `VERIFIED PROFILE` in each log. After sync and unmount, the guest:

- runs `btrfs check --readonly --check-data-csum` with all members visible
- for snapshots and arrays, also checks each member's `log_root` and compares
  bytes from `btrfs restore`
- with `BTRFS_GUEST_READER`, has Rust check the member set and the full 1 MiB
  payload

These checks require complete sets.

### Inspect the images

To inspect the first example without device scanning, pass every member to
`dump-tree`: `btrfs check` cannot discover sibling image files as block
devices.

```sh
(
    cd "$scratch/images" || exit 1
    btrfs inspect-internal dump-super raid1-*.img
    btrfs inspect-internal dump-tree --noscan -t 3 raid1-*.img
    btrfs inspect-internal dump-tree --noscan -t 1 snapshot.img
    btrfs inspect-internal dump-tree --noscan -t 258 snapshot.img
)
```

### Run the array tests

Run the [array tests](../crates/btrfs-driver/tests/arrays.rs) from the
workspace root in the development shell, with an absolute path to the full
set. Linux injects corrupt reads for each redundant member and each pair of
RAID6 members without changing the images:

```sh
BTRFS_ARRAYS="$scratch/all" cargo test --locked -p btrfs-driver --test arrays --test write_rejection -- --ignored
```

## Check writable arrays

Run `just test-array-write NEW_DIRECTORY` with FUSE and `fusermount3`
available. The release server uses separate virtual disks. Each test fills
the initial data group, adds a chunk and checks the new bytes, checksums and
Linux scrub.

Before Linux reopens the set, the guest mounts each redundant profile through
FUSE with `--degraded` and checks that the files are readable and writes fail.
It uses these members:

| Profile | Members in the degraded mount |
| --- | --- |
| RAID1, RAID1C3, RAID1C4 | One surviving mirror |
| RAID10 | Opposite copies from the two pairs |
| RAID5 | Two of three members |
| RAID6 | Two of four members |

Look for `DEGRADED PROFILE` followed by `VERIFIED fuse-PROFILE`.

### Limits

- Striped and mirrored profiles use preallocation.
- The RAID5 and RAID6 growth checks use full writes to exercise parity
  generation. CI skips those two bulk fills, but an ignored Rust test checks
  parity growth on disposable host images.
