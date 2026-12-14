//! Exercise native file locking and generation publication on private images.

use std::{env, fs, path::PathBuf};

use btrfs_conformance::{Result, check_images};
use btrfs_driver::{Transaction, Volume};
use futures_lite::future::block_on;

#[test]
#[ignore = "requires BTRFS_FIXTURES from btrfs-conformance generate"]
fn commit_and_reopen_a_private_image() -> Result<()> {
    let fixtures = PathBuf::from(env::var_os("BTRFS_FIXTURES").ok_or("missing BTRFS_FIXTURES")?);
    check_images(&fixtures)?;
    let tmp = tempfile::tempdir()?;
    let image = tmp.path().join("scratch.img");
    fs::copy(fixtures.join("populated.img"), &image)?;
    block_on(async {
        let mut tx = Transaction::open_image(&image).await?;
        assert!(Volume::open_image(&image).await.is_err());
        let root = tx.base().root();
        let docs = tx.base().lookup(root, b"docs").await?;
        let original = tx.base().lookup(docs, b"hello").await?;
        let new = tx.create_file(docs, b"data", 12, 34, 0o640).await?;
        tx.write(new, 8191, b"data").await?;
        tx.set_len(original, 512).await?;
        tx.write(original, 0, b"changed").await?;
        let generation = tx.commit().await?;
        let tx = Transaction::open_image(&image).await?;
        let docs = tx.base().lookup(tx.base().root(), b"docs").await?;
        let original = tx.base().lookup(docs, b"hello").await?;
        let new = tx.base().lookup(docs, b"data").await?;
        let mut bytes = [1; 8];
        assert_eq!(tx.read(new, 8189, &mut bytes).await?, 6);
        assert_eq!(&bytes[..6], b"\0\0data");
        assert_eq!(tx.base().metadata(original).await?.size, 512);
        assert_eq!(tx.read(original, 0, &mut bytes).await?, 8);
        assert_eq!(&bytes[..7], b"changed");
        assert_eq!(tx.commit().await?, generation);
        Ok::<(), btrfs_driver::WriteError>(())
    })?;
    check_images(&fixtures)
}
