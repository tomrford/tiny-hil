// Package symbols resolves C variable paths in a TI ELF executable to target
// addresses and types, using the executable's DWARF debug information.
//
// Every variable with a fixed address is visible: globals, file-scope statics
// and function-scope statics. Stack and register locals are not. Paths use C
// syntax from a variable: "block.cal[2].gain". Statics that share a name are
// qualified by their file or function: "timer.c::ticks", "tick::calls".
//
// Sizes and offsets are in target addressable units, as DWARF reports them:
// 16-bit words on C28x, bytes elsewhere. Multi-unit values are little-endian
// in units (the low word sits at the lower address on C28x).
//
// The type model is built from raw DWARF entries rather than debug/dwarf's
// Type, because TI's compiler wraps some types in vendor tags (0x4080) that
// debug/dwarf cannot see through. DWARF type units (.debug_types, emitted by
// cl2000 for --symdebug:dwarf_version=4) are not supported; build with
// --symdebug:dwarf_version=3.
package symbols
