package symbols

import (
	"debug/dwarf"
	"errors"
	"fmt"
	"math"
	"strconv"
	"strings"
)

// ErrTypeUnit reports a type held in a DWARF type unit (.debug_types).
// Precompiled libraries, such as TI's runtime, may use them even when the
// project builds with DWARF 3.
var ErrTypeUnit = errors.New("symbols: DWARF type units are not supported, build with --symdebug:dwarf_version=3")

// Kind classifies a Type.
type Kind int

const (
	KindVoid Kind = iota
	KindBase
	KindEnum
	KindPointer
	KindStruct
	KindUnion
	KindArray
	KindFunc
)

var kindNames = [...]string{"void", "base", "enum", "pointer", "struct", "union", "array", "func"}

func (kind Kind) String() string { return kindNames[kind] }

// Encoding is how a base type's bits are interpreted.
type Encoding int

const (
	EncodingUnsigned Encoding = iota
	EncodingSigned
	EncodingFloat
	EncodingBool
)

// Type is a C type. Typedef names are kept in Name; qualifiers are flags.
type Type struct {
	Kind     Kind
	Name     string
	Size     int // addressable units
	Encoding Encoding
	Volatile bool
	Const    bool
	// Elem is the pointee (pointer) or element (array). Multi-dimensional
	// arrays are arrays of arrays.
	Elem        *Type
	Len         int
	Fields      []Field
	Enumerators []Enumerator
}

// Field is a struct or union member.
type Field struct {
	Name   string
	Offset int // addressable units from the start of the aggregate
	Type   *Type
	// BitSize is non-zero for bitfields; BitOffset then counts from the least
	// significant bit of the value at Offset (Type.Size units wide).
	BitOffset int
	BitSize   int
}

// Enumerator is one named enum value.
type Enumerator struct {
	Name  string
	Value int64
}

// Scalar reports whether values of the type are read and written whole.
func (t *Type) Scalar() bool {
	return t.Kind == KindBase || t.Kind == KindEnum || t.Kind == KindPointer
}

func (t *Type) String() string {
	var b strings.Builder
	if t.Const {
		b.WriteString("const ")
	}
	if t.Volatile {
		b.WriteString("volatile ")
	}
	switch {
	case t.Kind == KindPointer:
		b.WriteString(t.Elem.String() + " *")
	case t.Kind == KindArray:
		inner := t
		var dims strings.Builder
		for inner.Kind == KindArray {
			dims.WriteString("[" + strconv.Itoa(inner.Len) + "]")
			inner = inner.Elem
		}
		b.WriteString(inner.String() + dims.String())
	case t.Name != "":
		b.WriteString(t.Name)
	default:
		b.WriteString(t.Kind.String())
	}
	return b.String()
}

// typeBuilder turns DWARF type entries into Types, memoised by offset.
type typeBuilder struct {
	entries  map[dwarf.Offset]*node
	types    map[dwarf.Offset]*Type
	unitBits int
	// pointerSize applies when a pointer entry has no DW_AT_byte_size, as with
	// TI's compilers.
	pointerSize int
}

type node struct {
	entry    *dwarf.Entry
	children []*node
}

func (builder *typeBuilder) typeOf(entry *dwarf.Entry) (*Type, error) {
	switch ref := entry.Val(dwarf.AttrType).(type) {
	case nil:
		return &Type{Kind: KindVoid, Name: "void"}, nil
	case dwarf.Offset:
		return builder.build(ref)
	case uint64:
		return nil, fmt.Errorf("%w (signature 0x%x)", ErrTypeUnit, ref)
	default:
		return nil, fmt.Errorf("symbols: unsupported type reference %T", ref)
	}
}

func (builder *typeBuilder) build(offset dwarf.Offset) (*Type, error) {
	if t, ok := builder.types[offset]; ok {
		return t, nil
	}
	n := builder.entries[offset]
	if n == nil {
		return nil, fmt.Errorf("symbols: no type entry at 0x%x", offset)
	}
	t := &Type{}
	// Registered before recursing so self-referential structs terminate.
	builder.types[offset] = t
	entry := n.entry
	t.Name, _ = entry.Val(dwarf.AttrName).(string)
	if size, ok := entry.Val(dwarf.AttrByteSize).(int64); ok {
		t.Size = int(size)
	}
	switch entry.Tag {
	case dwarf.TagBaseType:
		t.Kind = KindBase
		switch encoding, _ := entry.Val(dwarf.AttrEncoding).(int64); encoding {
		case 0x2: // DW_ATE_boolean
			t.Encoding = EncodingBool
		case 0x4: // DW_ATE_float
			t.Encoding = EncodingFloat
		case 0x5, 0x6: // DW_ATE_signed, DW_ATE_signed_char
			t.Encoding = EncodingSigned
		default:
			t.Encoding = EncodingUnsigned
		}
	case dwarf.TagTypedef, dwarf.TagConstType, dwarf.TagVolatileType, dwarf.TagRestrictType:
		inner, err := builder.typeOf(entry)
		if err != nil {
			return nil, err
		}
		name := t.Name
		*t = *inner
		switch entry.Tag {
		case dwarf.TagTypedef:
			t.Name = name
		case dwarf.TagConstType:
			t.Const = true
		case dwarf.TagVolatileType:
			t.Volatile = true
		}
	case dwarf.TagPointerType:
		t.Kind = KindPointer
		if t.Size == 0 {
			t.Size = builder.pointerSize
		}
		elem, err := builder.typeOf(entry)
		if err != nil {
			return nil, err
		}
		t.Elem = elem
	case dwarf.TagStructType, dwarf.TagUnionType:
		t.Kind = KindStruct
		if entry.Tag == dwarf.TagUnionType {
			t.Kind = KindUnion
		}
		for _, child := range n.children {
			if child.entry.Tag != dwarf.TagMember {
				continue
			}
			field, err := builder.field(child.entry)
			if err != nil {
				return nil, err
			}
			t.Fields = append(t.Fields, field)
		}
	case dwarf.TagArrayType:
		elem, err := builder.typeOf(entry)
		if err != nil {
			return nil, err
		}
		var lens []int
		for _, child := range n.children {
			if child.entry.Tag != dwarf.TagSubrangeType {
				continue
			}
			if count, ok := child.entry.Val(dwarf.AttrCount).(int64); ok {
				lens = append(lens, int(count))
			} else if upper, ok := child.entry.Val(dwarf.AttrUpperBound).(int64); ok {
				lens = append(lens, int(upper)+1)
			} else {
				lens = append(lens, 0) // flexible or unknown bound
			}
		}
		// Innermost dimension first, so a[i][j] is an array of arrays.
		for i := len(lens) - 1; i > 0; i-- {
			elem = &Type{Kind: KindArray, Elem: elem, Len: lens[i], Size: lens[i] * elem.Size}
		}
		t.Kind, t.Elem, t.Len, t.Size = KindArray, elem, lens[0], lens[0]*elem.Size
	case dwarf.TagEnumerationType:
		t.Kind = KindEnum
		for _, child := range n.children {
			if child.entry.Tag != dwarf.TagEnumerator {
				continue
			}
			name, _ := child.entry.Val(dwarf.AttrName).(string)
			value, _ := child.entry.Val(dwarf.AttrConstValue).(int64)
			t.Enumerators = append(t.Enumerators, Enumerator{name, value})
		}
	case dwarf.TagSubroutineType:
		t.Kind = KindFunc
	default:
		if entry.Tag < 0x4080 { // DW_TAG_lo_user
			return nil, fmt.Errorf("symbols: unsupported type tag %v at 0x%x", entry.Tag, offset)
		}
		// TI vendor tags wrap a real type like a qualifier.
		inner, err := builder.typeOf(entry)
		if err != nil {
			return nil, err
		}
		*t = *inner
	}
	return t, nil
}

func (builder *typeBuilder) field(entry *dwarf.Entry) (Field, error) {
	field := Field{}
	field.Name, _ = entry.Val(dwarf.AttrName).(string)
	switch location := entry.Val(dwarf.AttrDataMemberLoc).(type) {
	case int64:
		field.Offset = int(location)
	case []byte: // DWARF 2 style: DW_OP_plus_uconst <uleb128>
		if len(location) < 2 || location[0] != 0x23 {
			return field, fmt.Errorf("symbols: unsupported member location for %q", field.Name)
		}
		field.Offset = int(uleb128(location[1:]))
	}
	t, err := builder.typeOf(entry)
	if err != nil {
		return field, err
	}
	field.Type = t
	if bitSize, ok := entry.Val(dwarf.AttrBitSize).(int64); ok {
		field.BitSize = int(bitSize)
		if dataBitOffset, ok := entry.Val(dwarf.AttrDataBitOffset).(int64); ok {
			// DWARF 4: from the start of the aggregate. Normalised to an offset
			// from the storage unit at Offset, which unitBits later applies.
			field.BitOffset = int(dataBitOffset) - field.Offset*builder.unitBits
		} else if bitOffset, ok := entry.Val(dwarf.AttrBitOffset).(int64); ok {
			// DWARF 2/3: from the most significant bit of the storage unit.
			storage := t.Size
			if size, ok := entry.Val(dwarf.AttrByteSize).(int64); ok {
				storage = int(size)
			}
			field.BitOffset = storage*builder.unitBits - int(bitOffset) - field.BitSize
		}
	}
	return field, nil
}

func uleb128(data []byte) uint64 {
	var value uint64
	for i, b := range data {
		value |= uint64(b&0x7f) << (7 * i)
		if b&0x80 == 0 {
			break
		}
	}
	return value
}

// Decode interprets units (one value per addressable unit, as read from
// memory, lowest address first) as a value of the location's type. Integers
// decode to int64 or uint64, floats to float64, bools to bool.
func (location Location) Decode(units []uint64) (any, error) {
	t := location.Type
	if !t.Scalar() {
		return nil, fmt.Errorf("symbols: %s: %s is not a scalar", location.Path, t)
	}
	if len(units) != t.Size {
		return nil, fmt.Errorf("symbols: %s: need %d units, got %d", location.Path, t.Size, len(units))
	}
	raw := assemble(units, location.unitBits)
	bits := t.Size * location.unitBits
	if location.BitSize != 0 {
		raw = raw >> location.BitOffset & (1<<location.BitSize - 1)
		bits = location.BitSize
	}
	switch {
	case t.Kind == KindBase && t.Encoding == EncodingFloat:
		switch bits {
		case 32:
			return float64(math.Float32frombits(uint32(raw))), nil
		case 64:
			return math.Float64frombits(raw), nil
		}
		return nil, fmt.Errorf("symbols: %s: unsupported %d-bit float", location.Path, bits)
	case t.Kind == KindBase && t.Encoding == EncodingBool:
		return raw != 0, nil
	case t.Kind == KindBase && t.Encoding == EncodingSigned, t.Kind == KindEnum:
		// C enums are int-typed, so they sign-extend like signed integers.
		if bits < 64 && raw&(1<<(bits-1)) != 0 {
			raw |= ^uint64(0) << bits
		}
		return int64(raw), nil
	default:
		return raw, nil
	}
}

// Encode returns the units to write for value. For bitfields, current must
// hold the storage units as last read, so neighbouring fields are preserved;
// otherwise current may be nil. value is a bool, an integer or a float64.
func (location Location) Encode(value any, current []uint64) ([]uint64, error) {
	t := location.Type
	if !t.Scalar() {
		return nil, fmt.Errorf("symbols: %s: %s is not a scalar", location.Path, t)
	}
	bits := t.Size * location.unitBits
	if location.BitSize != 0 {
		bits = location.BitSize
	}
	var raw uint64
	switch v := value.(type) {
	case bool:
		if v {
			raw = 1
		}
	case int:
		raw = uint64(v)
	case int64:
		raw = uint64(v)
	case uint64:
		raw = v
	case float64:
		if t.Encoding == EncodingFloat && t.Kind == KindBase {
			switch bits {
			case 32:
				raw = uint64(math.Float32bits(float32(v)))
			case 64:
				raw = math.Float64bits(v)
			default:
				return nil, fmt.Errorf("symbols: %s: unsupported %d-bit float", location.Path, bits)
			}
		} else {
			if v != math.Trunc(v) {
				return nil, fmt.Errorf("symbols: %s: %v is not an integer", location.Path, v)
			}
			raw = uint64(int64(v))
		}
	default:
		return nil, fmt.Errorf("symbols: %s: unsupported value %T", location.Path, value)
	}
	if bits < 64 {
		raw &= 1<<bits - 1
	}
	if location.BitSize != 0 {
		if len(current) != t.Size {
			return nil, fmt.Errorf("symbols: %s: bitfield write needs the current %d units", location.Path, t.Size)
		}
		mask := uint64(1<<location.BitSize-1) << location.BitOffset
		raw = assemble(current, location.unitBits)&^mask | raw<<location.BitOffset
	}
	units := make([]uint64, t.Size)
	unitMask := uint64(1)<<location.unitBits - 1
	for i := range units {
		units[i] = raw >> (i * location.unitBits) & unitMask
	}
	return units, nil
}

func assemble(units []uint64, unitBits int) uint64 {
	var raw uint64
	for i := len(units) - 1; i >= 0; i-- {
		raw = raw<<unitBits | units[i]&(1<<unitBits-1)
	}
	return raw
}
