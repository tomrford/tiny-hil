package dslite

import (
	"context"
	"encoding/json"
	"fmt"
	"path/filepath"
	"strings"
)

// Debugger is the root DSLite module: target configuration and core lookup.
type Debugger struct {
	conn *Conn
	port int
}

// Open connects to the root module of the DSLite server on port.
func Open(ctx context.Context, port int) (*Debugger, error) {
	conn, err := Dial(ctx, port, "")
	if err != nil {
		return nil, err
	}
	return &Debugger{conn: conn, port: port}, nil
}

// Conn returns the root connection, for commands without a typed wrapper.
func (debugger *Debugger) Conn() *Conn { return debugger.conn }

// Close closes the root connection. Cores opened from it stay open.
func (debugger *Debugger) Close() error { return debugger.conn.Close() }

// Version identifies the DSLite build.
type Version struct {
	Version  string `json:"version"`
	Major    int    `json:"major"`
	Minor    int    `json:"minor"`
	Revision int    `json:"revision"`
	Build    int    `json:"build"`
}

// Version reports the DSLite version. It fails on releases without the
// scripting API (before CCS 20).
func (debugger *Debugger) Version(ctx context.Context) (Version, error) {
	var version Version
	err := debugger.conn.CallInto(ctx, &version, "scripting.versionInfo")
	return version, err
}

// Cores lists the cores of a configured target by full name, such as
// "Texas Instruments XDS110 USB Debug Probe_0/C28xx_CPU1".
type Cores struct {
	Cores         []string `json:"cores"`
	NonDebugCores []string `json:"nonDebugCores"`
}

// Configure loads a target configuration (.ccxml) and returns its cores.
// Relative paths are resolved here: DSLite runs in its own directory.
func (debugger *Debugger) Configure(ctx context.Context, ccxml string) (Cores, error) {
	var cores Cores
	ccxml, err := filepath.Abs(ccxml)
	if err != nil {
		return cores, err
	}
	err = debugger.conn.CallInto(ctx, &cores, "scripting.configure", ccxml)
	return cores, err
}

// Deconfigure releases the current target configuration.
func (debugger *Debugger) Deconfigure(ctx context.Context) error {
	_, err := debugger.conn.Call(ctx, "scripting.deconfigure")
	return err
}

// OpenCore opens a session to the configured core whose full name equals or
// ends with name.
func (debugger *Debugger) OpenCore(ctx context.Context, name string) (*Core, error) {
	var cores Cores
	if err := debugger.conn.CallInto(ctx, &cores, "scripting.listCores"); err != nil {
		return nil, err
	}
	full := ""
	for _, core := range append(cores.Cores, cores.NonDebugCores...) {
		if core == name || strings.HasSuffix(core, "/"+name) {
			full = core
			break
		}
	}
	if full == "" {
		return nil, fmt.Errorf("dslite: no core %q in %v", name, cores.Cores)
	}
	var module struct {
		Port        int    `json:"port"`
		SubProtocol string `json:"subProtocol"`
	}
	if err := debugger.conn.CallInto(ctx, &module, "createSubModule", full); err != nil {
		return nil, err
	}
	conn, err := Dial(ctx, module.Port, module.SubProtocol)
	if err != nil {
		return nil, err
	}
	return &Core{Name: full, conn: conn}, nil
}

// Core is a debug session with one core. Addresses are in the target's
// addressable units (16-bit words on C28x); bitSize 0 uses the target word
// size.
type Core struct {
	Name string
	conn *Conn
}

// Conn returns the core connection, for commands without a typed wrapper.
func (core *Core) Conn() *Conn { return core.conn }

// Close closes the core session.
func (core *Core) Close() error { return core.conn.Close() }

func (core *Core) call(ctx context.Context, command string, args ...any) error {
	_, err := core.conn.Call(ctx, "scripting."+command, args...)
	return err
}

func (core *Core) callInto(ctx context.Context, out any, command string, args ...any) error {
	return core.conn.CallInto(ctx, out, "scripting."+command, args...)
}

// Connect attaches the debugger to the core.
func (core *Core) Connect(ctx context.Context) error { return core.call(ctx, "target.connect") }

// Disconnect detaches the debugger from the core.
func (core *Core) Disconnect(ctx context.Context) error { return core.call(ctx, "target.disconnect") }

// Reset resets the core with the default reset type.
func (core *Core) Reset(ctx context.Context) error { return core.call(ctx, "target.reset") }

// Restart sets the program counter to the loaded program's entry point.
func (core *Core) Restart(ctx context.Context) error { return core.call(ctx, "target.restart") }

// Run resumes the core and returns once it is running.
func (core *Core) Run(ctx context.Context) error { return core.call(ctx, "target.run", false) }

// Halt stops the core.
func (core *Core) Halt(ctx context.Context) error { return core.call(ctx, "target.halt") }

// WaitForHalt blocks until the core halts, e.g. on a breakpoint.
func (core *Core) WaitForHalt(ctx context.Context) error {
	return core.call(ctx, "target.waitForHalt")
}

// IsHalted reports whether the core is halted.
func (core *Core) IsHalted(ctx context.Context) (bool, error) {
	var halted bool
	err := core.callInto(ctx, &halted, "target.isHalted")
	return halted, err
}

// LoadProgram loads an executable (programming flash where needed) and its
// symbols, leaving the program counter at its entry point.
func (core *Core) LoadProgram(ctx context.Context, path string) error {
	path, err := filepath.Abs(path)
	if err != nil {
		return err
	}
	return core.call(ctx, "memory.loadProgram", path)
}

// LoadSymbols replaces the loaded symbols with those of an executable without
// touching target memory.
func (core *Core) LoadSymbols(ctx context.Context, path string) error {
	path, err := filepath.Abs(path)
	if err != nil {
		return err
	}
	return core.call(ctx, "symbols.load", path)
}

// SymbolAddress returns the address of a symbol.
func (core *Core) SymbolAddress(ctx context.Context, symbol string) (uint64, error) {
	var address *uint64
	if err := core.callInto(ctx, &address, "symbols.getAddress", symbol); err != nil {
		return 0, err
	}
	if address == nil {
		return 0, fmt.Errorf("dslite: symbol %q not found", symbol)
	}
	return *address, nil
}

// Evaluate evaluates a debugger (GEL/C) expression. Numbers decode as
// json.Number.
func (core *Core) Evaluate(ctx context.Context, expression string) (any, error) {
	data, err := core.conn.Call(ctx, "scripting.expressions.evaluate", expression)
	if err != nil {
		return nil, err
	}
	decoder := json.NewDecoder(strings.NewReader(string(data)))
	decoder.UseNumber()
	var value any
	err = decoder.Decode(&value)
	return value, err
}

// Read reads count values of bitSize bits starting at address.
func (core *Core) Read(ctx context.Context, address uint64, count, bitSize int) ([]uint64, error) {
	var values []uint64
	err := core.callInto(ctx, &values, "memory.read", address, count, bitSizeArg(bitSize))
	return values, err
}

// ReadOne reads one value of bitSize bits at address.
func (core *Core) ReadOne(ctx context.Context, address uint64, bitSize int) (uint64, error) {
	var value uint64
	err := core.callInto(ctx, &value, "memory.readOne", address, bitSizeArg(bitSize))
	return value, err
}

// Write writes values of bitSize bits starting at address.
func (core *Core) Write(ctx context.Context, address uint64, values []uint64, bitSize int) error {
	return core.call(ctx, "memory.write", address, values, bitSizeArg(bitSize))
}

// AddBreakpoint sets a breakpoint at a symbol, expression or address and
// returns its id.
func (core *Core) AddBreakpoint(ctx context.Context, location any) (int, error) {
	var id int
	err := core.callInto(ctx, &id, "breakpoints.add", location)
	return id, err
}

// RemoveBreakpoint removes a breakpoint by id.
func (core *Core) RemoveBreakpoint(ctx context.Context, id int) error {
	return core.call(ctx, "breakpoints.remove", id)
}

// SetSetting sets a debugger setting by id, such as "AllowInterruptsWhenHalted".
func (core *Core) SetSetting(ctx context.Context, id string, value any) error {
	return core.call(ctx, "settings.set", id, value)
}

// bitSizeArg maps 0 to JSON null, which selects the target word size.
func bitSizeArg(bitSize int) any {
	if bitSize == 0 {
		return nil
	}
	return bitSize
}
