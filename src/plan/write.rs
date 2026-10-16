//! Writes: merged word by word, then into contiguous runs.
//!
//! Writes in a batch apply in order, so where two touch the same bits the
//! later one wins. Bitfields in the same word merge into one write; a word
//! that no write owns in full is read first and the owned bits merged in.
//! Runs never extend across a gap: that would overwrite words nobody asked
//! to write.

use std::collections::BTreeMap;

use super::{Block, PlanError, Planner, ReadPlan};
use crate::symbols::Write;

/// One write request: `units` from `address`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BlockWrite {
    pub address: u64,
    pub units: Vec<u64>,
}

/// The requests for a batch of writes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WritePlan {
    /// Reads of the words that need a read-modify-write, to send first.
    /// Empty when every word is owned in full.
    pub reads: ReadPlan,
    words: Vec<Word>,
    /// Indices into `words` of the words read by `reads`, in its request
    /// order.
    partial: Vec<usize>,
    /// Ranges of `words`, one per request.
    runs: Vec<(usize, usize)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Word {
    address: u64,
    value: u64,
    /// The bits the batch writes.
    mask: u64,
}

impl WritePlan {
    /// How many write requests the plan sends.
    pub fn requests(&self) -> usize {
        self.runs.len()
    }

    /// The write requests, in address order, given the replies to
    /// `reads.blocks` in order.
    pub fn writes(&self, replies: &[Vec<u64>]) -> Result<Vec<BlockWrite>, PlanError> {
        let mut words = self.words.clone();
        for (&index, current) in self.partial.iter().zip(self.reads.split(replies)?) {
            let word = &mut words[index];
            word.value |= current[0] & !word.mask;
        }
        Ok(self
            .runs
            .iter()
            .map(|&(start, end)| BlockWrite {
                address: words[start].address,
                units: words[start..end].iter().map(|word| word.value).collect(),
            })
            .collect())
    }
}

impl Planner {
    /// Plans a batch of encoded writes, applied in order.
    pub fn writes(&self, writes: &[Write]) -> WritePlan {
        let unit_mask = match self.unit_bits {
            64.. => u64::MAX,
            bits => (1 << bits) - 1,
        };
        let mut merged: BTreeMap<u64, (u64, u64)> = BTreeMap::new();
        for write in writes {
            for (address, (&units, &mask)) in
                (write.address..).zip(write.units.iter().zip(&write.mask))
            {
                let (value, owned) = merged.entry(address).or_default();
                *value = *value & !mask | units & mask;
                *owned |= mask & unit_mask;
            }
        }
        let words: Vec<Word> = merged
            .into_iter()
            .filter(|(_, (_, mask))| *mask != 0)
            .map(|(address, (value, mask))| Word {
                address,
                value,
                mask,
            })
            .collect();

        let partial: Vec<usize> = (0..words.len())
            .filter(|&index| words[index].mask != unit_mask)
            .collect();
        let reads = self.reads(
            &partial
                .iter()
                .map(|&index| Block::new(words[index].address, 1))
                .collect::<Vec<_>>(),
        );

        let mut runs: Vec<(usize, usize)> = Vec::new();
        for (index, word) in words.iter().enumerate() {
            match runs.last_mut() {
                Some((start, end))
                    if words[*end - 1].address + 1 == word.address
                        && *end - *start < self.max_units =>
                {
                    *end += 1;
                }
                _ => runs.push((index, index + 1)),
            }
        }
        WritePlan {
            reads,
            words,
            partial,
            runs,
        }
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

    #[test]
    fn whole_values_merge_into_contiguous_runs() {
        let plan = planner().writes(&[
            whole(0x9002, &[0x3, 0x4]),
            whole(0x9000, &[0x1, 0x2]),
            whole(0x9004, &[0x5]),
            whole(0x9007, &[0x7]),
            whole(0x9001, &[0x22]),
        ]);
        assert!(plan.reads.blocks.is_empty());
        assert_eq!(plan.requests(), 3);
        assert_eq!(
            plan.writes(&[]).unwrap(),
            [
                BlockWrite {
                    address: 0x9000,
                    units: vec![0x1, 0x22, 0x3, 0x4]
                },
                BlockWrite {
                    address: 0x9004,
                    units: vec![0x5]
                },
                BlockWrite {
                    address: 0x9007,
                    units: vec![0x7]
                },
            ]
        );
    }

    #[test]
    fn bitfields_sharing_a_word_merge() {
        // Two fields that together own the whole word need no read.
        let plan = planner().writes(&[field(0x9000, 0, 8, 0xAB), field(0x9000, 8, 8, 0xCD)]);
        assert!(plan.reads.blocks.is_empty());
        assert_eq!(plan.writes(&[]).unwrap()[0].units, [0xCDAB]);

        // Fields that leave bits unowned are read, merged and written back,
        // with neighbouring reads coalesced.
        let plan = planner().writes(&[
            field(0x9000, 4, 1, 1),
            field(0x9000, 0, 2, 2),
            field(0x9003, 15, 1, 1),
            whole(0x9001, &[0x1111]),
        ]);
        assert_eq!(plan.reads.blocks, [Block::new(0x9000, 4)]);
        let writes = plan.writes(&[vec![0xFFFF, 0, 0, 0x00FF]]).unwrap();
        assert_eq!(
            writes,
            [
                BlockWrite {
                    address: 0x9000,
                    units: vec![0xFFFE, 0x1111]
                },
                BlockWrite {
                    address: 0x9003,
                    units: vec![0x80FF]
                },
            ]
        );
    }

    #[test]
    fn later_writes_win() {
        let plan = planner().writes(&[
            whole(0x9000, &[0x1234]),
            field(0x9000, 0, 4, 0xF),
            whole(0x9001, &[0x1]),
            whole(0x9001, &[0x2]),
        ]);
        assert!(plan.reads.blocks.is_empty());
        assert_eq!(plan.writes(&[]).unwrap()[0].units, [0x123F, 0x2]);
    }

    #[test]
    fn runs_are_capped() {
        let plan = planner().writes(&[whole(0x9000, &[0; 10])]);
        let lengths: Vec<usize> = plan
            .writes(&[])
            .unwrap()
            .iter()
            .map(|write| write.units.len())
            .collect();
        assert_eq!(lengths, [4, 4, 2]);
    }
}
