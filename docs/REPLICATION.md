# Standalone send streams

`Volume::send` serializes one **read-only subvolume** into a [Btrfs version
1 send stream](https://btrfs.readthedocs.io/en/latest/dev/dev-send-stream.html).
A read-only file descriptor alone does not make a writable subvolume eligible.
Use `OpenOptions::subvolume` or `subvolume_uuid` to select the source. The
output name is one raw, nonempty Unix component, not a destination path.

```rust
use btrfs_driver::{OpenOptions, SendError};
use futures_lite::io::AsyncWrite;

async fn export(out: &mut (impl AsyncWrite + Unpin)) -> Result<(), SendError> {
    let source = OpenOptions::new().subvolume(258).open_image("scratch.img").await?;
    source.send(b"backup", out).await
}
```

The caller owns the sink. The driver flushes it after the end command and
never closes it. Discard the output after an error or cancellation: a prefix
can contain complete commands even though no usable stream was produced.
CRC32C protects each command against accidental corruption, not tampering.
Never receive an untrusted stream or use a destination containing valuable
data. The receiver can create symlinks and special files and set ownership.

## Scope

- File payloads are checksum-verified, decoded and sent in chunks of at most
  48 KiB. Reflinks are materialized; holes and unwritten reservations carry
  no data. A final truncate preserves a trailing hole. Physical allocation,
  compression and preallocation are not reproduced.
- Hard links use one data stream per inode. Directory times and default ACLs
  follow child creation. The sender preserves raw names, symbolic link
  targets, Unix modes, numeric ownership, `user.*` attributes, access and
  default ACLs and the Btrfs compression property. Other attribute namespaces
  are rejected. The receiver determines creation and change times.
- Nested subvolumes and snapshot stubs are excluded. Send each tree
  separately. Fixed-credential views and unchecksummed file streams are not
  supported. Paths are limited to 4,095 bytes, attribute data to 8 MiB per
  inode and each serialized command to 64 KiB. Directory listings, inode
  handles and outstanding hard-link names use memory proportional to the
  namespace. File data does not accumulate in the driver.

## Linux interoperability

Run `nix develop path:./nix -c just test-send NEW_DIRECTORY` with the
[guest prerequisites](ARRAY_FIXTURES.md). Linux creates a compressed sparse
file, hard and symbolic links, binary attributes, ACLs and special files in a
read-only snapshot. The driver emits a stream from the unmounted virtual
disk. `btrfs receive` applies it to a second disposable filesystem mounted
`nodev`. The guest checks the destination with `btrfs check --readonly
--check-data-csum`, remounts it read-only and compares identities, contents,
link counts, permissions, attributes and special inode types.
