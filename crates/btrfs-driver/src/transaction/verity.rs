//! Offline fs-verity enablement. The descriptor, tree, inode and feature bit
//! enter the same copy-on-write publication as the rest of the transaction.

use btrfs_diskformat::{CompatRoFlags, InodeFlags, InodeItem, KeyType, SuperBlock};
use zerocopy::TryFromBytes;

use super::{Catalog, Result, Transaction, WriteError, now, trees::Records};
use crate::{
    Error, FileFlags, InodeId, VerityAlgorithm, VerityDigest,
    verity::{Builder, Descriptor, Fragments},
};

/// Advertises the first protected inode. The feature is never cleared.
pub(super) fn set_feature(primary: &mut [u8]) -> Result<()> {
    let sb = SuperBlock::try_mut_from_bytes(primary).map_err(|_| Error::Corrupt)?;
    sb.compat_ro_flags = (sb.compat_ro_flags.get() | CompatRoFlags::VERITY.bits()).into();
    Ok(())
}

impl Catalog {
    /// An interrupted enable can add the feature bit only if a checked
    /// descriptor survived in one of the new generation's filesystem trees.
    pub(super) fn has_verity(&self) -> bool {
        std::iter::once(&self.files)
            .chain(self.subvolumes.others.values().map(|branch| &branch.files))
            .any(|files| files.keys().any(|key| key.1 == KeyType::VerityDesc as u8))
    }

    /// Loads the descriptor for a read from the editor's current inode map.
    pub(super) fn verity_descriptor(
        files: &Records,
        number: u64,
        size: u64,
        sector: u64,
    ) -> Result<Descriptor> {
        let key = |offset| (number, KeyType::VerityDesc as u8, offset);
        let mut fragments = Fragments::default();
        for (&(_, _, at), bytes) in files.range(key(0)..=key(u64::MAX)) {
            fragments.push(at, bytes)?;
        }
        Ok(fragments.finish(size, sector)?)
    }

    /// Check layout before preserving the records. Payload authentication is
    /// demand-driven, just as on a read-only volume.
    pub(super) fn check_verity(
        files: &Records,
        number: u64,
        inode: &InodeItem,
        sb: &SuperBlock,
    ) -> Result<()> {
        if sb.compat_ro_flags.get() & CompatRoFlags::VERITY.bits() == 0
            || inode.mode.get() & 0o170000 != 0o100000
        {
            return Err(Error::Corrupt.into());
        }
        if inode.flags.get() & InodeFlags::NO_DATA_SUM.bits() != 0 {
            return Err(WriteError::Unsupported);
        }
        let descriptor =
            Self::verity_descriptor(files, number, inode.size.get(), sb.sectorsize.get().into())?;
        let key = |offset| (number, KeyType::VerityMerkle as u8, offset);
        descriptor.validate_tree(
            files
                .range(key(0)..=key(u64::MAX))
                .map(|(key, bytes)| (key.2, bytes.as_slice())),
        )?;
        Ok(())
    }
}

impl Transaction {
    /// Stages unsigned fs-verity protection and returns the file measurement.
    /// `block_size` is a power of two in bytes from 1024 through the filesystem
    /// sector size. Use 4096 for interoperability with 4 KiB page systems.
    /// `salt` is at most 32 bytes. All hard links share the protection.
    ///
    /// Commit pending data edits to this file first. After enabling, the
    /// editor rejects changes to this inode, including flag and link changes.
    /// An error or cancellation leaves the transaction unchanged.
    ///
    /// # Errors
    /// Rejects non-files, protected or unchecksummed inodes, pending data edits,
    /// invalid parameters and Merkle trees larger than the staging budget.
    /// A data or replica verification failure aborts construction.
    ///
    /// # Examples
    /// ```no_run
    /// # futures_lite::future::block_on(async {
    /// use btrfs_driver::{Transaction, VerityAlgorithm, Volume};
    /// let mut tx = Transaction::open_image("scratch.img").await?;
    /// let id = tx.lookup(tx.base().root(), b"manifest")?;
    /// let digest = tx.enable_verity(id, VerityAlgorithm::Sha256, 4096, &[]).await?;
    /// tx.commit().await?;
    /// let volume = Volume::open_image("scratch.img").await?;
    /// let id = volume.lookup(volume.root(), b"manifest").await?;
    /// assert_eq!(volume.measure_verity(id).await?, Some(digest));
    /// # Ok::<(), btrfs_driver::WriteError>(())
    /// # }).unwrap();
    /// ```
    pub async fn enable_verity(
        &mut self,
        id: InodeId,
        algorithm: VerityAlgorithm,
        block_size: u32,
        salt: &[u8],
    ) -> Result<VerityDigest> {
        let number = self.number(id)?;
        let meta = self.writable_file(id)?;
        if self.edits.contains_key(&number) || meta.nlink == 0 {
            return Err(WriteError::Unsupported);
        }
        let mut builder = Builder::new(
            algorithm,
            meta.size,
            block_size,
            self.base.data.store.sector,
            salt,
            self.staging,
        )?;
        let block = block_size as usize;
        let mut buffer = vec![0; (meta.size.min(128 << 10) as usize).next_multiple_of(block)];
        let mut at = 0;
        while at < meta.size {
            let len = self.read(id, at, &mut buffer).await?;
            if len == 0 {
                return Err(Error::Corrupt.into());
            }
            let end = len.next_multiple_of(block);
            buffer[len..end].fill(0);
            for bytes in buffer[..end].chunks_exact(block) {
                builder.push(bytes)?;
            }
            at += len as u64;
            futures_lite::future::yield_now().await;
        }
        let (descriptor, tree) = builder.finish()?;
        let digest = descriptor.measure();
        let mut inode = self.catalog.changed(number, now()?)?;
        inode.flags = (inode.flags.get() | FileFlags::VERITY.bits()).into();
        // Keep individual items small enough for 4 KiB leaves and never
        // straddle a hash block, including when the block is only 1 KiB.
        let part = block.min(2048);
        self.check_items(2 + tree.len() / part)?;
        set_feature(&mut self.catalog.primary)?;
        self.catalog.save(number, inode);
        for (i, bytes) in descriptor.records().into_iter().enumerate() {
            self.catalog
                .files
                .insert((number, KeyType::VerityDesc as u8, i as u64), bytes);
        }
        for (i, bytes) in tree.chunks_exact(part).enumerate() {
            self.catalog.files.insert(
                (number, KeyType::VerityMerkle as u8, (i * part) as u64),
                bytes.to_vec(),
            );
        }
        Ok(digest)
    }
}
