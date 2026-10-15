package symbols

import (
	"errors"
	"strings"
	"testing"
)

// The fixture is ../../testdata/fixture.c built by ../../testdata/build.sh with TI's
// C2000 compiler. Expected offsets follow C28x layout: 16-bit units, 32-bit
// values aligned to even addresses.
func TestFixtureLifecycle(t *testing.T) {
	file, err := Open("../../testdata/fixture-dwarf3.out")
	if err != nil {
		t.Fatal(err)
	}
	if file.UnitBits != 16 {
		t.Fatalf("UnitBits = %d, want 16 for C28x", file.UnitBits)
	}

	// Every fixed-address variable is found, with its scope.
	scopes := map[string]Scope{}
	for _, variable := range file.Variables {
		scopes[variable.QualifiedName()] = variable.Scope
	}
	for name, scope := range map[string]Scope{
		"g_block": ScopeGlobal, "g_plain": ScopeGlobal, "g_table": ScopeGlobal, "g_shared": ScopeGlobal,
		"fixture.c::s_counter": ScopeFile, "fixture_tick::s_calls": ScopeFunction,
	} {
		if got, ok := scopes[name]; !ok || got != scope {
			t.Errorf("variable %s: scope %v, present %v; want %v", name, got, ok, scope)
		}
	}

	block, err := file.Lookup("g_block")
	if err != nil {
		t.Fatal(err)
	}
	if !block.Type.Volatile || block.Type.Name != "block_t" {
		t.Errorf("g_block type %s: want volatile block_t (through TI's vendor tag)", block.Type)
	}
	cases := []struct {
		path      string
		offset    uint64
		size      int
		kind      Kind
		bitOffset int
		bitSize   int
	}{
		{"g_block.count", 0, 1, KindBase, 0, 0},
		{"g_block.total", 2, 2, KindBase, 0, 0},
		{"g_block.stamp", 6, 4, KindBase, 0, 0},
		{"g_block.cal[2].offset", 20, 2, KindBase, 0, 0},
		{"g_block.grid[1][2]", 32, 2, KindBase, 0, 0},
		{"g_block.grid[1]", 28, 6, KindArray, 0, 0},
		{"g_block.bits.low", 34, 1, KindBase, 0, 3},
		{"g_block.bits.mid", 34, 1, KindBase, 3, 5},
		{"g_block.bits.high", 34, 1, KindBase, 8, 8},
		{"g_block.word.value", 36, 2, KindBase, 0, 0},
		{"g_block.mode", 38, 1, KindEnum, 0, 0},
		{"g_block.ptr", 40, 2, KindPointer, 0, 0},
	}
	for _, c := range cases {
		location, err := file.Lookup(c.path)
		if err != nil {
			t.Errorf("%s: %v", c.path, err)
			continue
		}
		if location.Address != block.Address+c.offset || location.Type.Size != c.size || location.Type.Kind != c.kind ||
			location.BitOffset != c.bitOffset || location.BitSize != c.bitSize {
			t.Errorf("%s: +%d size %d %v bits %d:%d; want +%d size %d %v bits %d:%d", c.path,
				location.Address-block.Address, location.Type.Size, location.Type.Kind, location.BitOffset, location.BitSize,
				c.offset, c.size, c.kind, c.bitOffset, c.bitSize)
		}
	}
	for _, path := range []string{"fixture.c::s_counter", "s_counter", "fixture_tick::s_calls", "g_shared.gain"} {
		if _, err := file.Lookup(path); err != nil {
			t.Errorf("%s: %v", path, err)
		}
	}
	for path, want := range map[string]string{
		"g_block.nope":    "no field",
		"g_block.cal[3]":  "out of range",
		"g_block.count.x": "non-struct",
		"missing":         "no variable",
	} {
		if _, err := file.Lookup(path); err == nil || !strings.Contains(err.Error(), want) {
			t.Errorf("%s: error %v, want %q", path, err, want)
		}
	}

	// Leaves cover every scalar, including both union views and bitfields.
	leaves, err := file.Leaves("g_block")
	if err != nil {
		t.Fatal(err)
	}
	if len(leaves) != 24 {
		t.Errorf("g_block has %d leaves, want 24", len(leaves))
	}

	// Values: C28x stores the low 16-bit word first.
	value := lookup(t, file, "g_block.cal[0].gain")
	units, err := value.Encode(1.5, nil)
	if err != nil || len(units) != 2 || units[0] != 0x0000 || units[1] != 0x3FC0 {
		t.Fatalf("encode 1.5 = %x, %v", units, err)
	}
	if decoded, _ := value.Decode(units); decoded != 1.5 {
		t.Errorf("decode = %v", decoded)
	}
	delta := lookup(t, file, "g_block.delta")
	if decoded, _ := delta.Decode([]uint64{0xFFFE}); decoded != int64(-2) {
		t.Errorf("signed decode = %v", decoded)
	}
	mid := lookup(t, file, "g_block.bits.mid")
	units, err = mid.Encode(int64(31), []uint64{0x8007})
	if err != nil || units[0] != 0x80FF {
		t.Fatalf("bitfield encode = %x, %v", units, err)
	}
	if decoded, _ := mid.Decode(units); decoded != uint64(31) {
		t.Errorf("bitfield decode = %v", decoded)
	}
	if _, err := mid.Encode(int64(1), nil); err == nil {
		t.Error("bitfield encode without current units succeeded")
	}
}

// TI's compiler puts DWARF 4 types in type units, which are skipped: Open
// still succeeds (libraries may be DWARF 4 inside a DWARF 3 image) and
// lookups explain the fix.
func TestTypeUnitsSkipped(t *testing.T) {
	file, err := Open("../../testdata/fixture-dwarf4.out")
	if err != nil {
		t.Fatal(err)
	}
	if len(file.Variables) != 0 || len(file.Untyped) != 6 {
		t.Fatalf("%d typed, %d untyped variables; want 0 and 6", len(file.Variables), len(file.Untyped))
	}
	_, err = file.Lookup("g_block.count")
	if !errors.Is(err, ErrTypeUnit) || !strings.Contains(err.Error(), "dwarf_version=3") {
		t.Fatalf("lookup in type unit: %v, want ErrTypeUnit with a dwarf_version=3 hint", err)
	}
}

func lookup(t *testing.T, file *File, path string) Location {
	t.Helper()
	location, err := file.Lookup(path)
	if err != nil {
		t.Fatal(err)
	}
	return location
}
