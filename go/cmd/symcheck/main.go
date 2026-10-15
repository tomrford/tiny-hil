// Command symcheck cross-checks the symbols package against DSLite's own
// expression evaluator on a real target: for every scalar leaf of every
// fixed-address variable it compares address and size, then compares values
// decoded from raw memory with DSLite's typed evaluation.
//
//	symcheck -ccxml board.ccxml -program app.out [-core CPU1] [-load] [-write]
//
// -load loads the program first (use a RAM-resident build to leave flash
// alone). -write also writes test patterns to integer leaves and checks that
// DSLite reads back what Encode produced; only use it on a disposable image.
//
// Floating-point leaves are excluded from DSLite value evaluation: DSLite
// 21.0 never answers scripting.expressions.evaluate for float variables.
package main

import (
	"context"
	"flag"
	"fmt"
	"os"
	"strconv"
	"strings"
	"sync"
	"time"

	"github.com/tomrford/tiny-hil/dslite"
	"github.com/tomrford/tiny-hil/symbols"
)

func main() {
	ccxml := flag.String("ccxml", "", "target configuration")
	program := flag.String("program", "", "ELF executable with DWARF")
	coreName := flag.String("core", "", "core name or suffix (default: first debug core)")
	dslitePath := flag.String("dslite", "", "DSLite executable (default: newest CCS install)")
	load := flag.Bool("load", false, "load the program before checking")
	write := flag.Bool("write", false, "also write test patterns to integer leaves")
	flag.Parse()
	if *ccxml == "" || *program == "" {
		flag.Usage()
		os.Exit(2)
	}
	if err := run(*ccxml, *program, *coreName, *dslitePath, *load, *write); err != nil {
		fmt.Fprintln(os.Stderr, "symcheck:", err)
		os.Exit(1)
	}
}

func run(ccxml, program, coreName, dslitePath string, load, write bool) error {
	file, err := symbols.Open(program)
	if err != nil {
		return err
	}
	// DSLite only evaluates function-scope variables while stopped in that
	// function, so those are counted but not cross-checked.
	var leaves []symbols.Location
	functionScope := 0
	for _, variable := range file.Variables {
		if variable.Scope == symbols.ScopeFunction {
			functionScope++
			continue
		}
		expanded, err := file.Leaves(variable.QualifiedName())
		if err != nil {
			return err
		}
		leaves = append(leaves, expanded...)
	}
	fmt.Printf("%d variables (%d function-scope and %d in type units not checked), %d scalar leaves\n",
		len(file.Variables), functionScope, len(file.Untyped), len(leaves))

	ctx := context.Background()
	if dslitePath == "" {
		if dslitePath, err = dslite.Locate(); err != nil {
			return err
		}
	}
	process, err := dslite.Start(ctx, dslitePath)
	if err != nil {
		return err
	}
	defer process.Close()
	debugger, err := dslite.Open(ctx, process.Port)
	if err != nil {
		return err
	}
	cores, err := debugger.Configure(ctx, ccxml)
	if err != nil {
		return err
	}
	if coreName == "" {
		coreName = cores.Cores[0]
	}
	core, err := debugger.OpenCore(ctx, coreName)
	if err != nil {
		return err
	}
	if err := core.Connect(ctx); err != nil {
		return err
	}
	defer core.Disconnect(context.Background())
	if load {
		err = core.LoadProgram(ctx, program)
	} else {
		err = core.LoadSymbols(ctx, program)
	}
	if err != nil {
		return err
	}
	if halted, _ := core.IsHalted(ctx); !halted {
		if err := core.Halt(ctx); err != nil {
			return err
		}
	}

	// Addresses and sizes, pipelined. DSLite cannot take the address of a
	// bitfield, so bitfields are covered by the value checks instead.
	type answer struct {
		address, size any
		err           error
	}
	answers := make([]answer, len(leaves))
	limit := make(chan struct{}, 32)
	var wg sync.WaitGroup
	start := time.Now()
	for i, leaf := range leaves {
		if leaf.BitSize != 0 {
			continue
		}
		limit <- struct{}{}
		wg.Go(func() {
			defer func() { <-limit }()
			expression := dsliteExpression(leaf.Path)
			address, err := evaluate(ctx, core, "&("+expression+")")
			if err != nil {
				answers[i].err = err
				return
			}
			size, err := evaluate(ctx, core, "sizeof("+expression+")")
			answers[i] = answer{address, size, err}
		})
	}
	wg.Wait()
	checked, failed := 0, 0
	for i, leaf := range leaves {
		if leaf.BitSize != 0 {
			continue
		}
		checked++
		a := answers[i]
		address, _ := strconv.ParseUint(fmt.Sprint(a.address), 0, 64)
		size, _ := strconv.Atoi(fmt.Sprint(a.size))
		if a.err != nil || address != leaf.Address || size != leaf.Type.Size {
			failed++
			report(failed, "layout", leaf.Path, fmt.Sprintf("symbols 0x%x/%d, dslite %v/%v %v", leaf.Address, leaf.Type.Size, a.address, a.size, a.err))
		}
	}
	fmt.Printf("layout: %d/%d match in %v\n", checked-failed, checked, time.Since(start).Round(time.Millisecond))

	// Values, sequentially: the target is halted, so memory is stable.
	matched, mismatched := 0, 0
	for _, leaf := range leaves {
		if leaf.Type.Kind == symbols.KindBase && leaf.Type.Encoding == symbols.EncodingFloat {
			continue
		}
		if write {
			current, err := core.Read(ctx, leaf.Address, leaf.Type.Size, file.UnitBits)
			if err != nil {
				return err
			}
			pattern := int64(0x5A5A5A5A5A5A5A5A) >> (64 - leaf.Type.Size*file.UnitBits)
			if leaf.BitSize != 0 {
				pattern = int64(1)<<(leaf.BitSize-1) | 1
			}
			units, err := leaf.Encode(pattern, current)
			if err != nil {
				return err
			}
			if err := core.Write(ctx, leaf.Address, units, file.UnitBits); err != nil {
				return err
			}
		}
		units, err := core.Read(ctx, leaf.Address, leaf.Type.Size, file.UnitBits)
		if err != nil {
			return err
		}
		mine, err := leaf.Decode(units)
		if err != nil {
			return err
		}
		theirs, err := evaluate(ctx, core, dsliteExpression(leaf.Path))
		if err != nil {
			return fmt.Errorf("%s: %w", leaf.Path, err)
		}
		if equalNumbers(mine, theirs) {
			matched++
		} else {
			mismatched++
			report(mismatched, "value", leaf.Path, fmt.Sprintf("symbols %v, dslite %v", mine, theirs))
		}
	}
	fmt.Printf("values: %d/%d match (floats skipped)\n", matched, matched+mismatched)
	if failed+mismatched > 0 {
		return fmt.Errorf("%d layout and %d value mismatches", failed, mismatched)
	}
	return nil
}

// dsliteExpression turns a file static ("file.c::name") into DSLite's
// scoped form ('file.c'::name). DSLite has no form for function statics,
// which are not checked.
func dsliteExpression(path string) string {
	if owner, rest, ok := strings.Cut(path, "::"); ok {
		return "'" + owner + "'::" + rest
	}
	return path
}

// evaluate bounds each call: a DSLite request that never answers otherwise
// stalls the check, and many abandoned requests have crashed DSLite.
func evaluate(ctx context.Context, core *dslite.Core, expression string) (any, error) {
	ctx, cancel := context.WithTimeout(ctx, 5*time.Second)
	defer cancel()
	return core.Evaluate(ctx, expression)
}

func equalNumbers(mine, theirs any) bool {
	a, err1 := strconv.ParseFloat(fmt.Sprint(mine), 64)
	b, err2 := strconv.ParseFloat(fmt.Sprint(theirs), 64)
	if mine == true {
		a, err1 = 1, nil
	} else if mine == false {
		a, err1 = 0, nil
	}
	return err1 == nil && err2 == nil && a == b
}

func report(count int, kind, path, detail string) {
	if count <= 10 {
		fmt.Printf("  %s mismatch %s: %s\n", kind, path, detail)
	}
}
