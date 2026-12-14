# Offline image transactions

Use `Transaction::open_image` only on a disposable, unmounted, regular file.
It **changes that file in place**. Keep a separate original. Never supply a live
filesystem, disk, partition, or image containing valuable data. The editor is
not a repair tool. Keep all other programs off the image until the operation
finishes. Unix file locks are advisory.

`Volume`, `ReadDevice`, FSKit, WinFsp and FUSE remain read-only. The editor
operates with the authority of the process that owns the image. It does not
apply a mount's Unix credential or translate host security descriptors.

## Edit a file

Create an isolated fixture on Linux:

```sh
scratch=$(mktemp -d /tmp/btrfs-edit.XXXX)
truncate -s 256M "$scratch/scratch.img"
mkfs.btrfs -m dup -d single "$scratch/scratch.img"
```

Pass the image path to this function:

```rust
use std::path::Path;
use btrfs_driver::{Transaction, WriteError};

async fn edit(path: &Path) -> Result<u64, WriteError> {
    let mut tx = Transaction::open_image(path).await?;
    let root = tx.base().root();
    let id = tx.create_file(root, b"example", 1000, 100, 0o640).await?;
    tx.write(id, 0, b"abc").await?;
    tx.set_len(id, 2).await?;
    tx.write(id, 4, b"d").await?;
    let mut bytes = [0; 5];
    assert_eq!(tx.read(id, 0, &mut bytes).await?, 5);
    assert_eq!(&bytes, b"ab\0\0d");
    tx.commit().await
}
```

For an existing file, obtain the handle with `tx.base().lookup(root, name)`.
`base()` always observes the original generation. `tx.read` sees staged data,
including changes made through another hard link. Use the returned handle to
edit a new file; it is not in the base directory. A write beyond EOF fills
the gap with zeros. Truncation discards the removed bytes even if the file is
extended again. The writer stores short files inline and larger files as
whole, uncompressed, checksummed extents. It does not preserve sparse layout.

Call `tx.abort()` or drop the uncommitted transaction to discard all edits.
A failed staging operation does not discard earlier successful operations.
To require a whole batch to succeed, propagate each staging error before
calling `commit`. Reopen the image after commit and obtain new handles.

## Eligibility and limits

- Supply one regular file exactly the size of the formatted member, with at
  least two matching valid superblocks. A pending log prevents opening.
- Use a clean top-level filesystem without snapshots, additional subvolumes,
  shared data extents, quotas or relocation in progress. Require skinny
  metadata, an extent-based valid free space tree and SINGLE or DUP chunks.
  The block group index can be separate or part of the extent tree.
- Filesystem and checksum trees can have one internal level and at most 256
  blocks each. The other trees must fit one leaf each. The editor admits at
  most 65,536 items per tree and 65,536 checksummed sectors. These limits also
  apply to the new generation.
- Stage at most 8 MiB of file contents per transaction. Budget for the entire
  resulting file, not just the modified bytes. Each new regular data extent
  needs one contiguous free run. Copy-on-write also requires room for new
  metadata before any old space is released.
- Create regular files in existing directories. Supply numeric UID, GID and
  permission bits explicitly. Protected files, set-ID files, default ACL
  inheritance and directory hash collisions are not writable. Existing user
  attributes and access ACLs are preserved. The editor does not change links,
  security metadata, directory structure or subvolume roots by name.

## Publication and failures

The editor validates both directions of the chunk/device map and compares the
referenced extents with allocation and free-space indexes. It builds the entire
commit plan before writing. New data and tree blocks go to free space, including
both physical copies of DUP allocations. A flush precedes the first superblock
write. The primary and each mirror receive separate writes and flushes. A
successful result returns the published generation. An empty commit returns
the original generation without writing.

| Outcome | What the caller can rely on |
| --- | --- |
| Abort or planning failure | No bytes have changed. |
| `WriteError::Io` | Free space can contain new bytes. The old roots still refer to the committed data. |
| `WriteError::Indeterminate` or a cancelled commit | The new generation may be visible. A submitted worker can still hold the lock. Do not retry blindly. |

After an uncertain result, wait for the exclusive lock to be released, then
inspect a copy read-only. The reader can recover a generation from a valid
mirror. The writer refuses divergent mirrors. A returned flush depends on the
host filesystem and storage honoring the durability request.

## Verification

Run `cargo test -p btrfs-driver --test transaction` on Linux with `btrfs-progs`.
The tests check independent `btrfs check --readonly --check-data-csum` and
`btrfs restore` results, aborts, multi-leaf trees, lock exclusion and repeated
commits. The library tests inject failed writes and flushes, including torn
superblocks. These simulations do not establish hardware power-loss safety.

Use [the native image check](VALIDATION.md#validate-an-offline-commit) for the
host file backend. Use [the Linux transaction oracle](FUZZING.md#transaction-oracle)
to replay a seed on two independently formatted filesystems, check every batch
and mount the resulting driver image with Linux Btrfs.
