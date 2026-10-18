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
- [x] What do DSLite's `progress.update` events carry during a load?
      `name` (activity, e.g. `Erasing Flash`, `Loading Program: <path>`),
      `subActivity` (sector or section), `percent`, `isComplete`; about 150
      per load. `start` prints the first of each activity, every 25 %, and
      its end.
- [ ] Killing DSLite while a request is in flight left the probe answering
      -261 to every connect until it was reset (`xdsdfu -m`, then `-f` with
      its own firmware). `stop` now disconnects first, which avoids the
      transient case; can `start` recover a wedged probe itself?
- [ ] Graceful shutdown: does DSLite (or its scripting API) have a clean
      exit that disconnects the core itself, so the daemon can ask it to
      quit instead of disconnecting by hand and then killing it? Leaving
      the target paused on the way out is fine: it is only paused between
      `run_to` and the defaults being written, during `start` or
      `restart`, so the resume before disconnecting could go too.
- [ ] JSON arguments from Windows shells: Windows PowerShell 5.1 (and
      PowerShell 7 before 7.3) drop the inner double quotes when calling a
      native exe, so `tiny-hil set '{"g_mode": "RUN"}'` would arrive as
      `{g_mode: RUN}`, and cmd needs `"{\"g_mode\": \"RUN\"}"`. Check
      `set` and `get '[...]'` in `powershell.exe`, `pwsh` and cmd on the
      bench; if they break, read the JSON from stdin with `set -`.
- [ ] A failed load (for example a `.ccxml` for the wrong device): what
      state is the target left in, and is setting it running right?

## Design

- [x] Defaults vs C startup: DSLite's `loadProgram` and `restart` run to
      `main` by default and reply once halted there, after C startup, so
      `start` writes defaults then (with a timeout). Confirmed on the fixture,
      whose startup code sets a marker before `main`.
- [x] Expose the run-to label (`AutoRunToLabelName`): `[target] run_to`,
      checked against the image's functions. On production firmware the
      defaults written at `main` were overwritten by its init; halting at a
      function called after init kept them.
- [x] Flashing: `start` always flashes; no fingerprint.
- [x] Lock file location: `~/.cache/tiny-hil`, or `%TEMP%\tiny-hil` on
      Windows; never a shared `/tmp`.
- [x] Check the session against real firmware on hardware: start, restart,
      defaults, get and set, the idle exit, and Windows detaching. All
      work; fixes for defaults (`run_to`), halts (`halted`), the probe
      after exit (disconnect) and DSLite discovery (now `TINY_HIL_DSLITE`
      only) followed.
- [x] Windows: the daemon inherited the inheritable handles of `start`,
      including its stdout and stderr, so `tiny-hil start | ...` (or an
      agent shell capturing output through pipes) waited until the daemon
      exited. `start` now clears the inherit flag on its std handles
      before spawning (the crate's one `unsafe` call).
- [ ] DSLite gone between commands: the daemon exits at once, so the next
      command reports `not_started` with the reason only in the log. Leave
      the last exit reason beside the lock for `status` and `not_started`.
- [ ] Daemon killed hard (SIGKILL, Task Manager, or a harness killing
      `start`'s process tree mid-flash): DSLite is only killed when the
      daemon drops it, so it is left running with the core connected and
      the next `start` cannot connect. Options: catch SIGTERM and SIGHUP
      on Unix to run the normal exit (tokio's `signal` feature is already
      enabled), record DSLite's pid beside the lock so `start` can kill a
      leftover one, or a Windows job object that kills it on close.
- [ ] `set` on a `const`-qualified variable is not refused up front; in
      flash it presumably fails at DSLite as `target` (exit 2) rather than
      `value` (exit 1). `Qualifiers::is_const` is already parsed.
- [ ] The version is written twice, in `Cargo.toml` and in `cli.rs`
      (`version = "0.1.0"`).
- [ ] `status` does not report the daemon's version, so a CLI rebuilt
      while an older daemon runs gets "unreadable request" after a
      protocol change, with nothing saying why.
- [ ] Poll the target's state in the daemon (with simulation, which needs
      to know when the target halts anyway), and have `get` and `set` read
      the polled state instead of asking `isHalted` after each access.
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
- [ ] Scheduler on hardware (production image, running): 563-scalar
      struct 40 ms at the 5 ms limit, 34 ms at 20 ms (the floor is 33);
      200 scattered paths (39 requests, 1636 words) 136 ms at 5 ms, 105 at
      10, 99 at 20 and 40; 100 spread two-word writes 194, 166, 145 and
      135 ms at 5, 10, 20 and 40 ms; a 1000-word write 77 ms at any limit.
      Requests of tens of words only get two in flight at 5 ms, while
      reads of any size need four. Options: at least four reads in flight
      (an urgent read then waits up to about 40 ms behind 256-word bulk
      pieces instead of 20), and a count-based minimum for small writes.
- [x] Multi-word values tear while running: best effort, read once, odds
      documented (`docs/design.md`, Access planning). Still to decide:
      whether `--json` reports each value's estimated sampling window.
