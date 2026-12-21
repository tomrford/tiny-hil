# Scripting tiny-hil

## Name a variable

Use a C path such as `g_block.cal[2].gain`. Quote indexed paths in the
shell to prevent globbing. An unqualified name prefers a global, then a
unique static. Ambiguous names return the matching candidates.

| Scope | Example |
| --- | --- |
| File static | `file.c::name` or `motor/control.c::state` |
| Function static | `tick::calls` or `file.c::tick::calls` |
| Same name in two blocks | Compiler linkage name such as `'tick::calls$2'` |

Stack locals have no fixed address. CLA locals share an overlaid
scratchpad. Neither can be addressed.

## Read and write values

`get` returns a JSON object in request order, expanding structs and
arrays into scalar paths. `set` takes that same shape. Enums accept
names or numbers, non-finite floats read as strings such as `"NaN"` or
`"inf"`, and numbers can be written as strings such as `"0x8000"`.

Reads and writes happen while the firmware runs. A multi-word value can
tear if the firmware changes it mid-read. Use a sequence counter in the
firmware if a test needs to detect inconsistent samples. Grouping signals
in a struct reduces probe traffic.

### Write ordering

`set` validates all paths and values before writing. After that, writes
can succeed independently. A value split across probe requests can be
partly written even when reported as failed.

`set` writes firmware values in address order regardless of JSON order.
For a buffer guarded by a ready flag, place the flag after the data and
set both in one command. Bitfields are an exception. Their containing
word is read first, so the write can land after higher addresses and
overwrite a firmware update to the same word.

## Handle failures

Except for help and version output, stdout is one JSON document, even
on failure. Progress goes to stderr. Exit 0 means success, 1 means an
invalid request or missing daemon, and 2 means a target or daemon failure.

- On a probe read failure, `get` puts successful values in `error.values`
  and affected paths in `error.errors`.
- For per-path write failures, `set` lists failed paths in `error.errors`
  and any successes in `error.written`. A timeout can leave writes unconfirmed.

Use `error.kind` to decide how to recover.

| Kind | Action |
| --- | --- |
| `busy` | Retry after the daemon finishes starting or stopping. |
| `halted` | Values are stale. Run `restart`. |
| `lost` | The daemon lost DSLite. Run `start`. |
| `version` | Check CLI and daemon versions with `status`, then run `start`. |
| `sim` | Check `status`, fix the model and run `restart`. |

## Reuse a session

`start` reads `tiny-hil.toml` from the working directory or a parent.
Use `--config` to select another file. Under `[target]`, `core` selects
a core by name (default is the first C28x core) and `boot_timeout`
limits the wait to reach `run_to` (default `"5s"`).

After 30 minutes without a command, the daemon releases the probe and
leaves the target running. Change `idle_timeout` under `[daemon]` to
adjust this. Simulation ticks alone do not keep the daemon alive.
A failed restart can leave the target halted and the daemon stopped.
Run `start` again in that case.

The daemon log is in `~/.cache/tiny-hil` (`%TEMP%\tiny-hil` on Windows).
Set `TINY_HIL_RUNTIME_DIR` to override the directory.
