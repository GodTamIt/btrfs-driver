# Milestone 1: read a freshly formatted filesystem

Use `mkfs.btrfs` defaults on a single 256 MiB disposable image. Test both the
empty image and the same command with `--rootdir` pointing to a directory with
a short file, an empty directory and a nested file spanning several sectors.
The mount is read-only. Do not use a live filesystem or a disk with valuable data.

## Tasks and acceptance criteria

1. **Bootstrap.** Read through an exact-range device interface. Choose a valid
   superblock, reject unsupported geometry and incompatible features, then
   translate system, metadata and data addresses through SINGLE and DUP chunks.
2. **Trees.** Validate CRC32C, identity, generation, level and item boundaries.
   Walk the chunk and root trees, then the top-level filesystem and checksum
   trees. Exercise both leaves and internal nodes.
3. **Namespace and data.** Expose portable metadata, byte-name lookup, directory
   iteration and offset reads. Compare inline and regular file contents with the
   source, including reads across a sector and at EOF. Reject corrupt data.
4. **Hosts.** Wire those same operations into Linux FUSE, Windows WinFsp and
   macOS FSKit. No host parses Btrfs records. Keep the single-resource FSKit
   constraint inside the adapter. Each adapter must refuse modification.
5. **Native acceptance, separately per OS.** Mount the empty image, enumerate
   its root and unmount. Mount the populated image, walk nested directories,
   compare file bytes, reject creation and truncation, unmount and compare the
   whole image hash with its pre-mount value. Record actual runs separately from
   builds and cross-checks in the [status table](../README.md).

The [native validation suite](VALIDATION.md) automates these acceptance checks
against the same two images. Only a signed and enabled extension can complete
the macOS mount check.

## Follow-up work

- Replace eager metadata indexing with bounded, demand-driven tree cursors and
  a verified block cache. Test invalidation, pinned reads and mirror failures.
- Extend namespace support to symlinks, xattrs, ACLs, subvolume crossings and
  host-specific naming and identity policies. Verify permissions on each host.
- Add alternate checksums, compression and multi-device assembly behind the
  existing read contracts. Test degraded and inconsistent devices separately.
- Design transaction, reservation and recovery contracts before enabling any
  mutation. Require interruption tests and an independent filesystem check
  before treating a successful write as durable.
