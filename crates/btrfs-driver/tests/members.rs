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

async fn write_degraded(survivors: &[&PathBuf], byte: u8) -> u64 {
    let options = || OpenOptions::new().degraded();
    let mut generation = 0;
    for round in 0..3u8 {
        let mut tx = options().open_transaction_images(survivors).await.unwrap();
        let root = tx.base().root();
        let name = [b'n', b'0' + round];
        let file = tx.create_file(root, &name, 1, 2, 0o600).await.unwrap();
        tx.write(file, 0, &vec![byte + round; 700_000])
            .await
            .unwrap();
        // Copy-on-write must work on blocks that only a survivor can supply.
        let live = tx.lookup(root, b"live").unwrap();
        tx.write(live, u64::from(round) * 65536, &[byte; 100])
            .await
            .unwrap();
        tx.write(live, 8 * MIB, &[byte; 4096]).await.unwrap();
        generation = tx.commit().await.unwrap();
    }
    generation
}

async fn check_degraded(volume: &Volume, byte: u8) {
    let root = volume.root();
    for round in 0..3u8 {
        let file = volume.lookup(root, &[b'n', b'0' + round]).await.unwrap();
        let bytes = volume.read_bytes(file, 0, 700_000).await.unwrap();
        assert!(bytes.iter().all(|&b| b == byte + round));
    }
    let live = volume.lookup(root, b"live").await.unwrap();
    let mut expected = payload();
    for round in 0..3 {
        expected[round * 65536..][..100].fill(byte);
    }
    assert!(volume.read_bytes(live, 0, expected.len()).await.unwrap()[..] == expected);
}

#[test]
fn degraded_writes_survive_a_rebuild_and_strand_the_absent_member() {
    let cases = [
        ("raid1", 2, 1),
        ("raid1", 3, 1),
        ("raid1c3", 3, 2),
        ("raid1c4", 4, 3),
        ("raid10", 4, 1),
        ("raid5", 3, 1),
        ("raid5", 4, 1),
        ("raid6", 4, 2),
        ("raid6", 5, 2),
    ];
    // The largest tolerated loss leaves the least to work with.
    let cases = cases.into_iter().flat_map(|(profile, count, max)| {
        losses(count, max)
            .filter(move |lost| lost.len() == max)
            .map(move |lost| (profile, count, lost))
    });
    each(cases, async |(profile, count, lost): (_, usize, Vec<_>)| {
        let case = format!("{profile}/{count}: {lost:?}");
        let dir = tempfile::tempdir().unwrap();
        let paths = format(dir.path(), profile, profile, count);
        fill(&paths).await;
        let survivors: Vec<_> = (0..count)
            .filter(|i| !lost.contains(i))
            .map(|i| &paths[i])
            .collect();
        assert!(
            Transaction::open_images(&survivors).await.is_err(),
            "{case}"
        );
        let modified = |i: usize| paths[i].metadata().unwrap().modified().unwrap();
        let before: Vec<_> = lost.iter().map(|&i| modified(i)).collect();
        let generation = write_degraded(&survivors, 0x40).await;
        let options = OpenOptions::new().degraded();
        let view = options.clone().open_paths(&survivors).await.unwrap();
        check_degraded(&view, 0x40).await;
        drop(view);
        // The stale member must be refused in every role, and left alone.
        assert!(
            OpenOptions::new().open_paths(&paths).await.is_err(),
            "{case}"
        );
        assert!(Transaction::open_images(&paths).await.is_err(), "{case}");
        assert!(Transaction::repair_images(&paths).await.is_err(), "{case}");
        let mut view = options.open_paths(&survivors).await.unwrap();
        assert!(view.attach_path(&paths[lost[0]]).await.is_err(), "{case}");
        drop(view);
        for (&i, before) in lost.iter().zip(&before) {
            assert_eq!(modified(i), *before, "{case}");
        }
        let mut set = paths.clone();
        for &i in &lost {
            set[i] = blank(dir.path(), &format!("new-{i}"), SIZE);
        }
        let targets = lost.iter().map(|&i| (i as u64 + 1, &set[i]));
        let report = Transaction::rebuild_images(&survivors, targets)
            .await
            .unwrap_or_else(|error| panic!("{case}: {error:?}"));
        assert!(report.is_clean(), "{case}: {report:?}");
        assert_eq!(report.generation, generation);
        assert!(Volume::scrub_paths(&set).await.unwrap().is_clean());
        let view = OpenOptions::new().open_paths(&set).await.unwrap();
        check_degraded(&view, 0x40).await;
        drop(view);
        // Full redundancy is back: any tolerated loss is survivable again.
        let rest = set
            .iter()
            .enumerate()
            .filter(|(i, _)| *i != (lost[0] + 1) % count);
        let view = OpenOptions::new()
            .degraded()
            .open_paths(rest.map(|(_, path)| path))
            .await
            .unwrap();
        check_degraded(&view, 0x40).await;
    });
}

#[test]
fn interrupted_degraded_commit_finishes_only_without_the_stale_member() {
    // The last case has a spare survivor, so its commit also adds a chunk.
    let cases = [
        ("raid1", 2, 0, false),
        ("raid1", 2, 1, false),
        ("raid1c3", 3, 1, false),
        ("raid5", 4, 2, false),
        ("raid6", 4, 0, false),
        ("raid1", 3, 2, true),
    ];
    each(cases.into_iter(), async |(profile, count, lost, grow)| {
        let dir = tempfile::tempdir().unwrap();
        let paths = format(dir.path(), profile, profile, count);
        fill(&paths).await;
        let survivors: Vec<_> = (0..count)
            .filter(|&i| i != lost)
            .map(|i| &paths[i])
            .collect();
        let read = || -> Vec<_> { survivors.iter().map(|path| headers(path)).collect() };
        let before = read();
        let options = || OpenOptions::new().degraded();
        let open = async || options().open_transaction_images(&survivors).await;
        let mut tx = open().await.unwrap();
        let root = tx.base().root();
        let file = tx.create_file(root, b"new", 1, 2, 0o600).await.unwrap();
        tx.write(file, 0, &[0x39; 65536]).await.unwrap();
        if grow {
            tx.preallocate(file, MIB, 60 * MIB, false).await.unwrap();
        }
        let generation = tx.commit().await.unwrap();
        let after = read();
        let order: Vec<_> = [0, 1]
            .into_iter()
            .flat_map(|copy| (0..survivors.len()).map(move |member| (copy, member)))
            .collect();
        for published in 1..order.len() {
            let case = format!("{profile}/{count}-{lost}: {published}");
            for &(copy, member) in &order[published..] {
                restore(survivors[member], &before[member], std::iter::once(copy));
            }
            let cut = read();
            let stale = headers(&paths[lost]);
            // With the stale member this can look like an ordinary
            // interruption, but that member lacks the new blocks.
            assert!(Transaction::repair_images(&paths).await.is_err(), "{case}");
            assert!(read() == cut && headers(&paths[lost]) == stale, "{case}");
            assert!(open().await.is_err(), "{case}");
            assert!(
                Transaction::repair_images(&survivors).await.is_err(),
                "{case}"
            );
            assert_eq!(
                Transaction::repair_degraded_images(survivors.iter().rev()).await,
                Ok(generation),
                "{case}"
            );
            assert!(read() == after, "{case}");
        }
        let tx = open().await.unwrap();
        let file = tx.lookup(root, b"new").unwrap();
        let mut bytes = [0; 65536];
        tx.read(file, 0, &mut bytes).await.unwrap();
        assert_eq!(bytes, [0x39; 65536]);
    });
}

#[tokio::test]
async fn degraded_arrays_refuse_membership_and_layout_changes() {
    use btrfs_driver::{GroupKind, Profile};
    let dir = tempfile::tempdir().unwrap();
    let paths = format(dir.path(), "raid1", "raid1", 3);
    fill(&paths).await;
    let survivors = &paths[..2];
    let before: Vec<_> = survivors.iter().map(|path| headers(path)).collect();
    let options = || OpenOptions::new().degraded();
    assert!(options().balance_images(survivors, 100).await.is_err());
    assert!(options().remove_device_images(survivors, 3).await.is_err());
    for (kind, target) in [
        (GroupKind::Data, None),
        (GroupKind::Data, Some(Profile::Single)),
    ] {
        let moved = options().balance_group_images(survivors, kind, 0, target);
        assert!(moved.await.is_err());
    }
    assert!(
        options()
            .replay_log()
            .open_transaction_images(survivors)
            .await
            .is_err()
    );
    // Losing both copies of any group leaves nothing to write to.
    assert!(
        options()
            .open_transaction_images(&paths[..1])
            .await
            .is_err()
    );
    let mount = options().open_writable_images(survivors).await.unwrap();
    let image = blank(dir.path(), "extra", SIZE);
    assert!(mount.add_image(&image).await.is_err());
    assert!(mount.attach_path(&paths[2]).await.is_err());
    // Discard must skip the absent member's stripes.
    assert!(mount.trim().await.unwrap() > 0);
    drop(mount);
    for (path, before) in survivors.iter().zip(&before) {
        assert!(headers(path) == *before);
    }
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
        // Written while degraded, then rebuilt or left with the survivors.
        ("degraded-raid1", "raid1", "raid1", 2, 0..1),
        ("degraded-raid6", "raid6", "raid6", 4, 1..3),
        ("survivor-raid1", "raid1", "raid1", 3, 1..2),
        ("survivor-raid1c3", "raid1c3", "raid1c3", 3, 0..2),
        ("survivor-raid10", "raid10", "raid10", 4, 1..2),
        ("survivor-raid5", "raid5", "raid5", 4, 2..3),
        ("survivor-raid6", "raid6", "raid6", 5, 0..2),
    ];
    each(
        cases.into_iter(),
        async |(name, data, metadata, count, lost)| {
            let dir = tempfile::tempdir().unwrap();
            let mut paths = format(dir.path(), data, metadata, count);
            fill(&paths).await;
            if !name.starts_with("re") {
                let survivors = (0..count).filter(|i| !lost.contains(i)).map(|i| &paths[i]);
                let options = OpenOptions::new().degraded();
                let mut tx = options.open_transaction_images(survivors).await.unwrap();
                let root = tx.base().root();
                let file = tx.create_file(root, b"alone", 1, 2, 0o600).await.unwrap();
                tx.write(file, 0, &payload()).await.unwrap();
                tx.commit().await.unwrap();
            }
            if name.starts_with("survivor") {
                paths = (0..count)
                    .filter(|i| !lost.contains(i))
                    .map(|i| paths[i].clone())
                    .collect();
            } else if !name.starts_with("removed") {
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
            if !name.starts_with("survivor") {
                verify(&paths).await;
            }
            let set = out.join(name);
            std::fs::create_dir(&set).unwrap();
            for (i, path) in paths.iter().enumerate() {
                std::fs::copy(path, set.join(format!("{i}.img"))).unwrap();
            }
        },
    );
}
