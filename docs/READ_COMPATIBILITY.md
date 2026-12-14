# Single-device read compatibility

The compatibility suite checks 16 single-device images against the same
source files. Each image combines one checksum algorithm with one compression
setting. The compression setting applies to eligible extents, not every file.

| `mkfs.btrfs --csum` | Digest size | `--compress` values |
| --- | ---: | --- |
| `crc32c` | 4 bytes | `no`, `zlib`, `zstd`, `lzo` |
| `xxhash` | 8 bytes | `no`, `zlib`, `zstd`, `lzo` |
| `sha256` | 32 bytes | `no`, `zlib`, `zstd`, `lzo` |
| `blake2` | 32 bytes | `no`, `zlib`, `zstd`, `lzo` |

## Generate the matrix

On Linux, use `btrfs-progs` 7.3 with all three codecs, `attr`, `acl`, and a
scratch filesystem that supports hard links, symbolic links, sparse files,
`user.*` attributes and POSIX ACLs. No mount or administrator privileges are required.

```sh
nix develop path:./nix
just compat-images                       # creates target/compat
just check-compat                        # checks the Rust reader
```

The generator requires a new directory. It inspects the superblock, root tree,
and filesystem tree to verify the requested records. It runs `btrfs check
--readonly --check-data-csum` on every image and compares an independent
`btrfs restore` extraction with the original files. These checks do not use
the driver. The 16 images have a combined logical size of 4 GiB. Allow for
additional space when copying or extracting them on a non-sparse filesystem.

## Check a transferred set

Copy the complete directory, including `SHA256SUMS`, or extract the archive
from a trusted [native validation run](https://github.com/GodTamIt/btrfs-driver/actions/workflows/native.yml).
From the workspace root, substitute the run ID and use an empty destination:

```sh
gh run download RUN_ID -n btrfs-compat -D target
tar -xzf target/compat.tar.gz -C target
cargo run --locked -p btrfs-conformance -- check-compat target/compat
```

The reader verifies the manifest before opening each image twice:

1. `Volume::open_image` selects the default subvolume. Its only child is
   `hello`, with contents `default`. Lookup of `..` stays inside this root.
2. `OpenOptions::new().subvolume(5)` selects the top-level tree. It contains
   `archive`, a read-only subvolume, `default`, the default subvolume, and
   `plain`, an ordinary directory. Their distinct `hello` files identify the
   tree in use. The root directories do not share an inode identifier.

| Path under `plain` | Expected result |
| --- | --- |
| `regular`, `alias` | One inode with two names and 602,651 bytes of known data. Reads include unaligned offsets, compressed extent boundaries, a final partial sector, and EOF. |
| `sparse` | `head` at offset zero and `tail` at 256 KiB. Reads return zeros in the gap. Only two 4 KiB sectors are charged to the inode. |
| `link`, `dangling` | Raw targets `regular` and `absent`. Neither target is followed by the reader. |
| `dirlink`, `absolute` | Raw targets `../../../archive` and `/hello`. Check link bytes without following either on Unix. |
| `hello` | Readable under the permissive policy. The access ACL denies UID 100123 despite the other read bit. The directory's default ACL is not an access check. |
| Attributes of `regular` | Two colliding attribute names in one hash bucket, a binary value, an empty value, and an absent name. |

The [native mount suite](VALIDATION.md) also accepts `BTRFS_COMPAT` pointing
to this directory. It mounts a private copy of `sha256-zstd.img`. FUSE and
WinFsp select root 5. WinFsp checks relative and dangling links, clamps `..`,
rebases absolute links with `--symlink-root /archive`, and enumerates native
EAs. Separate Windows mounts check fixed credentials and an explicit user SID.
FSKit uses the default root and requires a signed, enabled extension.
The remaining matrix combinations are reader tests, not native mount results.

## Focused tests

`cargo test --workspace` includes corrupted metadata and data, shared cache
misses, failed and cancelled loads, stale generation and key bounds, and
fractional timestamps. Extent tests cover preallocation, compressed inline
records, slices of shared extents, malformed streams, and LZO segment padding.
These record-level cases are separate from the generated matrix.

On Linux, run the larger disposable image tests with:

```sh
cargo test --locked -p btrfs-driver --test cache -- --ignored
```

One test traces device reads during a lookup in a filesystem tree larger than
16 MiB with the cache disabled. The other reads across leaf boundaries and
past 4 GiB in a sparse file. Neither test mounts an image.

See the [feature table](../README.md#btrfs-feature-status) for the scope of
read-only support. [Array tests](ARRAY_FIXTURES.md) use actual snapshots,
not just subvolumes with the read-only flag.
