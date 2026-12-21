//! The scheduler against a fake probe that charges what the real one does
//! (docs/access-findings.md): each request spends a fixed overhead getting
//! to the probe, which overlaps with other requests, then occupies the probe
//! alone, in order of arrival. Tokio's paused clock makes the timings exact.
//!
//! Tokio's timer resolves milliseconds, so the fake runs 1000 times slow:
//! one modelled microsecond is a millisecond on the paused clock. The
//! scheduler itself only reasons in estimated costs, never the clock.

use std::collections::HashMap;
use std::ops::Range;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::future::join_all;
use tiny_hil::dslite::DsliteError;
use tiny_hil::error::Kind;
use tiny_hil::plan::{Block, Cost, Planner, Spans};
use tiny_hil::scheduler::{DEFAULT_LIMIT, Memory, Pending, Priority, ScheduleError, Scheduler};
use tiny_hil::signals::{Signals, encode};
use tiny_hil::symbols::{Image, Value};
use tokio::time::{Instant, sleep, sleep_until};

/// Time from sending a request until the probe can start on it.
const OVERHEAD: Duration = Duration::from_millis(4);
/// Time from the probe finishing until the reply arrives.
const RETURN: Duration = Duration::from_micros(300);
const SLOW: u32 = 1000;

/// A modelled duration on the paused clock.
fn slow(duration: Duration) -> Duration {
    duration * SLOW
}

/// Modelled time since `start`.
fn since(start: Instant) -> Duration {
    start.elapsed() / SLOW
}

async fn pause(duration: Duration) {
    sleep(slow(duration)).await;
}

#[derive(Clone, Default)]
struct Probe(Arc<Mutex<ProbeState>>);

#[derive(Default)]
struct ProbeState {
    memory: HashMap<u64, u64>,
    unmapped: Option<Range<u64>>,
    /// When the probe finishes what it has been given.
    free: Option<Instant>,
    in_flight: usize,
    max_in_flight: usize,
    /// Requests in the order the probe ran them.
    log: Vec<(&'static str, u64, usize)>,
}

impl Probe {
    /// Books the probe for a request sent now; returns when it starts and
    /// finishes.
    fn book(&self, work: Duration) -> (Instant, Instant) {
        let mut state = self.0.lock().unwrap();
        let ready = Instant::now() + slow(OVERHEAD);
        let start = state.free.map_or(ready, |free| free.max(ready));
        state.free = Some(start + slow(work));
        state.in_flight += 1;
        state.max_in_flight = state.max_in_flight.max(state.in_flight);
        (start, start + slow(work))
    }

    fn set(&self, address: u64, value: u64) {
        self.0.lock().unwrap().memory.insert(address, value);
    }

    fn get(&self, address: u64) -> u64 {
        self.0
            .lock()
            .unwrap()
            .memory
            .get(&address)
            .copied()
            .unwrap_or(0)
    }

    fn log(&self) -> Vec<(&'static str, u64, usize)> {
        self.0.lock().unwrap().log.clone()
    }

    fn max_in_flight(&self) -> usize {
        self.0.lock().unwrap().max_in_flight
    }
}

impl Memory for Probe {
    fn read(&self, block: Block) -> Pending<Vec<u64>> {
        let (start, end) = self.book(Cost::default().read(block.units));
        let probe = self.clone();
        Box::pin(async move {
            sleep_until(start).await;
            let result = {
                let mut state = probe.0.lock().unwrap();
                state.log.push(("read", block.address, block.units));
                let range = block.address..block.end();
                match &state.unmapped {
                    Some(unmapped) if range.start < unmapped.end && unmapped.start < range.end => {
                        Err(DsliteError::Command {
                            command: "scripting.memory.read".to_owned(),
                            message: "Memory map prevented reading".to_owned(),
                            data: serde_json::Value::Null,
                        })
                    }
                    _ => Ok(range
                        .map(|address| state.memory.get(&address).copied().unwrap_or(0))
                        .collect()),
                }
            };
            sleep_until(end + slow(RETURN)).await;
            probe.0.lock().unwrap().in_flight -= 1;
            result
        })
    }

    fn write(&self, address: u64, units: Vec<u64>) -> Pending<()> {
        let (start, end) = self.book(Cost::default().write(units.len()));
        let probe = self.clone();
        Box::pin(async move {
            sleep_until(start).await;
            let result = {
                let mut state = probe.0.lock().unwrap();
                state.log.push(("write", address, units.len()));
                let end = address + units.len() as u64;
                match &state.unmapped {
                    Some(unmapped) if address < unmapped.end && unmapped.start < end => {
                        Err(DsliteError::Command {
                            command: "scripting.memory.write".to_owned(),
                            message: "Memory map prevented writing".to_owned(),
                            data: serde_json::Value::Null,
                        })
                    }
                    _ => {
                        for (address, value) in (address..).zip(units) {
                            state.memory.insert(address, value);
                        }
                        Ok(())
                    }
                }
            };
            sleep_until(end + slow(RETURN)).await;
            probe.0.lock().unwrap().in_flight -= 1;
            result
        })
    }
}

fn planner() -> Planner {
    Planner {
        cost: Cost::default(),
        spans: Spans::new([Block::new(0x8000, 0x8000)]),
        max_units: 256,
        unit_bits: 16,
    }
}

fn start(probe: &Probe) -> Scheduler {
    Scheduler::spawn(probe.clone(), planner(), DEFAULT_LIMIT)
}

fn ms(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1000.0
}

#[tokio::test(start_paused = true)]
async fn scattered_reads_keep_the_probe_busy_without_flooding_it() {
    let probe = Probe::default();
    let scheduler = start(&probe);
    // 100 one-word reads too far apart to share requests.
    for i in 0..100 {
        probe.set(0x8000 + i * 64, i);
    }
    let begin = Instant::now();
    let reads = (0..100)
        .map(|i| scheduler.read(Priority::Interactive, vec![Block::new(0x8000 + i * 64, 1)]));
    let results = join_all(reads).await;
    let elapsed = since(begin);
    for (i, result) in results.into_iter().enumerate() {
        assert_eq!(result.unwrap(), [vec![i as u64]]);
    }
    // About 1.08 ms each once the pipeline is full: the probe never waits.
    let floor = Cost::default().read(1) * 100;
    assert!(
        elapsed >= floor && elapsed < floor + Duration::from_millis(10),
        "{:.1} ms against a floor of {:.1} ms",
        ms(elapsed),
        ms(floor)
    );
    assert!(probe.max_in_flight() <= 5, "{}", probe.max_in_flight());
    assert_eq!(probe.log().len(), 100);
}

#[tokio::test(start_paused = true)]
async fn reads_arriving_while_busy_share_requests() {
    let probe = Probe::default();
    let scheduler = start(&probe);
    // A struct's worth of variables, asked for by separate clients one
    // after another while earlier requests are still on their way.
    let mut reads = Vec::new();
    for i in 0..40 {
        reads.push(scheduler.read(Priority::Wait, vec![Block::new(0x9000 + i, 1)]));
        pause(Duration::from_micros(200)).await;
    }
    for result in join_all(reads).await {
        result.unwrap();
    }
    let requests = probe.log().len();
    assert!(requests < 10, "{requests} requests for 40 reads");
}

#[tokio::test(start_paused = true)]
async fn urgent_reads_overtake_bulk_reads() {
    let probe = Probe::default();
    let scheduler = start(&probe);
    let begin = Instant::now();
    // 4096 words: 16 capped requests, about 155 ms of probe time.
    let bulk = tokio::spawn(scheduler.read(Priority::Bulk, vec![Block::new(0x8000, 4096)]));
    pause(Duration::from_millis(20)).await;
    let asked = Instant::now();
    scheduler
        .read(Priority::Interactive, vec![Block::new(0xF000, 1)])
        .await
        .unwrap();
    let urgent = since(asked);
    let bulk = bulk.await.unwrap().unwrap();
    assert_eq!(bulk[0].len(), 4096);
    // At worst two bulk requests (about 10 ms each) are ahead of it.
    assert!(urgent < Duration::from_millis(28), "{:.1} ms", ms(urgent));
    assert!(since(begin) > Duration::from_millis(150));
}

#[tokio::test(start_paused = true)]
async fn reads_and_writes_keep_their_order() {
    let image = Image::open("testdata/fixture.out").unwrap();
    let count = image.resolve("g_block.count").unwrap();
    let probe = Probe::default();
    let scheduler = start(&probe);
    probe.set(count.address, 1);

    // A read queued before a write sees the old value; one queued after
    // sees the new value, even at a higher priority than the write.
    let before = scheduler.read(Priority::Interactive, vec![Block::new(count.address, 1)]);
    let write = scheduler.write(Priority::Bulk, vec![count.encode(&Value::Uint(2)).unwrap()]);
    let after = scheduler.read(Priority::Interactive, vec![Block::new(count.address, 1)]);
    let (before, write, after) = tokio::join!(before, write, after);
    write.unwrap();
    assert_eq!(before.unwrap(), [vec![1]]);
    assert_eq!(after.unwrap(), [vec![2]]);
}

#[tokio::test(start_paused = true)]
async fn bitfields_keep_their_neighbours() {
    let image = Image::open("testdata/fixture.out").unwrap();
    let mid = image.resolve("g_block.bits.mid").unwrap();
    let low = image.resolve("g_block.bits.low").unwrap();
    assert_eq!(mid.address, low.address);
    let probe = Probe::default();
    let scheduler = start(&probe);
    probe.set(mid.address, 0xFFFF);

    scheduler
        .write(
            Priority::Interactive,
            vec![mid.encode(&Value::Uint(0)).unwrap()],
        )
        .await
        .unwrap();
    let value = probe.get(mid.address);
    assert_eq!(mid.decode(&[value]).unwrap(), Value::Uint(0));
    assert_eq!(low.decode(&[value]).unwrap(), Value::Uint(7));
    assert_eq!(
        probe.log(),
        [("read", mid.address, 1), ("write", mid.address, 1)]
    );
}

#[tokio::test(start_paused = true)]
async fn a_failed_request_fails_only_its_accesses() {
    let probe = Probe::default();
    probe.0.lock().unwrap().unmapped = Some(0x100..0x200);
    let scheduler = start(&probe);
    let bad = scheduler.read(Priority::Interactive, vec![Block::new(0x180, 1)]);
    let good = scheduler.read(Priority::Interactive, vec![Block::new(0x9000, 1)]);
    let (bad, good) = tokio::join!(bad, good);
    assert!(
        matches!(&bad, Err(ScheduleError::Access { message, .. }) if message.contains("Memory map")),
        "{bad:?}"
    );
    assert!(good.is_ok());
}

#[tokio::test(start_paused = true)]
async fn get_keeps_other_chunks_without_retrying_a_failed_read() {
    let image = Image::open("testdata/fixture.out").unwrap();
    let table = image.resolve("g_table[0]").unwrap().address;
    let count = image.resolve("g_block.count").unwrap().address;
    let probe = Probe::default();
    probe.set(count, 42);
    probe.0.lock().unwrap().unmapped = Some(table..table + 1);
    let signals = Signals::new(image, start(&probe));

    let failure = signals
        .get(&[
            "g_table[0]".into(),
            "g_block.count".into(),
            "g_table[1]".into(),
        ])
        .await
        .unwrap_err();
    assert_eq!(failure.kind, Kind::Target);
    let error = serde_json::to_value(failure).unwrap();
    assert_eq!(error["values"], serde_json::json!({"g_block.count": 42}));
    assert_eq!(error["errors"][0]["path"], "g_table[0]");
    assert_eq!(error["errors"][1]["path"], "g_table[1]");
    assert_eq!(probe.log(), [("read", table, 2), ("read", count, 1)]);
}

#[tokio::test(start_paused = true)]
async fn a_set_says_which_values_it_wrote() {
    let image = Image::open("testdata/fixture.out").unwrap();
    let count = image.resolve("g_block.count").unwrap();
    let started = image.resolve("g_started").unwrap();
    let toggle = image.resolve("g_toggle").unwrap();
    let probe = Probe::default();
    probe.0.lock().unwrap().unmapped = Some(toggle.address..toggle.address + 2);
    let scheduler = start(&probe);
    let signals = Signals::new(image, scheduler);
    let values = serde_json::json!({ "g_block.count": 3, "g_toggle": 1, "g_started": 4 });
    let writes = encode(signals.image(), values.as_object().unwrap()).unwrap();

    let failure = signals.set(writes).await.unwrap_err();
    assert_eq!(failure.kind, Kind::Target);
    assert_eq!(failure.written, ["g_block.count", "g_started"]);
    assert_eq!(failure.errors.len(), 1);
    assert_eq!(failure.errors[0].path, "g_toggle");
    assert_eq!(probe.get(count.address), 3);
    assert_eq!(probe.get(started.address), 4);

    let retry = serde_json::json!({ "g_toggle": 1 });
    let writes = encode(signals.image(), retry.as_object().unwrap()).unwrap();
    let failure = signals.set(writes).await.unwrap_err();
    assert!(failure.written.is_empty());
    assert!(failure.message.contains("g_toggle"), "{}", failure.message);
}

#[tokio::test(start_paused = true)]
async fn the_values_of_a_set_share_requests() {
    let image = Image::open("testdata/fixture.out").unwrap();
    let first = image.resolve("g_table[0]").unwrap();
    let probe = Probe::default();
    let signals = Signals::new(image, start(&probe));
    let values = serde_json::json!({ "g_table[0]": 5, "g_table[1]": 6, "g_table[2]": 7 });
    let writes = encode(signals.image(), values.as_object().unwrap()).unwrap();
    signals.set(writes).await.unwrap();
    assert_eq!(probe.log(), [("write", first.address, 3)]);
}

/// Firmware can guard data with a counter or flag placed after it.
#[tokio::test(start_paused = true)]
async fn a_set_writes_in_increasing_address_order() {
    let image = Image::open("testdata/fixture.out").unwrap();
    let mut paths = [
        "g_started",
        "g_toggle",
        "g_block.count",
        "g_table[3]",
        "g_table[0]",
    ]
    .map(|path| (image.resolve(path).unwrap().address, path));
    paths.sort_unstable_by(|a, b| b.cmp(a));
    let probe = Probe::default();
    let signals = Signals::new(image, start(&probe));
    let values: serde_json::Map<String, serde_json::Value> = paths
        .iter()
        .map(|(_, path)| (path.to_string(), 1.into()))
        .collect();
    let writes = encode(signals.image(), &values).unwrap();
    signals.set(writes).await.unwrap();

    let addresses: Vec<u64> = probe.log().iter().map(|&(_, address, _)| address).collect();
    assert!(addresses.len() > 1, "{addresses:x?}");
    assert!(addresses.is_sorted(), "{addresses:x?}");
}

#[tokio::test(start_paused = true)]
async fn the_scheduler_stops_with_its_last_handle() {
    let image = Image::open("testdata/fixture.out").unwrap();
    let count = image.resolve("g_block.count").unwrap();
    let probe = Probe::default();
    let scheduler = start(&probe);
    // Work already submitted still finishes, even unawaited.
    let write = scheduler.write(Priority::Bulk, vec![count.encode(&Value::Uint(5)).unwrap()]);
    let read = scheduler.read(Priority::Bulk, vec![Block::new(0x9000, 1)]);
    drop(scheduler);
    drop(write);
    assert!(read.await.is_ok());
    // Then the task ends and lets go of its memory. A task left parked
    // would hold its clone forever, and the paused clock would run out the
    // timeout (polling by sleeping, so that the clock can advance).
    tokio::time::timeout(slow(Duration::from_secs(1)), async {
        while Arc::strong_count(&probe.0) > 1 {
            pause(Duration::from_micros(10)).await;
        }
    })
    .await
    .expect("the scheduler task ended");
    assert_eq!(probe.get(count.address), 5);
}
