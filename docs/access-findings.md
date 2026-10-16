# Findings: debug-probe access

What debug-probe access through DSLite costs, and how it behaves while the
target runs, measured on hardware before anything that plans or schedules
accesses was designed. Sections follow the questions that were asked:
cost of one request (1), concurrency (2), other DSLite commands (3),
memory regions (4), consistency and timing (5), realistic workloads (6),
platform (7), and the same measurements on a production-sized image (8).
Measurements only: the design built on them lives in
[design.md](design.md).

## Setup

- **Board:** F280049C LaunchPad, on-board XDS110 (firmware 3.0.0.28),
  2-pin cJTAG. TCLK 14 MHz unless a table says otherwise. Windows 11,
  DSLite 21.0.0.4166.
- **Images:**
  - **research:** a RAM-only firmware written for these measurements and
    kept outside the repository. It runs a main loop of about 2 µs at
    100 MHz SYSCLK (10 MHz on request) with a free-running CPU timer, a
    32- and a 64-bit toggle, a word the loop copies to another, a log of
    successive values of a write probe, buffers stamped with the timer
    every loop, and switchable load: a CPU loop over a RAM block, DMA
    copying between GS RAMs, a CLA task looping over shared LS RAM,
    timer interrupts with a set duty, and DBGM held set. It also echoes
    every new value of its input word on the probe's backchannel UART.
    Unless stated, results come from this image at 100 MHz.
  - **fixture:** `testdata/fixture.out`, loaded into RAM.
  - **production:** a production-sized application programmed into
    flash from its DWARF 4 build; see
    [section 8](#8-production-sized-image).
- **Client:** a timestamping websocket client written for the
  measurements (same protocol as `src/dslite`), plus the library
  `Connection` for comparison. Latency is from queuing a request to
  parsing its reply on the host. Samples are interleaved across request
  shapes so that drift does not look like a size effect.
- **Spread:** tables give the median and, where it matters, p05/p95 and
  max over n samples. Raw CSVs are outside the repository.

## Summary: what constrains a request planner most

In order of impact:

1. **One request costs about 1.05–1.2 ms of probe time, whatever it
   carries, and DSLite runs requests strictly one at a time in FIFO
   order.** Pipelining hides latency but never overlaps work: throughput
   is set by request count. Reaching that floor needs at least 4 reads
   or 16–32 writes in flight; one request at a time costs 4.4–7.7 ms
   each.
2. **A word costs about 31–34 µs to read and 58–61 µs to write** (RAM,
   100 MHz SYSCLK, 14 MHz TCLK). Reading through a gap is cheaper than a
   second request up to about **30–35 words**. Flash and OTP cost 2.4×
   more per word; peripheral registers about 1.7×.
3. **No priority and no reordering:** a request waits for everything
   queued before it. Behind 100 queued 1024-word reads, one urgent
   one-word read waited 3.5 s.
4. **Nothing is atomic while running.** The probe reads words one at a
   time, about 28.5 µs apart on the target, even inside a 32-bit or
   block read. A 1024-word block is sampled over 29 ms; values in
   separate pipelined requests are about 1 ms apart. Only legacy stop
   mode (which halts the CPU for each access) gave untorn values.
5. **Jitter is dominated by DSLite, not the target.** A background task
   about every 500 ms adds about 15 ms to whichever request it hits, so
   p95 and max are several times the median for anything polled.
6. **Cost depends on SYSCLK (reads only) and TCLK (all words), not on
   target load or halt state.** CPU, DMA, CLA and interrupt load, even
   DBGM held set 99 % of the time, changed nothing measurable. Halted and
   running throughput are the same.
7. **Address validity is checked by DSLite's memory map.** A
   `scripting.memory.read` that touches an unmapped word fails as a
   whole; the low-level `memory.read` returns per-word errors instead.
   Neighbouring pipelined requests are unaffected.

## 1. Cost of one request

### 1.1–1.4 Size, type and command

Sequential latency (one request at a time, interleaved shapes, n = 30
each), running and halted:

| Words | read 16 run | read 16 halt | write 16 run | write 16 halt |
| ---: | ---: | ---: | ---: | ---: |
| 1 | 5.1 | 1.9 | 5.0 | 1.8 |
| 16 | 5.9 | 2.6 | 5.9 | 2.9 |
| 64 | 7.1 | 4.0 | 9.2 | 5.3 |
| 256 | 13.4 | 10.4 | 20.5 | 16.9 |
| 1024 | 37.5 | 33.9 | 66.5 | 63.4 |
| 2048 | 70.0 | 65.9 | 125.1 | 122.1 |
| 4096 | 133.7 | 130.9 | 245.2 | 241.8 |

Milliseconds, medians. p05 is 10–20 % below the median; p95 is 1.5–4×
the median below 128 words (the 500 ms spikes, see 1.6) and within 10 %
above 1024 words.

Linear fit over 256–4096 words (sequential):

| Request | Fixed, running | Fixed, halted | Per word |
| --- | ---: | ---: | ---: |
| `read`, `bitSize` 16 | 5.3 ms | 2.0 ms | 31.4 µs |
| `read`, `bitSize` 32 (half the count) | 5.1 ms | 2.1 ms | 31.3 µs |
| `read`, `bitSize` null | 5.5 ms | 2.2 ms | 31.5 µs |
| low-level `memory.read` "16" | 5.5 ms | 2.1 ms | 32.2 µs |
| `write`, `bitSize` 16 | 5.7 ms | 2.3 ms | 58.5 µs |
| `write`, `bitSize` 32 | 6.0 ms | 1.9 ms | 58.3 µs |

Pipelined (8 in flight, steady state, n = 5 runs of 20–400 requests) fits
**1.05 ms + 33.7 µs per word** for reads and **1.2 ms + 61 µs per word**
for writes:

| Words | read, ms/request | write, ms/request |
| ---: | ---: | ---: |
| 1 | 1.10 | 1.34 (32 in flight) |
| 16 | 1.69 | 2.22 |
| 64 | 3.3 | 5.4 |
| 256 | 9.9 | 17.5 |
| 1024 | 35.5 | 64.1 |
| 4096 | 135.0 | 248.2 |

- **32-bit and null `bitSize`:** same cost per word as 16-bit. A 32-bit
  value is fetched as two 16-bit accesses (see 5.1 and 5.3).
- **`readOne` against `read` with count 1:** the same. Sequential running
  5.0 against 5.1 ms, halted 1.4 against 1.9 ms (within the spread);
  pipelined 1.05–1.10 ms for both.
- **Limits:** low-level `memory.read` returns at most **32767** values per
  request (it reads that many and reports no error). `scripting.memory.read`
  has no such cap: 32768 words came back in one request (1.06 s for
  32767); 65535 from 0x8000 failed only because it ran into unmapped
  memory. No
  limit was found for `write` up to 4096 words.
- **Steps:** none. A pipelined sweep of every size from 1 to 64 words,
  every 40 words to 1024, and points around 2048, 4096, 8192 and 16384
  is smooth: 1.07 ms for 1 word, about 37 µs per word below 64 words,
  32.5 µs per word at 16384 (533 ms), residuals from a straight line
  under 3 % and no jump at any power of two. Writes from 1 to 1024
  words are as smooth.

### 1.5 Halted, TCLK, JTAG mode

- **Halted against running:** halting lowers only the sequential fixed
  cost (2 ms against 5.3 ms). Pipelined throughput and per-word cost are
  identical (table above).
- **TCLK** (running, sequential medians, n = 15; per word from 1024 and
  4096 words; pipelined one-word floor at 8 in flight):

  | TCLK | read µs/word | write µs/word | read 1024 | pipelined 1 word |
  | --- | ---: | ---: | ---: | ---: |
  | default (5.5 MHz) | 47.1 | 89.1 | 54.5 ms | 1.40 ms |
  | 5.5 MHz | 46.5 | 89.1 | 56.0 ms | 1.49 ms |
  | 8.5 MHz | 38.0 | 72.9 | 44.8 ms | 1.20 ms |
  | 10 MHz | 36.7 | 70.1 | 43.8 ms | 1.25 ms |
  | 12 MHz | 34.4 | 65.4 | 42.2 ms | 1.20 ms |
  | 14 MHz (the probe's maximum) | 31.1 | 58.6 | 38.8 ms | 1.17 ms |

  Per word fits about 21 µs + 140 TCLK cycles for reads and 39 µs + 276
  TCLK cycles for writes. The fixed per-request cost hardly depends on
  TCLK.
- **SYSCLK** matters for reads only: at 10 MHz SYSCLK a 1024-word read
  took 57.1 ms running (44.7 halted) against 39.7 (34.2) at 100 MHz, about
  50 against 31 µs per word; writes were unchanged (66.5 against 66.0 ms).
  The fixture sets no clock and runs at whatever the previous firmware
  left, which explains the 41 against 64 ms of the earlier spot checks.
- **4-pin JTAG:** a configuration with JTAG (1149.1) instead of 2-pin
  cJTAG failed at `target.connect` ("Operation was aborted"). The
  LaunchPad's probe is presumably wired for 2-pin only; 4-pin is
  untested.

### 1.6 Host-side cost

- **Client:** the library `Connection` and the measurement client reached
  the same pipelined throughput on the same core (1.09 against 1.13 ms per
  one-word read, 35.7 against 35.8 ms per 1024-word read).
- **Decode:** parsing a 4096-value reply as DSLite sends it (44 kB JSON,
  `!bi:` strings) and reviving it takes 0.25 ms on the host, 0.2 % of the
  135 ms the read takes.
- **CPU:** host CPU time of the client and DSLite over 2000 pipelined
  requests stayed within the resolution of Windows process accounting
  (a few ms in total), so neither JSON nor the websocket is visible.
- **Sequential latency structure:** back-to-back one-word reads sit at a
  tight 7.5 ms (p05 7.3, p95 8.0). A request sent within about 3 ms of a
  one-word read's reply completes no earlier than about 7.5 ms after that
  reply; from 3 ms on it takes the 4.4 ms minimum. This tail follows
  one-word reads only: after a write, or after a 1024-word read, the next
  request is not delayed, and a request 0.5–1.5 ms after a write's reply
  is even faster than from idle (2.9–3.1 ms). Sequential medians therefore
  range 4.4–7.7 ms depending on pacing.
- **500 ms spikes:** in every sequential series, about every 500 ms one
  request takes 12–23 ms instead of ~5 (spacing 492–511 ms). It is
  DSLite's own periodic activity: it shows with any pacing, and the
  halted series have the same 20 ms tails.

### Drift

A 20-minute run (the battery of 4.3 every 30 s: 20 sequential one-word
reads, 300 pipelined, 6 block reads of 1024 words) showed no trend:
sequential medians 4.5–5.5 ms, pipelined 1.05–1.23 ms per request,
1024-word block medians 37.9–41.5 ms, in no order over time. DSLite's
working set stayed at 40.5–40.8 MB.

## 2. Concurrency

### 2.1 Throughput against requests in flight

Running, ms per request in steady state (median of 3 runs; each run 16–
4000 requests):

| In flight | read 1 | readOne | write 1 | read 16 | read 64 | read 256 | read 1024 |
| ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 1 | 5.39 | 4.97 | 4.37 | 5.35 | 7.00 | 13.8 | 39.6 |
| 2 | 3.34 | 3.11 | 2.73 | 3.52 | 5.21 | 12.0 | 37.7 |
| 4 | 1.16 | 1.10 | 1.97 | 1.69 | 3.28 | 10.0 | 35.8 |
| 8 | 1.10 | 1.09 | 1.51 | 1.69 | 3.33 | 10.0 | 36.5 |
| 16 | 1.09 | 1.10 | 1.34 | 1.73 | 3.30 | 10.2 | 36.4 |
| 64 | 1.29 | 1.11 | 1.20 | 1.71 | 3.29 | 10.0 | 35.6 |
| 256 | 1.13 | 1.14 | 1.14 | 1.68 | 3.35 | 10.0 | 35.7 |

It plateaus at 4 in flight for reads and 32 for writes and never got
worse, up to bursts of 4096 requests (1.07 ms per request). Latency above
the plateau is pure queueing: about depth × 1.1 ms (8.3 ms at 8, 133 ms
at 128, 276 ms at 256 for one-word reads).

### 2.2 Reply order

No reply ever arrived out of request order: 0 reordered in every depth
run above, in bursts of 512–4096, and in mixed read and write pipelines.

### 2.3 Overlap

None. k pipelined one-word reads of consecutive words against one read of
k words (running, n = 20):

| k | k × readOne | one read of k |
| ---: | ---: | ---: |
| 2 | 8.9 ms | 7.9 ms |
| 8 | 14.9 ms | 8.3 ms |
| 32 | 40.7 ms | 8.9 ms |
| 128 | 145 ms | 8.8 ms |
| 256 | 278 ms | 12.9 ms |

Halted: 272 ms against 9.3 ms for 256. On the target, consecutive
pipelined requests land about 1.01 ms apart (CPU timer read in each,
median 1.01–1.17 ms, p05 0.96 ms, see 5.2), the same as the host-side
throughput. Each request occupies about 1 ms between target accesses
and requests do not overlap; the rest of the single-request latency of
4.4–7.7 ms is spent outside the target access (mostly before it, see
5.4), and only that part is hidden by pipelining.

### 2.4 Mixed traffic

FIFO throughout. An urgent `readOne` or one-word `write` sent behind a
queue never replied before the last queued request (0/10 in every case):

| Queue ahead | urgent readOne | urgent write |
| --- | ---: | ---: |
| none | 3.9 ms | 7.7 ms |
| 10 one-word reads | 14.0 ms | 17.9 ms |
| 10 one-word writes | 13.9 ms | 14.1 ms |
| 10 × 1024-word reads | 347 ms | 365 ms |
| 100 one-word reads | 122 ms | 110 ms |
| 100 one-word writes | 108 ms | 110 ms |
| 100 × 1024-word reads | 3524 ms | 3530 ms |

The firmware's timer stamps confirm execution order on the target: in a
pipelined read, write, read, the write landed after the first read and
before the second in 200/200 runs, about 1.07 and 1.04 ms apart.

### 2.5 Failure modes

| Case | Result |
| --- | --- |
| 512–4096 requests sent at once | All answered, in order, no errors, 1.07–1.44 ms per request; DSLite fine afterwards. |
| 100, 1000, 5000 abandoned reads | DSLite answers them all (the replies are discarded); the next request waits behind them (8.1 s after 5000). No crash. |
| 10, 50, 200 abandoned `expressions.evaluate` | No crash this time; the next read waited 58 ms after 200. The earlier exit was not reproduced. |
| Read of unmapped memory | Error reply in 6–7 ms, see 4.2. Pipelined neighbours unaffected. |
| Firmware halts itself (`ESTOP0`) with 200 reads queued | All 201 requests answered successfully; target left halted; DSLite sends `targetState.changed` and `refresh`. |
| Firmware resets itself (watchdog) with 200 reads queued | All 201 answered successfully. DSLite then sent `targetState.changed` "Running" and, 4 ms later, "Suspended - S/W Breakpoint" (about 0.4 s after the reset was triggered): the target ended halted, presumably on a software breakpoint DSLite had placed, with the RAM firmware no longer running. |
| Probe unplugged | Not tested: needs someone at the board. |

## 3. Other DSLite commands

### 3.1 Lower-level memory commands

- `memory.read(location, type, count, format?)`: `location` is a string
  (`"0x9000"`, `"0x9000@Program"`), `type` a size or C type (`"16"`,
  `"32"`, `"unsigned int"`), `format` optional (`CSTYLEHEX`, ...). Reply:
  `{values: [string], locations: [string], indexedErrors: {index:
  message}}`. Values are strings in the natural format (signed decimal for
  `"16"`). Failures are per word: a read across unmapped memory succeeds
  with `"????"` and an error for those words. At most 32767 values per
  request; more are silently cut.
- `memory.write(location, type, [string])` replies `{indexedErrors}` and
  also reports failures per word instead of failing.
- Cost: the same as the scripting commands (see the fits in 1.1).
  The reply is 2.7 times larger in JSON (735 kB against 275 kB for 32767
  words).
- **Several ranges in one request:** neither read command takes ranges.
  `memory.exportAsHex` and `memory.exportAsCoff` take a list of ranges
  but write a file; ten one-word ranges took 18.4 and 15.3 ms, against
  18.0 ms for ten pipelined reads. No gain.
- `scripting.expressions.evaluate("g_counter")` costs the same as a read
  (5.0 ms).

### 3.2 Memory map

`scripting.memory.memMap.get` and `memory.getMap` return the same map,
built by the device GEL file (`GEL_MapAddStr`), enabled by default, with
attributes `R`, `W`, `NONE` and an access size (`AS2` for 16-bit, `AS4`
for 32-bit-only regions). For the Data page:

| Range | Attributes |
| --- | --- |
| 0x0000–0x09FF (M0, M1, peripheral frame) | R W |
| 0x0B00–0x0B5F (ADC results), 0x0CE0–0x0CFF (PIE regs) | R |
| 0x0C00–0x0C17, 0x0D00–0x0EBF, 0x0F00–0x12FF, 0x1400–0x157F | R W |
| 0x3000–0x69FF, 0x6B00–0x13FFF (peripherals, LS0–7, GS0–3) | R W |
| 0x40000–0x5FFFF, with gaps | R W AS4 |
| 0x70000–0x707FF, 0x78000–0x787FF (OTP), 0x80000–0x9FFFF (flash), 0x3E8000–0x3FFFFF (ROMs) | R |
| everything else | NONE |

It tells mapped from unmapped and read-only from writable, not RAM from
peripheral registers: both are `R W AS2` and sit in one entry (0x6B00–
0x13FFF covers the system registers and all LS/GS RAM). Pages are
Program, Data (default), IO (all `NONE`) and Peripheral.

### 3.3 Continuous or pushed reads

None found. `listCommands` on the root and the core lists no watch,
subscribe or periodic memory command. The events DSLite pushes are
`targetState.changed`, `refresh` (with a reason such as `TargetWrite`
or `TargetHalt`, no data), `memory.memoryMapChanged`,
`settings.propertyChanged`, `breakpoints.hit`, `symbols.changed` and
`progress.update`; none carries memory values. The TI scripting
documentation has no continuous-read API either. The candidates not
tried for lack of documentation: `dataStreams.createGTIInputStream`
(driver-specific stream setup) and the profile clock (`clock.*`, which
counts cycles, not values).

### 3.4 Settings

`scripting.settings.getDetailedSettings` lists, besides load, flash and
security settings: `UseLegacyStopMode`, `AllowInterruptsWhenHalted`
(real-time mode), `PoliteRealtimeMode`, `DisableIntWhileRunning`,
`LowPowerRunMode`, `HaltOnConnect`. There is no cache, no verify-after-
write and no refresh setting. Each plausible one tested alone (running,
battery of sequential, pipelined and block reads):

| Setting | Effect |
| --- | --- |
| `UseLegacyStopMode` true | Halts the CPU for every access: firmware loops of up to 16 ms (one-word reads) and over 1 s (pipelined writes). Sequential read 17.6 ms, pipelined 1.37 ms, 1024 words 56 ms. 32-bit reads untorn (0/200). |
| `AllowInterruptsWhenHalted` true | Setting it halts the target. Once running again: no change. |
| `PoliteRealtimeMode` false | No change. |
| `DisableIntWhileRunning` true | No change. |
| `LowPowerRunMode` true | No change. |

## 4. Memory regions

### 4.1 Safe and unsafe ranges

- **RAM:** M0, M1, LS0–LS7, GS0–GS3 and both CLA message RAMs read and
  write while running, including LS RAM configured as CLA program or data
  memory and the CLA-to-CPU message RAM (which the CPU itself cannot
  write): debug writes landed and read back in all of them.
- **Read side effects:** a debug read of SCI-A's receive buffer did not
  clear `RXRDY`, whether through `SCIRXBUF`, `SCIRXEMU`, a 16-word block
  read over the module, or the low-level `memory.read`. This is the only
  read-to-clear register tested; other peripherals are untested.
- **Peripheral frames** read without errors (CPU timers, PIE, ADC
  results, ePWM, system control, DCSM). The 32-bit-only (`AS4`) region at
  0x40000 also read with `bitSize` 16 without error.
- **Unmapped space** is refused by the memory map (4.2).

### 4.2 Unmapped and protected memory

| Read | Result |
| --- | --- |
| Unmapped (0x0A00, 0x14000, 0x200000), map on | `scripting.memory.read` fails as a whole: "Memory map prevented reading …" for each unmapped word, in 6–7 ms. Straddling the end of GS3 also fails the whole request. |
| Same, low-level `memory.read` | Succeeds with `"????"` and per-word errors. |
| Unmapped, map off (`memMap.enable(false)`) | Returns zeros, no error, no stall (4.3–7.8 ms). |
| Secure ROM 0x3E8000 | Zeros, no error. |
| DCSM registers 0x5F000 | Plain values. |

The board is not secured, so secured flash or RAM was not tested.

### 4.3 Cost across regions

Running, one-word sequential with a 5 ms gap, pipelined one-word at 8 in
flight, and a block read (n = 30, 3 and 10):

| Region | 1 word | pipelined | block |
| --- | ---: | ---: | ---: |
| M0, M1, LS0–LS7, GS0–GS3 | 5.0–6.9 ms | 1.09–1.30 ms | 38.7–43.7 ms / 1024 |
| CLA message RAMs | 5.2–5.3 ms | 1.09–1.12 ms | 5.5–5.8 ms / 24 |
| Flash bank 0 and 1, user OTP | 5.7–5.9 ms | 1.18–1.40 ms | 93.3–95.7 ms / 1024 |
| Boot ROM | 5.5 ms | 1.11 ms | 41.1 ms / 1024 |
| CPU timer, PIE, ADC result registers | 5.4–6.1 ms | 1.10–1.15 ms | 5.6–6.3 ms / 24 |
| ePWM1 registers | 6.1 ms | 1.45 ms | 13.6 ms / 256 |

All RAM blocks cost the same per word; the 39–44 ms spread follows
measurement order, not CPU activity (see 4.4). Flash and OTP cost about
88 µs per word (2.4× RAM) and the ePWM frame about 53 µs.

### 4.4 Busy target

Load changed nothing measurable in either direction (running, the same
battery at four addresses: GS0, LS6, LS5, GS3):

| Load | 1 word | pipelined | 1024 words |
| --- | ---: | ---: | ---: |
| idle | 5.1–7.1 ms | 1.07–1.13 ms | 40.9–43.1 ms |
| CPU loop reading and writing 64 words of GS0, or of LS6 | 4.6–5.3 ms | 1.05–1.22 ms | 37.7–41.2 ms |
| DMA copying 4096 words GS2 → GS3 continuously | 4.6–5.4 ms | 1.06–1.25 ms | 38.9–40.8 ms |
| CLA task looping over LS5 | 4.4–5.1 ms | 1.05–1.14 ms | 39.3–40.2 ms |
| 10 kHz timer interrupt, 50 % or 90 % of CPU time | 4.6–5.2 ms | 1.06–1.24 ms | 37.9–39.6 ms |
| DBGM set 50 % or 99 % of the time | 4.6–5.2 ms | 1.05–1.06 ms | 38.4–40.1 ms |

- **Effect on the CPU:** the longest main-loop iteration was the same
  within 2 timer ticks (20 ns) with and without continuous block reads,
  pipelined reads or pipelined writes, in every load case; the mean loop
  time did not change either. Debug access does not stall the CPU
  noticeably, except in legacy stop mode.
- **DBGM** does not block running accesses with the default settings
  (non-real-time mode).
- At 10 MHz SYSCLK the CPU loop over GS0 made no difference either.

## 5. Consistency and timing

### 5.1 Target-side duration of a block read

The firmware writes the timer into word 0 and word N−1 of a buffer every
loop (about 2 µs); a block read of N words sees the two stamps of the
moments the probe read those words. Running, n = 20:

| Words | Target window | Host round trip |
| ---: | ---: | ---: |
| 2 | 0.027 ms | 7.7 ms |
| 16 | 0.43 ms | 8.5 ms |
| 64 | 1.80 ms | 7.2 ms |
| 256 | 7.27 ms | 12.9 ms |
| 1024 | 29.16 ms | 39.9 ms |
| 2048 | 58.36 ms | 71.9 ms |
| 4096 | about 123 ms | 142 ms |

- Words are read in ascending address order, one at a time, **28.5 µs
  apart** (p05–p95 within 1 %). The low-level `memory.read` samples the
  same way (28.2 µs per word). `bitSize` 32 reads the same way: the two
  halves of a 32-bit value are 27 µs apart.
- At 10 MHz SYSCLK the spacing is 47 µs per word (48.2 ms for 1024).
- So a 1024-word read is sampled over 29 ms of its 40 ms round trip; the
  other ~10 ms is fixed overhead.

### 5.2 Spread within a set of requests

k pipelined `readOne` requests of the CPU timer, running, n = 20: the
samples land a median 1.01–1.17 ms apart (p05 0.96 ms, p95 up to 1.8 ms;
max 16 ms when a 500 ms spike falls inside). First to last: 1.0 ms for 2,
8.5 ms for 8, 32 ms for 32, 66 ms for 64. A set read as one block spans
28.5 µs per word instead.

### 5.3 Tearing

The firmware flips a `uint32_t` between 0x0000FFFF and 0x00010000 and a
`uint64_t` between 0x00000000FFFFFFFF and 0x0000000100000000 every loop.
Torn reads out of 500:

| Read | 32-bit | 64-bit |
| --- | ---: | ---: |
| `read(1, 32)` / `read(1, 64)` | 17 | 155 |
| `read(2, 16)` / `read(2, 32)` | 19 | 144 |
| `readOne(32)` / `readOne(64)` | 21 | 178 |
| `read(4, 16)` | | 150 |
| low-level `memory.read` "32" | 19 | |
| 64-word block covering it | 146 | |
| two `readOne(16)`, sequential | 237 | |
| two `readOne(16)`, pipelined | 239 | |

- Confirmed: no read is atomic while running. How often a 32-bit read
  tears depends on the firmware's timing against the 27 µs between the
  halves: 3–4 % here, 65 % on the fixture (131/200 earlier, with a
  different loop), 29 % inside a block on the same firmware. Separate
  reads tear about half the time.
- Only `UseLegacyStopMode`, which halts the CPU for each access, gave
  untorn values (0/200).

### 5.4 Write latency

The firmware sends the new value of its input word on the backchannel
UART in the loop that first sees it. The UART's own delivery jitter,
from bytes the firmware sends at exact timer intervals, is ±0.06 ms.
One write at a time, 20 ms apart, n = 200:

| | median | p05 | p95 | max |
| --- | ---: | ---: | ---: | ---: |
| write round trip | 6.45 ms | 4.83 | 10.5 | 38.9 |
| send → firmware sees it (upper bound) | 6.02 ms | 4.54 | 10.3 | 38.2 |
| firmware sees it → reply (lower bound) | 0.33 ms | 0.21 | 0.65 | 1.6 |

Both bounds include the UART path's fixed USB delay d, which is
unknown: the write lands 6.0 − d ms after sending and 0.33 + d ms before
its reply. For d of a millisecond or less, the access falls in the last
0.3–1.3 ms of a 6.5 ms round trip, so most of the fixed latency comes
before the target access.

### 5.5 Write order and read-after-write

- 200 pipelined writes of 1…200 to one word, at 1, 8, 64 and 200 in
  flight: the firmware saw all 200 values, in ascending order, every
  time. On the target they landed a median 1.04–1.26 ms apart (4.1 ms at
  1 in flight).
- 500 pipelined pairs of write, then read, of the same word: every read
  returned the value just written. The same with a read of the word the
  firmware copies the written one to each loop (a 2 µs loop against 1 ms
  between accesses).

## 6. Realistic workloads

Variables: 400 synthetic one- and two-word variables scattered over
LS0–GS3 (48 K words; the RAM images have too few real scalars), sets
drawn at random, or in 4 clusters of address-consecutive pool entries.
"blocks G" merges variables whose gap is at most G words and reads the
blocks concurrently. Running, n = 10 sets each, end-to-end ms:

| Set | sequential | concurrent | blocks 0 | blocks 16 | blocks 64 | blocks 256 |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| 1 random | 7.7 | 7.7 | 7.7 | 7.7 | 7.7 | 7.8 |
| 10 random | 79.1 | 16.9 | 17.0 | 16.7 | 16.7 | 16.7 |
| 50 random | 401 | 53.8 | 54.2 | 52.9 | 54.1 | 69.6 |
| 200 random | 941 | 223 | 216 | 196 | 215 | 558 |
| 48 in 4 clusters | 239 | 56.1 | 50.6 | 44.4 | 47.3 | 137 |
| 200 in 4 clusters | 953 | 233 | 215 | 193 | 211 | 561 |

The fixture gave similar figures (200 random: 914 sequential, 212
concurrent, 208 with blocks of gap 64; 50 random: 71 concurrent, 59 with
blocks). Every scalar of a dense struct or array:

| Set | sequential | concurrent | one block |
| --- | ---: | ---: | ---: |
| 512 × `uint32_t` array (1024 words) | 2460 | 557 | 38–40 |
| fixture `g_block`, 24 scalars in 42 words | 201 | 29.5 | 6.1 (9.1 as 4 gap-free blocks) |

- **Poll loop**, the same 20 random variables as fast as possible for
  10 s: sequential 90 ms per poll (10.6 Hz); concurrent 24.0 ms (39 Hz,
  p95 35 ms); blocks of gap 16: 23.8 ms; gap 256: 33.3 ms; two polls in
  flight: 20.6 ms (48.7 Hz, p95 21.9 ms).
- **Simulation tick**, read 10 then write 10, repeated: sequential
  89.6 ms (11 Hz); reads concurrent then writes concurrent 27.6 ms
  (35 Hz); all 20 concurrent 23.6 ms (41 Hz, p95 31.5 ms); next tick's
  reads queued with this tick's writes 23.6 ms (40 Hz).

Bounds for planning, from these: concurrency alone gives 4–5× over
sequential; for scattered variables the remaining gain from blocks is at
most about 12 %, and gaps far above the ~30-word break-even make it
worse; for dense structs and arrays one block is 5–14× faster than
concurrent per-variable reads.

## 7. Platform

1. **Linux and macOS:** not measured; no such machine was available.
2. **XDS110 firmware:** the probe still runs 3.0.0.28 (DSLite 21 asks for
   3.0.0.43). It was not updated.

## 8. Production-sized image

Sections 1–6 used two small RAM images. This repeats the cost, depth,
busy and workload measurements on a production application running from
flash, to see whether real firmware changes any of them.

### Setup

- **Firmware:** a production application (about 40 K words of code and
  constants from 0x8E000, part of it copied to RAM at start-up), using
  the CLA, programmed into flash with `memory.loadProgram` from its
  DWARF 4 build. `scripting.memory.verifyProgram` passed (1.3 s), and a
  word-by-word comparison of every loadable segment against flash found
  all 40293 words equal.
- **Symbols:** 206 RAM variables with 7952 distinct scalar addresses.
  One trace buffer accounts for 5000 of them, because the tool takes at
  most 5000 leaves per variable, so random sets are weighted towards it.
- **Start-up:** the image has no bootloader and 0x80000–0x8DFFF stays
  erased, so a reset does not start it. Every run reset the target,
  loaded the symbols, set the PC to the image's entry point with
  `target.restart` and ran it. The firmware then did its own start-up:
  its RAM copies of the CLA tables appeared, the stack and LS RAM
  changed from one second to the next, and it never halted by itself.
- **SYSCLK: 100 MHz.** The PLL registers give XTAL × 10 / 2, assuming
  the LaunchPad's 20 MHz crystal. CPU timer 2 runs at SYSCLK / 10000:
  reads 200 ms apart give 99.5–100.0 MHz, within the host timing error.
  Timers 0 and 1 run with a 16-bit period that wraps every 0.66 ms, too
  fast to sample through the probe.
- **Measurements:** running only, TCLK 14 MHz, the same tool and options
  as sections 1–6. Reads covered the firmware's RAM. Writes went only to
  unused GS RAM (0x12000), never to the firmware's variables.

### Results

**Cost** (sequential, linear fit over 256–4096 words; research image in
brackets):

| Request | Fixed | Per word |
| --- | ---: | ---: |
| `read`, `bitSize` 16 | 4.8 ms (5.3) | 31.5 µs (31.4) |
| `read`, `bitSize` 32 and null | 4.7–5.0 ms (5.1, 5.5) | 31.4–31.5 µs (31.3–31.5) |
| low-level `memory.read` "16" | 4.8 ms (5.5) | 32.5 µs (32.2) |
| `write`, `bitSize` 16 and 32 | 5.1 ms (5.7–6.0) | 58.4–58.5 µs (58.3–58.5) |

Sequential one-word reads, `readOne` and writes took 4.6–4.7 ms; 1024
words 37.0 ms to read and 65.1 ms to write; 4096 words 134 and 245 ms.
p95 below 128 words was 1.5–4× the median, as before.

**Pipelined** (8 in flight, ms per request):

| Words | read | read, research | write | write, research |
| ---: | ---: | ---: | ---: | ---: |
| 1 | 1.09 | 1.10 | 1.52 | 1.51 |
| 16 | 1.66 | 1.69 | 2.48 | 2.22 |
| 64 | 3.26 | 3.3 | 5.60 | 5.4 |
| 256 | 9.78 | 9.9 | 17.9 | 17.5 |
| 1024 | 35.4 | 35.5 | 64.1 | 64.1 |
| 4096 | 135.1 | 135.0 | 247.6 | 248.2 |

**Depth:** as before, one-word reads and `readOne` level off at 4 in
flight (1.10 ms per request; 4.8 ms at 1, 2.8–2.9 ms at 2). One-word
writes improve up to 128 in flight (4.2, 1.48, 1.18 and 1.12 ms at 1, 8,
32 and 128). 16-, 64-, 256- and 1024-word reads level off at 4 in flight
at 1.65, 3.27, 9.9 and 35.0 ms. Latency above that is queueing. There
were no errors and no reply out of order in about 263 000 requests.

**Sequential latency:** back-to-back one-word `readOne` 7.66 ms (p05
7.22, p95 10.1); with a 7 ms gap 6.0 ms. Both match section 1.6.

**Busy-style battery** (the battery of 4.4 against the running
application, at four addresses: LS RAM with active variables at 0x8100
and 0xA000, an idle trace buffer at 0xC000, unused GS RAM at 0x12000):

| Address | 1 word | pipelined | 1024 words |
| --- | ---: | ---: | ---: |
| 0x8100, 0xA000, 0xC000, 0x12000 | 5.6–7.2 ms | 1.09–1.10 ms | 41.5–42.2 ms |
| research image, idle (4.4) | 5.1–7.1 ms | 1.07–1.13 ms | 40.9–43.1 ms |

**Workloads** (real RAM scalars of the image, the same sets and
strategies as section 6, n = 10, end-to-end ms):

| Set | sequential | concurrent | blocks 0 | blocks 16 | blocks 64 | blocks 256 |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| 1 random | 8.7 | 7.8 | 8.1 | 7.6 | 7.5 | 7.5 |
| 10 random | 75.2 | 16.6 | 16.6 | 16.7 | 16.7 | 16.7 |
| 50 random | 386 | 57.1 | 58.0 | 52.5 | 61.8 | 127 |
| 200 random | 939 | 218 | 217 | 186 | 203 | 385 |
| 8 in 4 clusters | 36.0 | 11.8 | 7.9 | 7.7 | 7.8 | 7.9 |
| 48 in 4 clusters | 218 | 52.2 | 10.0 | 10.1 | 10.0 | 9.9 |
| 200 in 4 clusters | 1010 | 219 | 26.1 | 21.2 | 20.8 | 22.7 |
| largest struct, 563 scalars in 794 words | 2924 | 655 | 34.8 | 34.2 | 32.9 | 33.6 |

- **Clusters:** consecutive real variables sit next to each other in
  memory, so gap-0 blocks already merge each cluster: 48 scalars in 4
  clusters become 4 requests and 200 become 10. Blocks are then 5–10×
  faster than concurrent reads. With the synthetic pool of section 6
  they gained 10–20 %.
- **Random sets:** as before. Blocks of gap 16 gain up to 15 % (200
  random: 155 requests instead of 200); gap 256 is 2.2× slower for 50 and
  1.8× slower for 200.
- **Struct:** one block is about 20× faster than concurrent per-scalar
  reads (5–14× in section 6).
- **Poll loop** (20 random scalars, 10 s): sequential 110 ms (8.6 Hz);
  concurrent 26.6 ms (34.5 Hz, p95 40.3 ms); blocks of gap 16 29.7 ms;
  gap 256 39.6 ms; two polls in flight 23.1 ms (40 Hz, p95 35.4 ms).
- **Simulation tick** (read 10 scalars, write 10 scratch words):
  sequential 107 ms (8.7 Hz); reads concurrent then writes concurrent
  39.9 ms; all 20 concurrent 25.1 ms (37 Hz, p95 38.4 ms); next tick's
  reads queued with this tick's writes 24.6 ms (38 Hz).
- **Time-based loops vary between runs:** another run gave 92, 24.5,
  24.6, 30.9 and 20.8 ms for the poll loop and 89, 27.5, 23.8 and 23.9 ms
  for the tick, matching section 6, with p05 within 5 % of this run. The
  medians of these 10 s loops move with host and DSLite activity; the
  fixed sets above did not.

### What changed

Per-request and per-word costs, depth, ordering, sequential latency and
the absence of any load effect are the same as on the RAM images,
within the spread (at the same 100 MHz SYSCLK and 14 MHz TCLK). The
difference is the layout of real variables: dense enough that sets
drawn from neighbouring variables collapse into a few blocks, which
synthetic scattered variables did not show.

## Open unknowns

- Probe unplugged mid-queue.
- 4-pin JTAG (board wired for 2-pin), Linux, macOS, newer probe firmware.
- Read side effects of peripherals other than SCI.
- Secured devices (DCSM zones locked).
- Why one-word reads leave a ~3 ms tail and writes do not, and what the
  500 ms background task in DSLite is.
