use std::fmt;

/// Seed and verify the same two files regardless of timed order.
pub(super) const TARGETS: [&str; 2] = ["overwrite-batch", "overwrite-sync"];

/// One adapter process and one client, never shared across modes or trials.
#[derive(Clone, Copy)]
pub(super) struct Trial {
    number: u8,
    arm_order: usize,
    /// Read-cache setting, `writable` or `buffered`.
    pub(super) mode: &'static str,
}

impl Trial {
    /// Reverse the read-only and writable groups separately on even trials.
    pub(super) fn arms(number: u8) -> impl Iterator<Item = Self> {
        let mut modes = ["off", "lookups", "full", "writable", "buffered"];
        if number.is_multiple_of(2) {
            modes[..3].reverse();
            modes[3..].reverse();
        }
        modes
            .into_iter()
            .enumerate()
            .map(move |(index, mode)| Self {
                number,
                arm_order: index + 1,
                mode,
            })
    }

    /// Both arms use the same order. Cross it with both arm orders every four trials.
    pub(super) fn targets(self) -> [&'static str; 2] {
        let mut targets = TARGETS;
        if (self.number - 1) % 4 >= 2 {
            targets.reverse();
        }
        targets
    }

    /// Whether this arm runs the two overwrites.
    pub(super) fn writable(self) -> bool {
        matches!(self.mode, "writable" | "buffered")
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
                format!("BTRFS_TIMING trial=2 mode=buffered arm_order=4 {fields}")
            );
        }
    }

    #[test]
    fn writable_arms_pair_targets_and_cross_both_orders() {
        let mut orders = Vec::new();
        for number in 1..=4 {
            let mut writes = Trial::arms(number).filter(|arm| arm.writable());
            let first = writes.next().unwrap();
            let second = writes.next().unwrap();
            assert!(writes.next().is_none());
            assert_eq!(first.targets(), second.targets());
            orders.push((first.mode, second.mode, first.targets()[0]));
        }
        assert_eq!(
            orders,
            [
                ("writable", "buffered", "overwrite-batch"),
                ("buffered", "writable", "overwrite-batch"),
                ("writable", "buffered", "overwrite-sync"),
                ("buffered", "writable", "overwrite-sync"),
            ]
        );
    }
}
