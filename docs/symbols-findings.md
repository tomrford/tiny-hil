# Symbols from DWARF: findings

Can a firmware's `.out` alone give an agent every variable by its C name?
Yes, with one compiler flag. Measured October 2026 with TI C2000 code
generation tools 22.6 LTS (EABI) and DSLite 21.0, on an F280049C LaunchPad.

## Results

| Image | Variables | Scalar leaves | Layout vs DSLite | Integer values vs DSLite |
| --- | --- | --- | --- | --- |
| `testdata/fixture-dwarf3.out`, RAM-loaded, with test patterns written | 6 | 56 | 50/50 | 28/28 |
| Production C28x + CLA firmware (~30 k words of code) | 278 typed | 14,279 | 13,989/13,989 | 3,729/3,729 |

How these were checked:
- **Scope:** layout and values were compared against DSLite's evaluator
  (`&(path)`, `sizeof(path)`, `path`) for globals and file statics; see
  `cmd/symcheck`.
- **Bitfields:** compared by value after writing patterns.
- **Floats:** checked by inspection instead (see the DSLite limitations
  below).
- **Speed:** resolution needs no target or DSLite; parsing the production
  image takes milliseconds.

## Build requirements

- **`--symdebug:dwarf`**, DWARF 3 or 4.
  - With DWARF 4, cl2000 moves types into `.debug_types` type units. The Go
    prototype could not follow type-unit references (Go's `debug/dwarf`
    exposes no way to), so it required DWARF 3. The Rust port reads type
    units through `gimli`: both fixtures give an identical layout.
  - TI's precompiled runtime library uses type units even in a DWARF 3
    image. The Go prototype skipped those 11 runtime-internal variables;
    the Rust port should resolve them (to confirm on the production image).
- **Code generation.** At `-Ooff`, enabling DWARF changed generated code
  by 2 words in one file; data layout was identical. Use it for a dedicated
  build variant, not as proof that release code is unchanged.
- **Image size.** The `.out` grows from about 260 KB to about 870 KB.
  Debug info is not loaded to the target.

## TI DWARF specifics handled by `symbols`

- **Units:** sizes and offsets are in 16-bit units on C28x (`float` has
  size 2), matching C28x addressing. `Image::unit_bits` is 16 for
  `EM_TI_C2000`.
- **Word order:** multi-word values store the low word at the lower
  address. Float decoding was confirmed: the other order yields denormals.
- **Vendor tag `0x4080`:** wraps types under `volatile`, for example in
  CLA message RAM. Go's `debug/dwarf` turned it into an opaque
  `UnsupportedType` that lost the inner type. `symbols` builds its own type
  model from raw entries and treats vendor tags as transparent.
- **Pointer size:** pointer types carry no `DW_AT_byte_size`; it is taken
  from the ELF address size (2 units on C28x).
- **Bitfields:** use `DW_AT_bit_offset`, counted from the most significant
  bit of the storage unit, in both DWARF 3 and DWARF 4 output. They are
  converted to an LSB offset; hardware writes and reads agree with DSLite.
  The DWARF 4 `DW_AT_data_bit_offset` form is handled but not yet seen from
  cl2000.
- **Enums:** cl2000 records no underlying type (`DW_AT_type`) and writes
  enumerator values with the sign-agnostic `DW_FORM_data1`/`data2`. An enum
  is treated as signed, as C makes enums `int`, unless a value only fits
  unsigned; a declared type, as C++ emits, takes precedence.
- **Bitfield storage:** a bitfield is read and written through its own
  storage size (`DW_AT_byte_size` on the member, else its declared type),
  so a write touches only the units that hold it.
- **Function-scope variables:** these include true statics and the locals
  of stackless cores (CLA). The latter have fixed addresses in an overlaid
  scratchpad: 63 of the 91 share an address with another. They are
  resolvable and flagged `overlaid` when shared, but are only meaningful
  while their function runs.

## DSLite evaluator limitations

These favour resolving symbols ourselves and reading memory raw:

- **Floats:** `scripting.expressions.evaluate` never replies for
  float-typed variables. After a few dozen abandoned requests, DSLite
  exited.
- **Static scoping:** DSLite resolves statics only in the current scope,
  plus a scoped form for file statics, `'file.c'::name`. It has no form for
  function statics.
- **Types:** without DWARF it cannot evaluate struct members at all
  ("cannot access member of rvalue").

## Naming

Agents use the real C names: no alias layer is needed.
- **Globals:** `g_block.cal[2].gain`.
- **File statics:** `file.c::name`. If two source files share a base name,
  the shortest distinguishing path suffix: `motor/control.c::state`.
- **Function statics:** `function::name`. If static functions in different
  files share a name, prefixed with the file: `control.c::init::calls`.
  In C, (file, function, name) is unique, short of two same-named statics
  in different blocks of one function.
- **Lookups** accept any form that matches exactly one variable.
  Unqualified names prefer a global, then a unique static. Ambiguous names
  are rejected with the qualified candidates listed.
- **Stack locals:** these have no fixed address and are out of scope.
