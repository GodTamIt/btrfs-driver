//! Optional measurements of one successful mounted publication.

use std::{
    io,
    time::{Duration, Instant},
};

use crate::{device::PublicationTarget, members::DeviceId, storage::Physical};

/// Wall times for one generation, excluding staging and writer lock acquisition.
/// See [`crate::Mount::on_publication`].
#[derive(Debug, Default)]
#[non_exhaustive]
pub struct PublicationStats {
    /// Published superblock generation.
    pub generation: u64,
    /// File data staged before compression, excluding holes and reservations.
    pub staged_bytes: u64,
    /// Number of physical writes, including all replicas and superblocks.
    pub writes: usize,
    /// Total physical bytes passed to the devices.
    pub written_bytes: u64,
    /// Time computing the layout and encoding blocks.
    pub planning: Duration,
    /// Time submitting physical writes and waiting for durability, including barriers.
    pub publication: Duration,
    /// Time waiting for each device barrier, in publication order.
    pub barriers: Vec<Duration>,
    /// Time installing the next mounted generation, including draining old readers.
    pub handoff: Duration,
}

/// Measure the real target rather than inferring barriers from the layout.
pub(super) struct Timed<'a> {
    pub(super) target: &'a mut dyn PublicationTarget,
    pub(super) stats: &'a mut PublicationStats,
}

impl PublicationTarget for Timed<'_> {
    fn combine_limit(&self, at: Physical) -> usize {
        self.target.combine_limit(at)
    }

    fn write(&mut self, at: Physical, bytes: &[u8]) -> io::Result<()> {
        self.target.write(at, bytes)?;
        self.stats.writes += 1;
        self.stats.written_bytes += bytes.len() as u64;
        Ok(())
    }

    fn flush(&mut self, id: DeviceId) -> io::Result<()> {
        let start = Instant::now();
        self.target.flush(id)?;
        self.stats.barriers.push(start.elapsed());
        Ok(())
    }
}
