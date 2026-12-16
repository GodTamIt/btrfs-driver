# Send and receive streams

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

- Version 1 file payloads are checksum-verified, decoded and sent in chunks
  of at most 48 KiB. Reflinks are materialized; holes and unwritten reservations carry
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
  inode and each version 1 command to 64 KiB. Directory listings, inode
  handles and outstanding hard-link names use memory proportional to the
  namespace. File data does not accumulate in the driver.

## Encoded sends

Use `snapshot.send_v2(b"backup", None, out).await` for version 2, or pass
`Some(&parent)` for an incremental send. Raw file writes use up to 128 KiB
per command. A whole compressed extent can travel as a checked encoded frame
when its decoded bytes and stored padding outside the visible range are
zero. The driver verifies the stream and its sector checksums first. It
sends decoded data for partial reflinks, changes compared against existing
parent data and extents with nonzero padding. A v2 command is limited to
192 KiB. The stream includes creation times, though not every receiver can
restore them.

Version 2 also sends unwritten reservations with `FALLOCATE`, including
ranges entirely beyond EOF. The sender coalesces adjacent ranges and tracks
at most 262,144 disjoint reservations per file. An incremental stream
punches changed old reservations before writing new data and restores the
new reservations after the final truncate. This works even if the full
parent arrived as a version 1 stream without reservations. Conversely, a
v1 incremental send recreates files whose parent had reservations because
v1 cannot remove them from an existing inode. This may require resending
file data.

## Incremental send

Use `snapshot.send_incremental(b"delta", &parent, out).await` to describe a
second read-only root relative to an earlier one from the same filesystem.
Send the full parent first. The receiving filesystem must still have its
unmodified read-only copy. Parent matching uses the source UUID and source
transaction, not the name on the receiving side.

The driver removes obsolete paths before adding new ones. It retains one
common name for each reusable hard-link set. For files with matching sparse
layout it compares verified bytes in bounded windows and omits equal windows
and unchanged prefixes and suffixes. This can reduce transfer size but still
reads both inputs. Version 1 has no hole-punch command. A changed sparse map
requires a truncate followed by replay of the written ranges. Files with no
surviving common name can also need full data transfer.

## Atomic receive

`Transaction::receive` consumes a clean offline transaction and a
`futures_io` reader containing a single full or incremental v1 or v2 stream. The
first command names a new subvolume under the supplied directory. No path in the
stream resolves outside that tree or follows a symlink. Stream commands
can create symlinks and special inode metadata. Use only trusted streams
and keep the target offline until the operation returns.

```rust
use btrfs_driver::{ReceiveError, Transaction};
use futures_lite::io::AsyncRead;

async fn import(input: &mut (impl AsyncRead + Unpin)) -> Result<u64, ReceiveError> {
    let tx = Transaction::open_image("receiver.img").await?;
    let root = tx.base().root();
    tx.receive(root, input).await
}
```

The receiver verifies each command's CRC and field layout. It restores
source permissions and compression properties without inheriting directory
defaults from the receiving side.
The entire subvolume, received UUID index, source transaction ID and
read-only flag become visible in one commit after `END` and EOF. The
return value is the new local tree ID. Cancellation before publication
changes nothing. Once submitted, the usual [publication failure
rules](TRANSACTIONS.md#publication-and-failures) apply.

- Maximum input: 64 MiB of commands, 262,144 commands and the editor's
  [transaction limits](TRANSACTIONS.md#eligibility-and-limits), including
  file staging budget (8 MiB by default). Use `OpenOptions::staging_bytes`
  before opening the receiving transaction to allow up to 64 MiB. Sparse
  holes do not count as data.
- Only one received root per source UUID is supported. A writable snapshot
  of the received tree can be edited without removing the original's
  read-only flag. Re-sending the received root preserves the source identity.
- A snapshot command requires a received, read-only parent matching both
  the source UUID and the source transaction ID. The receiver snapshots that
  tree privately and applies all changes to the new branch. The original
  remains unchanged. A clone can name staged contents or the immutable parent,
  even if its path was removed from the new branch. Eligible aligned parent
  ranges share their extents and checksums. The driver verifies the parent
  bytes before publication. Same-stream clones, inline data, unaligned
  ranges and targets with staged data edits use a byte copy. Each clone
  command is limited to 8 MiB.
- Version 2 accepts terminal data fields, creation times, allocation, zero
  and punch operations, and unencrypted encoded writes. The receiver checks
  decoded bounds and re-encodes the requested slice according to destination
  policy. It does not depend on identical source and destination sector sizes
  for LZO segment decoding. A reservation must start and end on destination
  sector boundaries. Otherwise receive fails before publication rather than
  committing extra sectors that an incremental punch could leave behind.
- Version 2 `FILEATTR` carries user-visible Btrfs inode flags for regular
  files and directories. The receiver accepts sync, directory sync, no-dump,
  no-atime and compression. Immutable, append-only, no-COW and unknown bits
  are rejected. Other receivers can ignore `FILEATTR`; `btrfs receive` 7.3
  accepted a test stream without restoring its sync or no-dump bits.
- Other external clone sources, set-ID modes, security
  attributes and quotas carried by the sender are not supported. An explicit
  compression property requires a regular file or directory and either
  `none` or a codec enabled on the receiving filesystem. The destination's own quotas still apply.

## Linux interoperability

Run `nix develop path:./nix -c just test-send NEW_DIRECTORY` with the
[guest prerequisites](ARRAY_FIXTURES.md). Linux creates a compressed sparse
file, hard and symbolic links, binary attributes, ACLs and special files in a
read-only snapshot. The driver emits a stream from the unmounted virtual
disk, followed by an encoded version 2 incremental update. `btrfs receive`
applies both to a second disposable filesystem mounted `nodev`. In the
opposite direction, Linux emits a stream with `btrfs send --proto 1` and
an incremental update with `--proto 2 --compressed-data -p`. Rust imports
both into a new image on a third virtual disk.
The guest checks both destinations with `btrfs check --readonly
--check-data-csum`, remounts them read-only and compares identities, contents,
link counts, permissions, attributes and special inode types.
