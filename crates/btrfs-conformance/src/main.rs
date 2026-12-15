//! Generate disposable Btrfs images on Linux or verify a transferred set on any host.

use std::{env, path::Path};

use btrfs_conformance::{Result, check_compat, check_images};

#[cfg(target_os = "linux")]
mod fuzz;

fn main() -> Result<()> {
    let mut args = env::args_os().skip(1);
    let usage = "usage: btrfs-conformance <generate|check|generate-compat|check-compat> DIRECTORY | check-members MEMBER...";
    let action = args.next().ok_or(usage)?;
    if action == "check-members" {
        return btrfs_conformance::check_members(&args.collect::<Vec<_>>());
    }
    #[cfg(target_os = "linux")]
    if action == "guest-reflinks" && args.len() == 0 {
        let cmdline = std::fs::read_to_string("/proc/cmdline")?;
        if cmdline.trim_end().ends_with(" -- send 3") {
            let source = std::fs::File::open("/mnt/backup/ancestor")?;
            let dest = std::fs::File::create_new("/mnt/source/reused")?;
            rustix::fs::ioctl_ficlone(&dest, &source)?;
            return Ok(());
        }
        if !cmdline.trim_end().ends_with(" -- fuse-mixed 1") {
            return Err("expected the private mixed-group or replication guest".into());
        }
        let dir = Path::new("/busy/reflinks");
        std::fs::create_dir(dir)?;
        let mut source = std::fs::File::create_new(dir.join("source"))?;
        std::io::Write::write_all(&mut source, &[0x41; 8192])?;
        source.sync_all()?;
        for index in 0..200 {
            let dest = std::fs::File::create_new(dir.join(index.to_string()))?;
            rustix::fs::ioctl_ficlone(&dest, &source)?;
        }
        return Ok(());
    }
    #[cfg(target_os = "linux")]
    if action == "guest-receive" && args.len() == 0 {
        if !std::fs::read_to_string("/proc/cmdline")?
            .trim_end()
            .ends_with(" -- send 3")
        {
            return Err("expected the private replication guest".into());
        }
        return futures_lite::future::block_on(async {
            for path in ["/tmp/linux.stream", "/tmp/delta.stream"] {
                let tx = btrfs_driver::Transaction::open_image("/tmp/work.img").await?;
                let root = tx.base().root();
                let source = std::io::BufReader::new(std::fs::File::open(path)?);
                let mut input = futures_lite::io::AssertAsync::new(source);
                let id = tx.receive(root, &mut input).await?;
                println!("Received tree {id}");
            }
            Ok(())
        });
    }
    #[cfg(target_os = "linux")]
    if action == "send-stream" || action == "send-stream-v2" {
        let (Some(source), Some(id), Some(name), parent, None) = (
            args.next(),
            args.next(),
            args.next(),
            args.next(),
            args.next(),
        ) else {
            return Err(
                "usage: btrfs-conformance send-stream[-v2] SOURCE SUBVOLUME_ID NAME [PARENT_ID] > STREAM".into(),
            );
        };
        let id = id.to_str().ok_or("invalid subvolume ID")?.parse()?;
        return futures_lite::future::block_on(async {
            let volume = btrfs_driver::OpenOptions::new()
                .subvolume(id)
                .open_paths([&source])
                .await?;
            // This process has one task; blocking on the external sink cannot
            // stall another filesystem operation on the same executor.
            let mut sink = futures_lite::io::AssertAsync::new(std::io::stdout().lock());
            let parent = if let Some(parent) = parent {
                let id = parent.to_str().ok_or("invalid parent ID")?.parse()?;
                Some(
                    btrfs_driver::OpenOptions::new()
                        .subvolume(id)
                        .open_paths([&source])
                        .await?,
                )
            } else {
                None
            };
            if action == "send-stream-v2" {
                volume
                    .send_v2(name.as_encoded_bytes(), parent.as_ref(), &mut sink)
                    .await?;
            } else if let Some(parent) = parent {
                volume
                    .send_incremental(name.as_encoded_bytes(), &parent, &mut sink)
                    .await?;
            } else {
                volume.send(name.as_encoded_bytes(), &mut sink).await?;
            }
            Ok(())
        });
    }
    #[cfg(target_os = "linux")]
    if action == "guest-simple-quotas" && args.len() == 0 {
        return futures_lite::future::block_on(guest_simple_quotas());
    }
    #[cfg(target_os = "linux")]
    if action == "guest-snapshots" && args.len() == 0 {
        return futures_lite::future::block_on(guest_snapshots());
    }
    #[cfg(target_os = "linux")]
    if action == "compare-mount" {
        let (Some(image), Some(root), Some(seed), None) =
            (args.next(), args.next(), args.next(), args.next())
        else {
            return Err(
                "usage: btrfs-conformance compare-mount IMAGE_OR_DEVICE MOUNTPOINT SEED".into(),
            );
        };
        return fuzz::compare_mount(
            Path::new(&image),
            Path::new(&root),
            seed.to_str().ok_or("invalid seed")?.parse()?,
        );
    }
    #[cfg(target_os = "linux")]
    if action == "fuzz-populate" {
        let (Some(seed), Some(steps), None) = (args.next(), args.next(), args.next()) else {
            return Err("use scripts/array-fixtures.sh NEW_DIRECTORY fuzz".into());
        };
        return fuzz::populate(seed, steps);
    }
    let (Some(dir), None) = (args.next(), args.next()) else {
        return Err(usage.into());
    };
    let path = Path::new(&dir);
    match action.to_str() {
        #[cfg(target_os = "linux")]
        Some("generate") => {
            btrfs_conformance::generate(path)?;
            check_images(path)
        }
        #[cfg(target_os = "linux")]
        Some("generate-compat") => btrfs_conformance::generate_compat(path),
        #[cfg(not(target_os = "linux"))]
        Some("generate" | "generate-compat") => {
            Err("generate the images on Linux with mkfs.btrfs".into())
        }
        Some("check") => check_images(path),
        Some("check-compat") => check_compat(path),
        _ => Err(usage.into()),
    }
}

#[cfg(target_os = "linux")]
fn guest_disk(profile: &str) -> Result<&'static str> {
    if !std::fs::read_to_string("/proc/cmdline")?
        .trim_end()
        .ends_with(&format!(" -- {profile} 1"))
        || std::fs::read_to_string("/proc/mounts")?
            .lines()
            .any(|line| line.starts_with("/dev/vda "))
    {
        return Err("expected the private guest and an unmounted virtual disk".into());
    }
    Ok("/dev/vda")
}

/// Re-enable allocation-owner accounting with existing files on the disk.
#[cfg(target_os = "linux")]
async fn guest_simple_quotas() -> Result<()> {
    use btrfs_driver::{Mount, WritePosition};
    let mount = Mount::open_path(guest_disk("fuse-squota")?).await?;
    mount.set_quotas_enabled(false).await?;
    if mount.quotas().await?.is_some() {
        return Err("quota tree survived disable".into());
    }
    mount.enable_simple_quotas().await?;
    let id = mount
        .create_file(mount.root(), b"charged", 0, 0, 0o644)
        .await?;
    mount
        .write(id, WritePosition::Append, &[0x52; 16384])
        .await?;
    Ok(())
}

/// Exercise both default-root changes and COW before handing the disk back to Linux.
#[cfg(target_os = "linux")]
async fn guest_snapshots() -> Result<()> {
    use btrfs_driver::{Mount, OpenOptions, WritePosition};
    guest_disk("fuse-subvolume")?;
    let top = OpenOptions::new()
        .subvolume(5)
        .open_writable_paths(["/dev/vda"])
        .await?;
    let root = top.root();
    // The Linux verifier mounts nodev and only inspects the inode types.
    let device = |minor| Some(btrfs_driver::DeviceNumber { major: 511, minor });
    top.mknod(root, b"fifo", 0, 0, 0o010600, None).await?;
    top.mknod(root, b"socket", 0, 0, 0o140600, None).await?;
    top.mknod(root, b"character", 0, 0, 0o020000, device(4097))
        .await?;
    top.mknod(root, b"block", 0, 0, 0o060000, device(4098))
        .await?;
    let source = top.create_subvolume(root, b"rust", 0, 0, 0o750).await?;
    drop(top);
    let tree = OpenOptions::new()
        .subvolume(source)
        .open_writable_paths(["/dev/vda"])
        .await?;
    let file = tree.create_file(tree.root(), b"data", 0, 0, 0o644).await?;
    tree.write_owned(file, WritePosition::Append, std::fs::read("/original")?)
        .await?;
    let piece = tree.create_file(tree.root(), b"piece", 0, 0, 0o644).await?;
    if tree.copy_file_range(file, 16384, piece, 0, 65536).await? != 65536 {
        return Err("short range clone".into());
    }
    drop(tree);
    let top = OpenOptions::new()
        .subvolume(5)
        .open_writable_paths(["/dev/vda"])
        .await?;
    top.set_quotas_enabled(true).await?;
    let family = btrfs_driver::QgroupId::new(1, 42).ok_or("invalid group ID")?;
    top.create_qgroup(family).await?;
    let frozen = top.snapshot(source, root, b"frozen", true).await?;
    let work = top.snapshot(frozen, root, b"default", false).await?;
    for id in [source, frozen, work] {
        let child = btrfs_driver::QgroupId::new(0, id).ok_or("invalid subvolume ID")?;
        top.set_qgroup_parent(child, family, true).await?;
    }
    top.set_quota_limits(family, Some(4 << 20), None).await?;
    top.set_default_subvolume(work).await?;
    top.delete_subvolume(root, b"rust").await?;
    drop(top);
    let work = Mount::open_path("/dev/vda").await?;
    let file = work.lookup(work.root(), b"data").await?;
    work.write(file, WritePosition::Offset(4094), b"edited")
        .await?;
    if work.defragment_range(file, 0..u64::MAX).await? != Some(0..131072) {
        return Err("expected one fragmented snapshot run".into());
    }
    // Simulate losing an open description without its final release. Linux
    // must recognize and reclaim the zero-link inode on its next mount.
    let orphan = work
        .create_file(work.root(), b"temporary", 0, 0, 0o600)
        .await?;
    work.retain_file(orphan).await?;
    work.unlink(work.root(), b"temporary").await?;
    work.write(orphan, WritePosition::Append, &[0x75; 8192])
        .await?;
    Ok(())
}
