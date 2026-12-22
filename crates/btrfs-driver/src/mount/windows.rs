//! Compound mount operations that replace a name or edit two kinds of metadata.

use super::{Mount, Ordering, Publication};
use crate::{
    CreateOptions, DeviceNumber, Error, InodeId, Kind, SetAttributes, Transaction, WriteError,
    XattrEdit,
};

type Result<T> = std::result::Result<T, WriteError>;

impl Mount {
    /// Publishes user attribute edits and Unix timestamps together. An explicit
    /// change time takes precedence over the attribute edits' automatic time.
    ///
    /// # Errors
    /// Rejects changes to size, owner or mode. See [`Transaction::edit_xattrs`],
    /// [`Transaction::set_attributes`] and [`Transaction::commit`].
    pub async fn set_times_and_xattrs(
        &self,
        id: InodeId,
        times: SetAttributes,
        edits: &[XattrEdit<'_>],
    ) -> Result<()> {
        if times.size.is_some()
            || times.mode.is_some()
            || times.uid.is_some()
            || times.gid.is_some()
        {
            return Err(WriteError::InvalidInput);
        }
        self.compound(0, async |tx| {
            tx.edit_xattrs(id, edits)?;
            tx.set_attributes(id, times).await
        })
        .await
    }

    /// Atomically replaces one name of `expected` with a new regular file.
    /// Other links and retained handles keep their old contents and identity.
    ///
    /// # Errors
    /// Rejects a missing, changed or non-file binding. See [`Self::create_with`].
    pub async fn replace_file(
        &self,
        parent: InodeId,
        name: &[u8],
        expected: InodeId,
        options: CreateOptions<'_>,
    ) -> Result<InodeId> {
        let _removal = self.removal().await?;
        self.compound(options.allocation_size, async |tx| {
            if tx.lookup(parent, name)? != expected || tx.metadata(expected)?.kind != Kind::File {
                return Err(Error::NotFound.into());
            }
            tx.unlink(parent, name)?;
            tx.create_with(parent, name, Kind::File, options)
        })
        .await
    }

    /// Replaces an empty directory or unallocated, singly linked empty file
    /// with a symlink. The link inherits the placeholder's owner and group.
    /// The new inode and removal of the old name publish together.
    ///
    /// # Errors
    /// Rejects a changed binding, user attributes or a nonempty placeholder.
    /// See [`Self::symlink`].
    pub async fn replace_with_symlink(
        &self,
        parent: InodeId,
        name: &[u8],
        expected: InodeId,
        target: &[u8],
    ) -> Result<InodeId> {
        let _removal = self.removal().await?;
        self.compound(0, async |tx| {
            let meta = remove_placeholder(tx, parent, name, expected, None)?;
            tx.symlink(parent, name, target, meta.uid, meta.gid)
        })
        .await
    }

    /// Replaces an empty regular file with an inert special inode in one
    /// publication. `mode` supplies the file type as for [`Self::mknod`];
    /// permissions and ownership come from the placeholder. `consume` may
    /// identify one staging attribute to consume if its value still matches.
    ///
    /// # Errors
    /// See [`Self::replace_with_symlink`] and [`Self::mknod`].
    pub async fn replace_with_special(
        &self,
        parent: InodeId,
        name: &[u8],
        expected: InodeId,
        mode: u32,
        device: Option<DeviceNumber>,
        consume: Option<(&[u8], &[u8])>,
    ) -> Result<InodeId> {
        let _removal = self.removal().await?;
        self.compound(0, async |tx| {
            if mode & !0o170000 != 0 || tx.metadata(expected)?.kind != Kind::File {
                return Err(WriteError::InvalidInput);
            }
            let meta = remove_placeholder(tx, parent, name, expected, consume)?;
            tx.mknod(
                parent,
                name,
                meta.uid,
                meta.gid,
                mode | (meta.mode & 0o777),
                device,
            )
        })
        .await
    }

    /// A second staging operation may fail after the first edited the catalog.
    /// Isolate the batch from acknowledged writes and discard a dirty editor on
    /// failure. Cancellation while it is detached must fence the mount.
    async fn compound<T>(
        &self,
        bytes: u64,
        stage: impl AsyncFnOnce(&mut Transaction) -> Result<T>,
    ) -> Result<T> {
        let writer = self.writer.as_ref().ok_or(WriteError::Unsupported)?;
        let mut state = writer.transaction.write().await;
        let defer = self.admit(writer, &mut state, bytes).await?;
        if writer.pending.load(Ordering::Relaxed) {
            self.publish(writer, &mut state).await?;
        }
        let mut tx = state.take().ok_or(WriteError::Indeterminate)?;
        let mut guard = Publication {
            fenced: &self.fenced,
            installed: false,
        };
        let result = stage(&mut tx).await;
        if result.is_err() && tx.is_dirty() {
            // Reassemble the already published generation, with no speculative
            // blocks or successor catalog from the abandoned editor.
            let committed = crate::transaction::Published {
                generation: tx.generation(),
                stats: None,
                handoff: Default::default(),
                unsettled: false,
            };
            let previous = tx.mounted_view();
            let history = std::mem::take(tx.handle_history());
            let leases = tx.leases();
            drop(tx);
            let mut next = Box::pin(committed.handoff.install(
                writer.options.clone(),
                leases,
                &previous,
                history,
            ))
            .await
            .map_err(|_| WriteError::Indeterminate)?;
            if next.generation() != committed.generation {
                return Err(WriteError::Indeterminate);
            }
            next.expect_backups();
            tx = Box::new(next);
        }
        *state = Some(tx);
        guard.installed = true;
        if result.is_ok() {
            self.settle(writer, &mut state, defer).await?;
        }
        result
    }
}

fn remove_placeholder(
    tx: &mut Transaction,
    parent: InodeId,
    name: &[u8],
    expected: InodeId,
    consume: Option<(&[u8], &[u8])>,
) -> Result<crate::Metadata> {
    if tx.lookup(parent, name)? != expected {
        return Err(Error::NotFound.into());
    }
    let meta = tx.metadata(expected)?;
    let attrs = tx.mounted_xattrs(expected, crate::namespace::Attributes::User)?;
    if meta.nlink != 1
        || attrs.len() != usize::from(consume.is_some())
        || consume.is_some_and(|(key, value)| attrs.get(key).map(Vec::as_slice) != Some(value))
    {
        return Err(WriteError::InvalidInput);
    }
    match meta.kind {
        Kind::Directory => tx.remove_dir(parent, name)?,
        Kind::File if meta.size == 0 && meta.allocated == 0 => tx.unlink(parent, name)?,
        _ => return Err(WriteError::InvalidInput),
    }
    Ok(meta)
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use std::{fs::File, process::Command};

    use super::*;
    use crate::{Special, Timestamp, Volume, WritePosition};

    #[tokio::test]
    async fn failed_compound_edits_never_leak_into_the_next_publication() {
        let scratch = tempfile::tempdir().unwrap();
        let image = scratch.path().join("compound.img");
        File::create_new(&image)
            .unwrap()
            .set_len(256 << 20)
            .unwrap();
        assert!(
            Command::new("mkfs.btrfs")
                .arg("-q")
                .arg(&image)
                .status()
                .unwrap()
                .success()
        );
        let mount = Mount::open_path(&image).await.unwrap();
        let root = mount.root();
        let file = mount.create_file(root, b"file", 1, 2, 0o600).await.unwrap();
        mount.retain_file(file).await.unwrap();
        assert!(
            mount
                .replace_with_symlink(root, b"file", file, b"")
                .await
                .is_err()
        );
        let edit = XattrEdit {
            name: b"user.test",
            value: Some(b"x"),
        };
        let mut times = SetAttributes {
            created: Some(Timestamp::default()),
            ..Default::default()
        };
        assert!(
            mount
                .set_times_and_xattrs(file, times, &[edit])
                .await
                .is_err()
        );
        mount
            .write(file, WritePosition::Offset(0), b"old")
            .await
            .unwrap();
        assert_eq!(mount.lookup(root, b"file").await.unwrap(), file);
        assert_eq!(mount.get_xattr(file, edit.name).await.unwrap(), None);
        assert!(
            mount
                .replace_with_symlink(root, b"file", file, b"target")
                .await
                .is_err()
        );
        let new = mount
            .replace_file(root, b"file", file, CreateOptions::new(3, 4, 0o640))
            .await
            .unwrap();
        assert_ne!(new, file);
        assert_eq!(mount.metadata(file).await.unwrap().nlink, 0);
        assert!(
            mount
                .replace_with_symlink(root, b"file", new, b"")
                .await
                .is_err()
        );
        assert_eq!(mount.metadata(file).await.unwrap().size, 3);
        mount.release_file(file).await.unwrap();
        let link = mount
            .replace_with_symlink(root, b"file", new, b"target")
            .await
            .unwrap();
        assert_eq!(mount.read_link(link).await.unwrap(), b"target");
        let dir = mount.create_dir(root, b"dir", 1, 2, 0o700).await.unwrap();
        let changed = Timestamp {
            seconds: 47,
            nanos: 100,
        };
        times = SetAttributes {
            changed: Some(changed),
            ..Default::default()
        };
        mount
            .set_times_and_xattrs(dir, times, &[edit])
            .await
            .unwrap();
        let fifo = mount.create_file(root, b"pipe", 1, 2, 0o600).await.unwrap();
        mount
            .replace_with_special(root, b"pipe", fifo, 0o010000, None, None)
            .await
            .unwrap();
        let placeholder = mount
            .create_file(root, b"device", 3, 4, 0o620)
            .await
            .unwrap();
        mount.edit_xattrs(placeholder, &[edit]).await.unwrap();
        mount.retain_file(placeholder).await.unwrap();
        let device = DeviceNumber {
            major: 2,
            minor: 999,
        };
        assert!(
            mount
                .replace_with_special(
                    root,
                    b"device",
                    placeholder,
                    0o020000,
                    Some(device),
                    Some((edit.name, b"mismatch"))
                )
                .await
                .is_err()
        );
        let special = mount
            .replace_with_special(
                root,
                b"device",
                placeholder,
                0o020000,
                Some(device),
                Some((edit.name, b"x")),
            )
            .await
            .unwrap();
        mount.release_file(placeholder).await.unwrap();
        assert_eq!(mount.get_xattr(special, edit.name).await.unwrap(), None);
        let subdir = mount.create_dir(root, b"empty", 3, 4, 0o700).await.unwrap();
        mount
            .replace_with_symlink(root, b"empty", subdir, b"dir")
            .await
            .unwrap();
        drop(mount);
        let volume = Volume::open_image(image).await.unwrap();
        let special = volume.lookup(volume.root(), b"device").await.unwrap();
        let meta = volume.metadata(special).await.unwrap();
        assert_eq!((meta.device, meta.mode & 0o777), (Some(device), 0o620));
        let subdir = volume.lookup(volume.root(), b"empty").await.unwrap();
        assert_eq!(volume.read_link(subdir).await.unwrap(), b"dir");
        let dir = volume.lookup(volume.root(), b"dir").await.unwrap();
        assert_eq!(volume.metadata(dir).await.unwrap().changed, changed);
        assert_eq!(
            volume.get_xattr(dir, edit.name).await.unwrap().as_deref(),
            edit.value
        );
        let pipe = volume.lookup(volume.root(), b"pipe").await.unwrap();
        assert_eq!(
            volume.metadata(pipe).await.unwrap().kind,
            Kind::Special(Special::Fifo)
        );
    }
}
