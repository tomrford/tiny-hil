# TODO

Rough working list for early development.

## Rust port

- [ ] `symbols` on `gimli`/`object`; diff a full layout dump against the Go
      reference on both fixtures and the production image.
- [ ] Confirm DWARF 4 type units resolve with `gimli` (fixture and
      production), then drop the DWARF 3 requirement from the docs.
- [ ] `dslite` on `tokio`/`tokio-tungstenite`, tested against a fake server.
- [ ] Port `symcheck` and the hardware benchmark; rerun on the F280049C.
- [ ] Delete `go/` once the above match.

## Hardware questions

- [ ] Are 32-bit accesses (`bitSize` 32) atomic while running, so `float`
      and `uint32_t` values cannot tear?
- [ ] Can debug writes reach CLA→CPU message RAM, and CLA-owned data RAM?
- [ ] Ordering guarantees for interleaved pipelined writes and reads.
- [ ] XDS110 firmware: DSLite 21 asks for 3.0.0.43. What does that mean for
      older CCS installs on the same probe?
- [ ] Do the macOS and Linux DSLite builds behave like Windows?

## Design

- [ ] Defaults vs C startup: values written at the entry point are
      overwritten by `.bss` zeroing and `.data` init. Likely one breakpoint
      at `main`; alternatives are NOINIT placement or writing after run.
- [ ] Flash fingerprint: how to tell cheaply that the target already holds
      the image.
- [ ] Lockfile location on each OS.
- [ ] `wait` semantics: condition syntax, poll rate, timeout output.
- [ ] Simulation model in `tiny-hil.toml`: blocks vs expressions, tick
      rate, which signals it owns.
- [ ] How to report multi-word values that may have torn.
