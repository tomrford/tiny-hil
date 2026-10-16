# tiny-hil: design

Agent-driven processor-in-the-loop testing for TI C2000 MCUs. Real firmware
runs on a real development board, and the on-board debug probe is the I/O
channel. One CLI boots the target, then reads and writes the firmware's own C
variables over JTAG while it runs. An agent (or a human) builds a debug variant
of the firmware, starts tiny-hil, and drives and observes it from scripts.

Built first and only for C28x (F280049C over XDS110). Other TI families, and
other vendors, are reconsidered once the CLI and its workflow are proven.

## Why not host simulation

Compiling C2000 firmware for the host means faking registers, porting
intrinsics and CLA code, and ignoring the 16-bit `char`. The fakes drift from
the real firmware. On target, the compiler, CLA, interrupts and timing are all
real; only the inputs the user chooses to override change.

## Principles

- **Never halt the CPU at runtime.** All reads and writes happen while the
  target runs. The only halt is the one that follows loading or reset.
- **Any variable, by its C name.** Every variable with a fixed address can
  be read and written: globals, file statics and function statics, on the
  C28x and the CLA. CLA locals are not: they live in an overlaid scratchpad.
  No map file, aliases or declarations are required.
- **The firmware owns its debuggability.** If the firmware overwrites a value
  every cycle, a write from tiny-hil lasts until the next cycle. Making
  overrides stick (compiling out register reads, adding enable flags for
  tasks, neutering fast control loops) is done in the user's debug build
  variant, not in tiny-hil. tiny-hil documents exactly what it writes and
  when; firmware that writes the same variables is a test setup error, not
  something tiny-hil guards against.
- **Scripts are shell scripts.** Tests are bash or PowerShell against a CLI
  with `--json` output, plus a blocking `wait` for conditions.
- **One image per daemon.** The `.out` and `.ccxml` given to `up` are fixed
  until `down`, so every name means the same variable for the daemon's
  lifetime and resolved locations never go stale. `flash` reprograms that
  same image; a rebuilt image or another target means `down`, then `up`.
- **Self-contained per project.** Everything is configured by an optional
  `tiny-hil.toml` in the project. There is no user-level config.

## What DSLite is

CCS 20+ ships a debug server, `DSLite`, under `ccs/ccs_base/DebugServer/bin`.
TI's Python and JavaScript scripting packages are thin clients of it.

- Run with no arguments, `DSLite` prints `{"port":N}` on stdout and serves
  JSON over a websocket at `ws://127.0.0.1:N`.
- Request: `{"id":n,"command":"a.b","data":[args]}`. Reply:
  `{"response":n,"data":...}` or `{"error":n,"data":{"message":...}}`.
  Unsolicited messages arrive as `{"event":name,"data":...}`. Integers above
  2^53 arrive as `"!bi:<decimal>"` strings.
- `listCommands` enumerates commands. `scripting.configure(ccxml)` lists
  cores, and `createSubModule(core)` returns `{port, subProtocol}` for a
  per-core connection. Per-core commands include
  `scripting.target.{connect,reset,restart,run,halt,isHalted}`,
  `scripting.memory.{loadProgram,read,readOne,write}`,
  `scripting.symbols.{load,getAddress}`, `scripting.expressions.evaluate` and
  `scripting.breakpoints.*`. tiny-hil uses neither breakpoints nor the
  evaluator.
- **Inputs and versions:** it needs only a `.ccxml` and an ELF `.out`. The
  project's CCS version and build system don't matter. The `scripting.*` API
  exists only in CCS 20+: UniFlash 7.1's DSLite lacks it.
- **Relocatable:** a copy of `DebugServer` (minus the bundled Python),
  `emulation` (minus `analysis`), `common` and the device-family folder
  (`c2000`) runs from anywhere. That is 359 MB for C2000 over XDS110. It
  resolves its drivers relative to itself.
- **Not used at runtime:** the expression evaluator. It never answers for
  floats and cannot reach function statics (see
  [symbols-findings.md](symbols-findings.md)). tiny-hil resolves names from
  DWARF and reads and writes raw memory.

## Measurements

F280049C LaunchPad (on-board XDS110, 2-pin cJTAG, TCLK 14 MHz, SYSCLK
100 MHz), Windows, DSLite 21.0. The full measurements, on small RAM images
and on production firmware running from flash (which behaved the same), are
in [access-findings.md](access-findings.md). What shapes the design:

- **Cost:** a request costs about 1.05 ms of probe time plus about 34 µs per
  word read (61 µs written, ~88 µs read from flash). Reading through a gap
  of up to about 30 words is cheaper than a second request.
- **One at a time:** DSLite runs requests strictly in order, without
  overlap or priority. Single requests take 4.4–7.7 ms end to end; with 4
  reads (or 16–32 writes) in flight the probe is never idle, and deeper
  queues only add waiting. A request waits for everything queued before it.
- **Order is kept:** replies and target accesses follow request order, so a
  read queued after a write sees the written value.
- **Nothing is atomic while running.** The probe reads words one at a time,
  about 28.5 µs apart, even within a 32-bit or block read, so multi-word
  values can tear. Separate requests sample about 1 ms apart.
- **No load effect:** CPU, DMA, CLA and interrupt load did not change access
  cost, and debug access did not measurably slow the firmware. Running
  access does not halt the CPU (`UseLegacyStopMode=0`).
- **Jitter** comes from DSLite: about every 500 ms one request takes 15 ms
  longer.
- **Memory map:** a `scripting.memory.read` touching an unmapped word fails
  as a whole.
- **Start-up:** spawn, configure and connect take about 2.5 s; programming
  about 60 k words of flash about 13 s.

## Shape of the tool

- **One Rust binary:** a CLI that also runs as the daemon. The CLI starts the
  daemon on demand and talks to it over a Unix socket (macOS/Linux) or a
  named pipe (Windows). Every command can print `--json`.
- **Hosts:** macOS, x64 Linux and x64 Windows, wherever CCS 20+ runs.
- **One daemon per machine:** it owns the probe and the DSLite child process.
  A global lockfile holds its PID; a stale lock is cleaned up.
- **Idle timeout:** the daemon exits after 10 minutes without a request
  (configurable). The target is left running.
- **DSLite is not bundled or redistributed.** It is found from
  `tiny-hil.toml`, then an environment variable, then the newest default
  CCS 20+ install. Startup checks `scripting.versionInfo`.
- **Start sequence (`up`):**
  1. Spawn DSLite, configure from the `.ccxml`, connect, parse the `.out`.
  2. Flash if the image differs from the target, or if forced; otherwise
     restart. Either way DSLite then runs to `main`
     (`AutoRunToLabelOnRestart`, on by default, label `AutoRunToLabelName`)
     and replies only once the core halts there. C startup has run, so
     `.bss` zeroing and `.data` initialisation cannot overwrite what is
     written next. This step has a timeout: firmware that never reaches
     `main` (a reset loop, a failed boot check) would never reply.
  3. Write the configured defaults.
  4. Run.
- **Signals:** names resolve to address and type from the executable's DWARF,
  using the real C names. Reads and writes are by address, coalesced,
  pipelined and decoded locally. Values are range-checked against their C
  type before they are written; enums read and write by enumerator name or
  number. C28x memory is addressed in 16-bit words; a `float` spans two
  words, low word first.
- **Writes:** a whole value is one write, with no read. A bitfield shares
  its words with other fields, so it is read, merged and written back; a
  firmware write to those words in between is lost.
- **Simulation:** slow, pseudo-real-time host-side models declared in
  `tiny-hil.toml`. Each tick reads outputs, steps the model and writes inputs.
  Over the probe this runs at tens to a couple of hundred hertz with jitter:
  enough to close slow loops for testing software logic, never a substitute
  for an accurate plant. Faster or more accurate plants belong on the target.

## Access planning

The probe does one thing at a time, and what a batch costs is mostly how
many requests it takes. The daemon therefore plans every batch of accesses
and keeps its own queue instead of handing requests straight to DSLite.

- **Planner** (`plan`): a pure function from the values to read or write to
  the requests that do it.
  - Reads are sorted by address and merged into blocks. A gap between two
    reads is read through when that costs less than another request
    (about 30 words), but only where the gap lies inside memory the image
    itself allocated, so unmapped words and unrelated registers are never
    touched. Each gap is decided on its own, which is already the cheapest
    plan.
  - Blocks are capped in length (256 words, about 10 ms), so a large read
    cannot hold up urgent requests for long.
  - Writes are merged word by word, so bitfields sharing a word become one
    write, then into contiguous runs, never across gaps.
- **Scheduler** (`scheduler`): keeps about 5 ms of estimated probe work in
  DSLite (at least two requests, so the probe never waits between long
  ones) and holds the rest itself, by priority: interactive `get` and
  `set` first, then `wait` conditions, then simulation ticks, then bulk
  reads. Whenever there is room, every waiting access of the top priority
  is planned together and the request serving the oldest is sent, so
  accesses from different clients share requests without any added wait.
  - Accesses are split into parts (long reads into capped pieces, writes
    into words), so one access can span several requests and one request
    can serve several accesses. A failed request fails only the accesses
    it served.
  - An access overlapping an earlier waiting one, where either writes,
    waits until that one is sent, and lends it its priority so an urgent
    access never waits on a slow class. DSLite keeps send order, so a read
    after a write sees the written value. DSLite calls are sent when made,
    so send order is the scheduler's order.
  - A word only partly written (a bitfield) is read, merged and written
    back; later accesses to it wait for the write-back.
  - An access is never served by a request sent before it arrived: a value
    is always sampled after it was asked for.
  - Against a fake probe charging the measured costs, 100 scattered
    one-word reads take the 113 ms floor of back-to-back requests, 40 reads
    arriving 0.2 ms apart share 8 requests, and an urgent read behind a
    4096-word bulk read waits 14 ms instead of 150.
- **Tearing** is best effort. Each value is read once. A multi-word value
  can tear if the firmware updates it in the ~28 µs between its words;
  retrying until two reads agree would fail for values updated at kHz
  rates, and agreement cannot tell a torn value from a real one anyway.
  The odds are bounded instead: at most about the update rate × 28 µs per
  word boundary (under 3 % at 1 kHz), and a torn `float` keeps the high
  word (sign, exponent, top of the mantissa) of one real sample, so it is
  within about 1 % of it. Integers that carry across a 16-bit boundary are
  the bad case. Firmware that needs consistent multi-word values provides
  them in its debug build, for example with a sequence counter.
- **Layout is the biggest lever, and it is the firmware's.** Variables
  next to each other in memory cost one request: grouping the signals a
  test drives into one or two structs turns a tick of scattered reads and
  writes into one block read and one block write.

## Modules

| Module | Role |
| --- | --- |
| `dslite` | Spawn and supervise DSLite; pipelined websocket protocol; typed core commands. |
| `symbols` | ELF and DWARF (via `object` and `gimli`) to variables, paths, layouts; value encode and decode with range checks. |
| `plan` | Batches of reads and writes to DSLite requests: coalescing, gap read-through, block caps, merging writes. |
| `scheduler` | The request queue: priorities, work in flight, ordering, read-modify-write. |
| `config` | `tiny-hil.toml`: target, program, defaults, timeout, simulation. |
| `session` | The start sequence and flashing. |
| `daemon` | Lockfile, IPC server, idle timeout. |
| `cli` | Commands and output formatting. |
| `sim` | The simulation model and its tick loop. |

## Preparing a firmware project

1. **Symbols:** build with DWARF 4 (`--symdebug:dwarf
   --symdebug:dwarf_version=4` for TI cl2000).
2. **Target config:** provide a `.ccxml` for the board's probe. Raising TCLK
   (e.g. 14 MHz) helps throughput.
3. **Debug build variant** (for example a CMake target):
   - Remap pins to the board, e.g. CAN to the on-board transceiver.
   - Disable or satisfy bootloader and NVM checks.
   - Compile out the peripheral reads and writes that would overwrite
     injected values, and add enable flags for tasks as needed.
4. **`tiny-hil.toml` (optional):** paths, defaults and simulation.

## Roadmap

1. **Rust port** of `dslite` and `symbols` (done): it matched the Go
   prototype's layout on the fixtures and a production image, and DSLite on
   hardware, before the prototype was removed.
2. **Access research** on hardware (done): cost, concurrency and consistency
   of probe access, on small RAM images and production firmware, in
   [access-findings.md](access-findings.md).
3. **Session, daemon and CLI:** `up`, `down`, `status`, `get`, `set`, `flash`,
   `reset` and `wait`, with `--json`.
4. **Simulation** from `tiny-hil.toml`.
5. **Docs and recipes** for agents, shaped by real use.

Open points live in [TODO.md](../TODO.md).

## Licensing and naming

- **Own code:** MIT. No TI code, `.ccxml` files or device XMLs are copied or
  redistributed; users bring their own CCS 20+ install.
- **Protocol:** implemented from scratch based on TI's shipped client sources.
  DSLite binaries are not decompiled.
- **Naming:** neutral, avoiding TI marks such as "TI", "XDS" and "LaunchPad".
  The README states that the project is not affiliated with Texas Instruments.
