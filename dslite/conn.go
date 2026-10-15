package dslite

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"regexp"
	"strconv"
	"sync"
	"sync/atomic"

	"github.com/coder/websocket"
)

// ErrClosed is returned by calls on a closed or broken connection.
var ErrClosed = errors.New("dslite: connection closed")

// CommandError is an error reply from DSLite.
type CommandError struct {
	Command string
	Message string
	Data    json.RawMessage
}

func (err *CommandError) Error() string {
	return fmt.Sprintf("dslite: %s: %s", err.Command, err.Message)
}

// Event is an unsolicited message such as targetState.changed or gelOutput.
type Event struct {
	Name string          `json:"event"`
	Data json.RawMessage `json:"data"`
}

// Conn is one websocket connection to DSLite: the root module or a core.
// Methods are safe for concurrent use, and concurrent calls are pipelined.
type Conn struct {
	ws     *websocket.Conn
	nextID atomic.Uint64

	mu          sync.Mutex
	pending     map[uint64]pendingCall
	subscribers map[chan Event]struct{}
	err         error
	done        chan struct{}
}

type pendingCall struct {
	command string
	reply   chan reply
}

type reply struct {
	data json.RawMessage
	err  error
}

// Dial connects to a DSLite module on port. subprotocol is empty for the root
// module and the value from createSubModule for cores.
func Dial(ctx context.Context, port int, subprotocol string) (*Conn, error) {
	options := &websocket.DialOptions{CompressionMode: websocket.CompressionDisabled}
	if subprotocol != "" {
		options.Subprotocols = []string{subprotocol}
	}
	ws, _, err := websocket.Dial(ctx, "ws://127.0.0.1:"+strconv.Itoa(port), options)
	if err != nil {
		return nil, fmt.Errorf("dslite: dial port %d: %w", port, err)
	}
	// Block reads of thousands of words exceed the default 32 KiB limit.
	ws.SetReadLimit(-1)
	conn := &Conn{
		ws:          ws,
		pending:     make(map[uint64]pendingCall),
		subscribers: make(map[chan Event]struct{}),
		done:        make(chan struct{}),
	}
	go conn.receive()
	return conn, nil
}

// Call sends command with args and waits for its reply data. Cancelling ctx
// abandons the wait; DSLite still executes a command that was already sent.
func (conn *Conn) Call(ctx context.Context, command string, args ...any) (json.RawMessage, error) {
	if args == nil {
		args = []any{}
	}
	id := conn.nextID.Add(1)
	request, err := json.Marshal(struct {
		ID      uint64 `json:"id"`
		Command string `json:"command"`
		Data    []any  `json:"data"`
	}{id, command, args})
	if err != nil {
		return nil, err
	}
	replies := make(chan reply, 1)
	conn.mu.Lock()
	if conn.err != nil {
		conn.mu.Unlock()
		return nil, conn.err
	}
	conn.pending[id] = pendingCall{command: command, reply: replies}
	conn.mu.Unlock()

	if err := context.Cause(ctx); err != nil {
		conn.forget(id)
		return nil, err
	}
	// The websocket library closes the whole connection when a write's
	// context ends, which would fail every pipelined call. Local writes are
	// short, so only the wait for the reply honours ctx.
	if err := conn.ws.Write(context.Background(), websocket.MessageText, request); err != nil {
		conn.forget(id)
		return nil, fmt.Errorf("dslite: send %s: %w", command, err)
	}
	select {
	case result := <-replies:
		return result.data, result.err
	case <-ctx.Done():
		conn.forget(id)
		return nil, context.Cause(ctx)
	}
}

// CallInto is Call followed by decoding the reply data into out.
func (conn *Conn) CallInto(ctx context.Context, out any, command string, args ...any) error {
	data, err := conn.Call(ctx, command, args...)
	if err != nil {
		return err
	}
	if err := json.Unmarshal(data, out); err != nil {
		return fmt.Errorf("dslite: decode %s reply %.200s: %w", command, data, err)
	}
	return nil
}

// Subscribe returns a channel of events received from now on. Delivery does
// not block the connection: when the buffer is full, events are dropped. The
// channel is closed by cancel or when the connection ends.
func (conn *Conn) Subscribe(buffer int) (events <-chan Event, cancel func()) {
	channel := make(chan Event, buffer)
	conn.mu.Lock()
	if conn.err != nil {
		close(channel)
	} else {
		conn.subscribers[channel] = struct{}{}
	}
	conn.mu.Unlock()
	return channel, func() {
		conn.mu.Lock()
		defer conn.mu.Unlock()
		if _, ok := conn.subscribers[channel]; ok {
			delete(conn.subscribers, channel)
			close(channel)
		}
	}
}

// Done is closed when the connection ends; Err then reports why.
func (conn *Conn) Done() <-chan struct{} { return conn.done }

// Err returns the reason the connection ended, or nil while it is open.
func (conn *Conn) Err() error {
	conn.mu.Lock()
	defer conn.mu.Unlock()
	return conn.err
}

// Close closes the connection and fails outstanding calls with ErrClosed.
func (conn *Conn) Close() error {
	err := conn.ws.Close(websocket.StatusNormalClosure, "")
	<-conn.done
	return err
}

func (conn *Conn) forget(id uint64) {
	conn.mu.Lock()
	delete(conn.pending, id)
	conn.mu.Unlock()
}

func (conn *Conn) receive() {
	var err error
	for {
		var data []byte
		_, data, err = conn.ws.Read(context.Background())
		if err != nil {
			break
		}
		conn.dispatch(reviveBigInts(data))
	}
	conn.mu.Lock()
	conn.err = fmt.Errorf("%w: %w", ErrClosed, err)
	for id, call := range conn.pending {
		call.reply <- reply{err: conn.err}
		delete(conn.pending, id)
	}
	for channel := range conn.subscribers {
		close(channel)
		delete(conn.subscribers, channel)
	}
	conn.mu.Unlock()
	close(conn.done)
}

func (conn *Conn) dispatch(data []byte) {
	var message struct {
		Response *uint64         `json:"response"`
		Error    *uint64         `json:"error"`
		Event    string          `json:"event"`
		Data     json.RawMessage `json:"data"`
	}
	if json.Unmarshal(data, &message) != nil {
		return
	}
	switch {
	case message.Response != nil || message.Error != nil:
		id := message.Response
		if id == nil {
			id = message.Error
		}
		conn.mu.Lock()
		call, ok := conn.pending[*id]
		delete(conn.pending, *id)
		conn.mu.Unlock()
		if !ok {
			return // abandoned by its caller
		}
		if message.Error != nil {
			var detail struct {
				Message string `json:"message"`
			}
			_ = json.Unmarshal(message.Data, &detail)
			call.reply <- reply{err: &CommandError{Command: call.command, Message: detail.Message, Data: message.Data}}
			return
		}
		call.reply <- reply{data: message.Data}
	case message.Event != "":
		event := Event{Name: message.Event, Data: message.Data}
		conn.mu.Lock()
		for channel := range conn.subscribers {
			select {
			case channel <- event:
			default:
			}
		}
		conn.mu.Unlock()
	}
}

// bigIntPattern matches a JSON string that is exactly a DSLite big integer.
var bigIntPattern = regexp.MustCompile(`"!bi:(-?[0-9]+)"`)

// reviveBigInts rewrites "!bi:<decimal>" strings as JSON numbers, so they
// decode into Go integer types.
func reviveBigInts(data []byte) []byte {
	if !bigIntPattern.Match(data) {
		return data
	}
	return bigIntPattern.ReplaceAll(data, []byte("$1"))
}
