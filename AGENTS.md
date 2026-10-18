# AGENTS.md

tiny-hil is a Rust CLI for processor-in-the-loop testing on TI C2000 MCUs.
Real firmware runs on a real board, and the debug probe is the I/O channel:
tiny-hil reads and writes the firmware's own C variables over JTAG while it
runs.

## Goal

Give agents working in a firmware codebase a fast, scriptable test loop, so
they can check their work against real hardware before anyone tests the
device live. Those agents already know the code, so tiny-hil does not need to
help them discover symbol names or types.

## Beliefs

- Treat the target like a proper HIL rig: the firmware is a semi black box.
  We can look at anything inside it, but we don't change how it runs, so the
  CPU is never halted at runtime. Changing behaviour from outside only works
  where the firmware was designed for it (for example, variables added to
  flip or drive things at runtime).
- tiny-hil is a generic tool that gives the user power over their firmware,
  whether they use it well or not. We can't control the firmware, so we don't
  try to protect users from it: if their code overwrites a value they wrote,
  that is their test setup, not something tiny-hil guards against.

## Working here

- Why things are built as they are: `docs/design.md`. What users see:
  `README.md`. How the code works: the module docs (`//!`) in `src/`.
  Hardware results in `docs/`; open points in `TODO.md`.
- Keep docs to reasons and user-facing behaviour, and describe mechanics in
  module docs next to the code, so the two cannot drift apart. Delete
  finished items from `TODO.md` rather than ticking them.
- Before committing: `cargo test`, `cargo clippy -- -D warnings`,
  `cargo fmt --check`.
