// Command symdump prints the layout listing that the Rust port compares
// against (see Image::dump in src/symbols/dump.rs):
//
//	symdump app.out
package main

import (
	"fmt"
	"os"

	"github.com/tomrford/tiny-hil/symbols"
)

func main() {
	if len(os.Args) != 2 {
		fmt.Fprintln(os.Stderr, "usage: symdump <executable.out>")
		os.Exit(2)
	}
	file, err := symbols.Open(os.Args[1])
	if err != nil {
		fmt.Fprintln(os.Stderr, "symdump:", err)
		os.Exit(1)
	}
	for _, variable := range file.Variables {
		scope := map[symbols.Scope]string{symbols.ScopeGlobal: "global", symbols.ScopeFile: "file", symbols.ScopeFunction: "function"}[variable.Scope]
		name := variable.QualifiedName()
		fmt.Printf("var %s\t%s\t%#x\t%d", name, scope, variable.Address, variable.Type.Size)
		if variable.Overlaid {
			fmt.Print("\toverlaid")
		}
		fmt.Println()
		leaves, err := file.Leaves(name)
		if err != nil {
			fmt.Fprintln(os.Stderr, "symdump:", err)
			os.Exit(1)
		}
		for _, leaf := range leaves {
			class := "pointer"
			switch {
			case leaf.Type.Kind == symbols.KindEnum:
				class = "enum"
			case leaf.Type.Kind == symbols.KindBase:
				class = [...]string{"unsigned", "signed", "float", "bool"}[leaf.Type.Encoding]
			}
			fmt.Printf("  %s\t%#x\t%d\t%d:%d\t%s\n", leaf.Path, leaf.Address, leaf.Type.Size, leaf.BitOffset, leaf.BitSize, class)
		}
	}
	for _, name := range file.Untyped {
		fmt.Printf("skip %s\n", name)
	}
}
