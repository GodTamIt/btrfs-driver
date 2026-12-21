//! Reasons a readable volume may not admit a complete editing or scrub walk.

use std::fmt;

/// Preserve unknown bits as well as the names the format crate understands.
pub(crate) fn describe_flags(
    f: &mut fmt::Formatter<'_>,
    flags: impl bitflags::Flags<Bits = u64>,
) -> fmt::Result {
    write!(f, "{:#x}", flags.bits())?;
    for (name, _) in flags.iter_names() {
        write!(f, " {name}")?;
    }
    Ok(())
}

/// A layout outside the checked subset. Tree and device IDs are on-disk IDs,
/// not positions in the list of input paths.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum LayoutError {
    /// Superblock state or compatibility bits cannot be preserved by the editor.
    Superblock {
        /// On-disk superblock flags.
        flags: u64,
        /// Compatible feature mask.
        compat: u64,
    },
    /// A live legacy space cache, with its recorded generation.
    SpaceCacheV1(u64),
    /// The read-only compatible feature mask lacks a usable free-space policy.
    FreeSpaceFlags(u64),
    /// The device is too short or its superblock locations do not match.
    DeviceGeometry(u64),
    /// No further writable generation can be published.
    GenerationExhausted,
    /// An unknown tree ID in the root index.
    UnknownTree(u64),
    /// A root item has incompatible identity, flags or transaction fields.
    RootItem(u64),
    /// A root is being dropped or lacks exactly one live reference.
    RootRemoval(u64),
    /// Recorded tree byte usage does not match its reachable blocks.
    TreeUsage(u64),
    /// An active relocation tree still contains file mappings.
    Relocation,
    /// A complete walk exceeds the per-tree block budget.
    TreeBlocks {
        /// Tree being visited.
        tree: u64,
        /// Maximum number of blocks, including internal nodes.
        limit: usize,
    },
    /// A complete walk exceeds the per-tree record budget.
    TreeItems {
        /// Tree being visited.
        tree: u64,
        /// Maximum number of leaf items.
        limit: usize,
    },
    /// All filesystem trees together exceed this block budget.
    FilesystemBlocks(usize),
    /// Unchecksummed allocations prevent authentication of all members or histories.
    UncheckedData,
    /// Quota counters are marked stale, still being scanned or wrong.
    /// [`Transaction::rescan_quotas`](crate::Transaction::rescan_quotas) rebuilds them.
    QuotaCounters,
}

impl fmt::Display for LayoutError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Superblock { flags, compat } => write!(
                f,
                "unsupported superblock state {flags:#x}, compatible features {compat:#x}"
            ),
            Self::SpaceCacheV1(generation) => {
                write!(f, "live v1 space cache at generation {generation}")
            }
            Self::FreeSpaceFlags(bits) => {
                f.write_str(
                    "invalid free-space tree or unsupported read-only compatible features ",
                )?;
                describe_flags(f, btrfs_diskformat::CompatRoFlags::from_bits_retain(*bits))
            }
            Self::DeviceGeometry(id) => write!(
                f,
                "device {id}: expected sufficient capacity and the same two or more superblock locations"
            ),
            Self::GenerationExhausted => f.write_str("Btrfs generation counter exhausted"),
            Self::UnknownTree(id) => write!(f, "unsupported Btrfs tree {id}"),
            Self::RootItem(id) => write!(
                f,
                "tree {id}: unsupported root identity, flags or transaction fields"
            ),
            Self::RootRemoval(id) => {
                write!(f, "tree {id}: pending drop or unsupported reference count")
            }
            Self::TreeUsage(id) => {
                write!(f, "tree {id}: recorded bytes do not match reachable blocks")
            }
            Self::Relocation => f.write_str("active Btrfs data relocation"),
            Self::TreeBlocks { tree, limit } => {
                write!(f, "tree {tree} exceeds the {limit}-block editing limit")
            }
            Self::TreeItems { tree, limit } => {
                write!(f, "tree {tree} exceeds the {limit}-item editing limit")
            }
            Self::FilesystemBlocks(limit) => write!(
                f,
                "filesystem trees exceed the combined {limit}-block editing limit"
            ),
            Self::UncheckedData => f.write_str(
                "NODATASUM allocations prevent verification of the complete member history",
            ),
            Self::QuotaCounters => f.write_str("quota counters need a rescan"),
        }
    }
}

impl std::error::Error for LayoutError {}

impl From<LayoutError> for crate::WriteError {
    fn from(issue: LayoutError) -> Self {
        Self::Base(crate::Error::Layout(issue))
    }
}
