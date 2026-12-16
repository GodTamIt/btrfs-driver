# Send and receive streams

The driver can export a read-only subvolume as a [Btrfs send
stream](https://btrfs.readthedocs.io/en/latest/dev/dev-send-stream.html) and
import a stream into an offline image as a new subvolume. Use this page when you
replicate subvolumes between images, or between this driver and Linux.

> [!WARNING]
> Receive only trusted streams, on disposable, offline storage. CRC32C detects
> accidental corruption, not tampering. A stream can create symlinks and
> special files and set ownership.

## Choose a stream version

Both versions support full and incremental sends. Version 2 carries more data
per command and preserves more of the source's layout.

| Feature | v1 | v2 |
| --- | --- | --- |
| Full send | `send(name, out)` | `send_v2(name, None, out)` |
| Incremental send | `send_incremental(name, &parent, out)` | `send_v2(name, Some(&parent), out)` |
| File data per command | Verified, decoded bytes in chunks of at most 48 KiB | Up to 128 KiB of raw file data, whole encoded extents where possible |
| Command size | At most 64 KiB | At most 192 KiB |
| Creation times | Determined by the receiver | Included in the stream, though some receivers cannot restore them |
| Unwritten reservations | Carry no data | Preserved with `FALLOCATE` |

## Send a full stream

Use `Volume::send` to export one **read-only subvolume** as a v1 stream.
Select the source with `OpenOptions::subvolume` or `subvolume_uuid`, and give
the receiver one nonempty raw Unix name, not a path:

```rust
use btrfs_driver::{OpenOptions, SendError};
use futures_lite::io::AsyncWrite;

async fn export(out: &mut (impl AsyncWrite + Unpin)) -> Result<(), SendError> {
    let source = OpenOptions::new().subvolume(258).open_image("scratch.img").await?;
    source.send(b"backup", out).await
}
```

Opening a writable tree read-only does not qualify it, so the source must be a
read-only subvolume in its own right.

The driver flushes the sink after `END` but never closes it. If the send fails
or you cancel it, discard the output, even if it contains complete commands.

### What a stream contains

Send each tree separately, because the sender skips nested subvolumes and
snapshot stubs. It rejects fixed credentials, unchecksummed file data and
unsupported attribute namespaces.

- **Data:** v1 sends verified, decoded bytes in chunks of at most 48 KiB.
  Reflinks become copies. Holes and unwritten reservations carry no data, and
  a final truncate preserves trailing holes. Physical allocation, compression
  and preallocation need not match the source.
- **Metadata:** hard links share one data stream per inode. The sender
  preserves raw names, symlink targets, modes, numeric ownership, `user.*`
  attributes, access and default ACLs and the Btrfs compression property.
  Directory times and default ACLs follow child creation. The v1 receiver
  determines creation and change times.
- **Limits:** 4,095 bytes per path, 8 MiB of attribute data per inode and
  64 KiB per v1 command. Memory for listings, inode handles and pending
  hard-link names grows with the namespace. File data streams in bounded
  chunks.

## Send an incremental update

Send the full parent first, and keep its received copy read-only and
unchanged. Then use `snapshot.send_incremental(b"delta", &parent, out).await`
for a v1 update.

Both sources must be distinct read-only roots on the same filesystem. The
receiver matches the source UUID and transaction ID, not the local name.

### How the sender computes the delta

- **Names:** the sender removes obsolete paths before adding names and keeps
  one common name per reusable hard-link set. Without a common name, it may
  resend the file.
- **Contents:** with matching sparse layouts, it reads both files, compares
  verified bytes in bounded windows and skips equal windows and unchanged
  prefixes and suffixes.
- **Sparse files:** v1 cannot punch holes, so a changed sparse map requires
  truncation and replay of the written ranges.

## Send an encoded v2 stream

Use `snapshot.send_v2(b"backup", None, out).await` for a full v2 stream, or
pass `Some(&parent)` for an incremental send. Each command carries up to
128 KiB of raw file data and occupies at most 192 KiB. The stream includes
creation times, though some receivers cannot restore them.

### Encoded extents

The sender verifies the compressed stream and sector checksums before it sends
a whole encoded extent. Both decoded bytes outside the visible range and stored
padding must be zero.

These travel as decoded bytes instead:

- partial reflinks,
- extents with nonzero padding,
- changes compared against parent data.

### Reservations

V2 `FALLOCATE` preserves unwritten reservations, even beyond EOF. The sender
coalesces adjacent ranges and tracks up to 262,144 disjoint ranges per file.

An incremental stream punches changed old reservations before writing and
restores new reservations after the final truncate. This works even with a v1
full parent. A v1 incremental send, by contrast, must recreate files with
parent reservations and may need to resend their contents.

## Receive a stream atomically

Pass `Transaction::receive` a clean offline transaction and a `futures_io`
reader containing exactly one full or incremental v1 or v2 stream:

```rust
use btrfs_driver::{ReceiveError, Transaction};
use futures_lite::io::AsyncRead;

async fn import(input: &mut (impl AsyncRead + Unpin)) -> Result<u64, ReceiveError> {
    let tx = Transaction::open_image("receiver.img").await?;
    let root = tx.base().root();
    tx.receive(root, input).await
}
```

Keep the destination offline until `Transaction::receive` returns. The result
is the local tree ID.

- The first command names a new subvolume below the supplied directory, and
  that name must not exist.
- No stream path follows a symlink or escapes the tree.
- The receiver checks each command's CRC and fields. It restores permissions
  and compression properties without inheriting destination directory
  defaults.

After `END` and EOF, one commit publishes the tree, received UUID index, source
transaction ID and read-only flag. Cancellation before publication changes
nothing. Once the commit is submitted, the [publication failure
rules](TRANSACTIONS.md#publication-and-failures) apply.

### Limits and budgets

- **Stream size:** `Transaction::receive` accepts up to 262,144 commands
  totaling 64 MiB. To choose different bounds, pass
  `ReceiveLimits { bytes, commands }` to `receive_with_limits`. Count command
  headers and bodies through `END`, excluding the 17-byte stream descriptor.
- **File staging:** set `OpenOptions::staging_bytes` before opening the
  transaction to control the [file staging
  budget](TRANSACTIONS.md#memory-and-space) (default 8 MiB). Sparse holes do
  not count. Attribute growth has a separate budget of the same size.

### Received roots and identity

Keep only one received root per source UUID. To edit it, take a writable
snapshot and leave the original read-only. Sending the received root again
preserves its source identity.

### Incremental receive

An incremental receive snapshots the matching received parent privately and
edits only the new branch. The driver verifies parent bytes before
publication.

Clones can use staged data or the immutable parent, even after removal of the
parent path from the branch. Each clone must fit the configured staging
budget, and other external sources are unsupported.

- **Shared extents:** eligible aligned parent ranges share extents and
  checksums.
- **Byte copies:** same-stream clones, inline data, unaligned ranges and
  targets with staged edits use byte copies.

### Unsupported and restricted attributes

- Set-ID modes, security attributes and sender quotas are unsupported.
- Destination quotas apply.
- Set compression only on regular files or directories, using `none` or a
  codec enabled on the receiving filesystem.

### Version 2 commands

The receiver accepts terminal data fields, creation times, allocation,
zeroing, hole punching and unencrypted encoded writes. It checks decoded
bounds and re-encodes the requested slice under destination policy. LZO
decoding allows different source and destination sector sizes.

Reservations must start and end on destination sector boundaries. Otherwise
receive fails before publication, because rounding out could leave extra
sectors after an incremental punch.

For regular files and directories, `FILEATTR` handles the flag bits as
follows:

| Bits | Result |
| --- | --- |
| Sync, directory sync, no-dump, no-atime, compression | Accepted |
| Immutable, append-only, no-COW, unknown bits | Receive fails |

Other receivers can ignore `FILEATTR`. In the interoperability test,
`btrfs receive` 7.3 accepts the stream without restoring sync or no-dump.

## Test interoperability with Linux

With the [guest prerequisites](ARRAY_FIXTURES.md#generate) and `attr`
installed, run:

```sh
nix develop path:./nix -c just test-send NEW_DIRECTORY
```

The source is a read-only Linux snapshot with a compressed sparse file, hard
and symbolic links, binary attributes, ACLs and special files. The test
exchanges streams in both directions:

- **Rust to Linux:** Rust reads the unmounted disk and sends a full stream
  and an encoded v2 update. `btrfs receive` applies both to a second
  disposable filesystem mounted `nodev`.
- **Linux to Rust:** Linux uses `btrfs send --proto 1` and
  `--proto 2 --compressed-data -p`. Rust imports both streams onto a third
  virtual disk.

The guest runs `btrfs check --readonly --check-data-csum` on both
destinations, remounts them read-only and compares identities, contents, link
counts, permissions, attributes and special inode types.
