# TODO

Rough working list for early development.

## Rust port

- [x] `symbols` on `gimli`/`object`; layout identical to Go on the fixtures.
- [x] DWARF 4 type units resolve on the fixture.
- [ ] Diff the layouts on the production image: `go run ./cmd/symdump
      app.out` against `cargo run --example layout -- app.out`. Expect the
      11 runtime variables Go skipped to appear, and longer qualified names
      wherever file base names or static function names collide.
- [ ] Rebuild the fixtures (`testdata/build.sh`, needs cl2000): `fixture.c`
      gained a self-referential struct, a flexible array member, a signed
      bitfield, same-named block statics, the `g_toggle` tearing probe and a
      main loop that disables the watchdog. The `.out` files predate these.
      Do it after the Go parity check: Go's symdump rejects the ambiguous
      block statics. Then add Rust tests for the new shapes.
- [ ] Not covered by the fixture: overlaid CLA locals, same-named static
      functions in two files.
- [x] `dslite` on `tokio`/`tokio-tungstenite`, tested against a fake server.
- [x] Port `symcheck` and the hardware benchmark (`examples/`).
- [ ] Run them on the F280049C: `symcheck --load --write` on the fixture,
      `symcheck` on the production image, `bench` against both (with
      `--toggle g_toggle` on the rebuilt fixture). Update the table in
      `docs/design.md`.
- [ ] Delete `go/` once the above match.
- [ ] After production parity, delete the parity tooling:
      `src/symbols/dump.rs`, `examples/layout.rs`, `testdata/fixture.layout`
      and the `layout_matches_reference` test.

## Symbols

- [ ] Same-named statics in different blocks of one function: qualify with
      TI's linker suffix (`tick::calls$2`, from attribute 0x2001), which is
      also what the map file shows.
- [ ] C++ (cl2000 supports a subset): namespaces are ignored by the scope
      walk, static class members are defined through `DW_AT_specification`
      without a name (currently dropped), and `DW_AT_linkage_name` is unused.
      Enums already work the same as C.
- [ ] Accept enumerator names in `set` and show them in `get`.

## Hardware questions

- [ ] Are 32-bit accesses (`bitSize` 32) atomic while running, so `float`
      and `uint32_t` values cannot tear? `bench --toggle g_toggle` measures
      it, with separate 16-bit reads as the control.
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
