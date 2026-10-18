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
  that prints JSON for every command. A blocking `wait` for conditions comes
  with simulation.
- **One image per daemon.** The `.out` and `.ccxml` given to `start` are
  fixed for the daemon's life, so every name means the same variable and
  resolved locations never go stale. `restart` is soft: it reboots that
  same image. `start` is hard: it stops a running daemon and starts a new
  one, so a rebuilt image or another target means `start` again. Nothing
  halts, resumes or reloads the target in between.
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

- **One Rust binary:** a CLI that also runs as the daemon. `start` stops
  the running daemon, if there is one (waiting for it to exit), spawns a
  new daemon, prints each step it reports on stderr (flashing progress
  included), and waits for its last line: its status once the target is
  up, or why it failed. Only then does the daemon listen on localhost TCP,
  one JSON request and one JSON reply per connection. Like DSLite's own
  port, it is open to every local user. A daemon whose `start` went away
  keeps going, and while it starts or exits every command fails as `busy`.
- **One request at a time:** the daemon finishes each command before it
  takes the next, so a `get` never lands in the middle of a `restart`, and a
  `stop` waits for one. Every DSLite command has a time limit.
- **Hosts:** macOS, x64 Linux and x64 Windows, wherever CCS 20+ runs.
- **One daemon per user:** it owns the probe and the DSLite child process.
  It holds a lock file in `~/.cache/tiny-hil` (`%TEMP%\tiny-hil` on Windows,
  or `TINY_HIL_RUNTIME_DIR`), and writes its port and log beside it. The OS
  releases the lock when the daemon exits, so there is no stale lock.
- **Exits:** on `stop` (which a new `start` sends), after a failed
  `restart`, when DSLite runs past a time limit (it is then still busy,
  and runs commands in order) or goes away, and after 30 minutes without
  a request (configurable). It sets the target running on the way out if
  it is halted, as it does after a failed start once the core is
  connected, then disconnects the core: DSLite killed while connected can
  leave the probe failing the next connect (error -261) for seconds, or
  until the probe is reset.
- **DSLite is not bundled or redistributed.** `start --dslite`, or
  `TINY_HIL_DSLITE` behind it, names the executable; nothing is searched.
  Installs can be anywhere, `PATH` can hold an older DSLite without the
  scripting API (UniFlash's), and a toolchain manager such as mise can set
  the variable. Startup checks `scripting.versionInfo`.
- **Start sequence (`start`):**
  1. Parse the `.out` and check `run_to` and the defaults against it,
     before a running daemon is stopped or a new one spawned, so a bad
     image fails the same way whether or not one is running. Then stop a
     running daemon, spawn DSLite, configure from the `.ccxml`, connect.
  2. Flash the image, every time.
  3. The restart loop, which `restart` repeats on its own: reset, then
     restart, so DSLite runs to `main` (`AutoRunToLabelOnRestart`, on by
     default) and replies only once the core halts there. C startup has
     run, so `.bss` zeroing and `.data` initialisation cannot overwrite
     what is written next. Firmware that initialises its variables in
     `main` would overwrite them too, so `run_to` names another function
     to halt at (DSLite's `AutoRunToLabelName`), one called after the
     firmware's own initialisation; `start` checks that the image has it.
     This step has a timeout (`boot_timeout`): firmware that never reaches
     it (a reset loop, a failed boot check) would never reply. Then write
     the configured defaults, and run.
- **Connecting resets the target.** The device's GEL script initialises
  RAM and resets the CPU on connect (stop mode), so `start` cannot attach
  to firmware already running; it flashes and boots it anyway.
- **Halts:** the firmware can halt by itself (a breakpoint, or a reset that
  ends in the boot ROM without a bootloader). After each `get` and `set`
  the daemon asks DSLite whether the core is halted (answered from its own
  state, under 2 ms). An idle DSLite can take seconds to notice a halt, but
  the access just made shows it, and commands run in order. A halted core
  fails the command as `halted`, as its values are stale; `restart` brings
  it back.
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
  accesses arriving together share requests without any added wait. Each
  value of a `set` is its own access, so values share requests but succeed
  or fail on their own. A `set` submits its values by address, so its
  requests go out in increasing address order.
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

## CLI

```
tiny-hil [--config FILE] <command>
  start [--program FILE] [--ccxml FILE] [--dslite FILE]
                                          stop a running daemon, flash, restart
  stop                                    stop the daemon; the target runs on
  restart                                 reset, run to run_to, defaults, run
  status                                  config and daemon state
  get PATH... | get '["a", "b"]'          values by C path, in request order
  set '{"path": value, ...}'              write values, checked all or none
```

- **JSON in and out.** Every command prints one JSON document on stdout,
  errors included (`{"error": {"kind", "message", "errors"}}`). `get` returns
  an object of path to value in the order asked, with structs and arrays
  expanded into their scalar members; `set` takes the same shape. Enums read
  and write by enumerator name, floats JSON cannot hold read as `"NaN"` or
  `"inf"`, and a string can carry a number as `"0x8000"`.
- **`set` is best effort.** Every value is checked against its path and C
  type first, and nothing is written unless all fit. Writes cannot be
  undone while the target runs, so once writing starts each value is
  written on its own; a failure lists the paths it wrote in `written` and
  the others in `errors`. A value split across two requests (only in a
  `set` of more than 256 adjacent words) can land partly, and is reported
  as not written.
- **`set` writes in increasing address order**, whatever order the object
  lists its values in: the firmware's memory layout sets the order, not the
  JSON. Firmware that guards data with a counter or ready flag (fill a
  buffer, then bump a revision) should place the counter after the data,
  at a higher address, and set both in one `set`. Writing in JSON order
  instead would split requests that adjacent values now share. The
  exception is a bitfield sharing its word with other fields: the word is
  read and merged first, so it can be written after higher addresses.
- **Exit codes:** 0 done, 1 a request that cannot be right (usage, config,
  unknown path, value out of range, no daemon), 2 the target or daemon
  failed. Kind `halted` means the target halted by itself (see
  Halts): the values read are stale, and `restart` brings it back. Kind
  `lost` means DSLite stopped answering or went away and the daemon has
  exited; `start` again. Kind `busy` means the daemon is starting or
  exiting; try again.
- **Reserved:** `tiny-hil skill`, for an agent guide later.

```toml
# tiny-hil.toml, found in the working directory or a parent.
# Paths are relative to this file.
[target]
program = "build/debug/app.out"
ccxml = "targetConfigs/F280049C.ccxml"
# core = "Texas Instruments XDS110 USB Debug Probe_0/C28xx_CPU1"
# run_to = "main"       # the function a restart halts at to write the defaults
# boot_timeout = "5s"

[daemon]
# idle_timeout = "30m"

[defaults]
# Written after every boot, before the target runs. The same shape as `set`.
"g_mode" = "RUN"
"g_block.cal[2].gain" = 1.5
```

## Modules

| Module | Role |
| --- | --- |
| `dslite` | Spawn and supervise DSLite; pipelined websocket protocol; typed core commands. |
| `symbols` | ELF and DWARF (via `object` and `gimli`) to variables, paths, layouts; value encode and decode with range checks. |
| `plan` | Batches of reads and writes to DSLite requests: coalescing, gap read-through, block caps, merging writes. |
| `scheduler` | The request queue: priorities, work in flight, ordering, read-modify-write. |
| `config` | `tiny-hil.toml`: target, program, defaults, timeouts. |
| `signals` | Variables by path as JSON over the scheduler. |
| `session` | The start sequence, flashing and restart. |
| `daemon` | Lock, localhost TCP server, idle timeout; the CLI's client. |
| `cli` | Commands and JSON output. |
| `error` | Error kinds, exit codes and their JSON form. |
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
3. **Session, daemon and CLI:** `start`, `stop`, `restart`, `status`, `get`
   and `set` (this alpha).
4. **Simulation** from `tiny-hil.toml`, with `wait`.
5. **Docs and recipes** for agents, shaped by real use.

Open points live in [TODO.md](../TODO.md).

## Licensing and naming

- **Own code:** MIT. No TI code, `.ccxml` files or device XMLs are copied or
  redistributed; users bring their own CCS 20+ install.
- **Protocol:** implemented from scratch based on TI's shipped client sources.
  DSLite binaries are not decompiled.
- **Naming:** neutral, avoiding TI marks such as "TI", "XDS" and "LaunchPad".
  The README states that the project is not affiliated with Texas Instruments.
