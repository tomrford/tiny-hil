# tiny-hil

Agent-driven processor-in-the-loop testing for TI C2000 MCUs. Real firmware
runs on a real development board, and the on-board debug probe is the I/O
channel. A CLI boots the target, then reads and writes the firmware's own C
variables over JTAG while it runs.

Status: alpha. The CLI and daemon have run on Windows with an F280049C
and on macOS (Apple silicon) with an F2800137. The
[macOS bench test](https://github.com/tomrford/tiny-hil/issues/3#issuecomment-7892397662)
also ran `[sim]` against firmware in RAM. Linux still needs a bench test.
Why it is built this way is in [docs/design.md](docs/design.md), and
probe measurements are in
[docs/access-findings.md](docs/access-findings.md).

## Requirements

- A Code Composer Studio 20 or later install, which provides `DSLite`,
  passed to `start` as `--dslite` or set in `TINY_HIL_DSLITE`
  (`<install>/ccs/ccs_base/DebugServer/bin/DSLite`). The CCS version used
  to build your firmware does not matter. Only the `.out` and a `.ccxml`
  target configuration are needed.
- Firmware built with `--symdebug:dwarf --symdebug:dwarf_version=4`.
- The debug probe's USB drivers, installed by CCS.

## Install

There are no prebuilt binaries yet. From a clone, with Rust 1.99 or later:

```sh
cargo install --path .
```

This puts `tiny-hil` in Cargo's bin folder (`~/.cargo/bin`), which rustup
adds to `PATH`.

## Usage

```sh
tiny-hil start                       # (re)flash, reset, run to main, defaults, run
tiny-hil get g_count g_block.cal     # {"g_count": 7, "g_block.cal[0].gain": 1.5, ...}
tiny-hil set '{"g_mode": "RUN", "g_gain": 1.5}'
tiny-hil restart                     # reboot the same image and rewrite defaults
tiny-hil stop
```

```
tiny-hil [--config FILE] <command>
  start [--program FILE] [--ccxml FILE] [--dslite FILE]
                                          stop a running daemon, flash, restart
  stop                                    stop the daemon; the target runs on
  restart                                 reset, run to run_to, defaults, run
  status                                  config and daemon state
  get PATH... | get '["a", "b"]'          values by C path, in request order
  set '{"path": value, ...}'              write values
```

`start` stays attached while it flashes and boots, printing progress on
stderr, then leaves a daemon running that owns the probe. `restart` never
reflashes: it resets the image that `start` flashed. After rebuilding the
firmware, run `start` again: it stops the running daemon, then flashes the
new image. The daemon stops by itself after 30 minutes without a command
(`[daemon] idle_timeout`), leaving the target running. It also stops after
a failed `restart`, which can leave the target halted; run `start` again.
It keeps its lock, port file and log in `~/.cache/tiny-hil`
(`%TEMP%\tiny-hil` on Windows, or `TINY_HIL_RUNTIME_DIR`). Its localhost
port, like DSLite's own, is open to every local user.

### Paths

Variables are named as in C: `g_block.cal[2].gain`. File statics are
`file.c::name` (`motor/control.c::state` if two files share a base name),
and function statics `function::name` (prefixed with the file if static
functions in two files share a name, and using the compiler's linkage name,
`tick::calls$2`, for same-named statics in one function). Any form that
matches exactly one variable works, by name or linkage name. An unqualified
name prefers a global, then a unique static; one that is still ambiguous
fails with the qualified candidates listed. Stack locals have no fixed address and cannot be named, and
neither can CLA locals, which share an overlaid scratchpad.

### Output

Every command prints one JSON document on stdout, errors included
(`{"error": {"kind", "message", "errors"}}`); only `--help` and
`--version` print text. `get` returns an object of
path to value in the order asked, with structs and arrays expanded into
their scalar members, and `set` takes the same shape. Enums read and write
by enumerator name or number, floats JSON cannot hold read as `"NaN"` or
`"inf"`, and a string can carry a number as `"0x8000"`.

If a probe read fails, `get` exits 2 and returns the values it could
read in `error.values`. Nearby paths can share a probe read. If that read
fails, `error.errors` lists every affected scalar path, even if some would
be readable on their own. `get` never retries a failed read. An unknown
firmware path still fails the whole request before any reads.

Exit codes: 0 done, 1 a request that cannot be right (usage, config,
unknown path, value out of range, no daemon), 2 the target or daemon
failed. Error kinds worth branching on:

- `halted`: the firmware halted by itself (a breakpoint, or a reset that
  did not boot). Values are stale; `restart` brings it back.
- `lost`: DSLite stopped answering or went away, and the daemon has
  exited. Run `start` again.
- `busy`: the daemon is starting or exiting. Try again.
- `version`: the running daemon is another version of tiny-hil, as after
  installing a new one. Run `start` again. `status` shows both versions.
- `sim`: the simulation's script failed, now or on an earlier tick. Run
  `restart`.

### Writing values

`set` checks every value against its path and C type first, and writes
nothing unless all fit. Writes cannot be undone while the target runs, so
after that each value is written on its own: a failure lists the paths it
wrote in `written` and the others in `errors`. A value split across two
requests (only in a `set` of more than 256 adjacent words) can land
partly, and is reported as not written.

Values are written in increasing address order, whatever order the JSON
lists them in. Firmware that guards data with a counter or ready flag
(fill a buffer, then bump a revision) should place the counter after the
data and set both in one `set`. The exception is a bitfield: its word is
read and merged first, so it can be written after higher addresses. A
firmware write to that word in between is lost.

Reads and writes happen while the target runs, a word at a time, so a
multi-word value can tear if the firmware updates it mid-read. Firmware
that needs consistent values provides them in its debug build, for
example with a sequence counter.

### tiny-hil.toml

Found in the working directory or a parent, or named with `--config`.
Paths are relative to the file.

```toml
[target]
program = "build/debug/app.out"
ccxml = "targetConfigs/F280049C.ccxml"
# core = "C28xx_CPU1"   # default: the first C28x core
# run_to = "main"       # the function a restart halts at to write the defaults
# boot_timeout = "5s"

[daemon]
# idle_timeout = "30m"

[defaults]
# Written after every boot, before the target runs. The same shape as `set`.
"g_mode" = "RUN"
"g_block.cal[2].gain" = 1.5
```

If the firmware initialises its variables in `main`, the defaults written
there are overwritten; set `run_to` to a function called after the
firmware's own initialisation.

### Simulation

An optional `[sim]` table runs a [Rhai](https://rhai.rs) script on the
host against the running firmware, for closing slow loops: a battery, a
bus voltage, a sensor that faults on command. It ticks at tens of hertz
with jitter, so it suits software logic, not control loops.

```toml
[sim]
script = "sim/plant.rhai"   # relative to tiny-hil.toml
# period = "20ms"           # time between ticks; "0s" runs them back to back
# max_dt = "100ms"          # the longest dt a late tick gets (default: 5 periods, at least 100 ms)

[sim.inputs]                # read from the firmware before each tick
duty = "g_pwm.duty"

[sim.outputs]               # written to the firmware after each tick
v_bus_adc = "g_adc.v_bus"

[sim.vars]                  # the model's own state, with initial values
v_bus = 0.0
fault_open = false
```

```rust
// sim/plant.rhai, run top to bottom on every tick.
let target = if fault_open { 0.0 } else { 48.0 * duty / 1000.0 };
v_bus += (target - v_bus) * dt / 0.05;
v_bus_adc = (v_bus / 60.0 * 4095.0).round().to_int();
```

Each tick reads the inputs, sets `dt` (seconds since the last tick, at
most `max_dt`) and `t` (the sum of every `dt` since the last `start` or
`restart`, so it lags the clock by any time clamped), runs the script, and
writes the outputs. Inputs, outputs and vars are script variables that
keep their values between ticks. `let` makes a local for one tick. A
top-level `let` on a model name is an error, since the value would be
dropped; inside a block (`if`, a loop) it shadows the model's value
unnoticed until the block ends. A name the script does not know fails when it compiles; inside
`fn`, only arguments are visible. Integers stay integers (`7 / 2` is `3`),
and an integer output needs an integer (`.round().to_int()`), even when a
float happens to be whole. A 64-bit value past Rhai's integers reads as
its decimal text. `print`
goes to the daemon log.

Outputs start as the firmware holds them after the defaults. `start` and
`restart` step the model once with `dt = 0` and write its outputs before
the target runs, so the firmware never starts on values the model did not
choose. `restart` re-reads the script, so a plant change needs no
reflash. A script that does not compile fails the restart with the target
and the simulation left as they were. The rest of `tiny-hil.toml` is only
read by `start`.

Model values are `sim::` paths in `get`, `set` and `[defaults]`:

```sh
tiny-hil get sim::v_bus g_state      # {"sim::v_bus": 47.9, "g_state": "RUN"}
tiny-hil set '{"sim::fault_open": true}'
```

`sim::t`, `sim::dt` and the inputs and outputs can be read too, and
`sim::curve[2]` or `sim::pack.r` reach into arrays and tables. A value set
lands between two ticks, and the script sees it on the next one. An input,
`t` and `dt` are overwritten by the next tick, and an output by the script
if it assigns it; `[defaults]` refuses inputs, `t` and `dt` for that
reason. Setting a number into a float var keeps it a float. One `set`
cannot name a value and a member of it (`sim::pack` and `sim::pack.r`).

`status` reports the simulation under `daemon.sim`: its `state`
(`running`, `halted`, `stopped`), `t`, `ticks`, the measured `period_ms`
and `tick_ms`, and how many ticks had their `dt` `clamped`. A halted
target pauses the simulation. A script error, or an output that does not
fit its C type, stops it: `sim::` paths then fail with `sim`, and
`status` shows the `error`, until `restart`.

## Preparing a firmware project

1. Build with DWARF 4 (`--symdebug:dwarf --symdebug:dwarf_version=4`).
2. Provide a `.ccxml` for the board's probe. Raising TCLK (e.g. 14 MHz)
   helps throughput.
3. Add a debug build variant that remaps pins to the board, disables or
   satisfies bootloader and NVM checks, and compiles out the peripheral
   reads and writes that would overwrite injected values, with enable
   flags for tasks as needed. tiny-hil never halts the CPU, so a value the
   firmware rewrites every cycle lasts only until the next one.
4. Group the signals a test drives into one or two structs: neighbouring
   variables cost one probe request, scattered ones one each.

## Development

```sh
cargo test
cargo clippy -- -D warnings
cargo fmt --check
```

CI builds, lints and tests on Linux and Windows.

The fixture in `testdata` is rebuilt with `build.sh`, which needs TI's
C2000 compiler on `PATH`.

Probe-access measurements are in
[docs/access-findings.md](docs/access-findings.md). Hardware checks are
written for a question, run, and deleted; only their results stay, in
`docs/`.

## Disclaimer

Not affiliated with or endorsed by Texas Instruments. This project contains no
TI software. DSLite and the CCS target files are TI software, installed by the
user under TI's licence terms.
