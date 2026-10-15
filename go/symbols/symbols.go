package symbols

import (
	"debug/dwarf"
	"debug/elf"
	"encoding/binary"
	"errors"
	"fmt"
	"path/filepath"
	"slices"
	"strconv"
	"strings"
)

// Scope is where a variable is visible in C.
type Scope int

const (
	ScopeGlobal Scope = iota
	ScopeFile
	ScopeFunction
)

// Variable is a variable with a fixed address.
type Variable struct {
	Name  string
	Scope Scope
	// Owner is the source file base name (ScopeFile) or the function name
	// (ScopeFunction).
	Owner   string
	Address uint64
	Type    *Type
	// Overlaid marks function-scope variables that share their address with
	// another variable: compilers place locals of stackless cores (such as
	// the C2000 CLA) in an overlaid scratchpad, so the value is only
	// meaningful while that function runs.
	Overlaid bool
}

// QualifiedName is Name, prefixed with "owner::" for statics.
func (variable Variable) QualifiedName() string {
	if variable.Scope == ScopeGlobal {
		return variable.Name
	}
	return variable.Owner + "::" + variable.Name
}

// Location is a resolved path.
type Location struct {
	Path    string
	Address uint64
	Type    *Type
	// BitSize is non-zero for bitfields; see Field.
	BitOffset int
	BitSize   int

	unitBits int
}

// File holds the variables of one executable.
type File struct {
	// UnitBits is the width of an addressable unit: 16 on C28x, otherwise 8.
	UnitBits  int
	Variables []Variable
	// Untyped lists variables skipped because their type is in a DWARF type
	// unit (see ErrTypeUnit), by qualified name.
	Untyped []string
}

// Open reads the variables of an ELF executable built with DWARF.
func Open(path string) (*File, error) {
	executable, err := elf.Open(path)
	if err != nil {
		return nil, err
	}
	defer executable.Close()
	if executable.ByteOrder != binary.LittleEndian {
		return nil, errors.New("symbols: big-endian targets are not supported")
	}
	data, err := executable.DWARF()
	if err != nil {
		return nil, fmt.Errorf("symbols: %s has no usable DWARF (build with --symdebug:dwarf): %w", filepath.Base(path), err)
	}
	unitBits := 8
	if executable.Machine == elf.EM_TI_C2000 {
		unitBits = 16
	}
	addressSize := 4
	if executable.Class == elf.ELFCLASS64 {
		addressSize = 8
	}
	builder := &typeBuilder{
		entries:     map[dwarf.Offset]*node{},
		types:       map[dwarf.Offset]*Type{},
		unitBits:    unitBits,
		pointerSize: addressSize * 8 / unitBits,
	}

	type candidate struct {
		entry        *dwarf.Entry
		scope        Scope
		owner        string
		isDefinition bool
	}
	var candidates []candidate
	var stack []*node
	var unit string
	reader := data.Reader()
	for {
		entry, err := reader.Next()
		if err != nil {
			return nil, fmt.Errorf("symbols: %w", err)
		}
		if entry == nil {
			break
		}
		if entry.Tag == 0 {
			stack = stack[:len(stack)-1]
			continue
		}
		current := &node{entry: entry}
		builder.entries[entry.Offset] = current
		if len(stack) > 0 {
			parent := stack[len(stack)-1]
			parent.children = append(parent.children, current)
		}
		switch entry.Tag {
		case dwarf.TagCompileUnit:
			name, _ := entry.Val(dwarf.AttrName).(string)
			unit = filepath.Base(strings.ReplaceAll(name, `\`, "/"))
		case dwarf.TagVariable:
			c := candidate{entry: entry, scope: ScopeFile, owner: unit}
			if external, _ := entry.Val(dwarf.AttrExternal).(bool); external {
				c.scope, c.owner = ScopeGlobal, ""
			}
			for i := len(stack) - 1; i >= 0; i-- {
				if stack[i].entry.Tag == dwarf.TagSubprogram {
					c.scope = ScopeFunction
					c.owner, _ = stack[i].entry.Val(dwarf.AttrName).(string)
					break
				}
			}
			candidates = append(candidates, c)
		}
		if entry.Children {
			stack = append(stack, current)
		}
	}

	file := &File{UnitBits: unitBits}
	for _, c := range candidates {
		location, ok := c.entry.Val(dwarf.AttrLocation).([]byte)
		// Only DW_OP_addr <address>: a fixed address. Stack, register and
		// location-list variables have no stable address to poke.
		if !ok || len(location) != 1+addressSize || location[0] != 0x03 {
			continue
		}
		name, _ := c.entry.Val(dwarf.AttrName).(string)
		if name == "" {
			continue
		}
		var address uint64
		if addressSize == 8 {
			address = binary.LittleEndian.Uint64(location[1:])
		} else {
			address = uint64(binary.LittleEndian.Uint32(location[1:]))
		}
		variable := Variable{Name: name, Scope: c.scope, Owner: c.owner, Address: address}
		t, err := builder.typeOf(c.entry)
		if errors.Is(err, ErrTypeUnit) {
			file.Untyped = append(file.Untyped, variable.QualifiedName())
			continue
		}
		if err != nil {
			return nil, fmt.Errorf("symbols: %s: %w", name, err)
		}
		variable.Type = t
		file.Variables = append(file.Variables, variable)
	}

	byAddress := map[uint64]int{}
	for _, variable := range file.Variables {
		byAddress[variable.Address]++
	}
	for i := range file.Variables {
		variable := &file.Variables[i]
		variable.Overlaid = variable.Scope == ScopeFunction && byAddress[variable.Address] > 1
	}
	slices.SortStableFunc(file.Variables, func(a, b Variable) int {
		if a.Address != b.Address {
			if a.Address < b.Address {
				return -1
			}
			return 1
		}
		return strings.Compare(a.QualifiedName(), b.QualifiedName())
	})
	return file, nil
}

// Variable finds a variable by name or qualified name ("owner::name"). An
// unqualified name prefers a global, then a unique static.
func (file *File) Variable(name string) (Variable, error) {
	owner, base, qualified := strings.Cut(name, "::")
	if !qualified {
		base, owner = name, ""
	}
	var matches []Variable
	for _, variable := range file.Variables {
		if variable.Name != base {
			continue
		}
		if qualified && variable.Owner != owner {
			continue
		}
		if !qualified && variable.Scope == ScopeGlobal {
			return variable, nil
		}
		matches = append(matches, variable)
	}
	switch len(matches) {
	case 0:
		for _, untyped := range file.Untyped {
			if untyped == name || strings.HasSuffix(untyped, "::"+name) {
				return Variable{}, fmt.Errorf("%w: %q", ErrTypeUnit, name)
			}
		}
		return Variable{}, fmt.Errorf("symbols: no variable %q", name)
	case 1:
		return matches[0], nil
	}
	names := make([]string, len(matches))
	for i, match := range matches {
		names[i] = match.QualifiedName()
	}
	return Variable{}, fmt.Errorf("symbols: %q is ambiguous: %s", name, strings.Join(names, ", "))
}

// Lookup resolves a C path such as "block.cal[2].gain" or "tick::calls".
func (file *File) Lookup(path string) (Location, error) {
	rootEnd := strings.IndexAny(path, ".[")
	if owner, rest, ok := strings.Cut(path, "::"); ok {
		// Owners may contain dots (file names), so split after "::".
		end := strings.IndexAny(rest, ".[")
		if end < 0 {
			end = len(rest)
		}
		rootEnd = len(owner) + 2 + end
	}
	if rootEnd < 0 {
		rootEnd = len(path)
	}
	variable, err := file.Variable(path[:rootEnd])
	if err != nil {
		return Location{}, err
	}
	location := Location{Path: path, Address: variable.Address, Type: variable.Type, unitBits: file.UnitBits}
	rest := path[rootEnd:]
	for rest != "" {
		switch rest[0] {
		case '.':
			end := strings.IndexAny(rest[1:], ".[")
			if end < 0 {
				end = len(rest) - 1
			}
			name := rest[1 : 1+end]
			rest = rest[1+end:]
			if location.BitSize != 0 || (location.Type.Kind != KindStruct && location.Type.Kind != KindUnion) {
				return Location{}, fmt.Errorf("symbols: %s: .%s on non-struct %s", path, name, location.Type)
			}
			index := slices.IndexFunc(location.Type.Fields, func(field Field) bool { return field.Name == name })
			if index < 0 {
				return Location{}, fmt.Errorf("symbols: %s: %s has no field %q", path, location.Type, name)
			}
			field := location.Type.Fields[index]
			location.Address += uint64(field.Offset)
			location.Type = field.Type
			location.BitOffset, location.BitSize = field.BitOffset, field.BitSize
		case '[':
			end := strings.IndexByte(rest, ']')
			if end < 0 {
				return Location{}, fmt.Errorf("symbols: %s: unclosed [", path)
			}
			index, err := strconv.Atoi(strings.TrimSpace(rest[1:end]))
			rest = rest[end+1:]
			if err != nil {
				return Location{}, fmt.Errorf("symbols: %s: bad index: %w", path, err)
			}
			if location.Type.Kind != KindArray {
				return Location{}, fmt.Errorf("symbols: %s: index on non-array %s", path, location.Type)
			}
			if index < 0 || (location.Type.Len > 0 && index >= location.Type.Len) {
				return Location{}, fmt.Errorf("symbols: %s: index %d out of range [0,%d)", path, index, location.Type.Len)
			}
			location.Address += uint64(index * location.Type.Elem.Size)
			location.Type = location.Type.Elem
		default:
			return Location{}, fmt.Errorf("symbols: %s: unexpected %q", path, rest)
		}
	}
	return location, nil
}

// Leaves expands the value at path into its scalar members, in address order.
func (file *File) Leaves(path string) ([]Location, error) {
	root, err := file.Lookup(path)
	if err != nil {
		return nil, err
	}
	var leaves []Location
	var walk func(location Location)
	walk = func(location Location) {
		t := location.Type
		switch t.Kind {
		case KindStruct, KindUnion:
			for _, field := range t.Fields {
				walk(Location{
					Path:      location.Path + "." + field.Name,
					Address:   location.Address + uint64(field.Offset),
					Type:      field.Type,
					BitOffset: field.BitOffset,
					BitSize:   field.BitSize,
					unitBits:  location.unitBits,
				})
			}
		case KindArray:
			for i := range t.Len {
				walk(Location{
					Path:     location.Path + "[" + strconv.Itoa(i) + "]",
					Address:  location.Address + uint64(i*t.Elem.Size),
					Type:     t.Elem,
					unitBits: location.unitBits,
				})
			}
		case KindBase, KindEnum, KindPointer:
			leaves = append(leaves, location)
		}
	}
	walk(root)
	return leaves, nil
}
