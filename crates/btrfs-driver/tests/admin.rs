//! Exercise the offline administrator as a separate process, without mounting.

use std::process::Command;

const ADMIN: &str = env!("CARGO_BIN_EXE_btrfs-admin");

#[test]
fn help_and_incomplete_commands_need_no_image() {
    let help = Command::new(ADMIN).arg("--help").output().unwrap();
    assert!(help.status.success());
    let help = String::from_utf8(help.stdout).unwrap();
    for command in [
        "check",
        "scrub",
        "--write repair-data",
        "--write repair-mirrors",
    ] {
        assert!(help.contains(command));
    }
    for args in [
        &[][..],
        &["--write", "repair-mirrors", "--"],
        &["repair-data", "--", "missing.img"],
        &["--write", "scrub", "--", "missing.img"],
        &["check", "--write", "--", "missing.img"],
        &["--write", "delete", "backup", "--", "missing.img"],
        &["--write", "snapshot", "5", "backup", "missing.img"],
    ] {
        let output = Command::new(ADMIN).args(args).output().unwrap();
        assert!(!output.status.success());
        assert!(String::from_utf8(output.stderr).unwrap().contains("Usage:"));
    }
}

#[test]
#[ignore = "requires BTRFS_FIXTURES pointing to the disposable compatibility images"]
fn restore_a_snapshot_file_to_another_branch() {
    use btrfs_driver::{OpenOptions, Transaction, Volume};
    let dir = tempfile::tempdir().unwrap();
    let fixture = std::path::PathBuf::from(std::env::var_os("BTRFS_FIXTURES").unwrap());
    let image = dir.path().join("private.img");
    std::fs::copy(fixture.join("populated.img"), &image).unwrap();
    let run = |args: &[&str], ok: bool| {
        let result = Command::new(ADMIN)
            .args(args)
            .arg("--")
            .arg(&image)
            .output()
            .unwrap();
        assert_eq!(result.status.success(), ok, "{args:?}: {result:?}");
        String::from_utf8(result.stdout).unwrap()
    };
    let number = |output: String| output.split_whitespace().nth(1).unwrap().to_owned();
    futures_lite::future::block_on(async {
        let mut tx = Transaction::open_image(&image).await.unwrap();
        let root = tx.base().root();
        let data = vec![0x2a; 256 << 10];
        let original = tx
            .create_file(root, b"original", 10, 20, 0o600)
            .await
            .unwrap();
        tx.write(original, 0, &data).await.unwrap();
        tx.commit().await.unwrap();
        let branch = number(run(&["--write", "create", "work"], true));
        let selected = OpenOptions::new().subvolume(branch.parse().unwrap());
        let mut tx = selected.clone().open_transaction(&image).await.unwrap();
        let docs = tx.create_dir(root, b"docs", 1, 2, 0o755).unwrap();
        let existing = tx
            .create_file(docs, b"existing", 1, 2, 0o600)
            .await
            .unwrap();
        tx.write(existing, 0, &data).await.unwrap();
        tx.commit().await.unwrap();
        let snapshot = number(run(
            &[
                "--root",
                &branch,
                "--write",
                "snapshot",
                "5",
                "docs/archive",
            ],
            true,
        ));
        let edit =
            |args: &[&str], ok| run(&[&["--root", &branch, "--write"][..], args].concat(), ok);
        assert!(run(&["list", "--recursive"], true).contains("\"work/docs/archive\""));
        edit(
            &["move", "docs/archive", "frozen", "--confirm-id", "5"],
            false,
        );
        edit(
            &["move", "docs/archive", "frozen", "--confirm-id", &snapshot],
            true,
        );
        assert!(run(&["--root", &branch, "list"], true).contains("\"frozen\""));
        for (source, target) in [
            ("../original", "docs/escape"),
            ("missing", "docs/missing"),
            ("original", "docs/existing"),
            ("original", "/absolute"),
        ] {
            edit(&["clone", &snapshot, source, target], false);
        }
        edit(&["clone", &snapshot, "original", "docs/copy"], true);
        edit(&["dedup", "docs/copy", "docs/existing"], true);
        edit(&["delete", "frozen", "--confirm-id", &snapshot], true);
        let mut tx = selected.clone().open_transaction(&image).await.unwrap();
        let docs = tx.lookup(root, b"docs").unwrap();
        assert_eq!(tx.entries(docs).unwrap().len(), 2);
        let copy = tx.lookup(docs, b"copy").unwrap();
        tx.write(copy, 0, b"edit").await.unwrap();
        tx.commit().await.unwrap();
        edit(&["dedup", "docs/copy", "docs/existing"], false);
        let discard = run(&["--write", "discard"], true);
        assert!(
            discard
                .split_whitespace()
                .last()
                .unwrap()
                .parse::<u64>()
                .unwrap()
                > 0
        );
        let view = selected.open_image(&image).await.unwrap();
        let docs = view.lookup(root, b"docs").await.unwrap();
        let copy = view.lookup(docs, b"copy").await.unwrap();
        let existing = view.lookup(docs, b"existing").await.unwrap();
        assert_eq!(&view.read_bytes(copy, 0, 4).await.unwrap()[..], b"edit");
        assert_eq!(
            &view.read_bytes(existing, 0, data.len()).await.unwrap()[..],
            data
        );
        drop(view);
        assert!(Volume::scrub_paths([&image]).await.unwrap().is_clean());
    });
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

    fn format(dir: &Path, count: usize, data: &str) -> Vec<PathBuf> {
        let paths: Vec<_> = (0..count)
            .map(|index| {
                let path = dir.join(format!("member {index}.img"));
                File::create_new(&path).unwrap().set_len(256 << 20).unwrap();
                path
            })
            .collect();
        let mut mkfs = Command::new("mkfs.btrfs");
        mkfs.args(["-s", "4096", "-d", data]);
        if count > 1 {
            mkfs.args(["-m", "raid1"]);
        }
        let output = mkfs
            .args(["-q", "-O", "no-holes"])
            .args(&paths)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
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
            let error = String::from_utf8(output.stderr).unwrap();
            assert!(error.starts_with("btrfs-admin: "));
            return error;
        }
        String::from_utf8(output.stdout).unwrap()
    }

    #[tokio::test]
    async fn recursive_inventory_tracks_nested_paths_without_following_snapshot_stubs() {
        let dir = tempfile::tempdir().unwrap();
        let paths = format(dir.path(), 1, "single");
        let mut tx = Transaction::open_images(&paths).await.unwrap();
        let root = tx.base().root();
        let outer = tx.create_dir(root, b"roots", 1, 1, 0o700).unwrap();
        tx.create_dir(outer, b"inner", 1, 1, 0o700).unwrap();
        tx.symlink(root, b"link", b"roots", 1, 1).unwrap();
        tx.commit().await.unwrap();
        let run = |args: &[&str]| admin(args, &paths, true);
        let tree = run(&["--write", "create", "roots/inner/source"]);
        let source = tree.split_whitespace().nth(1).unwrap();
        run(&["--root", source, "--write", "create", "inside"]);
        run(&["--write", "snapshot", source, "roots/archive"]);
        run(&[
            "--write",
            "move",
            "roots/inner/source",
            "renamed",
            "--confirm-id",
            source,
        ]);
        admin(&["--write", "create", "link/escape"], &paths, false);
        admin(&["--write", "create", "renamed/escape"], &paths, false);
        let view = Volume::open_image(&paths[0]).await.unwrap();
        let list = view.subvolumes().await.unwrap();
        assert_eq!(
            list.iter().map(|s| s.path.as_slice()).collect::<Vec<_>>(),
            [
                b"".as_slice(),
                b"renamed",
                b"renamed/inside",
                b"roots/archive"
            ]
        );
        assert_eq!(list[2].parent, Some(list[1].id));
        assert_eq!(list[3].source, Some(list[1].uuid));
        assert!(list[3].read_only);
        let stub = view.lookup(list[3].root, b"inside").await.unwrap();
        assert_eq!(view.subvolume_root_id(stub).unwrap(), None);
        drop(view);
        let report = run(&["list", "--recursive"]);
        assert!(report.contains("\"roots/archive\""));
        assert!(report.contains("\"renamed/inside\""));
        let branch = run(&["--root", source, "list", "--recursive"]);
        assert!(branch.contains("\"inside\""));
        assert!(!branch.contains("archive"));
        run(&[
            "--write",
            "delete",
            "roots/archive",
            "--confirm-id",
            &list[3].id.to_string(),
        ]);
        assert!(!run(&["list", "--recursive"]).contains("archive"));
    }

    #[tokio::test]
    async fn snapshot_and_delete_use_the_top_level_even_with_a_read_only_default() {
        let dir = tempfile::tempdir().unwrap();
        let paths = format(dir.path(), 1, "single");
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
        // Diagnostics share the reader's lock and check both trees, not just the default.
        let disk = File::open(&paths[0]).unwrap();
        let original = disk.metadata().unwrap().permissions();
        let mut read_only = original.clone();
        read_only.set_readonly(true);
        disk.set_permissions(read_only).unwrap();
        assert_eq!(
            run(&["list"]),
            format!("{snapshot}\tsnapshot\t\"frozen π\"\n{source}\tsubvolume\t\"work\"\n")
        );
        assert!(run(&["check"]).contains("inodes 5\n"));
        assert!(run(&["check", "--allocation"]).contains("devices 1 filesystem trees 3\n"));
        assert!(run(&["scrub"]).starts_with("scrub clean\n"));
        disk.set_permissions(original).unwrap();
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
        for (count, profile) in [(1, "single"), (2, "raid1")] {
            let dir = tempfile::tempdir().unwrap();
            let mut paths = format(dir.path(), count, profile);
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
            admin(&["check", "--allocation"], &paths, false);
            admin(&["scrub"], &paths, false);
            admin(&["--write", "repair-data"], &paths, false);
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

    fn marker<const N: usize>(paths: &[PathBuf], byte: u8) -> (File, u64) {
        let mut bytes = vec![0; 1 << 20];
        for path in paths {
            let file = File::options().read(true).write(true).open(path).unwrap();
            for offset in (0..file.metadata().unwrap().len()).step_by(bytes.len()) {
                file.read_exact_at(&mut bytes, offset).unwrap();
                if let Some(index) = bytes
                    .as_chunks::<N>()
                    .0
                    .iter()
                    .position(|chunk| chunk.iter().all(|&b| b == byte))
                {
                    return (file, offset + (index * N) as u64);
                }
            }
        }
        panic!("missing {byte:#x} marker");
    }

    #[tokio::test]
    async fn damaged_nested_metadata_is_named_and_cannot_be_repaired_as_data() {
        let dir = tempfile::tempdir().unwrap();
        let paths = format(dir.path(), 2, "raid1");
        let mut tx = Transaction::open_images(&paths).await.unwrap();
        let tree = tx
            .create_subvolume(tx.base().root(), b"child", 0, 0, 0o755)
            .unwrap();
        tx.commit().await.unwrap();
        let mut tx = OpenOptions::new()
            .subvolume(tree)
            .open_transaction_images(&paths)
            .await
            .unwrap();
        tx.symlink(tx.base().root(), b"link", &[0x69; 1024], 0, 0)
            .unwrap();
        tx.commit().await.unwrap();
        assert!(admin(&["check"], &paths, true).contains("inodes 3\n"));

        // The inline link target is covered by the leaf checksum on both members.
        let copies = paths
            .iter()
            .map(|path| marker::<512>(std::slice::from_ref(path), 0x69))
            .collect::<Vec<_>>();
        for (file, offset) in &copies {
            file.write_all_at(&[0xff], *offset).unwrap();
        }
        let report = admin(&["check"], &paths, false);
        assert!(
            report.contains("child verification failures: 1"),
            "{report}"
        );
        assert!(report.contains("b\"child\""), "{report}");
        admin(&["check", "--allocation"], &paths, false);
        admin(&["scrub"], &paths, false);
        admin(&["--write", "repair-data"], &paths, false);
        for (file, offset) in copies {
            let mut byte = [0];
            file.read_exact_at(&mut byte, offset).unwrap();
            assert_eq!(byte, [0xff]);
        }
    }

    #[tokio::test]
    async fn scrub_reports_damage_and_repair_requires_a_clean_preview() {
        let dir = tempfile::tempdir().unwrap();
        let mut paths = format(dir.path(), 3, "raid5");
        let mut tx = Transaction::open_images(&paths).await.unwrap();
        let file = tx
            .create_file(tx.base().root(), b"data", 0, 0, 0o600)
            .await
            .unwrap();
        tx.write(file, 0, &[vec![0x11; 65536], vec![0x22; 65536]].concat())
            .await
            .unwrap();
        let generation = tx.commit().await.unwrap();
        paths.reverse();
        let repair = ["--write", "repair-data"];
        let clean = admin(&["scrub"], &paths, true);
        assert!(clean.contains(&format!("generation {generation}\n")));
        assert!(clean.contains("logical data sectors 32 physical data sectors 32"));
        assert!(clean.contains("parity sectors 16 mismatches 0 unreadable 0"));
        assert_eq!(
            admin(&repair, &paths, true),
            "repaired physical sectors 0\n"
        );

        let (data, offset) = marker::<65536>(&paths, 0x11);
        let (parity, p) = marker::<65536>(&paths, 0x33);
        data.write_all_at(&[0x91], offset).unwrap();
        // Check walks the extent map but does not verify file contents.
        assert!(admin(&["check"], &paths, true).contains("not a full filesystem check"));
        assert!(admin(&["check", "--allocation"], &paths, true).contains("external data not read"));
        let report = admin(&["scrub"], &paths, false);
        assert!(report.contains("checksum errors 1\n"));
        assert!(report.contains("uncorrectable sectors 0 reconstructed sectors 1"));
        assert!(report.contains("first data error at logical byte"));
        admin(&["repair-data"], &paths, false);
        admin(&repair, &paths[1..], false);
        assert_eq!(admin(&["scrub"], &paths, false), report);

        parity.write_all_at(&[0xee], p).unwrap();
        assert!(admin(&["scrub"], &paths, false).contains("uncorrectable sectors 1"));
        admin(&repair, &paths, false);
        parity.write_all_at(&[0x33], p).unwrap();

        // An unrelated parity fault must prevent even the verified data repair.
        parity.write_all_at(&[0xee], p + 4096).unwrap();
        admin(&repair, &paths, false);
        let mut byte = [0];
        data.read_exact_at(&mut byte, offset).unwrap();
        assert_eq!(byte, [0x91]);
        parity.read_exact_at(&mut byte, p + 4096).unwrap();
        assert_eq!(byte, [0xee]);
        parity.write_all_at(&[0x33], p + 4096).unwrap();
        for invalid in ["0", "-1", "18446744073709551615"] {
            admin(
                &["--write", "repair-data", "--budget-mib", invalid],
                &paths,
                false,
            );
        }
        assert_eq!(
            admin(
                &["--write", "repair-data", "--budget-mib", "1"],
                &paths,
                true
            ),
            "repaired physical sectors 1\n"
        );
        assert_eq!(admin(&["scrub"], &paths, true), clean);

        parity.write_all_at(&[0xee], p + 4096).unwrap();
        let report = admin(&["scrub"], &paths, false);
        assert!(report.contains("checksum errors 0"));
        assert!(report.contains("parity sectors 16 mismatches 1 unreadable 0"));
        assert!(report.contains("first parity error"));
        assert_eq!(
            admin(&repair, &paths, true),
            "repaired physical sectors 1\n"
        );
        assert_eq!(admin(&["scrub"], &paths, true), clean);
    }

    #[tokio::test]
    async fn refuses_busy_images_links_and_ambiguous_targets() {
        let dir = tempfile::tempdir().unwrap();
        let paths = format(dir.path(), 1, "single");
        let link = dir.path().join("alias");
        symlink(&paths[0], &link).unwrap();
        let commands = [
            &["--write", "repair-mirrors"][..],
            &["--write", "repair-data"],
            &["--write", "discard"],
            &["check"],
            &["scrub"],
        ];
        for args in commands {
            admin(args, std::slice::from_ref(&link), false);
        }
        let tx = Transaction::open_images(&paths).await.unwrap();
        for args in commands {
            admin(args, &paths, false);
        }
        admin(&["--write", "create", "busy"], &paths, false);
        tx.abort();
        for name in ["..", "dir/child", r"dir\child", "--force"] {
            admin(&["--write", "create", name], &paths, false);
        }
        admin(&["create", "implicit"], &paths, false);
        assert!(admin(&["list"], &paths, true).is_empty());
    }

    #[tokio::test]
    async fn rebuild_names_the_missing_members_and_removal_drops_one() {
        let dir = tempfile::tempdir().unwrap();
        let mut paths = format(dir.path(), 3, "raid1");
        let mut tx = Transaction::open_images(&paths).await.unwrap();
        tx.create_dir(tx.base().root(), b"kept", 0, 0, 0o755)
            .unwrap();
        tx.commit().await.unwrap();
        let blank = dir.path().join("blank.img");
        File::create_new(&blank)
            .unwrap()
            .set_len(256 << 20)
            .unwrap();
        let image = blank.to_str().unwrap();
        paths.remove(1);
        let error = admin(&["--write", "rebuild", "3", image], &paths, false);
        assert!(error.contains("missing device IDs are [2]"), "{error}");
        admin(&["--write", "rebuild", "2"], &paths, false);
        let output = admin(&["--write", "rebuild", "2", image], &paths, true);
        assert!(output.starts_with("rebuilt members 1\nscrub clean\n"));
        paths.push(blank);
        admin(&["scrub"], &paths, true);
        let output = admin(&["--write", "remove-device", "1"], &paths, true);
        assert!(output.starts_with("removed device 1\n"));
        admin(&["check"], &paths, false);
        paths.remove(0);
        admin(&["check", "--allocation"], &paths, true);
        let volume = OpenOptions::new().open_paths(&paths).await.unwrap();
        volume.lookup(volume.root(), b"kept").await.unwrap();
        drop(volume);
        let error = admin(&["--write", "remove-device", "1"], &paths, false);
        assert!(error.contains("no device 1 in this set"), "{error}");
        let error = admin(&["--write", "remove-device", "2"], &paths, false);
        assert!(error.contains("unsupported"), "{error}");
        admin(&["scrub"], &paths, true);
    }

    #[test]
    fn labels_and_quota_rescans_report_the_published_state() {
        let dir = tempfile::tempdir().unwrap();
        let paths = format(dir.path(), 1, "single");
        assert_eq!(admin(&["label"], &paths, true), "\"\"\n");
        admin(&["label", "implicit"], &paths, false);
        admin(&["--write", "label", "backup \u{3c0}"], &paths, true);
        assert_eq!(admin(&["label"], &paths, true), "\"backup \u{3c0}\"\n");
        admin(&["--write", "label", &"x".repeat(256)], &paths, false);
        admin(&["--write", "label", ""], &paths, true);
        assert_eq!(admin(&["label"], &paths, true), "\"\"\n");
        let error = admin(&["--write", "quota-rescan"], &paths, false);
        assert!(error.contains("quotas are disabled"), "{error}");
    }
}
