use std::fmt;

/// Seed and verify the same two files regardless of timed order.
pub(super) const TARGETS: [&str; 2] = ["overwrite-batch", "overwrite-sync"];

/// One adapter process and one client, never shared across modes or trials.
#[derive(Clone, Copy)]
pub(super) struct Trial {
    number: u8,
    arm_order: usize,
    /// Adapter policy and backing image cache mode.
    pub(super) mode: &'static str,
}

impl Trial {
    /// Run both target orders before rotating the writable policies.
    pub(super) fn arms(number: u8) -> impl Iterator<Item = Self> {
        let mut modes = [
            "off",
            "lookups",
            "full",
            "writable",
            "buffered",
            "writeback",
            "direct",
        ];
        if number.is_multiple_of(2) {
            modes[..3].reverse();
        }
        modes[3..].rotate_left(usize::from((number - 1) / 2 % 4));
        modes
            .into_iter()
            .enumerate()
            .map(move |(index, mode)| Self {
                number,
                arm_order: index + 1,
                mode,
            })
    }

    /// All writable arms of a trial run the same target first.
    pub(super) fn targets(self) -> [&'static str; 2] {
        let mut targets = TARGETS;
        if self.number.is_multiple_of(2) {
            targets.reverse();
        }
        targets
    }

    /// Whether this arm runs the two overwrites.
    pub(super) fn writable(self) -> bool {
        matches!(self.mode, "writable" | "buffered" | "writeback" | "direct")
    }

    /// The direct arm changes only the backing image's cache policy.
    pub(super) fn server_args(self) -> Vec<&'static str> {
        match self.mode {
            "writable" => vec!["--write", "--sync"],
            "buffered" => vec!["--write", "--buffered"],
            "writeback" => vec!["--write"],
            "direct" => vec!["--write", "--direct-image"],
            mode => vec!["--read-cache", mode],
        }
    }

    /// Label a timing record without interpreting the server's fields.
    pub(super) fn timing(self, line: &str) -> Option<String> {
        let fields = line.strip_prefix("BTRFS_TIMING ")?;
        Some(format!("BTRFS_TIMING {self} {fields}"))
    }
}

impl fmt::Display for Trial {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "trial={} mode={} arm_order={}",
            self.number, self.mode, self.arm_order
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn server_timings_identify_the_arm_and_preserve_fields() {
        let arm = Trial::arms(2).find(|arm| arm.writable()).unwrap();
        assert_eq!(arm.timing("Mounted writable"), None);
        for fields in ["publication id=3", "flush us=120"] {
            let line = arm.timing(&format!("BTRFS_TIMING {fields}")).unwrap();
            assert_eq!(
                line,
                format!("BTRFS_TIMING trial=2 mode=writable arm_order=4 {fields}")
            );
        }
    }

    #[test]
    fn writable_arms_select_distinct_policies() {
        let mut arms = Trial::arms(1).filter(|arm| arm.writable());
        assert_eq!(arms.next().unwrap().server_args(), ["--write", "--sync"]);
        assert_eq!(
            arms.next().unwrap().server_args(),
            ["--write", "--buffered"]
        );
        assert_eq!(arms.next().unwrap().server_args(), ["--write"]);
        assert_eq!(
            arms.next().unwrap().server_args(),
            ["--write", "--direct-image"]
        );
    }

    #[test]
    fn writable_arms_pair_targets_and_cross_both_orders() {
        let mut orders = std::collections::HashSet::new();
        for number in 1..=8 {
            let arms: Vec<_> = Trial::arms(number).filter(|arm| arm.writable()).collect();
            assert_eq!(arms.len(), 4);
            for arm in &arms {
                assert_eq!(arms[0].targets(), arm.targets());
                assert!(orders.insert((arm.mode, arm.arm_order, arm.targets()[0])));
            }
        }
        assert_eq!(orders.len(), 32);
    }
}
