# tiny-hil

Agent-driven processor-in-the-loop testing for TI C2000 MCUs. Real firmware
runs on a real development board, and the on-board debug probe is the I/O
channel. A CLI boots the target, then reads and writes the firmware's own C
variables over JTAG while it runs.

Status: early. The design is in [docs/design.md](docs/design.md) and open
points are in [TODO.md](TODO.md). The Rust tool is being ported from a Go
prototype in [go/](go), which stays as the reference until the port matches
it on hardware.

## Requirements

- A Code Composer Studio 20 or later install, which provides `DSLite`. The
  CCS version used to build your firmware does not matter. Only the `.out`
  and a `.ccxml` target configuration are needed.
- Firmware built with `--symdebug:dwarf`.
- The debug probe's USB drivers, installed by CCS.

## Development

```sh
cargo test
cargo clippy -- -D warnings
cargo fmt --check
```

The fixtures in `testdata` are rebuilt with `build.sh`, which needs TI's
C2000 compiler. They are shared by the Rust and Go tests.
`testdata/fixture.layout` is the expected layout listing of both.

To compare the Rust and Go symbol readers on another image:

```sh
cargo run --example layout -- app.out > rust.layout
(cd go && go run ./cmd/symdump app.out) > go.layout
diff go.layout rust.layout
```

### Hardware

`examples/` holds tools that need a probe and target:

```sh
# Symbols against DSLite's evaluator. The fixture loads into RAM, so flash
# is left alone; --write also writes test patterns.
cargo run --example symcheck -- --ccxml board.ccxml --program testdata/fixture-dwarf3.out --load --write

# Access timings, write checks and the 32-bit tearing test.
cargo run --release --example bench -- --ccxml board.ccxml --program testdata/fixture-dwarf3.out --load --scratch 0x9400 --toggle g_toggle
```

### Go reference

Run from `go/`:

```sh
go test ./...
DSLITE_CCXML=board.ccxml DSLITE_PROGRAM=app.out DSLITE_SCRATCH=0x100 go test -run TestHardware -v ./dslite
go run ./cmd/symcheck -ccxml board.ccxml -program ../testdata/fixture-dwarf3.out -load -write
```

`symcheck` cross-checks symbol resolution against DSLite's evaluator on a real
target. The fixture loads into RAM, so flash is left alone.

## Disclaimer

Not affiliated with or endorsed by Texas Instruments. This project contains no
TI software. DSLite and the CCS target files are TI software, installed by the
user under TI's licence terms.
