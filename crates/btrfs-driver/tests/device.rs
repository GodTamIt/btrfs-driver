//! Path inputs backed only by disposable files.
#![cfg(target_os = "linux")]

use std::{
    ffi::OsStr,
    fs::{self, File},
    os::unix::{ffi::OsStrExt, net::UnixListener},
    process::Command,
};

use btrfs_driver::{DeviceOperation, Error, OpenOptions, Volume};
use tempfile::tempdir;

#[tokio::test]
async fn path_errors_are_distinct_from_invalid_metadata() {
    let dir = tempdir().unwrap();
    let image = dir.path().join(OsStr::from_bytes(b"blank-\xff.img"));
    let missing = dir.path().join("missing.img");
    let socket = dir.path().join("socket");
    let _listener = UnixListener::bind(&socket).unwrap();
    fs::write(&image, [0; 513]).unwrap();

    let options = OpenOptions::new();
    assert!(matches!(
        options.clone().open_paths(std::iter::empty::<&str>()).await,
        Err(Error::NotFound)
    ));
    for invalid in [missing.as_path(), socket.as_path(), dir.path()] {
        assert!(matches!(
            options.clone().open_paths([image.as_path(), invalid]).await,
            Err(Error::Device {
                operation: DeviceOperation::Open(1),
                ..
            })
        ));
    }
    assert!(matches!(
        Volume::open_image(missing).await,
        Err(Error::Device {
            operation: DeviceOperation::Open(0),
            kind: std::io::ErrorKind::NotFound,
            code: Some(_)
        })
    ));
    assert!(matches!(
        Volume::open_image(&image).await,
        Err(Error::Corrupt)
    ));
    assert!(matches!(
        options.open_paths([&image]).await,
        Err(Error::Corrupt)
    ));
}

#[tokio::test]
async fn members_are_explicit_and_order_independent() {
    let dir = tempdir().unwrap();
    let paths = ["one.img", "two.img"].map(|name| dir.path().join(name));
    for path in &paths {
        File::create_new(path).unwrap().set_len(256 << 20).unwrap();
    }
    let output = Command::new("mkfs.btrfs")
        .args(["-q", "-m", "raid1", "-d", "raid1"])
        .args(&paths)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );

    let options = OpenOptions::new().cache_bytes(0).subvolume(5);
    assert!(matches!(
        options.clone().open_image(&paths[0]).await,
        Err(Error::Unsupported)
    ));
    assert!(matches!(
        options.clone().open_paths([&paths[0], &paths[0]]).await,
        Err(Error::Corrupt)
    ));
    let volume = options.open_paths(paths.iter().rev()).await.unwrap();
    assert_eq!(volume.device_count(), 2);
    assert_eq!(volume.total_bytes(), 512 << 20);
    assert!(volume.entries(volume.root()).await.unwrap().is_empty());
}
