//! Select a writable tree on two private member images in reverse order.
#![cfg(target_os = "windows")]

use std::{
    env,
    fs::{self, File},
    io::{self, Read},
    path::PathBuf,
    process::Command,
};

use btrfs_conformance::Result;
use btrfs_driver::{Error, OpenOptions, Transaction};
use tokio::runtime::Runtime;

mod common;

#[test]
#[ignore = "requires the two BTRFS_FIXTURES RAID1 images, NTFS and WinFsp"]
fn selected_array_writes_survive_reassembly() -> Result<()> {
    let fixtures = PathBuf::from(env::var_os("BTRFS_FIXTURES").ok_or("missing BTRFS_FIXTURES")?);
    let mut temp = tempfile::tempdir()?;
    let mut paths = Vec::new();
    for name in ["raid1-1.img", "raid1-2.img"] {
        let source = fixtures.join(name);
        let target = temp.path().join(name);
        if !source.symlink_metadata()?.is_file()
            || io::copy(
                &mut File::open(source)?.take((256 << 20) + 1),
                &mut File::create_new(&target)?,
            )? != 256 << 20
        {
            return Err("expected two regular 256 MiB member images".into());
        }
        paths.push(target);
    }
    let rt = Runtime::new()?;
    let tree = rt.block_on(async {
        let mut tx = Transaction::open_images(&paths).await?;
        let id = tx.create_subvolume(tx.base().root(), b"branch", 1000, 1000, 0o755)?;
        tx.commit().await?;
        Result::Ok(id)
    })?;
    let point = temp.path().join("mount");
    let mut command = Command::new(env!("CARGO_BIN_EXE_btrfs-winfsp"));
    command
        .arg("--write")
        .arg(&paths[1])
        .arg(&point)
        .arg(tree.to_string())
        .arg("--member")
        .arg(&paths[0]);
    temp.disable_cleanup(true);
    common::mount(command, &point, |root| {
        let file = root.join("test.bin");
        assert!(!root.join("branch").try_exists()?);
        fs::write(&file, [0xa5; 8192])?;
        assert_eq!(fs::read(file)?, [0xa5; 8192]);
        Ok(())
    })
    .map_err(|err| format!("{err}; retained {}", temp.path().display()))?;
    // Each surviving member must cover the selected root on its own. Do not
    // let the adapter discover the sibling or fall back to a writable mount.
    for (index, path) in paths.iter().enumerate() {
        let point = temp.path().join(format!("degraded-{index}"));
        let mut command = Command::new(env!("CARGO_BIN_EXE_btrfs-winfsp"));
        command
            .arg("--degraded")
            .arg(path)
            .arg(&point)
            .arg(tree.to_string());
        common::mount(command, &point, |root| {
            assert_eq!(fs::read(root.join("test.bin"))?, [0xa5; 8192]);
            assert!(File::create_new(root.join("not-writable")).is_err());
            Ok(())
        })
        .map_err(|err| format!("{err}; retained {}", temp.path().display()))?;
    }
    temp.disable_cleanup(false);
    rt.block_on(async {
        // Writable assembly verifies agreement of both data and metadata replicas.
        let tx = OpenOptions::new()
            .subvolume(tree)
            .open_transaction_images(&paths)
            .await?;
        let view = tx.base();
        let file = view.lookup(view.root(), b"test.bin").await?;
        assert_eq!(view.read_bytes(file, 0, 8193).await?[..], [0xa5; 8192]);
        tx.abort();
        let top = OpenOptions::new().open_paths(&paths).await?;
        assert_eq!(
            top.lookup(top.root(), b"test.bin").await,
            Err(Error::NotFound)
        );
        Result::Ok(())
    })
}
