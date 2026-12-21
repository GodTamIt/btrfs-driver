//! Recompute the physical bytes of missing members from the survivors.

use super::{Logical, Physical, Storage, multiply};
use crate::{Error, Result};

/// `target ^= coefficient * input`, in the field used by Q.
fn accumulate(target: &mut [u8], coefficient: u8, input: &[u8]) {
    if coefficient == 1 {
        for (sum, &byte) in target.iter_mut().zip(input) {
            *sum ^= byte;
        }
        return;
    }
    // A stripe unit is far longer than the table of products.
    let products: [u8; 256] = std::array::from_fn(|byte| multiply(coefficient, byte as u8));
    for (sum, &byte) in target.iter_mut().zip(input) {
        *sum ^= products[usize::from(byte)];
    }
}

fn invert(value: u8) -> Result<u8> {
    (1..=u8::MAX)
        .find(|&n| multiply(value, n) == 1)
        .ok_or(Error::Corrupt)
}

impl Storage {
    /// Returns the bytes at `offset` within each stripe of one group that
    /// belongs to a missing member. The range must stay in one stripe unit.
    ///
    /// Nothing here is verified: free sectors have no checksum, but still
    /// contribute to parity. The caller must scrub the result as a whole.
    pub(crate) async fn absent(
        &self,
        start: Logical,
        offset: u64,
        len: usize,
    ) -> Result<Vec<(Physical, Vec<u8>)>> {
        let (stripes, span) = self.stripes(start)?;
        let layout = &self.chunks.ranges.get(&start).ok_or(Error::Corrupt)?.layout;
        if offset % layout.unit + len as u64 > layout.unit
            || offset.checked_add(len as u64).is_none_or(|end| end > span)
        {
            return Err(Error::Corrupt);
        }
        let at = |column: usize| Physical {
            offset: stripes[column].offset + offset,
            ..stripes[column]
        };
        let present = |column: usize| self.members.attached(stripes[column].device);
        let read = async |column: usize| {
            let at = at(column);
            let mut bytes = vec![0; len];
            self.members.read(at.device, at.offset, &mut bytes).await?;
            Ok::<_, Error>(bytes)
        };
        let mut lost = Vec::new();
        if layout.parity == 0 {
            for column in (0..stripes.len()).filter(|&column| !present(column)) {
                let first = column - column % layout.copies;
                let source = (first..first + layout.copies)
                    .find(|&copy| present(copy))
                    .ok_or(Error::UnavailableChunk(start.0))?;
                lost.push((at(column), read(source).await?));
            }
            return Ok(lost);
        }
        // Number the lanes of this row as data, then P, then Q.
        let width = stripes.len();
        let rotation = (offset / layout.unit % width as u64) as usize;
        let column = |lane: usize| (lane + rotation) % width;
        let missing: Vec<_> = (0..width).filter(|&lane| !present(column(lane))).collect();
        if missing.is_empty() {
            return Ok(lost);
        }
        let (p, q) = (layout.data, layout.data + 1);
        let mut coefficients = vec![1; layout.data];
        for lane in 1..layout.data {
            coefficients[lane] = multiply(coefficients[lane - 1], 2);
        }
        // Sums over the surviving lanes. Including a stored P or Q turns the
        // sum into the contribution of the missing data alone.
        let mut sums = [vec![0; len], vec![0; len]];
        for lane in (0..width).filter(|lane| !missing.contains(lane)) {
            let bytes = read(column(lane)).await?;
            if lane != q {
                accumulate(&mut sums[0], 1, &bytes);
            }
            if lane != p {
                let factor = coefficients.get(lane).copied().unwrap_or(1);
                accumulate(&mut sums[1], factor, &bytes);
            }
        }
        let [mut plain, mut weighted] = sums;
        let data: Vec<_> = missing.iter().copied().filter(|&n| n < p).collect();
        match data[..] {
            [] => {}
            [lane] if !missing.contains(&p) => {
                lost.push((at(column(lane)), plain.clone()));
                // Complete the weighted sum in case Q is missing as well.
                accumulate(&mut weighted, coefficients[lane], &plain);
            }
            [lane] if layout.parity == 2 && !missing.contains(&q) => {
                let mut bytes = vec![0; len];
                accumulate(&mut bytes, invert(coefficients[lane])?, &weighted);
                accumulate(&mut plain, 1, &bytes);
                lost.push((at(column(lane)), bytes));
            }
            [a, b] if layout.parity == 2 && missing.len() == 2 => {
                // a + b = plain and ca*a + cb*b = weighted.
                accumulate(&mut weighted, coefficients[b], &plain);
                let mut first = vec![0; len];
                let divisor = coefficients[a] ^ coefficients[b];
                accumulate(&mut first, invert(divisor)?, &weighted);
                accumulate(&mut plain, 1, &first);
                lost.push((at(column(a)), first));
                lost.push((at(column(b)), plain));
                return Ok(lost);
            }
            _ => return Err(Error::UnavailableChunk(start.0)),
        }
        if missing.contains(&p) {
            lost.push((at(column(p)), plain));
        }
        if missing.contains(&q) {
            lost.push((at(column(q)), weighted));
        }
        Ok(lost)
    }
}
