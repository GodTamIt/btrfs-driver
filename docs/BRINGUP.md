# Read-only filesystem requirements

The reader supports a single-device Btrfs image with a default or explicit root.
The image must remain unchanged for the lifetime of the volume. Opening a
volume does not replay the log or modify the device.

## Opening a volume

- At least one complete superblock must match its physical location and pass
  CRC32C, xxHash64, SHA-256, or BLAKE2b-256 verification. Valid copies of the
  same generation must agree.
- System, metadata, and data chunks must use the SINGLE or DUP profile.
- The sector size must be at least 4 KiB. The node size must be between the
  sector size and 64 KiB, inclusive. Both must be powers of two.
- The selected root must identify a live filesystem tree. The default root
  follows the superblock's default-subvolume flag. Explicit ID 5 selects the
  top-level tree. Tree levels range from 0 through 7.

## Reading files

Directory lookup compares one component at a time as raw bytes. The host
adapter determines which names the host can represent. Symbolic links expose
raw targets through `read_link`. The shared reader does not follow links.

Reads return inline data, decoded or uncompressed extent data, or zeros for
holes and unwritten preallocation. A read
that crosses EOF returns only the available bytes. A read at or beyond EOF
returns zero bytes. A checksum failure on all available copies fails the read.

## Acceptance tests

The [native validation suite](VALIDATION.md) exercises two 256 MiB images
created by `mkfs.btrfs`:

1. An empty image mounts with no children in its root directory.
2. A populated image exposes the expected names, types, sizes, and contents.
   Reads include unaligned offsets, sector boundaries, and EOF.
3. File creation fails on both mounts. Truncation of an existing file fails
   on the populated mount.
4. Each image has the same SHA-256 digest before mounting and after unmounting.

The [compatibility matrix](READ_COMPATIBILITY.md) checks compressed data,
alternate checksums, subvolume boundaries, links, and extended attributes.
See [driver interfaces](ARCHITECTURE.md) for validation at each layer and the
[feature table](../README.md#btrfs-feature-status) for unsupported formats.
