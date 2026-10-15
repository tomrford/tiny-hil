# tiny-hil: design notes

Agent-driven processor-in-the-loop testing for TI MCUs. Real firmware runs on a
real LaunchPad; the debugger is the I/O channel. A build variant of the firmware
reads its inputs from RAM instead of peripheral registers, and the tool writes
those inputs and reads outputs over JTAG while the target runs. An agent (or a
human) builds, flashes, then drives and observes behaviour through a CLI.

## Why not host simulation

Compiling C2000 firmware for the host means faking registers, porting
intrinsics and CLA code, and ignoring the 16-bit `char`. The fakes drift from
the real firmware. On target, the compiler, CLA, interrupts and timing are all
real, and only the input path is swapped.

## What DSLite is

CCS 20+ ships a debug server, `DSLite`, under `ccs/ccs_base/DebugServer/bin`.
TI's Python and JavaScript scripting packages are thin clients of it, and the
node "CloudAgent" only launches it.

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
  `scripting.breakpoints.*`.
- **Inputs and versions:** it needs only a `.ccxml` and an ELF/COFF `.out`.
  The project's CCS version and build system don't matter. The `scripting.*`
  API exists only in CCS 20+: UniFlash 7.1's DSLite lacks it.
- **Relocatable:** a copy of `DebugServer` (minus the bundled Python),
  `emulation` (minus `analysis`), `common` and the device-family folder
  (`c2000`) runs from anywhere. That is 359 MB for C2000 over XDS110. It
  resolves its drivers relative to itself.

## Measurements

F280049C LaunchPad (on-board XDS110, 2-pin cJTAG), production-sized firmware,
Windows. Measured with a raw websocket client, without node or TI's packages.

| Operation | Halted | Running |
| --- | --- | --- |
| Single read, sequential | 1.5 ms | 8–9 ms |
| Single read, 50 pipelined | 1.3 ms/op | 1.2–1.5 ms/op |
| Single write, 50 pipelined | – | 1.3–1.6 ms/op |
| Block read, 1024 × 16-bit (5.5 → 14 MHz TCLK) | 52 → 34 ms | 60 → 41 ms |
| 3.6 k-word RAM snapshot | – | 120 ms |
| Halt + snapshot + run (coherent) | 150 ms | – |
| Spawn + configure + connect | ~2.5 s | |
| Flash erase/program (~60 k words) | ~13 s | |

- **Bottleneck:** the probe, a full-speed USB device behind 2-pin cJTAG. The
  host language does not matter.
- **Pipelining:** running-target accesses have ~8 ms latency but ~1.3 ms
  throughput. The client must pipeline concurrent requests and coalesce
  nearby reads into blocks.
- **Running access:** it does not halt the CPU (`UseLegacyStopMode=0`). A
  coherent multi-signal snapshot needs a halt, which also stops interrupts
  unless real-time mode is used (untested).

## Shape of the tool

- **One Go binary:** a CLI that also runs as the daemon, in the style of
  agent-browser and agent-sim. The CLI auto-starts the daemon and talks to it
  over a Unix socket (macOS/Linux) or a named pipe (Windows). Output can be
  `--json`.
- **One daemon per machine:** it owns the probe and the DSLite child process.
  A lockfile holds the PID, and a stale lock is cleaned up.
- **DSLite is not bundled or redistributed.** It is found by flag, then
  environment variable, then config file, then a default CCS 20+ install path.
  Startup checks `scripting.versionInfo`. Organisations can pin a relocated
  DSLite bundle with their own package manager.
- **Daemon start sequence:**
  1. Spawn DSLite, configure from the `.ccxml`, connect, load symbols.
  2. Flash only if a cheap fingerprint (version/CRC symbol or a few words) differs from the `.out`, or if forced.
  3. Reset, then run to `main` (or a later init-complete symbol) on a breakpoint.
  4. Write initial values.
  5. Run.

  Values must be written after the C runtime startup code, or `.cinit` and
  module init functions overwrite them.
- **Signals:** names resolve to address and type from the ELF's DWARF through
  the `symbols` package, using the real C names, with no alias or map file.
  Reads and writes are by address, batched, and decoded locally. C28x memory
  is addressed in 16-bit words; a `float` spans two words, low word first.
  See [symbols-findings.md](symbols-findings.md).
- **Communication plugins (later, optional):** CAN via
  `github.com/tomrford/gocan`, and serial. They share the daemon's clock and
  event log, so frames and memory samples correlate.

## Preparing a firmware project

1. **Symbols:** build with DWARF 3 (`--symdebug:dwarf
   --symdebug:dwarf_version=3` for TI cl2000). DWARF 4 type units are not
   supported.
2. **Target config:** provide a `.ccxml` for the LaunchPad probe. Raising TCLK
   (e.g. 14 MHz) helps throughput.
3. **LaunchPad build variant:**
   - Remap pins to the LaunchPad, e.g. CAN to the on-board transceiver.
   - Disable or satisfy bootloader and NVM checks (boot flags, app CRC).
   - Keep the linker layout.
4. **Injection hooks:**
   - Route the few hardware reads (ADC results, comparator status, boot
     flags, inter-processor links) through a `volatile` input struct when
     the variant is built.
   - Each input gets an override flag, so a value can come from the real
     peripheral or from the debugger.
   - Place the struct in RAM that every reading core can access (e.g. the
     CLA).
5. **Config (optional):** paths and the startup sequence (run-to symbol,
   initial values). Signals need no map: they are the firmware's own C names.

## Roadmap

1. **`dslite` Go client:** spawn and supervise, a pipelined websocket protocol,
   and typed core commands. Validate against the numbers above.
2. **Symbols (done):** `symbols` builds its own type model from DWARF 3 and
   matches DSLite on a production image. See
   [symbols-findings.md](symbols-findings.md).
3. **Daemon and CLI:** `up`, `flash`, `reset`, `run`, `halt`, `get`, `set`,
   `snapshot`, `trace` and `down`, with a request scheduler that coalesces
   and pipelines.
4. **Reference firmware variant:** one end-to-end scenario per project
   (inject inputs, assert on state).
5. **Communication plugins**, starting with CAN.
6. **Agent UX** (scripts, recipes, MCP), shaped by real use.

## Open questions

- Ordering guarantees for interleaved pipelined writes and reads.
- C28x real-time mode for snapshots that don't stop interrupts.
- XDS110 firmware: DSLite 21 asks for 3.0.0.43. What does that mean for
  older CCS installs on the same probe?
- Whether DSLite flavours on macOS and Linux behave identically (same
  launcher code suggests yes). ARM Linux hosts are likely unsupported.

## Licensing and naming

- **Own code:** MIT or Apache-2.0. No TI code, `.ccxml` files or device XMLs
  are copied or redistributed; users bring their own CCS 20+ install.
- **Protocol:** implemented from scratch based on TI's shipped client sources.
  DSLite binaries are not decompiled.
- **Naming:** neutral, avoiding TI marks such as "TI", "XDS" and "LaunchPad".
  The README states that the project is not affiliated with Texas Instruments.
