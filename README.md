# tiny-hil

Agent-driven processor-in-the-loop testing for TI MCUs. Real firmware runs on
a real development board, and the on-board debug probe is the I/O channel. A
CLI daemon flashes the target, writes injected inputs, and reads outputs over
JTAG while the firmware runs.

Status: early. Working packages:

- `dslite`: a Go client for the debug server that ships with Code Composer
  Studio 20+.
- `symbols`: resolves C paths such as `block.cal[2].gain` to address and
  type from the executable's DWARF, and decodes and encodes values.

The daemon and CLI are next. See [docs/design.md](docs/design.md) and
[docs/symbols-findings.md](docs/symbols-findings.md).

## Requirements

- A Code Composer Studio 20 or later install, which provides `DSLite`. The
  CCS version used to build your firmware does not matter. Only the `.out`
  and a `.ccxml` target configuration are needed.
- Firmware built with `--symdebug:dwarf --symdebug:dwarf_version=3`.
- The debug probe's USB drivers, installed by CCS.

## Development

```sh
go test ./...
go vet ./...
gofmt -l .
```

Hardware tests run when a target is configured:

```sh
DSLITE_CCXML=board.ccxml DSLITE_PROGRAM=app.out DSLITE_SCRATCH=0x100 go test -run TestHardware -v ./dslite
```

`cmd/symcheck` cross-checks `symbols` against DSLite's evaluator on a real
target. The fixture loads into RAM, so flash is left alone:

```sh
go run ./cmd/symcheck -ccxml board.ccxml -program symbols/testdata/fixture-dwarf3.out -load -write
```

The fixtures in `symbols/testdata` are rebuilt with `build.sh`, which needs
TI's C2000 compiler.

## Disclaimer

Not affiliated with or endorsed by Texas Instruments. This project contains no
TI software. DSLite and the CCS target files are TI software, installed by the
user under TI's licence terms.
