# tiny-hil

Agent-driven processor-in-the-loop testing for TI C2000 MCUs. Real firmware
runs on a real development board, and the on-board debug probe is the I/O
channel. A CLI boots the target, then reads and writes the firmware's own C
variables over JTAG while it runs.

Status: early. The `dslite` client and the `symbols` reader work and are
checked on hardware; the session, daemon and CLI are next. The design is in
[docs/design.md](docs/design.md), symbol resolution results in
[docs/symbols-findings.md](docs/symbols-findings.md), and open points in
[TODO.md](TODO.md).

## Requirements

- A Code Composer Studio 20 or later install, which provides `DSLite`. The
  CCS version used to build your firmware does not matter. Only the `.out`
  and a `.ccxml` target configuration are needed.
- Firmware built with `--symdebug:dwarf --symdebug:dwarf_version=4`.
- The debug probe's USB drivers, installed by CCS.

## Development

```sh
cargo test
cargo clippy -- -D warnings
cargo fmt --check
```

The fixture in `testdata` is rebuilt with `build.sh`, which needs TI's
C2000 compiler on `PATH`.

### Hardware

Access cost, concurrency and consistency on hardware are measured in
[docs/access-findings.md](docs/access-findings.md), against the brief in
[docs/access-research.md](docs/access-research.md). Hardware checks are
written for a question, run, and deleted; only their results stay, in
`docs/`.

## Disclaimer

Not affiliated with or endorsed by Texas Instruments. This project contains no
TI software. DSLite and the CCS target files are TI software, installed by the
user under TI's licence terms.
