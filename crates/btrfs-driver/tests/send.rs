//! Independent parsing by btrfs-progs on disposable read-only snapshots.
#![cfg(target_os = "linux")]

use std::{
    fs::File,
    path::{Path, PathBuf},
    process::Command,
};

use btrfs_driver::{OpenOptions, ReceiveError, SendError, Transaction, Volume, WriteError};

fn image(dir: &Path, name: &str) -> PathBuf {
    let path = dir.join(name);
    File::create_new(&path).unwrap().set_len(256 << 20).unwrap();
    assert!(
        Command::new("mkfs.btrfs")
            .args(["-q", "-m", "dup"])
            .arg(&path)
            .status()
            .unwrap()
            .success()
    );
    path
}

#[tokio::test]
async fn large_import_can_retry_with_a_larger_staging_budget_without_a_partial_root() {
    let dir = tempfile::tempdir().unwrap();
    let source = image(dir.path(), "source.img");
    let target = image(dir.path(), "target.img");
    let options = OpenOptions::new().staging_bytes(12 << 20).unwrap();
    let mut tx = options.clone().open_transaction(&source).await.unwrap();
    let root = tx.base().root();
    let file = tx.create_file(root, b"large", 1, 2, 0o600).await.unwrap();
    let bytes = vec![0xd5; 9 << 20];
    tx.write(file, 0, &bytes).await.unwrap();
    tx.commit().await.unwrap();
    let mut tx = Transaction::open_image(&source).await.unwrap();
    let tree = tx.snapshot(5, root, b"frozen", true).unwrap();
    tx.commit().await.unwrap();
    let frozen = OpenOptions::new()
        .subvolume(tree)
        .open_image(&source)
        .await
        .unwrap();
    let mut stream = Vec::new();
    frozen.send(b"copy", &mut stream).await.unwrap();
    let tx = Transaction::open_image(&target).await.unwrap();
    assert!(matches!(
        tx.receive(root, &mut stream.as_slice()).await,
        Err(ReceiveError::TooLarge)
    ));
    let tx = options.open_transaction(&target).await.unwrap();
    assert!(tx.entries(root).unwrap().is_empty());
    let copied = tx.receive(root, &mut stream.as_slice()).await.unwrap();
    let volume = OpenOptions::new()
        .subvolume(copied)
        .open_image(&target)
        .await
        .unwrap();
    let file = volume.lookup(volume.root(), b"large").await.unwrap();
    assert!(volume.read_bytes(file, 0, bytes.len() + 1).await.unwrap()[..] == bytes);
}

#[tokio::test]
async fn full_stream_preserves_raw_paths_aliases_and_sparse_boundaries() {
    let dir = tempfile::tempdir().unwrap();
    let path = image(dir.path(), "disk.img");
    let mut tx = Transaction::open_image(&path).await.unwrap();
    let root = tx.base().root();
    let folder = tx.create_dir(root, b"dir", 12, 34, 0o750).unwrap();
    let file = tx
        .create_file(folder, b"file", 12, 34, 0o640)
        .await
        .unwrap();
    tx.hard_link(file, root, b"alias").unwrap();
    tx.symlink(root, b"link", b"dir/file", 12, 34).unwrap();
    tx.create_file(folder, b"nonutf8-\xff", 12, 34, 0o600)
        .await
        .unwrap();
    tx.set_xattr(file, b"user.note", b"\0\xff").unwrap();
    tx.set_compression_codec(file, Some(btrfs_driver::Codec::Zlib))
        .unwrap();
    tx.write(file, 1 << 30, &vec![b'f'; 131072]).await.unwrap();
    tx.set_len(file, 2 << 30).await.unwrap();
    tx.create_subvolume(root, b"not-sent", 12, 34, 0o700)
        .unwrap();
    tx.commit().await.unwrap();
    let mut tx = Transaction::open_image(&path).await.unwrap();
    let frozen = tx.snapshot(5, root, b"frozen", true).unwrap();
    tx.commit().await.unwrap();
    let mut out = Vec::new();
    let top = Volume::open_image(&path).await.unwrap();
    assert!(matches!(
        top.send(b"backup", &mut out).await,
        Err(SendError::Writable)
    ));
    let volume = OpenOptions::new()
        .subvolume(frozen)
        .open_image(&path)
        .await
        .unwrap();
    assert!(matches!(
        volume.send(b"../bad", &mut out).await,
        Err(SendError::InvalidName)
    ));
    assert!(out.is_empty());
    let mut limited = [0u8; 1024];
    let mut sink = futures_lite::io::Cursor::new(limited.as_mut_slice());
    assert!(matches!(
        volume.send(b"backup", &mut sink).await,
        Err(SendError::Output(_))
    ));
    volume.send(b"backup", &mut out).await.unwrap();
    assert_eq!(&out[..limited.len()], &limited);
    assert!(out.len() < 140000);
    let mut compressed = Vec::new();
    volume
        .send_v2(b"backup", None, &mut compressed)
        .await
        .unwrap();
    assert!(compressed.len() < 10000);
    let other = image(dir.path(), "v2.img");
    let tx = Transaction::open_image(&other).await.unwrap();
    let id = tx.receive(root, &mut compressed.as_slice()).await.unwrap();
    let decoded = OpenOptions::new()
        .subvolume(id)
        .open_image(&other)
        .await
        .unwrap();
    let file = decoded.lookup(root, b"alias").await.unwrap();
    let original = volume.lookup(root, b"alias").await.unwrap();
    assert_eq!(
        decoded.metadata(file).await.unwrap().created,
        volume.metadata(original).await.unwrap().created
    );
    assert_eq!(
        decoded.read_bytes(file, 1 << 30, 131072).await.unwrap()[..],
        vec![b'f'; 131072]
    );
    assert!(out.windows(9).any(|s| s == b"nonutf8-\xff"));
    assert_eq!(
        &out[out.len() - 10..],
        &[0, 0, 0, 0, 21, 0, 0x50, 0x6c, 0xc9, 0x9d]
    );
    let stream = dir.path().join("backup.stream");
    std::fs::write(&stream, &out).unwrap();
    let dump = Command::new("btrfs")
        .args(["receive", "--dump", "-f"])
        .arg(stream)
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&dump.stdout);
    assert!(
        dump.status.success(),
        "{text}\n{}",
        String::from_utf8_lossy(&dump.stderr)
    );
    for word in [
        "./backup/dir/file",
        "dest=alias",
        "dest=dir/file",
        "offset=1073741824",
        "size=2147483648",
        "user.note",
    ] {
        assert!(text.contains(word), "{word} missing from {text}");
    }
    assert!(!text.contains("not-sent"));
    let receiver = image(dir.path(), "receiver.img");
    let generation = Transaction::open_image(&receiver)
        .await
        .unwrap()
        .commit()
        .await
        .unwrap();
    let mut damaged = out.clone();
    let last = damaged.len() - 1;
    damaged[last] ^= 1;
    for bad in [
        &damaged[..],
        &out[..last],
        &[out.as_slice(), b"extra"].concat(),
    ] {
        let tx = Transaction::open_image(&receiver).await.unwrap();
        assert!(tx.receive(root, &mut &bad[..]).await.is_err());
        let tx = Transaction::open_image(&receiver).await.unwrap();
        assert!(tx.entries(root).unwrap().is_empty());
        assert_eq!(tx.commit().await.unwrap(), generation);
    }
    let tx = Transaction::open_image(&receiver).await.unwrap();
    let received = tx.receive(root, &mut out.as_slice()).await.unwrap();
    let tx = Transaction::open_image(&receiver).await.unwrap();
    assert_eq!(tx.subvolume_id(root, b"backup").unwrap(), received);
    assert!(matches!(
        tx.receive(root, &mut out.as_slice()).await,
        Err(ReceiveError::Write(WriteError::Exists))
    ));
    let target = OpenOptions::new()
        .subvolume(received)
        .open_image(&receiver)
        .await
        .unwrap();
    let file = target.lookup(root, b"alias").await.unwrap();
    assert_eq!(target.metadata(file).await.unwrap().nlink, 2);
    assert_eq!(target.metadata(file).await.unwrap().size, 2 << 30);
    assert_eq!(
        target.read_bytes(file, 1 << 30, 131072).await.unwrap()[..],
        vec![b'f'; 131072]
    );
    let mut roundtrip = Vec::new();
    target.send(b"backup", &mut roundtrip).await.unwrap();
    assert_eq!(roundtrip[17..65], out[17..65]);
    assert!(roundtrip.windows(17).any(|v| v == b"btrfs.compression"));
    assert!(
        Command::new("btrfs")
            .args(["check", "--readonly", "--check-data-csum"])
            .arg(receiver)
            .output()
            .unwrap()
            .status
            .success()
    );
}

// Build independent v1 commands with the reference CRC implementation. Bad
// path tests must reach path validation rather than fail the checksum.
fn command(out: &mut Vec<u8>, kind: u16, fields: &[(u16, &[u8])]) {
    let start = out.len();
    out.extend_from_slice(&[0; 10]);
    for &(tag, data) in fields {
        out.extend_from_slice(&tag.to_le_bytes());
        if out[13] == 1 || tag != 19 {
            out.extend_from_slice(&u16::try_from(data.len()).unwrap().to_le_bytes());
        }
        out.extend_from_slice(data);
    }
    let frame = &mut out[start..];
    let len = (frame.len() - 10) as u32;
    frame[..4].copy_from_slice(&len.to_le_bytes());
    frame[4..6].copy_from_slice(&kind.to_le_bytes());
    const PROTOCOL: crc::Algorithm<u32> = crc::Algorithm {
        init: 0,
        xorout: 0,
        ..crc::CRC_32_ISCSI
    };
    let sum = crc::Crc::<u32>::new(&PROTOCOL).checksum(frame);
    frame[6..10].copy_from_slice(&sum.to_le_bytes());
}

fn start() -> Vec<u8> {
    let mut out = b"btrfs-stream\0\x01\0\0\0".to_vec();
    command(
        &mut out,
        1,
        &[(15, b"imported"), (1, &[37; 16]), (2, &0u64.to_le_bytes())],
    );
    out
}

#[tokio::test]
async fn receive_charges_the_end_command_before_publication() {
    use btrfs_driver::ReceiveLimits;
    let dir = tempfile::tempdir().unwrap();
    let path = image(dir.path(), "target.img");
    let mut stream = start();
    command(
        &mut stream,
        3,
        &[(15, b"child"), (3, &257u64.to_le_bytes())],
    );
    command(&mut stream, 21, &[]);
    let bytes = (stream.len() - 17) as u64;
    for limits in [
        ReceiveLimits { commands: 2, bytes },
        ReceiveLimits {
            commands: 3,
            bytes: bytes - 1,
        },
    ] {
        let tx = Transaction::open_image(&path).await.unwrap();
        let root = tx.base().root();
        assert!(tx.entries(root).unwrap().is_empty());
        assert!(matches!(
            tx.receive_with_limits(root, &mut stream.as_slice(), limits)
                .await,
            Err(ReceiveError::TooLarge)
        ));
    }
    let tx = Transaction::open_image(&path).await.unwrap();
    let root = tx.base().root();
    let limits = ReceiveLimits { commands: 3, bytes };
    let id = tx
        .receive_with_limits(root, &mut stream.as_slice(), limits)
        .await
        .unwrap();
    let view = OpenOptions::new()
        .subvolume(id)
        .open_image(path)
        .await
        .unwrap();
    assert!(view.lookup(view.root(), b"child").await.is_ok());
}

#[tokio::test]
async fn v2_replicates_changes_to_reservations_beyond_an_empty_files_eof() {
    let dir = tempfile::tempdir().unwrap();
    let source = image(dir.path(), "source.img");
    let destination = image(dir.path(), "dest.img");
    let mut tx = Transaction::open_image(&source).await.unwrap();
    let root = tx.base().root();
    let file = tx.create_file(root, b"empty", 1, 2, 0o600).await.unwrap();
    let flags = btrfs_driver::FileFlags::NO_DUMP | btrfs_driver::FileFlags::NO_ATIME;
    tx.set_file_flags(file, flags).unwrap();
    let at = 1 << 30;
    tx.preallocate(file, at, 65536, true).await.unwrap();
    tx.commit().await.unwrap();
    let mut tx = Transaction::open_image(&source).await.unwrap();
    let first = tx.snapshot(5, root, b"first", true).unwrap();
    tx.set_file_flags(file, btrfs_driver::FileFlags::empty())
        .unwrap();
    tx.punch_hole(file, at + 4096, 12288).await.unwrap();
    tx.commit().await.unwrap();
    let mut tx = Transaction::open_image(&source).await.unwrap();
    let second = tx.snapshot(5, root, b"second", true).unwrap();
    tx.commit().await.unwrap();
    let base = OpenOptions::new()
        .subvolume(first)
        .open_image(&source)
        .await
        .unwrap();
    let updated = OpenOptions::new()
        .subvolume(second)
        .open_image(&source)
        .await
        .unwrap();
    for (volume, parent, name, allocated) in [
        (&base, None, b"first".as_slice(), 65536),
        (&updated, Some(&base), b"second", 53248),
    ] {
        let mut bytes = Vec::new();
        volume.send_v2(name, parent, &mut bytes).await.unwrap();
        let tx = Transaction::open_image(&destination).await.unwrap();
        let tree = tx.receive(root, &mut bytes.as_slice()).await.unwrap();
        let received = OpenOptions::new()
            .subvolume(tree)
            .open_image(&destination)
            .await
            .unwrap();
        let id = received.lookup(root, b"empty").await.unwrap();
        let meta = received.metadata(id).await.unwrap();
        assert_eq!((meta.size, meta.allocated), (0, allocated));
        assert_eq!(
            meta.flags,
            if parent.is_some() {
                btrfs_driver::FileFlags::empty()
            } else {
                flags
            }
        );
    }
    assert!(
        Command::new("btrfs")
            .args(["check", "--readonly", "--check-data-csum"])
            .arg(destination)
            .output()
            .unwrap()
            .status
            .success()
    );
}

#[tokio::test]
async fn a_v1_delta_cannot_leave_a_hidden_v2_reservation_for_the_next_snapshot() {
    let dir = tempfile::tempdir().unwrap();
    let source = image(dir.path(), "source.img");
    let destination = image(dir.path(), "destination.img");
    let mut tx = Transaction::open_image(&source).await.unwrap();
    let root = tx.base().root();
    let file = tx.create_file(root, b"empty", 1, 2, 0o600).await.unwrap();
    tx.hard_link(file, root, b"alias").unwrap();
    tx.preallocate(file, 1 << 20, 8192, true).await.unwrap();
    tx.commit().await.unwrap();
    let mut tx = Transaction::open_image(&source).await.unwrap();
    let first = tx.snapshot(5, root, b"first", true).unwrap();
    tx.punch_hole(file, 1 << 20, 8192).await.unwrap();
    tx.commit().await.unwrap();
    let mut tx = Transaction::open_image(&source).await.unwrap();
    let second = tx.snapshot(5, root, b"second", true).unwrap();
    let third = tx.snapshot(5, root, b"third", true).unwrap();
    tx.commit().await.unwrap();
    let mut previous = None;
    for (index, tree) in [first, second, third].into_iter().enumerate() {
        let view = OpenOptions::new()
            .subvolume(tree)
            .open_image(&source)
            .await
            .unwrap();
        let mut bytes = Vec::new();
        let name = index.to_string();
        if index == 1 {
            view.send_incremental(name.as_bytes(), previous.as_ref().unwrap(), &mut bytes)
                .await
                .unwrap();
        } else {
            view.send_v2(name.as_bytes(), previous.as_ref(), &mut bytes)
                .await
                .unwrap();
        }
        previous = Some(view);
        let tx = Transaction::open_image(&destination).await.unwrap();
        let copy = tx.receive(root, &mut bytes.as_slice()).await.unwrap();
        let result = OpenOptions::new()
            .subvolume(copy)
            .open_image(&destination)
            .await
            .unwrap();
        let file = result.lookup(root, b"empty").await.unwrap();
        assert_eq!(file, result.lookup(root, b"alias").await.unwrap());
        assert_eq!(
            result.metadata(file).await.unwrap().allocated,
            if index == 0 { 8192 } else { 0 }
        );
    }
}

#[tokio::test]
async fn receive_rejects_reservations_that_would_round_out_to_unrequested_sectors() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("large-sector.img");
    File::create_new(&path).unwrap().set_len(256 << 20).unwrap();
    assert!(
        Command::new("mkfs.btrfs")
            .args(["-q", "-m", "dup", "-n", "65536", "-s", "65536"])
            .arg(&path)
            .status()
            .unwrap()
            .success()
    );
    let mut bytes = start();
    bytes[13] = 2;
    command(&mut bytes, 3, &[(15, b"file"), (3, &257u64.to_le_bytes())]);
    command(
        &mut bytes,
        23,
        &[
            (15, b"file"),
            (18, &65536u64.to_le_bytes()),
            (4, &4096u64.to_le_bytes()),
            (25, &1u32.to_le_bytes()),
        ],
    );
    command(&mut bytes, 21, &[]);
    let tx = Transaction::open_image(&path).await.unwrap();
    let root = tx.base().root();
    assert!(matches!(
        tx.receive(root, &mut bytes.as_slice()).await,
        Err(ReceiveError::Unsupported)
    ));
    let tx = Transaction::open_image(&path).await.unwrap();
    assert!(tx.entries(root).unwrap().is_empty());
}

#[tokio::test]
async fn v2_never_exports_the_backing_frame_of_a_partial_reflink() {
    let dir = tempfile::tempdir().unwrap();
    let path = image(dir.path(), "sliced.img");
    let mut tx = Transaction::open_image(&path).await.unwrap();
    let root = tx.base().root();
    let file = tx.create_file(root, b"source", 1, 2, 0o600).await.unwrap();
    let mut content = vec![0x61; 131072];
    content[4096..8192].fill(0x62);
    tx.set_compression(file, true).unwrap();
    tx.write(file, 0, &content).await.unwrap();
    tx.commit().await.unwrap();
    let mut tx = Transaction::open_image(&path).await.unwrap();
    let slice = tx.create_file(root, b"slice", 1, 2, 0o600).await.unwrap();
    tx.clone_range(file, 4096, slice, 0, 4096).unwrap();
    tx.unlink(root, b"source").unwrap();
    tx.commit().await.unwrap();
    let mut tx = Transaction::open_image(&path).await.unwrap();
    let snap = tx.snapshot(5, root, b"snap", true).unwrap();
    tx.commit().await.unwrap();
    let volume = OpenOptions::new()
        .subvolume(snap)
        .open_image(&path)
        .await
        .unwrap();
    let mut stream = Vec::new();
    volume.send_v2(b"slice", None, &mut stream).await.unwrap();
    let mut rest = &stream[17..];
    let mut writes = 0;
    while !rest.is_empty() {
        let len = u32::from_le_bytes(rest[..4].try_into().unwrap()) as usize;
        let cmd = u16::from_le_bytes(rest[4..6].try_into().unwrap());
        let (frame, tail) = rest.split_at(10 + len);
        assert_ne!(cmd, 25, "encoded data would include the other sectors");
        if cmd == 15 {
            assert!(frame.ends_with(&[0x62; 4096]));
            writes += 1;
        }
        rest = tail;
    }
    assert_eq!(writes, 1);
}

#[tokio::test]
async fn v2_fileattr_is_not_authority_to_set_internal_or_protected_bits() {
    let dir = tempfile::tempdir().unwrap();
    let path = image(dir.path(), "attrs.img");
    let mut stream = start();
    stream[13] = 2;
    command(&mut stream, 3, &[(15, b"file"), (3, &257u64.to_le_bytes())]);
    for bits in [1u64, 2, 16, 64, 128, 1 << 60] {
        let mut bad = stream.clone();
        command(&mut bad, 24, &[(15, b"file"), (26, &bits.to_le_bytes())]);
        command(&mut bad, 21, &[]);
        let tx = Transaction::open_image(&path).await.unwrap();
        let root = tx.base().root();
        assert!(matches!(
            tx.receive(root, &mut bad.as_slice()).await,
            Err(ReceiveError::Unsupported)
        ));
    }
    command(
        &mut stream,
        24,
        &[(15, b"file"), (26, &0xb20u64.to_le_bytes())],
    );
    command(&mut stream, 21, &[]);
    let tx = Transaction::open_image(&path).await.unwrap();
    let root = tx.base().root();
    let tree = tx.receive(root, &mut stream.as_slice()).await.unwrap();
    let volume = OpenOptions::new()
        .subvolume(tree)
        .open_image(path)
        .await
        .unwrap();
    let file = volume.lookup(root, b"file").await.unwrap();
    assert_eq!(volume.metadata(file).await.unwrap().flags.bits(), 0xb20);
    assert_eq!(volume.compression_property(file).await.unwrap(), None);
}

#[tokio::test]
async fn v2_data_is_terminal_and_encoded_slices_cannot_expose_other_bytes() {
    let dir = tempfile::tempdir().unwrap();
    let path = image(dir.path(), "v2.img");
    let mut stream = start();
    stream[13] = 2;
    command(&mut stream, 3, &[(15, b"data"), (3, &300u64.to_le_bytes())]);
    let encoded =
        |stream: &mut Vec<u8>, codec: u32, at: u64, start: u64, encryption: u32, bytes: &[u8]| {
            command(
                stream,
                25,
                &[
                    (15, b"data"),
                    (18, &at.to_le_bytes()),
                    (27, &3u64.to_le_bytes()),
                    (28, &5u64.to_le_bytes()),
                    (29, &start.to_le_bytes()),
                    (30, &codec.to_le_bytes()),
                    (31, &encryption.to_le_bytes()),
                    (19, bytes),
                ],
            );
        };
    let lzo = b"\x11\0\0\0\x09\0\0\0\x16hello\x11\0\0";
    for (start, encryption) in [(3, 0), (2, 1)] {
        let mut bad = stream.clone();
        encoded(&mut bad, 3, 0, start, encryption, lzo);
        command(&mut bad, 21, &[]);
        let tx = Transaction::open_image(&path).await.unwrap();
        let root = tx.base().root();
        assert!(tx.receive(root, &mut bad.as_slice()).await.is_err());
    }
    encoded(&mut stream, 3, 0, 2, 0, lzo);
    encoded(
        &mut stream,
        1,
        3,
        1,
        0,
        b"\x78\x9c\xcb\x48\xcd\xc9\xc9\x07\0\x06\x2c\x02\x15",
    );
    command(
        &mut stream,
        15,
        &[
            (15, b"data"),
            (18, &6u64.to_le_bytes()),
            (19, &vec![0xa6; 131072]),
        ],
    );
    command(
        &mut stream,
        23,
        &[
            (15, b"data"),
            (18, &4096u64.to_le_bytes()),
            (4, &4096u64.to_le_bytes()),
            (25, &3u32.to_le_bytes()),
        ],
    );
    command(&mut stream, 21, &[]);
    let tx = Transaction::open_image(&path).await.unwrap();
    let root = tx.base().root();
    let tree = tx.receive(root, &mut stream.as_slice()).await.unwrap();
    let result = OpenOptions::new()
        .subvolume(tree)
        .open_image(path)
        .await
        .unwrap();
    let file = result.lookup(root, b"data").await.unwrap();
    let content = result.read_bytes(file, 0, 131078).await.unwrap();
    assert_eq!(&content[..6], b"lloell");
    assert!(content[6..4096].iter().all(|&b| b == 0xa6));
    assert_eq!(content[4096..8192], [0; 4096]);
    assert!(content[8192..].iter().all(|&b| b == 0xa6));
}

#[tokio::test]
async fn receiver_never_follows_paths_or_inherits_destination_permissions() {
    let dir = tempfile::tempdir().unwrap();
    let path = image(dir.path(), "receive.img");
    let mut tx = Transaction::open_image(&path).await.unwrap();
    let root = tx.base().root();
    let mut acl = 2u32.to_le_bytes().to_vec();
    for tag in [1u16, 4, 32] {
        acl.extend_from_slice(&tag.to_le_bytes());
        acl.extend_from_slice(&[0, 0, 255, 255, 255, 255]);
    }
    tx.set_default_acl(root, Some(&acl)).unwrap();
    tx.commit().await.unwrap();
    let mut stream = start();
    command(
        &mut stream,
        8,
        &[(15, b"jump"), (3, &257u64.to_le_bytes()), (17, b"..")],
    );
    for name in [b"jump/bad".as_slice(), b"/bad", b"../bad", b"dir//bad"] {
        let mut bad = stream.clone();
        command(&mut bad, 3, &[(15, name), (3, &258u64.to_le_bytes())]);
        command(&mut bad, 21, &[]);
        let tx = Transaction::open_image(&path).await.unwrap();
        assert!(tx.receive(root, &mut bad.as_slice()).await.is_err());
    }
    command(&mut stream, 6, &[(15, b"pipe"), (3, &258u64.to_le_bytes())]);
    command(
        &mut stream,
        7,
        &[(15, b"socket"), (3, &259u64.to_le_bytes())],
    );
    command(
        &mut stream,
        5,
        &[
            (15, b"dev"),
            (5, &0o020644u64.to_le_bytes()),
            (8, &0x101ff01u64.to_le_bytes()),
        ],
    );
    command(&mut stream, 21, &[]);
    let tx = Transaction::open_image(&path).await.unwrap();
    assert!(
        futures_lite::future::poll_once(tx.receive(root, &mut stream.as_slice()))
            .await
            .is_none()
    );
    let tx = Transaction::open_image(&path).await.unwrap();
    assert!(tx.entries(root).unwrap().is_empty());
    let tree = tx.receive(root, &mut stream.as_slice()).await.unwrap();
    let volume = OpenOptions::new()
        .subvolume(tree)
        .open_image(&path)
        .await
        .unwrap();
    assert_eq!(volume.metadata(root).await.unwrap().mode, 0o040700);
    let device = volume.lookup(root, b"dev").await.unwrap();
    assert_eq!(volume.metadata(device).await.unwrap().mode, 0o020644);
    assert_eq!(volume.entries(root).await.unwrap().len(), 4);
}

#[tokio::test]
async fn incremental_receive_binds_the_parent_identity_and_clones_its_original_path() {
    let dir = tempfile::tempdir().unwrap();
    let path = image(dir.path(), "incremental.img");
    let mut full = start();
    command(&mut full, 3, &[(15, b"file"), (3, &257u64.to_le_bytes())]);
    command(
        &mut full,
        15,
        &[
            (15, b"file"),
            (18, &0u64.to_le_bytes()),
            (19, &[0x75; 8192]),
        ],
    );
    command(&mut full, 21, &[]);
    let tx = Transaction::open_image(&path).await.unwrap();
    let root = tx.base().root();
    let base = tx.receive(root, &mut full.as_slice()).await.unwrap();
    let delta = |parent: u8, transid: u64| {
        let mut out = b"btrfs-stream\0\x01\0\0\0".to_vec();
        command(
            &mut out,
            2,
            &[
                (15, b"delta"),
                (1, &[44; 16]),
                (2, &40u64.to_le_bytes()),
                (20, &[parent; 16]),
                (21, &transid.to_le_bytes()),
            ],
        );
        command(&mut out, 11, &[(15, b"file")]);
        command(
            &mut out,
            3,
            &[(15, b"replacement"), (3, &258u64.to_le_bytes())],
        );
        command(
            &mut out,
            16,
            &[
                (15, b"replacement"),
                (18, &0u64.to_le_bytes()),
                (20, &[37; 16]),
                (21, &0u64.to_le_bytes()),
                (22, b"file"),
                (23, &4096u64.to_le_bytes()),
                (24, &4096u64.to_le_bytes()),
            ],
        );
        command(&mut out, 21, &[]);
        out
    };
    for wrong in [delta(36, 0), delta(37, 1)] {
        let tx = Transaction::open_image(&path).await.unwrap();
        assert!(matches!(
            tx.receive(root, &mut wrong.as_slice()).await,
            Err(ReceiveError::MissingParent)
        ));
    }
    // Sharing instead of materializing the clone must still verify the
    // requested parent sector before the new root can be published.
    use std::os::unix::fs::FileExt;
    let disk = File::options().read(true).write(true).open(&path).unwrap();
    let mut pair = [0; 8192];
    let at = (0..disk.metadata().unwrap().len() - 8192)
        .step_by(4096)
        .find(|&at| {
            disk.read_exact_at(&mut pair, at).unwrap();
            pair == [0x75; 8192]
        })
        .unwrap()
        + 4096;
    disk.write_all_at(&[0], at).unwrap();
    let tx = Transaction::open_image(&path).await.unwrap();
    assert!(matches!(
        tx.receive(root, &mut delta(37, 0).as_slice()).await,
        Err(ReceiveError::Write(WriteError::Base(
            btrfs_driver::Error::Corrupt
        )))
    ));
    disk.write_all_at(&[0x75], at).unwrap();
    let tx = Transaction::open_image(&path).await.unwrap();
    let branch = tx
        .receive(root, &mut delta(37, 0).as_slice())
        .await
        .unwrap();
    let parent = OpenOptions::new()
        .subvolume(base)
        .open_image(&path)
        .await
        .unwrap();
    let original = parent.lookup(root, b"file").await.unwrap();
    assert_eq!(parent.metadata(original).await.unwrap().size, 8192);
    let child = OpenOptions::new()
        .subvolume(branch)
        .open_image(&path)
        .await
        .unwrap();
    assert_eq!(
        child.snapshot_source(root).unwrap(),
        Some(parent.subvolume_uuid())
    );
    assert_eq!(
        child.lookup(root, b"file").await,
        Err(btrfs_driver::Error::NotFound)
    );
    let copied = child.lookup(root, b"replacement").await.unwrap();
    assert_eq!(
        child.read_bytes(copied, 0, 4096).await.unwrap()[..],
        [0x75; 4096]
    );
    let tree = Command::new("btrfs")
        .args(["inspect-internal", "dump-tree", "-t", "extent"])
        .arg(&path)
        .output()
        .unwrap();
    assert!(tree.status.success());
    assert!(
        String::from_utf8_lossy(&tree.stdout)
            .lines()
            .any(|line| line.contains("refs 2 gen") && line.contains("flags DATA"))
    );
    assert!(
        Command::new("btrfs")
            .args(["check", "--readonly", "--check-data-csum"])
            .arg(path)
            .output()
            .unwrap()
            .status
            .success()
    );
}

#[tokio::test]
async fn incremental_send_keeps_one_anchor_when_an_alias_splits_and_a_new_one_sorts_first() {
    let dir = tempfile::tempdir().unwrap();
    let source = image(dir.path(), "source.img");
    let mut tx = Transaction::open_image(&source).await.unwrap();
    let root = tx.base().root();
    let file = tx.create_file(root, b"y", 1, 2, 0o640).await.unwrap();
    tx.hard_link(file, root, b"z").unwrap();
    tx.set_xattr(file, b"user.stale", b"old").unwrap();
    tx.write(file, 0, &vec![0x55; 256 << 10]).await.unwrap();
    let gap = tx.create_file(root, b"sparse", 1, 2, 0o600).await.unwrap();
    tx.write(gap, 0, &[7; 8192]).await.unwrap();
    tx.commit().await.unwrap();
    let mut tx = Transaction::open_image(&source).await.unwrap();
    let base = tx.snapshot(5, root, b"base", true).unwrap();
    tx.unlink(root, b"z").unwrap();
    let detached = tx.create_file(root, b"z", 2, 3, 0o600).await.unwrap();
    tx.write(detached, 0, b"different").await.unwrap();
    tx.hard_link(file, root, b"a").unwrap();
    tx.remove_xattr(file, b"user.stale").unwrap();
    tx.write(file, 65535, b"crossing").await.unwrap();
    tx.punch_hole(gap, 0, 8192).await.unwrap();
    tx.commit().await.unwrap();
    let mut tx = Transaction::open_image(&source).await.unwrap();
    let delta = tx.snapshot(5, root, b"delta", true).unwrap();
    tx.commit().await.unwrap();
    let old = OpenOptions::new()
        .subvolume(base)
        .open_image(&source)
        .await
        .unwrap();
    let new = OpenOptions::new()
        .subvolume(delta)
        .open_image(&source)
        .await
        .unwrap();
    let mut complete = Vec::new();
    let mut update = Vec::new();
    old.send(b"base", &mut complete).await.unwrap();
    new.send_incremental(b"delta", &old, &mut update)
        .await
        .unwrap();
    assert!(update.len() < 4096);
    let destination = image(dir.path(), "destination.img");
    let mut received = 0;
    for stream in [complete, update] {
        let tx = Transaction::open_image(&destination).await.unwrap();
        received = tx.receive(root, &mut stream.as_slice()).await.unwrap();
    }
    let volume = OpenOptions::new()
        .subvolume(received)
        .open_image(&destination)
        .await
        .unwrap();
    let alias = volume.lookup(root, b"a").await.unwrap();
    assert_eq!(volume.lookup(root, b"y").await.unwrap(), alias);
    assert_eq!(volume.metadata(alias).await.unwrap().nlink, 2);
    assert_eq!(volume.get_xattr(alias, b"user.stale").await.unwrap(), None);
    assert_eq!(
        &volume.read_bytes(alias, 65534, 10).await.unwrap()[..],
        b"UcrossingU"
    );
    let separate = volume.lookup(root, b"z").await.unwrap();
    assert_ne!(separate, alias);
    assert_eq!(
        &volume.read_bytes(separate, 0, 12).await.unwrap()[..],
        b"different"
    );
    let hole = volume.lookup(root, b"sparse").await.unwrap();
    assert_eq!(volume.metadata(hole).await.unwrap().allocated, 0);
    assert_eq!(volume.metadata(hole).await.unwrap().size, 8192);
    assert!(
        Command::new("btrfs")
            .args(["check", "--readonly", "--check-data-csum"])
            .arg(destination)
            .output()
            .unwrap()
            .status
            .success()
    );
}

#[tokio::test]
async fn coalesced_writes_count_payload_not_spare_vector_capacity() {
    let dir = tempfile::tempdir().unwrap();
    let path = image(dir.path(), "receive.img");
    let mut stream = start();
    let len = 7 << 19;
    for (ino, name) in [(257u64, b"first".as_slice()), (258, b"second")] {
        command(&mut stream, 3, &[(15, name), (3, &ino.to_le_bytes())]);
        let data = vec![ino as u8; 48 << 10];
        for offset in (0..len).step_by(data.len()) {
            command(
                &mut stream,
                15,
                &[
                    (15, name),
                    (18, &(offset as u64).to_le_bytes()),
                    (19, &data[..data.len().min(len - offset)]),
                ],
            );
        }
    }
    command(&mut stream, 21, &[]);
    let tx = Transaction::open_image(&path).await.unwrap();
    let root = tx.base().root();
    let tree = tx.receive(root, &mut stream.as_slice()).await.unwrap();
    let result = OpenOptions::new()
        .subvolume(tree)
        .open_image(path)
        .await
        .unwrap();
    for (name, byte) in [(b"first".as_slice(), 1), (b"second", 2)] {
        let file = result.lookup(root, name).await.unwrap();
        assert_eq!(result.metadata(file).await.unwrap().size, len as u64);
        assert_eq!(
            result.read_bytes(file, len as u64 - 1, 1).await.unwrap()[..],
            [byte]
        );
    }
}
