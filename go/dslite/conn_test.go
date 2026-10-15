package dslite

import (
	"context"
	"encoding/json"
	"errors"
	"net/http"
	"net/http/httptest"
	"strconv"
	"strings"
	"sync"
	"testing"
	"time"

	"github.com/coder/websocket"
)

// fakeServer answers requests in batches of batchSize, in reverse order, to
// prove replies are matched by id rather than arrival order.
func fakeServer(t *testing.T, batchSize int) (port int, closeAll func()) {
	t.Helper()
	var mu sync.Mutex
	var conns []*websocket.Conn
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		ws, err := websocket.Accept(w, r, nil)
		if err != nil {
			return
		}
		mu.Lock()
		conns = append(conns, ws)
		mu.Unlock()
		ctx := context.Background()
		type request struct {
			ID      uint64            `json:"id"`
			Command string            `json:"command"`
			Data    []json.RawMessage `json:"data"`
		}
		var batch []request
		for {
			_, data, err := ws.Read(ctx)
			if err != nil {
				return
			}
			var req request
			if err := json.Unmarshal(data, &req); err != nil {
				t.Errorf("bad request %s", data)
				return
			}
			if req.Command == "hang" {
				continue
			}
			batch = append(batch, req)
			if len(batch) < batchSize {
				continue
			}
			_ = ws.Write(ctx, websocket.MessageText, []byte(`{"event":"targetState.changed","data":{"halted":false}}`))
			for i := len(batch) - 1; i >= 0; i-- {
				req := batch[i]
				id := strconv.FormatUint(req.ID, 10)
				var reply string
				switch req.Command {
				case "echo":
					reply = `{"response":` + id + `,"data":` + string(req.Data[0]) + `}`
				case "big":
					reply = `{"response":` + id + `,"data":["!bi:18446744073709551615",7]}`
				default:
					reply = `{"error":` + id + `,"data":{"message":"Unknown command: \"` + req.Command + `\""}}`
				}
				_ = ws.Write(ctx, websocket.MessageText, []byte(reply))
			}
			batch = batch[:0]
		}
	}))
	port, err := strconv.Atoi(server.URL[strings.LastIndex(server.URL, ":")+1:])
	if err != nil {
		t.Fatal(err)
	}
	return port, func() {
		mu.Lock()
		for _, ws := range conns {
			_ = ws.CloseNow()
		}
		mu.Unlock()
		server.Close()
	}
}

func TestConnLifecycle(t *testing.T) {
	const calls = 8
	port, closeServer := fakeServer(t, calls)
	defer closeServer()
	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()

	conn, err := Dial(ctx, port, "")
	if err != nil {
		t.Fatal(err)
	}
	events, cancelEvents := conn.Subscribe(4)
	defer cancelEvents()

	// Pipelined calls: the server answers only once all have arrived, in
	// reverse order, so this deadlocks unless calls are written concurrently.
	var wg sync.WaitGroup
	results := make([]error, calls)
	for i := range calls {
		wg.Go(func() {
			switch i {
			case 0:
				var values []uint64
				results[i] = conn.CallInto(ctx, &values, "big")
				if results[i] == nil && (values[0] != 1<<64-1 || values[1] != 7) {
					results[i] = errors.New("big ints not revived: " + strconv.FormatUint(values[0], 10))
				}
			case 1:
				_, results[i] = conn.Call(ctx, "missing")
				var commandErr *CommandError
				if errors.As(results[i], &commandErr) && commandErr.Command == "missing" && strings.Contains(commandErr.Message, "Unknown command") {
					results[i] = nil
				} else {
					results[i] = errors.New("expected CommandError, got " + errString(results[i]))
				}
			default:
				var got int
				results[i] = conn.CallInto(ctx, &got, "echo", i)
				if results[i] == nil && got != i {
					results[i] = errors.New("echo mismatch: " + strconv.Itoa(got))
				}
			}
		})
	}
	wg.Wait()
	for i, err := range results {
		if err != nil {
			t.Errorf("call %d: %v", i, err)
		}
	}
	select {
	case event := <-events:
		if event.Name != "targetState.changed" {
			t.Errorf("event %q", event.Name)
		}
	case <-ctx.Done():
		t.Fatal("no event delivered")
	}

	// An abandoned call does not disturb the connection.
	short, cancelShort := context.WithTimeout(ctx, 20*time.Millisecond)
	_, err = conn.Call(short, "hang")
	cancelShort()
	if !errors.Is(err, context.DeadlineExceeded) {
		t.Fatalf("hang: %v", err)
	}

	// Losing the server fails outstanding calls and ends subscriptions.
	waiting := make(chan error, 1)
	go func() {
		_, err := conn.Call(ctx, "hang")
		waiting <- err
	}()
	time.Sleep(20 * time.Millisecond)
	closeServer()
	if err := <-waiting; !errors.Is(err, ErrClosed) {
		t.Fatalf("outstanding call after server loss: %v", err)
	}
	if _, open := <-events; open {
		t.Fatal("subscription still open after connection loss")
	}
	if _, err := conn.Call(ctx, "echo", 1); !errors.Is(err, ErrClosed) {
		t.Fatalf("call on closed connection: %v", err)
	}
}

func errString(err error) string {
	if err == nil {
		return "nil"
	}
	return err.Error()
}
