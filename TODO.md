# TODO

Rough working list for early development.

## Symbols

- [ ] Same-named statics in different blocks of one function are rejected
      as ambiguous. Qualify them with TI's symbol name instead
      (`fixture_blocks::s_hits$2`, from `DW_AT_TI_symbol_name`, attribute
      0x2001), which is also what the map file shows. Check that CLA
      locals carry it too: the production image has three such pairs.
- [ ] Not covered by the fixture: overlaid CLA locals (63 in the
      production image, layout matched the Go prototype) and same-named
      static functions in two files (not yet seen in a real image).
- [ ] C++ (cl2000 supports a subset): namespaces are ignored by the scope
      walk, static class members are defined through `DW_AT_specification`
      without a name (currently dropped), and `DW_AT_linkage_name` is unused.
      Enums already work the same as C.
- [ ] Accept enumerator names in `set` and show them in `get`.

## Hardware questions

- [x] Are 32-bit accesses (`bitSize` 32) atomic while running? No: they
      tore as often as separate 16-bit reads (see `docs/design.md`).
- [ ] Can debug writes reach CLA→CPU message RAM, and CLA-owned data RAM?
- [ ] Ordering guarantees for interleaved pipelined writes and reads.
- [ ] XDS110 firmware: DSLite 21 asks for 3.0.0.43. What does that mean for
      older CCS installs on the same probe?
- [ ] Do the macOS and Linux DSLite builds behave like Windows?

## Design

- [x] Defaults vs C startup: DSLite's `loadProgram` and `restart` run to
      `main` by default and reply once halted there, after C startup, so
      `up` writes defaults then (with a timeout). Confirmed on the fixture,
      whose startup code sets a marker before `main`.
- [ ] Expose the run-to label (`AutoRunToLabelName`) in `tiny-hil.toml`
      for firmware that initialises variables in `main` before its loop?
      `AutoRunToLabelOnReset` is off by default: `up` should restart, not
      reset, or turn it on.
- [ ] Flash fingerprint: how to tell cheaply that the target already holds
      the image.
- [ ] Lockfile location on each OS.
- [ ] `wait` semantics: condition syntax, poll rate, timeout output.
- [ ] Simulation model in `tiny-hil.toml`: blocks vs expressions, tick
      rate, which signals it owns.
- [ ] Multi-word values tear while running. Options: read until two
      consecutive reads agree, halt briefly for a consistent snapshot
      (against the no-halt principle), or leave it to the firmware (a
      sequence counter or double buffer). Decide what `get` reports.
