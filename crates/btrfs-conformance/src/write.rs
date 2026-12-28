//! Writable native mount checks shared by FUSE, WinFsp and FSKit.

use std::{
    fs::{self, File},
    io::{ErrorKind, Read, Seek, SeekFrom, Write},
    path::Path,
};

use btrfs_driver::Volume;
use futures_lite::future::block_on;

use crate::{Fixture, Mount, Result, View, fixtures, payload, scratch, verify};

/// Supplies a verified, private copy of `populated.img` to a native adapter.
///
/// Uses the same `BTRFS_FIXTURES` directory as [`crate::test_mounts`]. The
/// callback must run [`check_mount`] on its writable mount and release the
/// image before returning, even on error. After unmount this checks the source
/// digest and reads the committed changes through a fresh [`Volume`].
///
/// # Errors
///
/// Returns an error if fixture preparation, the callback or verification fails.
/// Failures after handing off the image leave the private directory in place.
pub fn test_mount(mount: impl FnOnce(&Path) -> Result<()>) -> Result<()> {
    let mut temp = scratch()?;
    let dir = fixtures(temp.path())?;
    let fixture = Fixture::Populated;
    fixture.with_copy(&dir, &mut temp, |image, manifest| {
        let result = mount(image);
        result.and(verify(&dir.join(fixture.filename()), fixture, manifest))?;
        let volume = block_on(Volume::open_image(image))?;
        check(&volume)
    })
}

/// Exercises file and namespace changes on a disposable [`test_mount`] copy.
///
/// Creates `conformance/` exclusively. Other adapter checks may edit the rest
/// of the fixture except `docs/hello`, which must survive unchanged.
///
/// # Errors
///
/// Returns an error if an operation fails, a forbidden change succeeds, or a
/// reader observes stale data or metadata.
pub fn check_mount(root: &Path) -> Result<()> {
    let view = Mount(root);
    view.expect_file("docs/hello", &payload())?;
    let dir = root.join("conformance");
    fs::create_dir(&dir)?;
    let staging = dir.join("staging");
    fs::create_dir(&staging)?;
    let draft = staging.join("draft");
    {
        let mut writer = File::create_new(&draft)?;
        let reader = File::open(&draft)?;
        writer.write_all(&[0xa5; 8192])?;
        writer.seek(SeekFrom::Start(4094))?;
        writer.write_all(b"Btrfs!")?;
        writer.set_len(4101)?;
        if reader.metadata()?.len() != 4101 {
            return Err("open reader missed truncation".into());
        }
        writer.set_len(8192)?;
        let mut append = File::options().append(true).open(&draft)?;
        append.write_all(b"\0end")?;
        append.sync_all()?;
        let expected = expected();
        let mut bytes = Vec::new();
        reader
            .take(expected.len() as u64 + 1)
            .read_to_end(&mut bytes)?;
        if bytes != expected {
            return Err("open reader missed overwrite, zero extension or append".into());
        }
    }
    match File::create_new(&draft) {
        Err(e) if e.kind() == ErrorKind::AlreadyExists => (),
        Err(e) => return Err(e.into()),
        Ok(_) => return Err("exclusive create replaced the draft".into()),
    }
    if fs::remove_dir(&staging).is_ok() {
        return Err("removed a nonempty directory".into());
    }
    let saved = dir.join("saved");
    fs::write(&saved, b"old contents")?;
    view.expect_file("conformance/saved", b"old contents")?;
    fs::rename(&draft, &saved)
        .map_err(|error| format!("replace {saved:?} with {draft:?}: {error}"))?;
    view.expect_directory("conformance/staging", &[])?;
    fs::remove_dir(staging)?;
    let unused = dir.join("unused");
    File::create_new(&unused)?;
    fs::remove_file(unused)?;
    let tree = dir.join("tree");
    for path in [tree.clone(), tree.join("nested"), tree.join("nested/empty")] {
        fs::create_dir(&path)?;
        for name in ["first", "second"] {
            fs::write(path.join(name), b"unwanted")?;
        }
    }
    // A recursive removal keeps each directory open while it deletes it.
    fs::remove_dir_all(&tree)
        .map_err(|error| format!("remove {tree:?} with its contents: {error}"))?;
    check(&view)
}

/// Checks the saved data and namespace again on a fresh read-only mount.
///
/// # Errors
///
/// Returns an error if the changes made by [`check_mount`] are not visible,
/// the untouched file changed, or a read fails.
pub fn check_remount(root: &Path) -> Result<()> {
    check(&Mount(root))
}

fn expected() -> Vec<u8> {
    let mut bytes = vec![0xa5; 4094];
    bytes.extend_from_slice(b"Btrfs!\xa5");
    bytes.resize(8192, 0);
    bytes.extend_from_slice(b"\0end");
    bytes
}

fn check(view: &impl View) -> Result<()> {
    view.expect_directory("conformance", &["saved"])?;
    for path in [
        "conformance/staging",
        "conformance/unused",
        "conformance/tree",
    ] {
        if view.stat(path)?.is_some() {
            return Err(format!("removed name /{path} is still visible").into());
        }
    }
    view.expect_file("conformance/saved", &expected())?;
    view.expect_file("docs/hello", &payload())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_stale_names_and_resurrected_bytes() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        fs::create_dir(root.join("docs"))?;
        fs::write(root.join("docs/hello"), payload())?;
        check_mount(root)?;
        check_remount(root)?;
        let removed = root.join("conformance/unused");
        File::create_new(&removed)?;
        assert!(check_remount(root).is_err());
        fs::remove_file(removed)?;
        let mut file = File::options()
            .write(true)
            .open(root.join("conformance/saved"))?;
        file.seek(SeekFrom::Start(4101))?;
        file.write_all(&[0xa5])?;
        assert!(check_remount(root).is_err());
        Ok(())
    }
}
