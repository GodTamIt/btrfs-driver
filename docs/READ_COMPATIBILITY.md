# Single-device read compatibility

This profile defines acceptance tests for reading an existing single-device
filesystem. It includes features outside the [supported subset](../README.md#btrfs-feature-status).
The [native smoke tests](VALIDATION.md) use a separate pair of images. Passing
those tests does not establish conformance with this profile.

## Coverage

| Area | Required behavior |
| --- | --- |
| Tree traversal | Resolve a key, its predecessor, and an ordered range without indexing the whole tree. Read a file near the end of a tree larger than 16 MiB. |
| Checksums | Verify superblocks, tree blocks, and file sectors with CRC32C, xxHash64, SHA-256, and BLAKE2b-256. Reject an unknown algorithm. |
| Compression | Read zlib, Zstandard, and Btrfs-framed LZO extents. Verify stored sectors before decoding. Bound both input and output and honor the offset within a shared extent. |
| Sparse and preallocated ranges | Return zeros for gaps, explicit holes, and unwritten preallocation. Preserve the distinction between allocated bytes and logical length. |
| Links | Preserve inode identity and link count for hard links. Return the exact target bytes of a symbolic link, including a dangling link, without following it in the reader. |
| Extended attributes | List and read `user.*` attributes as bytes. Distinguish an empty value from a missing attribute. Handle multiple records in a hash bucket. |
| Subvolumes | Select the default root or an explicit root ID. Traverse nested subvolumes without conflating equal inode numbers in different roots. Keep `..` at the selected mount root inside that root. |
| Inode metadata | Preserve access, modification, change, and creation timestamps with nanosecond precision. Report unavailable host fields separately from on-disk values. |

Test each area in isolation before combining formats. A read-only subvolume
is not evidence of snapshot support. Reading `user.*` attributes does not
establish ACL or security label enforcement. This profile excludes mutation,
log replay, multi-device assembly, and physical device discovery.

## Combined images

Use Linux with `btrfs-progs` 7.3 built with all three codecs, Python 3, and
a scratch filesystem supporting hard links, sparse files, and `user.*`
attributes. Run the following in a new disposable directory. No mount or
administrator privileges are required.

```sh
set -eu
mkdir -p root/archive root/default root/plain
python3 - <<'PY'
import os
from pathlib import Path

plain = Path('root/plain')
regular = plain / 'regular'
regular.write_bytes(bytes(range(251)) * 2401)
os.link(regular, plain / 'alias')
(plain / 'link').symlink_to('regular')
os.setxattr(regular, 'user.fixture', bytes(range(4)))
with (plain / 'sparse').open('wb') as f:
    f.write(b'head')
    f.seek(256 * 1024)
    f.write(b'tail')
for directory in Path('root').iterdir():
    (directory / 'hello').write_bytes(directory.name.encode())
PY

for sum in crc32c xxhash sha256 blake2; do
    for codec in no zlib zstd lzo; do
        image="$sum-$codec.img"
        truncate -s 256M "$image"
        mkfs.btrfs -q --csum "$sum" --compress "$codec" --rootdir root \
            --subvol ro:archive --subvol default:default "$image"
        btrfs check --readonly --check-data-csum "$image"
        btrfs inspect-internal dump-tree --noscan -t 5 "$image" > "$image.tree"
        if [ "$codec" != no ]; then
            grep -aq "extent compression . ($codec)" "$image.tree"
        fi
    done
done
sha256sum ./*.img > SHA256SUMS
```

For each of the 16 images, selecting the default root exposes `hello` with
contents `default`. Selecting root 5 exposes `archive`, `default`, and `plain`.
Compare reads against the source files and an independent extraction with
`btrfs restore -x -S -r 5 IMAGE EMPTY_DIRECTORY`. Check unaligned reads across
sector and extent boundaries, the sparse gap, the final partial sector, and EOF.
Inspect the tree dump for link counts and extent layout; restored file contents
alone cannot establish either property.

## Additional cases

- **Bounded metadata reads:** Trace device requests with the cache disabled,
  cold, and warm. Concurrent misses for the same block share one load. A failed
  or cancelled load must not strand waiters or publish unverified data. Reuse
  a logical address with a different generation and reject stale hits. Repeat
  with a cache too small to retain the full search path.
- **Corruption:** Damage one DUP copy, then both. Include checksum-valid tree
  blocks with the wrong owner, generation, or key bounds. Reject truncated
  compressed streams, invalid segment lengths, and excess decoded output.
- **Extent and namespace boundaries:** Use separate fixtures for preallocation,
  compressed inline data, shared extent slices, dangling links, colliding
  attribute names, and subvolume crossings. Verify the intended records in
  each image before counting it as coverage.
- **Host behavior:** Run the reader checks on all three hosts. For each native
  adapter, verify supported operations through a disposable mount, test write
  rejection, and compare image hashes after unmount. Report unsupported host
  mappings separately from reader failures and unverified mounts.
