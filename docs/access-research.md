# Research brief: debug-probe access

tiny-hil reads and writes firmware variables through DSLite while the target
runs. A typical request is "these N variables, now", for N from one to a few
hundred, with no regard for where they sit in memory. Probe access will be
the bottleneck of the whole tool. Before anything that plans or schedules
accesses is designed, this brief collects what has to be known about the
cost and behaviour of access through DSLite on real hardware.

The output is answers and measurements, not a design. Where a question
suggests an approach, measure what it would depend on; do not build it.

## What is known

All of it was measured on an F280049C LaunchPad (on-board XDS110, 2-pin
cJTAG, TCLK 14 MHz unless noted), Windows, DSLite 21.0, with the target
running. Few samples, no variance reported.

| Access | Result | Source |
| --- | --- | --- |
| `readOne`, one at a time | ~8 ms each | raw Python client, Go and Rust clients |
| `readOne`, 50 concurrent | ~1.2 ms each | same |
| `write` 1 word, 50 concurrent | ~1.2–1.6 ms each | same |
| `read` 1024 × 16-bit | 41 ms (production firmware), 64 ms (RAM-loaded fixture) | same |
| `read` 1024 × 16-bit at 5.5 MHz TCLK | 52–60 ms | raw Python client |
| 32-bit values | tear while running, even read with `bitSize` 32 | `g_toggle` in `testdata/fixture.c` |

- **Concurrency:** requests are sent without waiting for earlier replies
  and matched by id (`src/dslite/connection.rs`). Whether DSLite or the
  probe overlaps any work, or just queues, is unknown.
- **Block reads:** about 0.04–0.06 ms per word against ~1.2 ms per
  pipelined request, so gaps of a few tens of words look cheaper to read
  through than to skip. That is one data point per size.
- **Stress:** DSLite exited after a few dozen abandoned
  `expressions.evaluate` requests. Memory requests were not stressed beyond
  50 in flight.

## Setup

- **Target:** the F280049C LaunchPad, `testdata/fixture.out` loaded into
  RAM (flash untouched), plus any production-sized image the user provides.
  Note which image each result comes from: the fixture and a production
  image already gave different block-read times.
- **Client:** `src/dslite`. Write measurement code as a temporary example
  or test outside `src/`, and delete it when the research is done; only
  the findings stay. `examples/bench.rs` is the starting point and goes
  with it.
- **Raw data:** keep CSVs outside the repository. Each row records the
  image, TCLK, request shape, concurrency, sample count, median, p95 and
  maximum.
- **Repetition:** report medians and spread over enough runs to tell real
  differences from noise, and check for drift over a long run.

## Questions

### 1. Cost of one request

1. What does a single `scripting.memory.read` cost against `count` (1, 2,
   4 … 4096) for 16-bit units? Fit fixed and per-word cost, and find any
   steps or limits (maximum count per request, packet sizes).
2. The same for `bitSize` 32 and `bitSize` null. Are 32-bit reads cheaper
   per word, the same, or split into two accesses?
3. `readOne` against `read` with `count` 1: same cost?
4. `write` against count, the same way as reads.
5. How do these change with the target halted, with TCLK (default, 5.5,
   10, 14 MHz and the probe's maximum), and between 2-pin cJTAG and 4-pin
   JTAG if the board can do 4-pin?
6. Is there per-request cost in the client or the websocket (JSON size,
   `!bi:` revival, serde) that shows up at high rates? Profile the host.

### 2. Concurrency

1. Throughput against requests in flight (1, 2, 4 … 256) for small reads
   and for block reads. Where does it plateau? Does it ever get worse?
2. Are replies always in request order? Measure reordering.
3. Does DSLite overlap anything, or process strictly one request at a time?
   Compare N concurrent small reads with one block read of the same span.
4. Mixed traffic: do writes queued behind reads (or the reverse) wait for
   all earlier requests? What is the latency of one urgent request behind a
   queue of 100?
5. Failure modes: what happens at very high depth, with abandoned requests,
   on a request to unmapped memory, when the probe is unplugged, when the
   target resets or halts by itself mid-queue? Does DSLite recover, exit or
   hang? Do pending requests all get replies?

### 3. Other DSLite commands

1. Besides `scripting.*`, DSLite lists lower-level `memory.read`,
   `memory.write` and `memory.getMap` (seemingly the IDE's memory view).
   What are their arguments and replies, and do they perform differently?
   Can one request read several ranges?
2. `scripting.memory.memMap.get` and `memory.getMap`: what memory map do
   they return for this device? Does it distinguish RAM from peripheral
   registers and unmapped space?
3. Do any commands or settings exist for continuous or periodic reads
   (watch windows, auto-refresh, real-time mode) that push values as
   events instead of being polled? List candidates from `listCommands` and
   the TI scripting docs, and try them.
4. Do debugger settings change access cost (for example caching, memory
   verification after writes, or real-time options)? List the settings
   DSLite exposes for this core and test the plausible ones.

### 4. Memory regions

1. Which address ranges on the F28004x are safe to read while running
   without side effects (RAM blocks), and which are not (peripheral
   registers with read-to-clear bits, unmapped space)?
2. What does a read of unmapped memory or a protected region return: an
   error, zeros, or does it stall the probe?
3. Is access cost the same across RAM blocks (M0/M1, LSx, GSx, CLA message
   RAMs), or does it depend on bus arbitration with the running CPU and
   CLA?
4. How much does a busy CPU or CLA (tight loops, DMA) slow debug access?

### 5. Consistency and timing

1. How long does one block read take on the target side, as opposed to
   the host round trip? Over what time window is a 1024-word read sampled?
   Use a fast-changing counter to find out.
2. For a set of variables read in one plan, what is the spread in sampling
   time between the first and last value?
3. Tearing: confirm the earlier result with more samples. Does a block
   read that covers a 32-bit value tear as often as separate reads? Does
   anything give an atomic 32-bit read?
4. Write latency: how long from sending a write until the firmware sees it
   (use a variable the fixture copies to another each loop)?
5. Write order: are pipelined writes applied in request order? Is a write
   followed by a read of the same address guaranteed to read the new value?

### 6. Realistic workloads

Measure end-to-end time for request shapes an agent would make, against the
fixture and a production-sized image:

1. 1, 10, 50, 200 scalar variables spread across RAM at random.
2. The same variables clustered (a few structs).
3. Every scalar of one large struct or array.
4. A poll loop: the same 20 variables repeatedly, as fast as possible.
   Achievable rate and jitter.
5. A simulation tick: read 10 outputs, write 10 inputs, repeat. Achievable
   rate and jitter.

For each, compare naive access (one request per variable, sequential and
concurrent) with reading covering blocks, to bound what any planning could
gain.

### 7. Platform

1. Does the DSLite build on Linux (x64, and ARM if one exists) or macOS
   show the same costs? Only if such a machine is available.
2. Does a newer XDS110 firmware (DSLite 21 asks for 3.0.0.43; the probe has
   3.0.0.28) change anything? Do not update the probe without asking.

## Deliverables

- `docs/access-findings.md`: answers to each question, with tables of
  medians and spread, and what is still unknown. No design proposals.
- Raw data and measurement code kept outside the repository, and the
  temporary example deleted.
- A short list of facts that most constrain the design, in order of
  impact.
