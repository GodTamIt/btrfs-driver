//! Exercise the offline administrator as a separate process, without mounting.

use std::process::Command;

const ADMIN: &str = env!("CARGO_BIN_EXE_btrfs-admin");

#[test]
fn help_and_incomplete_commands_need_no_image() {
    let help = Command::new(ADMIN).arg("--help").output().unwrap();
    assert!(help.status.success());
    assert!(
        String::from_utf8(help.stdout)
            .unwrap()
            .contains("--write repair-mirrors")
    );
    for args in [
        &[][..],
        &["--write", "repair-mirrors", "--"],
        &["--write", "delete", "backup", "--", "missing.img"],
        &["--write", "snapshot", "5", "backup", "missing.img"],
    ] {
        let output = Command::new(ADMIN).args(args).output().unwrap();
        assert!(!output.status.success());
        assert!(String::from_utf8(output.stderr).unwrap().contains("Usage:"));
    }
}

#[cfg(target_os = "linux")]
mod images {
    use std::{
        fs::File,
        os::unix::fs::{FileExt, symlink},
        path::{Path, PathBuf},
        process::Command,
    };

    use btrfs_driver::{OpenOptions, SuperblockLocation, Transaction, Volume};

    use super::ADMIN;

    fn format(dir: &Path, count: usize) -> Vec<PathBuf> {
        let paths: Vec<_> = (0..count)
            .map(|index| {
                let path = dir.join(format!("member {index}.img"));
                File::create_new(&path).unwrap().set_len(256 << 20).unwrap();
                path
            })
            .collect();
        let mut mkfs = Command::new("mkfs.btrfs");
        if count > 1 {
            mkfs.args(["-d", "raid1", "-m", "raid1"]);
        }
        assert!(
            mkfs.args(["-q", "-O", "no-holes"])
                .args(&paths)
                .status()
                .unwrap()
                .success()
        );
        paths
    }

    fn admin(args: &[&str], paths: &[PathBuf], success: bool) -> String {
        let output = Command::new(ADMIN)
            .args(args)
            .arg("--")
            .args(paths)
            .output()
            .unwrap();
        assert_eq!(output.status.success(), success, "{args:?}: {output:?}");
        if !success {
            assert!(output.stdout.is_empty());
            assert!(
                String::from_utf8(output.stderr)
                    .unwrap()
                    .starts_with("btrfs-admin: ")
            );
        }
        String::from_utf8(output.stdout).unwrap()
    }

    #[tokio::test]
    async fn snapshot_and_delete_use_the_top_level_even_with_a_read_only_default() {
        let dir = tempfile::tempdir().unwrap();
        let paths = format(dir.path(), 1);
        let run = |args: &[&str]| admin(args, &paths, true);
        let created = run(&["--write", "create", "work"]);
        let tx = Transaction::open_images(&paths).await.unwrap();
        let source = tx.subvolume_id(tx.base().root(), b"work").unwrap();
        assert!(created.starts_with(&format!("subvolume {source}\n")));
        tx.abort();
        let mut tx = OpenOptions::new()
            .subvolume(source)
            .open_transaction_images(&paths)
            .await
            .unwrap();
        let uuid = tx.base().subvolume_uuid();
        let file = tx
            .create_file(tx.base().root(), b"note", 1, 2, 0o600)
            .await
            .unwrap();
        tx.write(file, 0, b"before").await.unwrap();
        tx.commit().await.unwrap();

        let copy = run(&["--write", "snapshot", &source.to_string(), "frozen π"]);
        let tx = Transaction::open_images(&paths).await.unwrap();
        let snapshot = tx
            .subvolume_id(tx.base().root(), "frozen π".as_bytes())
            .unwrap();
        assert!(copy.starts_with(&format!("snapshot {snapshot}\n")));
        tx.abort();
        let id = snapshot.to_string();
        run(&["--write", "set-default", &id]);
        let volume = Volume::open_image(&paths[0]).await.unwrap();
        assert_eq!(volume.subvolume_id(), snapshot);
        assert_eq!(volume.snapshot_source(volume.root()).unwrap(), Some(uuid));
        let file = volume.lookup(volume.root(), b"note").await.unwrap();
        assert_eq!(&volume.read_bytes(file, 0, 6).await.unwrap()[..], b"before");
        drop(volume);
        assert!(Transaction::open_images(&paths).await.is_err());
        let delete = ["--write", "delete", "frozen π", "--confirm-id", &id];
        admin(&delete, &paths, false);
        run(&["--write", "set-writable", &id]);
        Transaction::open_images(&paths).await.unwrap().abort();
        run(&["--write", "set-read-only", &id]);
        assert!(Transaction::open_images(&paths).await.is_err());
        run(&["--write", "set-default", "5"]);
        admin(
            &["--write", "delete", "work", "--confirm-id", &id],
            &paths,
            false,
        );
        assert_eq!(
            run(&["list"]),
            format!("{snapshot}\tsnapshot\t\"frozen π\"\n{source}\tsubvolume\t\"work\"\n")
        );
        run(&delete);
        assert_eq!(run(&["list"]), format!("{source}\tsubvolume\t\"work\"\n"));
        assert!(
            Command::new("btrfs")
                .args(["check", "--readonly", "--check-data-csum"])
                .arg(&paths[0])
                .output()
                .unwrap()
                .status
                .success()
        );
    }

    #[tokio::test]
    async fn only_explicit_repair_with_all_members_finishes_publication() {
        let repair = ["--write", "repair-mirrors"];
        for count in [1, 2] {
            let dir = tempfile::tempdir().unwrap();
            let mut paths = format(dir.path(), count);
            let disk = File::options()
                .read(true)
                .write(true)
                .open(paths.last().unwrap())
                .unwrap();
            let mirror = SuperblockLocation::candidates(disk.metadata().unwrap().len())
                .nth(1)
                .unwrap()
                .byte_offset();
            let read = || {
                let mut bytes = [0; SuperblockLocation::BYTE_LEN];
                disk.read_exact_at(&mut bytes, mirror).unwrap();
                bytes
            };
            let previous = read();
            paths.reverse();
            let committed = admin(
                &["--write", "snapshot", "--writable", "5", "branch"],
                &paths,
                true,
            );
            let published = read();
            assert_ne!(published, previous);
            // Publication writes the last member's secondary last, regardless of argument order.
            disk.write_all_at(&previous, mirror).unwrap();
            admin(&["repair-mirrors"], &paths, false);
            admin(&["--write", "create", "unexpected"], &paths, false);
            if count > 1 {
                admin(&repair, &paths[1..], false);
            }
            assert_eq!(read(), previous);
            let mut torn = previous;
            torn[0] ^= 1;
            disk.write_all_at(&torn, mirror).unwrap();
            admin(&repair, &paths, false);
            assert_eq!(read(), torn);
            disk.write_all_at(&previous, mirror).unwrap();
            let generation = admin(&repair, &paths, true);
            assert!(generation.starts_with("generation "));
            assert!(committed.ends_with(&generation));
            assert_eq!(read(), published);
            assert_eq!(admin(&repair, &paths, true), generation);
            let tx = Transaction::open_images(&paths).await.unwrap();
            let branch = tx.subvolume_id(tx.base().root(), b"branch").unwrap();
            assert!(tx.lookup(tx.base().root(), b"unexpected").is_err());
            tx.abort();
            OpenOptions::new()
                .subvolume(branch)
                .open_transaction_images(&paths)
                .await
                .unwrap()
                .abort();
        }
    }

    #[tokio::test]
    async fn refuses_busy_images_links_and_ambiguous_targets() {
        let dir = tempfile::tempdir().unwrap();
        let paths = format(dir.path(), 1);
        let link = dir.path().join("alias");
        symlink(&paths[0], &link).unwrap();
        let repair = ["--write", "repair-mirrors"];
        admin(&repair, &[link], false);
        let tx = Transaction::open_images(&paths).await.unwrap();
        admin(&repair, &paths, false);
        admin(&["--write", "create", "busy"], &paths, false);
        tx.abort();
        for name in ["..", "dir/child", r"dir\child", "--force"] {
            admin(&["--write", "create", name], &paths, false);
        }
        admin(&["create", "implicit"], &paths, false);
        assert!(admin(&["list"], &paths, true).is_empty());
    }
}
