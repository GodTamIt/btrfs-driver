# Disposable Btrfs arrays and snapshots

Run [the generator](../scripts/array-fixtures.sh) as an ordinary user on
x86_64 NixOS. It boots one QEMU guest per filesystem with a private initramfs,
no network, no shared directories and only newly created sparse files as disks.
Only [the guest](../scripts/array-guest.sh) formats, mounts and unmounts them.
`mkfs.btrfs --rootdir` in btrfs-progs 7.3 accepts only one device, and creating
a read-only subvolume at format time does not take a snapshot.

## Generate

Use a host with `/run/current-system/kernel`, matching `kernel-modules`, and
`btrfs-progs`, `acl`, `kmod`, `cpio` and the usual NixOS shell tools in
`/run/current-system/sw/bin`. The guest needs Btrfs with POSIX ACL support,
virtio PCI and virtio block. The script packs the installed binaries, their
libraries and the compiled modules, not kernel sources. QEMU prefers KVM and
falls back to software emulation. Allow 768 MiB of guest RAM.

From the workspace root, choose a **new** destination in a private directory:

```sh
scratch=$(mktemp -d /tmp/btrfs-arrays.XXXX)
nix shell nixpkgs#qemu_kvm nixpkgs#pkgsStatic.busybox -c \
    scripts/array-fixtures.sh "$scratch/images" snapshot raid1
(cd "$scratch/images" && sha256sum -c SHA256SUMS)
```

Omit the profile arguments for all three snapshot variants, both quota modes
and all seven RAID sets. Simple quotas require Linux 6.7 or newer.

`just test-array-write NEW_DIRECTORY` uses a release FUSE server on separate
virtual disks. It fills each initial data group, appends a data chunk and
checks the new bytes, every checksum and a Linux scrub. Mirrored and striped
profiles use preallocation to fill the original group. RAID5 and RAID6 use
full writes because parity reservations are unsupported. The CI guest run
omits those two bulk fills; the separate ignored Rust parity-growth test
runs on the host's disposable array images.
To check the raw Linux device backend as well, pass the dynamically linked
conformance binary to the generator. The guest runs it against the virtual
block devices after unmount, not against regular files:

```sh
nix develop path:./nix -c cargo build --locked -p btrfs-conformance
BTRFS_GUEST_READER="$PWD/target/debug/btrfs-conformance" \
    nix shell nixpkgs#qemu_kvm nixpkgs#pkgsStatic.busybox -c \
    scripts/array-fixtures.sh "$scratch/all"
```

Each file has a logical length of 256 MiB. The default set occupies about
140 MiB on a sparse filesystem, but a dense copy takes 6.75 GiB. Keep every
member of a set together. UUIDs, timestamps, generations and physical layouts
may differ between runs. `SHA256SUMS` covers the images from this run only;
it does not authenticate images from another source. If generation fails,
inspect the profile's `.log` and use a new directory for the next run.

## Expected contents

The label is the profile name. All filesystems use 4 KiB sectors and CRC32C.
Nodes are 16 KiB except in `legacy.img`, which uses 4 KiB nodes. Each RAID set
uses its named profile for system, metadata and data chunks. The stripe length is 65,536 bytes. The number in a filename
is the device ID, starting at 1. RAID5 and RAID6 are for disposable tests only;
`mkfs.btrfs` warns about known problems with these profiles.

| Profiles | Images per set | Example |
| --- | ---: | --- |
| `snapshot`, `deleted`, `legacy` | 1 | `snapshot.img` |
| `quota`, `squota` | 1 | `quota.img` |
| `raid0`, `raid1` | 2 | `raid1-1.img`, `raid1-2.img` |
| `raid1c3`, `raid5` | 3 | `raid5-1.img` through `raid5-3.img` |
| `raid10`, `raid1c4`, `raid6` | 4 | `raid6-1.img` through `raid6-4.img` |

Both quota images share a 256 KiB file between `source` and `branch` and
set referenced and exclusive limits on `limited`. The full quota image
assigns both branches to `1/7` and waits for a rescan. The group counts
the shared file once. The simple quota image charges it only to its creator.
Compare the Rust results with `btrfs qgroup show --raw -pcre` in each log.

Every RAID root (ID 5) contains `hello.txt` (`hello\n`) and `payload.bin`.
The latter contains exactly 1,048,576 bytes: for each integer from 0 through
65,535, write 15 zero-padded decimal digits and one LF. Its SHA-256 is
`f879b2e770d4e56cb2bdb4ebcc16a7d95ad955923b7845bfc6ce1f8eb525dab8`.
For example, in Rust:

```rust
let bytes = (0..65_536)
    .map(|n| format!("{n:015}\n"))
    .collect::<String>()
    .into_bytes();
assert_eq!(bytes.len(), 1_048_576);
```

`snapshot.img` uses single data and DUP metadata. The top level (ID 5)
contains `source`, `ro` and `rw`. Both snapshots precede the source edit.

| Path | Root ID | Expected contents |
| --- | ---: | --- |
| `source` | 256 | `version.txt` contains `new\n` |
| `source/nested` | 257 | `child.txt` contains `child\n` |
| `ro` | 258 | Read-only snapshot; `version.txt` contains `old\n` |
| `rw` | 259 | Writable snapshot; `version.txt` contains `old\n`; only this root has `branch.txt` (`branch\n`) |

Roots 256, 258 and 259 also contain the same `payload.bin` as the RAID sets,
`files/0` through `files/511` (file `N` contains `file N\n`), and `acl.txt`
(`acl\n`, mode `0644`, UID and GID 0). Its 44-byte `system.posix_acl_access`
attribute grants owner `rw-`, named user 12345 `rw-`, group `r--`, mask `r--`
and other `r--`. The named user's effective access is read-only.

Both snapshots have internal nodes and retain leaves owned by 256. The
`nested` entry in each snapshot is an empty directory stub (Linux inode 2),
not a path to `child.txt`. The copied directory items name root 257, but
only root 256 has a `ROOT_REF` to it. `deleted.img` removes 257 and 256
after snapshotting and waits for deletion. Roots 258 and 259 retain their
original IDs and leaves owned by 256. `legacy.img` repeats this case without
skinny metadata, so shared blocks have ordinary extent items with tree-block
information instead of metadata items. It adds 150 read-only snapshots to
exhaust the inline reference space. The guest checks for separate tree-block
references to `copy150` (root 409) and the reader checks its inherited data.

`btrfs restore` 7.3 follows the copied items even without a root reference.
It extracts `nested/child.txt` from `snapshot.img` and reports a missing
subvolume in `deleted.img`. The guest checks the stubs before unmounting and
excludes them from snapshot extraction.

## Verify without a host mount

The guest syncs and unmounts the filesystem, checks `log_root` on each member,
runs `btrfs check --readonly --check-data-csum` with all members visible, and
compares bytes extracted by `btrfs restore`. A successful guest prints
`VERIFIED` and its profile. The independent checks use btrfs-progs. With
`BTRFS_GUEST_READER` set, the Rust reader additionally checks the member set
and the entire 1 MiB file. Neither check tests missing-member assembly.

Inspect the first example on the host without device scanning:

```sh
cd "$scratch/images"
btrfs inspect-internal dump-super raid1-*.img
btrfs inspect-internal dump-tree --noscan -t 3 raid1-*.img
btrfs inspect-internal dump-tree --noscan -t 1 snapshot.img
btrfs inspect-internal dump-tree --noscan -t 258 snapshot.img
```

Pass all member paths to `dump-tree`. A single regular image file does not
let `btrfs check` discover its siblings as block devices.

To test the reader separately, point `BTRFS_ARRAYS` at the absolute path of
the complete set. Run the [array tests](../crates/btrfs-driver/tests/arrays.rs)
from the workspace root in the development shell. Linux also injects corrupt
reads from each redundant member in turn and all pairs of RAID6 members
without changing the images:

```sh
BTRFS_ARRAYS="$scratch/all" cargo test --locked -p btrfs-driver --test arrays --test write_rejection -- --ignored
```
