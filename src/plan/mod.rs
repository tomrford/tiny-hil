//! Plans batches of target accesses as DSLite requests.
//!
//! DSLite runs requests one at a time, and a request costs about as much
//! probe time as reading 30 words (docs/access-findings.md), so what a batch
//! costs is mostly how many requests it takes. Reads are merged into blocks,
//! reading through a gap where that is cheaper than another request and the
//! gap lies in memory the image allocated. Writes are merged unit by unit,
//! then into contiguous runs.
//!
//! Planning is pure: it neither talks to DSLite nor tracks which access
//! lands where, which are the scheduler's. Addresses and lengths are in
//! addressable units.

mod read;
mod write;

use std::time::Duration;

use crate::symbols::Image;

pub use write::{BlockWrite, Word};

/// A contiguous range of target memory.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Block {
    pub address: u64,
    pub units: usize,
}

impl Block {
    pub fn new(address: u64, units: usize) -> Self {
        Self { address, units }
    }

    /// The first address after the block.
    pub fn end(&self) -> u64 {
        self.address.saturating_add(self.units as u64)
    }

    /// Whether `inner` lies inside the block.
    pub fn contains(&self, inner: &Block) -> bool {
        self.address <= inner.address && inner.end() <= self.end()
    }
}

/// Probe time per request and per unit, pipelined. The defaults are the
/// F280049C over its LaunchPad's XDS110 (14 MHz TCLK, 100 MHz SYSCLK, RAM),
/// from docs/access-findings.md 1.1.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cost {
    pub read_request: Duration,
    pub read_unit: Duration,
    pub write_request: Duration,
    pub write_unit: Duration,
}

impl Default for Cost {
    fn default() -> Self {
        Self {
            read_request: Duration::from_micros(1050),
            read_unit: Duration::from_nanos(33_700),
            write_request: Duration::from_micros(1200),
            write_unit: Duration::from_micros(61),
        }
    }
}

impl Cost {
    /// Estimated probe time of one read request.
    pub fn read(&self, units: usize) -> Duration {
        self.read_request
            .saturating_add(scaled(self.read_unit, units as u64))
    }

    /// Estimated probe time of one write request.
    pub fn write(&self, units: usize) -> Duration {
        self.write_request
            .saturating_add(scaled(self.write_unit, units as u64))
    }
}

fn scaled(unit: Duration, count: u64) -> Duration {
    u32::try_from(count)
        .ok()
        .and_then(|count| unit.checked_mul(count))
        .unwrap_or(Duration::MAX)
}

/// Address ranges, sorted and merged. The planner's spans are memory that
/// may be read without being asked for: a gap between two reads is only
/// read through inside one span.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Spans(Vec<Block>);

impl Spans {
    pub fn new(blocks: impl IntoIterator<Item = Block>) -> Self {
        let mut blocks: Vec<Block> = blocks.into_iter().filter(|b| b.units > 0).collect();
        blocks.sort_by_key(|block| block.address);
        let mut merged: Vec<Block> = Vec::with_capacity(blocks.len());
        for block in blocks {
            match merged.last_mut() {
                Some(last) if block.address <= last.end() => {
                    let end = last.end().max(block.end());
                    last.units = (end - last.address) as usize;
                }
                _ => merged.push(block),
            }
        }
        Self(merged)
    }

    /// The image's allocated sections: code, data, zeroed data and the
    /// stack. Peripheral registers have no section unless the firmware
    /// declares register structures in one.
    pub fn from_image(image: &Image) -> Self {
        Self::new(
            image
                .sections
                .iter()
                .map(|section| Block::new(section.address, section.units as usize)),
        )
    }

    /// Whether `start..end` lies inside one span.
    fn covers(&self, start: u64, end: u64) -> bool {
        let index = self.0.partition_point(|span| span.end() <= start);
        self.0
            .get(index)
            .is_some_and(|span| span.address <= start && end <= span.end())
    }

    /// Whether the two share an address.
    pub fn overlaps(&self, other: &Spans) -> bool {
        let (a, b) = (&self.0, &other.0);
        let (mut i, mut j) = (0, 0);
        while i < a.len() && j < b.len() {
            if a[i].end() <= b[j].address {
                i += 1;
            } else if b[j].end() <= a[i].address {
                j += 1;
            } else {
                return true;
            }
        }
        false
    }
}

/// How to turn batches into requests.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Planner {
    pub cost: Cost,
    pub spans: Spans,
    /// The longest block a plan builds from several accesses, so that one
    /// request does not hold up the queue behind it for long. A single
    /// access longer than this is still one block.
    pub max_units: usize,
    /// Bits per addressable unit.
    pub unit_bits: u32,
}

/// 256 words take about 10 ms to read and 17 ms to write.
pub const DEFAULT_MAX_UNITS: usize = 256;

impl Planner {
    /// Default costs and block cap, reading through gaps only inside the
    /// image's sections.
    pub fn for_image(image: &Image) -> Self {
        Self {
            cost: Cost::default(),
            spans: Spans::from_image(image),
            max_units: DEFAULT_MAX_UNITS,
            unit_bits: image.unit_bits,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spans_merge_and_cover() {
        let spans = Spans::new([
            Block::new(0x9100, 0x72),
            Block::new(0x9000, 0x100),
            Block::new(0x9172, 4),
            Block::new(0x9800, 4),
            Block::new(0xA000, 0),
        ]);
        assert_eq!(
            spans,
            Spans(vec![Block::new(0x9000, 0x176), Block::new(0x9800, 4)])
        );
        assert!(spans.covers(0x9000, 0x9176));
        assert!(spans.covers(0x9800, 0x9804));
        assert!(!spans.covers(0x9170, 0x9177));
        assert!(!spans.covers(0x9176, 0x9800));
        assert!(!spans.covers(0x8000, 0x8001));
    }

    #[test]
    fn spans_overlap() {
        let spans = |ranges: &[(u64, usize)]| {
            Spans::new(
                ranges
                    .iter()
                    .map(|&(address, units)| Block::new(address, units)),
            )
        };
        assert!(spans(&[(0, 2), (10, 2)]).overlaps(&spans(&[(11, 2)])));
        assert!(!spans(&[(0, 2), (10, 2)]).overlaps(&spans(&[(2, 8), (12, 8)])));
        assert!(!Spans::default().overlaps(&spans(&[(0, 1)])));
    }

    #[test]
    fn costs_follow_the_measurements() {
        let cost = Cost::default();
        assert_eq!(cost.read(1024).as_micros(), 35_558);
        assert_eq!(cost.write(1).as_micros(), 1261);
        assert_eq!(cost.read(usize::MAX), Duration::MAX);
    }
}
