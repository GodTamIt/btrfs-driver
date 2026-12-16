# Send and receive streams

Use `Volume::send` to export one **read-only subvolume** as a [Btrfs v1 send
stream](https://btrfs.readthedocs.io/en/latest/dev/dev-send-stream.html).
Opening a writable tree read-only does not qualify it. Select the source with
`OpenOptions::subvolume` or `subvolume_uuid`. Give the receiver one nonempty
raw Unix name, not a path:

```rust
use btrfs_driver::{OpenOptions, SendError};
use futures_lite::io::AsyncWrite;

async fn export(out: &mut (impl AsyncWrite + Unpin)) -> Result<(), SendError> {
    let source = OpenOptions::new().subvolume(258).open_image("scratch.img").await?;
    source.send(b"backup", out).await
}
```

The driver flushes the sink after `END` but never closes it. Discard the
output on error or cancellation, even if it contains complete commands.

**Receive only trusted streams on disposable, offline storage.** CRC32C detects
accidental corruption, not tampering. A stream can create symlinks and special
files and set ownership.

## Scope

Send each tree separately. The sender skips nested subvolumes and snapshot
stubs. It rejects fixed credentials, unchecksummed file data and unsupported
attribute namespaces.

- **Data:** v1 sends verified, decoded bytes in chunks of at most 48 KiB.
  Reflinks become copies. Holes and unwritten reservations carry no data;
  a final truncate preserves trailing holes. Physical allocation, compression
  and preallocation need not match the source.
- **Metadata:** hard links share one data stream per inode. The sender preserves
  raw names, symlink targets, modes, numeric ownership, `user.*` attributes,
  access and default ACLs and the Btrfs compression property. Directory times
  and default ACLs follow child creation. The v1 receiver determines creation
  and change times.
- **Limits:** 4,095 bytes per path, 8 MiB of attribute data per inode and
  64 KiB per v1 command. Memory for listings, inode handles and pending
  hard-link names grows with the namespace. File data streams in bounded chunks.

## Encoded sends

Use `snapshot.send_v2(b"backup", None, out).await` for a full v2 stream or
pass `Some(&parent)` for an incremental send. Each command carries up to
128 KiB of raw file data and occupies at most 192 KiB. The stream includes
creation times, though some receivers cannot restore them.

The sender verifies the compressed stream and sector checksums before sending
a whole encoded extent. Both decoded bytes outside the visible range and
stored padding must be zero. Partial reflinks, extents with nonzero padding
and changes compared against parent data travel as decoded bytes.

V2 `FALLOCATE` preserves unwritten reservations, even beyond EOF. The sender
coalesces adjacent ranges and tracks up to 262,144 disjoint ranges per file.
An incremental stream punches changed old reservations before writing and
restores new reservations after the final truncate. This works even with a
v1 full parent. A v1 incremental send must recreate files with parent
reservations and may need to resend their contents.

## Incremental send

Send the full parent first and keep its received copy read-only and unchanged.
Use `snapshot.send_incremental(b"delta", &parent, out).await` for a v1 update.
Both sources must be distinct read-only roots on the same filesystem. The
receiver matches the source UUID and transaction ID, not the local name.

The sender removes obsolete paths before adding names and keeps one common
name per reusable hard-link set. With matching sparse layouts it reads both
files, compares verified bytes in bounded windows and skips equal windows and
unchanged prefixes and suffixes. Without a common name it may resend the file.
V1 cannot punch holes, so a changed sparse map requires truncation and replay
of the written ranges.

## Atomic receive

Pass a clean offline transaction and a `futures_io` reader containing exactly
one full or incremental v1 or v2 stream. Keep the destination offline until
`Transaction::receive` returns. The first command names a new subvolume below
the supplied directory. The name must not exist. No stream path follows a
symlink or escapes the tree.

```rust
use btrfs_driver::{ReceiveError, Transaction};
use futures_lite::io::AsyncRead;

async fn import(input: &mut (impl AsyncRead + Unpin)) -> Result<u64, ReceiveError> {
    let tx = Transaction::open_image("receiver.img").await?;
    let root = tx.base().root();
    tx.receive(root, input).await
}
```

The receiver checks each command's CRC and fields and restores permissions
and compression properties without inheriting destination directory defaults.
After `END` and EOF, one commit publishes the tree, received UUID index, source
transaction ID and read-only flag. The result is the local tree ID. Cancellation
before publication changes nothing. Once submitted, the [publication failure
rules](TRANSACTIONS.md#publication-and-failures) apply.

### Limits and identity

- `Transaction::receive` accepts up to 262,144 commands totaling 64 MiB.
  To choose different bounds, pass `ReceiveLimits { bytes, commands }` to
  `receive_with_limits`. Count command headers and bodies through `END`,
  excluding the 17-byte stream descriptor.
- Set `OpenOptions::staging_bytes` before opening the transaction to control
  the [file staging budget](TRANSACTIONS.md#memory-and-space) (default 8 MiB).
  Sparse holes do not count. Attribute growth has a separate budget of the same size.
- Keep only one received root per source UUID. To edit it, take a writable
  snapshot and leave the original read-only. Sending the received root again
  preserves its source identity.
- An incremental receive snapshots the matching received parent privately and
  edits only the new branch. Clones can use staged data or the immutable
  parent, even after removal of the parent path from the branch. The driver
  verifies parent bytes before publication. Eligible aligned parent ranges
  share extents and checksums. Same-stream clones, inline data, unaligned
  ranges and targets with staged edits use byte copies. Each clone must fit
  the configured staging budget. Other external sources are unsupported.
- Set-ID modes, security attributes and sender quotas are unsupported.
  Destination quotas apply. Set compression only on regular files or
  directories, using `none` or a codec enabled on the receiving filesystem.

### Version 2 commands

The receiver accepts terminal data fields, creation times, allocation, zeroing,
hole punching and unencrypted encoded writes. It checks decoded bounds and
re-encodes the requested slice under destination policy. LZO decoding allows
different source and destination sector sizes. Reservations must start and end
on destination sector boundaries. Otherwise receive fails before publication:
rounding out could leave extra sectors after an incremental punch.

For regular files and directories, `FILEATTR` accepts sync, directory sync,
no-dump, no-atime and compression. Immutable, append-only, no-COW and unknown
bits fail. Other receivers can ignore `FILEATTR`: in the interoperability
test, `btrfs receive` 7.3 accepts the stream without restoring sync or no-dump.

## Linux interoperability

With the [guest prerequisites](ARRAY_FIXTURES.md#generate) and `attr` installed,
run `nix develop path:./nix -c just test-send NEW_DIRECTORY`. The source is a
read-only Linux snapshot with a compressed sparse file, hard and symbolic
links, binary attributes, ACLs and special files.

- **Rust to Linux:** Rust reads the unmounted disk and sends a full stream
  and an encoded v2 update. `btrfs receive` applies both to a second disposable
  filesystem mounted `nodev`.
- **Linux to Rust:** Linux uses `btrfs send --proto 1` and `--proto 2 --compressed-data -p`.
  Rust imports both streams onto a third virtual disk.

The guest runs `btrfs check --readonly --check-data-csum` on both destinations,
remounts them read-only and compares identities, contents, link counts,
permissions, attributes and special inode types.
