# tiny-hil

Processor-in-the-loop testing for TI C2000 MCUs. Run real firmware on a
board and use the debug probe to read and write C variables over JTAG.
Agents and shell scripts can drive tests without halting the running CPU.

**Alpha.** Tested on Windows with an F280049C and on macOS (Apple silicon)
with an F2800137. The [macOS bench test](https://github.com/tomrford/tiny-hil/issues/3#issuecomment-7892397662)
included simulation against firmware in RAM. Linux still needs a bench test.

## Setup

Install Code Composer Studio 20 or later for DSLite and the probe drivers.
Build your C28x firmware with `--symdebug:dwarf --symdebug:dwarf_version=4`.
You need the ELF `.out` and the board's `.ccxml` target configuration.

From a clone with Rust 1.99 or later, run `cargo install --path .`.
Point `TINY_HIL_DSLITE` at `<install>/ccs/ccs_base/DebugServer/bin/DSLite`
or pass the executable to `start --dslite`.

## Run a test

Put `tiny-hil.toml` in your firmware project. Paths are relative to the
file. Replace the example paths and variable names with your own.

```toml
[target]
program = "build/debug/app.out"
ccxml = "targetConfigs/F280049C.ccxml"

[defaults]
"g_block.cal[2].gain" = 1.5
```

```sh
tiny-hil start      # load the image and apply defaults
tiny-hil set '{"g_block.cal[2].gain": 2.0}'
tiny-hil get g_block.count 'g_block.cal[2].gain'
tiny-hil restart    # reset and reapply defaults without reflashing
tiny-hil stop       # release the probe, leave the firmware running
```

Use `start` again after rebuilding or changing the config. It replaces
the current daemon and loads the image every time. The daemon's localhost
port is accessible to all local users.

tiny-hil applies `[defaults]` on entry to `main`. If your firmware
initialises those variables later, set `run_to` under `[target]` to a
function called after initialisation. For runtime overrides, use a debug
build that lets tests drive the inputs. A peripheral read that overwrites
a variable every cycle will undo your `set`.

## Guides

- [Scripting](docs/scripting.md) covers C paths, JSON results, partial
  failures and write ordering.
- [Simulation](docs/simulation.md) shows how to run a Rhai model against
  the firmware and inject faults.
- [Design](docs/design.md) explains the trade-offs behind tiny-hil.
  [Probe measurements](docs/access-findings.md) cover timing and throughput.

## Disclaimer

Not affiliated with or endorsed by Texas Instruments. This project contains no
TI software. DSLite and the CCS target files are TI software, installed by the
user under TI's licence terms.
