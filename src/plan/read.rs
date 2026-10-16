//! Reads: sorted by address and merged into blocks.
//!
//! Overlapping and adjacent reads always share a block. A gap is read
//! through when its words cost less than another request and it lies
//! inside one span. Each gap is decided on its own: merging across it
//! changes only that gap's words and one request, so no other choice
//! affects it, and deciding each one this way gives the cheapest plan (up
//! to the block cap).

use std::cmp::{Reverse, max};

use super::{Block, PlanError, Planner, scaled};

/// The requests for a batch of reads, and where each read lands in them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReadPlan {
    /// One request each, in address order.
    pub blocks: Vec<Block>,
    /// Per requested read, in request order.
    slots: Vec<Slot>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Slot {
    block: usize,
    offset: usize,
    units: usize,
}

impl ReadPlan {
    /// The units of each requested read, in request order, given the
    /// replies to `blocks` in order.
    pub fn split<'a>(&self, replies: &'a [Vec<u64>]) -> Result<Vec<&'a [u64]>, PlanError> {
        if replies.len() != self.blocks.len() {
            return Err(PlanError::Replies {
                want: self.blocks.len(),
                got: replies.len(),
            });
        }
        for (block, reply) in self.blocks.iter().zip(replies) {
            if reply.len() != block.units {
                return Err(PlanError::ReplyLength {
                    address: block.address,
                    want: block.units,
                    got: reply.len(),
                });
            }
        }
        Ok(self
            .slots
            .iter()
            .map(|slot| match slot.units {
                0 => &[][..],
                units => &replies[slot.block][slot.offset..slot.offset + units],
            })
            .collect())
    }
}

impl Planner {
    /// Plans reads of `reads`, which may overlap or repeat.
    pub fn reads(&self, reads: &[Block]) -> ReadPlan {
        let mut order: Vec<usize> = (0..reads.len()).filter(|&i| reads[i].units > 0).collect();
        // Longest first at one address, so shorter reads fall inside it.
        order.sort_by_key(|&i| (reads[i].address, Reverse(reads[i].units)));
        let mut blocks: Vec<Block> = Vec::new();
        let mut slots = vec![
            Slot {
                block: 0,
                offset: 0,
                units: 0,
            };
            reads.len()
        ];
        for index in order {
            let read = reads[index];
            match blocks.last_mut() {
                Some(block) if self.joins(block, read) => {
                    block.units = (max(block.end(), read.end()) - block.address) as usize;
                }
                _ => blocks.push(read),
            }
            let block = blocks.len() - 1;
            slots[index] = Slot {
                block,
                offset: (read.address - blocks[block].address) as usize,
                units: read.units,
            };
        }
        ReadPlan { blocks, slots }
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

    fn blocks(plan: &ReadPlan) -> Vec<(u64, usize)> {
        plan.blocks.iter().map(|b| (b.address, b.units)).collect()
    }

    /// Replies where each unit holds its own address.
    fn replies(plan: &ReadPlan) -> Vec<Vec<u64>> {
        plan.blocks
            .iter()
            .map(|block| (block.address..block.end()).collect())
            .collect()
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
        let plan = planner().reads(&reads);
        assert_eq!(blocks(&plan), [(0x9000, 6)]);
        let replies = replies(&plan);
        let values = plan.split(&replies).unwrap();
        // Request order, whatever the address order.
        assert_eq!(
            values,
            [
                &[0x9004, 0x9005][..],
                &[0x9000],
                &[0x9001, 0x9002],
                &[0x9004, 0x9005],
                &[0x9004],
                &[],
            ]
        );
    }

    #[test]
    fn gaps_are_read_through_while_cheaper_than_a_request() {
        // 31 words cost 1.045 ms, under the 1.05 ms of a request; 32 do not.
        let plan = planner().reads(&[
            Block::new(0x9000, 2),
            Block::new(0x9021, 1),
            Block::new(0x9042, 1),
        ]);
        assert_eq!(blocks(&plan), [(0x9000, 0x22), (0x9042, 1)]);
        assert_eq!(plan.split(&replies(&plan)).unwrap()[1], [0x9021]);
    }

    #[test]
    fn gaps_outside_the_spans_are_never_read() {
        let mut planner = planner();
        planner.spans = Spans::new([Block::new(0x9000, 0x10), Block::new(0x9012, 0x10)]);
        let plan = planner.reads(&[
            // Gap 0x9010..0x9012 is unallocated.
            Block::new(0x900E, 2),
            Block::new(0x9012, 1),
            // Inside the second span.
            Block::new(0x9018, 1),
            // Outside any span, but adjacent reads still merge.
            Block::new(0x8000, 1),
            Block::new(0x8001, 1),
            Block::new(0x8003, 1),
        ]);
        assert_eq!(
            blocks(&plan),
            [(0x8000, 2), (0x8003, 1), (0x900E, 2), (0x9012, 7)]
        );
    }

    #[test]
    fn blocks_are_capped_but_long_reads_stay_whole() {
        let reads: Vec<Block> = (0..100).map(|i| Block::new(0x9000 + i * 2, 2)).collect();
        let plan = planner().reads(&reads);
        assert_eq!(
            blocks(&plan),
            [(0x9000, 64), (0x9040, 64), (0x9080, 64), (0x90C0, 8)]
        );
        let replies = replies(&plan);
        let values = plan.split(&replies).unwrap();
        for (read, value) in reads.iter().zip(values) {
            assert_eq!(value, [read.address, read.address + 1]);
        }

        let plan = planner().reads(&[
            Block::new(0x9000, 100),
            Block::new(0x9010, 4),
            Block::new(0x9064, 1),
        ]);
        assert_eq!(blocks(&plan), [(0x9000, 100), (0x9064, 1)]);
    }

    #[test]
    fn replies_must_match_the_blocks() {
        let plan = planner().reads(&[Block::new(0x9000, 2)]);
        assert!(matches!(
            plan.split(&[]),
            Err(PlanError::Replies { want: 1, got: 0 })
        ));
        assert!(matches!(
            plan.split(&[vec![0]]),
            Err(PlanError::ReplyLength {
                want: 2,
                got: 1,
                ..
            })
        ));
        let empty = planner().reads(&[]);
        assert!(empty.blocks.is_empty());
        assert!(empty.split(&[]).unwrap().is_empty());
    }
}
