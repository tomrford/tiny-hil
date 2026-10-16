# TODO

Rough working list for early development.

## Symbols

- [ ] Not covered by the fixture: CLA statics and dropped CLA locals
      (checked on a production image only), and same-named static
      functions in two files (not yet seen in a real image).
- [ ] C++ (cl2000 supports a subset): namespaces are ignored by the scope
      walk, static class members are defined through `DW_AT_specification`
      without a name (currently dropped), and `DW_AT_linkage_name` is unused.
      Enums already work the same as C.

## Hardware questions

- [x] Are 32-bit accesses (`bitSize` 32) atomic while running? No: the
      halves are read about 27 µs apart (see `docs/access-findings.md` 5.3).
- [x] Can debug writes reach CLA→CPU message RAM, and CLA-owned data RAM?
      Yes, while running (`docs/access-findings.md` 4.1).
- [x] Access cost, concurrency, memory regions and consistency: see
      [docs/access-findings.md](docs/access-findings.md).
- [x] The same on a production-sized image (flash-resident, symbols only,
      CLA in use): costs, depth, ordering and load behaviour match the RAM
      images, with no errors in about 263 000 requests
      (`docs/access-findings.md` 8).
- [ ] Probe unplugged mid-queue: do pending requests get replies, and does
      DSLite recover?
- [ ] XDS110 firmware: DSLite 21 asks for 3.0.0.43. What does that mean for
      older CCS installs on the same probe?
- [ ] Do the macOS and Linux DSLite builds behave like Windows?
- [ ] What do DSLite's `progress.update` events carry during a load?
      `start` passes them on as raw JSON for now; shape its lines to them.
- [ ] A failed load (for example a `.ccxml` for the wrong device): what
      state is the target left in, and is setting it running right?

## Design

- [x] Defaults vs C startup: DSLite's `loadProgram` and `restart` run to
      `main` by default and reply once halted there, after C startup, so
      `start` writes defaults then (with a timeout). Confirmed on the fixture,
      whose startup code sets a marker before `main`.
- [ ] Expose the run-to label (`AutoRunToLabelName`) in `tiny-hil.toml`
      for firmware that initialises variables in `main` before its loop?
- [x] Flashing: `start` always flashes; no fingerprint.
- [x] Lock file location: `~/.cache/tiny-hil`, or `%TEMP%\tiny-hil` on
      Windows; never a shared `/tmp`.
- [ ] Check the session against real firmware on hardware: start, restart,
      defaults, get and set, the idle exit, and Windows detaching.
- [ ] `wait` (with simulation) semantics: condition syntax, poll rate, timeout output.
      Rhai is the shortlisted expression language
      ([docs/simulation-options.md](docs/simulation-options.md)).
- [ ] Simulation model in `tiny-hil.toml`: blocks vs expressions, tick
      rate, which signals it owns. Shortlist: Rhai models and Simulink
      FMUs; check a real FMU first
      ([docs/simulation-options.md](docs/simulation-options.md)).
- [ ] Planner, low priority: firmware using TI's bitfield headers places
      peripheral register structures in sections with `#pragma
      DATA_SECTION`. If those come out allocated, the planner reads through
      gaps between registers. The current target firmware uses driverlib's
      address macros (no register variables), so this only matters for
      other users; check on an image that uses the headers.
- [ ] Plan simulation and CLI accesses together: today only the top
      priority is planned at once, so a `get` never shares a request with
      waiting sim reads. Plan every waiting access, and use priority only
      to choose the next request. Do it with simulation.
- [ ] Scheduler on hardware: check that the 5 ms in-flight limit and the
      256-word block cap reach the throughput and latency the fake probe
      predicts (`tests/scheduler.rs`), and tune them. Writes may want more
      in flight (16–32 to reach the floor, against about 4 here).
- [x] Multi-word values tear while running: best effort, read once, odds
      documented (`docs/design.md`, Access planning). Still to decide:
      whether `--json` reports each value's estimated sampling window.
