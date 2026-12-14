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
