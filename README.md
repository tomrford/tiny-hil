# tiny-hil

Agent-driven processor-in-the-loop testing for TI MCUs. Real firmware runs on
a real development board, and the on-board debug probe is the I/O channel. A
CLI daemon flashes the target, writes injected inputs, and reads outputs over
JTAG while the firmware runs.

Status: early. The `dslite` package, a Go client for the debug server that
ships with Code Composer Studio 20+, works. The daemon and CLI are next. See
[docs/design.md](docs/design.md).

## Requirements

- A Code Composer Studio 20 or later install, which provides `DSLite`. The
  CCS version used to build your firmware does not matter. Only the `.out`
  and a `.ccxml` target configuration are needed.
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

## Disclaimer

Not affiliated with or endorsed by Texas Instruments. This project contains no
TI software. DSLite and the CCS target files are TI software, installed by the
user under TI's licence terms.
