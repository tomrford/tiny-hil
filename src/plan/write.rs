//! Writes: merged unit by unit, then into contiguous runs.
//!
//! Encoded writes are merged first, in order, so where two touch the same
//! bits the later one wins and bitfields sharing a unit become one write. A
//! unit no write owns in full needs its current value merged in before it
//! is written. Runs never extend across a gap: that would overwrite units
//! nobody asked to write.

use std::collections::BTreeMap;

use super::{Block, Planner};
use crate::symbols::Write;

/// One unit to write: `value` in the bits of `mask`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Word {
    pub address: u64,
    pub value: u64,
    pub mask: u64,
}

impl Word {
    /// The unit to write, given its current value.
    pub fn onto(&self, current: u64) -> u64 {
        current & !self.mask | self.value
    }
}

/// One write request: `units` from `address`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BlockWrite {
    pub address: u64,
    pub units: Vec<u64>,
}

impl BlockWrite {
    /// The memory the request writes.
    pub fn block(&self) -> Block {
        Block::new(self.address, self.units.len())
    }
}

impl Planner {
    /// The bits of one addressable unit.
    pub fn unit_mask(&self) -> u64 {
        match self.unit_bits {
            64.. => u64::MAX,
            bits => (1 << bits) - 1,
        }
    }

    /// Merges encoded writes, applied in order, into units sorted by
    /// address. A unit whose mask is not [`Planner::unit_mask`] must be
    /// read first and written as [`Word::onto`] the current value.
    pub fn merge(&self, writes: &[Write]) -> Vec<Word> {
        let unit_mask = self.unit_mask();
        let mut merged: BTreeMap<u64, Word> = BTreeMap::new();
        for write in writes {
            for (address, (&units, &mask)) in
                (write.address..).zip(write.units.iter().zip(&write.mask))
            {
                let mask = mask & unit_mask;
                let word = merged.entry(address).or_insert(Word {
                    address,
                    value: 0,
                    mask: 0,
                });
                word.value = word.value & !mask | units & mask;
                word.mask |= mask;
            }
        }
        merged.into_values().filter(|word| word.mask != 0).collect()
    }

    /// Plans writes of whole units, `(address, value)`, applied in order:
    /// contiguous runs, in address order, each one request.
    pub fn writes(&self, units: &[(u64, u64)]) -> Vec<BlockWrite> {
        let merged: BTreeMap<u64, u64> = units.iter().copied().collect();
        let mut runs: Vec<BlockWrite> = Vec::new();
        for (address, value) in merged {
            match runs.last_mut() {
                Some(run)
                    if run.address + run.units.len() as u64 == address
                        && run.units.len() < self.max_units =>
                {
                    run.units.push(value);
                }
                _ => runs.push(BlockWrite {
                    address,
                    units: vec![value],
                }),
            }
        }
        runs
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
            max_units: 4,
            unit_bits: 16,
        }
    }

    fn whole(address: u64, units: &[u64]) -> Write {
        Write::from_parts(address, units, &vec![0xFFFF; units.len()])
    }

    fn field(address: u64, offset: u32, size: u32, value: u64) -> Write {
        let mask = ((1 << size) - 1) << offset;
        Write::from_parts(address, &[value << offset & mask], &[mask])
    }

    fn run(address: u64, units: &[u64]) -> BlockWrite {
        BlockWrite {
            address,
            units: units.to_vec(),
        }
    }

    #[test]
    fn merging_combines_fields_and_later_writes_win() {
        let words = planner().merge(&[
            whole(0x9001, &[0x1234]),
            field(0x9001, 0, 4, 0xF),
            field(0x9000, 8, 8, 0xCD),
            field(0x9000, 0, 8, 0xAB),
            field(0x9003, 4, 1, 1),
            field(0x9003, 0, 2, 2),
        ]);
        let word = |address, value, mask| Word {
            address,
            value,
            mask,
        };
        assert_eq!(
            words,
            [
                // Two fields that together own the whole unit.
                word(0x9000, 0xCDAB, 0xFFFF),
                word(0x9001, 0x123F, 0xFFFF),
                // Still needs the current value.
                word(0x9003, 0x12, 0x13),
            ]
        );
        assert_eq!(words[2].onto(0xFFFF), 0xFFFE);
    }

    #[test]
    fn whole_units_merge_into_contiguous_runs() {
        let runs = planner().writes(&[
            (0x9002, 0x3),
            (0x9003, 0x4),
            (0x9000, 0x1),
            (0x9001, 0x2),
            (0x9004, 0x5),
            (0x9007, 0x7),
            (0x9001, 0x22),
        ]);
        assert_eq!(
            runs,
            [
                run(0x9000, &[0x1, 0x22, 0x3, 0x4]),
                run(0x9004, &[0x5]),
                run(0x9007, &[0x7]),
            ]
        );
        assert!(planner().writes(&[]).is_empty());
    }
}
