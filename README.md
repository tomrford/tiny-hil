# tiny-hil

Agent-driven processor-in-the-loop testing for TI C2000 MCUs. Real firmware
runs on a real development board, and the on-board debug probe is the I/O
channel. A CLI boots the target, then reads and writes the firmware's own C
variables over JTAG while it runs.

Status: alpha. The CLI and daemon have run against real firmware on a
board under Windows, where start, restart, defaults, get, set and the idle
exit all work; macOS and Linux hosts are not yet checked. The design is in
[docs/design.md](docs/design.md), symbol resolution results in
[docs/symbols-findings.md](docs/symbols-findings.md), and open points in
[TODO.md](TODO.md).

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

Every command prints JSON. `tiny-hil.toml` holds the program, the `.ccxml`
and the defaults; see the CLI section of [docs/design.md](docs/design.md).

`restart` never reflashes: it resets the image that `start` flashed. After
rebuilding the firmware, run `start` again: it stops the running daemon,
then flashes the new image. The daemon stops by itself after 30 minutes
without a command (`[daemon] idle_timeout`), leaving the target running.

## Development

```sh
cargo test
cargo clippy -- -D warnings
cargo fmt --check
```

CI builds and lints on Linux and Windows; tests run locally.

The fixture in `testdata` is rebuilt with `build.sh`, which needs TI's
C2000 compiler on `PATH`.

### Hardware

Access cost, concurrency and consistency on hardware are measured in
[docs/access-findings.md](docs/access-findings.md). Hardware checks are
written for a question, run, and deleted; only their results stay, in
`docs/`.

## Disclaimer

Not affiliated with or endorsed by Texas Instruments. This project contains no
TI software. DSLite and the CCS target files are TI software, installed by the
user under TI's licence terms.
