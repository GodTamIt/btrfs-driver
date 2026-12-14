//! Differential checks against the Linux Btrfs driver.

use std::{ffi::OsString, fs, path::Path};

use btrfs_conformance::Result;

mod compare;
mod generate;
mod write;

pub(super) use compare::compare_mount;

/// Generates a workload only for the boot parameters and mount supplied by array-guest.sh.
pub(super) fn populate(seed: OsString, steps: OsString) -> Result<()> {
    let seed = seed.into_string().map_err(|_| "invalid seed")?;
    let steps = steps.into_string().map_err(|_| "invalid steps")?;
    let boot = fs::read_to_string("/proc/cmdline")?;
    let writing = boot
        .trim_end()
        .ends_with(&format!(" -- fuzz-write 1 {seed} {steps}"));
    if !(writing
        || ["fuzz", "fuzz-zstd", "fuzz-zlib"].iter().any(|profile| {
            boot.trim_end()
                .ends_with(&format!(" -- {profile} 1 {seed} {steps}"))
        }))
        || !fs::read_to_string("/proc/mounts")?
            .lines()
            .any(|line| line.starts_with("/dev/vda /mnt btrfs rw,"))
    {
        return Err("expected the private array guest and its Btrfs mount".into());
    }
    let seed = seed.parse()?;
    let steps = steps.parse()?;
    if !(1..=1024).contains(&steps) {
        return Err("expected 1..1024 steps".into());
    }
    let root = Path::new("/mnt");
    if fs::read_dir(root)?.next().is_some() {
        return Err("expected a fresh filesystem".into());
    }
    if writing {
        futures_lite::future::block_on(write::run(Path::new("/tmp/work.img"), root, seed, steps))
    } else {
        generate::populate(root, seed, steps)
    }
}

/// SplitMix64. The operation stream must not depend on the host RNG or on
/// how many bytes a particular write or read consumes.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut x = self.0;
        x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        x ^ (x >> 31)
    }

    fn pick<T: Clone>(&mut self, choices: &[T]) -> T {
        choices[(self.next() % choices.len() as u64) as usize].clone()
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}
