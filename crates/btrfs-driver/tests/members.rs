//! Remove and rebuild members of disposable arrays, without a mount.
#![cfg(target_os = "linux")]

use std::{
    fs::File,
    os::unix::fs::FileExt,
    path::{Path, PathBuf},
    process::Command,
};

use btrfs_driver::{
    Error, Mount, OpenOptions, SuperblockLocation, Transaction, Volume, WriteError,
};

const MIB: u64 = 1 << 20;
const SIZE: u64 = 256 * MIB;

fn format(root: &Path, data: &str, metadata: &str, count: usize) -> Vec<PathBuf> {
    let paths: Vec<_> = (0..count)
        .map(|i| {
            let path = root.join(i.to_string());
            File::create_new(&path).unwrap().set_len(SIZE).unwrap();
            path
        })
        .collect();
    let output = Command::new("mkfs.btrfs")
        .args(["-q", "-d", data, "-m", metadata])
        .args(&paths)
        .output()
        .unwrap();
    assert!(output.status.success(), "{data}/{metadata}: {output:?}");
    paths
}

fn blank(root: &Path, name: &str, len: u64) -> PathBuf {
    let path = root.join(name);
    File::create_new(&path).unwrap().set_len(len).unwrap();
    path
}

fn headers(path: &Path) -> Vec<Vec<u8>> {
    let file = File::open(path).unwrap();
    SuperblockLocation::candidates(file.metadata().unwrap().len())
        .map(|at| {
            let mut bytes = vec![0; SuperblockLocation::BYTE_LEN];
            file.read_exact_at(&mut bytes, at.byte_offset()).unwrap();
            bytes
        })
        .collect()
}

fn restore(path: &Path, headers: &[Vec<u8>], copies: impl Iterator<Item = usize>) {
    let file = File::options().write(true).open(path).unwrap();
    let at: Vec<_> = SuperblockLocation::candidates(u64::MAX).collect();
    for copy in copies {
        file.write_all_at(&headers[copy], at[copy].byte_offset())
            .unwrap();
    }
}

/// Distinct 16-byte lines. The Linux guest generates the same file.
fn payload() -> Vec<u8> {
    (0..(3 * MIB + 12288) / 16)
        .flat_map(|line| format!("{line:015}\n").into_bytes())
        .collect()
}

/// A partial row, a reservation and a snapshot exercise every kind of lane.
async fn fill(paths: &[PathBuf]) {
    let mut tx = Transaction::open_images(paths).await.unwrap();
    let root = tx.base().root();
    let file = tx.create_file(root, b"live", 1, 2, 0o600).await.unwrap();
    tx.write(file, 0, &payload()).await.unwrap();
    tx.preallocate(file, 8 * MIB, MIB, false).await.unwrap();
    tx.commit().await.unwrap();
    let mut tx = Transaction::open_images(paths).await.unwrap();
    tx.snapshot(5, root, b"frozen", true).unwrap();
    tx.commit().await.unwrap();
}

async fn verify(paths: &[PathBuf]) {
    let report = Volume::scrub_paths(paths).await.unwrap();
    assert!(report.is_clean(), "{report:?}");
    Volume::check_metadata_paths(paths).await.unwrap();
    let view = OpenOptions::new().open_paths(paths).await.unwrap();
    let file = view.lookup(view.root(), b"live").await.unwrap();
    let expected = payload();
    assert!(view.read_bytes(file, 0, expected.len()).await.unwrap()[..] == expected);
    let reserved = view.read_bytes(file, 8 * MIB, 4096).await.unwrap();
    assert_eq!(&reserved[..], &[0; 4096]);
}

/// Each case owns its images, so run as many side by side as there are cores.
fn each<T: Send>(cases: impl Iterator<Item = T> + Send, test: impl AsyncFn(T) + Sync) {
    let cases = std::sync::Mutex::new(cases);
    std::thread::scope(|scope| {
        for _ in 0..std::thread::available_parallelism().map_or(1, usize::from) {
            scope.spawn(|| {
                loop {
                    let Some(case) = cases.lock().unwrap().next() else {
                        break;
                    };
                    futures_lite::future::block_on(test(case));
                }
            });
        }
    });
}

/// Every set of up to `max` lost members.
fn losses(count: usize, max: usize) -> impl Iterator<Item = Vec<usize>> {
    (1..1usize << count)
        .map(move |set| (0..count).filter(|i| set >> i & 1 != 0).collect::<Vec<_>>())
        .filter(move |lost| lost.len() <= max)
}

#[test]
fn rebuild_restores_each_profile_after_every_tolerated_loss() {
    let cases = [
        ("raid1", 3, 1),
        ("raid1c3", 3, 2),
        ("raid1c4", 4, 3),
        ("raid10", 4, 1),
        ("raid5", 4, 1),
        ("raid6", 5, 2),
    ];
    let cases = cases.into_iter().flat_map(|(profile, count, max)| {
        losses(count, max).map(move |lost| (profile, count, lost))
    });
    each(cases, async |(profile, count, lost): (_, usize, Vec<_>)| {
        let case = format!("{profile}: {lost:?}");
        let dir = tempfile::tempdir().unwrap();
        let paths = format(dir.path(), profile, profile, count);
        fill(&paths).await;
        let before: Vec<_> = paths.iter().map(|path| headers(path)).collect();
        let mut set = paths.clone();
        for &i in &lost {
            set[i] = blank(dir.path(), &format!("new-{i}"), SIZE);
        }
        let survivors = (0..count).filter(|i| !lost.contains(i)).map(|i| &paths[i]);
        let targets = lost.iter().map(|&i| (i as u64 + 1, &set[i]));
        let report = Transaction::rebuild_images(survivors.rev(), targets)
            .await
            .unwrap_or_else(|error| panic!("{case}: {error:?}"));
        assert!(report.is_clean(), "{case}: {report:?}");
        // The new member must be indistinguishable from the lost one.
        for (path, before) in set.iter().zip(&before) {
            assert!(headers(path) == *before, "{case}: {path:?}");
        }
        verify(&set).await;
    });
}

#[tokio::test]
async fn failed_rebuilds_never_leave_an_image_that_claims_membership() {
    let dir = tempfile::tempdir().unwrap();
    let paths = format(dir.path(), "raid1", "raid1c3", 3);
    fill(&paths).await;
    let empty = |path: &Path| headers(path).iter().flatten().all(|&byte| byte == 0);
    let target = blank(dir.path(), "target", SIZE);
    let small = blank(dir.path(), "small", 128 * MIB);
    let dirty = blank(dir.path(), "dirty", SIZE);
    let disk = File::options().write(true).open(&dirty).unwrap();
    disk.write_all_at(b"x", 200 * MIB).unwrap();
    for (id, image, expected) in [
        (3, &target, WriteError::InvalidInput),
        (2, &small, WriteError::InvalidInput),
        (2, &dirty, WriteError::Exists),
    ] {
        let result = Transaction::rebuild_images([&paths[0], &paths[2]], [(id, image)]).await;
        assert_eq!(result, Err(expected));
        assert!(empty(image));
    }
    // Two members of a RAID1 pair are gone, so some data has no source.
    let other = blank(dir.path(), "other", SIZE);
    let result = Transaction::rebuild_images([&paths[0]], [(2, &target), (3, &other)]).await;
    assert!(
        matches!(
            result,
            Err(WriteError::Base(
                Error::UnavailableChunk(_) | Error::Corrupt
            ))
        ),
        "{result:?}"
    );
    // The only surviving copy of a data sector is damaged.
    let mut damaged = 0;
    for path in [&paths[0], &paths[2]] {
        let disk = File::options().read(true).write(true).open(path).unwrap();
        let mut sector = vec![0; 4096];
        let expected = &payload()[..4096];
        for offset in (MIB..SIZE).step_by(4096) {
            disk.read_exact_at(&mut sector, offset).unwrap();
            if sector == expected {
                disk.write_all_at(&[0xff; 4096], offset).unwrap();
                damaged += 1;
            }
        }
    }
    assert_ne!(damaged, 0);
    let result = Transaction::rebuild_images([&paths[0], &paths[2]], [(2, &target)]).await;
    assert_eq!(result, Err(WriteError::Base(Error::Corrupt)));
    assert!(empty(&target) && empty(&other));
}

#[test]
fn removing_a_member_keeps_data_and_narrows_full_width_groups() {
    let cases = [
        ("single", "raid1", 3),
        ("single", "dup", 2),
        ("raid0", "raid1", 3),
        ("raid1", "raid1c3", 4),
        ("raid5", "raid5", 4),
        ("raid6", "raid6", 5),
        ("raid10", "raid10", 5),
    ];
    let cases = cases
        .into_iter()
        .flat_map(|case| (1..=case.2 as u64).map(move |id| (case, id)));
    each(
        cases,
        async |((data, metadata, count), id): ((_, _, usize), _)| {
            let case = format!("{data}/{metadata}: {id}");
            let dir = tempfile::tempdir().unwrap();
            let mut paths = format(dir.path(), data, metadata, count);
            fill(&paths).await;
            OpenOptions::new()
                .remove_device_images(paths.iter().rev(), id)
                .await
                .unwrap_or_else(|error| panic!("{case}: {error:?}"));
            let gone = paths.remove(id as usize - 1);
            assert!(headers(&gone).iter().flatten().all(|&byte| byte == 0));
            assert!(Volume::open_image(&gone).await.is_err(), "{case}");
            verify(&paths).await;
            let view = OpenOptions::new().open_paths(&paths).await.unwrap();
            assert_eq!(view.device_count(), count - 1);
            assert_eq!(view.total_bytes(), (count as u64 - 1) * SIZE);
            drop(view);
            // The set stays writable, and growth uses only its members.
            let mut tx = Transaction::open_images(&paths).await.unwrap();
            let file = tx.lookup(tx.base().root(), b"live").unwrap();
            tx.preallocate(file, 16 * MIB, 80 * MIB, false)
                .await
                .unwrap();
            tx.commit().await.unwrap();
            verify(&paths).await;
        },
    );
}

#[tokio::test]
async fn impossible_removals_change_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let paths = format(dir.path(), "single", "raid1", 2);
    fill(&paths).await;
    let before: Vec<_> = paths
        .iter()
        .map(|path| std::fs::read(path).unwrap())
        .collect();
    for (id, expected) in [
        (2, WriteError::Unsupported),
        (3, WriteError::Base(Error::NotFound)),
    ] {
        let result = OpenOptions::new().remove_device_images(&paths, id).await;
        assert_eq!(result, Err(expected));
    }
    for (path, before) in paths.iter().zip(&before) {
        assert!(std::fs::read(path).unwrap() == *before);
    }
}

#[tokio::test]
async fn interrupted_drop_finishes_from_any_published_prefix() {
    let dir = tempfile::tempdir().unwrap();
    let mut paths = format(dir.path(), "raid1", "raid1", 2);
    fill(&paths).await;
    // An empty third member isolates the commit that drops its record.
    paths.push(blank(dir.path(), "third", 128 * MIB));
    let mount = Mount::open_paths(&paths[..2]).await.unwrap();
    assert_eq!(mount.add_image(&paths[2]).await.unwrap(), 3);
    drop(mount);
    let before: Vec<_> = paths.iter().map(|path| headers(path)).collect();
    let generation = OpenOptions::new()
        .remove_device_images(&paths, 3)
        .await
        .unwrap();
    let after: Vec<_> = paths.iter().map(|path| headers(path)).collect();
    // Copies publish by ordinal, then device ID.
    let order = [(0, 0), (0, 1), (1, 0), (1, 1)];
    for published in 1..=order.len() {
        restore(&paths[2], &before[2], 0..before[2].len());
        for &(copy, member) in &order[published..] {
            restore(&paths[member], &before[member], std::iter::once(copy));
        }
        let repaired = Transaction::repair_images(paths.iter().rev()).await;
        assert_eq!(repaired, Ok(generation), "{published}");
        for (path, after) in paths.iter().zip(&after) {
            assert!(headers(path) == *after, "{published}: {path:?}");
        }
        verify(&paths[..2]).await;
    }
}

/// Two halves of one array, each changed without the other, can reach the same
/// generation and choose the same addresses. Every block then verifies.
#[test]
fn separately_changed_halves_are_never_combined() {
    let cases = [
        ("raid1", 2, 1),
        ("raid1c3", 3, 1),
        ("raid1c4", 4, 2),
        ("raid10", 4, 2),
        ("raid6", 4, 2),
    ];
    each(cases.into_iter(), async |(profile, count, split)| {
        let dir = tempfile::tempdir().unwrap();
        let ours = format(dir.path(), profile, profile, count);
        fill(&ours).await;
        let theirs: Vec<_> = ours
            .iter()
            .enumerate()
            .map(|(i, path)| {
                let copy = dir.path().join(format!("theirs-{i}"));
                std::fs::copy(path, &copy).unwrap();
                copy
            })
            .collect();
        for (set, byte) in [(&ours, 1), (&theirs, 2)] {
            let mut tx = Transaction::open_images(set).await.unwrap();
            let file = tx.lookup(tx.base().root(), b"live").unwrap();
            tx.write(file, 0, &[byte; 4096]).await.unwrap();
            tx.commit().await.unwrap();
        }
        // RAID10 pairs are neighbors, so split each pair between the halves.
        let ours_first = |i: usize| match profile {
            "raid10" => i.is_multiple_of(2),
            _ => i < split,
        };
        let mixed: Vec<_> = (0..count)
            .map(|i| if ours_first(i) { &ours[i] } else { &theirs[i] })
            .collect();
        let common = |path: &Path| {
            // Skip the checksum and this copy's own device record.
            let bytes = &headers(path)[0];
            [&bytes[32..201], &bytes[299..]].concat()
        };
        assert!(common(mixed[0]) == common(mixed[count - 1]), "{profile}");
        let opened = OpenOptions::new().open_paths(&mixed).await;
        assert_eq!(opened.err(), Some(Error::DivergentMembers), "{profile}");
        assert!(Transaction::open_images(&mixed).await.is_err(), "{profile}");
        let before: Vec<_> = mixed.iter().map(|path| headers(path)).collect();
        assert!(Transaction::repair_images(&mixed).await.is_err());
        assert!(Volume::check_metadata_paths(&mixed).await.is_err());
        for (path, before) in mixed.iter().zip(&before) {
            assert!(headers(path) == *before, "{profile}");
        }
        // Each complete half stays usable, and so does a damaged copy.
        OpenOptions::new().open_paths(&ours).await.unwrap();
        OpenOptions::new().open_paths(&theirs).await.unwrap();
        if profile == "raid1" {
            let degraded = OpenOptions::new().degraded();
            let mut volume = degraded.open_image(&ours[0]).await.unwrap();
            let refused = volume.attach_path(&theirs[1]).await;
            assert_eq!(refused, Err(Error::DivergentMembers));
            assert_eq!(volume.device_count(), 1);
            volume.attach_path(&ours[1]).await.unwrap();
        }
    });
}

/// Leaves finished sets for `just test-members`, where Linux Btrfs checks,
/// mounts and scrubs them. The guest attaches at most four disks.
#[test]
#[ignore = "requires a new directory in BTRFS_MEMBERS"]
fn export_sets_for_linux() {
    let out = PathBuf::from(std::env::var_os("BTRFS_MEMBERS").expect("set BTRFS_MEMBERS"));
    let cases = [
        ("rebuilt-raid1", "raid1", "raid1", 3, 1..2),
        ("rebuilt-raid1c3", "raid1c3", "raid1c3", 3, 1..3),
        ("rebuilt-raid10", "raid10", "raid10", 4, 2..3),
        ("rebuilt-raid5", "raid5", "raid5", 4, 0..1),
        ("rebuilt-raid6", "raid6", "raid6", 4, 1..3),
        ("removed-single", "single", "raid1", 3, 1..2),
        ("removed-dup", "single", "dup", 2, 0..1),
        ("removed-raid0", "raid0", "raid1", 3, 2..3),
        ("removed-raid5", "raid5", "raid5", 4, 1..2),
        ("removed-raid6", "raid6", "raid6", 5, 3..4),
        ("removed-raid10", "raid10", "raid10", 5, 0..1),
    ];
    each(
        cases.into_iter(),
        async |(name, data, metadata, count, lost)| {
            let dir = tempfile::tempdir().unwrap();
            let mut paths = format(dir.path(), data, metadata, count);
            fill(&paths).await;
            if name.starts_with("rebuilt") {
                let targets: Vec<_> = lost
                    .clone()
                    .map(|i| (i as u64 + 1, blank(dir.path(), &format!("new-{i}"), SIZE)))
                    .collect();
                let survivors = (0..count).filter(|i| !lost.contains(i)).map(|i| &paths[i]);
                Transaction::rebuild_images(survivors, targets.clone())
                    .await
                    .unwrap();
                for (i, (_, path)) in lost.zip(targets) {
                    paths[i] = path;
                }
            } else {
                OpenOptions::new()
                    .remove_device_images(&paths, lost.start as u64 + 1)
                    .await
                    .unwrap();
                paths.remove(lost.start);
            }
            verify(&paths).await;
            let set = out.join(name);
            std::fs::create_dir(&set).unwrap();
            for (i, path) in paths.iter().enumerate() {
                std::fs::copy(path, set.join(format!("{i}.img"))).unwrap();
            }
        },
    );
}
