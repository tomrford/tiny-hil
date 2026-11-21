# tiny-hil: design

Why tiny-hil is built the way it is. What it does for a user is in the
[README](../README.md); how each part works is in its module docs (`//!`)
in `src/`; open points are in [TODO.md](../TODO.md).

Built first and only for C28x (F280049C over XDS110). Other TI families, and
other vendors, are reconsidered once the CLI and its workflow are proven.

## Why not host simulation

Compiling C2000 firmware for the host means faking registers, porting
intrinsics and CLA code, and ignoring the 16-bit `char`. The fakes drift from
the real firmware. On target, the compiler, CLA, interrupts and timing are all
real; only the inputs the user chooses to override change.

## Principles

- **Never halt the CPU at runtime.** All reads and writes happen while the
  target runs. The only halt is the one that follows loading or reset,
  while `start` or `restart` writes the defaults.
- **Any variable, by its C name.** Every variable with a fixed address can
  be read and written: globals, file statics and function statics, on the
  C28x and the CLA. CLA locals are not: they live in an overlaid
  scratchpad. No map file, aliases or declarations are required.
- **The firmware owns its debuggability.** Making overrides stick
  (compiling out register reads, adding enable flags for tasks, neutering
  fast control loops) is done in the user's debug build variant, not in
  tiny-hil. Firmware that writes the same variables as a test is a test
  setup error, not something tiny-hil guards against.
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

## Decisions

- **DSLite as the backend.** CCS 20+ ships a debug server, `DSLite`, that
  TI's Python and JavaScript scripting packages are thin clients of.
  tiny-hil talks to it directly over its websocket. It needs only a
  `.ccxml` and an ELF `.out`, so the project's CCS version and build system
  don't matter; UniFlash 7.1's DSLite lacks the `scripting.*` API. A copy
  of `DebugServer` (minus the bundled Python), `emulation` (minus
  `analysis`), `common` and `c2000` runs from anywhere, 359 MB for C2000
  over XDS110, but DSLite is not bundled or redistributed.
- **Symbols from DWARF, raw memory access.** DSLite's expression evaluator
  never answers for floats and cannot reach function statics
  ([symbols-findings.md](symbols-findings.md)), so tiny-hil resolves names
  from the image's DWARF and reads and writes memory by address. It uses
  neither the evaluator nor breakpoints.
- **DSLite is named, never searched for.** `start --dslite` or
  `TINY_HIL_DSLITE` names the executable. Installs can be anywhere, `PATH`
  can hold an older DSLite without the scripting API, and a toolchain
  manager such as mise can set the variable.
- **A daemon owns the probe.** One per user, holding DSLite, the connected
  core and the parsed image, so commands return in milliseconds instead of
  paying about 2.5 s to spawn, configure and connect. Read and write
  commands run concurrently through the scheduler, while `restart` and
  `stop` take exclusive access so a `get` never lands in the middle of a
  `restart`. Every
  DSLite command has a time limit; past it DSLite is still busy and runs
  commands in order, so the daemon exits rather than queue behind it.
- **Always flash.** Connecting runs the device's GEL script, which resets
  the CPU, so `start` cannot attach to firmware already running. It
  flashes every time, with no fingerprint to decide whether it must.
- **Defaults after C startup.** DSLite's restart runs to `main` and replies
  once halted there, so `.bss` zeroing and `.data` initialisation cannot
  overwrite the defaults. Firmware that initialises in `main` overwrote
  them on hardware; `run_to` halts at a later function instead.
- **Disconnect before exiting.** DSLite killed while connected left the
  probe failing the next connect (error -261) for seconds, or until it was
  reset.
- **Best-effort writes.** Nothing can be undone while the target runs, so
  there are no transactions: everything is validated first, then each
  value is written on its own and the result says which landed. Values go
  out in address order rather than JSON order, which lets adjacent ones
  share a request (the README gives the bitfield exception).
- **Tearing is bounded, not prevented.** The probe reads words one at a
  time, about 28.5 µs apart. Retrying until two reads agree would fail for
  values updated at kHz rates, and cannot tell a torn value from a real
  one. The odds are at most about the update rate × 28 µs per word
  boundary (under 3 % at 1 kHz), and a torn `float` keeps the high word of
  one real sample, so it is within about 1 % of it. Integers that carry
  across a 16-bit boundary are the bad case.

## Access planning

DSLite runs requests strictly one at a time, without overlap or priority,
and a request costs about 1.05 ms of probe time plus about 34 µs per word
([access-findings.md](access-findings.md)). What a batch costs is mostly how
many requests it takes, so the daemon plans every batch and keeps its own
queue instead of handing requests straight to DSLite:

- The **planner** merges reads into blocks, reading through gaps of up to
  about 30 words where that is cheaper than another request and the gap
  lies in memory the image allocated, so unmapped words and unrelated
  registers are never touched (an unmapped word fails a whole read).
- The **scheduler** keeps only enough work in DSLite to keep the probe busy
  and holds the rest by priority, so an urgent `get` waits only for the
  work already sent, not for bulk traffic still queued, and accesses
  arriving together share requests.

The serial CLI barely needs this; simulation will, and its traffic and the
CLI's are meant to be planned together. Layout is still the biggest lever,
and it is the firmware's: variables next to each other cost one request.

## Simulation

Slow, pseudo-real-time host-side models declared in `tiny-hil.toml`. Each
tick reads the firmware's outputs, steps the model and writes its inputs.
Over the probe this runs at tens to a couple of hundred hertz with jitter:
enough to close slow loops for testing software logic, never a substitute
for an accurate plant. Faster or more accurate plants belong on the target.
Options are in [simulation-options.md](simulation-options.md).

`[sim]` names one model and binds its variables to C paths: inputs read
before each tick, outputs written after it. `start` checks the table
against the image whatever runs the model, so a bad binding fails before
the probe is touched, and model names are valid in both C and Rhai.
Outputs cannot be `const`, since every write to flash would fail, or share
a bit with another output, since two writers of one bit undo each other on
every tick.

The first model is a Rhai script run top to bottom each tick against one
persistent scope, rather than a `step(dt)` function: Rhai functions cannot
see the variables around them, so a function model would need its state
passed in and out by hand. With a scope, every model value has a name
tiny-hil knows before the script runs, which is what lets strict variables
catch typos at compile time and lets `get` and `set` address any of them as
`sim::name`. A tick's `let`s behave like C stack locals. Values agents want
to see or drive from outside go in `[sim.vars]`.

Model values share `get`, `set` and `[defaults]` with C values rather than
having their own commands, so a test drives the plant and the firmware the
same way, in one request. A `sim::` value can be set to anything, as a C
value can: the model belongs to the user.

`restart` re-reads the script, because plants are edited far more often
than the firmware, and a reflash costs about 13 s. Before the target runs,
the model steps once with `dt = 0` and its outputs are written, so the
firmware never boots on a zeroed sensor and latches a fault that the test
did not ask for. A restart waits for the tick in progress, writes
included, so no tick overlaps the reset.

A halted target pauses the model, and an error stops it, rather than the
daemon: the firmware is still worth reading. A stopped model fails `sim::`
reads so an agent never mistakes values that stopped moving for a plant
at rest. Simulation ticks are outranked only by interactive `get` and
`set`: a `wait` poll that lands late changes nothing, while a late tick
distorts the plant. Ticks do not keep the daemon alive, so a forgotten
simulation still lets go of the probe after the idle timeout.

## Licensing and naming

- **Own code:** MIT. No TI code, `.ccxml` files or device XMLs are copied or
  redistributed; users bring their own CCS 20+ install.
- **Protocol:** implemented from scratch based on TI's shipped client sources.
  DSLite binaries are not decompiled.
- **Naming:** neutral, avoiding TI marks such as "TI", "XDS" and "LaunchPad".
  The README states that the project is not affiliated with Texas Instruments.
