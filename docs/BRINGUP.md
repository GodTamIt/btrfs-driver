# Read-only filesystem requirements

The reader supports the top-level subvolume of a single-device Btrfs image.
The image must remain unchanged for the lifetime of the volume. Opening a
volume does not replay the log or modify the device.

## Opening a volume

- At least one complete superblock must have a valid CRC32C checksum and match
  its physical location. Copies of the same generation must agree.
- System, metadata, and data chunks must use the SINGLE or DUP profile.
- The sector size must be at least 4 KiB. The node size must be between the
  sector size and 64 KiB, inclusive. Both must be powers of two.
- The chunk, root, top-level filesystem, and checksum trees must each fit
  within the 16 MiB indexing limit. The limit applies to tree blocks, not
  to the total size of the files.

## Reading files

Directory lookup compares one component at a time as raw bytes. The host
adapter determines which names the host can represent. Only directories and
regular files are supported.

Reads return inline data, uncompressed extent data, or zeros for holes. A read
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

See [driver interfaces](ARCHITECTURE.md) for validation at each layer and the
[feature table](../README.md#btrfs-feature-status) for unsupported formats.
