package dslite

import (
	"bufio"
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"os"
	"os/exec"
	"path/filepath"
	"runtime"
	"slices"
	"sync"
)

// ExecutableName is the DSLite executable file name on the current platform.
var ExecutableName = func() string {
	if runtime.GOOS == "windows" {
		return "DSLite.exe"
	}
	return "DSLite"
}()

// Locate returns the DSLite executable of the newest CCS installation found in
// the default install locations. Version support is not checked here; see
// Debugger.Version.
func Locate() (string, error) {
	var patterns []string
	switch runtime.GOOS {
	case "windows":
		patterns = []string{`C:\ti\ccs*`}
	case "darwin":
		patterns = []string{"/Applications/ti/ccs*"}
	default:
		patterns = []string{"/opt/ti/ccs*"}
	}
	if home, err := os.UserHomeDir(); err == nil {
		patterns = append(patterns, filepath.Join(home, "ti", "ccs*"))
	}
	var found []string
	for _, pattern := range patterns {
		roots, _ := filepath.Glob(pattern)
		for _, root := range roots {
			path := filepath.Join(root, "ccs", "ccs_base", "DebugServer", "bin", ExecutableName)
			if info, err := os.Stat(path); err == nil && !info.IsDir() {
				found = append(found, path)
			}
		}
	}
	if len(found) == 0 {
		return "", fmt.Errorf("dslite: no %s found under %v", ExecutableName, patterns)
	}
	// Install folders are named ccs<version digits>, e.g. ccs2101 for 21.0.1,
	// so the lexically greatest path is the newest release.
	return slices.Max(found), nil
}

// Process is a running DSLite server.
type Process struct {
	// Port is the websocket port DSLite listens on.
	Port int

	cmd     *exec.Cmd
	done    chan struct{}
	waitErr error
	stderr  *tailBuffer
	once    sync.Once
}

// Start launches the DSLite executable at path and waits until it reports its
// port. ctx bounds startup only; the process runs until Close.
func Start(ctx context.Context, path string) (*Process, error) {
	cmd := exec.Command(path)
	// DSLite resolves drivers and target files relative to its own directory.
	cmd.Dir = filepath.Dir(path)
	// An os.Pipe rather than StdoutPipe: Wait must not close the reader while
	// the drain goroutine still uses it.
	stdout, stdoutWriter, err := os.Pipe()
	if err != nil {
		return nil, err
	}
	process := &Process{cmd: cmd, done: make(chan struct{}), stderr: &tailBuffer{limit: 4096}}
	cmd.Stdout = stdoutWriter
	cmd.Stderr = process.stderr
	err = cmd.Start()
	stdoutWriter.Close()
	if err != nil {
		stdout.Close()
		return nil, fmt.Errorf("dslite: start %s: %w", path, err)
	}
	go func() {
		process.waitErr = cmd.Wait()
		close(process.done)
	}()

	ports := make(chan int, 1)
	go func() {
		defer stdout.Close()
		scanner := bufio.NewScanner(stdout)
		reported := false
		for scanner.Scan() {
			if reported {
				continue
			}
			var line struct {
				Port int `json:"port"`
			}
			if json.Unmarshal(scanner.Bytes(), &line) == nil && line.Port != 0 {
				reported = true
				ports <- line.Port
			}
		}
		// Keep draining after the port line so a chatty DSLite never blocks on
		// a full pipe.
		_, _ = io.Copy(io.Discard, stdout)
	}()

	select {
	case process.Port = <-ports:
		return process, nil
	case <-process.done:
		return nil, fmt.Errorf("dslite: exited before reporting a port: %v: %s", process.waitErr, process.stderr)
	case <-ctx.Done():
		_ = process.Close()
		return nil, context.Cause(ctx)
	}
}

// Done is closed when the process exits.
func (process *Process) Done() <-chan struct{} { return process.done }

// Close terminates DSLite and waits for it to exit.
func (process *Process) Close() error {
	var err error
	process.once.Do(func() {
		select {
		case <-process.done:
			return
		default:
		}
		if killErr := process.cmd.Process.Kill(); killErr != nil && !errors.Is(killErr, os.ErrProcessDone) {
			err = killErr
		}
		<-process.done
	})
	return err
}

// tailBuffer keeps the last limit bytes written, for error reports.
type tailBuffer struct {
	mu    sync.Mutex
	limit int
	data  []byte
}

func (buffer *tailBuffer) Write(p []byte) (int, error) {
	buffer.mu.Lock()
	defer buffer.mu.Unlock()
	buffer.data = append(buffer.data, p...)
	if excess := len(buffer.data) - buffer.limit; excess > 0 {
		buffer.data = buffer.data[excess:]
	}
	return len(p), nil
}

func (buffer *tailBuffer) String() string {
	buffer.mu.Lock()
	defer buffer.mu.Unlock()
	return string(bytes.TrimSpace(buffer.data))
}
