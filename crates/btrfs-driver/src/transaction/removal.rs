//! Remove a member in separate commits: empty it, then drop its record. Each
//! step leaves a complete array, so an interruption never strands a stripe.

use std::{collections::BTreeMap, io, path::Path};

use btrfs_diskformat::{
    AllocationType, KeyType, ReplicationPolicy, SuperBlock,
    constants::{DEV_ITEMS_OBJECTID, DEV_STATS_OBJECTID, FS_TREE_OBJECTID},
};
use zerocopy::TryFromBytes;

use super::{GroupKind, Profile, Result, Transaction, WriteError, growth::Index, trees::key};
use crate::{
    Error, OpenOptions, ReadDevice, SuperblockLocation,
    device::{ExclusiveDevice, PublicationTarget},
    members::DeviceId,
    storage::{Logical, Physical},
    tree::{ChunkChange, Store},
};

impl Index {
    /// Recovery repeats this from the old set, so derive nothing from the
    /// new one except which empty member it no longer names.
    pub(super) fn without_member(
        &self,
        store: &Store,
        sb: &mut SuperBlock,
        id: DeviceId,
    ) -> Result<Self> {
        let members = &store.storage.members;
        let size = members.item(id)?.total_bytes.get();
        sb.total_bytes = sb
            .total_bytes
            .get()
            .checked_sub(size)
            .ok_or(Error::Corrupt)?
            .into();
        sb.num_devices = (members.len() as u64 - 1).into();
        let mut chunks = self.chunks.clone();
        chunks
            .remove(&(DEV_ITEMS_OBJECTID, KeyType::DevItem as u8, id.0))
            .ok_or(Error::Corrupt)?;
        let mut devices = self.devices.clone();
        devices.remove(&(DEV_STATS_OBJECTID, KeyType::PersistentItem as u8, id.0));
        let next = store.remapped_members(
            sb,
            members.without(id)?,
            ChunkChange::Restripe,
            chunks
                .iter()
                .map(|(&order, bytes)| (key(order), bytes.as_slice())),
        )?;
        Ok(Self {
            chunks,
            devices,
            blocks: self.blocks.clone(),
            replacement: Some(Box::new(next)),
            relocation: Some(Vec::new()),
        })
    }
}

/// Stop a dropped member from being assembled again as a stale array.
pub(super) fn forget(
    target: &mut dyn PublicationTarget,
    id: DeviceId,
    size: u64,
) -> io::Result<()> {
    for location in SuperblockLocation::candidates(size) {
        let at = Physical {
            device: id,
            offset: location.byte_offset(),
        };
        target.write(at, &[0; SuperblockLocation::BYTE_LEN])?;
    }
    target.flush(id)
}

impl Transaction {
    /// Groups on `id` that already use every member. No single lane can move,
    /// so the group needs a narrower layout. Reject the whole removal before
    /// the first commit if any profile can't lose a member.
    fn full_width(&self, id: DeviceId) -> Result<Vec<(Logical, GroupKind, Profile)>> {
        let storage = &self.base.data.store.storage;
        let mut groups = Vec::new();
        for (start, len, flags) in storage.groups() {
            let (stripes, _) = storage.stripes(start)?;
            if flags & ReplicationPolicy::DUP.bits() != 0
                || stripes.len() < storage.members.len()
                || !stripes.iter().any(|stripe| stripe.device == id)
            {
                continue;
            }
            let profile = Profile::from_flags(flags)?;
            profile.layout(len, storage.members.len() - 1)?;
            let class = flags & AllocationType::all().bits();
            let kind = [
                GroupKind::Data,
                GroupKind::Metadata,
                GroupKind::System,
                GroupKind::Mixed,
            ]
            .into_iter()
            .find(|&kind| kind as u64 == class)
            .ok_or(Error::Corrupt)?;
            groups.push((len, start, kind, profile));
        }
        // Each commit frees the old stripes for the next group. Place the
        // largest while the original gaps are still whole.
        groups.sort_by_key(|&(len, ..)| std::cmp::Reverse(len));
        Ok(groups
            .into_iter()
            .map(|(_, start, kind, profile)| (start, kind, profile))
            .collect())
    }
}

impl OpenOptions {
    /// Removes one member from a complete set of images and returns the last
    /// committed generation.
    ///
    /// Supply every image, including the one to remove. `device` is the
    /// on-disk ID, not the path position. Its stripes move to unused space on
    /// the other members. Groups that span the whole array become one device
    /// narrower, and their live bytes must fit the
    /// [staging budget](Self::staging_bytes). Afterwards the driver clears the
    /// superblocks on the removed image and leaves its other bytes in place.
    ///
    /// Each step commits separately. If a later one fails, the array stays
    /// complete with some groups already moved, and you can retry.
    ///
    /// # Examples
    /// ```no_run
    /// # async fn shrink_set() -> Result<(), btrfs_driver::WriteError> {
    /// btrfs_driver::OpenOptions::new()
    ///     .staging_bytes(64 << 20)?
    ///     .remove_device_images(["copy-a.img", "copy-b.img", "copy-c.img"], 3)
    ///     .await?;
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    /// Returns [`WriteError::Unsupported`] before any change if a profile needs
    /// every member, such as RAID1 on two devices. [Convert](Self::balance_group_images)
    /// those groups first. Returns [`WriteError::NoSpace`] if the remaining
    /// members lack aligned space or a group exceeds the budget. After
    /// [`WriteError::Indeterminate`] the array may already omit the member.
    pub async fn remove_device_images(
        self,
        paths: impl IntoIterator<Item = impl AsRef<Path>>,
        device: u64,
    ) -> Result<u64> {
        if self.restricted() {
            return Err(WriteError::InvalidInput);
        }
        let id = DeviceId(device);
        let options = self.subvolume(FS_TREE_OBJECTID);
        let mut tx = options.clone().open_transaction_images(paths).await?;
        let mut leases = tx.leases();
        let removed = leases.get(&id).ok_or(Error::NotFound)?.clone();
        if leases.len() < 2 {
            return Err(WriteError::Unsupported);
        }
        let reopen = async |leases: &BTreeMap<_, ExclusiveDevice>| {
            Self::reopen_images(options.clone(), leases).await
        };
        for (start, kind, profile) in tx.full_width(id)? {
            tx.restripe_group(start, kind, profile, Some(id)).await?;
            tx = reopen(&leases).await?;
        }
        tx.catalog.check_physical_edit()?;
        let store = &tx.base.data.store;
        if store.storage.members.item(id)?.bytes_used.get() != 0 {
            let sb = SuperBlock::try_mut_from_bytes(&mut tx.catalog.primary)
                .map_err(|_| Error::Corrupt)?;
            let copies = tx.catalog.physical.evacuate(store, sb, id)?;
            tx.catalog.dirty = true;
            tx.commit_with(Default::default(), false, copies).await?;
            tx = reopen(&leases).await?;
        }
        let store = &tx.base.data.store;
        let sb =
            SuperBlock::try_mut_from_bytes(&mut tx.catalog.primary).map_err(|_| Error::Corrupt)?;
        tx.catalog.physical = tx.catalog.physical.without_member(store, sb, id)?;
        tx.catalog.dirty = true;
        tx.devices.remove(&id);
        leases.remove(&id);
        let generation = tx.commit().await?;
        let size = removed.len_bytes();
        ExclusiveDevice::publish(BTreeMap::from([(id, removed)]), move |target| {
            forget(target, id, size)
        })
        .await
        .map_err(|_| WriteError::Indeterminate)?
        .map_err(|_| WriteError::Indeterminate)?;
        if reopen(&leases).await?.generation() != generation {
            return Err(Error::Corrupt.into());
        }
        Ok(generation)
    }

    /// Continue on the same leases after a commit, without repeating the
    /// full data scan that admitted the array.
    async fn reopen_images(
        options: Self,
        leases: &BTreeMap<DeviceId, ExclusiveDevice>,
    ) -> Result<Transaction> {
        Box::pin(Transaction::reopen(
            options,
            leases.values().cloned().collect(),
            None,
        ))
        .await
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use std::{fs::File, os::unix::fs::FileExt, path::PathBuf, process::Command};

    use super::*;
    use crate::Volume;

    const LEN: usize = SuperblockLocation::BYTE_LEN;

    fn headers(paths: &[PathBuf]) -> Vec<[Vec<u8>; 2]> {
        paths
            .iter()
            .map(|path| {
                let file = File::open(path).unwrap();
                [0, 1].map(|copy| {
                    let at = SuperblockLocation::candidates(256 << 20).nth(copy).unwrap();
                    let mut bytes = vec![0; LEN];
                    file.read_exact_at(&mut bytes, at.byte_offset()).unwrap();
                    bytes
                })
            })
            .collect()
    }

    /// The public operation commits several times. Stop after one step and
    /// check that repair reproduces it from every published prefix.
    async fn interrupt(data: &str, metadata: &str, count: usize, narrow: bool) {
        let dir = tempfile::tempdir().unwrap();
        let paths: Vec<_> = (0..count)
            .map(|i| {
                let path = dir.path().join(i.to_string());
                File::create_new(&path).unwrap().set_len(256 << 20).unwrap();
                path
            })
            .collect();
        let status = Command::new("mkfs.btrfs")
            .args(["-q", "-d", data, "-m", metadata])
            .args(&paths)
            .output()
            .unwrap()
            .status;
        assert!(status.success());
        let open = async || {
            OpenOptions::new()
                .subvolume(FS_TREE_OBJECTID)
                .open_transaction_images(&paths)
                .await
                .unwrap()
        };
        let mut tx = open().await;
        let root = tx.base().root();
        let file = tx.create_file(root, b"live", 1, 2, 0o600).await.unwrap();
        tx.write(file, 0, &[0x5a; 200_000]).await.unwrap();
        tx.commit().await.unwrap();
        let before = headers(&paths);
        let mut tx = open().await;
        let id = DeviceId(2);
        let groups = tx.full_width(id).unwrap();
        assert_eq!(groups.is_empty(), !narrow);
        if let Some(&(start, kind, profile)) = groups.first() {
            tx.restripe_group(start, kind, profile, Some(id))
                .await
                .unwrap();
        } else {
            let store = &tx.base.data.store;
            let sb = SuperBlock::try_mut_from_bytes(&mut tx.catalog.primary).unwrap();
            let copies = tx.catalog.physical.evacuate(store, sb, id).unwrap();
            assert!(!copies.is_empty());
            tx.catalog.dirty = true;
            tx.commit_with(Default::default(), false, copies)
                .await
                .unwrap();
        }
        let after = headers(&paths);
        let order: Vec<_> = [0, 1]
            .into_iter()
            .flat_map(|copy| (0..count).map(move |member| (copy, member)))
            .collect();
        for published in 1..order.len() {
            for &(copy, member) in &order[published..] {
                let at = SuperblockLocation::candidates(256 << 20).nth(copy).unwrap();
                File::options()
                    .write(true)
                    .open(&paths[member])
                    .unwrap()
                    .write_all_at(&before[member][copy], at.byte_offset())
                    .unwrap();
            }
            Transaction::repair_images(&paths)
                .await
                .unwrap_or_else(|error| panic!("{data}/{metadata} {published}: {error:?}"));
            assert!(headers(&paths) == after, "{data}/{metadata} {published}");
        }
        assert!(Volume::scrub_paths(&paths).await.unwrap().is_clean());
        let tx = open().await;
        let emptied = tx.base.data.store.storage.members.item(id).unwrap();
        assert_eq!(emptied.bytes_used.get() == 0, !narrow);
    }

    #[tokio::test]
    async fn interrupted_evacuation_replays_the_same_destinations() {
        interrupt("single", "raid1", 3, false).await;
        interrupt("single", "dup", 2, false).await;
    }

    #[tokio::test]
    async fn interrupted_narrowing_replays_without_the_departing_member() {
        interrupt("raid0", "raid1", 3, true).await;
        interrupt("raid5", "raid5", 4, true).await;
    }
}
