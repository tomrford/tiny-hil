//! Reads: sorted by address and merged into blocks.
//!
//! Overlapping and adjacent reads always share a block. A gap is read
//! through when its words cost less than another request and it lies
//! inside one span. Each gap is decided on its own: merging across it
//! changes only that gap's words and one request, so no other choice
//! affects it, and deciding each one this way gives the cheapest plan (up
//! to the block cap).

use std::cmp::{Reverse, max};

use super::{Block, Planner, scaled};

impl Planner {
    /// Plans reads of `reads`, which may overlap or repeat: the blocks to
    /// request, in address order. Every read lies inside one of them.
    pub fn reads(&self, reads: &[Block]) -> Vec<Block> {
        let mut sorted: Vec<Block> = reads.iter().copied().filter(|r| r.units > 0).collect();
        // Longest first at one address, so shorter reads fall inside it.
        sorted.sort_by_key(|read| (read.address, Reverse(read.units)));
        let mut blocks: Vec<Block> = Vec::new();
        for read in sorted {
            match blocks.last_mut() {
                Some(block) if self.joins(block, read) => {
                    block.units = (max(block.end(), read.end()) - block.address) as usize;
                }
                _ => blocks.push(read),
            }
        }
        blocks
    }

    /// Whether `read`, which starts at or after `block`, belongs in it.
    fn joins(&self, block: &Block, read: Block) -> bool {
        let end = block.end();
        if read.end() <= end {
            return true;
        }
        if read.end() - block.address > self.max_units as u64 {
            return false;
        }
        if read.address <= end {
            return true;
        }
        let gap = read.address - end;
        scaled(self.cost.read_unit, gap) < self.cost.read_request
            && self.spans.covers(end, read.address)
    }
}

#[cfg(test)]
mod tests {
    use super::super::{Cost, Spans};
    use super::*;

    fn planner() -> Planner {
        Planner {
            cost: Cost::default(),
            spans: Spans::new([Block::new(0x9000, 0x1000)]),
            max_units: 64,
            unit_bits: 16,
        }
    }

    fn plan(planner: &Planner, reads: &[Block]) -> Vec<(u64, usize)> {
        let blocks = planner.reads(reads);
        for read in reads.iter().filter(|read| read.units > 0) {
            assert!(
                blocks
                    .iter()
                    .any(|b| b.address <= read.address && read.end() <= b.end()),
                "{read:?} not inside {blocks:?}"
            );
        }
        blocks.iter().map(|b| (b.address, b.units)).collect()
    }

    #[test]
    fn overlapping_and_repeated_reads_share_a_block() {
        let reads = [
            Block::new(0x9004, 2),
            Block::new(0x9000, 1),
            Block::new(0x9001, 2),
            Block::new(0x9004, 2),
            Block::new(0x9004, 1),
            Block::new(0x9006, 0),
        ];
        assert_eq!(plan(&planner(), &reads), [(0x9000, 6)]);
        assert!(planner().reads(&[]).is_empty());
    }

    #[test]
    fn gaps_are_read_through_while_cheaper_than_a_request() {
        // 31 words cost 1.045 ms, under the 1.05 ms of a request; 32 do not.
        let reads = [
            Block::new(0x9000, 2),
            Block::new(0x9021, 1),
            Block::new(0x9042, 1),
        ];
        assert_eq!(plan(&planner(), &reads), [(0x9000, 0x22), (0x9042, 1)]);
    }

    #[test]
    fn gaps_outside_the_spans_are_never_read() {
        let mut planner = planner();
        planner.spans = Spans::new([Block::new(0x9000, 0x10), Block::new(0x9012, 0x10)]);
        let reads = [
            // Gap 0x9010..0x9012 is unallocated.
            Block::new(0x900E, 2),
            Block::new(0x9012, 1),
            // Inside the second span.
            Block::new(0x9018, 1),
            // Outside any span, but adjacent reads still merge.
            Block::new(0x8000, 1),
            Block::new(0x8001, 1),
            Block::new(0x8003, 1),
        ];
        assert_eq!(
            plan(&planner, &reads),
            [(0x8000, 2), (0x8003, 1), (0x900E, 2), (0x9012, 7)]
        );
    }

    #[test]
    fn blocks_are_capped_but_long_reads_stay_whole() {
        let reads: Vec<Block> = (0..100).map(|i| Block::new(0x9000 + i * 2, 2)).collect();
        assert_eq!(
            plan(&planner(), &reads),
            [(0x9000, 64), (0x9040, 64), (0x9080, 64), (0x90C0, 8)]
        );
        let reads = [
            Block::new(0x9000, 100),
            Block::new(0x9010, 4),
            Block::new(0x9064, 1),
        ];
        assert_eq!(plan(&planner(), &reads), [(0x9000, 100), (0x9064, 1)]);
    }
}
