//! Generate the shared Btrfs images on Linux or verify a transferred pair on any host.

use std::{env, path::Path};

use btrfs_conformance::{Result, check_images};

fn main() -> Result<()> {
    let mut args = env::args_os().skip(1);
    let usage = "usage: btrfs-conformance <generate|check> DIRECTORY";
    let (Some(action), Some(dir), None) = (args.next(), args.next(), args.next()) else {
        return Err(usage.into());
    };
    let path = Path::new(&dir);
    match action.to_str() {
        #[cfg(target_os = "linux")]
        Some("generate") => btrfs_conformance::generate(path)?,
        #[cfg(not(target_os = "linux"))]
        Some("generate") => return Err("generate the images on Linux with mkfs.btrfs".into()),
        Some("check") => (),
        _ => return Err(usage.into()),
    }
    check_images(path)
}
