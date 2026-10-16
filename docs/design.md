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

F280049C LaunchPad (on-board XDS110, 2-pin cJTAG), Windows. Measured with a
raw websocket client and production-sized firmware, then rechecked with the
Rust client (a since-removed benchmark example) on the RAM-loaded fixture. The Rust and Go
clients measured the same on the same image; the 1024-word read took 64 ms
there, against 41 ms with the production image. These are early spot
checks: [access-findings.md](access-findings.md) has the full
measurements (the 64 against 41 ms came from the target's SYSCLK).

| Operation | Halted | Running |
| --- | --- | --- |
| Single read, sequential | 1.4–1.6 ms | 8–9 ms |
| Single read, 50 pipelined | 1.0–1.3 ms/op | 1.1–1.5 ms/op |
| Single write, 50 pipelined | – | 1.2–1.6 ms/op |
| Block read, 1024 × 16-bit (5.5 → 14 MHz TCLK) | 52 → 34 ms | 60 → 41 ms |
| 3.6 k-word RAM snapshot | – | 120 ms |
| Spawn + configure + connect | ~2.5 s | |
| Flash erase/program (~60 k words) | ~13 s | |

- **Bottleneck:** the probe, a full-speed USB device behind 2-pin cJTAG. The
  host language does not matter.
- **Pipelining:** running-target accesses have ~8 ms latency but ~1.3 ms
  throughput. The client pipelines concurrent requests. Coalescing nearby
  reads into blocks is the query planner's job, not yet built; see
  [access-findings.md](access-findings.md).
- **Running access** does not halt the CPU (`UseLegacyStopMode=0`).
- **Tearing:** 32-bit values tear while the firmware updates them, even when
  read with `bitSize` 32. With the fixture flipping a `uint32_t` between
  0x0000FFFF and 0x00010000 in a tight loop, 131–155 of 200 32-bit reads
  were torn, against 90–103 of 200 for two separate 16-bit reads. Each word
  is fetched separately, many CPU cycles apart.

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

## Modules

| Module | Role |
| --- | --- |
| `dslite` | Spawn and supervise DSLite; pipelined websocket protocol; typed core commands. |
| `symbols` | ELF and DWARF (via `object` and `gimli`) to variables, paths, layouts; value encode and decode with range checks. |
| `config` | `tiny-hil.toml`: target, program, defaults, timeout, simulation. |
| `session` | The start sequence, flashing, and the request scheduler. |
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
2. **Access research** on hardware ([access-research.md](access-research.md)):
   cost, concurrency and consistency of probe access, before anything that
   plans or schedules accesses is designed. Measured in
   [access-findings.md](access-findings.md); the production-sized image is
   still open.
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
