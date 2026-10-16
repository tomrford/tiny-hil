//! The scheduler's state: submitted accesses ("jobs"), requests in flight,
//! and the choice of the next request. Synchronous, so the async task in
//! `mod.rs` only feeds it.
//!
//! A job is split into parts: the blocks of a read, or the units of a write.
//! Each part moves through its own states, so one job can be served by
//! several requests and one request can serve parts of several jobs.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::time::Duration;

use tokio::sync::oneshot;

use super::{Priority, ScheduleError};
use crate::plan::{Block, Planner, Word};
use crate::symbols::Write;

/// Requests are sent while less than the limit is in flight, or while
/// fewer than this many are: the next request must already be queued
/// when the current one finishes, however long it is.
const MIN_IN_FLIGHT: usize = 2;

pub(super) enum Submission {
    Read {
        priority: Priority,
        blocks: Vec<Block>,
        reply: oneshot::Sender<Result<Vec<Vec<u64>>, ScheduleError>>,
    },
    Write {
        priority: Priority,
        writes: Vec<Write>,
        reply: oneshot::Sender<Result<(), ScheduleError>>,
    },
}

/// A request to send.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Request {
    Read(Block),
    Write { address: u64, units: Vec<u64> },
}

pub(super) enum Response {
    Read(Vec<u64>),
    Written,
}

pub(super) struct Queue {
    planner: Planner,
    limit: Duration,
    /// By submission order.
    jobs: BTreeMap<u64, Job>,
    next_job: u64,
    in_flight: HashMap<u64, InFlight>,
    next_request: u64,
    /// Estimated probe time of the requests in flight.
    queued: Duration,
}

struct Job {
    priority: Priority,
    parts: Vec<Part>,
    /// How many blocks a read asked for; parts say which they belong to.
    blocks: usize,
    /// The ranges the job touches, sorted and merged.
    extent: Vec<(u64, u64)>,
    reply: Reply,
}

enum Reply {
    Read(oneshot::Sender<Result<Vec<Vec<u64>>, ScheduleError>>),
    Write(oneshot::Sender<Result<(), ScheduleError>>),
}

struct Part {
    /// The requested block a read part belongs to: long blocks are split
    /// so that they cannot hold up the queue.
    block: usize,
    address: u64,
    units: usize,
    /// For a write: what to write over the current value.
    word: Option<Word>,
    state: State,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum State {
    /// To read: a read, or a unit to merge a write into.
    Unread,
    Reading,
    /// The units read, for a read.
    Read(Vec<u64>),
    /// To write: the whole unit.
    Unwritten(u64),
    Writing,
    Written,
}

struct InFlight {
    access: &'static str,
    block: Block,
    cost: Duration,
    /// (job, part, offset of the part in the request).
    parts: Vec<(u64, usize, usize)>,
}

impl Job {
    fn is_write(&self) -> bool {
        matches!(self.reply, Reply::Write(_))
    }

    /// Whether any part still has a request to come. A write reading its
    /// units to merge into has not sent its write yet.
    fn unsent(&self) -> bool {
        self.parts.iter().any(|part| match part.state {
            State::Unread | State::Unwritten(_) => true,
            State::Reading => self.is_write(),
            _ => false,
        })
    }

    /// Whether a part can go into a request now.
    fn sendable(&self) -> bool {
        self.parts
            .iter()
            .any(|part| matches!(part.state, State::Unread | State::Unwritten(_)))
    }

    fn done(&self) -> bool {
        self.parts
            .iter()
            .all(|part| matches!(part.state, State::Read(_) | State::Written))
    }

    fn abandoned(&self) -> bool {
        match &self.reply {
            Reply::Read(reply) => reply.is_closed(),
            // Writes go ahead regardless.
            Reply::Write(_) => false,
        }
    }

    fn conflicts(&self, other: &Job) -> bool {
        (self.is_write() || other.is_write()) && overlaps(&self.extent, &other.extent)
    }

    fn finish(self) {
        match self.reply {
            Reply::Read(reply) => {
                let mut blocks = vec![Vec::new(); self.blocks];
                for part in self.parts {
                    if let State::Read(units) = part.state {
                        blocks[part.block].extend(units);
                    }
                }
                let _ = reply.send(Ok(blocks));
            }
            Reply::Write(reply) => {
                let _ = reply.send(Ok(()));
            }
        }
    }

    fn fail(self, err: ScheduleError) {
        match self.reply {
            Reply::Read(reply) => {
                let _ = reply.send(Err(err));
            }
            Reply::Write(reply) => {
                let _ = reply.send(Err(err));
            }
        }
    }
}

impl Queue {
    pub(super) fn new(planner: Planner, limit: Duration) -> Self {
        Self {
            planner,
            limit,
            jobs: BTreeMap::new(),
            next_job: 0,
            in_flight: HashMap::new(),
            next_request: 0,
            queued: Duration::ZERO,
        }
    }

    /// Whether nothing is waiting or in flight.
    pub(super) fn is_empty(&self) -> bool {
        self.jobs.is_empty() && self.in_flight.is_empty()
    }

    pub(super) fn submit(&mut self, submission: Submission) {
        let (priority, parts, count, reply) = match submission {
            Submission::Read {
                priority,
                blocks,
                reply,
            } => {
                let max = self.planner.max_units.max(1);
                let mut parts = Vec::new();
                for (index, block) in blocks.iter().enumerate() {
                    for start in (0..block.units).step_by(max) {
                        parts.push(Part {
                            block: index,
                            address: block.address + start as u64,
                            units: max.min(block.units - start),
                            word: None,
                            state: State::Unread,
                        });
                    }
                }
                (priority, parts, blocks.len(), Reply::Read(reply))
            }
            Submission::Write {
                priority,
                writes,
                reply,
            } => {
                let whole = self.planner.unit_mask();
                let parts = self
                    .planner
                    .merge(&writes)
                    .into_iter()
                    .map(|word| Part {
                        block: 0,
                        address: word.address,
                        units: 1,
                        word: Some(word),
                        state: if word.mask == whole {
                            State::Unwritten(word.value)
                        } else {
                            State::Unread
                        },
                    })
                    .collect::<Vec<Part>>();
                (priority, parts, 0, Reply::Write(reply))
            }
        };
        let job = Job {
            priority,
            extent: extent(&parts),
            parts,
            blocks: count,
            reply,
        };
        if job.done() {
            return job.finish();
        }
        self.jobs.insert(self.next_job, job);
        self.next_job += 1;
    }

    /// The next request to send, if there is room for one and anything to
    /// send.
    pub(super) fn next(&mut self) -> Option<(u64, Request)> {
        if self.in_flight.len() >= MIN_IN_FLIGHT && self.queued >= self.limit {
            return None;
        }
        self.jobs.retain(|_, job| !job.abandoned());
        let leader_class = self.class()?;
        let leader = leader_class[0];
        let reading = self.jobs[&leader]
            .parts
            .iter()
            .any(|part| part.state == State::Unread);
        let (request, flight) = if reading {
            self.read_request(&leader_class, leader)
        } else {
            self.write_request(&leader_class, leader)
        };
        let id = self.next_request;
        self.next_request += 1;
        self.queued += flight.cost;
        self.in_flight.insert(id, flight);
        Some((id, request))
    }

    /// The jobs to plan together, oldest first: those that can send now and
    /// are not held back by an earlier conflicting job, at the highest
    /// priority among them. A job holding back another takes its priority,
    /// so an urgent access never waits on a slow class.
    fn class(&self) -> Option<Vec<u64>> {
        let unsent: Vec<u64> = self
            .jobs
            .iter()
            .filter(|(_, job)| job.unsent())
            .map(|(&id, _)| id)
            .collect();
        let mut priority: HashMap<u64, Priority> = unsent
            .iter()
            .map(|id| (*id, self.jobs[id].priority))
            .collect();
        let mut held = HashSet::new();
        // Latest first, so priority passes down chains of conflicts.
        for (index, later) in unsent.iter().enumerate().rev() {
            for earlier in &unsent[..index] {
                if self.jobs[earlier].conflicts(&self.jobs[later]) {
                    held.insert(*later);
                    let lent = priority[later];
                    let own = priority.get_mut(earlier).expect("every unsent job");
                    *own = (*own).max(lent);
                }
            }
        }
        let ready: Vec<u64> = unsent
            .into_iter()
            .filter(|id| !held.contains(id) && self.jobs[id].sendable())
            .collect();
        let top = ready.iter().map(|id| priority[id]).max()?;
        Some(ready.into_iter().filter(|id| priority[id] == top).collect())
    }

    /// One read covering the leader's first unread part, planned with every
    /// unread part of the class.
    fn read_request(&mut self, class: &[u64], leader: u64) -> (Request, InFlight) {
        let wanted: Vec<(u64, usize)> = self.parts(class, |state| *state == State::Unread);
        let blocks: Vec<Block> = wanted
            .iter()
            .map(|&(job, part)| self.block(job, part))
            .collect();
        let first = wanted
            .iter()
            .find(|(job, _)| *job == leader)
            .map(|&(job, part)| self.block(job, part))
            .expect("the leader has an unread part");
        let block = self
            .planner
            .reads(&blocks)
            .into_iter()
            .find(|block| contains(block, &first))
            .expect("every read lies in a planned block");
        let mut parts = Vec::new();
        for (job, part) in wanted {
            let inner = self.block(job, part);
            if contains(&block, &inner) {
                self.jobs.get_mut(&job).expect("job").parts[part].state = State::Reading;
                parts.push((job, part, (inner.address - block.address) as usize));
            }
        }
        let flight = InFlight {
            access: "read",
            block,
            cost: self.planner.cost.read(block.units),
            parts,
        };
        (Request::Read(block), flight)
    }

    /// One write covering the leader's first unwritten unit, planned with
    /// every unwritten unit of the class.
    fn write_request(&mut self, class: &[u64], leader: u64) -> (Request, InFlight) {
        let wanted = self.parts(class, |state| matches!(state, State::Unwritten(_)));
        let units: Vec<(u64, u64)> = wanted
            .iter()
            .map(|&(job, part)| {
                let part = &self.jobs[&job].parts[part];
                match part.state {
                    State::Unwritten(value) => (part.address, value),
                    _ => unreachable!("filtered to unwritten parts"),
                }
            })
            .collect();
        let first = wanted
            .iter()
            .find(|(job, _)| *job == leader)
            .map(|&(job, part)| self.jobs[&job].parts[part].address)
            .expect("the leader has an unwritten part");
        let run = self
            .planner
            .writes(&units)
            .into_iter()
            .find(|run| run.address <= first && first < run.address + run.units.len() as u64)
            .expect("every unit lies in a planned run");
        let block = Block::new(run.address, run.units.len());
        let mut parts = Vec::new();
        for (job, part) in wanted {
            let inner = self.block(job, part);
            if contains(&block, &inner) {
                self.jobs.get_mut(&job).expect("job").parts[part].state = State::Writing;
                parts.push((job, part, (inner.address - block.address) as usize));
            }
        }
        let flight = InFlight {
            access: "write",
            block,
            cost: self.planner.cost.write(block.units),
            parts,
        };
        let request = Request::Write {
            address: run.address,
            units: run.units,
        };
        (request, flight)
    }

    /// The parts of `jobs` in a state, in job order.
    fn parts(&self, jobs: &[u64], state: impl Fn(&State) -> bool) -> Vec<(u64, usize)> {
        jobs.iter()
            .flat_map(|&job| {
                self.jobs[&job]
                    .parts
                    .iter()
                    .enumerate()
                    .filter(|(_, part)| state(&part.state))
                    .map(move |(index, _)| (job, index))
            })
            .collect()
    }

    fn block(&self, job: u64, part: usize) -> Block {
        let part = &self.jobs[&job].parts[part];
        Block::new(part.address, part.units)
    }

    /// Records a request's outcome and answers the jobs it finished or
    /// failed.
    pub(super) fn complete(&mut self, id: u64, result: Result<Response, String>) {
        let Some(flight) = self.in_flight.remove(&id) else {
            return;
        };
        self.queued = self.queued.saturating_sub(flight.cost);
        let result = match result {
            Ok(Response::Read(units)) if units.len() != flight.block.units => Err(format!(
                "expected {} units, got {}",
                flight.block.units,
                units.len()
            )),
            other => other,
        };
        let touched: Vec<u64> = {
            let mut jobs: Vec<u64> = flight.parts.iter().map(|&(job, _, _)| job).collect();
            jobs.sort_unstable();
            jobs.dedup();
            jobs
        };
        match result {
            Ok(response) => {
                for &(job, part, offset) in &flight.parts {
                    let Some(job) = self.jobs.get_mut(&job) else {
                        // Abandoned, or failed by another request.
                        continue;
                    };
                    let part = &mut job.parts[part];
                    part.state = match (&response, part.word) {
                        (Response::Read(units), Some(word)) => {
                            State::Unwritten(word.onto(units[offset]))
                        }
                        (Response::Read(units), None) => {
                            State::Read(units[offset..offset + part.units].to_vec())
                        }
                        (Response::Written, _) => State::Written,
                    };
                }
                for job in touched {
                    if self.jobs.get(&job).is_some_and(Job::done) {
                        self.jobs.remove(&job).expect("checked").finish();
                    }
                }
            }
            Err(message) => {
                for job in touched {
                    if let Some(job) = self.jobs.remove(&job) {
                        job.fail(ScheduleError::Access {
                            access: flight.access,
                            address: flight.block.address,
                            units: flight.block.units,
                            message: message.clone(),
                        });
                    }
                }
            }
        }
    }
}

fn contains(outer: &Block, inner: &Block) -> bool {
    outer.address <= inner.address && inner.end() <= outer.end()
}

/// The address ranges of parts, sorted and merged.
fn extent(parts: &[Part]) -> Vec<(u64, u64)> {
    let mut ranges: Vec<(u64, u64)> = parts
        .iter()
        .filter(|part| part.units > 0)
        .map(|part| (part.address, Block::new(part.address, part.units).end()))
        .collect();
    ranges.sort_unstable();
    let mut merged: Vec<(u64, u64)> = Vec::with_capacity(ranges.len());
    for (start, end) in ranges {
        match merged.last_mut() {
            Some(last) if start <= last.1 => last.1 = last.1.max(end),
            _ => merged.push((start, end)),
        }
    }
    merged
}

/// Whether two sorted, merged range lists share an address.
fn overlaps(a: &[(u64, u64)], b: &[(u64, u64)]) -> bool {
    let (mut i, mut j) = (0, 0);
    while i < a.len() && j < b.len() {
        if a[i].1 <= b[j].0 {
            i += 1;
        } else if b[j].1 <= a[i].0 {
            j += 1;
        } else {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::super::DEFAULT_LIMIT;
    use super::*;
    use crate::plan::{Cost, Spans};

    fn queue() -> Queue {
        let planner = Planner {
            cost: Cost::default(),
            spans: Spans::new([Block::new(0x9000, 0x1000)]),
            max_units: 256,
            unit_bits: 16,
        };
        Queue::new(planner, DEFAULT_LIMIT)
    }

    type ReadReceiver = oneshot::Receiver<Result<Vec<Vec<u64>>, ScheduleError>>;

    fn read(queue: &mut Queue, priority: Priority, blocks: &[(u64, usize)]) -> ReadReceiver {
        let (reply, replied) = oneshot::channel();
        queue.submit(Submission::Read {
            priority,
            blocks: blocks.iter().map(|&(a, n)| Block::new(a, n)).collect(),
            reply,
        });
        replied
    }

    fn write(
        queue: &mut Queue,
        priority: Priority,
        address: u64,
        units: &[u64],
        mask: u64,
    ) -> oneshot::Receiver<Result<(), ScheduleError>> {
        let (reply, replied) = oneshot::channel();
        let masks = vec![mask; units.len()];
        queue.submit(Submission::Write {
            priority,
            writes: vec![Write::from_parts(address, units, &masks)],
            reply,
        });
        replied
    }

    /// Answers reads with each unit's address.
    fn answer(queue: &mut Queue, id: u64, request: &Request) {
        let response = match request {
            Request::Read(block) => Response::Read((block.address..block.end()).collect()),
            Request::Write { .. } => Response::Written,
        };
        queue.complete(id, Ok(response));
    }

    #[test]
    fn waiting_reads_share_a_request() {
        let mut queue = queue();
        let mut first = read(&mut queue, Priority::Wait, &[(0x9000, 2)]);
        let mut second = read(&mut queue, Priority::Wait, &[(0x9010, 1), (0x9001, 1)]);
        let (id, request) = queue.next().unwrap();
        assert_eq!(request, Request::Read(Block::new(0x9000, 0x11)));
        assert!(queue.next().is_none());
        answer(&mut queue, id, &request);
        assert_eq!(first.try_recv().unwrap().unwrap(), [vec![0x9000, 0x9001]]);
        assert_eq!(
            second.try_recv().unwrap().unwrap(),
            [vec![0x9010], vec![0x9001]]
        );
        assert!(queue.is_empty());
    }

    #[test]
    fn requests_in_flight_are_limited() {
        let mut queue = queue();
        let _replies: Vec<_> = (0..20)
            .map(|i| read(&mut queue, Priority::Wait, &[(0x9000 + i * 0x40, 1)]))
            .collect();
        let mut sent = Vec::new();
        while let Some(request) = queue.next() {
            sent.push(request);
        }
        // 1.08 ms each against a 5 ms limit.
        assert_eq!(sent.len(), 5);
        let (id, request) = sent.remove(0);
        answer(&mut queue, id, &request);
        assert!(queue.next().is_some());
        assert!(queue.next().is_none());

        // A long read is split into capped requests, and two of those are
        // kept in flight, however long they take.
        let mut queue = self::queue();
        let mut bulk = read(&mut queue, Priority::Bulk, &[(0x9000, 0x300)]);
        let first = queue.next().unwrap();
        let second = queue.next().unwrap();
        assert_eq!(first.1, Request::Read(Block::new(0x9000, 0x100)));
        assert_eq!(second.1, Request::Read(Block::new(0x9100, 0x100)));
        assert!(queue.next().is_none());
        answer(&mut queue, first.0, &first.1);
        let third = queue.next().unwrap();
        answer(&mut queue, second.0, &second.1);
        answer(&mut queue, third.0, &third.1);
        let units = bulk.try_recv().unwrap().unwrap();
        assert_eq!(units, [(0x9000..0x9300).collect::<Vec<u64>>()]);
    }

    #[test]
    fn higher_priorities_go_first() {
        let mut queue = queue();
        let _bulk = read(&mut queue, Priority::Bulk, &[(0x9000, 0x800)]);
        let _sim = read(&mut queue, Priority::Sim, &[(0x9900, 1)]);
        let _now = read(&mut queue, Priority::Interactive, &[(0x9A00, 1)]);
        let order: Vec<Request> = std::iter::from_fn(|| queue.next().map(|(_, r)| r)).collect();
        assert_eq!(
            order[..2],
            [
                Request::Read(Block::new(0x9A00, 1)),
                Request::Read(Block::new(0x9900, 1)),
            ]
        );
    }

    #[test]
    fn conflicting_accesses_keep_their_order_and_lend_priority() {
        let mut queue = queue();
        let _bulk = write(&mut queue, Priority::Bulk, 0x9000, &[7], 0xFFFF);
        let _other = read(&mut queue, Priority::Sim, &[(0x9800, 1)]);
        let mut now = read(&mut queue, Priority::Interactive, &[(0x9000, 1)]);
        // The interactive read lends its priority to the bulk write it must
        // follow, which goes ahead of the simulation read.
        let (write_id, first) = queue.next().unwrap();
        assert_eq!(
            first,
            Request::Write {
                address: 0x9000,
                units: vec![7]
            }
        );
        let (read_id, second) = queue.next().unwrap();
        assert_eq!(second, Request::Read(Block::new(0x9000, 1)));
        answer(&mut queue, write_id, &first);
        answer(&mut queue, read_id, &second);
        assert!(now.try_recv().unwrap().is_ok());
    }

    #[test]
    fn bitfield_writes_read_merge_and_write_back() {
        let mut queue = queue();
        let mut done = write(&mut queue, Priority::Interactive, 0x9000, &[0x00A0], 0x00F0);
        // A later read of the same unit waits for the write-back.
        let _after = read(&mut queue, Priority::Interactive, &[(0x9000, 1)]);
        let (id, request) = queue.next().unwrap();
        assert_eq!(request, Request::Read(Block::new(0x9000, 1)));
        assert!(queue.next().is_none());
        queue.complete(id, Ok(Response::Read(vec![0xFF0F])));
        let (id, request) = queue.next().unwrap();
        assert_eq!(
            request,
            Request::Write {
                address: 0x9000,
                units: vec![0xFFAF]
            }
        );
        answer(&mut queue, id, &request);
        assert!(done.try_recv().unwrap().is_ok());
        let (_, request) = queue.next().unwrap();
        assert_eq!(request, Request::Read(Block::new(0x9000, 1)));
    }

    #[test]
    fn failures_fail_only_the_jobs_in_the_request() {
        let mut queue = queue();
        let mut bad = read(&mut queue, Priority::Interactive, &[(0x100, 1)]);
        let mut good = read(&mut queue, Priority::Interactive, &[(0x9000, 1)]);
        let (bad_id, _) = queue.next().unwrap();
        let (good_id, good_request) = queue.next().unwrap();
        queue.complete(bad_id, Err("Memory map prevented reading".to_owned()));
        answer(&mut queue, good_id, &good_request);
        assert!(matches!(
            bad.try_recv().unwrap(),
            Err(ScheduleError::Access {
                access: "read",
                address: 0x100,
                ..
            })
        ));
        assert!(good.try_recv().unwrap().is_ok());
        assert!(queue.is_empty());
    }

    #[test]
    fn abandoned_reads_are_not_sent() {
        let mut queue = queue();
        drop(read(&mut queue, Priority::Interactive, &[(0x9000, 1)]));
        let _write = write(&mut queue, Priority::Interactive, 0x9800, &[1], 0xFFFF);
        let (_, request) = queue.next().unwrap();
        assert!(matches!(request, Request::Write { .. }));
        assert!(queue.next().is_none());
    }

    #[test]
    fn empty_accesses_finish_at_once() {
        let mut queue = queue();
        let mut read = read(&mut queue, Priority::Interactive, &[(0x9000, 0)]);
        assert_eq!(read.try_recv().unwrap().unwrap(), [Vec::<u64>::new()]);
        let (reply, mut written) = oneshot::channel();
        queue.submit(Submission::Write {
            priority: Priority::Interactive,
            writes: Vec::new(),
            reply,
        });
        assert!(written.try_recv().unwrap().is_ok());
        assert!(queue.is_empty());
    }

    #[test]
    fn ranges_overlap() {
        assert!(overlaps(&[(0, 2), (10, 12)], &[(11, 13)]));
        assert!(!overlaps(&[(0, 2), (10, 12)], &[(2, 10), (12, 20)]));
        assert!(!overlaps(&[], &[(0, 1)]));
    }
}
