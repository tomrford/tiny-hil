//! Schedules reads and writes of target memory through DSLite.
//!
//! DSLite runs requests one at a time, in the order they arrive, with no
//! priorities (docs/access-findings.md). So the scheduler keeps only enough
//! requests in flight to keep the probe busy and holds everything else
//! itself. Whenever there is room, it plans every waiting access of the
//! most urgent priority together and sends the request that serves the
//! oldest of them. Accesses arriving while the probe is busy therefore
//! share requests, and an idle probe gets a new access at once.
//!
//! Order: an access that overlaps an earlier waiting access, where either
//! writes, waits until that one is sent, and lends it its priority. DSLite
//! keeps the order requests are sent in, so a read after a write sees the
//! written value. An access is never served by a request sent before it
//! arrived: values are sampled after they were asked for.

mod queue;

use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

use futures_util::stream::FuturesUnordered;
use futures_util::{StreamExt, TryFutureExt};
use tokio::sync::{mpsc, oneshot};

use crate::dslite::{Core, DsliteError};
use crate::plan::{Block, Planner};
use crate::symbols::Write;

use queue::{Queue, ReadReply, Request, Response, Submission};

type BlockResult = Result<Vec<u64>, std::sync::Arc<ScheduleError>>;

/// How urgent an access is. Higher priorities are sent first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Priority {
    /// Large reads that can wait, such as configured chunks.
    Bulk,
    /// Polls for `wait` conditions, which can sample late without harm.
    Wait,
    /// Simulation ticks, whose timing the model feels.
    Sim,
    /// A `get` or `set` someone is waiting on.
    Interactive,
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ScheduleError {
    #[error("{access} of {units} units at {address:#x}: {message}")]
    Access {
        access: &'static str,
        address: u64,
        units: usize,
        message: String,
    },

    #[error("the scheduler has stopped")]
    Stopped,
}

/// A request on its way: resolves when the target has answered.
pub type Pending<T> = Pin<Box<dyn Future<Output = Result<T, DsliteError>> + Send>>;

/// Target memory as the scheduler drives it. Each call sends its request
/// at once, and requests take effect in the order they are sent.
pub trait Memory: Send + 'static {
    fn read(&self, block: Block) -> Pending<Vec<u64>>;
    fn write(&self, address: u64, units: Vec<u64>) -> Pending<()>;
}

impl Memory for Core {
    fn read(&self, block: Block) -> Pending<Vec<u64>> {
        Box::pin(Core::read(self, block.address, block.units, None))
    }

    fn write(&self, address: u64, units: Vec<u64>) -> Pending<()> {
        let reply = Core::write(self, address, &units, None);
        Box::pin(async move { reply.await.map(|_| ()) })
    }
}

/// About four one-word reads: enough to keep the probe busy behind the
/// ~4 ms each request spends before reaching it.
pub const DEFAULT_LIMIT: Duration = Duration::from_millis(5);

/// A handle to the scheduler task. Clones share it.
#[derive(Clone, Debug)]
pub struct Scheduler {
    submissions: mpsc::UnboundedSender<Submission>,
}

impl Scheduler {
    /// Starts the scheduler task on the current tokio runtime. `limit` is
    /// the estimated probe time to keep in flight. The task ends once every
    /// handle is dropped and the accesses already submitted are done.
    pub fn spawn(memory: impl Memory, planner: Planner, limit: Duration) -> Self {
        let (submissions, received) = mpsc::unbounded_channel();
        tokio::spawn(run(memory, Queue::new(planner, limit), received));
        Self { submissions }
    }

    /// Reads each block and returns their units in the same order. The
    /// access is queued when this is called; dropping the future before it
    /// is sent withdraws it.
    pub fn read(
        &self,
        priority: Priority,
        blocks: Vec<Block>,
    ) -> impl Future<Output = Result<Vec<Vec<u64>>, ScheduleError>> + Send + use<> {
        let (reply, replied) = oneshot::channel();
        let _ = self.submissions.send(Submission::Read {
            priority,
            blocks,
            reply: ReadReply::All(reply),
        });
        async move { replied.await.unwrap_or(Err(ScheduleError::Stopped)) }
    }

    /// Like `read`, but finish the other blocks if a probe request fails.
    pub(crate) async fn read_partial(
        &self,
        priority: Priority,
        blocks: Vec<Block>,
    ) -> Result<Vec<BlockResult>, ScheduleError> {
        let (reply, replied) = oneshot::channel();
        let _ = self.submissions.send(Submission::Read {
            priority,
            blocks,
            reply: ReadReply::Partial(reply),
        });
        replied.await.map_err(|_| ScheduleError::Stopped)
    }

    /// Writes encoded values, applied in order. Bitfields are read, merged
    /// and written back. The access is queued when this is called, and goes
    /// ahead even if the future is dropped.
    pub fn write(
        &self,
        priority: Priority,
        writes: Vec<Write>,
    ) -> impl Future<Output = Result<(), ScheduleError>> + Send + use<> {
        let (reply, replied) = oneshot::channel();
        let _ = self.submissions.send(Submission::Write {
            priority,
            writes,
            reply,
        });
        async move { replied.await.unwrap_or(Err(ScheduleError::Stopped)) }
    }
}

type InFlight = Pin<Box<dyn Future<Output = (u64, Result<Response, String>)> + Send>>;

async fn run(
    memory: impl Memory,
    mut queue: Queue,
    mut submissions: mpsc::UnboundedReceiver<Submission>,
) {
    let mut in_flight: FuturesUnordered<InFlight> = FuturesUnordered::new();
    let mut open = true;
    loop {
        while let Some((id, request)) = queue.next() {
            let response: Pending<Response> = match request {
                Request::Read(block) => Box::pin(memory.read(block).map_ok(Response::Read)),
                Request::Write(run) => Box::pin(
                    memory
                        .write(run.address, run.units)
                        .map_ok(|()| Response::Written),
                ),
            };
            in_flight.push(Box::pin(async move {
                (id, response.await.map_err(|err| err.to_string()))
            }));
        }
        if !open && queue.is_empty() {
            return;
        }
        tokio::select! {
            submission = submissions.recv(), if open => match submission {
                Some(submission) => queue.submit(submission),
                None => open = false,
            },
            Some((id, result)) = in_flight.next() => queue.complete(id, result),
            else => return,
        }
        // Everything that arrived meanwhile is planned together.
        while let Ok(submission) = submissions.try_recv() {
            queue.submit(submission);
        }
    }
}
