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
  91 were CLA scratchpad locals, which are no longer listed (see below),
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

## TI DWARF specifics handled by `symbols`

- **Units:** sizes and offsets are in 16-bit units on C28x (`float` has
  size 2), matching C28x addressing. `Image::unit_bits` is 16 for
  `EM_TI_C2000`.
- **Word order:** multi-word values store the low word at the lower
  address. Float decoding was confirmed: the other order yields denormals.
- **Vendor tag `0x4080`:** wraps types under `volatile`, for example in
  CLA message RAM. `symbols` treats vendor tags as transparent. (Go's
  `debug/dwarf` turned it into an opaque type that lost the inner type.)
- **Pointer size:** pointer types carry no `DW_AT_byte_size`; it is taken
  from the ELF address size (2 units on C28x).
- **Bitfields:** use `DW_AT_bit_offset`, counted from the most significant
  bit of the storage unit, in both DWARF 3 and DWARF 4 output from cl2000. They are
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
- **Anonymous members:** cl2000 names a C11 anonymous struct or union
  member after its generated type, `$P$T0`, where GCC leaves it unnamed.
  `symbols` promotes its fields into the parent at their offsets, so paths
  read as in C, `x.raw`.
- **Source files:** cl2000 records each unit's name as given on the command
  line plus `DW_AT_comp_dir`. Files are named by both, so `control.c`
  compiled in two directories stays two files.
- **CLA locals:** the CLA has no stack, so cl2000 gives its locals and
  arguments fixed addresses in a `.scratchpad` section that functions
  never live at the same time share. They appear in DWARF like statics,
  but are only meaningful while their function runs, and one C name can
  map to several entries: a struct passed by value gives the hidden
  pointer, its saved copy and the struct copy, all named after the
  parameter, and same-named locals in different blocks each get one.
  - Real function statics, on the C28x and the CLA alike, always carry a
    linkage name (`calls$1`); scratchpad locals never do. `symbols` lists
    function-scope variables only if they have one. In the production
    image that keeps 20 statics and drops 71 locals.
  - CLA statics cannot have initialisers (cl2000 error #1547), so C
    startup never writes them.
  - This rule is cl2000's: other compilers (GCC) emit no linkage name for
    C statics.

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
  in different blocks of one function. For those, cl2000 records a unique
  linkage name (`DW_AT_linkage_name`, `s_hits$2`), which the map file also
  shows, and the qualified name uses it: `fixture_blocks::s_hits$2`.
- **Lookups** accept any form that matches exactly one variable, by name
  or by linkage name.
  Unqualified names prefer a global, then a unique static. Ambiguous names
  are rejected with the qualified candidates listed.
- **Stack locals:** these have no fixed address and are out of scope.
