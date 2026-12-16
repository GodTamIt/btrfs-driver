# Single-device read compatibility

The compatibility suite reads the same files on 16 single-device images, each
pairing one checksum with one compression setting. Use it to check the reader
across every combination in the table below.

This matrix is the second of four testing stages. It comes after the
[smoke images](VALIDATION.md) and before the [array suite](ARRAY_FIXTURES.md)
and [differential fuzzing](FUZZING.md).

| `mkfs.btrfs --csum` | Digest size | `--compress` values |
| --- | ---: | --- |
| `crc32c` | 4 bytes | `no`, `zlib`, `zstd`, `lzo` |
| `xxhash` | 8 bytes | `no`, `zlib`, `zstd`, `lzo` |
| `sha256` | 32 bytes | `no`, `zlib`, `zstd`, `lzo` |
| `blake2` | 32 bytes | `no`, `zlib`, `zstd`, `lzo` |

Only eligible extents use compression.

## Generate the matrix

On Linux, run these from the workspace root. You don't need to mount anything
or use administrator privileges:

```sh
nix develop path:./nix
just compat-images
just check-compat
```

Before you start:

- Install `btrfs-progs` 7.3 with all three codecs, `attr` and `acl`.
- Choose a scratch filesystem with hard links, symlinks, sparse files,
  `user.*` attributes and POSIX ACLs.
- Make sure `target/compat` doesn't exist.

`compat-images` verifies each image without using the driver:

- It checks the requested records in the superblock, root tree and filesystem
  tree.
- It runs `btrfs check --readonly --check-data-csum`.
- It compares a `btrfs restore` extraction with the originals.

`check-compat` then runs the Rust reader.

## Check a transferred set

To check the matrix on another host, copy the whole directory, including
`SHA256SUMS`, or download `btrfs-compat` from a trusted
[native validation run](https://github.com/GodTamIt/btrfs-driver/actions/workflows/native.yml).
Substitute the numeric run ID and use a fresh destination:

```sh
gh run download RUN_ID -n btrfs-compat -D target
tar -xzf target/compat.tar.gz -C target
cargo run --locked -p btrfs-conformance -- check-compat target/compat
```

Allow 4 GiB for a dense copy, plus room for the archive and extraction.

## What the reader checks

The reader verifies the manifest and then checks two views of each image:

1. **Default subvolume:** `Volume::open_image` selects it. Its only child,
   `hello`, contains `default`. Looking up `..` stays in this root.
2. **Top level:** `OpenOptions::new().subvolume(5)` selects it. The read-only
   subvolume `archive`, default subvolume `default` and ordinary directory
   `plain` have distinct `hello` files. The three subvolume roots have
   distinct inode identifiers.

| Path under `plain` | Expected result |
| --- | --- |
| `regular`, `alias` | Two names for one inode, 602,651 bytes. Reads cover unaligned offsets, compressed extent boundaries, the last partial sector and EOF. |
| `sparse` | `head` at offset zero, `tail` at 256 KiB, zeros between. Only two 4 KiB sectors count toward allocation. |
| `link`, `dangling` | Raw targets `regular` and `absent`. The reader follows neither link. |
| `dirlink`, `absolute` | Raw targets `../../../archive` and `/hello`. On Unix, check the bytes without following the links. |
| `hello` | Permissive reads succeed. The access ACL denies UID 100123 despite the other read bit. The directory's default ACL does not control access. |
| Attributes of `regular` | Two names in one hash bucket, a binary value, an empty value and a missing name. |

## Check a native mount

Set `BTRFS_COMPAT` to the absolute directory path when you run the
[native mount suite](VALIDATION.md#3-validate-a-native-mount). Only
`sha256-zstd.img` gets a native mount, on a private copy.

| Adapter | Root | Notes |
| --- | --- | --- |
| FUSE | Root 5 | — |
| WinFsp | Root 5 | Checks relative and dangling links, clamps `..`, rebases absolute links with `--symlink-root /archive` and enumerates EAs |
| FSKit | Default root | Requires a signed, enabled extension |

Separate mounts check fixed credentials and an explicit user SID.

## Run focused tests

`cargo test --workspace` runs record-level checks that don't depend on the
matrix: corrupt metadata and data, shared cache misses, failed or cancelled
loads, stale generations, key bounds and fractional timestamps. Extent tests
cover preallocation, compressed inline records, shared extent slices,
malformed streams and LZO segment padding.

On Linux, run the larger disposable image tests without mounting:

```sh
cargo test --locked -p btrfs-driver --test cache -- --ignored
```

One test traces uncached device reads for a lookup in a filesystem tree over
16 MiB. Another reads across leaf boundaries and past 4 GiB in a sparse file.

## Related

- See the [feature table](FEATURES.md) for read support.
- To test snapshots, use the [array suite](ARRAY_FIXTURES.md) rather than
  subvolumes with only the read-only flag.
