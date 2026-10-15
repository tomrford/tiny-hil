package dslite

import (
	"context"
	"os"
	"slices"
	"strconv"
	"sync"
	"testing"
	"time"
)

// TestHardware runs against a real probe and target. It is skipped unless
// DSLITE_CCXML and DSLITE_PROGRAM are set.
//
//	DSLITE_CCXML    target configuration (.ccxml)
//	DSLITE_PROGRAM  executable (.out) built for the target
//	DSLITE_CORE     core name or suffix (default: first debug core)
//	DSLITE_PATH     DSLite executable (default: Locate)
//	DSLITE_FLASH    "1" to load the program; otherwise only its symbols
//	DSLITE_PROBE    address to read while running (default: entry of RAM)
//	DSLITE_SCRATCH  unused RAM address for write/read-back checks
func TestHardware(t *testing.T) {
	ccxml, program := os.Getenv("DSLITE_CCXML"), os.Getenv("DSLITE_PROGRAM")
	if ccxml == "" || program == "" {
		t.Skip("DSLITE_CCXML and DSLITE_PROGRAM not set")
	}
	ctx, cancel := context.WithTimeout(context.Background(), 2*time.Minute)
	defer cancel()
	path := os.Getenv("DSLITE_PATH")
	if path == "" {
		var err error
		if path, err = Locate(); err != nil {
			t.Fatal(err)
		}
	}
	timed := func(label string, fn func() error) {
		t.Helper()
		start := time.Now()
		if err := fn(); err != nil {
			t.Fatalf("%s: %v", label, err)
		}
		t.Logf("%-28s %8.1f ms", label, float64(time.Since(start).Microseconds())/1000)
	}

	var process *Process
	timed("start DSLite", func() (err error) { process, err = Start(ctx, path); return })
	defer process.Close()
	debugger, err := Open(ctx, process.Port)
	if err != nil {
		t.Fatal(err)
	}
	defer debugger.Close()
	version, err := debugger.Version(ctx)
	if err != nil {
		t.Fatal(err)
	}
	t.Logf("DSLite %s at %s", version.Version, path)
	var cores Cores
	timed("configure", func() (err error) { cores, err = debugger.Configure(ctx, ccxml); return })
	name := os.Getenv("DSLITE_CORE")
	if name == "" {
		name = cores.Cores[0]
	}
	core, err := debugger.OpenCore(ctx, name)
	if err != nil {
		t.Fatal(err)
	}
	defer core.Close()
	timed("connect", func() error { return core.Connect(ctx) })
	defer core.Disconnect(context.Background())
	if os.Getenv("DSLITE_FLASH") == "1" {
		timed("load program", func() error { return core.LoadProgram(ctx, program) })
	} else {
		timed("load symbols", func() error { return core.LoadSymbols(ctx, program) })
		timed("reset + restart", func() error {
			if err := core.Reset(ctx); err != nil {
				return err
			}
			return core.Restart(ctx)
		})
	}

	probe := envAddress(t, "DSLITE_PROBE", 0)
	timed("run", func() error { return core.Run(ctx) })
	time.Sleep(200 * time.Millisecond)
	if halted, err := core.IsHalted(ctx); err != nil || halted {
		t.Fatalf("expected running target: halted=%v err=%v", halted, err)
	}

	bench := func(label string, n int, op func(i int) error) {
		t.Helper()
		start := time.Now()
		for i := range n {
			if err := op(i); err != nil {
				t.Fatalf("%s: %v", label, err)
			}
		}
		t.Logf("%-28s %8.2f ms/op (n=%d)", label, float64(time.Since(start).Microseconds())/1000/float64(n), n)
	}
	pipelined := func(label string, n int, op func(i int) error) {
		t.Helper()
		var wg sync.WaitGroup
		errs := make([]error, n)
		start := time.Now()
		for i := range n {
			wg.Go(func() { errs[i] = op(i) })
		}
		wg.Wait()
		elapsed := time.Since(start)
		if err := errorsFirst(errs); err != nil {
			t.Fatalf("%s: %v", label, err)
		}
		t.Logf("%-28s %8.2f ms/op (n=%d, pipelined)", label, float64(elapsed.Microseconds())/1000/float64(n), n)
	}
	readOne := func(int) error { _, err := core.ReadOne(ctx, probe, 16); return err }
	bench("running readOne", 20, readOne)
	pipelined("running readOne", 50, readOne)
	bench("running read 1024 words", 5, func(int) error {
		values, err := core.Read(ctx, probe, 1024, 16)
		if err == nil && len(values) != 1024 {
			t.Fatalf("read %d values", len(values))
		}
		return err
	})

	if scratch := envAddress(t, "DSLITE_SCRATCH", ^uint64(0)); scratch != ^uint64(0) {
		pipelined("running write 1 word", 50, func(i int) error {
			return core.Write(ctx, scratch+uint64(i%16), []uint64{uint64(i)}, 16)
		})
		want := []uint64{0x1234, 0xBEEF, 0x0001, 0xFFFF}
		if err := core.Write(ctx, scratch, want, 16); err != nil {
			t.Fatal(err)
		}
		got, err := core.Read(ctx, scratch, len(want), 16)
		if err != nil || !slices.Equal(got, want) {
			t.Fatalf("read-back %x, want %x (err %v)", got, want, err)
		}
	}
	timed("halt", func() error { return core.Halt(ctx) })
}

func envAddress(t *testing.T, key string, fallback uint64) uint64 {
	t.Helper()
	value := os.Getenv(key)
	if value == "" {
		return fallback
	}
	address, err := strconv.ParseUint(value, 0, 64)
	if err != nil {
		t.Fatalf("%s: %v", key, err)
	}
	return address
}

func errorsFirst(errs []error) error {
	for _, err := range errs {
		if err != nil {
			return err
		}
	}
	return nil
}
