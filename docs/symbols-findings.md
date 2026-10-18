# Symbols from DWARF: findings

Can a firmware's `.out` alone give an agent every variable by its C name?
Yes, with one compiler flag. Measured October 2026 with TI C2000 code
generation tools 22.6 LTS (EABI) and DSLite 21.0, on an F280049C LaunchPad,
with a temporary cross-check tool that has since been removed.

## Results

| Image | Variables | Scalar leaves | Layout vs DSLite | Integer values vs DSLite |
| --- | --- | --- | --- | --- |
| `testdata/fixture.out`, RAM-loaded, with test patterns written | 13 | 64 | 56/56 | 36/36 |
| Production C28x + CLA firmware (~30 k words of code), DWARF 3 and DWARF 4 builds | 289 (218 now) | 14,546 | 14,256/14,256 | 3,992/3,992 |

How these were checked:
- **Scope:** layout and values were compared against DSLite's evaluator
  (`&(path)`, `sizeof(path)`, `path`) for globals and file statics.
  Function-scope variables (3 in the fixture, 91 in production) were
  checked only against the Go prototype's layout, which matched. 71 of the
  91 were CLA scratchpad locals, which are no longer listed,
  hence 218 variables now.
- **Counts:** scalar leaves are those of globals and file statics. The
  layout column leaves out bitfields, whose address DSLite cannot take.
- **Bitfields:** compared by value after writing patterns.
- **Floats:** checked by inspection instead (see the DSLite limitations
  below).
- **Speed:** resolution needs no target or DSLite; parsing the production
  image takes about 130 ms.
- **Go prototype:** before it was removed, the Rust reader's full layout
  listing matched the Go prototype's on every variable Go could type (278
  in production) and added the 11 Go skipped.

## Build requirements

- **`--symdebug:dwarf --symdebug:dwarf_version=4`.** Only DWARF 4 is
  supported and tested.
  - cl2000 moves types into `.debug_types` type units, which are read
    through `gimli`. TI's precompiled runtime library uses type units too;
    its 11 variables (such as `errno` and `_ctypes_`) resolve.
  - The production image was also built with DWARF 3 for comparison: every
    variable had the same address and layout. The Go prototype needed
    DWARF 3, as Go's `debug/dwarf` cannot follow type units, and skipped
    the runtime library's variables.
- **Code generation.** At `-Ooff`, enabling DWARF 3 changed generated code
  by 2 words in one file against the release build without debug info;
  data layout was identical. DWARF 4 was not compared against the release
  build. Use it for a dedicated build variant, not as proof that release
  code is unchanged.
- **Image size.** The `.out` grows from about 260 KB to about 500 KB (870
  KB with DWARF 3). Debug info is not loaded to the target.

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

How cl2000's DWARF is read (units, word order, vendor tags, bitfields,
enums, anonymous members, CLA scratchpad locals) is documented where it is
handled, in `src/symbols`.
